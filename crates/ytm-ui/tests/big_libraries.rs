//! Large-library frame budgets: only visible rows are laid out, paging while
//! scrolling keeps working, and memory/caches stay bounded.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::time::Instant;

use egui::{
    CentralPanel, Context, Event, Modifiers, MouseWheelUnit, Pos2, RawInput, Rect, TouchPhase, vec2,
};
use ytm_api::testing::block_on;
use ytm_api::{
    AlbumRef, ArtistRef, Artwork, Cancellation, DemoApi, HistoryGroup, HistoryPage, ItemKind,
    LibraryPage, LibrarySection, LikeState, MediaItem, MusicApi, PageToken, PlaylistPage,
    QueueEntry, QueuePage, Track,
};
use ytm_core::{
    LikeStatus, PlayerState, Queue, RepeatMode, Track as CoreTrack, VideoState, VideoType,
};
use ytm_ui::pages::state::LibrarySort;
use ytm_ui::pages::{self, PagesState};
use ytm_ui::widgets::virtual_list::{self, FrameStats};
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
            let _ = ALLOC_CALLS.try_with(|c| c.set(c.get() + 1));
            let _ = ALLOC_BYTES.try_with(|b| b.set(b.get().saturating_add(size)));
        }
    });
}
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        record_alloc(l.size());
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) }
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        record_alloc(l.size());
        unsafe { System.alloc_zeroed(l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        record_alloc(n);
        unsafe { System.realloc(p, l, n) }
    }
}
#[global_allocator]
static GLOBAL_ALLOC: CountingAlloc = CountingAlloc;

#[derive(Debug, Clone, Default, PartialEq)]
struct Measured {
    calls: usize,
    bytes: usize,
    textures: usize,
    stats: FrameStats,
    ms: f64,
    labels: Vec<String>,
    actions: Vec<ytm_ui::UiAction>,
}

fn test_ctx() -> Context {
    let ctx = Context::default();
    ctx.set_pixels_per_point(1.0);
    ctx.enable_accesskit();
    ctx
}

fn screen_input(time: f64, events: Vec<Event>) -> RawInput {
    RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1000.0, 700.0))),
        time: Some(time),
        events,
        ..Default::default()
    }
}

fn demo_vm() -> ViewModel {
    let api = DemoApi::new();
    let cancel = Cancellation::new();
    let mut vm = ViewModel::new(ThemeTokens::dark());
    let account = block_on(api.account(&cancel)).unwrap();
    vm.apply_event(UiEvent::Account(account));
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
    vm.apply_event(UiEvent::PlayerState(Box::new(PlayerState {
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
    })));
    vm
}

