use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use clap::{Parser, ValueEnum};
use object_store::local::LocalFileSystem;
use object_store::prefix::PrefixStore;
use object_store::ObjectStore;
use strata_server::{host_key, router, serve_ssh, spawn_background, warm, App, Metrics, Options, Role};
use strata_store::{open_meta, CacheConfig, PackStore};

#[derive(Parser)]
#[command(about = "Git server with separated storage and compute")]
struct Args {
    #[arg(long, env = "STRATA_LISTEN", default_value = "127.0.0.1:8080")]
    listen: SocketAddr,
    /// Holds the metadata (unless --meta is given) and the packs (unless --object-store is given).
    #[arg(long, env = "STRATA_DATA_DIR", default_value = "./data")]
    data_dir: PathBuf,
    /// Where refs and pack lists are stored, as a URL. Several nodes need a
    /// shared one: postgres://user:password@host/database or
    /// spanner://projects/<p>/instances/<i>/databases/<d>. A single node can
    /// use sqlite:///path/to/file [default: a SQLite file in --data-dir].
    #[arg(long, env = "STRATA_META", hide_env_values = true)]
    meta: Option<String>,
    /// Where packs are stored, as a URL: s3://bucket/prefix, gs://bucket/prefix,
    /// az://container/prefix or file:///path. Credentials come from the usual
    /// AWS_*, GOOGLE_* and AZURE_* environment variables.
    #[arg(long, env = "STRATA_OBJECT_STORE")]
    object_store: Option<String>,
    /// Also serve git over SSH, on this address (0.0.0.0:22, say). Clients
    /// are known by their keys, which the authorization hook is shown as
    /// "ssh_key" in place of "authorization".
    #[arg(long, env = "STRATA_SSH_LISTEN")]
    ssh_listen: Option<SocketAddr>,
    /// The SSH host key, in OpenSSH's format; made if it is not there. Every
    /// node behind one name needs the same one [default: ssh_host_key in --data-dir].
    #[arg(long, env = "STRATA_SSH_HOST_KEY")]
    ssh_host_key: Option<PathBuf>,
    /// Where clients reach this node over HTTP, as https://host. Addresses
    /// for large files (Git LFS) are made from it; needed for them to work
    /// for clients that came in over SSH.
    #[arg(long, env = "STRATA_PUBLIC_URL")]
    public_url: Option<String>,
    /// Create repositories on first push.
    #[arg(long)]
    auto_create: bool,
    /// The secret that may do anything, including issuing tokens. Without it,
    /// authentication is off: use that only on a trusted network.
    #[arg(long, env = "STRATA_ADMIN_TOKEN", hide_env_values = true)]
    admin_token: Option<String>,
    /// Let anyone fetch without credentials. Ignored with --authz-url.
    #[arg(long)]
    anonymous_read: bool,
    /// The application's authorization hook. Each git request is POSTed to it
    /// as {"path", "access", "authorization"}; it answers {"allow": true,
    /// "repo": "<id to serve>", "actor": "<who>"} or {"allow": false}.
    #[arg(long, env = "STRATA_AUTHZ_URL")]
    authz_url: Option<String>,
    /// Seconds to reuse an answer from the authorization hook: a revoked
    /// permission keeps working that long. 0 asks every time.
    #[arg(long, env = "STRATA_AUTHZ_CACHE_SECS", default_value_t = 10)]
    authz_cache_secs: u64,
    /// The application's push rules. Each push is POSTed to it before it is
    /// committed, as {"repo", "actor", "updates"}; it answers {"allow": true}
    /// or {"allow": false, "message": "..."}.
    #[arg(long, env = "STRATA_PRE_RECEIVE_URL")]
    pre_receive_url: Option<String>,
    /// Sent to both hooks as a Bearer token, so that they know who is asking.
    #[arg(long, env = "STRATA_HOOK_SECRET", hide_env_values = true)]
    hook_secret: Option<String>,
    /// Seconds to keep events in the feed at /api/events.
    #[arg(long, default_value_t = 604800)]
    event_retention_secs: u64,
    /// Where incoming packs are spooled while they are validated [default: the system temp directory].
    #[arg(long, env = "STRATA_SCRATCH_DIR")]
    scratch_dir: Option<PathBuf>,
    /// Compact a repository once a push leaves it with this many packs.
    #[arg(long, default_value_t = 8)]
    compact_at: usize,
    /// Hold a push back until compaction has caught up, once a repository has this many packs (0: never).
    #[arg(long, default_value_t = 64)]
    wait_at: usize,
    /// Compact a repository at once when a push brings this many objects and nothing in it has bitmaps yet (0: never).
    #[arg(long, default_value_t = 20000)]
    bitmaps_from: usize,
    /// Keep objects no ref reaches when a whole repository is rewritten.
    #[arg(long)]
    no_prune: bool,
    /// Seconds to keep packs that compaction replaced, so requests reading them can finish.
    #[arg(long, default_value_t = 3600)]
    gc_grace_secs: u64,
    /// Seconds before a stored pack that was never committed is deleted. Must
    /// exceed the longest push or compaction.
    #[arg(long, default_value_t = 86400)]
    orphan_grace_secs: u64,
    /// Fetches planned at once, at most; more wait for a slot [default: the number of CPUs].
    #[arg(long, env = "STRATA_MAX_FETCH_PLANS")]
    max_fetch_plans: Option<usize>,
    /// Seconds a fetch waits for a slot to be planned in before it is refused with 503.
    #[arg(long, default_value_t = 120)]
    fetch_queue_secs: u64,
    /// Show a push only the refs written within this many seconds (and the
    /// one HEAD points at) instead of every ref. Refs left out can then only
    /// be fast-forwarded; see the README [default: every ref].
    #[arg(long, env = "STRATA_PUSH_REFS_RECENT_SECS")]
    push_refs_recent_secs: Option<u64>,
    /// Memory for cached pack blocks, in MiB.
    #[arg(long, env = "STRATA_BLOCK_CACHE_MB", default_value_t = 1024)]
    block_cache_mb: u64,
    /// Memory for cached commits, trees and small blobs, in MiB.
    #[arg(long, env = "STRATA_OBJECT_CACHE_MB", default_value_t = 256)]
    object_cache_mb: u64,
    /// Memory for loaded pack indexes, commit-graphs and bitmaps, in MiB.
    #[arg(long, env = "STRATA_INDEX_CACHE_MB", default_value_t = 2048)]
    index_cache_mb: u64,
    /// What this node does: answer requests and do the background work
    /// (compaction, sweeping) [all], answer requests only [serve], or do the
    /// background work, for nodes that serve [maintain].
    #[arg(long, env = "STRATA_ROLE", value_enum, default_value_t = RoleArg::All)]
    role: RoleArg,
    /// Before listening, load the pack indexes of this many repositories,
    /// those pushed to last first, so that the first requests after a start
    /// do not wait for them. Not on a node with --role maintain.
    #[arg(long, env = "STRATA_WARM_REPOS", default_value_t = 16)]
    warm_repos: usize,
    /// Seconds to spend on --warm-repos at most before listening anyway.
    #[arg(long, env = "STRATA_WARM_SECS", default_value_t = 30)]
    warm_secs: u64,
}

