//! A memory budget: a system fallback font must not become private memory.
//! Reading them whole cost 10 to 20 MiB per script (`memory_report` shows
//! where the rest goes).

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use egui::{Context, RawInput};
use ytm_ui::widgets::fonts::{self, FontState};

const MIB: usize = 1024 * 1024;
/// Size of the stand-in CJK font, about that of Microsoft YaHei.
const FONT_BYTES: usize = 16 * MIB;
/// What loading it may add to the heap: glyphs, the atlas and bookkeeping.
const BUDGET: usize = 4 * MIB;

static LIVE: AtomicUsize = AtomicUsize::new(0);

struct Counting;

// SAFETY: every call is forwarded to `System`; only sizes are recorded.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LIVE.fetch_add(layout.size(), Ordering::Relaxed);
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

fn frame(ctx: &Context, state: &mut FontState, text: &str) {
    ctx.run_ui(RawInput::default(), |ui| {
        fonts::ensure_for_text(ui.ctx(), state, text);
        ui.label(text);
    })
    .textures_delta
    .clear();
}

#[test]
fn a_fallback_font_is_not_copied_to_the_heap() {
    // A real face padded to the size of a CJK one: parsers ignore the tail.
    let mut bytes = include_bytes!("../../../assets/fonts/Inter-Regular.ttf").to_vec();
    bytes.resize(FONT_BYTES, 0);
    let path = std::env::temp_dir().join(format!("ytm-budget-{}.ttf", std::process::id()));
    std::fs::write(&path, bytes).expect("font file");
    // SAFETY: this test binary has one test, and no other thread reads the
    // environment yet.
    unsafe { std::env::set_var("YTM_UI_CJK_FONT", &path) };

    let ctx = Context::default();
    let mut state = FontState::default();
    for _ in 0..3 {
        frame(&ctx, &mut state, "Quiet Signals");
    }
    let before = LIVE.load(Ordering::Relaxed);
    for _ in 0..500 {
        frame(&ctx, &mut state, "晴天 周杰倫");
        if state.loaded_paths().iter().any(|(_, loaded)| loaded == &path) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(state.loaded_paths().iter().any(|(_, loaded)| loaded == &path), "font not loaded");
    for _ in 0..3 {
        frame(&ctx, &mut state, "晴天 周杰倫");
    }
    let grown = LIVE.load(Ordering::Relaxed).saturating_sub(before);
    let _ = std::fs::remove_file(&path);
    assert!(grown < BUDGET, "a {FONT_BYTES} byte font added {grown} bytes to the heap");
}
