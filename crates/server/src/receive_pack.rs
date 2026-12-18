//! Push side. Every push is applied as one atomic metadata transaction.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, BodyDataStream};
use bytes::{Bytes, BytesMut};
use strata_git::pack::index_pack;
use strata_git::pktline::{self, Pkt, Reader};
use strata_git::{walk, ObjectSource, Oid, PackData, PackFile, PackSet};
use strata_store::{MetaError, PackStore, RefScope, RefUpdate, RepoState, Txn};
use tokio::io::AsyncWriteExt;
use tokio_stream::StreamExt;

use crate::auth::Granted;
use crate::upload_pack::AGENT;
use crate::{blocking, App, HttpError};

/// Upper bound on the ref-update commands of one push: room for about half a
/// million new branches, as a mirror of a large repository sends.
pub(crate) const MAX_COMMANDS: usize = 64 << 20;
/// How long the rest of a push refused for its size is read, so that git
/// shows the reason rather than a dropped connection. A client that is still
/// sending after that is cut off.
const DRAIN_LIMIT: Duration = Duration::from_secs(30);

/// Why a push of more than [`MAX_COMMANDS`] is refused, over HTTP and SSH.
pub(crate) fn too_many_commands() -> String {
    format!("too many ref updates in one push (over {} MiB of commands); push the refs in batches", MAX_COMMANDS >> 20)
}
/// Times a push is re-validated when the pool is pruned underneath it.
const PUSH_ATTEMPTS: usize = 3;

/// `no-thin` is deliberately absent: thin packs are completed on receipt.
fn capabilities() -> String {
    format!("report-status delete-refs ofs-delta atomic object-format=sha1 agent={AGENT}")
}

/// The refs a push is shown, see [`crate::Options::push_refs_recent`].
/// `every`: the client asked for all of them.
pub(crate) fn shown(app: &App, every: bool) -> RefScope {
    match app.options.push_refs_recent {
        Some(recent) if !every => {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
            RefScope::UpdatedSince(now.saturating_sub(recent).as_secs() as i64)
        }
        _ => RefScope::All,
    }
}

/// What opens a push over HTTP.
pub(crate) fn advertise(repo: Option<&RepoState>) -> Vec<u8> {
    let mut out = Vec::new();
    pktline::write(&mut out, "# service=git-receive-pack\n");
    pktline::flush(&mut out);
    out.extend(advertise_refs(repo));
    out
}

/// The refs and capabilities, which is all that opens a push over SSH.
pub(crate) fn advertise_refs(repo: Option<&RepoState>) -> Vec<u8> {
    let caps = capabilities();
    let mut out = Vec::new();

    let mut refs = repo.into_iter().flat_map(|r| &r.refs);
    match refs.next() {
        Some((name, oid)) => pktline::write(&mut out, format!("{oid} {name}\0{caps}\n")),
        None => pktline::write(&mut out, format!("{} capabilities^{{}}\0{caps}\n", Oid::ZERO)),
    }
    for (name, oid) in refs {
        pktline::write(&mut out, format!("{oid} {name}\n"));
    }
    pktline::flush(&mut out);
    out
}

#[derive(Clone)]
struct Command {
    old: Oid,
    new: Oid,
    name: String,
}

/// Why a push was refused. Pushes are all-or-nothing, so one failure rejects every ref.
enum Rejection {
    Unpack(String),
    Ref { name: String, reason: String },
    All(String),
}

