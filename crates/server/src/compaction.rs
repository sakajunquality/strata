//! Background maintenance: merging packs, dropping unreachable objects, and
//! deleting packs nothing refers to any more.

use std::collections::{HashMap, HashSet};
use std::io::BufWriter;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use strata_git::compact::{self, BitmapRequest, CompactOptions, Compacted};
use strata_git::walk::{self, Filter, ShallowPlan};
use strata_git::{Oid, PackSet};
use strata_store::{MetaError, PackStore, RefScope, RepoState, Txn};
use tokio::sync::Notify;

use crate::App;

/// How long a repository's compaction is a node's to itself, unless renewed.
/// A compaction renews it as it goes, however long it takes; a node that
/// stops without letting go of it (killed, or out of memory) holds up
/// compaction of the repository only this long.
const COMPACTION_LEASE_SECS: i64 = 120;
const LEASE_RENEWAL: Duration = Duration::from_secs(30);
const SWEEP_LEASE_SECS: i64 = 600;
/// How often held pushes ask again for a repository's compaction.
const ASK_AGAIN: Duration = Duration::from_secs(1);
/// Asks remembered before the ones over a second old are forgotten.
const ASKED_KEPT: usize = 64;
/// Times a pruning compaction re-checks refs that keep moving before giving up.
const COMMIT_ATTEMPTS: usize = 5;
/// How often a maintenance node reads the event feed for repositories pushed to.
const FEED_POLL: Duration = Duration::from_secs(2);
/// Events read from the feed at a time.
const FEED_PAGE: usize = 1000;
/// Pages of the feed read at most between two batches of repositories to
/// weigh: a feed that never runs dry does not keep them waiting.
const FEED_PAGES: usize = 10;
/// When a maintenance node weighs again a repository it could not weigh, or
/// was asked to compact and did not (see `Queue::again`).
const WEIGH_AGAIN: Duration = Duration::from_secs(30);
/// Repositories a maintenance node weighs at most between two reads of the
/// feed, besides those the feed names: a node starting among many
/// repositories, or one that cannot reach storage, keeps up with the feed.
const WEIGH_BATCH: usize = 100;

/// Repositories waiting to be compacted. A repository pushed to many times
/// while it waits is still compacted once.
///
/// The queue is this node's alone, and goes with it: the node that sweeps
/// queues again whatever has packs enough, see [`requeue_crowded`]. A node
/// that does no maintenance keeps no queue: a maintenance node finds the
/// repositories in the event feed instead, see [`crate::Role`].
#[derive(Default)]
pub(crate) struct Queue {
    pending: Mutex<HashSet<String>>,
    /// When held pushes last asked for each repository, see
    /// [`App::request_compaction_soon`].
    asked: Mutex<HashMap<String, std::time::Instant>>,
    wake: Notify,
    /// Set once the node is stopping: no maintenance is started or renewed.
    stopping: AtomicBool,
    /// The maintenance leases this node holds, to be let go of when it stops.
    held: Mutex<HashSet<String>>,
    /// Repositories this node is compacting. A lease does not keep a node
    /// from itself: an asked-for compaction could otherwise run beside one
    /// of the queue's, and let go of the lease the other still counts on.
    running: Mutex<HashSet<String>>,
    /// Repositories a maintenance node was asked to compact and did not: the
    /// compaction failed, or ran into another under way (whose result may
    /// not take in all this one was asked for). They are weighed again
    /// later, see [`crate::Role::Maintain`].
    again: Mutex<HashSet<String>>,
    /// Held for reading while a lease is being taken; the stop waits for
    /// those under way, so that none is taken after it let go of the rest.
    taking: tokio::sync::RwLock<()>,
}

