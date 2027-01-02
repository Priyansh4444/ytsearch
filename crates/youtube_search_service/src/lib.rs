use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    middleware,
    response::{IntoResponse, Response},
    routing::get,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    fs,
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};
use tokio::sync::Semaphore;

mod activity;
mod json;
use activity::Activity;
use json::serialize_response;

const TRANSCRIPT_COLLECTION: &str = "youtube_transcript_chunks";
const CHANNEL_COLLECTION: &str = "youtube_youtubers";
const MAX_CACHE_TTL_SECONDS: u64 = 300;
// A Raw search can fault and score a large posting list. Letting timed-out
// clients leave four uncancellable spawn_blocking searches behind exceeded a
// 2 GiB Machine before broad searches used bounded per-video slots, so the
// default serializes backend work. Queued HTTP futures remain cancellable
// while active searches hold the permits. RAW_SEARCH_MAX_CONCURRENT_SEARCHES
// raises it (docs/capacity.md has the measured memory per search).
pub const DEFAULT_MAX_CONCURRENT_SEARCHES: usize = 1;
pub const MAX_CONCURRENT_SEARCHES_LIMIT: usize = 16;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SearchParams {
    pub q: String,
    pub query_by: Option<String>,
    pub query_by_weights: Option<String>,
    pub filter_by: Option<String>,
    pub group_by: Option<String>,
    pub group_limit: Option<u8>,
    pub per_page: Option<u8>,
    pub page: Option<u32>,
    pub offset: Option<u32>,
    pub limit: Option<u8>,
    pub sort_by: Option<String>,
    pub text_match_type: Option<String>,
    pub prioritize_exact_match: Option<bool>,
    pub prioritize_token_position: Option<bool>,
    pub phrase_slop: Option<u8>,
    pub typo_tokens_threshold: Option<u32>,
    pub drop_tokens_threshold: Option<u32>,
    pub drop_tokens_mode: Option<String>,
    pub split_join_tokens: Option<String>,
    pub highlight_fields: Option<String>,
    pub include_fields: Option<String>,
    pub use_cache: Option<bool>,
    pub cache_ttl: Option<u64>,
}

#[derive(Debug)]
pub enum BackendError {
    InvalidInput(String),
    Internal(String),
}

pub trait SearchBackend: Send + Sync + 'static {
    fn name(&self) -> &'static str;
    fn search(&self, params: &SearchParams) -> Result<Value, BackendError>;
    fn search_channels(&self, params: &SearchParams) -> Result<Value, BackendError>;
    fn documents(&self) -> u64;
    fn index_bytes(&self) -> u64;

    fn cache_generation(&self) -> u64 {
        0
    }
}

pub struct ServerConfig {
    pub bind: SocketAddr,
    pub api_key: Option<String>,
    pub raw_route: bool,
    /// Backend searches that may run at once; at least 1.
    pub max_concurrent_searches: usize,
}

#[derive(Clone)]
struct AppState {
    backend: Arc<dyn SearchBackend>,
    metrics: Arc<Metrics>,
    started: Instant,
    api_key: Option<Arc<str>>,
    cache: Arc<Mutex<SearchCache>>,
    search_permits: Arc<Semaphore>,
    activity: Activity,
}

#[derive(Default)]
struct Metrics {
    searches: AtomicU64,
    errors: AtomicU64,
    search_nanos: AtomicU64,
    queue_wait_nanos: AtomicU64,
    backend_nanos: AtomicU64,
    cache_hits: AtomicU64,
}

#[derive(Default)]
struct SearchCache {
    entries: VecDeque<CacheEntry>,
}

struct CacheEntry {
    key: String,
    expires: Instant,
    value: Bytes,
}

#[derive(Serialize)]
struct MetricsResponse {
    backend: &'static str,
    documents: u64,
    index_bytes: u64,
    rss_bytes: u64,
    cpu_ticks: u64,
    searches: u64,
    errors: u64,
    search_nanos: u64,
    queue_wait_nanos: u64,
    backend_nanos: u64,
    cache_hits: u64,
    uptime_seconds: u64,
}