fn parse_commands(body: &[u8]) -> Result<(Vec<Command>, Vec<String>), HttpError> {
    let bad = || HttpError::bad_request("malformed push request");
    let mut reader = Reader::new(body);
    let mut commands = Vec::new();
    let mut caps = Vec::new();
    loop {
        match reader.read().map_err(|_| bad())? {
            Some(Pkt::Data(line)) => {
                let mut parts = pktline::text(line).splitn(2, |b| *b == 0);
                let command = std::str::from_utf8(parts.next().unwrap_or_default()).map_err(|_| bad())?;
                if commands.is_empty() {
                    if let Some(c) = parts.next() {
                        caps = String::from_utf8_lossy(c).split(' ').map(str::to_string).collect();
                    }
                }
                if command.starts_with("shallow ") {
                    // A shallow clone announcing where its history stops. Nothing to
                    // record: the connectivity check below refuses the push unless
                    // the server already has everything the client left out.
                    continue;
                }
                let mut fields = command.splitn(3, ' ');
                let old = fields.next().and_then(Oid::from_hex).ok_or_else(bad)?;
                let new = fields.next().and_then(Oid::from_hex).ok_or_else(bad)?;
                let name = fields.next().ok_or_else(bad)?.to_string();
                commands.push(Command { old, new, name });
            }
            Some(Pkt::Flush) | None => break,
            Some(_) => return Err(bad()),
        }
    }
    Ok((commands, caps))
}

/// A conservative subset of git's ref name rules.
pub(crate) fn valid_ref_name(name: &str) -> bool {
    name.starts_with("refs/")
        && name.len() <= 1024
        && !name.ends_with('/')
        && !name.ends_with('.')
        && !name.contains("..")
        && !name.contains("//")
        && !name.contains("@{")
        && name.split('/').all(|part| !part.starts_with('.') && !part.ends_with(".lock"))
        && !name.bytes().any(|b| b <= b' ' || b == 0x7f || b"~^:?*[\\".contains(&b))
}

/// Finds where the command list ends (just past its flush packet), or
/// `None` if `buf` does not hold all of it yet. `pos` is where the next
/// packet starts: it carries over between calls as `buf` grows, so the
/// commands are scanned once however many pieces they arrive in.
fn commands_end(buf: &[u8], pos: &mut usize) -> Result<Option<usize>, HttpError> {
    loop {
        let Some(header) = buf.get(*pos..*pos + 4) else { return Ok(None) };
        let len = std::str::from_utf8(header)
            .ok()
            .and_then(|h| usize::from_str_radix(h, 16).ok())
            .ok_or_else(|| HttpError::bad_request("malformed push request"))?;
        match len {
            0 => return Ok(Some(*pos + 4)),
            1..=3 => return Err(HttpError::bad_request("malformed push request")),
            _ if buf.len() < *pos + len => return Ok(None),
            _ => *pos += len,
        }
    }
}

/// A pack spooled to a scratch file and mapped into memory: read wherever
/// the indexer asks, without copying, and paged in and out by the kernel as
/// memory allows.
pub(crate) struct SpooledPack {
    data: Bytes,
}

impl SpooledPack {
    fn open(file: &std::fs::File) -> std::io::Result<SpooledPack> {
        // Safe as long as nobody else writes the file: it has no name, and
        // this request holds the only handle.
        let map = unsafe { memmap2::Mmap::map(file)? };
        Ok(SpooledPack { data: Bytes::from_owner(map) })
    }
}

impl PackData for SpooledPack {
    fn size(&self) -> u64 {
        self.data.len() as u64
    }

    fn chunk(&self, offset: u64) -> strata_git::Result<Bytes> {
        let start = (offset as usize).min(self.data.len());
        Ok(self.data.slice(start..))
    }
}

