use std::{env, net::SocketAddr, path::PathBuf, process::ExitCode, sync::Arc};
use youtube_raw_search::{
    AdminState, MutationStore, Publisher, PublisherPaths, RawSearchEngine, ReloadableEngine,
    accelerate_generation, admin_router, build_index, reencode_generation, slice_corpus,
};
use youtube_search_service::{SearchBackend, ServerConfig};

const USAGE: &str = "usage: youtube-raw-search build <chunks.jsonl> <channels.jsonl> <index-dir> | accelerate <index-dir> | reencode <index-dir> <new-index-dir> | serve [index-dir] | serve-mutable | slice <input.jsonl> <output.jsonl> <max-videos>";
const DEFAULT_BIND: &str = "[::]:8108";

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .json()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "youtube_raw_search=info".into()),
        )
        .init();
    // Before the runtime starts its threads, so every one of them allocates
    // under the same limits.
    let serving = matches!(
        env::args().nth(1).as_deref(),
        Some("serve" | "serve-mutable")
    );
    if serving {
        let bounded = youtube_raw_search::bound_heap_retention();
        tracing::info!(bounded, "configured reader heap retention");
    }
    let result = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(Box::<dyn std::error::Error>::from)
        .and_then(|runtime| {
            runtime.block_on(async {
                if serving {
                    youtube_raw_search::trim_heap_in_background()?;
                }
                run().await
            })
        });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(%error, "raw search experiment failed");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args().skip(1);
    match args.next().as_deref() {
        Some("--help" | "-h") => println!("{USAGE}"),
        Some("build") => {
            let chunks = required_path(args.next(), "chunks JSONL path")?;
            let channels = required_path(args.next(), "channels JSONL path")?;
            let index = required_path(args.next(), "index directory")?;
            youtube_raw_search::retain_build_page_cache();
            let report = build_index(&chunks, &channels, &index)?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Some("accelerate") => {
            let index = required_path(args.next(), "index directory")?;
            accelerate_generation(&index)?;
        }
        Some("reencode") => {
            let source = required_path(args.next(), "index directory")?;
            let output = required_path(args.next(), "new index directory")?;
            youtube_raw_search::retain_build_page_cache();
            let report = reencode_generation(&source, &output)?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Some("serve") => {
            let index_path = args
                .next()
                .map(PathBuf::from)
                .or_else(|| env::var_os("RAW_SEARCH_INDEX_PATH").map(PathBuf::from))
                .unwrap_or_else(|| PathBuf::from("/data/index"));
            let bind = env::var("RAW_SEARCH_BIND")
                .unwrap_or_else(|_| DEFAULT_BIND.to_string())
                .parse::<SocketAddr>()?;
            let api_key = env::var("RAW_SEARCH_API_KEY").ok();
            let engine = RawSearchEngine::open(&index_path)?;
            youtube_search_service::serve(
                ServerConfig {
                    bind,
                    api_key,
                    raw_route: true,
                    max_concurrent_searches: max_concurrent_searches()?,
                },
                Arc::new(engine),
            )
            .await?;
        }
        Some("serve-mutable") => {
            serve_mutable().await?;
        }
        Some("slice") => {
            let input = required_path(args.next(), "input JSONL path")?;
            let output = required_path(args.next(), "output JSONL path")?;
            let max_videos = args
                .next()
                .ok_or("missing maximum video count")?
                .parse::<usize>()?;
            let report = slice_corpus(&input, &output, max_videos)?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        _ => {
            return Err(USAGE.into());
        }
    }
    Ok(())
}

async fn serve_mutable() -> Result<(), Box<dyn std::error::Error>> {
    let bind = env::var("RAW_SEARCH_BIND")
        .unwrap_or_else(|_| DEFAULT_BIND.to_string())
        .parse::<SocketAddr>()?;
    let base_index = env_path("RAW_SEARCH_INDEX_PATH", "/data/index");
    let state_directory = env_path("RAW_SEARCH_STATE_DIRECTORY", "/data/mutable");
    let publisher = Arc::new(Publisher::new(PublisherPaths {
        base_chunks_gzip: required_env_path("RAW_SEARCH_BASE_CHUNKS_GZIP")?,
        base_channels_gzip: required_env_path("RAW_SEARCH_BASE_CHANNELS_GZIP")?,
        base_index,
        state_directory: state_directory.clone(),
    }));
    tracing::info!("opening raw mutation store");
    let store = Arc::new(MutationStore::open(
        &env::var_os("RAW_SEARCH_MUTATION_DB")
            .map(PathBuf::from)
            .unwrap_or_else(|| state_directory.join("mutations.sqlite3")),
    )?);
    tracing::info!("opening active raw generation");
    let (active_engine, active_sequence) = publisher.open_active_generation(&store)?;
    tracing::info!(active_sequence, "active raw generation opened");
    let engine = Arc::new(ReloadableEngine::new(active_engine, active_sequence));
    let admin = AdminState::new(
        Arc::clone(&engine),
        store,
        publisher,
        env::var("RAW_SEARCH_ADMIN_API_KEY")
            .map_err(|_| "RAW_SEARCH_ADMIN_API_KEY is required for serve-mutable")?,
    )?;
    let search_backend: Arc<dyn SearchBackend> = engine;
    let search_config = ServerConfig {
        bind,
        api_key: env::var("RAW_SEARCH_API_KEY").ok(),
        raw_route: true,
        max_concurrent_searches: max_concurrent_searches()?,
    };
    let app = youtube_search_service::router(&search_config, search_backend, admin_router(admin));
    let listener = tokio::net::TcpListener::bind(bind).await?;
    tracing::info!(%bind, active_sequence, "mutable raw search ready");
    youtube_search_service::serve_router(listener, app).await?;
    Ok(())
}

fn env_path(name: &str, default: &str) -> PathBuf {
    env::var_os(name)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(default))
}

fn required_env_path(name: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    env::var_os(name)
        .map(PathBuf::from)
        .ok_or_else(|| format!("{name} is required for serve-mutable").into())
}

fn required_path(value: Option<String>, name: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    value
        .map(PathBuf::from)
        .ok_or_else(|| format!("missing {name}").into())
}

/// RAW_SEARCH_MAX_CONCURRENT_SEARCHES, defaulting to one search at a time.
fn max_concurrent_searches() -> Result<usize, Box<dyn std::error::Error>> {
    Ok(parse_max_concurrent_searches(
        env::var("RAW_SEARCH_MAX_CONCURRENT_SEARCHES")
            .ok()
            .as_deref(),
    )?)
}

fn parse_max_concurrent_searches(value: Option<&str>) -> Result<usize, String> {
    let Some(value) = value else {
        return Ok(youtube_search_service::DEFAULT_MAX_CONCURRENT_SEARCHES);
    };
    match value.parse::<usize>() {
        Ok(searches @ 1..=youtube_search_service::MAX_CONCURRENT_SEARCHES_LIMIT) => Ok(searches),
        _ => Err(format!(
            "RAW_SEARCH_MAX_CONCURRENT_SEARCHES must be 1-{}, got {value}",
            youtube_search_service::MAX_CONCURRENT_SEARCHES_LIMIT
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::parse_max_concurrent_searches;

    #[test]
    fn concurrent_search_limit_defaults_to_one_and_rejects_out_of_range() {
        assert_eq!(parse_max_concurrent_searches(None), Ok(1));
        assert_eq!(parse_max_concurrent_searches(Some("2")), Ok(2));
        assert_eq!(parse_max_concurrent_searches(Some("16")), Ok(16));
        for invalid in ["0", "17", "-1", "two", ""] {
            assert!(
                parse_max_concurrent_searches(Some(invalid)).is_err(),
                "{invalid}"
            );
        }
    }

    use super::DEFAULT_BIND;
    use std::net::{IpAddr, SocketAddr};

    #[test]
    fn default_bind_accepts_fly_private_ipv6() {
        let bind: SocketAddr = DEFAULT_BIND.parse().unwrap();
        assert_eq!(bind.ip(), IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED));
        assert_eq!(bind.port(), 8108);
    }
}
