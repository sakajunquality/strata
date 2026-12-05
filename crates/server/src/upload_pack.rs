//! Fetch side: git protocol v2 `ls-refs` and `fetch`.

use std::collections::HashSet;
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::StatusCode;
use bytes::Bytes;
use strata_git::pack::PackWriter;
use strata_git::pktline::{self, Pkt, Reader, SidebandWriter};
use strata_git::walk::{self, Filter, ShallowPlan, ShallowRequest, Stop};
use strata_git::{Error, ObjectSource, Oid, PackSet};
use strata_store::{RefScope, RepoState};
use tokio::sync::{mpsc, OwnedSemaphorePermit};
use tokio_stream::wrappers::ReceiverStream;

use crate::{blocking, App, HttpError, Metrics};

pub(crate) const AGENT: &str = "strata/0.1";

/// The v2 capability advertisement.
pub(crate) fn advertise() -> Vec<u8> {
    let mut out = Vec::new();
    pktline::write(&mut out, "version 2\n");
    pktline::write(&mut out, format!("agent={AGENT}\n"));
    pktline::write(&mut out, "ls-refs=unborn\n");
    pktline::write(&mut out, "fetch=shallow filter\n");
    pktline::write(&mut out, "bundle-uri\n");
    pktline::write(&mut out, "object-format=sha1\n");
    pktline::flush(&mut out);
    out
}

struct Request<'a> {
    command: &'a [u8],
    args: Vec<&'a [u8]>,
}

fn parse(body: &[u8]) -> Result<Request<'_>, HttpError> {
    let bad = |_| HttpError::bad_request("malformed request");
    let mut reader = Reader::new(body);
    let mut command = None;
    let mut args = Vec::new();

    let has_args = loop {
        match reader.read().map_err(bad)? {
            Some(Pkt::Data(line)) => {
                let line = pktline::text(line);
                if let Some(c) = line.strip_prefix(b"command=") {
                    command = Some(c);
                } else if let Some(format) = line.strip_prefix(b"object-format=") {
                    if format != b"sha1" {
                        return Err(HttpError::bad_request("only object-format=sha1 is supported"));
                    }
                }
            }
            Some(Pkt::Delim) => break true,
            Some(Pkt::Flush) | None => break false,
            Some(Pkt::ResponseEnd) => return Err(HttpError::bad_request("malformed request")),
        }
    };
    if has_args {
        loop {
            match reader.read().map_err(bad)? {
                Some(Pkt::Data(line)) => args.push(pktline::text(line)),
                Some(Pkt::Flush) | None => break,
                Some(_) => return Err(HttpError::bad_request("malformed request")),
            }
        }
    }
    let command = command.ok_or_else(|| HttpError::bad_request("missing command"))?;
    Ok(Request { command, args })
}

/// Answers a v2 command. `bundles`: what URIs of bundles start with for the
/// client that sent it (see [`crate::bundle::advertise`]).
pub(crate) async fn handle(app: &App, name: &str, body: Bytes, bundles: Option<&str>) -> Result<Body, HttpError> {
    let request = parse(&body)?;
    match request.command {
        b"ls-refs" => Ok(ls_refs(app, name, &request.args).await?.into()),
        b"bundle-uri" if request.args.is_empty() => Ok(crate::bundle::advertise(app, name, bundles).await?.into()),
        b"bundle-uri" => Err(HttpError::bad_request("bundle-uri takes no arguments")),
        b"fetch" => {
            // A fetch names objects, not refs: none are read unless it turns out to name one.
            let repo = app.meta.get_repo(name, &RefScope::none()).await?.ok_or_else(HttpError::not_found)?;
            fetch(app, &repo, &request.args).await
        }
        _ => Err(HttpError::bad_request("unsupported command")),
    }
}

/// Beyond this many prefixes, reading every ref and picking is the cheaper way.
const MAX_REF_PREFIXES: usize = 32;