#[derive(Clone, Copy, ValueEnum)]
enum RoleArg {
    All,
    Serve,
    Maintain,
}

fn open_object_store(args: &Args) -> anyhow::Result<Arc<dyn ObjectStore>> {
    let Some(location) = &args.object_store else {
        let dir = args.data_dir.join("objects");
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        return Ok(Arc::new(LocalFileSystem::new_with_prefix(&dir)?));
    };
    let url = url::Url::parse(location).with_context(|| format!("parsing {location}"))?;
    // The cloud builders take their settings as lower-case keys.
    let settings = std::env::vars()
        .filter(|(key, _)| ["AWS_", "GOOGLE_", "AZURE_"].iter().any(|prefix| key.starts_with(prefix)))
        .map(|(key, value)| (key.to_ascii_lowercase(), value));
    let (store, prefix) = object_store::parse_url_opts(&url, settings).with_context(|| format!("opening {location}"))?;
    Ok(Arc::new(PrefixStore::new(store, prefix)))
}

fn main() -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    let result = runtime.block_on(run());
    // A compaction may still be running on a blocking thread. It is not
    // waited for: its lease was let go of when the stop began, and what it
    // wrote and never committed is swept up like any other orphan.
    runtime.shutdown_timeout(Duration::from_secs(1));
    result
}

