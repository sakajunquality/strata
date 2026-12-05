//! Clones that start from a bundle (git's `bundle-uri`).
//!
//! A clone of a large repository mostly asks for everything. A pack that a
//! pruning compaction wrote holds exactly that, as of when it was written:
//! everything its repository's refs reached, and nothing else. Put a header
//! naming those refs in front of it, and it is a git bundle. Clients that
//! ask (protocol v2's `bundle-uri` command, which git sends when
//! `transfer.bundleURI` is set) are pointed at it, download it as a plain
//! file, and then fetch only what was pushed since. No pack is planned or
//! written for them, and the download is a copy from object storage.

use std::collections::{BTreeMap, BinaryHeap, HashSet};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, StatusCode};
use axum::response::Response;
use bytes::Bytes;
use strata_git::{pktline, walk, ObjectSource, Oid, PackSet};
use strata_store::{RefScope, RepoState};
use tokio_stream::StreamExt;

use crate::{App, HttpError};

/// A bundle header naming `refs`, and HEAD if it points at one of them.
pub(crate) fn header(refs: &BTreeMap<String, Oid>, head: &str) -> Bytes {
    let mut out = String::from("# v2 git bundle\n");
    if let Some(oid) = refs.get(head) {
        out.push_str(&format!("{oid} HEAD\n"));
    }
    for (name, oid) in refs {
        out.push_str(&format!("{oid} {name}\n"));
    }
    out.push('\n');
    Bytes::from(out)
}

/// How far back the check that a bundle is still current looks: commits
/// further back than this before the oldest tip it is looking for, and that
/// tip counts as gone. Commit dates can be out of order by about this much.
const DATE_SLACK_SECS: i64 = 24 * 60 * 60;

/// At most this many commits are read to decide that a bundle is current;
/// past it, the bundle is not offered.
const MAX_CHECK_COMMITS: usize = 1_000_000;

/// The ids a bundle header names, HEAD's line left out.
fn header_tips(header: &[u8]) -> Option<Vec<Oid>> {
    let text = std::str::from_utf8(header).ok()?;
    let mut lines = text.lines();
    (lines.next()? == "# v2 git bundle").then_some(())?;
    let mut tips = Vec::new();
    for line in lines.take_while(|line| !line.is_empty()) {
        let (oid, name) = line.split_once(' ')?;
        if name != "HEAD" {
            tips.push(Oid::from_hex(oid)?);
        }
    }
    Some(tips)
}

/// Whether everything `tips` (none of them a current ref) reach is still reachable from `refs`: if a
/// branch was deleted or force-pushed away since the bundle was made, what
/// only it reached must not be handed to whoever clones next.
fn still_reachable(packs: &PackSet, tips: &[Oid], refs: &[Oid]) -> strata_git::Result<bool> {
    let current: HashSet<&Oid> = refs.iter().collect();
    let mut missing: HashSet<Oid> = HashSet::new();
    for tip in tips.iter().filter(|tip| !current.contains(tip)) {
        // A tag object or anything but a commit that no ref names any more is gone.
        if packs.commit(tip)?.is_none() {
            return Ok(false);
        }
        missing.insert(*tip);
    }
    if missing.is_empty() {
        return Ok(true);
    }
    let mut oldest = i64::MAX;
    for tip in &missing {
        oldest = oldest.min(packs.commit(tip)?.map_or(i64::MIN, |c| c.time));
    }
    let cutoff = oldest.saturating_sub(DATE_SLACK_SECS);
    let mut seen = HashSet::new();
    let mut queue = BinaryHeap::new();
    for tip in walk::commit_tips(packs, refs)? {
        if seen.insert(tip) {
            if let Some(info) = packs.commit(&tip)? {
                queue.push((info.time, tip));
            }
        }
    }
    while let Some((time, oid)) = queue.pop() {
        if time < cutoff || seen.len() > MAX_CHECK_COMMITS {
            return Ok(false);
        }
        if missing.remove(&oid) && missing.is_empty() {
            return Ok(true);
        }
        let Some(commit) = packs.commit(&oid)? else { continue };
        for parent in commit.parents {
            if seen.insert(parent) {
                if let Some(info) = packs.commit(&parent)? {
                    queue.push((info.time, parent));
                }
            }
        }
    }
    Ok(missing.is_empty())
}

/// Decisions of [`still_reachable`], by pool, bundle pack and the version of
/// the refs they were made against; each made once, by whichever request
/// comes first, while the others wait for it.
pub(crate) type BundleChecks = moka::sync::Cache<(String, String, u64), Arc<tokio::sync::OnceCell<bool>>>;

pub(crate) fn bundle_checks() -> BundleChecks {
    moka::sync::Cache::builder().max_capacity(10_000).time_to_live(std::time::Duration::from_secs(3600)).build()
}

