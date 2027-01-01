//! Local page state and the data the shell/controller feeds into pages.

use ytm_api::{ExplorePage, HomePage, PageToken, SearchFilter, SearchPage, Shelf};

use crate::route::{ContentState, LoadState};

use std::collections::BTreeSet;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use egui::Context;

use crate::images::ArtworkStore;
use crate::view_model::ViewModel;
use crate::widgets::add_to_playlist::{AddToPlaylistState, PlaylistChoice};
use crate::widgets::fonts::{
    FontSlot, FontState, collect_han, ensure_slots, required_slots, settle_han,
};
use crate::widgets::virtual_list::RowLayout;

/// Sort order for library tracks and cards (applied locally to the loaded page).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum LibrarySort {
    /// Keep the API's recently-added order.
    #[default]
    RecentlyAdded,
    /// Title alphabetically.
    Title,
    /// Artist alphabetically.
    Artist,
    /// Album title alphabetically (tracks) / subtitle (cards).
    Album,
    /// Shortest first.
    Duration,
}

impl LibrarySort {
    /// Every sort option in chip order.
    pub const ALL: [LibrarySort; 5] = [
        LibrarySort::RecentlyAdded,
        LibrarySort::Title,
        LibrarySort::Artist,
        LibrarySort::Album,
        LibrarySort::Duration,
    ];

    /// Short UI label.
    pub fn label(self) -> &'static str {
        match self {
            LibrarySort::RecentlyAdded => "Recently added",
            LibrarySort::Title => "Title",
            LibrarySort::Artist => "Artist",
            LibrarySort::Album => "Album",
            LibrarySort::Duration => "Duration",
        }
    }
}

/// Cached display-order index list for the library page.
#[derive(Debug, Default)]
pub struct LibraryOrderCache {
    key: Option<u64>,
    indices: Vec<usize>,
}

impl LibraryOrderCache {
    /// Starts a frame for `key`; returns `true` when the caller must rebuild.
    pub fn begin(&mut self, key: u64) -> bool {
        let changed = self.key != Some(key);
        if changed {
            self.key = Some(key);
            self.indices.clear();
        }
        changed
    }

    /// Replaces the cached indices after a rebuild.
    pub fn finish(&mut self, indices: Vec<usize>) {
        self.indices = indices;
    }

    /// Cached display-order indices (empty when the filter matched nothing).
    pub fn indices(&self) -> &[usize] {
        &self.indices
    }

    /// Drops the cache (window hidden/minimized or filter cleared).
    pub fn clear(&mut self) {
        self.key = None;
        self.indices = Vec::new();
    }
}

/// Pending debounced search query.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingSearch {
    /// Trimmed query that will be sent when the deadline elapses.
    pub query: String,
    /// egui input time (seconds) when typing last changed.
    pub since: f64,
}

/// Search box + filter state owned by the pages layer.
#[derive(Debug, Clone)]
pub struct SearchState {
    /// Current text in the search field (may differ from the last route query
    /// while typing).
    pub input: String,
    /// Selected result filter.
    pub filter: SearchFilter,
    /// Pending debounce, if typing recently changed.
    pub pending: Option<PendingSearch>,
    /// Last query that was emitted/loaded, used to sync external navigations.
    pub last_route_query: String,
    /// Debounce delay in milliseconds.
    pub debounce_ms: u64,
    /// Set by keyboard shortcuts; consumed by the search field.
    pub focus_requested: bool,
}

impl Default for SearchState {
    fn default() -> Self {
        Self {
            input: String::new(),
            filter: SearchFilter::All,
            pending: None,
            last_route_query: String::new(),
            debounce_ms: 350,
            focus_requested: false,
        }
    }
}

/// Timed or plain lyrics document paired with the video id it belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LyricsDocument {
    /// Video id the document belongs to.
    pub video_id: String,
    /// Parsed lyrics from `ytm-lyrics`.
    pub lyrics: ytm_lyrics::Lyrics,
}

