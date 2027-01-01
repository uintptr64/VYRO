//! Per-frame allocation and repaint budget tests for the page layer.
//!
//! These run in their own test binary so the counting allocator does not affect
//! the crate's normal unit tests. Counting is thread-local and only enabled
//! around one frame on the measuring thread.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use egui::{CentralPanel, Context, Pos2, RawInput, Rect, vec2};
use ytm_api::testing::block_on;
use ytm_api::{
    AlbumPage, ArtistRef, Cancellation, DemoApi, ItemKind, LikeState, MediaItem, MusicApi,
    SearchFilter, SearchPage, Shelf, Track,
};
use ytm_core::{
    LikeStatus, PlayerState, Queue, RepeatMode, Track as CoreTrack, VideoState, VideoType,
};
use ytm_ui::pages::{self, PagesState};
use ytm_ui::{LoadedPage, Route, ThemeTokens, UiEvent, ViewModel};

struct CountingAlloc;

thread_local! {
    static COUNTING: Cell<bool> = const { Cell::new(false) };
    static ALLOC_CALLS: Cell<usize> = const { Cell::new(0) };
    static ALLOC_BYTES: Cell<usize> = const { Cell::new(0) };
}

fn record_alloc(size: usize) {
    let _ = COUNTING.try_with(|on| {
        if on.get() {
            let _ = ALLOC_CALLS.try_with(|calls| calls.set(calls.get() + 1));
            let _ = ALLOC_BYTES.try_with(|bytes| bytes.set(bytes.get().saturating_add(size)));
        }
    });
}

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record_alloc(layout.size());
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record_alloc(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record_alloc(new_size);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL_ALLOC: CountingAlloc = CountingAlloc;

fn measure<R>(f: impl FnOnce() -> R) -> (R, usize, usize) {
    let _ = ALLOC_CALLS.try_with(|calls| calls.set(0));
    let _ = ALLOC_BYTES.try_with(|bytes| bytes.set(0));
    let _ = COUNTING.try_with(|on| on.set(true));
    let result = f();
    let _ = COUNTING.try_with(|on| on.set(false));
    let calls = ALLOC_CALLS.try_with(|calls| calls.get()).unwrap_or(0);
    let bytes = ALLOC_BYTES.try_with(|bytes| bytes.get()).unwrap_or(0);
    (result, calls, bytes)
}

fn test_ctx() -> Context {
    let ctx = Context::default();
    ctx.set_pixels_per_point(1.0);
    ctx.enable_accesskit();
    ctx
}

fn screen_input(time: f64, events: Vec<egui::Event>) -> RawInput {
    RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1000.0, 700.0))),
        time: Some(time),
        events,
        ..Default::default()
    }
}

fn default_player_state() -> PlayerState {
    let track = CoreTrack {
        id: "demo_track_02".to_owned(),
        title: "Quiet Signals".to_owned(),
        author: "Nova Vale".to_owned(),
        channel_id: "UCdemo_01".to_owned(),
        album: None,
        album_id: None,
        like_status: LikeStatus::Indifferent,
        thumbnails: Vec::new(),
        duration_seconds: 200,
        is_live: false,
        video_type: VideoType::MusicAudio,
        metadata_filled: true,
        podcast: None,
    };
    PlayerState {
        track_state: VideoState::Paused,
        video_progress: 40.0,
        volume: 60,
        queue: Some(Queue {
            items: Vec::new(),
            automix_items: Vec::new(),
            selected_item_index: 0,
            autoplay: true,
            is_generating: false,
            is_infinite: false,
            shuffle_enabled: false,
            repeat_mode: RepeatMode::All,
        }),
        track: Some(track),
        ..Default::default()
    }
}

fn demo_vm() -> ViewModel {
    let api = DemoApi::new();
    let cancel = Cancellation::new();
    let mut vm = ViewModel::new(ThemeTokens::dark());
    let account = block_on(api.account(&cancel)).unwrap();
    vm.apply_event(UiEvent::Account(account));
    vm.apply_event(UiEvent::PlayerState(Box::new(default_player_state())));
    vm
}

fn frame(
    ctx: &Context,
    vm: &ViewModel,
    state: &mut PagesState,
    time: f64,
    events: Vec<egui::Event>,
) -> (usize, usize) {
    let (_, calls, bytes) = measure(|| {
        let mut output = ctx.run_ui(screen_input(time, events), |ui| {
            CentralPanel::default().show(ui, |ui| {
                let _ = pages::render(ui, vm, state);
            });
        });
        output.textures_delta.clear();
    });
    (calls, bytes)
}