async fn ls_refs(app: &App, name: &str, args: &[&[u8]]) -> Result<Vec<u8>, HttpError> {
    let (mut peel, mut symrefs, mut unborn) = (false, false, false);
    let mut prefixes = Vec::new();
    for arg in args {
        match *arg {
            b"peel" => peel = true,
            b"symrefs" => symrefs = true,
            b"unborn" => unborn = true,
            _ => {
                if let Some(prefix) = arg.strip_prefix(b"ref-prefix ") {
                    prefixes.push(prefix.to_vec());
                }
            }
        }
    }
    let matches = |name: &str| prefixes.is_empty() || prefixes.iter().any(|p| name.as_bytes().starts_with(p));
    // Only the refs asked about are read: git names the few it is after, and
    // a repository can have hundreds of thousands.
    let scope = if prefixes.is_empty() || prefixes.len() > MAX_REF_PREFIXES {
        RefScope::All
    } else {
        // A prefix that is not text is the start of no ref's name.
        RefScope::Prefixes(prefixes.iter().filter_map(|p| String::from_utf8(p.clone()).ok()).collect())
    };
    let repo = &app.meta.get_repo(name, &scope).await?.ok_or_else(HttpError::not_found)?;

    let mut out = Vec::new();
    if matches("HEAD") {
        let target = if symrefs { format!(" symref-target:{}", repo.head) } else { String::new() };
        match repo.refs.get(&repo.head) {
            Some(oid) => pktline::write(&mut out, format!("{oid} HEAD{target}\n")),
            None if unborn => pktline::write(&mut out, format!("unborn HEAD{target}\n")),
            None => {}
        }
    }

    let selected: Vec<(String, Oid)> =
        repo.refs.iter().filter(|(name, _)| matches(name)).map(|(name, oid)| (name.clone(), *oid)).collect();
    // TODO: store peeled values next to refs instead of reading each tip here.
    let lines = if peel && !selected.is_empty() {
        let packs = app.packs.open(&repo.pool_id, &repo.packs).await?;
        blocking(move || {
            selected
                .into_iter()
                .map(|(name, oid)| {
                    Ok(match walk::peel(&packs, &oid)? {
                        Some(peeled) => format!("{oid} {name} peeled:{peeled}\n"),
                        None => format!("{oid} {name}\n"),
                    })
                })
                .collect::<Result<Vec<_>, Error>>()
        })
        .await??
    } else {
        selected.into_iter().map(|(name, oid)| format!("{oid} {name}\n")).collect()
    };
    for line in lines {
        pktline::write(&mut out, line);
    }
    pktline::flush(&mut out);
    Ok(out)
}

#[derive(Default)]
struct Fetch {
    wants: Vec<Oid>,
    haves: Vec<Oid>,
    done: bool,
    /// The client accepts deltas against objects it already has.
    thin: bool,
    shallow: ShallowRequest,
    filter: Filter,
}

async fn fetch(app: &App, repo: &RepoState, args: &[&[u8]]) -> Result<Body, HttpError> {
    let oid = |hex: &[u8]| Oid::from_hex(hex).ok_or_else(|| HttpError::bad_request("malformed object id"));
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    let mut fetch = Fetch::default();
    for arg in args {
        if let Some(hex) = arg.strip_prefix(b"want ") {
            fetch.wants.push(oid(hex)?);
        } else if let Some(hex) = arg.strip_prefix(b"have ") {
            fetch.haves.push(oid(hex)?);
        } else if *arg == b"done" {
            fetch.done = true;
        } else if *arg == b"thin-pack" {
            fetch.thin = true;
        } else if let Some(hex) = arg.strip_prefix(b"shallow ") {
            fetch.shallow.client_shallow.push(oid(hex)?);
        } else if let Some(depth) = arg.strip_prefix(b"deepen ") {
            let depth = text(depth).parse().map_err(|_| HttpError::bad_request("malformed deepen"))?;
            fetch.shallow.depth = Some(depth);
        } else if *arg == b"deepen-relative" {
            fetch.shallow.relative = true;
        } else if let Some(since) = arg.strip_prefix(b"deepen-since ") {
            let since = text(since).parse().map_err(|_| HttpError::bad_request("malformed deepen-since"))?;
            fetch.shallow.since = Some(since);
        } else if let Some(name) = arg.strip_prefix(b"deepen-not ") {
            let name = text(name);
            match lookup_ref(app, &repo.name, &name).await? {
                Some(oid) => fetch.shallow.not.push(oid),
                None => return Ok(error_response(&format!("deepen-not is not a ref: {name}")).into()),
            }
        } else if let Some(spec) = arg.strip_prefix(b"filter ") {
            let spec = text(spec);
            match Filter::parse(&spec) {
                Some(filter) => fetch.filter = filter,
                None => return Ok(error_response(&format!("filter '{spec}' is not supported")).into()),
            }
        }
        // Hints such as ofs-delta and no-progress are safe to ignore: the
        // response below is valid without them.
    }
    if fetch.wants.is_empty() {
        return Err(HttpError::bad_request("fetch without wants"));
    }

    let packs = app.packs.open(&repo.pool_id, &repo.packs).await?;
    let repo_name = repo.name.clone();
    let (fetch, packs) = match load_sparse(app, repo, packs, fetch).await? {
        Ok(loaded) => loaded,
        Err(name) => return Ok(error_response(&format!("filter 'sparse:oid={name}' does not name a file of patterns")).into()),
    };

    // A round that can only be answered with NAK plans nothing: one without
    // `done` and without a have this repository knows.
    let plans = fetch.done || {
        let (packs, haves) = (packs.clone(), fetch.haves.clone());
        blocking(move || haves.iter().any(|oid| packs.contains(oid))).await?
    };
    let slot = if plans { Some(plan_slot(app, &repo_name).await?) } else { None };

    // The response is produced on a blocking thread and streamed through a
    // bounded channel, so a slow client holds back the producer instead of
    // letting the pack pile up in memory.
    let (tx, rx) = mpsc::channel(4);
    let metrics = app.metrics.clone();
    let mut planning = Planning::new(slot, tx.clone());
    tokio::task::spawn_blocking(move || {
        let mut out = ChannelWriter::new(tx);
        let started = std::time::Instant::now();
        let result = fetch_response(&packs, &fetch, &mut planning, &mut out).and_then(|()| out.flush().map_err(io_error));
        finish_fetch(&metrics, &repo_name, result, &mut out, &planning, started);
    });
    Ok(Body::from_stream(ReceiverStream::new(rx)))
}

