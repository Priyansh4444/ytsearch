//! `yt-dlp` backed transcript source.
//!
//! This crate is intentionally separate from YouTube metadata and ingestion so the
//! caption extraction implementation can be swapped without touching the rest of
//! the pipeline. It implements [`youtube_ingest::TranscriptSource`] and returns
//! timestamped transcript segments parsed from public `json3` or `vtt` captions.

use async_trait::async_trait;
use reqwest::Client as HttpClient;
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::HashMap,
    env, fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::{
    process::Command,
    sync::Mutex,
    time::{Duration, Instant, sleep, timeout},
};
use youtube_ingest::{
    IngestError, TimestampMs, TranscriptSegment, TranscriptSource, VideoMetadata,
    VideoMetadataSource, Youtuber, stable_youtuber_id,
};

/// One second of 16 kHz mono 16-bit audio. Less is a header with no recording.
pub const MIN_AUDIO_BYTES: u64 = 32_000;
const YOUTUBE_WATCH_URL_PREFIX: &str = "https://www.youtube.com/watch?v=";
const DEFAULT_YT_DLP_BINARY: &str = "yt-dlp";
const YT_DLP_BINARY_ENV: &str = "YT_DLP_BINARY";
const YT_DLP_COOKIES_FILE_ENV: &str = "YT_DLP_COOKIES_FILE";
const YT_DLP_EXTRACTOR_ARGS_ENV: &str = "YT_DLP_EXTRACTOR_ARGS";
const YT_DLP_USER_AGENT_ENV: &str = "YT_DLP_USER_AGENT";
const CAPTION_LANGUAGES: [&str; 4] = ["en", "en-orig", "a.en", "en-US"];
const CAPTION_EXTENSIONS: [&str; 2] = ["json3", "vtt"];
const DEFAULT_CAPTION_FETCH_ATTEMPTS: u8 = 6;
const DEFAULT_CAPTION_MIN_INTERVAL_MS: u64 = 1_500;
const DEFAULT_RATE_LIMIT_RETRY_BASE_SECONDS: u64 = 5;
const MAX_RATE_LIMIT_RETRY_SECONDS: u64 = 120;
const CAPTION_FETCH_ATTEMPTS_ENV: &str = "YT_DLP_CAPTION_FETCH_ATTEMPTS";
const CAPTION_MIN_INTERVAL_MS_ENV: &str = "YT_DLP_CAPTION_MIN_INTERVAL_MS";
const RATE_LIMIT_RETRY_BASE_SECONDS_ENV: &str = "YT_DLP_RATE_LIMIT_RETRY_BASE_SECONDS";
const ERROR_BODY_PREVIEW_BYTES: usize = 240;
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const YT_DLP_TIMEOUT: Duration = Duration::from_secs(60);
const VIDEO_JSON_HANDOFF_LIMIT: usize = 64;
static CAPTION_FALLBACK_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug)]
pub struct YtDlpTranscriptSource {
    http: HttpClient,
    binary: String,
    cache_dir: Option<PathBuf>,
    caption_request_slot: Arc<Mutex<Instant>>,
    video_json_handoff: Arc<Mutex<HashMap<String, Value>>>,
}

impl YtDlpTranscriptSource {
    pub fn new() -> Self {
        Self::with_binary(
            env::var(YT_DLP_BINARY_ENV).unwrap_or_else(|_| DEFAULT_YT_DLP_BINARY.to_string()),
        )
    }

