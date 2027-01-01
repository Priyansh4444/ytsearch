//! Gives memory that searches have freed back to the kernel.
//!
//! A broad search allocates and frees a few hundred megabytes of match lists
//! on several threads. glibc gives each thread its own arena and shrinks an
//! arena only from its top, so most of that stays inside the process. On the
//! 9.87M-line index the reader's anonymous memory grew from 28 MB at start to
//! 194 MB and stayed there (`docs/experiments/index-next-2027-01.md`).
//!
//! That memory cannot be paged out on a Machine without swap, so it is taken
//! from the page cache that keeps the index fast. Two settings bound it:
//!
//! - one arena, so a block freed by one thread is reused by the next;
//! - a trim of the free pages that remain, every few seconds.
//!
//! Neither changes what a search computes. Giving every large block its own
//! mapping (`M_MMAP_THRESHOLD`) settled lower still, but each search then
//! paid to fault its buffers in again: 24 to 36% more time over the workload.

use std::time::Duration;

/// Search threads share one arena. Two left 147 MB in the process.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
const ARENAS: libc::c_int = 1;

/// How often freed pages inside the heap are returned.
const TRIM_INTERVAL: Duration = Duration::from_secs(5);

/// Limits the allocator to one arena. Call it before any other thread starts,
/// because an arena that exists is never removed. Returns whether the
/// allocator accepted the setting.
#[must_use]
pub fn bound_heap_retention() -> bool {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: `mallopt` takes the allocator's own lock and only stores
        // the parameter. Blocks already handed out are not touched.
        unsafe { libc::mallopt(libc::M_ARENA_MAX, ARENAS) == 1 }
    }
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    {
        false
    }
}

/// Returns free pages inside the heap to the kernel.
pub fn return_freed_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: `malloc_trim` is thread-safe. It releases only pages that
        // hold no live block, so no Rust allocation is invalidated.
        unsafe {
            libc::malloc_trim(0);
        }
    }
}

/// Trims the heap every few seconds for the life of the process. A trim with
/// nothing to return walks the free lists and costs well under a millisecond.
///
/// # Errors
///
/// Fails when the operating system cannot start the thread.
pub fn trim_heap_in_background() -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("raw-heap-trim".to_string())
        .spawn(|| {
            loop {
                std::thread::sleep(TRIM_INTERVAL);
                return_freed_memory();
            }
        })
        .map(|_| ())
}

#[cfg(all(test, target_os = "linux", target_env = "gnu"))]
mod tests {
    use super::*;

    const BLOCKS: usize = 64 * 1024;
    const BLOCK_BYTES: usize = 1024;

    fn anonymous_kilobytes() -> Option<u64> {
        std::fs::read_to_string("/proc/self/status")
            .ok()?
            .lines()
            .find_map(|line| line.strip_prefix("RssAnon:"))?
            .trim()
            .trim_end_matches(" kB")
            .trim()
            .parse()
            .ok()
    }

    /// Small blocks come from the heap, not from mappings of their own. The
    /// live block allocated last pins the top of the heap, so freeing the
    /// others returns nothing until a trim.
    #[test]
    fn a_trim_returns_freed_small_blocks_below_a_live_one() {
        assert!(bound_heap_retention());
        let before = anonymous_kilobytes();
        let blocks: Vec<Vec<u8>> = (0..BLOCKS).map(|_| vec![1_u8; BLOCK_BYTES]).collect();
        let pin = vec![1_u8; BLOCK_BYTES];
        let held = anonymous_kilobytes();
        assert!(
            matches!((before, held), (Some(before), Some(held)) if held >= before + 48 * 1024),
            "the blocks were never resident: {before:?} kB to {held:?} kB"
        );
        drop(blocks);
        return_freed_memory();
        let after = anonymous_kilobytes();
        assert_eq!(pin[0], 1);
        assert!(
            matches!((held, after), (Some(held), Some(after)) if after + 32 * 1024 <= held),
            "a trim returned too little: {held:?} kB to {after:?} kB"
        );
    }
}