/// Whether a fetch ended because its client went away: planning stopped for
/// want of anyone waiting, or a write to the client failed (`disconnected`).
/// Any other error, such as a pack that could not be read from object
/// storage, is ours, even if the client left about then too.
fn client_left(result: &Result<(), Error>, disconnected: bool) -> bool {
    match result {
        Err(Error::Stopped) => true,
        Err(Error::Io(_)) => disconnected,
        _ => false,
    }
}

/// How a fetch ended, for the metrics.
fn fetch_outcome(result: &Result<(), Error>, client_left: bool) -> &'static str {
    match result {
        Ok(()) => "sent",
        Err(_) if client_left => "aborted",
        Err(_) => "error",
    }
}

/// Counts and logs the end of a fetch. When it failed on our side, whatever
/// was written before the failure, the error band included, still sits in the
/// writer's buffer: it is sent, so the client hears why instead of seeing the
/// stream just stop.
fn finish_fetch(metrics: &Metrics, repo: &str, result: Result<(), Error>, out: &mut ChannelWriter, planning: &Planning, started: Instant) {
    // Settled before the error band goes out: a client that has read it hangs up.
    let client_left = client_left(&result, out.disconnected);
    if result.is_err() && !client_left {
        let _ = out.flush();
    }
    if let Some(took) = planning.planned {
        metrics.fetch_planned(took);
        if took >= LONG_PLAN {
            tracing::info!(repo, ?took, "fetch took long to plan");
        }
    }
    let outcome = fetch_outcome(&result, client_left);
    metrics.fetch(outcome, out.sent, started.elapsed());
    match result {
        Ok(()) => {}
        // The client hung up; nobody is left to tell.
        Err(e) if client_left => tracing::debug!(repo, "fetch aborted: {e}"),
        Err(e) => tracing::error!(repo, "fetch failed: {e}"),
    }
}

const CHANNEL_CHUNK: usize = 64 << 10;

/// What a client is told on the error band when a pack fails part way.
fn error_band() -> Vec<u8> {
    let mut band = Vec::new();
    pktline::write_sideband(&mut band, 3, b"internal error while building the pack\n");
    band
}

/// Waits for a slot to plan a fetch in, see [`crate::Options::max_fetch_plans`].
async fn plan_slot(app: &App, repo: &str) -> Result<OwnedSemaphorePermit, HttpError> {
    let started = Instant::now();
    let slot = tokio::time::timeout(app.options.fetch_queue, app.fetch_plans.clone().acquire_owned()).await;
    app.metrics.fetch_queued(started.elapsed());
    match slot {
        Ok(Ok(slot)) => {
            if started.elapsed() >= LONG_WAIT {
                tracing::info!(repo, waited = ?started.elapsed(), "fetch waited for a slot to be planned in");
            }
            Ok(slot)
        }
        // Never closed; a timeout is the one way here.
        _ => {
            app.metrics.fetch("busy", 0, started.elapsed());
            tracing::warn!(repo, waited = ?started.elapsed(), "fetch refused: no slot to plan it in freed up");
            Err(HttpError::new(StatusCode::SERVICE_UNAVAILABLE, "the server is busy with other fetches; try again"))
        }
    }
}

/// A wait for a planning slot, or a plan, this long is logged: what a slow
/// fetch spent its time on.
const LONG_WAIT: Duration = Duration::from_secs(1);
const LONG_PLAN: Duration = Duration::from_secs(10);

/// How often an empty packet goes out while a fetch is planned, as git's
/// own `uploadpack.keepAlive` does: proxies and clients that give up on a
/// quiet connection see it is alive.
const KEEPALIVE: Duration = Duration::from_secs(5);
/// A packet of band 1 with nothing in it.
const KEEPALIVE_PACKET: &[u8] = b"0005\x01";