fn idle_home_vm() -> ViewModel {
    let api = DemoApi::new();
    let cancel = Cancellation::new();
    let mut vm = demo_vm();
    let route = Route::Home;
    vm.navigate(route.clone());
    let page = block_on(api.home(None, &cancel)).unwrap();
    vm.set_page(route, LoadedPage::Home(page));
    vm
}

#[test]
fn idle_home_requests_no_repaints_and_allocates_within_budget() {
    let ctx = test_ctx();
    let vm = idle_home_vm();
    let mut state = PagesState::new();
    // Let the one-time visible-card prefetch settle and send its action first.
    for step in 0..32 {
        let _ = frame(&ctx, &vm, &mut state, f64::from(step) * 0.016, vec![]);
    }
    let immediate = Arc::new(AtomicUsize::new(0));
    let delayed = Arc::new(AtomicUsize::new(0));
    let immediate_observer = immediate.clone();
    let delayed_observer = delayed.clone();
    ctx.set_repaint_observer(move |info| {
        if info.delay == Duration::ZERO {
            immediate_observer.fetch_add(1, Ordering::SeqCst);
        } else {
            delayed_observer.fetch_add(1, Ordering::SeqCst);
        }
    });
    let mut max_calls = 0;
    let mut max_bytes = 0;
    for step in 0..6 {
        let (calls, bytes) = frame(&ctx, &vm, &mut state, 0.6 + f64::from(step) * 0.016, vec![]);
        max_calls = max_calls.max(calls);
        max_bytes = max_bytes.max(bytes);
    }
    assert_eq!(immediate.swap(0, Ordering::SeqCst), 0, "idle home requested immediate repaints");
    assert_eq!(delayed.swap(0, Ordering::SeqCst), 0, "idle home requested delayed repaints");
    assert!(max_calls < 2000, "idle home frame allocated {max_calls} times, {max_bytes} bytes");
    assert!(
        max_bytes < 2_000_000,
        "idle home frame allocated {max_calls} times, {max_bytes} bytes"
    );
}

#[test]
fn long_list_idle_frame_reuses_layout() {
    let ctx = test_ctx();
    let mut vm = demo_vm();
    let route = Route::Album { id: "long".to_owned() };
    vm.navigate(route.clone());
    let tracks: Vec<Track> = (0..5000)
        .map(|index| Track {
            video_id: format!("long_{index:05}"),
            title: format!("Track {:04} Long Title", index + 1),
            artists: vec![ArtistRef { id: None, name: "Demo Artist".to_owned() }],
            album: None,
            duration_secs: Some(180),
            artwork: None,
            explicit: false,
            is_video: false,
            like: LikeState::Indifferent,
            in_library: false,
            set_video_id: None,
            play_count: None,
        })
        .collect();
    vm.set_page(
        route,
        LoadedPage::Album(AlbumPage {
            id: "long".to_owned(),
            title: "Long Album".to_owned(),
            artists: vec![ArtistRef { id: None, name: "Demo Artist".to_owned() }],
            year: Some(2026),
            description: None,
            artwork: None,
            track_count: 5000,
            duration_secs: 900_000,
            like: LikeState::Indifferent,
            in_library: false,
            tracks,
            continuation: None,
            play_count: None,
        }),
    );
    let mut state = PagesState::new();
    for step in 0..8 {
        let _ = frame(&ctx, &vm, &mut state, f64::from(step) * 0.016, vec![]);
    }
    let immediate = Arc::new(AtomicUsize::new(0));
    let delayed = Arc::new(AtomicUsize::new(0));
    let immediate_observer = immediate.clone();
    let delayed_observer = delayed.clone();
    ctx.set_repaint_observer(move |info| {
        if info.delay == Duration::ZERO {
            immediate_observer.fetch_add(1, Ordering::SeqCst);
        } else {
            delayed_observer.fetch_add(1, Ordering::SeqCst);
        }
    });
    let mut max_calls = 0;
    let mut max_bytes = 0;
    for step in 0..5 {
        let (calls, bytes) = frame(&ctx, &vm, &mut state, 0.2 + f64::from(step) * 0.016, vec![]);
        max_calls = max_calls.max(calls);
        max_bytes = max_bytes.max(bytes);
    }
    assert_eq!(
        immediate.swap(0, Ordering::SeqCst),
        0,
        "idle long-list requested immediate repaints"
    );
    assert_eq!(delayed.swap(0, Ordering::SeqCst), 0, "idle long-list requested delayed repaints");
    assert!(
        max_calls < 2000,
        "idle long-list frame allocated {max_calls} times, {max_bytes} bytes"
    );
    assert!(
        max_bytes < 300_000,
        "idle long-list frame allocated {max_calls} times, {max_bytes} bytes"
    );
}