/// Writes the rest of the request to an anonymous scratch file, so that a
/// push of any size costs disk rather than memory. Returns `None` if there
/// was no pack data.
pub(crate) async fn spool(app: &App, first: Bytes, mut body: BodyDataStream) -> Result<Option<SpooledPack>, HttpError> {
    let dir = app.options.scratch_dir.clone();
    let mut file = tokio::fs::File::from_std(blocking(move || tempfile::tempfile_in(dir)).await??);
    let mut size = first.len() as u64;
    file.write_all(&first).await?;
    while let Some(chunk) = body.next().await {
        let chunk = chunk.map_err(|_| HttpError::bad_request("push was interrupted"))?;
        size += chunk.len() as u64;
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    if size == 0 {
        return Ok(None);
    }
    let file = file.into_std().await;
    Ok(Some(blocking(move || SpooledPack::open(&file)).await??))
}

/// `every`: the client was shown every ref, see [`shown`].
pub(crate) async fn handle(app: &App, granted: &Granted, body: Body, every: bool) -> Result<Vec<u8>, HttpError> {
    let result = receive(app, granted, body, every).await;
    if let Err(e) = &result {
        // Server faults are logged where they happen; this is for the pushes
        // refused before any ref was looked at, which git may report only as
        // a dropped connection.
        if e.status.is_client_error() {
            tracing::info!(repo = granted.repo.as_str(), status = e.status.as_u16(), "push refused: {}", e.message);
        }
    }
    result
}

/// Reads a push's commands: what arrived so far, and where the commands end
/// in it. `None` for an empty request. Refuses more than `limit` bytes of
/// commands, after reading the rest of the request for up to `drain`.
async fn read_commands(body: &mut BodyDataStream, limit: usize, drain: Duration) -> Result<Option<(Bytes, usize)>, HttpError> {
    let mut head = BytesMut::new();
    let mut scanned = 0;
    loop {
        let end = commands_end(&head, &mut scanned)?;
        if end.is_none_or(|end| end > limit) && head.len() > limit {
            // Read the rest before answering: a client still sending when the
            // answer comes sees only a dropped connection, not the reason.
            // Nothing read is kept, and a client that keeps sending is cut off.
            drop(head);
            let _ = tokio::time::timeout(drain, async { while let Some(Ok(_)) = body.next().await {} }).await;
            return Err(HttpError::bad_request(too_many_commands()));
        }
        if let Some(end) = end {
            return Ok(Some((head.freeze(), end)));
        }
        match body.next().await {
            Some(chunk) => head.extend_from_slice(&chunk.map_err(|_| HttpError::bad_request("push was interrupted"))?),
            None if head.is_empty() => return Ok(None),
            None => return Err(HttpError::bad_request("malformed push request")),
        }
    }
}

async fn receive(app: &App, granted: &Granted, body: Body, every: bool) -> Result<Vec<u8>, HttpError> {
    let name = granted.repo.as_str();
    let mut body = body.into_data_stream();
    let Some((head, end)) = read_commands(&mut body, MAX_COMMANDS, DRAIN_LIMIT).await? else { return Ok(Vec::new()) };
    let (commands, caps) = parse_commands(&head[..end])?;
    if commands.is_empty() {
        // git probes with a bare flush packet before sending a large chunked push.
        return Ok(Vec::new());
    }
    // A push is about the refs it names, however many the repository has.
    let scope = RefScope::Names(commands.iter().map(|c| c.name.clone()).collect());
    let repo = app.meta.get_repo(name, &scope).await?;
    if repo.is_none() && !app.options.auto_create {
        return Err(HttpError::not_found());
    }
    let pack: Option<Arc<dyn PackData>> = match spool(app, head.slice(end..), body).await? {
        Some(spooled) => Some(Arc::new(spooled)),
        None => None,
    };
    let mut repo = match repo {
        Some(repo) => repo,
        None => match app.meta.create_repo(name).await {
            Ok(repo) => repo,
            // Lost a race with another first push.
            Err(MetaError::AlreadyExists) => app.meta.get_repo(name, &scope).await?.ok_or(MetaError::NotFound)?,
            Err(e) => return Err(e.into()),
        },
    };

    // Resolved once, against the snapshot the push was first read with: what
    // follows (the wait for compaction, a retry) checks the refs against
    // these values, and a ref deleted meanwhile is not created again.
    let (commands, unseen) = resolve_unseen(app, &repo, &commands, every);
    hold_back(app, &scope, &mut repo).await?;

    // If objects were pruned from the pool while this push was being checked,
    // the checks are void: run them again against the pool as it is now.
    let mut uploaded = None;
    let mut result = Err(Rejection::All("the repository is being reorganised, try again".into()));
    for _ in 0..PUSH_ATTEMPTS {
        match apply(app, &repo, granted.actor.as_deref(), &commands, &unseen, pack.clone(), &mut uploaded).await? {
            Some(outcome) => {
                result = outcome;
                break;
            }
            None => repo = app.meta.get_repo(name, &scope).await?.ok_or(MetaError::NotFound)?,
        }
    }
    if let Err(Rejection::Unpack(reason) | Rejection::All(reason) | Rejection::Ref { reason, .. }) = &result {
        tracing::info!(repo = name, "push rejected: {reason}");
    }
    app.metrics.push(if result.is_ok() { "accepted" } else { "rejected" }, pack.as_ref().map_or(0, |pack| pack.size()));

    let mut out = Vec::new();
    if caps.iter().any(|c| c == "report-status") {
        match &result {
            Err(Rejection::Unpack(reason)) => pktline::write(&mut out, format!("unpack {}\n", one_line(reason))),
            _ => pktline::write(&mut out, "unpack ok\n"),
        }
        for command in &commands {
            let line = match &result {
                Ok(()) => format!("ok {}\n", command.name),
                Err(Rejection::Unpack(_)) => format!("ng {} unpacker error\n", command.name),
                Err(Rejection::All(reason)) => format!("ng {} {}\n", command.name, one_line(reason)),
                Err(Rejection::Ref { name, reason }) if *name == command.name => {
                    format!("ng {} {}\n", command.name, one_line(reason))
                }
                Err(Rejection::Ref { .. }) => format!("ng {} atomic push failed\n", command.name),
            };
            pktline::write(&mut out, line);
        }
        pktline::flush(&mut out);
    }
    Ok(out)
}

/// The longest a push waits for compaction. After that it goes on anyway:
/// slow is better than refused.
const MAX_HOLD: Duration = Duration::from_secs(10);
/// How soon a held push first looks again whether compaction caught up, and
/// the longest it waits between looks. Each look reads the repository from
/// the metadata store, for every push held: a compaction takes seconds at the
/// least, so looking more often than this only adds load where it hurts.
const HOLD_FIRST_PAUSE: Duration = Duration::from_millis(50);
const HOLD_LONGEST_PAUSE: Duration = Duration::from_millis(500);

/// Waits while the pool has more packs than requests should have to go
/// through, see [`crate::Options::wait_at`]. Leaves `repo` as it is then.
async fn hold_back(app: &App, scope: &RefScope, repo: &mut RepoState) -> Result<(), HttpError> {
    let limit = app.options.wait_at;
    let started = tokio::time::Instant::now();
    let deadline = started + MAX_HOLD;
    let mut pause = HOLD_FIRST_PAUSE;
    while limit > 0 && repo.packs.len() >= limit && tokio::time::Instant::now() < deadline {
        app.request_compaction_soon(&repo.name);
        tokio::time::sleep(pause.min(deadline.saturating_duration_since(tokio::time::Instant::now()))).await;
        pause = (pause * 2).min(HOLD_LONGEST_PAUSE);
        *repo = app.meta.get_repo(&repo.name, scope).await?.ok_or(MetaError::NotFound)?;
    }
    if limit > 0 {
        // Pushes that did not wait count too: as waits of no time.
        app.metrics.push_waited(started.elapsed());
        if repo.packs.len() >= limit {
            // Compaction is not keeping up, or not running at all: this is the
            // line to alert on where metrics are not scraped.
            tracing::warn!(repo = %repo.name, packs = repo.packs.len(), wait_at = limit, "push held for the longest wait; compaction is behind");
        }
    }
    Ok(())
}

/// A ref the push was not shown arrives as if it were new. It is taken as
/// meant for the ref as it is in `repo`: the push may leave it where it is,
/// or fast-forward a branch, checked in [`apply`]. Anything else would undo
/// work the client never saw. (A client that was shown every ref meant what
/// it said: a create.) Returns the commands with those old values, and the
/// names of the refs that were resolved so.
fn resolve_unseen(app: &App, repo: &RepoState, commands: &[Command], every: bool) -> (Vec<Command>, HashSet<String>) {
    let mut commands = commands.to_vec();
    let mut unseen = HashSet::new();
    if app.options.push_refs_recent.is_some() && !every {
        for c in &mut commands {
            if let Some(current) = repo.refs.get(&c.name).filter(|_| c.old.is_zero()) {
                c.old = *current;
                unseen.insert(c.name.clone());
            }
        }
    }
    (commands, unseen)
}

/// The application's answer to a pre-receive question.
#[derive(serde::Deserialize)]
struct Verdict {
    allow: bool,
    message: Option<String>,
}

/// What an update does to its ref: `create`, `delete`, `fast-forward` (the
/// old value is in the new one's history) or `forced` (history is replaced,
/// or the ref is not a branch-like pointer to commits).
fn change(src: &dyn strata_git::ObjectSource, old: &Oid, new: &Oid) -> &'static str {
    if old.is_zero() {
        return "create";
    }
    if new.is_zero() {
        return "delete";
    }
    match walk::is_ancestor(src, old, new) {
        Ok(true) => "fast-forward",
        _ => "forced",
    }
}