/// All local UI state owned by the pages layer.
///
/// The shell creates one, passes it to [`crate::pages::render`] each frame and
/// populates [`PagesState::playlist_choices`] / [`PagesState::set_lyrics`] from
/// controller answers.
pub struct PagesState {
    /// Off-thread artwork store (generated artwork needs no I/O).
    pub images: ArtworkStore,
    /// Search input, filter and debounce state.
    pub search: SearchState,
    /// Measured height of each Home section, to skip the ones far off screen.
    pub(crate) home_heights: std::collections::HashMap<u64, f32>,
    /// Home section and widget that had the keyboard focus.
    pub(crate) home_focus: Option<(u64, egui::Id)>,
    /// Add-to-playlist modal state.
    pub add_to_playlist: AddToPlaylistState,
    /// Playlist destinations for the add-to-playlist dialog.
    pub playlist_choices: Vec<PlaylistChoice>,
    /// The queue row being dragged, if any.
    pub(crate) queue_drag: Option<crate::pages::queue::QueueDrag>,
    /// Current lyrics document, when the controller fetched one via `ytm-lyrics`.
    pub lyrics: Option<LyricsDocument>,
    /// Lazy system-font state for CJK/Arabic/emoji fallback.
    pub fonts: FontState,
    /// Visual-review hook: force the context menu open for this visible row index.
    pub force_menu_row: Option<usize>,
    /// Last auto-scrolled lyrics line, keyed by video id + active line index.
    pub lyrics_last_active: Option<(String, usize)>,
    /// Cached row heights and offsets for the history list.
    pub(crate) history_layout: RowLayout,
    /// Cached row heights and offsets for search results.
    pub(crate) search_layout: RowLayout,
    /// Cached search row groups (headings, compact track runs, card grids).
    pub(crate) search_groups: Vec<crate::pages::search::SearchGroup>,
    /// Podcast whose full description is shown.
    pub(crate) description_open: Option<String>,
    /// Playlist id awaiting the destructive delete confirmation.
    pub delete_confirm: Option<String>,
    /// Library filter text.
    pub library_filter: String,
    /// Library sort order.
    pub library_sort: LibrarySort,
    /// Cached library display order (indices into tracks/items).
    pub(crate) library_order: LibraryOrderCache,
    /// Last automatic/manual LoadMore request key to avoid duplicate requests.
    pub(crate) load_more_pending: Option<u64>,
    /// Whether timed lyrics auto-scroll follows playback until the user scrolls.
    pub lyrics_follow: bool,
    /// Whether the previous rendered route was Search, so entering Search can
    /// auto-focus the inline search field.
    pub(crate) last_route_was_search: bool,
    /// Whether the current track is paused (menus offer Resume).
    pub(crate) now_playing_paused: bool,
    /// Songs currently marked "not interested" in suggestions.
    pub(crate) not_interested: std::collections::HashSet<String>,
    /// Videos seen to be podcast episodes.
    pub(crate) episodes: crate::widgets::context_menu::Episodes,
    /// Load-more footer animation state of the queue page.
    pub(crate) queue_more: QueueMoreUi,
}

/// Animation and request state of the queue page's bottom load-more button.
#[derive(Debug, Clone, Default)]
pub(crate) struct QueueMoreUi {
    pub(crate) initialized: bool,
    pub(crate) loading: bool,
    pub(crate) spinner_value: f32,
    pub(crate) spinner_target: bool,
    pub(crate) spinner_from: f32,
    pub(crate) spinner_started: f64,
    pub(crate) button_value: f32,
    pub(crate) button_target: bool,
    pub(crate) button_from: f32,
    pub(crate) button_started: f64,
    pub(crate) last_len: usize,
    pub(crate) last_continuation: Option<String>,
    pub(crate) last_load_more_seq: u64,
    pub(crate) new_rows_from: Option<usize>,
    pub(crate) new_rows_started: f64,
    pub(crate) last_scroll_offset: f32,
}

