//! Peak heap while the artwork decoders work at once on large pictures:
//! `cargo test -p ytm-ui --release --test decode_peak -- --ignored --nocapture`
//!
//! Public API only, so the same file runs on an older checkout.

use std::alloc::{GlobalAlloc, Layout, System};
use std::io::Cursor;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use ytm_ui::images::{DecodeLimits, decode_artwork};

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

struct Counting;

// SAFETY: every call is forwarded to `System`; only sizes are recorded.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let live = LIVE.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
        PEAK.fetch_max(live, Ordering::Relaxed);
        // SAFETY: the caller's contract is System's.
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: the caller's contract is System's.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

#[test]
#[ignore = "measurement: run by hand in release"]
fn decode_peak() {
    for (side, target) in [(544, 220), (1200, 220), (2000, 544), (2400, 1024)] {
        let image = image::RgbImage::from_fn(side, side, |x, y| {
            image::Rgb([(x * 7) as u8, (y * 5) as u8, ((x * y) % 251) as u8])
        });
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgb8(image)
            .write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Jpeg)
            .expect("jpeg");
        let before = LIVE.load(Ordering::Relaxed);
        PEAK.store(before, Ordering::Relaxed);
        let started = Instant::now();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..4 {
                        let picture =
                            decode_artwork(&bytes, [target, target], &DecodeLimits::default());
                        assert!(picture.is_ok(), "{side}: {picture:?}");
                    }
                });
            }
        });
        println!(
            "decode_peak source={side} target={target} peak={:.1}MiB ms={}",
            (PEAK.load(Ordering::Relaxed) - before) as f64 / 1_048_576.0,
            started.elapsed().as_millis()
        );
    }
}
