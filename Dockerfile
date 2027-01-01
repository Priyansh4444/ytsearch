FROM rust:1-bookworm AS builder
WORKDIR /app
# Blood, which builds crates/youtube_time, compiles through Clang 16 or newer.
RUN apt-get update && apt-get install -y --no-install-recommends clang-16
COPY . .
RUN cargo build --locked --release -p youtube_api -p youtube_cli

FROM denoland/deno:bin-2.9.7 AS deno

FROM debian:bookworm-slim AS asr-builder
RUN apt-get update \
    && apt-get install -y --no-install-recommends curl ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY scripts/build-transcriber.sh /tmp/build-transcriber.sh
RUN /bin/sh /tmp/build-transcriber.sh

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates ffmpeg python3-pip \
    && python3 -m pip install --no-cache-dir --break-system-packages --upgrade 'yt-dlp[default]' \
    && rm -rf /var/lib/apt/lists/*
COPY --from=deno /deno /usr/local/bin/deno
COPY --from=asr-builder /opt/ytsearch-asr /opt/ytsearch-asr
RUN ln -s /opt/ytsearch-asr/bin/crispasr /usr/local/bin/crispasr \
    && ln -s /opt/ytsearch-asr/share /usr/local/share/ytsearch-asr \
    && ffmpeg -loglevel error -f lavfi -i anullsrc=r=16000:cl=mono -t 1 /tmp/silence.wav \
    && crispasr -m /usr/local/share/ytsearch-asr/cohere-transcribe-2-nano-q8_0.gguf \
      -f /tmp/silence.wav -l en -ng -ojf -of /tmp/silence -t 1 >/dev/null 2>&1 \
    && grep -q '"transcription"' /tmp/silence.json \
    && rm /tmp/silence.*
COPY --from=builder /app/target/release/youtube-api /usr/local/bin/youtube-api
COPY --from=builder /app/target/release/ytsearch /usr/local/bin/ytsearch
COPY scripts/cloud-index-queue-entrypoint.sh /usr/local/bin/cloud-index-queue
# `ytsearch publish` rebuilds each generation from the reader's base corpus:
# the same empty files Dockerfile.raw-search-selfhost creates. Not under /data,
# which compose mounts over.
RUN base=/usr/local/share/ytsearch/empty-base \
    && install -d "$base" \
    && : | gzip -n > "$base/youtube_transcript_chunks.jsonl.gz" \
    && : | gzip -n > "$base/youtube_youtubers.jsonl.gz"
ENV RAW_SEARCH_BASE_CHUNKS_GZIP=/usr/local/share/ytsearch/empty-base/youtube_transcript_chunks.jsonl.gz
ENV RAW_SEARCH_BASE_CHANNELS_GZIP=/usr/local/share/ytsearch/empty-base/youtube_youtubers.jsonl.gz
ENV YTSEARCH_API_ADDR=0.0.0.0:8787
EXPOSE 8787
CMD ["youtube-api"]