async fn run() -> anyhow::Result<()> {
    // Colours only where someone is looking: not in a file or a container's log.
    tracing_subscriber::fmt().with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout())).init();
    // Two TLS backends are linked in (by different dependencies); the HTTP
    // and gRPC clients need to be told which one to use.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let args = Args::parse();
    if let Some(url) = &args.public_url {
        // Clients are sent to it for large files and bundles.
        let parsed = url::Url::parse(url).ok();
        anyhow::ensure!(
            parsed.is_some_and(|parsed| {
                matches!(parsed.scheme(), "http" | "https")
                    && parsed.host_str().is_some_and(|host| !host.is_empty())
                    && parsed.query().is_none()
                    && parsed.fragment().is_none()
                    && parsed.username().is_empty()
                    && parsed.password().is_none()
            }),
            "--public-url must be an http(s) URL with a host and no query, such as https://git.example.com"
        );
    }

    std::fs::create_dir_all(&args.data_dir).with_context(|| format!("creating {}", args.data_dir.display()))?;
    let metrics = Arc::new(Metrics::new());
    let packs = PackStore::new(
        metrics.metered_store(open_object_store(&args)?),
        CacheConfig {
            block_cache_bytes: args.block_cache_mb << 20,
            object_cache_bytes: args.object_cache_mb << 20,
            index_cache_bytes: args.index_cache_mb << 20,
            ..CacheConfig::default()
        },
    );
    if args.admin_token.is_none() {
        // With a hook deciding git access, an open management API would be a way around it.
        anyhow::ensure!(args.authz_url.is_none(), "--authz-url needs --admin-token: the management API would be open to anyone");
        tracing::warn!("no admin token configured: authentication is OFF and every request is allowed");
    }
    let defaults = Options::default();
    let options = Options {
        auto_create: args.auto_create,
        scratch_dir: args.scratch_dir.unwrap_or_else(std::env::temp_dir),
        compact_at: args.compact_at,
        bitmaps_from: args.bitmaps_from,
        wait_at: args.wait_at,
        prune: !args.no_prune,
        gc_grace: Duration::from_secs(args.gc_grace_secs),
        orphan_grace: Duration::from_secs(args.orphan_grace_secs),
        admin_token: args.admin_token,
        anonymous_read: args.anonymous_read,
        authz_url: args.authz_url,
        authz_cache: Duration::from_secs(args.authz_cache_secs),
        pre_receive_url: args.pre_receive_url,
        hook_secret: args.hook_secret,
        public_url: args.public_url.map(|url| url.trim_end_matches('/').to_string()),
        event_retention: Duration::from_secs(args.event_retention_secs),
        max_fetch_plans: args.max_fetch_plans.unwrap_or(defaults.max_fetch_plans),
        fetch_queue: Duration::from_secs(args.fetch_queue_secs),
        push_refs_recent: args.push_refs_recent_secs.map(Duration::from_secs),
        role: match args.role {
            RoleArg::All => Role::All,
            RoleArg::Serve => Role::Serve,
            RoleArg::Maintain => Role::Maintain,
        },
    };
    if options.role == Role::Serve {
        tracing::info!("serving only: compaction and sweeping are left to nodes with --role maintain");
    }
    let meta = match &args.meta {
        Some(location) => open_meta(location).await,
        None => open_meta(&args.data_dir.join("meta.sqlite").to_string_lossy()).await,
    }
    .context("opening the metadata store")?;
    let app = Arc::new(App::with_metrics(meta, packs, options, metrics));
    spawn_background(app.clone(), Duration::from_secs(60));

    // On a signal to stop, no new connections are taken and requests in
    // flight are let finish: what a rolling update needs of a node.
    let (stopping, stopped) = tokio::sync::watch::channel(false);
    let wait = |mut stopped: tokio::sync::watch::Receiver<bool>| async move {
        let _ = stopped.wait_for(|stop| *stop).await;
    };
    let stopper = app.clone();
    let stopped_maintenance = tokio::spawn(async move {
        stop_signal().await;
        let _ = stopping.send(true);
        // At once, not after the requests in flight: a platform that stops
        // nodes gives them seconds, and another node can take over meanwhile.
        stopper.stop_maintenance().await;
    });

    // Before listening, on either protocol: a platform sends traffic to a node once it listens.
    if app.options.role != Role::Maintain {
        // Told to stop meanwhile: stop, rather than finish loading for nothing.
        tokio::select! {
            _ = warm(&app, args.warm_repos, Duration::from_secs(args.warm_secs)) => {}
            _ = wait(stopped.clone()) => {}
        }
    }
    let ssh = match args.ssh_listen {
        None => None,
        Some(address) => {
            let key = host_key(&args.ssh_host_key.unwrap_or_else(|| args.data_dir.join("ssh_host_key")))?;
            let listener = tokio::net::TcpListener::bind(address).await.with_context(|| format!("listening for SSH on {address}"))?;
            tracing::info!("listening on ssh://{}", listener.local_addr()?);
            Some(tokio::spawn(serve_ssh(app.clone(), listener, key, wait(stopped.clone()))))
        }
    };
    let listener = tokio::net::TcpListener::bind(args.listen).await?;
    tracing::info!("listening on http://{}", listener.local_addr()?);
    axum::serve(listener, router(app)).with_graceful_shutdown(wait(stopped)).await?;
    if let Some(ssh) = ssh {
        ssh.await??;
    }
    // The leases are let go of before the process ends, if the metadata store answers in time.
    if tokio::time::timeout(Duration::from_secs(5), stopped_maintenance).await.is_err() {
        tracing::warn!("gave up letting go of maintenance leases; they expire on their own");
    }
    tracing::info!("stopped");
    Ok(())
}

async fn stop_signal() {
    let interrupt = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("a signal handler can be installed");
        tokio::select! {
            _ = interrupt => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = interrupt.await;
    tracing::info!("stopping: finishing the requests in flight");
}