    fn with_binary(binary: impl Into<String>) -> Self {
        Self {
            http: timeout_http_client(),
            binary: binary.into(),
            cache_dir: None,
            caption_request_slot: Arc::new(Mutex::new(Instant::now())),
            video_json_handoff: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn with_cache_dir(mut self, cache_dir: impl Into<PathBuf>) -> Self {
        self.cache_dir = Some(cache_dir.into());
        self
    }

    pub fn cached_transcript(
        &self,
        video_id: &str,
    ) -> youtube_ingest::Result<Option<Vec<TranscriptSegment>>> {
        let Some(cache_dir) = &self.cache_dir else {
            return Ok(None);
        };
        let path = transcript_cache_path(cache_dir, video_id);
        if !path.exists() {
            return Ok(None);
        }
        let body = fs::read_to_string(&path).map_err(|error| {
            transcript_error(video_id, format!("transcript cache read failed: {error}"))
        })?;
        match serde_json::from_str::<Vec<TranscriptSegment>>(&body) {
            Ok(transcript) if valid_transcript(&transcript) => Ok(Some(transcript)),
            Ok(_) => {
                tracing::warn!(video_id, "ignoring invalid transcript cache entry");
                Ok(None)
            }
            // A torn or empty entry (e.g. a crash before the rename reached
            // disk) is a miss: refetching overwrites it instead of failing
            // this video on every run.
            Err(error) => {
                tracing::warn!(video_id, %error, "ignoring unreadable transcript cache entry");
                Ok(None)
            }
        }
    }

    pub fn write_cached_transcript(
        &self,
        video_id: &str,
        transcript: &[TranscriptSegment],
    ) -> youtube_ingest::Result<()> {
        if !valid_transcript(transcript) {
            return Err(transcript_error(
                video_id,
                "invalid transcript cache segments",
            ));
        }
        let Some(cache_dir) = &self.cache_dir else {
            return Ok(());
        };
        fs::create_dir_all(cache_dir).map_err(|error| {
            transcript_error(
                video_id,
                format!("transcript cache directory create failed: {error}"),
            )
        })?;
        let path = transcript_cache_path(cache_dir, video_id);
        // Unique per write, so concurrent writers never share a temp file.
        static WRITES: AtomicU64 = AtomicU64::new(0);
        let tmp_path = path.with_extension(format!(
            "json.tmp.{}.{}",
            std::process::id(),
            WRITES.fetch_add(1, Ordering::Relaxed)
        ));
        let body = serde_json::to_string(transcript).map_err(|error| {
            transcript_error(
                video_id,
                format!("transcript cache serialize failed: {error}"),
            )
        })?;
        fs::write(&tmp_path, body).map_err(|error| {
            transcript_error(video_id, format!("transcript cache write failed: {error}"))
        })?;
        if let Err(error) = fs::rename(&tmp_path, &path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(transcript_error(
                video_id,
                format!("transcript cache rename failed: {error}"),
            ));
        }
        Ok(())
    }

    /// Download mono 16kHz PCM using the same session configuration as captions.
    /// Only a successful complete download replaces `destination`.
    pub async fn download_audio(
        &self,
        video_id: &str,
        destination: &Path,
        deadline: Duration,
        max_bytes: u64,
    ) -> youtube_ingest::Result<()> {
        let parent = destination
            .parent()
            .ok_or_else(|| transcript_error(video_id, "audio destination has no parent"))?;
        fs::create_dir_all(parent)
            .map_err(|error| transcript_error(video_id, error.to_string()))?;
        let staging = parent.join(format!(
            ".download-{}-{}",
            std::process::id(),
            CAPTION_FALLBACK_SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&staging).map_err(|error| transcript_error(video_id, error.to_string()))?;
        // A guard cleans staging on process errors, deadlines and cancellation.
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(staging.clone());
        let mut command = self.ytdlp_command();
        command
            .args([
                "--no-warnings",
                "--no-playlist",
                "--match-filter",
                "duration <= 43200",
                "--extract-audio",
                "--audio-format",
                "wav",
                "--postprocessor-args",
                "ffmpeg:-ac 1 -ar 16000",
                "--retries",
                "2",
                "--fragment-retries",
                "2",
                "--socket-timeout",
                "30",
                "--max-filesize",
            ])
            .arg(max_bytes.to_string())
            .arg("-o")
            .arg(staging.join("audio.%(ext)s"))
            .arg(video_url(video_id))
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let output = timeout(deadline, command.output())
            .await
            .map_err(|_| transcript_error(video_id, "yt-dlp audio download timed out"))?
            .map_err(|error| transcript_error(video_id, error.to_string()))?;
        if !output.status.success() {
            return Err(transcript_error(
                video_id,
                format!(
                    "yt-dlp audio download failed: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
            ));
        }
        let audio = staging.join("audio.wav");
        let size = fs::metadata(&audio)
            .map_err(|error| {
                // yt-dlp succeeds without a file when a filter skips the video.
                transcript_error(
                    video_id,
                    format!(
                        "yt-dlp skipped the audio: over 12 hours, or over the {max_bytes} bytes \
                         left in the audio cache ({error})"
                    ),
                )
            })?
            .len();
        if size < MIN_AUDIO_BYTES || size > max_bytes {
            return Err(transcript_error(
                video_id,
                "downloaded audio exceeds supported size or is empty",
            ));
        }
        fs::rename(audio, destination)
            .map_err(|error| transcript_error(video_id, error.to_string()))?;
        Ok(())
    }

    /// A `yt-dlp` command carrying the operator's cookie, extractor and
    /// user-agent overrides.
    fn ytdlp_command(&self) -> Command {
        let mut command = Command::new(&self.binary);
        command.kill_on_drop(true);
        for (env_name, flag) in [
            (YT_DLP_COOKIES_FILE_ENV, "--cookies"),
            (YT_DLP_EXTRACTOR_ARGS_ENV, "--extractor-args"),
            (YT_DLP_USER_AGENT_ENV, "--user-agent"),
        ] {
            if let Ok(value) = env::var(env_name)
                && !value.trim().is_empty()
            {
                command.arg(flag).arg(value);
            }
        }
        command
    }

    async fn video_json(&self, video_id: &str) -> youtube_ingest::Result<Value> {
        let mut command = self.ytdlp_command();
        command.args(["--skip-download", "--dump-json", "--no-warnings"]);
        run_ytdlp_json(
            command,
            &video_url(video_id),
            YT_DLP_TIMEOUT,
            "yt-dlp timed out",
        )
        .await
    }

    async fn remember_video_json(&self, video_id: &str, video: Value) {
        let mut handoff = self.video_json_handoff.lock().await;
        if handoff.len() >= VIDEO_JSON_HANDOFF_LIMIT {
            handoff.clear();
        }
        handoff.insert(video_id.to_string(), video);
    }

    async fn take_video_json(&self, video_id: &str) -> Option<Value> {
        self.video_json_handoff.lock().await.remove(video_id)
    }

    pub async fn discard_video_json(&self, video_id: &str) {
        self.take_video_json(video_id).await;
    }

    pub async fn channel_feed(
        &self,
        handle: &str,
        max_videos: Option<usize>,
    ) -> youtube_ingest::Result<YtDlpChannelFeed> {
        self.channel_feed_for_tab(handle, "videos", max_videos)
            .await
    }

    pub async fn channel_stream_feed(
        &self,
        handle: &str,
        max_videos: Option<usize>,
    ) -> youtube_ingest::Result<YtDlpChannelFeed> {
        self.channel_feed_for_tab(handle, "streams", max_videos)
            .await
    }

    pub async fn channel_shorts_feed(
        &self,
        handle: &str,
        max_videos: Option<usize>,
    ) -> youtube_ingest::Result<YtDlpChannelFeed> {
        self.channel_feed_for_tab(handle, "shorts", max_videos)
            .await
    }

    /// `tab` is `videos`, `streams`, or `shorts`.
    async fn channel_feed_for_tab(
        &self,
        handle: &str,
        tab: &str,
        max_videos: Option<usize>,
    ) -> youtube_ingest::Result<YtDlpChannelFeed> {
        let handle = normalize_handle(handle);
        let url = format!("https://www.youtube.com/{handle}/{tab}");
        let mut command = self.ytdlp_command();
        command.args(["--flat-playlist", "--dump-single-json", "--no-warnings"]);
        if let Some(max_videos) = max_videos {
            command.arg("--playlist-end").arg(max_videos.to_string());
        }
        let value = run_ytdlp_json(
            command,
            &url,
            Duration::from_secs(180),
            "yt-dlp channel discovery timed out",
        )
        .await?;
        Ok(ytdlp_channel_feed_from_json(&value, &handle))
    }

    async fn fetch_caption(
        &self,
        video_id: &str,
        track: &CaptionTrack,
    ) -> youtube_ingest::Result<String> {
        let mut last_error = None;
        let attempts = env_clamped(
            CAPTION_FETCH_ATTEMPTS_ENV,
            DEFAULT_CAPTION_FETCH_ATTEMPTS,
            1,
            12,
        );

        for attempt in 1..=attempts {
            match self.fetch_caption_once(video_id, track).await {
                Ok(body) => return Ok(body),
                Err(error) => {
                    let retryable = is_retryable_caption_error(&error);
                    if attempt == 1 && retryable {
                        tracing::warn!(
                            video_id,
                            language = %track.language,
                            extension = %track.extension,
                            "direct caption request failed; trying bounded yt-dlp fallback"
                        );
                        match self.fetch_caption_with_ytdlp(video_id, track).await {
                            Ok(body) => return Ok(body),
                            Err(fallback_error) => tracing::warn!(
                                video_id,
                                error = %fallback_error,
                                "yt-dlp caption fallback failed; retaining bounded direct retries"
                            ),
                        }
                    }
                    let delay = caption_retry_delay(attempt, &error);
                    last_error = Some(error);
                    if !retryable {
                        break;
                    }
                    if attempt < attempts {
                        tracing::warn!(
                            video_id,
                            attempt,
                            attempts,
                            retry_after_ms = delay.as_millis(),
                            "caption request failed transiently; backing off"
                        );
                        sleep(delay).await;
                    }
                }
            }
        }

        Err(last_error.unwrap_or_else(|| transcript_error(video_id, "caption request failed")))
    }

    async fn fetch_caption_with_ytdlp(
        &self,
        video_id: &str,
        track: &CaptionTrack,
    ) -> youtube_ingest::Result<String> {
        let sequence = CAPTION_FALLBACK_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let directory = env::temp_dir().join(format!(
            "ytsearch-caption-fallback-{}-{}-{sequence}",
            std::process::id(),
            sanitize_cache_key(video_id)
        ));
        fs::create_dir_all(&directory).map_err(|error| {
            transcript_error(
                video_id,
                format!("caption fallback directory create failed: {error}"),
            )
        })?;

        let mut command = self.ytdlp_command();
        command
            .arg("--no-playlist")
            .arg("--skip-download")
            .arg("--write-subs")
            .arg("--write-auto-subs")
            .arg("--sub-langs")
            .arg(&track.language)
            .arg("--sub-format")
            .arg(&track.extension)
            .arg("--paths")
            .arg(&directory)
            .arg("--output")
            .arg("%(id)s.%(ext)s")
            .arg("--no-warnings");

        let output = timeout(
            YT_DLP_TIMEOUT,
            command
                .arg(video_url(video_id))
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .output(),
        )
        .await
        .map_err(|_| transcript_error(video_id, "yt-dlp caption fallback timed out"))?
        .map_err(|error| {
            transcript_error(
                video_id,
                format!("failed to run yt-dlp caption fallback: {error}"),
            )
        });

        let result = match output {
            Ok(output) if output.status.success() => {
                read_caption_fallback(video_id, &directory, &track.extension)
            }
            Ok(output) => Err(transcript_error(
                video_id,
                format!(
                    "yt-dlp caption fallback exited with {}: {}",
                    output.status,
                    preview_error_body(&String::from_utf8_lossy(&output.stderr))
                ),
            )),
            Err(error) => Err(error),
        };
        if let Err(error) = fs::remove_dir_all(&directory) {
            tracing::warn!(video_id, %error, "failed to remove caption fallback directory");
        }
        result
    }

    async fn fetch_caption_once(
        &self,
        video_id: &str,
        track: &CaptionTrack,
    ) -> youtube_ingest::Result<String> {
        self.wait_for_caption_request_slot().await;
        let response = self.http.get(&track.url).send().await.map_err(|error| {
            transcript_error(video_id, format!("caption request failed: {error}"))
        })?;

        let status = response.status();
        let body = response.text().await.map_err(|error| {
            transcript_error(video_id, format!("caption body read failed: {error}"))
        })?;

        if !status.is_success() {
            return Err(transcript_error(
                video_id,
                format!(
                    "caption request returned {status}: {}",
                    preview_error_body(&body)
                ),
            ));
        }

        Ok(body)
    }

    async fn wait_for_caption_request_slot(&self) {
        let interval = Duration::from_millis(env_clamped(
            CAPTION_MIN_INTERVAL_MS_ENV,
            DEFAULT_CAPTION_MIN_INTERVAL_MS,
            0,
            60_000,
        ));
        if interval.is_zero() {
            return;
        }

        let mut next_request = self.caption_request_slot.lock().await;
        let now = Instant::now();
        if *next_request > now {
            sleep(*next_request - now).await;
        }
        *next_request = Instant::now() + interval;
    }
}

fn is_retryable_caption_error(error: &IngestError) -> bool {
    let message = error.to_string().to_ascii_lowercase();
    message.contains("429")
        || message.contains("too many requests")
        || message.contains("timed out")
        || message.contains("timeout")
        || message.contains("connection")
        || message.contains("request failed")
        || message.contains("body read failed")
        || message.contains("502")
        || message.contains("503")
        || message.contains("504")
}

fn caption_retry_delay(attempt: u8, error: &IngestError) -> Duration {
    if is_rate_limit_error(error) {
        let base = env_clamped(
            RATE_LIMIT_RETRY_BASE_SECONDS_ENV,
            DEFAULT_RATE_LIMIT_RETRY_BASE_SECONDS,
            1,
            MAX_RATE_LIMIT_RETRY_SECONDS,
        );
        let multiplier = 1_u64
            .checked_shl(u32::from(attempt.saturating_sub(1)))
            .unwrap_or(u64::MAX);
        return Duration::from_secs(
            base.saturating_mul(multiplier)
                .min(MAX_RATE_LIMIT_RETRY_SECONDS),
        );
    }

    Duration::from_millis(u64::from(attempt).saturating_mul(750))
}

fn is_rate_limit_error(error: &IngestError) -> bool {
    let message = error.to_string().to_ascii_lowercase();
    message.contains("429") || message.contains("too many requests")
}

fn env_clamped<T: std::str::FromStr + Ord>(name: &str, default: T, min: T, max: T) -> T {
    env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
        .clamp(min, max)
}

/// Runs `command` against `url` and parses its stdout as JSON.
async fn run_ytdlp_json(
    mut command: Command,
    url: &str,
    limit: Duration,
    timeout_message: &str,
) -> youtube_ingest::Result<Value> {
    let output = timeout(
        limit,
        command
            .arg(url)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output(),
    )
    .await
    .map_err(|_| transcript_error(url, timeout_message))?
    .map_err(|error| transcript_error(url, format!("failed to run yt-dlp: {error}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(transcript_error(
            url,
            format!("yt-dlp exited with {}: {}", output.status, stderr.trim()),
        ));
    }

    serde_json::from_slice(&output.stdout)
        .map_err(|error| transcript_error(url, format!("yt-dlp json parse failed: {error}")))
}

#[async_trait]
impl VideoMetadataSource for YtDlpTranscriptSource {
    async fn metadata_for_video(&self, video_id: &str) -> youtube_ingest::Result<VideoMetadata> {
        let video = self.video_json(video_id).await?;
        let metadata = metadata_from_video_json(&video, video_id)?;
        self.remember_video_json(video_id, video).await;
        Ok(metadata)
    }
}

fn metadata_from_video_json(
    video: &Value,
    video_id: &str,
) -> youtube_ingest::Result<VideoMetadata> {
    let title = required_string(video, "title", video_id)?;
    let channel_id = optional_string(video, "channel_id")
        .or_else(|| optional_string(video, "channel"))
        .unwrap_or_else(|| "unknown".to_string());
    let uploader = optional_string(video, "uploader")
        .or_else(|| optional_string(video, "channel"))
        .unwrap_or_else(|| channel_id.clone());
    let handle = optional_string(video, "uploader_id")
        .or_else(|| optional_string(video, "channel"))
        .unwrap_or_else(|| channel_id.clone());
    let upload_date = optional_string(video, "upload_date");
    let published_at = upload_date.as_deref().and_then(compact_date_to_rfc3339);

    Ok(VideoMetadata {
        video_id: video_id.to_string(),
        title,
        youtuber: Youtuber {
            id: stable_youtuber_id(&handle, &channel_id),
            handle,
            name: uploader,
            channel_id,
        },
        duration_ms: video
            .get("duration")
            .and_then(Value::as_f64)
            .and_then(seconds_to_ms),
        thumbnail: optional_string(video, "thumbnail"),
        published_at,
        upload_date,
    })
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct YtDlpVideo {
    pub video_id: String,
    pub title: String,
    channel_id: Option<String>,
    channel: Option<String>,
    uploader_id: Option<String>,
    thumbnail: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct YtDlpChannelFeed {
    pub handle: String,
    pub channel_id: String,
    pub title: String,
    pub avatar_url: Option<String>,
    pub videos: Vec<YtDlpVideo>,
}

fn ytdlp_channel_feed_from_json(value: &Value, fallback_handle: &str) -> YtDlpChannelFeed {
    let videos = value
        .get("entries")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(ytdlp_video_from_json)
        .collect::<Vec<_>>();
    let first = videos.first();
    let handle = optional_string(value, "uploader_id")
        .or_else(|| first.and_then(|video| video.uploader_id.clone()))
        .unwrap_or_else(|| fallback_handle.to_string());
    let channel_id = optional_string(value, "channel_id")
        .or_else(|| optional_string(value, "id"))
        .or_else(|| first.and_then(|video| video.channel_id.clone()))
        .unwrap_or_default();
    let title = optional_string(value, "channel")
        .or_else(|| optional_string(value, "uploader"))
        .or_else(|| first.and_then(|video| video.channel.clone()))
        .unwrap_or_else(|| handle.trim_start_matches('@').to_string());

    YtDlpChannelFeed {
        handle,
        channel_id,
        title,
        avatar_url: best_ytdlp_thumbnail(value),
        videos,
    }
}

fn best_ytdlp_thumbnail(value: &Value) -> Option<String> {
    value
        .get("thumbnails")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|thumbnail| {
            let url = optional_string(thumbnail, "url")?;
            let width = thumbnail.get("width").and_then(Value::as_u64).unwrap_or(0);
            let height = thumbnail.get("height").and_then(Value::as_u64).unwrap_or(0);
            Some((width.saturating_mul(height), url))
        })
        .max_by_key(|(area, _)| *area)
        .map(|(_, url)| url)
        .or_else(|| optional_string(value, "thumbnail"))
}

fn ytdlp_video_from_json(value: &Value) -> Option<YtDlpVideo> {
    Some(YtDlpVideo {
        video_id: optional_string(value, "id").or_else(|| optional_string(value, "url"))?,
        title: optional_string(value, "title")?,
        channel_id: optional_string(value, "channel_id"),
        channel: optional_string(value, "channel").or_else(|| optional_string(value, "uploader")),
        uploader_id: optional_string(value, "uploader_id"),
        thumbnail: optional_string(value, "thumbnail"),
    })
}

impl Default for YtDlpTranscriptSource {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl TranscriptSource for YtDlpTranscriptSource {
    async fn transcript_for_video(
        &self,
        video_id: &str,
    ) -> youtube_ingest::Result<Vec<TranscriptSegment>> {
        if let Some(transcript) = self.cached_transcript(video_id)? {
            self.discard_video_json(video_id).await;
            tracing::info!(video_id, "loaded transcript from cache");
            return Ok(transcript);
        }

        let video = match self.take_video_json(video_id).await {
            Some(video) => {
                tracing::debug!(video_id, "reused yt-dlp metadata response for captions");
                video
            }
            None => self.video_json(video_id).await?,
        };
        if video.get("live_status").and_then(Value::as_str) == Some("is_upcoming") {
            return Err(transcript_error(
                video_id,
                "upcoming live event; captions are not ready",
            ));
        }
        let track = select_caption_track(&video).ok_or_else(|| {
            transcript_error(
                video_id,
                "yt-dlp found no English subtitles or automatic captions",
            )
        })?;
        tracing::info!(
            video_id,
            extension = %track.extension,
            "selected caption track"
        );
        let body = self.fetch_caption(video_id, &track).await?;

        let transcript = match track.extension.as_str() {
            "json3" => parse_json3_transcript(video_id, &body),
            "vtt" => parse_vtt_transcript(video_id, &body),
            extension => Err(transcript_error(
                video_id,
                format!("unsupported caption extension {extension}"),
            )),
        }?;

        self.write_cached_transcript(video_id, &transcript)?;
        Ok(transcript)
    }
}

fn valid_transcript(segments: &[TranscriptSegment]) -> bool {
    !segments.is_empty()
        && segments
            .iter()
            .all(|segment| segment.start_ms < segment.end_ms && has_text(&segment.text))
        && segments
            .windows(2)
            .all(|pair| pair[0].start_ms <= pair[1].start_ms)
}

fn transcript_cache_path(cache_dir: &Path, video_id: &str) -> PathBuf {
    cache_dir.join(format!("{}.json", sanitize_cache_key(video_id)))
}

fn sanitize_cache_key(key: &str) -> String {
    key.chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
                character
            } else {
                '_'
            }
        })
        .collect()
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct CaptionTrack {
    url: String,
    extension: String,
    language: String,
}

#[derive(Debug, Deserialize)]
struct Json3Transcript {
    #[serde(default)]
    events: Vec<Json3Event>,
}

#[derive(Debug, Deserialize)]
struct Json3Event {
    #[serde(rename = "tStartMs")]
    start_ms: Option<i64>,
    #[serde(rename = "dDurationMs")]
    duration_ms: Option<i64>,
    #[serde(default)]
    segs: Vec<Json3Segment>,
}

#[derive(Debug, Deserialize)]
struct Json3Segment {
    utf8: Option<String>,
}

fn select_caption_track(video: &Value) -> Option<CaptionTrack> {
    ["subtitles", "automatic_captions"]
        .into_iter()
        .find_map(|section| select_caption_track_from_section(video.get(section)?))
}

fn select_caption_track_from_section(section: &Value) -> Option<CaptionTrack> {
    for language in CAPTION_LANGUAGES {
        let tracks = section.get(language).and_then(Value::as_array)?;
        for extension in CAPTION_EXTENSIONS {
            if let Some(track) = tracks
                .iter()
                .find_map(|track| caption_track(track, extension, language))
            {
                return Some(track);
            }
        }
    }

    None
}

fn caption_track(track: &Value, expected_extension: &str, language: &str) -> Option<CaptionTrack> {
    let extension = track.get("ext")?.as_str()?;
    if extension != expected_extension {
        return None;
    }

    Some(CaptionTrack {
        url: track.get("url")?.as_str()?.to_string(),
        extension: extension.to_string(),
        language: language.to_string(),
    })
}

fn read_caption_fallback(
    video_id: &str,
    directory: &Path,
    extension: &str,
) -> youtube_ingest::Result<String> {
    let suffix = format!(".{extension}");
    let path = fs::read_dir(directory)
        .map_err(|error| {
            transcript_error(
                video_id,
                format!("caption fallback listing failed: {error}"),
            )
        })?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(video_id) && name.ends_with(&suffix))
        })
        .ok_or_else(|| {
            transcript_error(
                video_id,
                format!("yt-dlp caption fallback produced no {extension} file"),
            )
        })?;
    fs::read_to_string(path).map_err(|error| {
        transcript_error(video_id, format!("caption fallback read failed: {error}"))
    })
}

fn parse_json3_transcript(
    video_id: &str,
    body: &str,
) -> youtube_ingest::Result<Vec<TranscriptSegment>> {
    let transcript: Json3Transcript = serde_json::from_str(body)
        .map_err(|error| transcript_error(video_id, format!("json3 parse failed: {error}")))?;
    let mut segments = Vec::with_capacity(transcript.events.len());

    for event in transcript.events {
        let Some(start_ms) = event.start_ms else {
            continue;
        };
        let Some(duration_ms) = event.duration_ms else {
            continue;
        };
        let Some(end_ms) = start_ms
            .checked_add(duration_ms)
            .and_then(|end_ms| TimestampMs::try_from(end_ms).ok())
        else {
            continue;
        };
        // YouTube can position the opening caption slightly before the video.
        // Clip that start at zero while preserving the original end time.
        let Ok(start_ms) = TimestampMs::try_from(start_ms.max(0)) else {
            continue;
        };

        let text_len = event
            .segs
            .iter()
            .filter_map(|segment| segment.utf8.as_deref())
            .map(str::len)
            .sum();
        let mut text = String::with_capacity(text_len);
        for segment in event.segs {
            if let Some(part) = segment.utf8 {
                text.push_str(&part);
            }
        }

        if has_text(&text) && end_ms > start_ms {
            segments.push(TranscriptSegment {
                start_ms,
                end_ms,
                text,
            });
        }
    }

    if segments.is_empty() {
        return Err(transcript_error(
            video_id,
            "json3 contained no usable captions",
        ));
    }

    Ok(segments)
}

fn parse_vtt_transcript(
    video_id: &str,
    body: &str,
) -> youtube_ingest::Result<Vec<TranscriptSegment>> {
    let mut segments = Vec::new();
    let mut lines = body.lines().peekable();

    while let Some(line) = lines.next() {
        if !line.contains("-->") {
            continue;
        }

        let Some((start, rest)) = line.split_once("-->") else {
            continue;
        };
        let end = rest.split_whitespace().next().unwrap_or_default();
        let Some(start_ms) = parse_vtt_timestamp_ms(start.trim()) else {
            continue;
        };
        let Some(end_ms) = parse_vtt_timestamp_ms(end.trim()) else {
            continue;
        };

        let mut text = String::new();
        while let Some(next) = lines.peek().copied() {
            if next.trim().is_empty() {
                lines.next();
                break;
            }
            if !text.is_empty() {
                text.push(' ');
            }
            append_without_vtt_tags(&mut text, next);
            lines.next();
        }

        if has_text(&text) && end_ms > start_ms {
            segments.push(TranscriptSegment {
                start_ms,
                end_ms,
                text,
            });
        }
    }

    if segments.is_empty() {
        return Err(transcript_error(
            video_id,
            "vtt contained no usable captions",
        ));
    }

    Ok(segments)
}

fn parse_vtt_timestamp_ms(timestamp: &str) -> Option<TimestampMs> {
    let bytes = timestamp.as_bytes();
    let dot = bytes.iter().rposition(|byte| *byte == b'.')?;
    let millis = parse_u32_digits(bytes.get(dot.checked_add(1)?..)?.get(..3)?)?;
    let mut head = bytes.get(..dot)?;
    let seconds = parse_u32_digits(split_last_colon(&mut head)?)?;
    let minutes = if head.contains(&b':') {
        parse_u32_digits(split_last_colon(&mut head)?)?
    } else {
        let minutes = parse_u32_digits(head)?;
        head = b"";
        minutes
    };
    let hours = if head.is_empty() {
        0
    } else if let Some(hours) = split_last_colon(&mut head) {
        parse_u32_digits(hours)?
    } else {
        parse_u32_digits(head)?
    };
    hours
        .checked_mul(3_600_000)?
        .checked_add(minutes.checked_mul(60_000)?)?
        .checked_add(seconds.checked_mul(1_000)?)?
        .checked_add(millis)
}

fn split_last_colon<'a>(head: &mut &'a [u8]) -> Option<&'a [u8]> {
    let colon = head.iter().rposition(|byte| *byte == b':')?;
    let component = head.get(colon.checked_add(1)?..)?;
    *head = head.get(..colon)?;
    Some(component)
}