impl App {
    /// Stops starting maintenance work and lets go of the leases held for
    /// it, so that other nodes can take over at once. Work under way goes
    /// on until the process ends; should it get as far as committing, it
    /// commits only if no other node has replaced the same packs first.
    pub async fn stop_maintenance(&self) {
        self.compactions.stopping.store(true, Ordering::SeqCst);
        let _taken = self.compactions.taking.write().await;
        let held: Vec<String> = self.compactions.held.lock().unwrap().drain().collect();
        for lease in held {
            match self.meta.release_lease(&lease, &self.node_id).await {
                Ok(()) => tracing::info!(lease, "let go of a maintenance lease: stopping"),
                Err(e) => tracing::warn!(lease, "letting go of a maintenance lease failed: {e}"),
            }
        }
    }

    fn stopping(&self) -> bool {
        self.compactions.stopping.load(Ordering::SeqCst)
    }

    /// Takes or renews a maintenance lease, and remembers it is held.
    async fn take_lease(&self, lease: &str, secs: i64) -> anyhow::Result<bool> {
        let _taking = self.compactions.taking.read().await;
        if self.stopping() {
            return Ok(false);
        }
        if !self.meta.try_lease(lease, &self.node_id, secs).await? {
            return Ok(false);
        }
        self.compactions.held.lock().unwrap().insert(lease.to_string());
        Ok(true)
    }

    async fn release(&self, lease: &str) {
        // Forgotten only once let go of: a stop meanwhile, or after a
        // failure, lets go of it too.
        match self.meta.release_lease(lease, &self.node_id).await {
            Ok(()) => {
                self.compactions.held.lock().unwrap().remove(lease);
            }
            Err(e) => tracing::warn!(lease, "releasing a maintenance lease failed: {e}"),
        }
    }

    /// Has a maintenance node weigh the repository again later: nothing else
    /// would ask for it before its next push.
    fn weigh_again(&self, repo: &str) {
        if self.options.role == crate::Role::Maintain && !self.stopping() {
            self.compactions.again.lock().unwrap().insert(repo.to_string());
        }
    }

    pub(crate) fn compactions_pending(&self) -> usize {
        self.compactions.pending.lock().unwrap().len()
    }

    pub(crate) fn request_compaction(&self, repo: &str) {
        if !self.options.role.maintains() {
            return;
        }
        self.compactions.pending.lock().unwrap().insert(repo.to_string());
        self.compactions.wake.notify_one();
    }

    /// Asks for compaction for pushes held back until it catches up, which
    /// keep asking while they wait, should the compaction under way end with
    /// packs still to merge. Each ask costs a lease attempt while another
    /// node compacts, so it is passed on once a second per repository, however
    /// many pushes wait.
    pub(crate) fn request_compaction_soon(&self, repo: &str) {
        // Timed and queued under the one lock, so that asks a contended lock
        // held up cannot land closer together than that. (The queue's own
        // lock is taken inside it, never the other way round.)
        if !self.options.role.maintains() {
            return;
        }
        let mut asked = self.compactions.asked.lock().unwrap();
        let now = std::time::Instant::now();
        if asked.get(repo).is_some_and(|at| now.duration_since(*at) < ASK_AGAIN) {
            return;
        }
        if asked.len() >= ASKED_KEPT {
            asked.retain(|_, at| now.duration_since(*at) < ASK_AGAIN);
        }
        self.request_compaction(repo);
        // The time it was queued at, not the time it was let through.
        asked.insert(repo.to_string(), std::time::Instant::now());
    }
}

pub struct CompactionReport {
    /// Number of packs replaced by one.
    pub merged: usize,
    /// Number of objects in the new pack.
    pub objects: usize,
    /// Whether the whole pool was rewritten.
    pub full: bool,
    /// Whether unreachable objects were left out.
    pub pruned: bool,
}

