//! Where the UI's memory goes, headless and offline:
//! `cargo test -p ytm-ui --release --test memory_report -- --ignored --nocapture`.
//!
//! Counts the Rust heap (live, peak, large blocks by call site) and reads
//! `/proc/self/smaps_rollup` (Linux only). The fonts are this machine's, so
//! sizes differ on Windows; what is on the heap and what is not does not. No
//! GPU is involved: textures, swap chains and driver memory are not seen here.

use std::alloc::{GlobalAlloc, Layout, System};
use std::backtrace::Backtrace;
use std::cell::Cell;
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use egui::{CentralPanel, Context, RawInput, Rect, pos2, vec2};
use ytm_ui::widgets::fonts::{self, FontState};

/// Blocks at least this large are listed with their call site.
const LARGE: usize = 512 * 1024;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static SITES: Mutex<Option<HashMap<usize, (usize, String)>>> = Mutex::new(None);
thread_local! { static BUSY: Cell<bool> = const { Cell::new(false) }; }

fn tracked(work: impl FnOnce(&mut HashMap<usize, (usize, String)>)) {
    if BUSY.try_with(|b| b.replace(true)) != Ok(false) {
        return;
    }
    if let Ok(mut sites) = SITES.lock() {
        work(sites.get_or_insert_with(HashMap::new));
    }
    let _ = BUSY.try_with(|b| b.set(false));
}

/// The frames of this repository and of the crates that hold memory.
fn site() -> String {
    let trace = Backtrace::force_capture().to_string();
    let frames: Vec<&str> = trace
        .lines()
        .filter_map(|line| line.trim().split_once(": ").map(|(_, name)| name))
        .filter(|name| {
            ["ytm_", "epaint::", "egui::", "image::", "std::fs"].iter().any(|k| name.contains(k))
                && !name.contains("memory_report::")
        })
        .take(3)
        .collect();
    frames.join(" <- ")
}

struct Counting;

impl Counting {
    fn added(ptr: *mut u8, size: usize) {
        if ptr.is_null() {
            return;
        }
        let live = LIVE.fetch_add(size, Ordering::Relaxed) + size;
        PEAK.fetch_max(live, Ordering::Relaxed);
        if size >= LARGE {
            tracked(|sites| {
                sites.insert(ptr as usize, (size, site()));
            });
        }
    }
    fn removed(ptr: *mut u8, size: usize) {
        LIVE.fetch_sub(size, Ordering::Relaxed);
        if size >= LARGE {
            tracked(|sites| {
                sites.remove(&(ptr as usize));
            });
        }
    }
}

// SAFETY: every call is forwarded to `System`; only sizes are recorded.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's contract is System's.
        let ptr = unsafe { System.alloc(layout) };
        Self::added(ptr, layout.size());
        ptr
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        Self::removed(ptr, layout.size());
        // SAFETY: the caller's contract is System's.
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new: usize) -> *mut u8 {
        // SAFETY: the caller's contract is System's.
        let moved = unsafe { System.realloc(ptr, layout, new) };
        if !moved.is_null() {
            Self::removed(ptr, layout.size());
            Self::added(moved, new);
        }
        moved
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

fn smaps(field: &str) -> f64 {
    std::fs::read_to_string("/proc/self/smaps_rollup")
        .unwrap_or_default()
        .lines()
        .find_map(|line| line.strip_prefix(field)?.split_whitespace().next()?.parse::<f64>().ok())
        .unwrap_or(0.0)
        / 1024.0
}

fn mib(bytes: usize) -> f64 {
    bytes as f64 / 1_048_576.0
}

fn report(phase: &str, ctx: &Context) {
    let [w, h] = ctx.fonts(|fonts| fonts.font_image_resolution());
    println!(
        "phase={phase} heap_live={:.1} heap_peak={:.1} anonymous={:.1} private_dirty={:.1} \
         private_clean={:.1} atlas={:.1} (MiB)",
        mib(LIVE.load(Ordering::Relaxed)),
        mib(PEAK.load(Ordering::Relaxed)),
        smaps("Anonymous:"),
        smaps("Private_Dirty:"),
        smaps("Private_Clean:"),
        mib(w * h * 4),
    );
}

/// Anonymous memory by kind of mapping.
fn mappings() {
    let mut totals: HashMap<String, usize> = HashMap::new();
    let mut kind = String::new();
    for line in std::fs::read_to_string("/proc/self/smaps").unwrap_or_default().lines() {
        let mut words = line.split_whitespace();
        let Some(first) = words.next() else { continue };
        if let Some((from, to)) = first.split_once('-') {
            let size = usize::from_str_radix(to, 16).unwrap_or(0)
                - usize::from_str_radix(from, 16).unwrap_or(0);
            kind = match words.nth(4) {
                Some(name) if name.starts_with('[') => name.to_owned(),
                Some(_) => "files (written pages)".to_owned(),
                None if size >= 32 << 20 => "allocator arenas".to_owned(),
                None => "other anonymous (stacks, mapped blocks)".to_owned(),
            };
        } else if first == "Anonymous:" {
            *totals.entry(kind.clone()).or_default() +=
                words.next().and_then(|kib| kib.parse::<usize>().ok()).unwrap_or(0);
        }
    }
    for (kind, kib) in totals.into_iter().filter(|(_, kib)| *kib > 0) {
        println!("mapping anonymous={:.1}MiB {kind}", kib as f64 / 1024.0);
    }
}

fn frame(ctx: &Context, state: &mut FontState, texts: &[String]) {
    let input = RawInput {
        screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 800.0))),
        max_texture_side: Some(16_384),
        ..Default::default()
    };
    let mut output = ctx.run_ui(input, |ui| {
        fonts::ensure_for_texts(ui.ctx(), state, texts);
        CentralPanel::default().show(ui, |ui| {
            for text in texts {
                ui.label(text);
            }
        });
    });
    // As the painter does: the pictures are dropped once uploaded.
    let shapes = std::mem::take(&mut output.shapes);
    drop(ctx.tessellate(shapes, output.pixels_per_point));
    output.textures_delta.clear();
}