/// How many commits of one update the pre-receive hook is shown.
const MAX_HOOK_COMMITS: usize = 1000;

/// The commits an update adds to its ref, newest first, and whether there
/// were more than are listed. For a ref that moves, these are the commits its
/// old value lacks; for a new ref, those the repository did not have before
/// this push, which takes no look at the other refs, however many there are.
fn new_commits(all: &PackSet, existing: &PackSet, old: &Oid, new: &Oid) -> Result<(Vec<serde_json::Value>, bool), HttpError> {
    let Some(head) = walk::commit_tips(all, &[*new])?.first().copied().filter(|_| !new.is_zero()) else { return Ok((Vec::new(), false)) };
    let ahead = if old.is_zero() {
        let mut ahead = Vec::new();
        let mut seen = std::collections::HashSet::from([head]);
        let mut queue = std::collections::BinaryHeap::new();
        if !existing.contains(&head) {
            queue.push((i64::MAX, head));
        }
        while let Some((_, oid)) = queue.pop() {
            ahead.push(oid);
            if ahead.len() > MAX_HOOK_COMMITS {
                break;
            }
            for parent in all.commit(&oid)?.map(|commit| commit.parents).unwrap_or_default() {
                if seen.insert(parent) && !existing.contains(&parent) {
                    queue.push((all.commit(&parent)?.map_or(0, |commit| commit.time), parent));
                }
            }
        }
        ahead
    } else {
        crate::merge::diverge(all, &walk::commit_tips(all, &[*old])?, head)?.ahead
    };
    let commits = ahead.iter().take(MAX_HOOK_COMMITS).map(|oid| crate::content::commit_json(all, oid)).collect::<Result<Vec<_>, _>>()?;
    Ok((commits, ahead.len() > MAX_HOOK_COMMITS))
}