fn unix_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// Merges packs of a repository's pool into one.
///
/// With `full`, every pack is merged. Otherwise only as many of the smallest
/// packs as needed to keep pack sizes in geometric progression, so that the
/// bulk of a large repository is rewritten rarely. A pool of some size in
/// which nothing has bitmaps yet is merged whole all the same, see
/// [`crate::Options::bitmaps_from`].
///
/// A merge of the whole pool also drops objects no ref reaches (unless
/// pruning is switched off) and stores changed files as deltas against their
/// previous versions.
///
/// Returns `None` when there was nothing to do or when the attempt was
/// abandoned because the repository changed underneath; neither is an error.
pub async fn compact(app: &App, name: &str, full: bool) -> anyhow::Result<Option<CompactionReport>> {
    if !app.compactions.running.lock().unwrap().insert(name.to_string()) {
        tracing::info!(repo = name, "not compacting: this node is compacting the repository already");
        app.weigh_again(name);
        return Ok(None);
    }
    let result = compact_once(app, name, full).await;
    app.compactions.running.lock().unwrap().remove(name);
    result
}

async fn compact_once(app: &App, name: &str, full: bool) -> anyhow::Result<Option<CompactionReport>> {
    let lease = format!("compact/{name}");
    if !app.take_lease(&lease, COMPACTION_LEASE_SECS).await? {
        if !app.stopping() {
            tracing::info!(repo = name, "not compacting: another node holds the repository's compaction lease");
            app.weigh_again(name);
        }
        return Ok(None);
    }
    let started = std::time::Instant::now();
    // Renewed alongside the work, never in its way: both are polled all
    // along. A renewal under way is let finish, so that it cannot land
    // after the lease is let go of.
    let finished = Notify::new();
    let renewal = async {
        let mut ticks = tokio::time::interval(LEASE_RENEWAL);
        ticks.tick().await;
        loop {
            tokio::select! {
                _ = ticks.tick() => {}
                _ = finished.notified() => return,
            }
            if app.stopping() {
                continue;
            }
            match app.take_lease(&lease, COMPACTION_LEASE_SECS).await {
                Ok(true) => {}
                // Expired before it was renewed, and taken: the two compactions race to commit.
                Ok(false) => tracing::warn!(repo = name, "lost the compaction lease to another node"),
                Err(e) => tracing::warn!(repo = name, "renewing the compaction lease failed: {e}"),
            }
        }
    };
    let work = async {
        let result = compact_leased(app, name, full).await;
        finished.notify_one();
        result
    };
    let (result, ()) = tokio::join!(work, renewal);
    let (outcome, objects) = match &result {
        Ok(Some(report)) => ("merged", report.objects),
        Ok(None) => ("nothing", 0),
        Err(_) => ("error", 0),
    };
    app.metrics.compaction(outcome, objects, started.elapsed());
    app.release(&lease).await;
    result
}