pub async fn serve(config: ServerConfig, backend: Arc<dyn SearchBackend>) -> std::io::Result<()> {
    let bind = config.bind;
    let backend_name = backend.name();
    let app = router(&config, backend, Router::new());
    let listener = tokio::net::TcpListener::bind(bind).await?;
    tracing::info!(bind = %bind, backend = backend_name, "search experiment ready");
    serve_router(listener, app).await
}

/// The search routes plus `extra`. Requests to either count as work in the
/// `idle_seconds` that `/health` reports.
pub fn router(config: &ServerConfig, backend: Arc<dyn SearchBackend>, extra: Router) -> Router {
    let activity = Activity::new(Instant::now());
    let state = AppState {
        activity: activity.clone(),
        backend,
        metrics: Arc::new(Metrics::default()),
        started: Instant::now(),
        api_key: config.api_key.as_deref().map(Arc::from),
        cache: Arc::new(Mutex::new(SearchCache::default())),
        search_permits: Arc::new(Semaphore::new(config.max_concurrent_searches.max(1))),
    };
    let mut app = Router::new()
        .route("/health", get(health))
        .route("/metrics", get(metrics))
        .route("/collections/{collection}/documents/search", get(search));
    if config.raw_route {
        app = app.route(
            "/raw/collections/{collection}/documents/search",
            get(search),
        );
    }
    app.with_state(state)
        .merge(extra)
        .layer(middleware::from_fn_with_state(activity, activity::track))
}

pub async fn serve_router(listener: tokio::net::TcpListener, app: Router) -> std::io::Result<()> {
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
}

async fn health(State(state): State<AppState>) -> Json<Value> {
    Json(json!({
        "ok": true,
        "backend": state.backend.name(),
        "documents": state.backend.documents(),
        "idle_seconds": state.activity.idle(Instant::now()).as_secs(),
    }))
}

async fn metrics(State(state): State<AppState>) -> Json<MetricsResponse> {
    let (rss_bytes, cpu_ticks) = process_usage();
    Json(MetricsResponse {
        backend: state.backend.name(),
        documents: state.backend.documents(),
        index_bytes: state.backend.index_bytes(),
        rss_bytes,
        cpu_ticks,
        searches: state.metrics.searches.load(Ordering::Relaxed),
        errors: state.metrics.errors.load(Ordering::Relaxed),
        search_nanos: state.metrics.search_nanos.load(Ordering::Relaxed),
        queue_wait_nanos: state.metrics.queue_wait_nanos.load(Ordering::Relaxed),
        backend_nanos: state.metrics.backend_nanos.load(Ordering::Relaxed),
        cache_hits: state.metrics.cache_hits.load(Ordering::Relaxed),
        uptime_seconds: state.started.elapsed().as_secs(),
    })
}