#[test]
fn search_idle_reuses_result_layout() {
    let ctx = test_ctx();
    let api = DemoApi::new();
    let cancel = Cancellation::new();
    let mut vm = demo_vm();
    let route = Route::Search { query: "silver".to_owned(), filter: SearchFilter::All };
    vm.navigate(route.clone());
    let page = block_on(api.search("silver", SearchFilter::All, None, &cancel)).unwrap();
    vm.set_page(route, LoadedPage::Search(page));
    let mut state = PagesState::new();
    state.search.input = "silver".to_owned();
    state.search.last_route_query = "silver".to_owned();
    state.search.focus_requested = true;
    for step in 0..12 {
        let _ = frame(&ctx, &vm, &mut state, f64::from(step) * 0.016, vec![]);
    }
    let mut max_calls = 0;
    let mut max_bytes = 0;
    for step in 0..4 {
        let (calls, bytes) = frame(&ctx, &vm, &mut state, 0.3 + f64::from(step) * 0.016, vec![]);
        max_calls = max_calls.max(calls);
        max_bytes = max_bytes.max(bytes);
    }
    assert!(max_calls < 1200, "idle search frame allocated {max_calls} times, {max_bytes} bytes");
    assert!(
        max_bytes < 200_000,
        "idle search frame allocated {max_calls} times, {max_bytes} bytes"
    );
}

#[test]
fn large_search_result_layout_is_cached_across_idle_frames() {
    fn run_search(count: usize) -> (usize, usize) {
        let ctx = test_ctx();
        let mut vm = demo_vm();
        let route = Route::Search { query: "long".to_owned(), filter: SearchFilter::All };
        vm.navigate(route.clone());
        let items: Vec<MediaItem> = (0..count)
            .map(|index| MediaItem {
                id: format!("long_{index:05}"),
                title: format!("Result {index:04}"),
                subtitle: "Demo Artist".to_owned(),
                kind: ItemKind::Song,
                artwork: None,
                duration_secs: Some(180),
                video_id: Some(format!("long_{index:05}")),
                browse_id: None,
                playlist_id: None,
                explicit: false,
                play_count: None,
            })
            .collect();
        vm.set_page(
            route,
            LoadedPage::Search(SearchPage {
                query: "long".to_owned(),
                filter: SearchFilter::All,
                shelves: vec![Shelf {
                    title: "Songs".to_owned(),
                    subtitle: None,
                    items,
                    continuation: None,
                }],
                continuation: None,
            }),
        );
        let mut state = PagesState::new();
        state.search.input = "long".to_owned();
        state.search.last_route_query = "long".to_owned();
        for step in 0..8 {
            let _ = frame(&ctx, &vm, &mut state, f64::from(step) * 0.016, vec![]);
        }
        let mut max_calls = 0;
        let mut max_bytes = 0;
        for step in 0..5 {
            let (calls, bytes) =
                frame(&ctx, &vm, &mut state, 0.2 + f64::from(step) * 0.016, vec![]);
            max_calls = max_calls.max(calls);
            max_bytes = max_bytes.max(bytes);
        }
        (max_calls, max_bytes)
    }

    let (small_calls, small_bytes) = run_search(10);
    let (large_calls, large_bytes) = run_search(5000);
    // Row heights, offsets and row descriptors are cached; adding 4,990 unseen
    // rows must not add per-row allocation work to an idle frame. Rebuilding
    // heights + offsets + rows every frame added ~900 KB and hundreds of calls.
    assert!(
        large_calls <= small_calls + 800,
        "5000-result idle frame calls {large_calls} vs 10-result {small_calls}"
    );
    assert!(
        large_bytes <= small_bytes + 250_000,
        "5000-result idle frame bytes {large_bytes} vs 10-result {small_bytes}"
    );
}