fn parse_u32_digits(bytes: &[u8]) -> Option<u32> {
    if bytes.is_empty() {
        return None;
    }
    let mut value = 0_u32;
    for &byte in bytes {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value
            .checked_mul(10)?
            .checked_add(u32::from(byte.checked_sub(b'0')?))?;
    }
    Some(value)
}

fn append_without_vtt_tags(output: &mut String, input: &str) {
    let bytes = input.as_bytes();
    let mut cursor = 0_usize;
    while cursor < bytes.len() {
        let Some(rest) = bytes.get(cursor..) else {
            break;
        };
        let Some(relative) = rest.iter().position(|byte| *byte == b'<') else {
            push_utf8(output, rest);
            break;
        };
        if relative > 0
            && let Some(prefix) = rest.get(..relative)
        {
            push_utf8(output, prefix);
        }
        let Some(after_open) = rest.get(relative.saturating_add(1)..) else {
            break;
        };
        let Some(end) = after_open.iter().position(|byte| *byte == b'>') else {
            break;
        };
        cursor = cursor
            .saturating_add(relative)
            .saturating_add(end)
            .saturating_add(2);
    }
}

fn push_utf8(output: &mut String, bytes: &[u8]) {
    if let Ok(text) = std::str::from_utf8(bytes) {
        output.push_str(text);
    }
}