/// What planning a fetch holds and watches: a slot among the fetches planned
/// at once, and whether anyone still waits for the answer.
struct Planning {
    /// Given back once the plan is made. Writing the pack goes at the pace
    /// the client reads, which is no reason to keep another fetch waiting.
    slot: Option<OwnedSemaphorePermit>,
    /// Closed once the client has gone.
    tx: mpsc::Sender<std::io::Result<Bytes>>,
    /// Time spent planning so far, the shallow walk included; `None` for a
    /// response that planned nothing.
    planned: Option<Duration>,
}

impl Planning {
    fn new(slot: Option<OwnedSemaphorePermit>, tx: mpsc::Sender<std::io::Result<Bytes>>) -> Self {
        Planning { slot, tx, planned: None }
    }

    /// Works out a shallow fetch's boundary, timed with the rest of the plan
    /// and stopped, like it, when the client goes away. Nothing goes out
    /// meanwhile: the boundary comes before the pack, where an empty packet
    /// would not be one of band 1. A fetch that does not deepen has nothing
    /// to walk, and nothing is timed for it: a round of negotiation plans
    /// nothing.
    fn shallow(&mut self, packs: &PackSet, fetch: &Fetch) -> Result<ShallowPlan, Error> {
        if !fetch.shallow.deepens() {
            return walk::plan_shallow(packs, &fetch.wants, &fetch.shallow);
        }
        let started = Instant::now();
        let tx = &self.tx;
        let plan = walk::plan_shallow_until(packs, &fetch.wants, &fetch.shallow, &|| tx.is_closed());
        self.add(started.elapsed());
        plan
    }

    fn add(&mut self, took: Duration) {
        *self.planned.get_or_insert(Duration::ZERO) += took;
    }

    /// Runs `plan`, which stops when the client goes away. With `keepalive`,
    /// the response is inside band 1 of a pack, where an empty packet may
    /// go out between the others (nothing else is written while planning).
    fn run<T>(&mut self, keepalive: bool, plan: impl FnOnce(Stop<'_>) -> T) -> T {
        let started = Instant::now();
        let last = AtomicU64::new(0);
        let tx = &self.tx;
        let stop = || {
            if tx.is_closed() {
                return true;
            }
            let now = started.elapsed().as_millis() as u64;
            let previous = last.load(Ordering::Relaxed);
            // One thread of several sends it; a full channel means data is flowing anyway.
            if keepalive
                && now >= previous + KEEPALIVE.as_millis() as u64
                && last.compare_exchange(previous, now, Ordering::Relaxed, Ordering::Relaxed).is_ok()
            {
                let _ = tx.try_send(Ok(Bytes::from_static(KEEPALIVE_PACKET)));
            }
            false
        };
        let result = plan(&stop);
        self.slot = None;
        self.add(started.elapsed());
        result
    }
}

/// Forwards written bytes to the HTTP response body in chunks.
struct ChannelWriter {
    tx: mpsc::Sender<std::io::Result<Bytes>>,
    buf: Vec<u8>,
    /// Bytes handed to the response so far.
    sent: u64,
    /// Set when a chunk could not be handed over: the client had gone.
    disconnected: bool,
}

impl ChannelWriter {
    fn new(tx: mpsc::Sender<std::io::Result<Bytes>>) -> Self {
        ChannelWriter { tx, buf: Vec::with_capacity(CHANNEL_CHUNK), sent: 0, disconnected: false }
    }

    /// Adds `data` to the buffer without sending anything: for the last
    /// words of a fetch that failed, sent (or not) once the failure is
    /// accounted for, see [`finish_fetch`].
    fn hold(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }
}

impl Write for ChannelWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(data);
        if self.buf.len() >= CHANNEL_CHUNK {
            self.flush()?;
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let chunk = Bytes::from(std::mem::replace(&mut self.buf, Vec::with_capacity(CHANNEL_CHUNK)));
        let len = chunk.len() as u64;
        if self.tx.blocking_send(Ok(chunk)).is_err() {
            self.disconnected = true;
            return Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "client disconnected"));
        }
        self.sent += len;
        Ok(())
    }
}

/// A file of sparse-checkout patterns larger than this is refused.
const MAX_SPARSE_FILE: usize = 1 << 20;