async fn compact_leased(app: &App, name: &str, full: bool) -> anyhow::Result<Option<CompactionReport>> {
    let Some(repo) = app.meta.get_repo(name, &RefScope::All).await? else { return Ok(None) };
    let files = app.packs.open_each(&repo.pool_id, &repo.packs).await?;

    let sizes: Vec<usize> = files.iter().map(|file| file.index().len()).collect();
    // What a large push leaves behind: a lot of history, and no bitmaps for it.
    let lacks_bitmaps = files.iter().all(|file| file.bitmaps().is_none());
    let whole = full || (lacks_bitmaps && app.options.wants_bitmaps(sizes.iter().sum()));
    let mut chosen: Vec<usize> = if whole { (0..files.len()).collect() } else { compact::geometric_selection(&sizes) };
    chosen.sort_unstable();
    let whole_pool = chosen.len() == files.len();
    // A lone pack is still worth rewriting once, to prune it and give it
    // bitmaps; and when asked, to prune what refs no longer reach (and make
    // a bundle that clones can start from again).
    let lone_worth_rewriting = whole && files.len() == 1 && (lacks_bitmaps || full);
    if chosen.len() < 2 && !lone_worth_rewriting {
        return Ok(None);
    }

    let sources = PackSet::new(chosen.iter().map(|i| files[*i].clone()).collect());
    let rest = PackSet::new((0..files.len()).filter(|i| !chosen.contains(i)).map(|i| files[i].clone()).collect());
    let replaced: Vec<String> = chosen.iter().map(|i| repo.packs[*i].clone()).collect();
    let tips: Vec<Oid> = repo.refs.values().copied().collect();
    let bitmaps = BitmapRequest { tips: tips.clone(), mainline: repo.refs.get(&repo.head).copied() };
    let try_prune = whole_pool && app.options.prune;

    let pack_id = PackStore::new_pack_id();
    let upload = app.packs.upload(&repo.pool_id, &pack_id).await?;
    let (compacted, pruned) = tokio::task::spawn_blocking(move || -> anyhow::Result<(Compacted, bool)> {
        // What the refs reach, found the same way a clone of every ref would be.
        let reachable = if try_prune {
            match walk::plan_fetch(&sources, &tips, &[], &ShallowPlan::default(), &Filter::default()) {
                Ok(plan) => Some(plan),
                Err(e) => {
                    // A ref without its history: nothing safe to conclude, so keep everything.
                    tracing::warn!("not pruning, reachability walk failed: {e}");
                    None
                }
            }
        } else {
            None
        };
        let walked: HashSet<Oid> = reachable.iter().flat_map(|plan| &plan.objects).map(|(oid, _)| *oid).collect();
        let hints: HashMap<Oid, Oid> =
            reachable.iter().flat_map(|plan| &plan.objects).filter_map(|(oid, base)| Some((*oid, (*base)?))).collect();
        let keep = |oid: &Oid| walked.contains(oid) || reachable.as_ref().is_some_and(|plan| plan.in_bitmaps(oid));
        let options = CompactOptions {
            keep: reachable.is_some().then_some(&keep as &dyn Fn(&Oid) -> bool),
            delta_hints: reachable.is_some().then_some(&hints),
            bitmaps: Some(&bitmaps),
            rest: (!whole_pool).then_some(&rest),
        };
        let out = BufWriter::with_capacity(1 << 20, upload);
        let (out, compacted) = compact::compact(&sources, out, &options)?;
        out.into_inner().map_err(|e| e.into_error()).context("flushing pack upload")?.finish()?;
        Ok((compacted, reachable.is_some()))
    })
    .await??;

    let objects = compacted.index.len();
    app.packs
        .finish_pack(&repo.pool_id, &pack_id, compacted.size, compacted.index, Some(compacted.graph), compacted.bitmaps)
        .await?;
    if pruned && !repo.refs.is_empty() {
        // Everything the refs reach, and nothing else: a bundle of them, once
        // a header naming them is put in front. Clones start from it (see
        // [`crate::bundle`]).
        app.packs.put_bundle_header(&repo.pool_id, &pack_id, crate::bundle::header(&repo.refs, &repo.head)).await?;
    }

    for _ in 0..COMMIT_ATTEMPTS {
        let mut txn = Txn { add_pack: Some(pack_id.clone()), remove_packs: replaced.clone(), ..Txn::default() };
        if pruned {
            // Objects are about to disappear. Pushes that validated themselves
            // against the old pool must notice (the epoch), and refs that moved
            // since the reachability walk must not depend on anything dropped.
            let Some(current) = app.meta.get_repo(name, &RefScope::All).await? else { break };
            if current.epoch != repo.epoch || !still_complete(app, &repo, &current, &pack_id).await? {
                tracing::warn!(repo = name, "abandoning pruning compaction: the repository moved onto pruned objects");
                break;
            }
            txn.bump_epoch = true;
            txn.expect_epoch = Some(repo.epoch);
            txn.expect_refs_version = Some(current.refs_version);
        }
        // The orphan sweep may have taken a slow upload for abandoned.
        if !app.packs.is_stored(&repo.pool_id, &pack_id).await? {
            tracing::warn!(repo = name, pack = pack_id, "abandoning compaction: its pack disappeared before commit");
            break;
        }
        match app.meta.commit(name, txn).await {
            Ok(()) => {
                let merged = replaced.len();
                tracing::info!(repo = name, merged, objects, full = whole_pool, pruned, "compacted");
                return Ok(Some(CompactionReport { merged, objects, full: whole_pool, pruned }));
            }
            // Refs moved between the check and the commit: check again.
            Err(MetaError::Stale) => continue,
            // Someone else replaced these packs first.
            Err(MetaError::PackConflict) => break,
            Err(e) => return Err(e.into()),
        }
    }
    // The pack just written was never visible. Abandoned, not done: what
    // it was to merge may still want merging.
    app.weigh_again(name);
    app.packs.delete(&repo.pool_id, &pack_id).await?;
    Ok(None)
}