fn timeout_http_client() -> HttpClient {
    HttpClient::builder()
        .timeout(HTTP_TIMEOUT)
        .build()
        .expect("caption HTTP client configuration should be valid")
}

fn preview_error_body(body: &str) -> String {
    let mut preview = String::with_capacity(ERROR_BODY_PREVIEW_BYTES.min(body.len()));
    for character in body.chars() {
        if preview.len() + character.len_utf8() > ERROR_BODY_PREVIEW_BYTES {
            preview.push_str("...");
            return preview;
        }
        preview.push(character);
    }
    preview
}

fn video_url(video_id: &str) -> String {
    format!("{YOUTUBE_WATCH_URL_PREFIX}{video_id}")
}

/// `subject` is the video ID, or the URL for channel-level failures.
fn transcript_error(subject: &str, reason: impl Into<String>) -> IngestError {
    IngestError::TranscriptUnavailable {
        video_id: subject.to_string(),
        reason: reason.into(),
    }
}

fn optional_string(value: &Value, key: &str) -> Option<String> {
    value.get(key)?.as_str().map(ToString::to_string)
}

fn required_string(value: &Value, key: &str, subject: &str) -> youtube_ingest::Result<String> {
    optional_string(value, key)
        .ok_or_else(|| transcript_error(subject, format!("missing required field {key}")))
}