impl std::fmt::Debug for PagesState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PagesState")
            .field("search", &self.search)
            .field("playlist_choices", &self.playlist_choices.len())
            .field("lyrics", &self.lyrics.as_ref().map(|doc| doc.video_id.as_str()))
            .finish_non_exhaustive()
    }
}

impl Default for PagesState {
    fn default() -> Self {
        Self::new()
    }
}

impl PagesState {
    /// Creates a fresh pages state with no network activity and no fonts loaded.
    pub fn new() -> Self {
        Self {
            images: ArtworkStore::default(),
            search: SearchState::default(),
            home_heights: Default::default(),
            home_focus: None,
            add_to_playlist: AddToPlaylistState::default(),
            playlist_choices: Vec::new(),
            queue_drag: None,
            lyrics: None,
            fonts: FontState::default(),
            force_menu_row: None,
            lyrics_last_active: None,
            history_layout: RowLayout::default(),
            search_layout: RowLayout::default(),
            search_groups: Vec::new(),
            description_open: None,
            delete_confirm: None,
            library_filter: String::new(),
            library_sort: LibrarySort::default(),
            library_order: LibraryOrderCache::default(),
            load_more_pending: None,
            lyrics_follow: true,
            last_route_was_search: false,
            now_playing_paused: false,
            not_interested: std::collections::HashSet::new(),
            episodes: Default::default(),
            queue_more: QueueMoreUi::default(),
        }
    }

    /// Sets the lyrics document rendered by the lyrics page for `video_id`.
    pub fn set_lyrics(&mut self, video_id: impl Into<String>, lyrics: ytm_lyrics::Lyrics) {
        self.lyrics = Some(LyricsDocument { video_id: video_id.into(), lyrics });
        self.lyrics_last_active = None;
        self.lyrics_follow = true;
    }

    /// Forgets the current lyrics document.
    pub fn clear_lyrics(&mut self) {
        self.lyrics = None;
    }

    /// The lyrics document for `video_id`, when loaded.
    pub fn lyrics_for(&self, video_id: &str) -> Option<&ytm_lyrics::Lyrics> {
        self.lyrics.as_ref().filter(|doc| doc.video_id == video_id).map(|doc| &doc.lyrics)
    }

    /// Replaces the playlist choices shown in the add-to-playlist dialog.
    pub fn set_playlist_choices(&mut self, choices: Vec<PlaylistChoice>) {
        self.playlist_choices = choices;
    }

    /// Visual-review hook: draws queue row `index` as dragged, following the
    /// pointer without a button held.
    pub fn set_queue_drag_fixture(&mut self, video_id: &str, index: usize) {
        self.queue_drag = Some(crate::pages::queue::QueueDrag {
            video_id: video_id.to_owned(),
            index,
            grab: egui::vec2(60.0, 28.0),
            preview: true,
        });
    }

    /// Visual-review/test hook: sets the queue footer loading or loaded state.
    pub fn set_queue_more_fixture(&mut self, loading: bool, has_more: bool, len: usize) {
        self.queue_more = QueueMoreUi {
            initialized: true,
            loading,
            spinner_value: if loading { 1.0 } else { 0.0 },
            spinner_target: loading,
            spinner_from: if loading { 1.0 } else { 0.0 },
            button_value: if has_more { 1.0 } else { 0.0 },
            button_target: has_more,
            button_from: if has_more { 1.0 } else { 0.0 },
            last_len: len,
            last_continuation: has_more.then(|| "queue-more".to_owned()),
            ..QueueMoreUi::default()
        };
    }

    /// Sets the artwork cache budget from the window size (call on resize).
    pub fn set_artwork_budget_for_window(&mut self, width: u32, height: u32) {
        self.images.set_memory_budget_for_window(width, height);
    }

    /// Sets the artwork budget from window size and hidden/minimized state.
    pub fn set_artwork_budget_for_window_state(
        &mut self,
        width: u32,
        height: u32,
        hidden_or_minimized: bool,
    ) {
        self.images.set_memory_budget_for_window_state(width, height, hidden_or_minimized);
    }