/// Whether every ref that changed since `before` is fully present in the
/// pruned pack plus the packs pushed since.
async fn still_complete(app: &App, before: &RepoState, current: &RepoState, pruned_pack: &str) -> anyhow::Result<bool> {
    let known: HashSet<&Oid> = before.refs.values().collect();
    let moved: Vec<Oid> = current.refs.values().filter(|oid| !known.contains(oid)).copied().collect();
    if moved.is_empty() {
        return Ok(true);
    }
    let since: Vec<String> = current.packs.iter().filter(|id| !before.packs.contains(id)).cloned().collect();
    let pruned = app.packs.open(&before.pool_id, &[pruned_pack.to_string()]).await?;
    let all = app.packs.open(&before.pool_id, &since).await?.merged_with(&pruned);
    // The pruned pack is closed under reachability, so the walk can stop there.
    Ok(tokio::task::spawn_blocking(move || walk::check_connected(&all, &pruned, &moved).is_ok()).await?)
}

/// Deletes packs that compaction replaced longer ago than the grace period.
/// Returns how many were deleted.
pub async fn sweep(app: &App) -> anyhow::Result<usize> {
    let cutoff = unix_now() - app.options.gc_grace.as_secs() as i64 + 1;
    let garbage = app.meta.list_garbage(cutoff).await?;
    for pack in &garbage {
        app.packs.delete(&pack.pool_id, &pack.pack_id).await?;
        app.meta.purge_garbage(pack).await?;
    }
    Ok(garbage.len())
}

/// Deletes stored packs that no manifest and no garbage list mentions: what
/// pushes and compactions leave behind when they fail before committing.
/// Returns how many were deleted.
///
/// Such a pack is indistinguishable from one still being written, so only
/// packs older than [`crate::Options::orphan_grace`] are touched.
pub async fn sweep_orphans(app: &App) -> anyhow::Result<usize> {
    let cutoff = unix_now() - app.options.orphan_grace.as_secs() as i64 + 1;
    // Listed before the manifests are read: a pack committed in between is then seen as known.
    let mut stored = Vec::new();
    for pool_id in app.packs.list_pools().await? {
        stored.push((app.packs.list_stored(&pool_id).await?, pool_id));
    }
    let mut known: HashSet<(String, String)> =
        app.meta.list_garbage(i64::MAX).await?.into_iter().map(|g| (g.pool_id, g.pack_id)).collect();
    for name in app.meta.list_repos().await? {
        let Some(repo) = app.meta.get_repo(&name, &RefScope::none()).await? else { continue };
        known.extend(repo.packs.into_iter().map(|pack_id| (repo.pool_id.clone(), pack_id)));
    }
    // Pools are walked from storage, not from the repositories: a push that
    // was still uploading when its repository was deleted leaves a pack in a
    // pool that no repository names any more.
    let mut deleted = 0;
    for (packs, pool_id) in stored {
        for (pack_id, written) in packs {
            if written < cutoff && !known.contains(&(pool_id.clone(), pack_id.clone())) {
                app.packs.delete(&pool_id, &pack_id).await?;
                deleted += 1;
            }
        }
    }
    Ok(deleted)
}