fn normalize_handle(handle: &str) -> String {
    let trimmed = handle.trim();
    if trimmed.starts_with('@') {
        trimmed.to_string()
    } else {
        format!("@{trimmed}")
    }
}

fn seconds_to_ms(seconds: f64) -> Option<u32> {
    if !seconds.is_finite() || seconds < 0.0 {
        return None;
    }
    let millis = seconds * 1000.0;
    if millis > u32::MAX as f64 {
        None
    } else {
        Some(millis.round() as u32)
    }
}

fn compact_date_to_rfc3339(date: &str) -> Option<String> {
    if date.len() != 8 || !date.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some(format!(
        "{}-{}-{}T00:00:00Z",
        &date[0..4],
        &date[4..6],
        &date[6..8]
    ))
}

fn has_text(text: &str) -> bool {
    text.split_whitespace().next().is_some()
}

#[cfg(test)]
mod workload_bench {
    #![allow(
        clippy::arithmetic_side_effects,
        clippy::as_conversions,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::indexing_slicing
    )]
    use super::{parse_json3_transcript, parse_vtt_transcript};
    use std::fmt::Write;
    use std::time::Instant;

    #[allow(clippy::print_stdout)]
    fn report(name: &str, elapsed_ms: u128, iters: u32, checksum: u64) {
        let unit_ns = elapsed_ms
            .saturating_mul(1_000_000)
            .checked_div(u128::from(iters.max(1)))
            .unwrap_or(0);
        println!(
            "BENCH name={name} elapsed_ms={elapsed_ms} iters={iters} unit_ns={unit_ns} checksum={checksum}"
        );
    }

    fn clock_part(total: usize, divisor: usize) -> usize {
        total.checked_div(divisor).unwrap_or(0)
    }

    fn sample_json3() -> String {
        let mut body = String::from("{\"wireMagic\":\"pb3\",\"pens\":[");
        for pen in 0_usize..40 {
            if pen > 0 {
                body.push(',');
            }
            let font = 12_u32
                .saturating_add(u32::try_from(pen.checked_rem(6_usize).unwrap_or(0)).unwrap_or(0));
            write!(
                body,
                "{{\"bs\":{pen},\"fs\":{font},\"fo\":0,\"sc\":\"#fff\"}}"
            )
            .ok();
        }
        body.push_str("],\"wpWinPositions\":[{\"ap\":0,\"ah\":0}],\"events\":[");
        for event in 0_usize..3_000 {
            if event > 0 {
                body.push(',');
            }
            let start = event.saturating_mul(1_600);
            write!(
                body,
                "{{\"tStartMs\":{start},\"dDurationMs\":1500,\"wWinId\":1,\"segs\":[{{\"utf8\":\"word{event} continues \"}},{{\"utf8\":\"here\\nit's fine\"}}]}}"
            )
            .ok();
        }
        body.push_str("]}");
        body
    }

    fn sample_vtt() -> String {
        let mut body = String::from("WEBVTT\n\n");
        for cue in 0_usize..3_000 {
            let start = cue.saturating_mul(1_600);
            let end = start.saturating_add(1_500);
            write!(
                body,
                "{:02}:{:02}:{:02}.000 --> {:02}:{:02}:{:02}.500 align:start\n<v Speaker>word{cue}</v> continues here\n\n",
                clock_part(start, 3_600_000),
                clock_part(start, 60_000).checked_rem(60).unwrap_or(0),
                clock_part(start, 1_000).checked_rem(60).unwrap_or(0),
                clock_part(end, 3_600_000),
                clock_part(end, 60_000).checked_rem(60).unwrap_or(0),
                clock_part(end, 1_000).checked_rem(60).unwrap_or(0),
            )
            .ok();
        }
        body
    }

    #[test]
    #[ignore = "release timing harness; run scripts/perf/hot-paths.sh"]
    fn workload_caption_parse() {
        let json3 = sample_json3();
        let vtt = sample_vtt();
        let iters = 20_u32;
        let mut checksum = 0_u64;
        let started = Instant::now();
        for _ in 0..iters {
            let segments =
                parse_json3_transcript("video", std::hint::black_box(&json3)).expect("json3");
            checksum = checksum.wrapping_add(u64::try_from(segments.len()).unwrap_or(0));
            checksum = checksum.wrapping_add(u64::try_from(segments[0].text.len()).unwrap_or(0));
        }
        report(
            "parse_json3",
            started.elapsed().as_millis(),
            iters,
            std::hint::black_box(checksum),
        );

        let mut checksum = 0_u64;
        let started = Instant::now();
        for _ in 0..iters {
            let segments = parse_vtt_transcript("video", std::hint::black_box(&vtt)).expect("vtt");
            checksum = checksum.wrapping_add(u64::try_from(segments.len()).unwrap_or(0));
            checksum = checksum.wrapping_add(u64::try_from(segments[0].text.len()).unwrap_or(0));
        }
        report(
            "parse_vtt",
            started.elapsed().as_millis(),
            iters,
            std::hint::black_box(checksum),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unreadable_cache_entries_are_misses_and_writes_leave_no_temp_files() {
        let cache_dir = env::temp_dir().join(format!(
            "ytsearch-transcript-cache-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&cache_dir);
        fs::create_dir_all(&cache_dir).unwrap();
        let source = YtDlpTranscriptSource::with_binary("yt-dlp").with_cache_dir(&cache_dir);

        fs::write(transcript_cache_path(&cache_dir, "video1"), "").unwrap();
        assert!(source.cached_transcript("video1").unwrap().is_none());

        let transcript = vec![TranscriptSegment {
            start_ms: 0,
            end_ms: 1_000,
            text: "hello".to_string(),
        }];
        source
            .write_cached_transcript("video1", &transcript)
            .unwrap();
        assert_eq!(
            source.cached_transcript("video1").unwrap(),
            Some(transcript)
        );
        let names = fs::read_dir(&cache_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(names, ["video1.json"]);
        let _ = fs::remove_dir_all(&cache_dir);
    }

    #[test]
    fn selects_json3_manual_caption_before_automatic_caption() {
        let video = serde_json::json!({
            "subtitles": {
                "en": [
                    { "ext": "vtt", "url": "https://example.com/manual.vtt" },
                    { "ext": "json3", "url": "https://example.com/manual.json3" }
                ]
            },
            "automatic_captions": {
                "en": [
                    { "ext": "json3", "url": "https://example.com/auto.json3" }
                ]
            }
        });

        let track = select_caption_track(&video).unwrap();

        assert_eq!(track.extension, "json3");
        assert_eq!(track.language, "en");
        assert_eq!(track.url, "https://example.com/manual.json3");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn audio_download_inherits_session_and_commits_only_complete_files() {
        use std::os::unix::fs::PermissionsExt;
        const CHILD: &str = "YTSEARCH_AUDIO_SESSION_TEST_CHILD";
        if env::var_os(CHILD).is_none() {
            // Isolate environment settings from the other concurrently running tests.
            let result = std::process::Command::new(env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tests::audio_download_inherits_session_and_commits_only_complete_files",
                ])
                .env(CHILD, "1")
                .env(YT_DLP_COOKIES_FILE_ENV, "/fixture/session cookies.txt")
                .env(YT_DLP_EXTRACTOR_ARGS_ENV, "youtube:player_client=web")
                .env(YT_DLP_USER_AGENT_ENV, "fixture session agent")
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stdout)
            );
            return;
        }
        let fixture =
            env::temp_dir().join(format!("ytsearch-audio-session-{}", std::process::id()));
        fs::create_dir_all(&fixture).unwrap();
        let binary = fixture.join("yt-dlp");
        fs::write(
            &binary,
            r#"#!/bin/sh
set -eu
cookies= extractor= agent= output= url=
while [ "$#" -gt 0 ]; do
  case "$1" in
    --cookies) cookies="$2"; shift 2 ;;
    --extractor-args) extractor="$2"; shift 2 ;;
    --user-agent) agent="$2"; shift 2 ;;
    -o) output="$2"; shift 2 ;;
    *) url="$1"; shift ;;
  esac