async fn search(
    State(state): State<AppState>,
    Path(collection): Path<String>,
    Query(params): Query<SearchParams>,
    headers: HeaderMap,
) -> Result<Response, ServerError> {
    let unauthorized = state.api_key.as_deref().is_some_and(|expected| {
        headers
            .get("x-raw-search-key")
            .and_then(|value| value.to_str().ok())
            != Some(expected)
    });
    if unauthorized {
        return Err(ServerError::Unauthorized);
    }

    let started = Instant::now();
    state.metrics.searches.fetch_add(1, Ordering::Relaxed);
    if let Err(error) = validate_cache_params(&params) {
        state.metrics.errors.fetch_add(1, Ordering::Relaxed);
        record_elapsed(&state, started);
        return Err(ServerError::Backend(error));
    }
    let cache_key = params.use_cache.unwrap_or(false).then(|| {
        format!(
            "{}:{collection}:{}",
            state.backend.cache_generation(),
            serde_json::to_string(&params).unwrap_or_default()
        )
    });
    if let Some(value) = cache_key
        .as_deref()
        .and_then(|key| state.cache.lock().ok().and_then(|mut cache| cache.get(key)))
    {
        state.metrics.cache_hits.fetch_add(1, Ordering::Relaxed);
        record_elapsed(&state, started);
        return Ok(json_bytes_response(value, started));
    }

    let channel_search = match collection.as_str() {
        TRANSCRIPT_COLLECTION => false,
        CHANNEL_COLLECTION => true,
        _ => return Err(ServerError::NotFound(collection)),
    };
    let queued = Instant::now();
    let permit = Arc::clone(&state.search_permits)
        .acquire_owned()
        .await
        .map_err(|error| {
            ServerError::Backend(BackendError::Internal(format!(
                "search concurrency limiter closed: {error}"
            )))
        })?;
    state
        .metrics
        .queue_wait_nanos
        .fetch_add(duration_nanos(queued.elapsed()), Ordering::Relaxed);
    let backend_started = Instant::now();
    let backend = Arc::clone(&state.backend);
    let cache_ttl = params.cache_ttl.unwrap_or(60);
    let result = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        if channel_search {
            backend.search_channels(&params)
        } else {
            backend.search(&params)
        }
    })
    .await
    .map_err(|error| {
        ServerError::Backend(BackendError::Internal(format!(
            "search task terminated: {error}"
        )))
    })?;
    state
        .metrics
        .backend_nanos
        .fetch_add(duration_nanos(backend_started.elapsed()), Ordering::Relaxed);
    record_elapsed(&state, started);
    match result {
        Ok(value) => {
            let body = Bytes::from(
                serialize_response(&value)
                    .map_err(|error| ServerError::Backend(BackendError::Internal(error)))?,
            );
            if let Some(key) = cache_key
                && let Ok(mut cache) = state.cache.lock()
            {
                cache.insert(key, body.clone(), cache_ttl);
            }
            Ok(json_bytes_response(body, started))
        }
        Err(error) => {
            state.metrics.errors.fetch_add(1, Ordering::Relaxed);
            Err(ServerError::Backend(error))
        }
    }
}

fn validate_cache_params(params: &SearchParams) -> Result<(), BackendError> {
    let Some(ttl) = params.cache_ttl else {
        return Ok(());
    };
    if params.use_cache != Some(true) {
        return Err(BackendError::InvalidInput(
            "cache_ttl requires use_cache=true".to_string(),
        ));
    }
    if !(1..=MAX_CACHE_TTL_SECONDS).contains(&ttl) {
        return Err(BackendError::InvalidInput(format!(
            "cache_ttl must be between 1 and {MAX_CACHE_TTL_SECONDS} seconds"
        )));
    }
    Ok(())
}

fn record_elapsed(state: &AppState, started: Instant) {
    state
        .metrics
        .search_nanos
        .fetch_add(duration_nanos(started.elapsed()), Ordering::Relaxed);
}

fn duration_nanos(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

impl SearchCache {
    fn get(&mut self, key: &str) -> Option<Bytes> {
        let now = Instant::now();
        self.entries.retain(|entry| entry.expires > now);
        self.entries
            .iter()
            .find(|entry| entry.key == key)
            .map(|entry| entry.value.clone())
    }

    fn insert(&mut self, key: String, value: Bytes, ttl_seconds: u64) {
        const CAPACITY: usize = 128;
        if self.entries.len() == CAPACITY {
            self.entries.pop_front();
        }
        self.entries.push_back(CacheEntry {
            key,
            expires: Instant::now() + std::time::Duration::from_secs(ttl_seconds),
            value,
        });
    }
}

fn json_bytes_response(body: Bytes, started: Instant) -> Response {
    (
        [
            ("content-type", "application/json".to_string()),
            (
                "server-timing",
                format!("raw;dur={:.3}", started.elapsed().as_secs_f64() * 1000.0),
            ),
        ],
        body,
    )
        .into_response()
}

#[derive(Debug)]
enum ServerError {
    Backend(BackendError),
    NotFound(String),
    Unauthorized,
}

impl IntoResponse for ServerError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            Self::Backend(BackendError::InvalidInput(error)) => (StatusCode::BAD_REQUEST, error),
            Self::Backend(BackendError::Internal(error)) => {
                (StatusCode::INTERNAL_SERVER_ERROR, error)
            }
            Self::NotFound(collection) => (
                StatusCode::NOT_FOUND,
                format!("unknown collection: {collection}"),
            ),
            Self::Unauthorized => (StatusCode::UNAUTHORIZED, "invalid search key".to_string()),
        };
        (status, Json(json!({ "message": message }))).into_response()
    }
}