    /// Returns the key used to de-duplicate "load more" requests.
    pub fn load_more_key(continuation: &PageToken, data_key: u64) -> u64 {
        let mut hasher = DefaultHasher::new();
        continuation.as_str().hash(&mut hasher);
        data_key.hash(&mut hasher);
        hasher.finish()
    }

    /// Marks a manual "Load more" click so the near-end automatic request does
    /// not fire a second time for the same continuation.
    pub fn mark_load_more_requested(&mut self, continuation: Option<&PageToken>, data_key: u64) {
        self.load_more_pending = continuation.map(|token| Self::load_more_key(token, data_key));
    }

    /// Emits one automatic LoadMore when the list viewport is near the end.
    pub fn auto_load_more(
        &mut self,
        near_end: bool,
        continuation: Option<&PageToken>,
        data_key: u64,
    ) -> Option<crate::UiAction> {
        if !near_end {
            return None;
        }
        let continuation = continuation?;
        let key = Self::load_more_key(continuation, data_key);
        if self.load_more_pending == Some(key) {
            return None;
        }
        self.load_more_pending = Some(key);
        Some(crate::UiAction::LoadMore)
    }

    /// For a hidden window: drops covers off screen and stops loading. Fonts,
    /// layouts and the covers on screen stay, so that it comes back unchanged.
    pub fn release_hidden(&mut self, ctx: &Context) {
        self.images.release_hidden();
        ctx.request_repaint();
    }

    /// Releases artwork textures, worker threads, fallback font data and the
    /// glyph atlas when the window is minimized or hidden to the tray. The
    /// next visible frame reloads what it needs lazily.
    pub fn release_resources(&mut self, ctx: &Context) {
        self.home_heights = Default::default();
        self.home_focus = None;
        self.history_layout.clear();
        self.search_layout.clear();
        self.search_groups = Vec::new();
        self.library_order.clear();
        self.load_more_pending = None;
        self.lyrics_follow = true;
        self.images.release_resources();
        self.fonts.release(ctx);
        self.lyrics = None;
        self.lyrics_last_active = None;
        self.search.pending = None;
        self.force_menu_row = None;
        self.queue_more = QueueMoreUi::default();
        ctx.request_repaint();
    }
}

/// Hashes a list's identity (pointer, length, optional extra text) for
/// automatic "load more" deduplication.
pub fn page_data_key(ptr: usize, len: usize, extra: Option<&str>) -> u64 {
    let mut hasher = DefaultHasher::new();
    ptr.hash(&mut hasher);
    len.hash(&mut hasher);
    extra.hash(&mut hasher);
    hasher.finish()
}