done
[ "$cookies" = '/fixture/session cookies.txt' ]
[ "$extractor" = 'youtube:player_client=web' ]
[ "$agent" = 'fixture session agent' ]
case "$url" in
  *slow) exec sleep 10 ;;
esac
bytes=32000
case "$url" in
  *empty) bytes=78 ;;
esac
head -c "$bytes" /dev/zero > "${output%.*}.wav"
case "$url" in
  *fail) exit 1 ;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
        let source = YtDlpTranscriptSource::with_binary(binary.to_string_lossy());
        let audio = fixture.join("audio.wav");
        source
            .download_audio("good", &audio, Duration::from_secs(2), 40_000)
            .await
            .unwrap();
        assert_eq!(fs::metadata(&audio).unwrap().len(), 32_000);
        fs::write(&audio, "keep existing complete audio").unwrap();
        assert!(
            source
                .download_audio("fail", &audio, Duration::from_secs(2), 40_000)
                .await
                .is_err()
        );
        assert_eq!(
            fs::read_to_string(&audio).unwrap(),
            "keep existing complete audio"
        );
        assert!(
            source
                .download_audio("empty", &audio, Duration::from_secs(2), 40_000)
                .await
                .is_err()
        );
        assert!(
            source
                .download_audio("slow", &audio, Duration::from_millis(40), 40_000)
                .await
                .is_err()
        );
        assert!(fs::read_dir(&fixture).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".download-")
        }));
        fs::remove_dir_all(fixture).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bounded_ytdlp_fallback_reads_the_requested_caption_file() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = env::temp_dir().join(format!(
            "ytsearch-ytdlp-fallback-fixture-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&fixture);
        fs::create_dir_all(&fixture).unwrap();
        let binary = fixture.join("fake-yt-dlp");
        fs::write(
            &binary,
            r#"#!/bin/sh
set -eu
while [ "$#" -gt 0 ]; do
  case "$1" in
    --paths) output_dir="$2"; shift 2 ;;
    --sub-langs) language="$2"; shift 2 ;;
    --sub-format) extension="$2"; shift 2 ;;
    *) shift ;;
  esac