/// The pack of `repo` that can be handed out as a bundle, if any: the
/// newest one with a header, as long as what it holds is all still
/// reachable. With `only`, nothing unless that is the one. `repo` must have
/// every ref.
async fn current_bundle(app: &App, repo: &RepoState, only: Option<&str>) -> Result<Option<(String, Bytes)>, HttpError> {
    let mut found = None;
    for pack_id in repo.packs.iter().rev() {
        if let Some(header) = app.packs.bundle_header(&repo.pool_id, pack_id).await? {
            found = Some((pack_id.clone(), header));
            break;
        }
    }
    let Some((pack_id, header)) = found else { return Ok(None) };
    if only.is_some_and(|only| only != pack_id) {
        return Ok(None);
    }
    let Some(tips) = header_tips(&header) else { return Ok(None) };
    let refs: Vec<Oid> = repo.refs.values().copied().collect();
    let current: HashSet<&Oid> = refs.iter().collect();
    // Usually every ref the bundle names is where it was, or most are: only
    // the others need looking at.
    let moved: Vec<Oid> = tips.into_iter().filter(|tip| !current.contains(tip)).collect();
    if moved.is_empty() {
        return Ok(Some((pack_id, header)));
    }
    let key = (repo.pool_id.clone(), pack_id.clone(), repo.refs_version);
    let decision = app.bundle_checks.get_with(key, Default::default);
    if let Some(decided) = decision.get() {
        return Ok(decided.then_some((pack_id, header)));
    }
    let packs = app.packs.open(&repo.pool_id, &repo.packs).await?;
    let slots = app.fetch_plans.clone();
    let (name, id) = (repo.name.clone(), pack_id.clone());
    // On a task of its own, so that a client hanging up neither stops the
    // check halfway (and has the next one start over) nor frees its slot
    // while the walk goes on.
    let check = tokio::spawn(async move {
        decision
            .get_or_try_init(|| async move {
                // A walk like a fetch's planning, and as many at once as those.
                let slot = slots.acquire_owned().await?;
                let current = tokio::task::spawn_blocking(move || {
                    let _slot = slot;
                    still_reachable(&packs, &moved, &refs)
                })
                .await??;
                if !current {
                    tracing::info!(repo = name, pack = id, "not offering the bundle: it holds history no ref reaches now, or more than could be checked");
                }
                anyhow::Ok(current)
            })
            .await
            .copied()
    });
    let decided = check.await.map_err(anyhow::Error::from)??;
    Ok(decided.then_some((pack_id, header)))
}

/// The answer to `command=bundle-uri`: where the repository's bundle is, if
/// it has one. `prefix`: what its URI starts with, `bundle` to be taken
/// relative to the URL the client fetches from, or an absolute URL; `None`
/// when there is no way for the client to download it.
pub(crate) async fn advertise(app: &App, repo: &str, prefix: Option<&str>) -> Result<Vec<u8>, HttpError> {
    let mut out = Vec::new();
    if let Some(prefix) = prefix {
        let state = app.meta.get_repo(repo, &RefScope::All).await?.ok_or_else(HttpError::not_found)?;
        if let Some((pack_id, _)) = current_bundle(app, &state, None).await? {
            pktline::write(&mut out, "bundle.version=1\n");
            pktline::write(&mut out, "bundle.mode=all\n");
            pktline::write(&mut out, format!("bundle.pack.uri={prefix}/{pack_id}\n"));
        }
    }
    pktline::flush(&mut out);
    Ok(out)
}

/// `GET <repo>/bundle/<pack>`: a pack with its bundle header in front, while
/// it is the repository's current bundle. One replaced since (by a newer
/// one, or because what it holds is no longer all reachable) is not found,
/// and git then fetches as it would have without it.
pub(crate) async fn serve(app: &App, repo: &str, pack_id: &str) -> Result<Response, HttpError> {
    let gone = || HttpError::new(StatusCode::NOT_FOUND, "this bundle is no longer current");
    if pack_id.is_empty() || !pack_id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(gone());
    }
    let state = app.meta.get_repo(repo, &RefScope::All).await?.ok_or_else(HttpError::not_found)?;
    let (_, header) = current_bundle(app, &state, Some(pack_id)).await?.ok_or_else(gone)?;
    let pack = app.packs.pack_get(&state.pool_id, pack_id).await?.ok_or_else(gone)?;
    // The check was against the refs as they were when this request came:
    // if any has moved since, or the pack was replaced, start over instead.
    let now = app.meta.get_repo(repo, &RefScope::none()).await?.ok_or_else(HttpError::not_found)?;
    if now.refs_version != state.refs_version || !now.packs.iter().any(|id| id == pack_id) {
        return Err(gone());
    }
    let size = header.len() as u64 + pack.meta.size;
    let sent = app.metrics.bundle_bytes.clone();
    let body = tokio_stream::once(Ok::<Bytes, object_store::Error>(header)).chain(pack.into_stream()).map(move |chunk| {
        if let Ok(bytes) = &chunk {
            sent.inc_by(bytes.len() as u64);
        }
        chunk
    });
    Ok(Response::builder()
        .header(header::CONTENT_TYPE, "application/x-git-bundle")
        // It may stop being served at any moment: no copy kept on the way may stand in for it.
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::CONTENT_LENGTH, size)
        .body(Body::from_stream(body))
        .expect("static headers are valid"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_header_reads_back_as_its_tips() {
        let (a, b) = (Oid::from_hex("a".repeat(40)).unwrap(), Oid::from_hex("b".repeat(40)).unwrap());
        let refs = BTreeMap::from([("refs/heads/main".to_string(), a), ("refs/tags/v1".to_string(), b)]);
        let header = header(&refs, "refs/heads/main");
        assert!(header.starts_with(format!("# v2 git bundle\n{a} HEAD\n").as_bytes()));
        assert!(header.ends_with(b"\n\n"));
        assert_eq!(header_tips(&header), Some(vec![a, b]));
        assert_eq!(header_tips(b"# v3 git bundle\n\n"), None);
    }
}