/// Scans the current content for non-Latin scripts and installs only the
/// fallback font categories actually present, without cloning page text.
pub fn ensure_content_fonts(ctx: &Context, vm: &ViewModel, state: &mut PagesState, extra: &[&str]) {
    state.fonts.restore_if_released(ctx);
    state.fonts.ensure_platform_ui(ctx);
    state.fonts.ensure_text_options(ctx);
    crate::widgets::fonts::limit_font_atlas(ctx);
    crate::widgets::fonts::resume_pending(ctx, &mut state.fonts);
    let key = content_font_key(vm, state, extra);
    if key == state.fonts.scan_key() {
        return;
    }
    let mut needed: BTreeSet<FontSlot> = BTreeSet::new();
    let mut han = BTreeSet::new();
    {
        let mut scan = |text: &str| {
            if !text.is_ascii() {
                collect_han(text, &mut han);
                needed.extend(required_slots(text));
            }
        };
        for text in extra {
            scan(text);
        }
        scan(vm.route.title());
        if matches!(vm.route, crate::route::Route::Home) {
            let home = &vm.home;
            for cards in [&home.quick, &home.releases, &home.genres, &home.discover] {
                for card in cards.iter() {
                    scan(&card.title);
                    scan(&card.subtitle);
                }
            }
        }
        match &vm.content {
            ContentState::Home(load) => {
                if let LoadState::Ready(HomePage { shelves, .. }) = load {
                    scan_shelves(shelves, &mut scan);
                }
            }
            ContentState::Explore(load) => {
                if let LoadState::Ready(ExplorePage {
                    title,
                    navigation,
                    categories,
                    shelves,
                    ..
                }) = load
                {
                    scan(title);
                    for link in navigation.iter().chain(categories.iter()) {
                        scan(&link.title);
                    }
                    scan_shelves(shelves, &mut scan);
                }
            }
            ContentState::Search { query, load, .. } => {
                scan(query);
                if let LoadState::Ready(SearchPage { shelves, .. }) = load {
                    scan_shelves(shelves, &mut scan);
                }
            }
            ContentState::Artist { load, .. } => {
                if let LoadState::Ready(artist) = load {
                    scan(&artist.name);
                    if let Some(description) = &artist.description {
                        scan(description);
                    }
                    if let Some(subscribers) = &artist.subscribers {
                        scan(subscribers);
                    }
                    scan_tracks(&artist.top_tracks, &mut scan);
                    scan_items(&artist.albums, &mut scan);
                    scan_items(&artist.singles, &mut scan);
                    scan_items(&artist.related, &mut scan);
                }
            }
            ContentState::Album { load, .. } => {
                if let LoadState::Ready(album) = load {
                    scan(&album.title);
                    if let Some(description) = &album.description {
                        scan(description);
                    }
                    for artist in &album.artists {
                        scan(&artist.name);
                    }
                    scan_tracks(&album.tracks, &mut scan);
                }
            }
            ContentState::Playlist { load, .. } => {
                if let LoadState::Ready(playlist) = load {
                    scan(&playlist.title);
                    if let Some(description) = &playlist.description {
                        scan(description);
                    }
                    if let Some(author) = &playlist.author {
                        scan(author);
                    }
                    scan_tracks(&playlist.tracks, &mut scan);
                }
            }
            ContentState::Library { load, .. } => {
                if let LoadState::Ready(library) = load {
                    scan_items(&library.items, &mut scan);
                    scan_tracks(&library.tracks, &mut scan);
                }
            }
            ContentState::History(load) => {
                if let LoadState::Ready(history) = load {
                    for group in &history.groups {
                        scan(&group.title);
                        scan_tracks(&group.tracks, &mut scan);
                    }
                }
            }
            ContentState::Queue(load) => {
                if let LoadState::Ready(queue) = load {
                    if let Some(current) = &queue.current {
                        scan(&current.title);
                    }
                    for entry in &queue.up_next {
                        scan(&entry.track.title);
                        if let Some(source) = &entry.source {
                            scan(source);
                        }
                    }
                }
            }
            ContentState::Lyrics { link, .. } => {
                if let LoadState::Ready(Some(link)) = link
                    && let Some(title) = &link.title
                {
                    scan(title);
                }
            }
            ContentState::Settings | ContentState::SignIn => {}
        }
        if let Some(track) = &vm.player.state.track {
            scan(&track.title);
            scan(&track.author);
        }
        if let Some(doc) = &state.lyrics {
            match &doc.lyrics {
                ytm_lyrics::Lyrics::Timed(timed) => {
                    for line in &timed.lines {
                        scan(&line.text);
                    }
                }
                ytm_lyrics::Lyrics::Plain(plain) => {
                    for line in &plain.lines {
                        scan(line);
                    }
                }
            }
        }
        for choice in &state.playlist_choices {
            scan(&choice.title);
        }
    }
    let undecided = settle_han(ctx, &mut needed, &han);
    if !needed.is_empty() {
        ensure_slots(ctx, &mut state.fonts, &needed);
    }
    // Scan again next frame until the Japanese font shows what it covers.
    if !undecided {
        state.fonts.set_scan_key(key);
    }
}