/// Asks for compaction of every repository with packs enough to want it.
/// Pushes ask when they add a pack, but the queue is in the memory of the
/// node that took the push: what a node that stopped had queued would wait
/// for the next push otherwise. Returns how many were asked for.
pub async fn requeue_crowded(app: &App) -> anyhow::Result<usize> {
    if !app.options.role.maintains() {
        return Ok(0);
    }
    let mut queued = 0;
    for name in app.meta.list_repos().await? {
        let Some(repo) = app.meta.get_repo(&name, &RefScope::none()).await? else { continue };
        if repo.packs.len() >= app.options.compact_at {
            app.request_compaction(&name);
            queued += 1;
        }
    }
    Ok(queued)
}

/// Whether a repository is due a compaction: it has `--compact-at` packs or
/// more (or `--wait-at`, if fewer: pushes are held back), or history enough
/// that bitmaps are wanted and none of its packs has them (see
/// [`crate::Options::bitmaps_from`]). What a push weighs before it asks, for
/// a node that was not the one to take it.
pub async fn wants_compaction(app: &App, name: &str) -> anyhow::Result<bool> {
    let Some(repo) = app.meta.get_repo(name, &RefScope::none()).await? else { return Ok(false) };
    let due_at = match app.options.wait_at {
        0 => app.options.compact_at,
        wait_at => wait_at.min(app.options.compact_at),
    };
    if repo.packs.len() >= due_at {
        return Ok(true);
    }
    if app.options.bitmaps_from == 0 || repo.packs.is_empty() {
        return Ok(false);
    }
    let files = app.packs.open_each(&repo.pool_id, &repo.packs).await?;
    let objects = files.iter().map(|file| file.index().len()).sum();
    Ok(files.iter().all(|file| file.bitmaps().is_none()) && app.options.wants_bitmaps(objects))
}

/// What a maintenance node keeps to find the repositories to compact: where
/// it is in the event feed, and the repositories to weigh besides those the
/// feed names, each from when.
struct Follower {
    cursor: Option<String>,
    later: HashMap<String, std::time::Instant>,
}

/// Repositories that could not be weighed in one round: told once, not each.
#[derive(Default)]
struct Failures {
    count: usize,
    first: Option<(String, String)>,
}

impl Follower {
    /// Starts at the end of the feed, with every repository to be weighed:
    /// what is due from before is queued, and a push in between is seen
    /// twice rather than not at all.
    async fn start(app: &App) -> anyhow::Result<Self> {
        let cursor = feed_end(app).await?;
        let now = std::time::Instant::now();
        let later = app.meta.list_repos().await?.into_iter().map(|name| (name, now)).collect();
        Ok(Follower { cursor, later })
    }

    /// Queues the repository if it is due a compaction. One that cannot be
    /// weighed now is weighed again later, without holding up the others.
    async fn weigh(&mut self, app: &App, repo: &str, failures: &mut Failures) {
        self.later.remove(repo);
        app.compactions.again.lock().unwrap().remove(repo);
        match wants_compaction(app, repo).await {
            Ok(true) => app.request_compaction(repo),
            Ok(false) => {}
            Err(e) => {
                failures.count += 1;
                failures.first.get_or_insert_with(|| (repo.to_string(), format!("{e:#}")));
                self.later.insert(repo.to_string(), std::time::Instant::now() + WEIGH_AGAIN);
            }
        }
    }

    /// Weighs some of the repositories due for it, then those that events
    /// after the cursor name, moving the cursor past them.
    async fn poll(&mut self, app: &App) -> anyhow::Result<()> {
        let mut failures = Failures::default();
        let result = self.weigh_some(app, &mut failures).await;
        if let Some((repo, error)) = failures.first {
            tracing::warn!(repositories = failures.count, repo, "weighing a compaction failed, trying again later: {error}");
        }
        result
    }

