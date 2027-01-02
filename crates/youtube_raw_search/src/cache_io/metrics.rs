use std::{
    cell::RefCell,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Default)]
struct WriterMetrics {
    reclaims: u64,
    advised_bytes: u64,
    flush_nanos: u64,
    sync_nanos: u64,
    advise_nanos: u64,
    seeks: u64,
    seek_flush_nanos: u64,
    seek_nanos: u64,
}

#[derive(Clone, Copy, Default)]
struct PublicationIoMetrics {
    writer: WriterMetrics,
    reader_reclaims: u64,
    reader_advised_bytes: u64,
    reader_advise_nanos: u64,
}

thread_local! {
    static ACTIVE_METRICS: RefCell<Option<PublicationIoMetrics>> = const { RefCell::new(None) };
}

pub(super) struct PublicationIoMeasurement {
    wall_started: Instant,
    thread_cpu_started: Option<u64>,
}

impl PublicationIoMeasurement {
    pub(super) fn start() -> Self {
        ACTIVE_METRICS
            .with(|metrics| *metrics.borrow_mut() = Some(PublicationIoMetrics::default()));
        Self {
            wall_started: Instant::now(),
            thread_cpu_started: thread_cpu_nanos(),
        }
    }
}

impl Drop for PublicationIoMeasurement {
    fn drop(&mut self) {
        let metrics = ACTIVE_METRICS.with(|metrics| metrics.borrow_mut().take());
        let Some(metrics) = metrics else {
            return;
        };
        let thread_cpu_nanos = self
            .thread_cpu_started
            .zip(thread_cpu_nanos())
            .map(|(started, finished)| finished.saturating_sub(started));
        tracing::info!(
            wall_ms = duration_millis(self.wall_started.elapsed()),
            thread_cpu_ms = thread_cpu_nanos.map(nanos_millis),
            writer_reclaims = metrics.writer.reclaims,
            writer_advised_bytes = metrics.writer.advised_bytes,
            writer_flush_ms = nanos_millis(metrics.writer.flush_nanos),
            writer_sync_ms = nanos_millis(metrics.writer.sync_nanos),
            writer_advise_ms = nanos_millis(metrics.writer.advise_nanos),
            writer_seeks = metrics.writer.seeks,
            writer_seek_flush_ms = nanos_millis(metrics.writer.seek_flush_nanos),
            writer_seek_ms = nanos_millis(metrics.writer.seek_nanos),
            reader_reclaims = metrics.reader_reclaims,
            reader_advised_bytes = metrics.reader_advised_bytes,
            reader_advise_ms = nanos_millis(metrics.reader_advise_nanos),
            "raw publication I/O summary"
        );
    }
}

pub(super) fn record_writer(advised_bytes: u64, flush: Duration, sync: Duration, advise: Duration) {
    with_active(|metrics| {
        let writer = &mut metrics.writer;
        writer.reclaims = writer.reclaims.saturating_add(1);
        writer.advised_bytes = writer.advised_bytes.saturating_add(advised_bytes);
        writer.flush_nanos = writer.flush_nanos.saturating_add(duration_nanos(flush));
        writer.sync_nanos = writer.sync_nanos.saturating_add(duration_nanos(sync));
        writer.advise_nanos = writer.advise_nanos.saturating_add(duration_nanos(advise));
    });
}

pub(super) fn record_reader(advised_bytes: u64, advise: Duration) {
    with_active(|metrics| {
        metrics.reader_reclaims = metrics.reader_reclaims.saturating_add(1);
        metrics.reader_advised_bytes = metrics.reader_advised_bytes.saturating_add(advised_bytes);
        metrics.reader_advise_nanos = metrics
            .reader_advise_nanos
            .saturating_add(duration_nanos(advise));
    });
}

pub(super) fn record_seek(flush: Duration, seek: Duration) {
    with_active(|metrics| {
        let writer = &mut metrics.writer;
        writer.seeks = writer.seeks.saturating_add(1);
        writer.seek_flush_nanos = writer
            .seek_flush_nanos
            .saturating_add(duration_nanos(flush));
        writer.seek_nanos = writer.seek_nanos.saturating_add(duration_nanos(seek));
    });
}

/// Updates the current thread's metrics, if a measurement is active.
fn with_active(update: impl FnOnce(&mut PublicationIoMetrics)) {
    ACTIVE_METRICS.with(|metrics| metrics.borrow_mut().as_mut().map(update));
}

fn duration_nanos(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

fn duration_millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn nanos_millis(nanos: u64) -> f64 {
    nanos as f64 / 1_000_000.0
}

#[cfg(target_os = "linux")]
fn thread_cpu_nanos() -> Option<u64> {
    let mut value = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime writes to the valid stack-owned timespec and does
    // not retain the pointer.
    let result = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut value) };
    if result != 0 || value.tv_sec < 0 || value.tv_nsec < 0 {
        return None;
    }
    let seconds = u64::try_from(value.tv_sec).ok()?;
    let nanos = u64::try_from(value.tv_nsec).ok()?;
    seconds.checked_mul(1_000_000_000)?.checked_add(nanos)
}

#[cfg(not(target_os = "linux"))]
fn thread_cpu_nanos() -> Option<u64> {
    None
}