fn content_font_key(vm: &ViewModel, state: &PagesState, extra: &[&str]) -> u64 {
    fn hash_item(hasher: &mut DefaultHasher, item: &ytm_api::MediaItem) {
        item.title.hash(hasher);
        item.subtitle.hash(hasher);
    }
    fn hash_shelves(hasher: &mut DefaultHasher, shelves: &[Shelf]) {
        shelves.len().hash(hasher);
        (shelves.as_ptr() as usize).hash(hasher);
        if let Some(first) = shelves.first() {
            first.title.hash(hasher);
            first.subtitle.hash(hasher);
            first.items.len().hash(hasher);
            if let Some(item) = first.items.first() {
                item.title.hash(hasher);
            }
        }
        if let Some(last) = shelves.last() {
            last.title.hash(hasher);
        }
    }
    fn hash_tracks(hasher: &mut DefaultHasher, tracks: &[ytm_api::Track]) {
        tracks.len().hash(hasher);
        (tracks.as_ptr() as usize).hash(hasher);
        if let Some(first) = tracks.first() {
            first.title.hash(hasher);
            first.artists.first().map(|artist| artist.name.as_str()).hash(hasher);
        }
        if let Some(last) = tracks.last() {
            last.title.hash(hasher);
        }
        if let Some(middle) = tracks.get(tracks.len() / 2) {
            middle.title.hash(hasher);
        }
    }
    fn hash_items(hasher: &mut DefaultHasher, items: &[ytm_api::MediaItem]) {
        items.len().hash(hasher);
        (items.as_ptr() as usize).hash(hasher);
        if let Some(first) = items.first() {
            hash_item(hasher, first);
        }
        if let Some(last) = items.last() {
            last.title.hash(hasher);
        }
    }
    let mut hasher = DefaultHasher::new();
    vm.route.hash(&mut hasher);
    for text in extra {
        text.hash(&mut hasher);
    }
    match &vm.content {
        ContentState::Home(load) => {
            if let LoadState::Ready(home) = load {
                hash_shelves(&mut hasher, &home.shelves);
            }
        }
        ContentState::Search { query, load, .. } => {
            query.hash(&mut hasher);
            if let LoadState::Ready(page) = load {
                hash_shelves(&mut hasher, &page.shelves);
            }
        }
        ContentState::Explore(load) => {
            if let LoadState::Ready(page) = load {
                page.title.hash(&mut hasher);
                page.navigation.len().hash(&mut hasher);
                page.categories.len().hash(&mut hasher);
                hash_shelves(&mut hasher, &page.shelves);
            }
        }
        ContentState::Artist { load, .. } => {
            if let LoadState::Ready(artist) = load {
                artist.name.hash(&mut hasher);
                hash_tracks(&mut hasher, &artist.top_tracks);
                hash_items(&mut hasher, &artist.albums);
                hash_items(&mut hasher, &artist.singles);
                hash_items(&mut hasher, &artist.related);
            }
        }
        ContentState::Album { load, .. } => {
            if let LoadState::Ready(album) = load {
                album.title.hash(&mut hasher);
                hash_tracks(&mut hasher, &album.tracks);
            }
        }
        ContentState::Playlist { load, .. } => {
            if let LoadState::Ready(playlist) = load {
                playlist.title.hash(&mut hasher);
                hash_tracks(&mut hasher, &playlist.tracks);
            }
        }
        ContentState::Library { load, .. } => {
            if let LoadState::Ready(library) = load {
                hash_items(&mut hasher, &library.items);
                hash_tracks(&mut hasher, &library.tracks);
            }
        }
        ContentState::History(load) => {
            if let LoadState::Ready(history) = load {
                history.groups.len().hash(&mut hasher);
                (history.groups.as_ptr() as usize).hash(&mut hasher);
                for group in [history.groups.first(), history.groups.last()].into_iter().flatten() {
                    group.title.hash(&mut hasher);
                    hash_tracks(&mut hasher, &group.tracks);
                }
            }
        }
        ContentState::Queue(load) => {
            if let LoadState::Ready(queue) = load {
                if let Some(current) = &queue.current {
                    current.title.hash(&mut hasher);
                }
                queue.up_next.len().hash(&mut hasher);
                (queue.up_next.as_ptr() as usize).hash(&mut hasher);
                for entry in [queue.up_next.first(), queue.up_next.last()].into_iter().flatten() {
                    entry.track.title.hash(&mut hasher);
                }
                hash_tracks(&mut hasher, &queue.recommendations);
            }
        }
        ContentState::Lyrics { link, .. } => {
            if let LoadState::Ready(Some(link)) = link {
                link.title.hash(&mut hasher);
            }
        }
        ContentState::Settings | ContentState::SignIn => {}
    }
    if let Some(track) = &vm.player.state.track {
        track.id.hash(&mut hasher);
        track.title.hash(&mut hasher);
        track.author.hash(&mut hasher);
    }
    if let Some(doc) = &state.lyrics {
        doc.video_id.hash(&mut hasher);
        match &doc.lyrics {
            ytm_lyrics::Lyrics::Timed(timed) => {
                timed.lines.len().hash(&mut hasher);
                if let Some(line) = timed.lines.first() {
                    line.text.hash(&mut hasher);
                }
                if let Some(line) = timed.lines.last() {
                    line.text.hash(&mut hasher);
                }
            }
            ytm_lyrics::Lyrics::Plain(plain) => {
                plain.lines.len().hash(&mut hasher);
                if let Some(line) = plain.lines.first() {
                    line.hash(&mut hasher);
                }
                if let Some(line) = plain.lines.last() {
                    line.hash(&mut hasher);
                }
            }
        }
    }
    state.playlist_choices.len().hash(&mut hasher);
    (state.playlist_choices.as_ptr() as usize).hash(&mut hasher);
    for choice in
        [state.playlist_choices.first(), state.playlist_choices.last()].into_iter().flatten()
    {
        choice.title.hash(&mut hasher);
    }
    hasher.finish()
}

