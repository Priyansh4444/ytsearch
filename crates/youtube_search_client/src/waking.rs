//! Reaching a Fly Machine that sleeps when idle.
//!
//! A suspended Machine leaves Fly's private DNS, and its name took 2 to 10
//! seconds to come back after it resumed, while its address answered 1.6 s
//! after the wake request (3.3 s at worst, 2026-12-22). So the last address is
//! kept, and connecting is retried while the Machine resumes. Something else
//! wakes it: the Worker, on the same request.

use reqwest::{
    RequestBuilder, Response,
    dns::{Addrs, Name, Resolve, Resolving},
};
use std::{
    collections::HashMap,
    io,
    net::SocketAddr,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

/// Same region, so an awake Machine accepts in about a millisecond. A longer
/// wait would only delay noticing that a sleeping one has resumed.
pub const CONNECT_TIMEOUT: Duration = Duration::from_millis(400);
/// Longer than any measured resume. A lost snapshot means a cold boot, which
/// takes far longer than anyone waits, so the request fails instead.
const RESUME_BUDGET: Duration = Duration::from_secs(8);
const RETRY_PAUSE: Duration = Duration::from_millis(50);

/// Resolves names normally and falls back to a name's last known addresses
/// when the lookup fails.
#[derive(Clone, Default)]
pub struct WakingHost {
    known: Arc<Mutex<HashMap<String, Vec<SocketAddr>>>>,
}

impl WakingHost {
    fn settle(
        &self,
        name: &str,
        looked_up: io::Result<Vec<SocketAddr>>,
    ) -> io::Result<Vec<SocketAddr>> {
        let mut known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        match looked_up {
            Ok(addresses) if !addresses.is_empty() => {
                known.insert(name.to_string(), addresses.clone());
                Ok(addresses)
            }
            failed => known.get(name).cloned().map_or(failed, Ok),
        }
    }
}

impl Resolve for WakingHost {
    fn resolve(&self, name: Name) -> Resolving {
        let host = self.clone();
        Box::pin(async move {
            let name = name.as_str();
            let looked_up = tokio::net::lookup_host((name, 0))
                .await
                .map(Iterator::collect);
            let addresses: Addrs = Box::new(host.settle(name, looked_up)?.into_iter());
            Ok(addresses)
        })
    }
}

/// Sends `request`, retrying while the host cannot be reached at all.
///
/// A refused connection comes from a running host without the service, so it
/// fails at once, and a request that reached the service is never sent twice.
///
/// # Errors
///
/// Returns the last error when the host stays unreachable, or the first error
/// of any other kind.
pub async fn send_when_awake(request: impl Fn() -> RequestBuilder) -> reqwest::Result<Response> {
    let started = Instant::now();
    loop {
        match request().send().await {
            Err(error) if is_asleep(&error) && started.elapsed() < RESUME_BUDGET => {
                tokio::time::sleep(RETRY_PAUSE).await;
            }
            result => return result,
        }
    }
}

fn is_asleep(error: &reqwest::Error) -> bool {
    error.is_connect()
        && !std::iter::successors(std::error::Error::source(error), |cause| cause.source()).any(
            |cause| {
                cause
                    .downcast_ref::<io::Error>()
                    .is_some_and(|cause| cause.kind() == io::ErrorKind::ConnectionRefused)
            },
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    fn missing() -> io::Result<Vec<SocketAddr>> {
        Err(io::Error::other("no such name"))
    }

    #[test]
    fn a_sleeping_name_keeps_its_last_address_and_a_new_address_replaces_it() {
        let host = WakingHost::default();
        let address = |port| vec![SocketAddr::from(([10, 0, 0, 1], port))];
        assert!(host.settle("reader", missing()).is_err());
        assert_eq!(host.settle("reader", Ok(address(1))).unwrap(), address(1));
        assert_eq!(host.settle("reader", missing()).unwrap(), address(1));
        assert_eq!(host.settle("reader", Ok(Vec::new())).unwrap(), address(1));
        assert_eq!(host.settle("reader", Ok(address(2))).unwrap(), address(2));
        assert_eq!(host.settle("reader", missing()).unwrap(), address(2));
        assert!(host.settle("other", missing()).is_err());
    }

    /// Unknown until its third lookup, like a Machine that is still resuming.
    struct LateName {
        lookups: Arc<AtomicUsize>,
        address: SocketAddr,
    }

    impl Resolve for LateName {
        fn resolve(&self, _name: Name) -> Resolving {
            let ready = self.lookups.fetch_add(1, Ordering::SeqCst) >= 2;
            let address = self.address;
            Box::pin(async move {
                if !ready {
                    return Err("no such name".into());
                }
                let addresses: Addrs = Box::new(std::iter::once(address));
                Ok(addresses)
            })
        }
    }

    #[tokio::test]
    async fn waits_for_a_resuming_host_and_sends_the_request_once() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = socket.read(&mut [0_u8; 1024]).await.unwrap();
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_millis(200), listener.accept())
                .await
                .is_err()
        });
        let lookups = Arc::new(AtomicUsize::new(0));
        let client = reqwest::Client::builder()
            .dns_resolver(LateName {
                lookups: Arc::clone(&lookups),
                address,
            })
            .build()
            .unwrap();
        let url = format!("http://reader.internal:{}/", address.port());
        let response = send_when_awake(|| client.get(&url)).await.unwrap();
        assert!(response.status().is_success());
        assert_eq!(lookups.load(Ordering::SeqCst), 3);
        assert!(server.await.unwrap(), "the request was sent twice");
    }

    /// A packet to a suspended Machine is dropped, not refused. 192.0.2.1 is
    /// reserved for documentation, so nothing answers there either.
    #[tokio::test]
    async fn a_silent_host_is_asleep() {
        let client = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_millis(50))
            .build()
            .unwrap();
        let error = client.get("http://192.0.2.1/").send().await.unwrap_err();
        assert!(is_asleep(&error), "{error:?}");
    }

    #[tokio::test]
    async fn a_running_host_without_the_service_fails_at_once() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        drop(listener);
        let client = reqwest::Client::new();
        let started = Instant::now();
        assert!(send_when_awake(|| client.get(&url)).await.is_err());
        assert!(started.elapsed() < RESUME_BUDGET / 4);
    }
}