fn process_usage() -> (u64, u64) {
    let rss_pages = fs::read_to_string("/proc/self/statm")
        .ok()
        .and_then(|stat| stat.split_whitespace().nth(1)?.parse::<u64>().ok())
        .unwrap_or_default();
    let cpu_ticks = fs::read_to_string("/proc/self/stat")
        .ok()
        .and_then(|stat| {
            let close = stat.rfind(')')?;
            let fields = stat
                .get(close + 2..)?
                .split_whitespace()
                .collect::<Vec<_>>();
            let user = fields.get(11)?.parse::<u64>().ok()?;
            let system = fields.get(12)?.parse::<u64>().ok()?;
            Some(user.saturating_add(system))
        })
        .unwrap_or_default();
    (rss_pages.saturating_mul(4_096), cpu_ticks)
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::atomic::{AtomicUsize, Ordering as AtomicOrdering},
        thread,
        time::Duration,
    };

    /// Sleeps for `delay` per search and records the peak concurrency.
    struct TestBackend {
        delay: Duration,
        active: AtomicUsize,
        maximum: AtomicUsize,
    }

    impl TestBackend {
        fn new(delay: Duration) -> Self {
            Self {
                delay,
                active: AtomicUsize::new(0),
                maximum: AtomicUsize::new(0),
            }
        }
    }

    impl SearchBackend for TestBackend {
        fn name(&self) -> &'static str {
            "test"
        }

        fn search(&self, _params: &SearchParams) -> Result<Value, BackendError> {
            let active = self.active.fetch_add(1, AtomicOrdering::SeqCst) + 1;
            self.maximum.fetch_max(active, AtomicOrdering::SeqCst);
            thread::sleep(self.delay);
            self.active.fetch_sub(1, AtomicOrdering::SeqCst);
            Ok(json!({ "found": 1 }))
        }

        fn search_channels(&self, params: &SearchParams) -> Result<Value, BackendError> {
            self.search(params)
        }

        fn documents(&self) -> u64 {
            1
        }

        fn index_bytes(&self) -> u64 {
            1
        }
    }

    fn test_state(backend: Arc<dyn SearchBackend>) -> AppState {
        AppState {
            backend,
            metrics: Arc::new(Metrics::default()),
            started: Instant::now(),
            api_key: None,
            cache: Arc::new(Mutex::new(SearchCache::default())),
            search_permits: Arc::new(Semaphore::new(DEFAULT_MAX_CONCURRENT_SEARCHES)),
            activity: Activity::new(Instant::now()),
        }
    }

    #[test]
    fn unknown_search_parameters_fail_closed() {
        for query in ["unsupported=true", "facet_by=video_id", "infix=always"] {
            let uri = format!("/?q=blackhole&{query}").parse().expect("URI");
            assert!(Query::<SearchParams>::try_from_uri(&uri).is_err());
        }
    }

    #[test]
    fn invalid_backend_input_is_a_bad_request() {
        let response = ServerError::Backend(BackendError::InvalidInput("bad query".to_string()))
            .into_response();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn cache_is_bounded_and_expires_by_contract() {
        let mut cache = SearchCache::default();
        for index in 0..140 {
            cache.insert(index.to_string(), Bytes::from_static(b"{}"), 60);
        }
        assert_eq!(cache.entries.len(), 128);
        assert!(cache.get("0").is_none());
        assert!(cache.get("139").is_some());
    }

    #[test]
    fn cache_parameters_fail_closed_instead_of_clamping() {
        let mut params = SearchParams {
            q: "blackhole".to_string(),
            cache_ttl: Some(60),
            ..SearchParams::default()
        };
        assert!(validate_cache_params(&params).is_err());
        params.use_cache = Some(true);
        assert!(validate_cache_params(&params).is_ok());
        for ttl in [0, MAX_CACHE_TTL_SECONDS + 1] {
            params.cache_ttl = Some(ttl);
            assert!(validate_cache_params(&params).is_err());
        }
    }

    #[tokio::test]
    async fn search_body_matches_serde_json_compact_bytes() {
        let state = test_state(Arc::new(TestBackend::new(Duration::from_millis(0))));
        let response = search(
            State(state),
            Path(TRANSCRIPT_COLLECTION.to_string()),
            Query(SearchParams {
                q: "fixture".to_string(),
                ..SearchParams::default()
            }),
            HeaderMap::new(),
        )
        .await
        .unwrap();
        let body = axum::body::to_bytes(response.into_body(), 64)
            .await
            .unwrap();
        assert_eq!(
            body.as_ref(),
            serde_json::to_vec(&json!({ "found": 1 })).unwrap()
        );
    }

    #[tokio::test]
    async fn server_timing_is_fresh_for_cached_responses() {
        let state = test_state(Arc::new(TestBackend::new(Duration::from_millis(40))));
        let request = || {
            search(
                State(state.clone()),
                Path(TRANSCRIPT_COLLECTION.to_string()),
                Query(SearchParams {
                    q: "fixture".to_string(),
                    use_cache: Some(true),
                    ..SearchParams::default()
                }),
                HeaderMap::new(),
            )
        };
        let first = request().await.unwrap();
        let duration = |response: &Response| {
            response.headers()["server-timing"]
                .to_str()
                .unwrap()
                .strip_prefix("raw;dur=")
                .unwrap()
                .parse::<f64>()
                .unwrap()
        };
        assert!(duration(&first) >= 40.0);
        let cached_started = Instant::now();
        let cached = request().await.unwrap();
        let cached_elapsed_ms = cached_started.elapsed().as_secs_f64() * 1000.0;
        assert!(duration(&cached) <= cached_elapsed_ms + 0.001);
        assert_eq!(state.metrics.cache_hits.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn blocking_backend_search_does_not_starve_request_runtime() {
        let state = test_state(Arc::new(TestBackend::new(Duration::from_millis(200))));
        let started = Instant::now();
        let search_task = tokio::spawn(search(
            State(state.clone()),
            Path(TRANSCRIPT_COLLECTION.to_string()),
            Query(SearchParams {
                q: "blackhole".to_string(),
                ..SearchParams::default()
            }),
            HeaderMap::new(),
        ));
        tokio::task::yield_now().await;

        let health = health(State(state)).await;
        assert_eq!(health.0["ok"], true);
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "health handler was starved by synchronous search work"
        );
        assert!(search_task.await.unwrap().is_ok());
    }

    #[tokio::test]
    async fn backend_searches_are_serialized_to_bound_memory() {
        let backend = Arc::new(TestBackend::new(Duration::from_millis(50)));
        let state = test_state(backend.clone());
        let request = || {
            search(
                State(state.clone()),
                Path(TRANSCRIPT_COLLECTION.to_string()),
                Query(SearchParams {
                    q: "fire".to_string(),
                    ..SearchParams::default()
                }),
                HeaderMap::new(),
            )
        };
        let (left, right) = tokio::join!(request(), request());

        assert!(left.is_ok());
        assert!(right.is_ok());
        assert_eq!(backend.maximum.load(AtomicOrdering::SeqCst), 1);
        assert!(
            state.metrics.queue_wait_nanos.load(Ordering::SeqCst)
                >= Duration::from_millis(40).as_nanos() as u64
        );
        assert!(
            state.metrics.backend_nanos.load(Ordering::SeqCst)
                >= Duration::from_millis(90).as_nanos() as u64
        );
    }
}