fn scan_shelves<'a>(shelves: &'a [Shelf], scan: &mut impl FnMut(&'a str)) {
    for shelf in shelves {
        scan(&shelf.title);
        if let Some(subtitle) = &shelf.subtitle {
            scan(subtitle);
        }
        for item in &shelf.items {
            scan(&item.title);
            scan(&item.subtitle);
        }
    }
}

fn scan_items<'a>(items: &'a [ytm_api::MediaItem], scan: &mut impl FnMut(&'a str)) {
    for item in items {
        scan(&item.title);
        scan(&item.subtitle);
    }
}

fn scan_tracks<'a>(tracks: &'a [ytm_api::Track], scan: &mut impl FnMut(&'a str)) {
    for track in tracks {
        scan(&track.title);
        for artist in &track.artists {
            scan(&artist.name);
        }
        if let Some(album) = &track.album {
            scan(&album.title);
        }
    }
}

/// Collects all user-visible strings from the current view model so the lazy
/// font loader can install only the fallback scripts actually needed.
pub fn collect_content_texts(vm: &ViewModel, extra: &[&str]) -> Vec<String> {
    let mut texts: Vec<String> = extra.iter().map(|text| (*text).to_owned()).collect();
    match &vm.content {
        ContentState::Home(load) => {
            if let LoadState::Ready(HomePage { shelves, .. }) = load {
                collect_shelves(shelves, &mut texts);
            }
        }
        ContentState::Explore(load) => {
            if let LoadState::Ready(ExplorePage {
                title, navigation, categories, shelves, ..
            }) = load
            {
                texts.push(title.clone());
                for link in navigation.iter().chain(categories.iter()) {
                    texts.push(link.title.clone());
                }
                collect_shelves(shelves, &mut texts);
            }
        }
        ContentState::Search { query, load, .. } => {
            texts.push(query.clone());
            if let LoadState::Ready(SearchPage { shelves, .. }) = load {
                collect_shelves(shelves, &mut texts);
            }
        }
        ContentState::Artist { load, .. } => {
            if let LoadState::Ready(artist) = load {
                texts.push(artist.name.clone());
                if let Some(description) = &artist.description {
                    texts.push(description.clone());
                }
                if let Some(subscribers) = &artist.subscribers {
                    texts.push(subscribers.clone());
                }
                collect_tracks(&artist.top_tracks, &mut texts);
                collect_items(&artist.albums, &mut texts);
                collect_items(&artist.singles, &mut texts);
                collect_items(&artist.related, &mut texts);
            }
        }
        ContentState::Album { load, .. } => {
            if let LoadState::Ready(album) = load {
                texts.push(album.title.clone());
                if let Some(description) = &album.description {
                    texts.push(description.clone());
                }
                for artist in &album.artists {
                    texts.push(artist.name.clone());
                }
                collect_tracks(&album.tracks, &mut texts);
            }
        }
        ContentState::Playlist { load, .. } => {
            if let LoadState::Ready(playlist) = load {
                texts.push(playlist.title.clone());
                if let Some(description) = &playlist.description {
                    texts.push(description.clone());
                }
                if let Some(author) = &playlist.author {
                    texts.push(author.clone());
                }
                collect_tracks(&playlist.tracks, &mut texts);
                collect_tracks(&playlist.recommendations, &mut texts);
            }
        }
        ContentState::Library { load, .. } => {
            if let LoadState::Ready(library) = load {
                collect_items(&library.items, &mut texts);
                collect_tracks(&library.tracks, &mut texts);
            }
        }
        ContentState::History(load) => {
            if let LoadState::Ready(history) = load {
                for group in &history.groups {
                    texts.push(group.title.clone());
                    collect_tracks(&group.tracks, &mut texts);
                }
            }
        }
        ContentState::Queue(load) => {
            if let LoadState::Ready(queue) = load {
                if let Some(current) = &queue.current {
                    texts.push(current.title.clone());
                }
                for entry in &queue.up_next {
                    texts.push(entry.track.title.clone());
                    if let Some(source) = &entry.source {
                        texts.push(source.clone());
                    }
                }
                collect_tracks(&queue.recommendations, &mut texts);
            }
        }
        ContentState::Lyrics { link, .. } => {
            if let LoadState::Ready(Some(link)) = link
                && let Some(title) = &link.title
            {
                texts.push(title.clone());
            }
        }
        ContentState::Settings | ContentState::SignIn => {}
    }
    if let Some(track) = &vm.player.state.track {
        texts.push(track.title.clone());
        texts.push(track.author.clone());
    }
    texts
}