done
printf '%s' '{"events":[{"tStartMs":1000,"dDurationMs":2000,"segs":[{"utf8":"fallback works"}]}]}' \
  >"$output_dir/video-id.$language.$extension"
"#,
        )
        .unwrap();
        let mut permissions = fs::metadata(&binary).unwrap().permissions();
        permissions.set_mode(0o700);
        fs::set_permissions(&binary, permissions).unwrap();

        let source = YtDlpTranscriptSource::with_binary(binary.to_string_lossy().into_owned());
        let body = source
            .fetch_caption_with_ytdlp(
                "video-id",
                &CaptionTrack {
                    url: "https://example.com/throttled".to_string(),
                    extension: "json3".to_string(),
                    language: "en".to_string(),
                },
            )
            .await
            .unwrap();
        let transcript = parse_json3_transcript("video-id", &body).unwrap();

        assert_eq!(transcript.len(), 1);
        assert_eq!(transcript[0].text, "fallback works");
        fs::remove_dir_all(fixture).unwrap();
    }

    #[test]
    fn files_video_metadata_under_the_canonical_creator_id() {
        // The YouTube API source and every indexing path use this form; a
        // raw `@Handle` here filed `index-video` chunks under another creator.
        let video = serde_json::json!({
            "title": "Example video",
            "channel_id": "UCexample",
            "uploader": "Example",
            "uploader_id": "@Example",
        });
        let metadata = metadata_from_video_json(&video, "video1").unwrap();
        assert_eq!(metadata.youtuber.id, "example");
        assert_eq!(metadata.youtuber.handle, "@Example");
    }

    #[test]
    fn parses_json3_transcript() {
        let body = r#"{
            "events": [
                { "tStartMs": 1000, "dDurationMs": 2000, "segs": [{ "utf8": "hello " }, { "utf8": "world" }] },
                { "tStartMs": 3000, "dDurationMs": 1000, "segs": [{ "utf8": "\n" }] }
            ]
        }"#;

        let segments = parse_json3_transcript("abc", body).unwrap();

        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].start_ms, 1_000);
        assert_eq!(segments[0].end_ms, 3_000);
        assert_eq!(segments[0].text, "hello world");
    }

    #[test]
    fn negative_json3_timestamps_do_not_discard_the_whole_transcript() {
        let body = r#"{"events":[
            {"tStartMs":-10,"dDurationMs":1010,"segs":[{"utf8":"opening words"}]},
            {"tStartMs":1000,"dDurationMs":-10,"segs":[{"utf8":"invalid duration"}]},
            {"tStartMs":2000,"dDurationMs":1000,"segs":[{"utf8":"later words"}]}
        ]}"#;

        let segments = parse_json3_transcript("negative-offset", body).unwrap();
        assert_eq!(segments.len(), 2);
        assert_eq!((segments[0].start_ms, segments[0].end_ms), (0, 1000));
        assert_eq!(segments[0].text, "opening words");
        assert_eq!((segments[1].start_ms, segments[1].end_ms), (2000, 3000));
    }

    #[test]
    fn vtt_timestamps_ignore_extra_hour_fields_and_unclosed_tags() {
        assert_eq!(parse_vtt_timestamp_ms("01:02.250"), Some(62_250));
        assert_eq!(parse_vtt_timestamp_ms("9:01:02:03.500"), Some(3_723_500));
        assert_eq!(parse_vtt_timestamp_ms("1:2:3:04:05.009"), Some(11_045_009));
        assert_eq!(parse_vtt_timestamp_ms("3:04:06.000"), Some(11_046_000));
        let body = "\
WEBVTT

01:02.250 --> 9:01:02:03.500 align:start
plain café <v Speaker>kept</v> tail

1:2:3:04:05.009 --> 3:04:06.000
unclosed <v Speaker rest
";
        let segments = parse_vtt_transcript("video", body).expect("vtt");
        assert_eq!(
            segments.len(),
            2,
            "{:?}",
            segments
                .iter()
                .map(|segment| (segment.start_ms, segment.end_ms, segment.text.as_str()))
                .collect::<Vec<_>>()
        );
        assert_eq!(segments[0].start_ms, 62_250);
        assert_eq!(segments[0].end_ms, 3_723_500);
        assert_eq!(segments[0].text, "plain café kept tail");
        assert_eq!(segments[1].start_ms, 11_045_009);
        assert_eq!(segments[1].end_ms, 11_046_000);
        assert_eq!(segments[1].text, "unclosed ");
    }

    #[test]
    fn parses_vtt_transcript() {
        let body = "WEBVTT\n\n00:00:01.000 --> 00:00:03.500\n<v Speaker>hello</v> world\n";

        let segments = parse_vtt_transcript("abc", body).unwrap();

        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].start_ms, 1_000);
        assert_eq!(segments[0].end_ms, 3_500);
        assert_eq!(segments[0].text, "hello world");
    }

    #[test]
    fn parses_channel_metadata_and_avatar_from_single_playlist_json() {
        let value = serde_json::json!({
            "id": "UCchannel",
            "channel": "Example Creator",
            "channel_id": "UCchannel",
            "uploader_id": "@example",
            "thumbnails": [
                { "url": "https://example.com/avatar-small.jpg", "width": 100, "height": 100 },
                { "url": "https://example.com/avatar-large.jpg", "width": 900, "height": 900 }
            ],
            "entries": [{
                "id": "video-id",
                "title": "Video title",
                "channel_id": "UCchannel",
                "channel": "Example Creator",
                "uploader_id": "@example"
            }]
        });

        let feed = ytdlp_channel_feed_from_json(&value, "@fallback");

        assert_eq!(feed.handle, "@example");
        assert_eq!(feed.channel_id, "UCchannel");
        assert_eq!(feed.title, "Example Creator");
        assert_eq!(
            feed.avatar_url.as_deref(),
            Some("https://example.com/avatar-large.jpg")
        );
        assert_eq!(feed.videos.len(), 1);
    }

    #[test]
    fn retries_rate_limits_and_transient_transport_failures() {
        assert!(is_retryable_caption_error(&transcript_error(
            "video",
            "caption request returned 429 Too Many Requests"
        )));
        assert!(is_retryable_caption_error(&transcript_error(
            "video",
            "caption request failed: connection reset"
        )));
        assert!(!is_retryable_caption_error(&transcript_error(
            "video",
            "caption request returned 404 Not Found"
        )));
    }

    #[test]
    fn rate_limit_backoff_grows_and_is_capped() {
        let error = transcript_error("video", "caption request returned 429 Too Many Requests");
        let first = caption_retry_delay(1, &error);
        let fourth = caption_retry_delay(4, &error);
        let last = caption_retry_delay(12, &error);

        assert!(fourth > first);
        assert_eq!(last, Duration::from_secs(MAX_RATE_LIMIT_RETRY_SECONDS));
    }

    #[tokio::test]
    async fn video_json_handoff_is_shared_and_one_shot() {
        let source = YtDlpTranscriptSource::new();
        source
            .remember_video_json("video-id", serde_json::json!({"title": "test"}))
            .await;

        let clone = source.clone();
        assert_eq!(
            clone.take_video_json("video-id").await,
            Some(serde_json::json!({"title": "test"}))
        );
        assert_eq!(source.take_video_json("video-id").await, None);
    }
}