    async fn weigh_some(&mut self, app: &App, failures: &mut Failures) -> anyhow::Result<()> {
        let now = std::time::Instant::now();
        for repo in std::mem::take(&mut *app.compactions.again.lock().unwrap()) {
            self.later.entry(repo).or_insert(now + WEIGH_AGAIN);
        }
        // Longest due first: repositories failing over and over do not keep the rest waiting.
        let mut due: Vec<(std::time::Instant, String)> =
            self.later.iter().filter(|(_, at)| **at <= now).map(|(repo, at)| (*at, repo.clone())).collect();
        due.sort_unstable();
        for (_, repo) in due.into_iter().take(WEIGH_BATCH) {
            self.weigh(app, &repo, failures).await;
        }
        for _ in 0..FEED_PAGES {
            let events = app.meta.list_events(self.cursor.as_deref(), FEED_PAGE).await?;
            let Some(last) = events.last() else { break };
            let repos: HashSet<&str> = events.iter().map(|event| event.repo.as_str()).collect();
            for repo in repos {
                self.weigh(app, repo, failures).await;
            }
            self.cursor = Some(last.cursor.clone());
            if events.len() < FEED_PAGE || app.stopping() {
                break;
            }
        }
        Ok(())
    }
}

/// Where the event feed ends now, or nearly: the follower reads on from
/// wherever this stops, so a feed that never runs dry only means some events
/// from before the start are weighed too.
async fn feed_end(app: &App) -> anyhow::Result<Option<String>> {
    let mut cursor = None;
    for _ in 0..100 {
        let events = app.meta.list_events(cursor.as_deref(), FEED_PAGE).await?;
        if let Some(last) = events.last() {
            cursor = Some(last.cursor.clone());
        }
        // A page short of full is the end, for now: events still coming are read by the follower.
        if events.len() < FEED_PAGE || app.stopping() {
            break;
        }
    }
    Ok(cursor)
}