/// Reads the pattern files a `sparse:oid=` filter names: a blob by id, or
/// `<revision>:<path>`. Hands back the name that could not be read, if any.
async fn load_sparse(app: &App, repo: &RepoState, packs: PackSet, mut fetch: Fetch) -> Result<Result<(Fetch, PackSet), String>, HttpError> {
    if fetch.filter.sparse_names().is_empty() {
        return Ok(Ok((fetch, packs)));
    }
    let revs: Vec<&str> = fetch.filter.sparse_names().iter().filter_map(|name| name.split_once(':')).map(|(rev, _)| rev).collect();
    let repo = if revs.is_empty() { repo.clone() } else { repo_with_revs(app, &repo.name, &revs).await?.ok_or_else(HttpError::not_found)? };
    crate::blocking(move || {
        let mut contents = Vec::new();
        for name in fetch.filter.sparse_names() {
            let oid = match name.split_once(':') {
                None => Oid::from_hex(name).filter(|_| name.len() == 40),
                Some((rev, path)) => (|| {
                    let commit = packs.commit(&crate::content::resolve(&repo, &packs, rev).ok()?).ok()??;
                    Some(crate::content::find(&packs, &commit, path).ok()??.1)
                })(),
            };
            match oid.and_then(|oid| packs.get(&oid).ok().flatten()) {
                Some(object) if object.kind == strata_git::ObjectKind::Blob && object.data.len() <= MAX_SPARSE_FILE => contents.push(object.data),
                _ => return Err(name.clone()),
            }
        }
        fetch.filter.load_sparse(&contents);
        Ok((fetch, packs))
    })
    .await
}

fn io_error(e: std::io::Error) -> Error {
    Error::Io(e.to_string())
}

/// The refs a user may mean by `name`: it in full, or a tag or branch called that.
pub(crate) fn ref_candidates(name: &str) -> impl Iterator<Item = String> + '_ {
    ["", "refs/", "refs/tags/", "refs/heads/"].iter().map(move |prefix| format!("{prefix}{name}"))
}

/// Resolves a ref the way a user would name it. `repo` must have been read
/// with the refs `name` may mean, as [`repo_with_revs`] does.
pub(crate) fn resolve_ref(repo: &RepoState, name: &str) -> Option<Oid> {
    ref_candidates(name).find_map(|candidate| repo.refs.get(&candidate).copied())
}

/// The repository with the refs that the given revisions may name, and no others.
pub(crate) async fn repo_with_revs(app: &App, name: &str, revs: &[&str]) -> Result<Option<RepoState>, HttpError> {
    let scope = RefScope::Names(revs.iter().flat_map(|rev| ref_candidates(rev)).collect());
    Ok(app.meta.get_repo(name, &scope).await?)
}

async fn lookup_ref(app: &App, repo: &str, name: &str) -> Result<Option<Oid>, HttpError> {
    Ok(repo_with_revs(app, repo, &[name]).await?.and_then(|repo| resolve_ref(&repo, name)))
}

/// A response that makes the git client abort and print `message`.
fn error_response(message: &str) -> Vec<u8> {
    let mut out = Vec::new();
    pktline::write(&mut out, format!("ERR upload-pack: {message}\n"));
    out
}

fn fetch_response(packs: &PackSet, fetch: &Fetch, planning: &mut Planning, out: &mut ChannelWriter) -> Result<(), Error> {
    // TODO: once pools are shared between forks, wants must be checked for
    // reachability from this repository's refs, not mere existence.
    if let Some(missing) = fetch.wants.iter().find(|oid| !packs.contains(oid)) {
        return out.write_all(&error_response(&format!("not our ref {missing}"))).map_err(io_error);
    }

    let mut head = Vec::new();
    let common: Vec<Oid> = fetch.haves.iter().copied().filter(|oid| packs.contains(oid)).collect();
    if !fetch.done && common.is_empty() {
        // Nothing in common yet: let the client send more haves or give up with `done`.
        pktline::write(&mut head, "acknowledgments\n");
        pktline::write(&mut head, "NAK\n");
        pktline::flush(&mut head);
        return out.write_all(&head).map_err(io_error);
    }

    let plan = match planning.shallow(packs, fetch) {
        Ok(plan) => plan,
        Err(Error::Request(message)) => return out.write_all(&error_response(&message)).map_err(io_error),
        Err(e) => {
            // Nothing has been sent yet, so this can still be a clean protocol error.
            out.hold(&error_response("internal error"));
            return Err(e);
        }
    };

    if !fetch.done {
        pktline::write(&mut head, "acknowledgments\n");
        for oid in &common {
            pktline::write(&mut head, format!("ACK {oid}\n"));
        }
        // Any common commit is enough to build a correct (if not minimal) pack.
        pktline::write(&mut head, "ready\n");
        pktline::delim(&mut head);
    }
    if plan.active {
        pktline::write(&mut head, "shallow-info\n");
        for oid in &plan.shallow {
            pktline::write(&mut head, format!("shallow {oid}\n"));
        }
        for oid in &plan.unshallow {
            pktline::write(&mut head, format!("unshallow {oid}\n"));
        }
        pktline::delim(&mut head);
    }
    pktline::write(&mut head, "packfile\n");
    // Get the negotiation result to the client before the expensive part starts.
    out.write_all(&head).and_then(|()| out.flush()).map_err(io_error)?;

    if let Err(e) = send_pack(packs, fetch, &common, &plan, planning, out) {
        // The stream is already inside the packfile section: report on the error band.
        out.hold(&error_band());
        return Err(e);
    }
    out.write_all(b"0000").map_err(io_error)
}