fn frame(
    ctx: &Context,
    vm: &ViewModel,
    state: &mut PagesState,
    time: f64,
    events: Vec<Event>,
) -> Measured {
    for k in [&ALLOC_CALLS, &ALLOC_BYTES] {
        let _ = k.try_with(|c| c.set(0));
    }
    let _ = COUNTING.try_with(|on| on.set(true));
    virtual_list::reset_frame_stats();
    let started = Instant::now();
    let mut actions = Vec::new();
    let mut output = ctx.run_ui(screen_input(time, events), |ui| {
        CentralPanel::default().show(ui, |ui| {
            actions = pages::render(ui, vm, state);
        });
    });
    let ms = started.elapsed().as_secs_f64() * 1000.0;
    let _ = COUNTING.try_with(|on| on.set(false));
    let calls = ALLOC_CALLS.try_with(Cell::get).unwrap_or(0);
    let bytes = ALLOC_BYTES.try_with(Cell::get).unwrap_or(0);
    let textures = output.textures_delta.set.len();
    let labels = output
        .platform_output
        .accesskit_update
        .as_ref()
        .map(|update| {
            update
                .nodes
                .iter()
                .filter_map(|(_, node)| node.label().or_else(|| node.value()))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    output.textures_delta.clear();
    Measured { calls, bytes, textures, stats: virtual_list::frame_stats(), ms, labels, actions }
}

fn make_track(i: usize) -> Track {
    Track {
        video_id: format!("big_{i:05}"),
        title: format!("Track {:05} — Long Title {}", i + 1, i % 97),
        artists: vec![ArtistRef { id: None, name: format!("Artist {}", i % 53) }],
        album: Some(AlbumRef {
            id: Some(format!("MPREb_{}", i % 500)),
            title: format!("Album {}", i % 500),
        }),
        duration_secs: Some(120 + (i as u32 * 7) % 240),
        artwork: Some(Artwork::generated(0x2000 + i as u64, 128)),
        explicit: false,
        is_video: false,
        like: LikeState::Liked,
        in_library: true,
        set_video_id: None,
        play_count: None,
    }
}

fn make_tracks(n: usize) -> Vec<Track> {
    (0..n).map(make_track).collect()
}

fn make_media(i: usize) -> MediaItem {
    MediaItem {
        id: format!("MPREb_{i:04}"),
        title: format!("Album {:04}", i + 1),
        subtitle: format!("Album • Artist {}", i % 53),
        kind: ItemKind::Album,
        artwork: Some(Artwork::generated(0x4000 + i as u64, 128)),
        duration_secs: None,
        video_id: None,
        browse_id: Some(format!("MPREb_{i:04}")),
        playlist_id: None,
        explicit: false,
        play_count: None,
    }
}

fn wheel(dy: f32) -> Vec<Event> {
    vec![
        Event::PointerMoved(Pos2::new(500.0, 300.0)),
        Event::MouseWheel {
            unit: MouseWheelUnit::Point,
            delta: vec2(0.0, dy),
            modifiers: Modifiers::NONE,
            phase: TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
        },
    ]
}

fn summarize(label: &str, frames: &[Measured]) {
    let max = |f: fn(&Measured) -> f64| frames.iter().map(f).fold(0.0_f64, f64::max);
    let avg =
        |f: fn(&Measured) -> f64| frames.iter().map(f).sum::<f64>() / frames.len().max(1) as f64;
    let max_calls = frames.iter().map(|m| m.calls).max().unwrap_or(0);
    let max_bytes = frames.iter().map(|m| m.bytes).max().unwrap_or(0);
    let max_rows = frames.iter().map(|m| m.stats.rows_laid_out).max().unwrap_or(0);
    let max_cards = frames.iter().map(|m| m.stats.cards_laid_out).max().unwrap_or(0);
    let max_tex = frames.iter().map(|m| m.textures).max().unwrap_or(0);
    println!(
        "{label}: max_ms={:.2} avg_ms={:.2} max_calls={} max_bytes={} max_rows={} max_cards={} max_textures={} avg_calls={:.1} avg_bytes={:.0}",
        max(|m| m.ms),
        avg(|m| m.ms),
        max_calls,
        max_bytes,
        max_rows,
        max_cards,
        max_tex,
        avg(|m| m.calls as f64),
        avg(|m| m.bytes as f64)
    );
}

/// A hang guard, not a speed test: the machine is shared, and a single frame
/// has been stalled to 1 s. The row, allocation and texture limits are what
/// hold the layout to the visible rows.
const FRAME_CEILING_MS: f64 = 5000.0;

#[test]
fn big_libraries_lay_out_only_visible_rows_and_keep_memory_bounded() {
    let ctx = test_ctx();

    // 5000 liked songs.
    let mut vm = demo_vm();
    let mut state = PagesState::new();
    state.set_artwork_budget_for_window(1000, 700);
    let route = Route::Library { section: LibrarySection::Songs };
    vm.navigate(route.clone());
    vm.set_page(
        route.clone(),
        LoadedPage::Library(LibraryPage {
            section: LibrarySection::Songs,
            items: Vec::new(),
            tracks: make_tracks(5000),
            continuation: Some(PageToken::new("next-songs")),
        }),
    );
    let mut t = 0.0_f64;
    for _ in 0..8 {
        let _ = frame(&ctx, &vm, &mut state, t, vec![]);
        t += 0.016;
    }
    let idle: Vec<_> = (0..5)
        .map(|_| {
            let m = frame(&ctx, &vm, &mut state, t, vec![]);
            t += 0.016;
            m
        })
        .collect();
    summarize("library-5000-idle", &idle);
    let scrolled: Vec<_> = (0..5)
        .map(|_| {
            let m = frame(&ctx, &vm, &mut state, t, wheel(-1200.0));
            t += 0.016;
            m
        })
        .collect();
    summarize("library-5000-scroll", &scrolled);
    let end: Vec<_> = (0..5)
        .map(|_| {
            let m = frame(&ctx, &vm, &mut state, t, wheel(-250000.0));
            t += 0.016;
            m
        })
        .collect();
    summarize("library-5000-jump-end", &end);
    // Paging while scrolled to the end: one automatic request, then appended page.
    let mut load_more_frames = 0usize;
    for m in idle.iter().chain(scrolled.iter()).chain(end.iter()) {
        assert!(m.stats.rows_laid_out <= 20, "library laid out {} rows", m.stats.rows_laid_out);
        assert!(m.textures <= 2, "generated-art list uploaded {}", m.textures);
        if idle.contains(m) {
            assert_eq!(m.textures, 0, "idle library frame uploaded a texture");
        }
        assert!(m.ms < FRAME_CEILING_MS, "library frame took {:.1} ms", m.ms);
        assert!(m.calls < 6000, "library frame allocated {} times", m.calls);
        assert!(m.bytes < 2_500_000, "library frame allocated {} bytes", m.bytes);
    }
    for m in &end {
        if m.actions.iter().any(|a| matches!(a, ytm_ui::UiAction::LoadMore)) {
            load_more_frames += 1;
        }
    }
    assert_eq!(load_more_frames, 1, "jumping to the end should request one next page");
    // Append a page while at the end.
    vm.set_page(
        route,
        LoadedPage::Library(LibraryPage {
            section: LibrarySection::Songs,
            items: Vec::new(),
            tracks: make_tracks(6000),
            continuation: Some(PageToken::new("next-songs-2")),
        }),
    );
    let paging: Vec<_> = (0..3)
        .map(|_| {
            let m = frame(&ctx, &vm, &mut state, t, vec![]);
            t += 0.016;
            m
        })
        .collect();
    summarize("library-6000-append-at-end", &paging);
    for m in &paging {
        assert!(
            m.stats.rows_laid_out <= 20,
            "appended list laid out {} rows",
            m.stats.rows_laid_out
        );
        assert!(m.ms < FRAME_CEILING_MS, "append frame took {:.1} ms", m.ms);
        assert!(m.calls < 6000, "append frame allocated {} times", m.calls);
    }
    assert!(state.images.stats().memory_bytes <= state.images.memory_budget());

    // 2000-track playlist.
    let mut vm = demo_vm();
    let mut state = PagesState::new();
    state.set_artwork_budget_for_window(1000, 700);
    let mut t = 10.0_f64;
    let route = Route::Playlist { id: "big-playlist".to_owned() };
    vm.navigate(route.clone());
    vm.set_page(
        route,
        LoadedPage::Playlist(PlaylistPage {
            podcast: None,
            id: "big-playlist".to_owned(),
            title: "2,000 Track Playlist".to_owned(),
            description: Some("Synthetic long playlist".to_owned()),
            author: Some("Demo Listener".to_owned()),
            artwork: Some(Artwork::generated(77, 256)),
            track_count: 2000,
            duration_secs: 2000 * 180,
            like: LikeState::Liked,
            in_library: true,
            editable: true,
            tracks: make_tracks(2000),
            continuation: Some(PageToken::new("next-playlist")),
            play_count: None,
            recommendations: Vec::new(),
        }),
    );
    for _ in 0..8 {
        let _ = frame(&ctx, &vm, &mut state, t, vec![]);
        t += 0.016;
    }
    let idle: Vec<_> = (0..5)
        .map(|_| {
            let m = frame(&ctx, &vm, &mut state, t, vec![]);
            t += 0.016;
            m
        })
        .collect();
    summarize("playlist-2000-idle", &idle);
    let scroll: Vec<_> = (0..5)
        .map(|_| {
            let m = frame(&ctx, &vm, &mut state, t, wheel(-1500.0));
            t += 0.016;
            m
        })
        .collect();
    summarize("playlist-2000-scroll", &scroll);
    for m in idle.iter().chain(scroll.iter()) {
        assert!(m.stats.rows_laid_out <= 20, "playlist laid out {} rows", m.stats.rows_laid_out);
        assert!(m.ms < FRAME_CEILING_MS, "playlist frame took {:.1} ms", m.ms);
        assert!(m.textures <= 2);
        if idle.contains(m) {
            assert_eq!(m.textures, 0);
        }
    }

    // 500 albums grid.
    let mut vm = demo_vm();
    let mut state = PagesState::new();
    state.set_artwork_budget_for_window(1000, 700);
    let mut t = 20.0_f64;
    let route = Route::Library { section: LibrarySection::Albums };
    vm.navigate(route.clone());
    vm.set_page(
        route,
        LoadedPage::Library(LibraryPage {
            section: LibrarySection::Albums,
            items: (0..500).map(make_media).collect(),
            tracks: Vec::new(),
            continuation: Some(PageToken::new("next-albums")),
        }),
    );
    for _ in 0..8 {
        let _ = frame(&ctx, &vm, &mut state, t, vec![]);
        t += 0.016;
    }
    let idle: Vec<_> = (0..5)
        .map(|_| {
            let m = frame(&ctx, &vm, &mut state, t, vec![]);
            t += 0.016;
            m
        })
        .collect();
    summarize("albums-500-idle", &idle);
    let scroll: Vec<_> = (0..5)
        .map(|_| {
            let m = frame(&ctx, &vm, &mut state, t, wheel(-1200.0));
            t += 0.016;
            m
        })
        .collect();
    summarize("albums-500-scroll", &scroll);
    for m in idle.iter().chain(scroll.iter()) {
        assert!(m.stats.cards_laid_out <= 40, "albums grid built {} cards", m.stats.cards_laid_out);
        assert!(m.stats.rows_laid_out <= 10, "albums grid laid out {} rows", m.stats.rows_laid_out);
        assert!(m.ms < FRAME_CEILING_MS, "albums frame took {:.1} ms", m.ms);
        assert!(m.textures <= 2);
        if idle.contains(m) {
            assert_eq!(m.textures, 0);
        }
    }

    // Long history 5000 tracks in 10 groups.
    let mut vm = demo_vm();
    let mut state = PagesState::new();
    state.set_artwork_budget_for_window(1000, 700);
    let mut t = 30.0_f64;
    let route = Route::History;
    vm.navigate(route.clone());
    let tracks = make_tracks(5000);
    let groups = (0..10)
        .map(|g| HistoryGroup {
            title: format!("Day {}", g + 1),
            tracks: tracks[g * 500..(g + 1) * 500].to_vec(),
        })
        .collect();
    vm.set_page(
        route,
        LoadedPage::History(HistoryPage {
            groups,
            continuation: Some(PageToken::new("next-history")),
        }),
    );
    for _ in 0..8 {
        let _ = frame(&ctx, &vm, &mut state, t, vec![]);
        t += 0.016;
    }
    let idle: Vec<_> = (0..5)
        .map(|_| {
            let m = frame(&ctx, &vm, &mut state, t, vec![]);
            t += 0.016;
            m
        })
        .collect();
    summarize("history-5000-idle", &idle);
    let scroll: Vec<_> = (0..5)
        .map(|_| {
            let m = frame(&ctx, &vm, &mut state, t, wheel(-1200.0));
            t += 0.016;
            m
        })
        .collect();
    summarize("history-5000-scroll", &scroll);
    let end: Vec<_> = (0..3)
        .map(|_| {
            let m = frame(&ctx, &vm, &mut state, t, wheel(-400000.0));
            t += 0.016;
            m
        })
        .collect();
    summarize("history-5000-jump-end", &end);
    for m in idle.iter().chain(scroll.iter()).chain(end.iter()) {
        assert!(m.stats.rows_laid_out <= 20, "history laid out {} rows", m.stats.rows_laid_out);
        assert!(m.textures <= 2);
        if idle.contains(m) {
            assert_eq!(m.textures, 0);
        }
        assert!(m.ms < FRAME_CEILING_MS, "history frame took {:.1} ms", m.ms);
        assert!(m.calls < 6000, "history frame allocated {} times", m.calls);
    }
    assert!(state.images.stats().memory_bytes <= state.images.memory_budget());

    // 1000-entry queue.
    let mut vm = demo_vm();
    let mut state = PagesState::new();
    state.set_artwork_budget_for_window(1000, 700);
    let mut t = 40.0_f64;
    let route = Route::Queue;
    vm.navigate(route.clone());
    let tracks = make_tracks(1001);
    vm.set_page(
        route,
        LoadedPage::Queue(QueuePage {
            own_uploads: Vec::new(),
            episodes: Vec::new(),
            current: Some(tracks[0].clone()),
            up_next: tracks[1..]
                .iter()
                .cloned()
                .map(|track| QueueEntry {
                    track,
                    selected: false,
                    source: Some("Queue".to_owned()),
                })
                .collect(),
            continuation: Some(PageToken::new("next-queue")),
            album_versions: Vec::new(),
            recommendations: Vec::new(),
        }),
    );
    for _ in 0..8 {
        let _ = frame(&ctx, &vm, &mut state, t, vec![]);
        t += 0.016;
    }
    let idle: Vec<_> = (0..5)
        .map(|_| {
            let m = frame(&ctx, &vm, &mut state, t, vec![]);
            t += 0.016;
            m
        })
        .collect();
    summarize("queue-1000-idle", &idle);
    let scroll: Vec<_> = (0..5)
        .map(|_| {
            let m = frame(&ctx, &vm, &mut state, t, wheel(-1200.0));
            t += 0.016;
            m
        })
        .collect();
    summarize("queue-1000-scroll", &scroll);
    for m in idle.iter().chain(scroll.iter()) {
        assert!(m.stats.rows_laid_out <= 20, "queue laid out {} rows", m.stats.rows_laid_out);
        assert!(m.ms < FRAME_CEILING_MS, "queue frame took {:.1} ms", m.ms);
        assert!(m.textures <= 2);
        if idle.contains(m) {
            assert_eq!(m.textures, 0);
        }
    }
}

#[test]
fn library_sort_and_filter_are_cached_and_bounded() {
    let ctx = test_ctx();
    let mut vm = demo_vm();
    let route = Route::Library { section: LibrarySection::Songs };
    vm.navigate(route.clone());
    let tracks: Vec<Track> = (0..5000)
        .map(|i| {
            let mut track = make_track(i);
            track.title = format!("Song {:05}", 5000 - i);
            track.duration_secs = Some((i as u32 * 13) % 500 + 60);
            track.artists = vec![ArtistRef { id: None, name: format!("Artist {}", i % 53) }];
            track
        })
        .collect();
    vm.set_page(
        route,
        LoadedPage::Library(LibraryPage {
            section: LibrarySection::Songs,
            items: Vec::new(),
            tracks,
            continuation: None,
        }),
    );
    let mut state = PagesState::new();
    state.set_artwork_budget_for_window(1000, 700);
    let mut t = 0.0_f64;
    for _ in 0..8 {
        let _ = frame(&ctx, &vm, &mut state, t, vec![]);
        t += 0.016;
    }
    let idle: Vec<_> = (0..3)
        .map(|_| {
            let m = frame(&ctx, &vm, &mut state, t, vec![]);
            t += 0.016;
            m
        })
        .collect();
    summarize("sort-base-idle", &idle);

    state.library_sort = LibrarySort::Duration;
    state.library_filter = "Artist 7".to_owned();
    let sorted = frame(&ctx, &vm, &mut state, t, vec![]);
    t += 0.016;
    summarize("sort-filter-5000", std::slice::from_ref(&sorted));
    assert!(sorted.stats.rows_laid_out <= 20);
    assert!(sorted.ms < FRAME_CEILING_MS, "sort/filter frame took {:.1} ms", sorted.ms);
    assert!(sorted.calls < 6000, "sort/filter allocated {} times", sorted.calls);
    let track_rows: Vec<&String> = sorted
        .labels
        .iter()
        .filter(|label| label.starts_with("Track ") || label.contains(" — "))
        .collect();
    assert!(!track_rows.is_empty(), "expected visible rows: {:?}", sorted.labels);
    assert!(
        track_rows.iter().all(|label| label.contains("Artist 7")),
        "filter leaked other artists: {track_rows:?}"
    );
    // Idle frames reuse the cached order without re-sorting/filtering.
    let idle_after: Vec<_> = (0..3)
        .map(|_| {
            let m = frame(&ctx, &vm, &mut state, t, vec![]);
            t += 0.016;
            m
        })
        .collect();
    summarize("sort-filter-idle", &idle_after);
    for m in &idle_after {
        assert!(m.stats.rows_laid_out <= 20);
        assert!(m.calls < 3500, "cached order idle allocated {} times", m.calls);
        assert!(m.bytes < 800_000, "cached order idle allocated {} bytes", m.bytes);
    }

    // Sort by title with no filter: first visible row is the first title.
    state.library_filter.clear();
    state.library_sort = LibrarySort::Title;
    let title_sorted = frame(&ctx, &vm, &mut state, t, vec![]);
    t += 0.016;
    summarize("title-sort-5000", std::slice::from_ref(&title_sorted));
    assert!(title_sorted.ms < FRAME_CEILING_MS);
    assert!(title_sorted.stats.rows_laid_out <= 20);
    assert!(
        title_sorted.labels.iter().any(|label| label.contains("Song 00001")),
        "expected first title at top after sort: {:?}",
        title_sorted.labels.iter().take(20).collect::<Vec<_>>()
    );
    // Duration sort puts the shortest track first.
    state.library_sort = LibrarySort::Duration;
    let duration_sorted = frame(&ctx, &vm, &mut state, t, vec![]);
    summarize("duration-sort-5000", std::slice::from_ref(&duration_sorted));
    assert!(duration_sorted.ms < FRAME_CEILING_MS);
    assert!(
        duration_sorted.labels.iter().any(|label| label.contains("Song 05000")),
        "expected shortest track first after duration sort: {:?}",
        duration_sorted.labels.iter().take(20).collect::<Vec<_>>()
    );
    assert!(state.images.stats().memory_bytes <= state.images.memory_budget());
}
