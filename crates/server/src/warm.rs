//! Loading the indexes of busy repositories before a node takes requests.
//!
//! A node starts with nothing loaded. The first requests for a large
//! repository would each wait for its pack indexes, commit-graphs and
//! bitmaps to come down from object storage, which for millions of objects
//! takes seconds: long enough, right after a rolling update, for callers with
//! short timeouts to give up. Loading them first moves that wait to before
//! the node listens, where the platform's start-up check covers it.

use std::collections::HashMap;
use std::time::Duration;

use strata_store::RefScope;

use crate::App;

/// Pages of the event feed read at most to find the busy repositories.
const FEED_PAGES: usize = 50;
const FEED_PAGE: usize = 1000;

/// The repositories to load first: those named last in the event feed, then
/// any others, up to `count`.
async fn busiest(app: &App, count: usize) -> anyhow::Result<Vec<String>> {
    // Where in the feed each repository was named last.
    let mut last_seen: HashMap<String, usize> = HashMap::new();
    let mut cursor: Option<String> = None;
    let mut position = 0usize;
    for _ in 0..FEED_PAGES {
        let events = app.meta.list_events(cursor.as_deref(), FEED_PAGE).await?;
        for event in &events {
            last_seen.insert(event.repo.clone(), position);
            position += 1;
        }
        match events.last() {
            Some(last) if events.len() == FEED_PAGE => cursor = Some(last.cursor.clone()),
            _ => break,
        }
    }
    let mut ranked: Vec<(usize, String)> = last_seen.into_iter().map(|(repo, at)| (at, repo)).collect();
    ranked.sort_unstable_by(|a, b| b.cmp(a));
    let mut chosen: Vec<String> = ranked.into_iter().map(|(_, repo)| repo).take(count).collect();
    if chosen.len() < count {
        for repo in app.meta.list_repos().await? {
            if chosen.len() >= count {
                break;
            }
            if !chosen.contains(&repo) {
                chosen.push(repo);
            }
        }
    }
    Ok(chosen)
}

/// Loads the packs of up to `count` repositories, busiest first, giving up
/// after `budget`. Returns how many repositories were loaded. Failures are
/// told and otherwise ignored: requests load what they need anyway.
pub async fn warm(app: &App, count: usize, budget: Duration) -> usize {
    if count == 0 || budget.is_zero() {
        return 0;
    }
    let started = std::time::Instant::now();
    let mut loaded = 0;
    let work = async {
        let repos = match busiest(app, count).await {
            Ok(repos) => repos,
            Err(e) => {
                tracing::warn!("not loading repositories ahead: finding the busy ones failed: {e:#}");
                return;
            }
        };
        for name in repos {
            let repo = match app.meta.get_repo(&name, &RefScope::none()).await {
                Ok(Some(repo)) => repo,
                Ok(None) => continue,
                Err(e) => {
                    tracing::warn!(repo = name, "not loading the repository ahead: {e}");
                    continue;
                }
            };
            match app.packs.open_each(&repo.pool_id, &repo.packs).await {
                Ok(_) => loaded += 1,
                Err(e) => tracing::warn!(repo = name, "not loading the repository ahead: {e:#}"),
            }
        }
    };
    if tokio::time::timeout(budget, work).await.is_err() {
        tracing::warn!(loaded, "stopped loading repositories ahead: out of time");
    }
    let [_, _, (_, index_bytes)] = app.packs.cache_bytes();
    tracing::info!(repositories = loaded, index_mb = index_bytes >> 20, took = ?started.elapsed(), "loaded repositories ahead");
    loaded
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use strata_store::{CacheConfig, MemoryMetaStore, MetaStore, PackStore, Txn};

    use crate::{App, Options};

    #[tokio::test]
    async fn the_repositories_named_last_in_the_feed_come_first() {
        let meta = Arc::new(MemoryMetaStore::default());
        let packs = PackStore::new(Arc::new(object_store::memory::InMemory::new()), CacheConfig::default());
        for name in ["quiet", "a", "b"] {
            meta.create_repo(name).await.unwrap();
        }
        for name in ["a", "b", "a"] {
            let txn = Txn { event: Some("{}".into()), ..Txn::default() };
            meta.commit(name, txn).await.unwrap();
        }
        let app = App::new(meta, packs, Options::default());
        assert_eq!(super::busiest(&app, 2).await.unwrap(), ["a", "b"]);
        assert_eq!(super::busiest(&app, 3).await.unwrap(), ["a", "b", "quiet"]);
        // Repositories without packs load in no time; they count all the same.
        assert_eq!(super::warm(&app, 3, std::time::Duration::from_secs(5)).await, 3);
        assert_eq!(super::warm(&app, 0, std::time::Duration::from_secs(5)).await, 0);
    }
}