fn send_pack(packs: &PackSet, fetch: &Fetch, common: &[Oid], shallow: &ShallowPlan, planning: &mut Planning, out: &mut impl Write) -> Result<(), Error> {
    let mut band = SidebandWriter::new(out, 1);
    write_pack(packs, fetch, common, shallow, planning, true, &mut band)?;
    band.finish().map_err(io_error)?;
    Ok(())
}

/// Plans and writes the pack. `keepalive`: whether it goes out on band 1, see [`Planning::run`].
fn write_pack(
    packs: &PackSet,
    fetch: &Fetch,
    common: &[Oid],
    shallow: &ShallowPlan,
    planning: &mut Planning,
    keepalive: bool,
    out: &mut impl Write,
) -> Result<(), Error> {
    let plan = planning.run(keepalive, |stop| walk::plan_fetch_until(packs, &fetch.wants, common, shallow, &fetch.filter, stop))?;
    let count = u32::try_from(plan.count()).map_err(|_| Error::Request("too many objects for one pack".into()))?;
    let walked: HashSet<Oid> = plan.objects.iter().map(|(oid, _)| *oid).collect();
    let in_pack = |oid: &Oid| walked.contains(oid) || plan.in_bitmaps(oid);
    // A partial clone may have left out the very object a delta would build on.
    let thin = fetch.thin && fetch.filter.is_none();

    let mut writer = PackWriter::new(out, count)?;
    for (oid, delta_base) in &plan.objects {
        writer.add_best(packs, oid, delta_base.as_ref(), &in_pack, thin)?;
    }
    for selection in &plan.bitmaps {
        // In stored order: a clone becomes a sequential pass over each pack.
        let pack = &selection.pack;
        for &(offset, position) in pack.entries_in_pack_order() {
            if selection.bits.get(position as usize) {
                writer.add_entry(pack, offset, &pack.index().oid_at(position as usize), &in_pack, packs)?;
            }
        }
    }
    writer.finish()?;
    Ok(())
}

// ---- Protocol v0/v1, for clients that do not speak v2 (libgit2, go-git, old git) ----

/// How the client wants common commits acknowledged.
#[derive(Clone, Copy, PartialEq)]
enum AckMode {
    Single,
    Multi,
    Detailed,
}

/// The ref advertisement that opens a v0 fetch.
pub(crate) async fn advertise_v0(app: &App, repo: &RepoState) -> Result<Vec<u8>, HttpError> {
    let caps = format!(
        "multi_ack_detailed multi_ack side-band-64k thin-pack ofs-delta shallow deepen-since deepen-not \
         deepen-relative no-progress allow-tip-sha1-in-want allow-reachable-sha1-in-want filter \
         symref=HEAD:{} object-format=sha1 agent={AGENT}",
        repo.head
    );
    let mut lines: Vec<(Oid, String)> = Vec::new();
    if let Some(oid) = repo.refs.get(&repo.head) {
        lines.push((*oid, "HEAD".to_string()));
    }
    let refs: Vec<(String, Oid)> = repo.refs.iter().map(|(name, oid)| (name.clone(), *oid)).collect();
    if !refs.is_empty() {
        let packs = app.packs.open(&repo.pool_id, &repo.packs).await?;
        lines.extend(
            blocking(move || -> Result<Vec<(Oid, String)>, Error> {
                let mut lines = Vec::new();
                for (name, oid) in refs {
                    let peeled = walk::peel(&packs, &oid)?;
                    lines.push((oid, name.clone()));
                    lines.extend(peeled.map(|target| (target, format!("{name}^{{}}"))));
                }
                Ok(lines)
            })
            .await??,
        );
    }

    let mut out = Vec::new();
    pktline::write(&mut out, "# service=git-upload-pack\n");
    pktline::flush(&mut out);
    match lines.split_first() {
        Some(((oid, name), rest)) => {
            pktline::write(&mut out, format!("{oid} {name}\0{caps}\n"));
            for (oid, name) in rest {
                pktline::write(&mut out, format!("{oid} {name}\n"));
            }
        }
        None => pktline::write(&mut out, format!("{} capabilities^{{}}\0{caps}\n", Oid::ZERO)),
    }
    pktline::flush(&mut out);
    Ok(out)
}