/// Adds the current lyrics lines to the font scan when a document is loaded.
pub fn collect_lyrics_texts(state: &PagesState, texts: &mut Vec<String>) {
    if let Some(doc) = &state.lyrics {
        match &doc.lyrics {
            ytm_lyrics::Lyrics::Timed(timed) => {
                for line in &timed.lines {
                    texts.push(line.text.clone());
                }
            }
            ytm_lyrics::Lyrics::Plain(plain) => {
                texts.extend(plain.lines.iter().cloned());
            }
        }
    }
}

fn collect_shelves(shelves: &[Shelf], texts: &mut Vec<String>) {
    for shelf in shelves {
        texts.push(shelf.title.clone());
        if let Some(subtitle) = &shelf.subtitle {
            texts.push(subtitle.clone());
        }
        collect_items(&shelf.items, texts);
    }
}

fn collect_items(items: &[ytm_api::MediaItem], texts: &mut Vec<String>) {
    for item in items {
        texts.push(item.title.clone());
        texts.push(item.subtitle.clone());
    }
}

fn collect_tracks(tracks: &[ytm_api::Track], texts: &mut Vec<String>) {
    for track in tracks {
        texts.push(track.title.clone());
        for artist in &track.artists {
            texts.push(artist.name.clone());
        }
        if let Some(album) = &track.album {
            texts.push(album.title.clone());
        }
    }
}