/// Starts the maintenance loops: compaction of repositories that pushes have
/// flagged, and periodic deletion of packs nothing refers to.
///
/// Safe to run on every node: leases in the metadata store keep nodes from
/// duplicating each other's work. Starts nothing on a node that only serves;
/// on a maintenance node, also follows the event feed for repositories that
/// other nodes took pushes for, see [`crate::Role`].
pub fn spawn_background(app: Arc<App>, sweep_every: Duration) {
    match app.options.role {
        crate::Role::Serve => return,
        crate::Role::Maintain => {
            let app = app.clone();
            tokio::spawn(async move {
                let mut follower = loop {
                    match Follower::start(&app).await {
                        Ok(follower) => break follower,
                        Err(e) => tracing::error!("finding the repositories to compact failed: {e:#}"),
                    }
                    tokio::time::sleep(FEED_POLL).await;
                    if app.stopping() {
                        return;
                    }
                };
                loop {
                    tokio::time::sleep(FEED_POLL).await;
                    if app.stopping() {
                        return;
                    }
                    if let Err(e) = follower.poll(&app).await {
                        tracing::error!("reading the event feed failed: {e:#}");
                    }
                }
            });
        }
        crate::Role::All => {}
    }
    let compactor = app.clone();
    tokio::spawn(async move {
        loop {
            compactor.compactions.wake.notified().await;
            let repos: Vec<String> = compactor.compactions.pending.lock().unwrap().drain().collect();
            for repo in repos {
                if compactor.stopping() {
                    return;
                }
                if let Err(e) = compact(&compactor, &repo, false).await {
                    tracing::error!(repo, "compaction failed: {e:#}");
                    compactor.weigh_again(&repo);
                }
            }
        }
    });
    tokio::spawn(async move {
        let mut ticks = tokio::time::interval(sweep_every);
        loop {
            ticks.tick().await;
            if app.stopping() {
                return;
            }
            match app.take_lease("sweep", SWEEP_LEASE_SECS).await {
                Ok(true) => {}
                Ok(false) => continue,
                Err(e) => {
                    tracing::error!("claiming the sweep lease failed: {e}");
                    continue;
                }
            }
            match sweep(&app).await {
                Ok(0) => {}
                Ok(deleted) => tracing::info!(deleted, "deleted replaced packs"),
                Err(e) => tracing::error!("sweeping replaced packs failed: {e:#}"),
            }
            let cutoff = unix_now() - app.options.event_retention.as_secs() as i64;
            if let Err(e) = app.meta.purge_events(cutoff).await {
                tracing::error!("trimming the event feed failed: {e}");
            }
            match sweep_orphans(&app).await {
                Ok(0) => {}
                Ok(deleted) => tracing::info!(deleted, "deleted orphaned packs"),
                Err(e) => tracing::error!("sweeping orphaned packs failed: {e:#}"),
            }
            if let Err(e) = requeue_crowded(&app).await {
                tracing::error!("looking for repositories to compact failed: {e:#}");
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use strata_store::{CacheConfig, MemoryMetaStore, MetaStore, PackStore};

    use crate::{App, Options};

    #[tokio::test]
    async fn held_pushes_ask_for_a_repository_once_a_second_however_many_they_are() {
        let packs = PackStore::new(Arc::new(object_store::memory::InMemory::new()), CacheConfig::default());
        let app = App::new(Arc::new(MemoryMetaStore::default()), packs, Options::default());
        let taken = |app: &App| app.compactions.pending.lock().unwrap().drain().collect::<Vec<_>>();

        app.request_compaction_soon("team/a");
        assert_eq!(taken(&app), ["team/a"]);
        // Another push held on the same repository, within the second.
        app.request_compaction_soon("team/a");
        assert!(taken(&app).is_empty());
        // Another repository is asked for all the same.
        app.request_compaction_soon("team/b");
        assert_eq!(taken(&app), ["team/b"]);
        // And a push that adds a pack asks as it always did.
        app.request_compaction("team/a");
        assert_eq!(taken(&app), ["team/a"]);
    }

    #[tokio::test]
    async fn a_node_that_only_serves_queues_nothing() {
        let packs = PackStore::new(Arc::new(object_store::memory::InMemory::new()), CacheConfig::default());
        let options = Options { role: crate::Role::Serve, ..Options::default() };
        let app = App::new(Arc::new(MemoryMetaStore::default()), packs, options);

        app.request_compaction("team/a");
        app.request_compaction_soon("team/b");
        assert_eq!(app.compactions_pending(), 0);
        assert!(app.compactions.asked.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_maintenance_node_remembers_what_another_node_was_compacting() {
        let meta = Arc::new(MemoryMetaStore::default());
        let packs = PackStore::new(Arc::new(object_store::memory::InMemory::new()), CacheConfig::default());
        let options = Options { role: crate::Role::Maintain, ..Options::default() };
        let app = App::new(meta.clone(), packs, options);
        meta.create_repo("team/a").await.unwrap();

        assert!(meta.try_lease("compact/team/a", "another node", 600).await.unwrap());
        assert!(super::compact(&app, "team/a", false).await.unwrap().is_none());
        assert_eq!(app.compactions.again.lock().unwrap().iter().collect::<Vec<_>>(), ["team/a"]);
    }

    #[tokio::test]
    async fn a_stopping_node_lets_go_of_its_leases_and_takes_no_more() {
        let meta = Arc::new(MemoryMetaStore::default());
        let packs = PackStore::new(Arc::new(object_store::memory::InMemory::new()), CacheConfig::default());
        let app = App::new(meta.clone(), packs, Options::default());

        assert!(app.take_lease("compact/demo", 600).await.unwrap());
        assert!(!meta.try_lease("compact/demo", "another node", 600).await.unwrap());
        app.stop_maintenance().await;
        assert!(meta.try_lease("compact/demo", "another node", 600).await.unwrap());
        meta.release_lease("compact/demo", "another node").await.unwrap();
        // Nothing new is taken on, not even a lease nobody holds.
        assert!(!app.take_lease("compact/other", 600).await.unwrap());
        assert!(super::compact(&app, "demo", true).await.unwrap().is_none());
    }
}