/// Frames until the background font reads have arrived.
fn settle(ctx: &Context, state: &mut FontState, texts: &[String]) {
    for _ in 0..40 {
        frame(ctx, state, texts);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[test]
#[ignore = "measurement: run by hand in release"]
fn memory_report() {
    let ctx = Context::default();
    let mut state = FontState::default();
    report("start", &ctx);
    let latin: Vec<String> = (0..30).map(|i| format!("Quiet Signals {i} - Nova Vale")).collect();
    settle(&ctx, &mut state, &latin);
    report("latin-page", &ctx);
    let mut mixed = latin.clone();
    mixed.extend(
        [
            "夜に駆ける ヨアソビ",
            "밤편지 아이유",
            "晴天 周杰倫",
            "🎵🔥 Lo-Fi ✨",
            "שלום עולם",
            "مرحبا بالعالم",
            "เพลงไทย",
            "नमस्ते दुनिया",
            "★ ♫ → ᎣᏏᏲ",
        ]
        .map(String::from),
    );
    settle(&ctx, &mut state, &mixed);
    report("all-scripts", &ctx);
    println!("fallback faces: {:?}", state.loaded_paths());
    // A long library of distinct ideographs, a page at a time.
    for page in 0..40u32 {
        let texts: Vec<String> = (0..25u32)
            .map(|row| {
                (0..12).filter_map(|c| char::from_u32(0x4E00 + page * 300 + row * 12 + c)).collect()
            })
            .collect();
        frame(&ctx, &mut state, &texts);
    }
    settle(&ctx, &mut state, &mixed);
    report("after-cjk-scroll", &ctx);
    let started = std::time::Instant::now();
    ytm_os::diag::release_free_memory();
    println!("release_free_memory ms={:.2}", started.elapsed().as_secs_f64() * 1000.0);
    report("after-heap-release", &ctx);
    mappings();
    println!("live blocks of {} KiB and more:", LARGE / 1024);
    let mut totals: HashMap<String, (usize, usize)> = HashMap::new();
    let blocks: Vec<(usize, String)> =
        SITES.lock().unwrap().as_ref().map_or_else(Vec::new, |s| s.values().cloned().collect());
    for (size, site) in blocks {
        let entry = totals.entry(site).or_default();
        entry.0 += size;
        entry.1 += 1;
    }
    let mut totals: Vec<_> = totals.into_iter().collect();
    totals.sort_by_key(|(_, (size, _))| std::cmp::Reverse(*size));
    for (site, (size, count)) in totals.into_iter().take(10) {
        println!("  {:6.1} MiB x{count} {site}", mib(size));
    }
    state.release(&ctx);
    frame(&ctx, &mut FontState::default(), &[]);
    report("fonts-released", &ctx);
}
