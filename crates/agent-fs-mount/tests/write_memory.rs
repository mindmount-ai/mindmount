//! Its own test binary: it measures the whole process's heap with a counting allocator.

#[allow(dead_code)] // this binary uses only a few of the shared helpers
mod common;

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use bytes::Bytes;
use common::{Harness, write_mode};

struct Counting;

static CURRENT: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

// SAFETY: each method forwards its arguments unchanged to `System`, so `System`'s guarantees
// hold; the counters only read `layout`.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller upholds `GlobalAlloc::alloc`'s contract, passed on unchanged.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            let now = CURRENT.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            PEAK.fetch_max(now, Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from `alloc` above, which got it from `System` with this `layout`.
        unsafe { System.dealloc(ptr, layout) };
        CURRENT.fetch_sub(layout.size(), Ordering::Relaxed);
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const FILE_BYTES: usize = 48 * 1024 * 1024;
/// One 1 MiB range at a time plus HTTP and server overhead; loading the whole file would be 48 MiB.
const ALLOWED_GROWTH: usize = 16 * 1024 * 1024;

#[tokio::test]
async fn a_partial_write_to_a_large_file_keeps_memory_bounded() {
    let h = Harness::new().await;
    h.put("/huge.bin", vec![1u8; FILE_BYTES]).await; // freed before measuring
    let ino = h.ino("/huge.bin").await;
    let baseline = CURRENT.load(Ordering::Relaxed);
    PEAK.store(baseline, Ordering::Relaxed);
    let opened = h.core.open(ino, write_mode()).await.unwrap();
    h.core
        .write(opened.fh, 10, Bytes::from_static(b"patch"))
        .await
        .unwrap();
    let grew = PEAK.load(Ordering::Relaxed).saturating_sub(baseline);
    assert!(
        grew < ALLOWED_GROWTH,
        "loading grew the heap by {grew} bytes"
    );
    h.core.release(opened.fh).await;
}
