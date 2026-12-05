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

use std::collections::BTreeMap;

use axum::body::Body;
use axum::http::{header, StatusCode};
use axum::response::Response;
use bytes::Bytes;
use strata_git::pktline;
use strata_git::Oid;
use strata_store::RepoState;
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

/// The pack of `repo` that can be handed out as a bundle, if any: the
/// newest one with a header.
async fn bundled_pack(app: &App, repo: &RepoState) -> Result<Option<String>, HttpError> {
    for pack_id in repo.packs.iter().rev() {
        if app.packs.bundle_header(&repo.pool_id, pack_id).await?.is_some() {
            return Ok(Some(pack_id.clone()));
        }
    }
    Ok(None)
}

/// The answer to `command=bundle-uri`: where the repository's bundle is, if
/// it has one and there is a URL for it. `base`: where its HTTP URLs start,
/// as the client reached it (`None` when it came another way, as over SSH,
/// and no public URL is set).
pub(crate) async fn advertise(app: &App, name: &str, base: Option<&str>) -> Result<Vec<u8>, HttpError> {
    let mut out = Vec::new();
    let repo = app.meta.get_repo(name, &strata_store::RefScope::none()).await?.ok_or_else(HttpError::not_found)?;
    if let (Some(base), Some(pack_id)) = (base, bundled_pack(app, &repo).await?) {
        pktline::write(&mut out, "bundle.version=1\n");
        pktline::write(&mut out, "bundle.mode=all\n");
        pktline::write(&mut out, format!("bundle.pack.uri={base}/{name}.git/bundle/{pack_id}\n"));
    }
    pktline::flush(&mut out);
    Ok(out)
}

/// `GET /<repo>.git/bundle/<pack>`: a pack with its bundle header in front.
/// Any of the repository's packs with a header, listed or not: one replaced
/// since a client was pointed at it stays readable until it is swept.
pub(crate) async fn serve(app: &App, name: &str, pack_id: &str) -> Result<Response, HttpError> {
    if pack_id.is_empty() || !pack_id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(HttpError::not_found());
    }
    let repo = app.meta.get_repo(name, &strata_store::RefScope::none()).await?.ok_or_else(HttpError::not_found)?;
    let gone = || HttpError::new(StatusCode::NOT_FOUND, "this bundle is no longer here");
    let header = app.packs.bundle_header(&repo.pool_id, pack_id).await?.ok_or_else(gone)?;
    let pack = app.packs.pack_get(&repo.pool_id, pack_id).await?.ok_or_else(gone)?;
    let size = header.len() as u64 + pack.meta.size;
    app.metrics.bundle_bytes.inc_by(size);
    let body = tokio_stream::once(Ok::<Bytes, object_store::Error>(header)).chain(pack.into_stream());
    Ok(Response::builder()
        .header(header::CONTENT_TYPE, "application/x-git-bundle")
        .header(header::CONTENT_LENGTH, size)
        .body(Body::from_stream(body))
        .expect("static headers are valid"))
}