/// One round of a v0 fetch over stateless HTTP: the client repeats its wants
/// and everything it has said so far, and gets acknowledgements or the pack.
pub(crate) async fn handle_v0(app: &App, repo: RepoState, body: Bytes) -> Result<Body, HttpError> {
    let bad = || HttpError::bad_request("malformed request");
    let oid = |hex: &str| Oid::from_hex(hex).ok_or_else(bad);
    let mut reader = Reader::new(&body);
    let mut fetch = Fetch::default();
    let mut caps: Vec<String> = Vec::new();
    let mut flushes = 0;
    while let Some(pkt) = reader.read().map_err(|_| bad())? {
        let Pkt::Data(line) = pkt else {
            flushes += 1;
            continue;
        };
        let line = std::str::from_utf8(pktline::text(line)).map_err(|_| bad())?;
        if let Some(rest) = line.strip_prefix("want ") {
            let (hex, first_caps) = rest.split_once(' ').unwrap_or((rest, ""));
            fetch.wants.push(oid(hex)?);
            caps.extend(first_caps.split(' ').filter(|c| !c.is_empty()).map(str::to_string));
        } else if let Some(hex) = line.strip_prefix("have ") {
            fetch.haves.push(oid(hex)?);
        } else if line == "done" {
            fetch.done = true;
        } else if let Some(hex) = line.strip_prefix("shallow ") {
            fetch.shallow.client_shallow.push(oid(hex)?);
        } else if let Some(depth) = line.strip_prefix("deepen ") {
            fetch.shallow.depth = Some(depth.parse().map_err(|_| bad())?);
        } else if let Some(since) = line.strip_prefix("deepen-since ") {
            fetch.shallow.since = Some(since.parse().map_err(|_| bad())?);
        } else if let Some(name) = line.strip_prefix("deepen-not ") {
            fetch.shallow.not.push(lookup_ref(app, &repo.name, name).await?.ok_or_else(|| HttpError::bad_request("deepen-not is not a ref"))?);
        } else if let Some(spec) = line.strip_prefix("filter ") {
            fetch.filter = Filter::parse(spec).ok_or_else(|| HttpError::bad_request("filter is not supported"))?;
        }
    }
    if fetch.wants.is_empty() {
        // The client only wanted the advertisement.
        return Ok(Body::empty());
    }
    let has = |cap: &str| caps.iter().any(|c| c == cap);
    fetch.thin = has("thin-pack");
    fetch.shallow.relative = has("deepen-relative");
    let ack = if has("multi_ack_detailed") {
        AckMode::Detailed
    } else if has("multi_ack") {
        AckMode::Multi
    } else {
        AckMode::Single
    };
    let sideband = has("side-band-64k");
    // The first flush ends the wants; a second one ends a batch of haves and
    // asks for acknowledgements. A request that stops after its wants (the
    // opening round of a shallow fetch) gets the shallow list and nothing else.
    let negotiating = flushes >= 2;
    if has("side-band") && !sideband {
        return Err(HttpError::bad_request("only side-band-64k is supported"));
    }

    let packs = app.packs.open(&repo.pool_id, &repo.packs).await?;
    let repo_name = repo.name.clone();
    let (fetch, packs) = load_sparse(app, &repo, packs, fetch).await?.map_err(|_| HttpError::bad_request("the sparse filter does not name a file of patterns"))?;
    // Only the round that ends with `done` sends a pack; a shallow one walks history first.
    let slot = if fetch.done || fetch.shallow.deepens() { Some(plan_slot(app, &repo_name).await?) } else { None };
    let (tx, rx) = mpsc::channel(4);
    let metrics = app.metrics.clone();
    let mut planning = Planning::new(slot, tx.clone());
    tokio::task::spawn_blocking(move || {
        let mut out = ChannelWriter::new(tx);
        let started = std::time::Instant::now();
        let result = respond_v0(&packs, &fetch, ack, sideband, negotiating, &mut planning, &mut out).and_then(|()| out.flush().map_err(io_error));
        finish_fetch(&metrics, &repo_name, result, &mut out, &planning, started);
    });
    Ok(Body::from_stream(ReceiverStream::new(rx)))
}

