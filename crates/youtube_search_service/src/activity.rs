use axum::{
    body::{Body, Bytes, HttpBody},
    extract::{Request, State},
    middleware::Next,
    response::Response,
};
use http_body::{Frame, SizeHint};
use std::{
    pin::Pin,
    sync::{Arc, Mutex, PoisonError},
    task::{Context, Poll},
    time::{Duration, Instant},
};

/// How long a server has gone without work, so its host can be suspended only
/// when nothing would be frozen halfway. Suspending also stops this clock,
/// which can only understate the idle time.
#[derive(Clone)]
pub struct Activity(Arc<Mutex<Work>>);

struct Work {
    running: usize,
    last_ended: Instant,
}

/// Counts as running work until dropped.
struct Running(Activity);

impl Activity {
    pub fn new(now: Instant) -> Self {
        Self(Arc::new(Mutex::new(Work {
            running: 0,
            last_ended: now,
        })))
    }

    pub fn idle(&self, now: Instant) -> Duration {
        let work = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if work.running > 0 {
            return Duration::ZERO;
        }
        now.saturating_duration_since(work.last_ended)
    }

    fn begin(&self) -> Running {
        let mut work = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        work.running = work.running.saturating_add(1);
        drop(work);
        Running(self.clone())
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let mut work = self.0.0.lock().unwrap_or_else(PoisonError::into_inner);
        work.running = work.running.saturating_sub(1);
        work.last_ended = Instant::now();
    }
}

/// A response that counts as running work until its last byte is sent, so a
/// long snapshot download is not mistaken for an idle server.
struct RunningBody {
    body: Body,
    _running: Running,
}

impl HttpBody for RunningBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        Pin::new(&mut self.body).poll_frame(context)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

pub async fn track(State(activity): State<Activity>, request: Request, next: Next) -> Response {
    if !is_work(request.uri().path()) {
        return next.run(request).await;
    }
    let running = activity.begin();
    next.run(request).await.map(|body| {
        Body::new(RunningBody {
            body,
            _running: running,
        })
    })
}

/// Monitoring must not keep a server awake. Neither may the creator list: the
/// API answers it from memory and only refreshes that copy in the background.
fn is_work(path: &str) -> bool {
    !matches!(path, "/health" | "/metrics") && !path.contains(super::CHANNEL_COLLECTION)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_time_starts_when_the_last_of_overlapping_requests_ends() {
        let opened = Instant::now();
        let activity = Activity::new(opened);
        let later = |seconds| opened + Duration::from_secs(seconds);
        assert_eq!(activity.idle(later(600)), Duration::from_secs(600));

        let (first, second) = (activity.begin(), activity.begin());
        drop(first);
        assert_eq!(activity.idle(later(600)), Duration::ZERO);
        drop(second);
        let idle = activity.idle(later(600));
        assert!(idle > Duration::from_secs(590) && idle < Duration::from_secs(600));
    }

    #[tokio::test]
    async fn a_response_is_work_until_its_body_is_dropped() {
        let activity = Activity::new(Instant::now());
        let body = Body::new(RunningBody {
            body: Body::from("snapshot"),
            _running: activity.begin(),
        });
        let later = Instant::now() + Duration::from_secs(60);
        assert_eq!(body.size_hint().exact(), Some(8));
        assert_eq!(activity.idle(later), Duration::ZERO);
        let bytes = axum::body::to_bytes(body, 64).await.expect("body");
        assert_eq!(&bytes[..], b"snapshot");
        assert!(activity.idle(later) > Duration::from_secs(50));
    }

    #[test]
    fn only_searches_and_admin_calls_are_work() {
        for path in [
            "/collections/youtube_transcript_chunks/documents/search",
            "/admin/publications/7/snapshot",
        ] {
            assert!(is_work(path), "{path}");
        }
        for path in [
            "/health",
            "/metrics",
            "/collections/youtube_youtubers/documents/search",
        ] {
            assert!(!is_work(path), "{path}");
        }
    }
}
