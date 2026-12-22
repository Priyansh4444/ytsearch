use crate::{ChannelDocument, SearchClient, channel_images::ChannelImageCache};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, RwLock};
use youtube_search_client::SearchError;

const REFRESH_AFTER: Duration = Duration::from_secs(30);

type Creators = Arc<Vec<ChannelDocument>>;

/// The searchable creators, most videos first, answered from memory. Every page
/// view asks for them, and the reader that owns the list may be asleep. An old
/// list is served at once and refreshed in the background.
#[derive(Clone, Default)]
pub struct CreatorList {
    /// Their pictures, replaced with each refresh.
    pub images: ChannelImageCache,
    latest: Arc<RwLock<Option<(Creators, Instant)>>>,
    /// Held during a refresh, so at most one runs.
    refreshing: Arc<Mutex<()>>,
}

impl CreatorList {
    pub async fn get(&self, search: &SearchClient) -> Result<Creators, SearchError> {
        let latest = self.latest.read().await.clone();
        let Some((creators, loaded)) = latest else {
            return self.load_first(search).await;
        };
        if loaded.elapsed() >= REFRESH_AFTER
            && let Ok(refreshing) = Arc::clone(&self.refreshing).try_lock_owned()
        {
            let (list, search) = (self.clone(), search.clone());
            tokio::spawn(async move {
                if let Err(error) = list.refresh(&search).await {
                    tracing::debug!(%error, "kept the previous creator list");
                }
                drop(refreshing);
            });
        }
        Ok(creators)
    }

    async fn load_first(&self, search: &SearchClient) -> Result<Creators, SearchError> {
        let refreshing = self.refreshing.lock().await;
        // Another request may have loaded it during the wait for the lock.
        let latest = self.latest.read().await.clone();
        let creators = match latest {
            Some((creators, _)) => Ok(creators),
            None => self.refresh(search).await,
        };
        drop(refreshing);
        creators
    }

    async fn refresh(&self, search: &SearchClient) -> Result<Creators, SearchError> {
        let creators = Arc::new(searchable(search.list_youtubers().await?));
        self.images.replace(&creators).await;
        *self.latest.write().await = Some((Arc::clone(&creators), Instant::now()));
        Ok(creators)
    }
}

fn searchable(mut creators: Vec<ChannelDocument>) -> Vec<ChannelDocument> {
    creators.retain(|creator| creator.indexed_video_count > 0 && creator.indexed_chunk_count > 0);
    creators.sort_by(|left, right| {
        right
            .indexed_video_count
            .cmp(&left.indexed_video_count)
            .then_with(|| left.handle.cmp(&right.handle))
    });
    creators
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, http::StatusCode, routing::get};
    use serde_json::{Value, json};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use youtube_search_client::SearchClientConfig;

    fn creator(handle: &str, videos: u64) -> Value {
        json!({"document": {
            "id": handle, "handle": handle, "name": handle, "channel_id": "",
            "public_video_count": videos, "indexed_video_count": videos,
            "indexed_chunk_count": videos,
        }})
    }

    /// A reader whose nth request gets the nth answer; `None` is an outage.
    async fn reader(answers: Vec<Option<Vec<Value>>>) -> (SearchClient, Arc<AtomicUsize>) {
        let asked = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&asked);
        let app = Router::new().fallback(get(move || {
            let answer = answers.get(count.fetch_add(1, Ordering::SeqCst)).cloned();
            async move {
                answer
                    .flatten()
                    .map(|hits| Json(json!({"found": hits.len(), "hits": hits})))
                    .ok_or(StatusCode::BAD_GATEWAY)
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let client = SearchClient::new(SearchClientConfig::new(url, "key")).unwrap();
        (client, asked)
    }

    fn handles(creators: &[ChannelDocument]) -> Vec<&str> {
        creators
            .iter()
            .map(|creator| creator.handle.as_str())
            .collect()
    }

    async fn age(list: &CreatorList) {
        let (creators, loaded) = list.latest.write().await.take().unwrap();
        let loaded = loaded.checked_sub(REFRESH_AFTER).unwrap();
        *list.latest.write().await = Some((creators, loaded));
    }

    async fn refreshed(list: &CreatorList) {
        while list.refreshing.try_lock().is_err() {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn an_outage_keeps_the_last_list_and_recovery_replaces_it() {
        let (search, asked) = reader(vec![
            None,
            Some(vec![
                creator("@small", 1),
                creator("@big", 9),
                creator("@none", 0),
            ]),
            None,
            Some(vec![creator("@new", 3)]),
        ])
        .await;
        let list = CreatorList::default();

        assert!(list.get(&search).await.is_err());
        for _ in 0..2 {
            let creators = list.get(&search).await.unwrap();
            assert_eq!(handles(&creators), ["@big", "@small"]);
        }
        assert_eq!(asked.load(Ordering::SeqCst), 2, "a fresh list was reloaded");

        for (served, asked_after) in [("@big", 3), ("@big", 4)] {
            age(&list).await;
            let creators = list.get(&search).await.unwrap();
            assert_eq!(handles(&creators).first(), Some(&served));
            refreshed(&list).await;
            assert_eq!(asked.load(Ordering::SeqCst), asked_after);
        }
        let creators = list.get(&search).await.unwrap();
        assert_eq!(handles(&creators), ["@new"]);
    }
}