fn respond_v0(
    packs: &PackSet,
    fetch: &Fetch,
    ack: AckMode,
    sideband: bool,
    negotiating: bool,
    planning: &mut Planning,
    out: &mut ChannelWriter,
) -> Result<(), Error> {
    if let Some(missing) = fetch.wants.iter().find(|oid| !packs.contains(oid)) {
        return out.write_all(&error_response(&format!("not our ref {missing}"))).map_err(io_error);
    }
    let plan = match planning.shallow(packs, fetch) {
        Ok(plan) => plan,
        Err(Error::Request(message)) => return out.write_all(&error_response(&message)).map_err(io_error),
        Err(e) => return Err(e),
    };

    let mut head = Vec::new();
    if fetch.shallow.deepens() {
        for oid in &plan.shallow {
            pktline::write(&mut head, format!("shallow {oid}\n"));
        }
        for oid in &plan.unshallow {
            pktline::write(&mut head, format!("unshallow {oid}\n"));
        }
        pktline::flush(&mut head);
    }

    if !fetch.done && !negotiating {
        return out.write_all(&head).map_err(io_error);
    }

    let common: Vec<Oid> = fetch.haves.iter().copied().filter(|oid| packs.contains(oid)).collect();
    match ack {
        AckMode::Detailed => common.iter().for_each(|oid| pktline::write(&mut head, format!("ACK {oid} common\n"))),
        AckMode::Multi => common.iter().for_each(|oid| pktline::write(&mut head, format!("ACK {oid} continue\n"))),
        AckMode::Single => common.first().into_iter().for_each(|oid| pktline::write(&mut head, format!("ACK {oid}\n"))),
    }
    if !fetch.done {
        // More haves may follow; the pack is sent once the client says `done`.
        if ack == AckMode::Detailed {
            if let Some(oid) = common.last() {
                pktline::write(&mut head, format!("ACK {oid} ready\n"));
            }
        }
        if ack != AckMode::Single || common.is_empty() {
            pktline::write(&mut head, "NAK\n");
        }
        return out.write_all(&head).map_err(io_error);
    }
    match common.last() {
        Some(oid) if ack != AckMode::Single => pktline::write(&mut head, format!("ACK {oid}\n")),
        Some(_) => {}
        None => pktline::write(&mut head, "NAK\n"),
    }
    out.write_all(&head).and_then(|()| out.flush()).map_err(io_error)?;

    if !sideband {
        return write_pack(packs, fetch, &common, &plan, planning, false, out);
    }
    if let Err(e) = send_pack(packs, fetch, &common, &plan, planning, out) {
        out.hold(&error_band());
        return Err(e);
    }
    out.write_all(b"0000").map_err(io_error)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use axum::http::StatusCode;
    use strata_store::{CacheConfig, MemoryMetaStore, PackStore};

    use strata_git::Error;

    use std::io::Write;

    use super::{client_left, fetch_outcome, plan_slot, ChannelWriter};
    use crate::{App, Options};

    #[test]
    fn a_writer_counts_what_it_handed_over_and_holds_back_last_words() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let mut out = ChannelWriter::new(tx);
        out.write_all(b"0008ACK\n").unwrap();
        out.hold(b"0009last\n");
        assert!(rx.try_recv().is_err(), "nothing goes out before a flush");
        out.flush().unwrap();
        assert_eq!(&rx.try_recv().unwrap().unwrap()[..], b"0008ACK\n0009last\n");
        assert_eq!((out.sent, out.disconnected), (17, false));

        drop(rx);
        out.write_all(b"0008NAK\n").unwrap();
        assert!(out.flush().is_err());
        assert_eq!((out.sent, out.disconnected), (17, true), "bytes nobody took are not counted");
    }

    #[test]
    fn a_fetch_is_put_down_to_its_client_only_when_the_client_is_what_failed() {
        assert!(client_left(&Err(Error::Stopped), false));
        assert!(client_left(&Err(Error::Io("client disconnected".into())), true));
        // A read from object storage failed: ours, whatever the client did meanwhile.
        assert!(!client_left(&Err(Error::Io("reading packs/p.pack: not found".into())), false));
        assert!(!client_left(&Err(Error::Corrupt("bad delta".into())), true));
        assert!(!client_left(&Ok(()), true));

        assert_eq!(fetch_outcome(&Ok(()), false), "sent");
        assert_eq!(fetch_outcome(&Err(Error::Stopped), true), "aborted");
        assert_eq!(fetch_outcome(&Err(Error::Io("reading packs/p.pack: not found".into())), false), "error");
    }

    #[tokio::test]
    async fn a_fetch_waits_for_a_slot_and_is_refused_when_none_frees_up() {
        let packs = PackStore::new(Arc::new(object_store::memory::InMemory::new()), CacheConfig::default());
        let options = Options { max_fetch_plans: 1, fetch_queue: Duration::from_millis(100), ..Options::default() };
        let app = Arc::new(App::new(Arc::new(MemoryMetaStore::default()), packs, options));

        let first = plan_slot(&app, "team/repo").await.ok().expect("a slot is free");
        let refused = plan_slot(&app, "team/repo").await.expect_err("the only slot is taken");
        assert_eq!(refused.status, StatusCode::SERVICE_UNAVAILABLE);

        // A slot given back in time is taken by the fetch waiting for it.
        let waiting = tokio::spawn({
            let app = app.clone();
            async move { plan_slot(&app, "team/repo").await.is_ok() }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(first);
        assert!(waiting.await.unwrap());
    }
}