fn one_line(s: &str) -> String {
    s.replace(['\n', '\r'], " ")
}

/// Validates and commits a push against one snapshot of the repository.
///
/// Returns `None` if objects were removed from the pool in the meantime (or
/// this push's own upload was), in which case the caller should try again
/// with a fresh snapshot. `uploaded`
/// carries the id of this push's pack from one attempt to the next, so that
/// it is indexed and uploaded only once.
async fn apply(
    app: &App,
    repo: &RepoState,
    actor: Option<&str>,
    commands: &[Command],
    unseen: &HashSet<String>,
    pack: Option<Arc<dyn PackData>>,
    uploaded: &mut Option<String>,
) -> Result<Option<Result<(), Rejection>>, HttpError> {
    if let Some(bad) = commands.iter().find(|c| !valid_ref_name(&c.name)) {
        return Ok(Some(Err(Rejection::Ref { name: bad.name.clone(), reason: "invalid ref name".into() })));
    }

    // Git never names a ref twice; what the hooks are told assumes it.
    let mut named = HashSet::new();
    if let Some(twice) = commands.iter().find(|c| !named.insert(c.name.as_str())) {
        return Ok(Some(Err(Rejection::Ref { name: twice.name.clone(), reason: "named more than once in one push".into() })));
    }

    // Whoever pushes from a stale view loses to the ref's current value anyway;
    // saying so now saves the work, and the hooks a question about a push that cannot land.
    if let Some(stale) = commands.iter().find(|c| repo.refs.get(&c.name).copied().unwrap_or(Oid::ZERO) != c.old) {
        return Ok(Some(Err(Rejection::Ref { name: stale.name.clone(), reason: "ref changed concurrently, fetch first".into() })));
    }
    // Nothing moves: every ref already is as the push would have it, in the
    // snapshot read. Otherwise the ones left as they are stay in the
    // transaction, so that the push lands only if they still are.
    if !unseen.is_empty() && commands.iter().all(|c| c.old == c.new) {
        return Ok(Some(Ok(())));
    }

    let existing = app.packs.open(&repo.pool_id, &repo.packs).await?;
    let mut all = existing.clone();
    let mut to_upload = None;
    // What the new pack points at outside itself, when it was indexed just now.
    let mut outside = None;
    // A lot of history arriving where nothing has bitmaps: worth a compaction right after.
    let mut wants_bitmaps = false;
    if let Some(pack_id) = uploaded.as_ref() {
        all = app.packs.open(&repo.pool_id, std::slice::from_ref(pack_id)).await?.merged_with(&existing);
    } else if let Some(spooled) = pack {
        let (received, base) = (spooled.clone(), existing.clone());
        match blocking(move || index_pack(&*received, &base)).await? {
            Err(e) => return Ok(Some(Err(Rejection::Unpack(e.to_string())))),
            // A push that only moves refs to existing objects carries an empty pack.
            Ok(indexed) if indexed.index.is_empty() => {}
            Ok(indexed) => {
                wants_bitmaps = app.options.wants_bitmaps(indexed.index.len()) && existing.packs().iter().all(|pack| pack.bitmaps().is_none());
                outside = Some(indexed.outside.clone());
                let data = indexed.data(spooled);
                all = existing.with_pack(Arc::new(PackFile::new(data.clone(), indexed.index.clone(), None)?));
                to_upload = Some((data, indexed.index, indexed.graph));
            }
        }
    }

    // Refuse refs whose history would be incomplete. Checked before upload so
    // a bad push leaves nothing behind.
    let tips: Vec<Oid> = commands.iter().map(|c| c.new).filter(|oid| !oid.is_zero()).collect();
    let moves: Vec<(Oid, Oid)> = commands.iter().map(|c| (c.old, c.new)).collect();
    let (pushed, before) = (all.clone(), existing.clone());
    let checked = blocking(move || {
        match outside {
            // Indexing saw every object of the pack and noted what each points
            // at: the pack is connected if what lies outside it is here.
            Some(outside) => {
                if let Some(missing) = tips.iter().find(|tip| !all.contains(tip)).or_else(|| outside.iter().find(|oid| !existing.contains(oid))) {
                    return Err(strata_git::Error::Missing(*missing));
                }
            }
            None => walk::check_connected(&all, &existing, &tips)?,
        }
        Ok::<_, strata_git::Error>(moves.iter().map(|(old, new)| change(&all, old, new)).collect::<Vec<_>>())
    })
    .await?;
    let changes = match checked {
        Ok(changes) => changes,
        Err(e) => return Ok(Some(Err(Rejection::All(format!("missing necessary objects: {e}"))))),
    };
    // As git has it, a tag does not move without being forced, not even forward.
    let refused = |c: &Command, change: &str| c.old != c.new && (change != "fast-forward" || c.name.starts_with("refs/tags/"));
    if let Some((c, _)) = commands.iter().zip(&changes).find(|(c, change)| unseen.contains(&c.name) && refused(c, change)) {
        let reason = "already exists, and this push does not fast-forward it: the server lists only recently changed refs to a push, \
                      so the client took it for new. To replace or delete it, push over HTTP with the header `Strata-Push-Refs: all`";
        return Ok(Some(Err(Rejection::Ref { name: c.name.clone(), reason: reason.into() })));
    }
    // What the hooks and the event feed are told about: the refs that move.
    // One the push leaves as it is changes nothing to ask about.
    let moving = |c: &&Command| c.old != c.new;
    let updates: Vec<serde_json::Value> = commands
        .iter()
        .zip(&changes)
        .filter(|(c, _)| moving(c))
        .map(|(c, change)| {
            let hex = |oid: Oid| (!oid.is_zero()).then(|| oid.to_string());
            serde_json::json!({ "ref": c.name, "old": hex(c.old), "new": hex(c.new), "change": change })
        })
        .collect();

    // The application's rules (protected branches and the like), asked before
    // anything is stored. No answer means no.
    if let Some(url) = &app.options.pre_receive_url {
        // The question also shows the commits each update brings, so that
        // rules can be about them: who signed, who wrote, what they say.
        let moves: Vec<(Oid, Oid)> = commands.iter().filter(moving).map(|c| (c.old, c.new)).collect();
        let brought = blocking(move || moves.iter().map(|(old, new)| new_commits(&pushed, &before, old, new)).collect::<Result<Vec<_>, HttpError>>()).await??;
        let mut asked = updates.clone();
        for (update, (commits, truncated)) in asked.iter_mut().zip(brought) {
            update["commits"] = serde_json::Value::Array(commits);
            update["commits_truncated"] = serde_json::Value::Bool(truncated);
        }
        let question = serde_json::json!({ "repo": repo.name, "actor": actor, "updates": asked });
        match app.hooks.ask::<_, Verdict>("pre-receive", url, &question).await {
            Ok(Verdict { allow: true, .. }) => {}
            Ok(Verdict { message, .. }) => {
                return Ok(Some(Err(Rejection::All(message.unwrap_or_else(|| "rejected by the repository's rules".into())))));
            }
            Err(e) => {
                tracing::error!(repo = repo.name, "pre-receive hook failed: {e:#}");
                return Ok(Some(Err(Rejection::All("the repository's rules could not be checked, try again".into()))));
            }
        }
    }

    if let Some((data, index, graph)) = to_upload {
        // Uploaded but unreferenced until the transaction below commits. If
        // that never happens, the orphan sweep deletes it.
        let pack_id = PackStore::new_pack_id();
        app.packs.put_pack(&repo.pool_id, &pack_id, data, index, graph).await?;
        *uploaded = Some(pack_id);
    }
    let present = |oid: Oid| (!oid.is_zero()).then_some(oid);
    let mut txn = Txn {
        add_pack: uploaded.clone(),
        ref_updates: commands.iter().map(|c| RefUpdate { name: c.name.clone(), old: present(c.old), new: present(c.new) }).collect(),
        // The connectivity check above is only as good as the pool it saw.
        expect_epoch: Some(repo.epoch),
        event: Some(serde_json::json!({ "type": "push", "actor": actor, "updates": updates }).to_string()),
        ..Txn::default()
    };

    // Point HEAD at something real when the default branch does not exist,
    // so that clones of a repository pushed with another branch name work.
    let creates = |name: &str| commands.iter().any(|c| c.name == name && !c.new.is_zero());
    if !repo.refs.contains_key(&repo.head) && !creates(&repo.head) {
        txn.set_head = commands
            .iter()
            .find(|c| c.name.starts_with("refs/heads/") && !c.new.is_zero())
            .map(|c| c.name.clone());
    }

    // The orphan sweep deletes uploads it takes for abandoned. Never let the
    // manifest name a pack that is gone: upload it again instead.
    if let Some(pack_id) = &txn.add_pack {
        if !app.packs.is_stored(&repo.pool_id, pack_id).await? {
            tracing::warn!(repo = repo.name, pack = pack_id, "uploaded pack disappeared before commit, uploading again");
            *uploaded = None;
            return Ok(None);
        }
    }

    let adds_pack = txn.add_pack.is_some();
    match app.meta.commit(&repo.name, txn).await {
        Ok(()) => {
            if adds_pack && (wants_bitmaps || repo.packs.len() + 1 >= app.options.compact_at) {
                app.request_compaction(&repo.name);
            }
            Ok(Some(Ok(())))
        }
        Err(MetaError::Conflict { name }) => {
            Ok(Some(Err(Rejection::Ref { name, reason: "ref changed concurrently, fetch first".into() })))
        }
        Err(MetaError::Stale) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::body::Body;
    use bytes::Bytes;

    use super::{commands_end, read_commands, valid_ref_name};

    fn commands(count: usize) -> Vec<u8> {
        let mut body = Vec::new();
        for i in 0..count {
            strata_git::pktline::write(&mut body, format!("{} {} refs/heads/b{i}\n", "0".repeat(40), "1".repeat(40)));
        }
        strata_git::pktline::flush(&mut body);
        body
    }

    fn in_pieces(body: &[u8], piece: usize) -> Body {
        let pieces: Vec<Result<Bytes, std::io::Error>> = body.chunks(piece).map(|c| Ok(Bytes::copy_from_slice(c))).collect();
        Body::from_stream(tokio_stream::iter(pieces))
    }

    #[tokio::test]
    async fn commands_up_to_the_limit_are_read_and_beyond_it_refused() {
        let body = commands(100);
        for piece in [1, 64, body.len()] {
            let mut stream = in_pieces(&body, piece).into_data_stream();
            let (_, end) = read_commands(&mut stream, body.len(), Duration::from_secs(1)).await.ok().flatten().expect("within the limit");
            assert_eq!(end, body.len());
            // Over by a byte, whether or not the flush came in the piece that crossed the limit.
            let mut stream = in_pieces(&body, piece).into_data_stream();
            let refused = read_commands(&mut stream, body.len() - 1, Duration::from_secs(1)).await.expect_err("over the limit");
            assert!(refused.message.contains("in batches"), "{}", refused.message);
        }
        assert!(matches!(read_commands(&mut Body::empty().into_data_stream(), 10, Duration::from_secs(1)).await, Ok(None)));
    }

    #[tokio::test]
    async fn a_refused_push_still_sending_is_cut_off() {
        let endless = tokio_stream::StreamExt::chain(
            tokio_stream::iter([Ok::<_, std::io::Error>(Bytes::from(commands(100)))]),
            tokio_stream::pending(),
        );
        let mut stream = Body::from_stream(endless).into_data_stream();
        let refused = tokio::time::timeout(Duration::from_secs(5), read_commands(&mut stream, 10, Duration::from_millis(100)))
            .await
            .expect("cut off, not waited on for ever")
            .expect_err("over the limit");
        assert!(refused.message.contains("in batches"));
    }

    #[test]
    fn the_command_list_end_is_found_however_it_arrives() {
        let mut body = Vec::new();
        for i in 0..1000 {
            let line = format!("{} {} refs/heads/b{i}\n", "0".repeat(40), "1".repeat(40));
            strata_git::pktline::write(&mut body, line);
        }
        strata_git::pktline::flush(&mut body);
        let end = body.len();
        body.extend_from_slice(b"PACK");
        for piece in [1, 3, 7, 4096, body.len()] {
            let (mut pos, mut seen, mut found) = (0, 0, None);
            while found.is_none() && seen < body.len() {
                seen = (seen + piece).min(body.len());
                found = commands_end(&body[..seen], &mut pos).ok().expect("well formed");
            }
            assert_eq!(found, Some(end), "pieces of {piece} bytes");
        }
    }

    #[test]
    fn ref_names() {
        for ok in ["refs/heads/main", "refs/tags/v1.0", "refs/heads/feature/x-1"] {
            assert!(valid_ref_name(ok), "{ok}");
        }
        for bad in ["HEAD", "refs/heads/", "refs/heads/a..b", "refs/heads/.hidden", "refs/heads/a b", "refs/heads/x.lock", "refs/heads/a:b"] {
            assert!(!valid_ref_name(bad), "{bad}");
        }
    }
}
