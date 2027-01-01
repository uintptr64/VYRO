//! Native shell composition root: custom title bar, navigation chrome, collapsible
//! sidebar, page slot, player-bar slot, toasts and resize edges.
//!
//! UI code in this crate emits actions only; it never calls `MusicApi`,
//! `PlayerBackend`, `SettingsStore` or an integration directly. The controller owns
//! all of those and feeds results back through [`ViewModel::apply_event`].

use crate::widgets::controls::HoverTip as _;
use crate::widgets::loading_screen::{self, Cover};
use egui::{
    Align, Align2, Color32, CornerRadius, FontId, Key, Layout, Pos2, Rect, RichText, Sense, Stroke,
    StrokeKind, Ui, Vec2, WidgetInfo, accesskit::Role,
};

#[cfg(debug_assertions)]
use ytm_api::DemoApi;
#[cfg(debug_assertions)]
use ytm_api::testing::block_on;
use ytm_api::{AccountState, LibrarySection};
#[cfg(debug_assertions)]
use ytm_api::{ApiError, Artwork, ArtworkSource, Cancellation, MusicApi};

use crate::UiAction;
use crate::images::ArtworkStore;
#[cfg(debug_assertions)]
use crate::input::UiEvent;
use crate::library_sidebar::{self, SidebarUi};
use crate::pages::search::{SearchDraft, search_draft_id};
use crate::route::{ContentState, Route};
use crate::widgets::motion;

fn search_route(query: String) -> Route {
    Route::Search { query, filter: ytm_api::SearchFilter::All }
}
#[cfg(debug_assertions)]
use crate::route::{LoadState, LoadedPage};
use crate::theme::ThemeTokens;
use crate::theme::{RADIUS_CONTROL, RADIUS_PANEL};
use crate::view_model::{PlayerAvailability, SidebarView, ViewModel};
use crate::widgets::artwork::ArtworkShape;
use crate::widgets::bidi::display_text;
use crate::widgets::controls::{compact_menu, menu_entry_state};
use crate::widgets::icons::Icon as NavIcon;
use crate::widgets::paint;
use crate::widgets::style::paint_focus_ring_radius;
use crate::windows::components::{self, Icon};
use crate::windows::model::OfflineView;
use crate::windows::screens::{self, OfflineAction};

/// Seconds an account check runs before it is worth a banner.
const CHECKING_QUIET: f64 = 1.5;
/// Width of the sidebar until the user drags it.
pub const SIDEBAR_DEFAULT_WIDTH: f32 = 280.0;
/// Narrowest and widest the sidebar can be dragged.
pub const SIDEBAR_MIN_WIDTH: f32 = 220.0;
/// Widest the sidebar can be dragged.
pub const SIDEBAR_MAX_WIDTH: f32 = 480.0;
/// Width of the strip of covers when collapsed.
pub const SIDEBAR_COLLAPSED_WIDTH: f32 = 72.0;
/// Below this window width the sidebar is the strip, and opens over the page.
const SIDEBAR_OVERLAY_BELOW: f32 = 860.0;
/// Height of the custom title bar.
pub const TITLE_BAR_HEIGHT: f32 = 36.0;
/// Height of the navigation/search bar below the title bar.
pub const NAV_BAR_HEIGHT: f32 = 56.0;
/// Height of every control in that bar.
const CONTROL: f32 = 36.0;
/// Hit size of Home and of the sidebar toggle below it.
const CORNER: f32 = 40.0;
/// Centre line of both, and of the collapsed sidebar's covers.
const AXIS: f32 = SIDEBAR_COLLAPSED_WIDTH * 0.5;
/// Where the sidebar toggle ends, from the window's left.
pub(crate) const TOGGLE_RIGHT: f32 = AXIS + CORNER * 0.5;
/// Space within a group of controls, between tabs, and between groups.
const WITHIN: f32 = 8.0;
const TAB_GAP: f32 = 2.0;
/// A labelled tab is its label and this: padding, icon, gap, padding.
const TAB_CHROME: f32 = 34.0;
const BETWEEN: f32 = 16.0;
/// Narrowest and widest search field.
const SEARCH_MIN: f32 = 220.0;
const SEARCH_MAX: f32 = 560.0;
/// All tabs keep their labels only while the centred field is this wide.
const SEARCH_LABELLED: f32 = 360.0;
/// The open page's tab keeps its label while the field is this wide.
const SEARCH_ACTIVE: f32 = 300.0;
/// The widest the account name may be in the bar.
const ACCOUNT_NAME_MAX: f32 = 150.0;
/// Default height of the player bar slot (re-exported from the player-bar widget).
pub use crate::widgets::player_bar::PLAYER_BAR_HEIGHT;

/// Actions emitted by the shell chrome.
#[derive(Debug, Clone, PartialEq)]
pub enum ShellAction {
    /// A contract [`UiAction`] from navigation, search, account, toasts or the page slot.
    Ui(UiAction),
    /// Dismiss the toast at `index` in the view model.
    DismissToast(usize),
    /// Open the miniplayer window.
    OpenMiniplayer,
    /// Restart into the downloaded update (title-bar update button).
    RestartToUpdate,
    /// Collapse or expand the sidebar.
    SetSidebarCollapsed(bool),
    /// The sidebar was dragged to this width; remember it.
    SetSidebarWidth(u16),
    /// Tiles or list was chosen; remember it.
    SetSidebarView(SidebarView),
    /// An offline-screen action.
    Offline(OfflineAction),
}

/// Slot implemented by the pages engineer (`src/pages/**`).
///
/// The shell hands the slot the central panel; the slot renders from [`ViewModel`] and
/// returns the [`UiAction`]s the user triggered. `DemoPages` is used until the pages
/// module is wired in.
pub trait PageSlot {
    /// Renders the page content for the current view model.
    fn show(&mut self, ui: &mut Ui, vm: &ViewModel, tokens: &ThemeTokens) -> Vec<UiAction>;
}

/// Slot implemented by the player-bar widget owner (`src/widgets/**`).
///
/// `FallbackPlayerBar` is a complete working bar for the offline shell; the app replaces
/// it with the widgets engineer's player bar without touching shell layout.
pub trait PlayerBarSlot {
    /// Height in points reserved for the bar. Override this when the slot draws a
    /// bar taller or shorter than [`PLAYER_BAR_HEIGHT`] so the shell never clips it.
    fn height(&self) -> f32 {
        PLAYER_BAR_HEIGHT
    }

    /// Renders the player bar and returns playback actions.
    fn show(&mut self, ui: &mut Ui, vm: &ViewModel, tokens: &ThemeTokens) -> Vec<UiAction>;
}

/// Shell composition root.
pub struct Shell {
    /// Shared view model rendered by the shell.
    pub vm: ViewModel,
    /// Search entry text.
    pub search: String,
    /// Whether the sidebar is collapsed to icon-only mode.
    pub sidebar_collapsed: bool,
    /// Width of the expanded sidebar.
    pub sidebar_width: f32,
    /// The search field is open over the top bar (when it is only an icon).
    /// Top bar entry that looks hovered (screenshots have no pointer).
    hover_preview: Option<String>,
    /// Gives the search field focus on the next frame (screenshots).
    focus_search: bool,
    /// The controls of the top bar drawn last frame.
    #[cfg(test)]
    bar_rects: Vec<(String, Rect)>,
    /// The window is too narrow for an open sidebar beside the page.
    narrow: bool,
    /// The full sidebar is open over the page (narrow windows only; not saved).
    sidebar_overlay: bool,
    /// Where the sidebar was drawn last frame.
    #[cfg(test)]
    sidebar_area: Rect,
    /// Where Home was drawn; the sidebar toggle's tooltip goes beside it.
    home_rect: Rect,
    /// The white boxes behind the open tab.
    tab_boxes: TabBoxes,
    /// The route drawn last frame, so a top tab to Home can skip the page motion.
    last_route: Route,
    /// Tiles or list.
    pub sidebar_view: SidebarView,
    sidebar_ui: SidebarUi,
    /// The search route query last copied into the field.
    synced_query: String,
    /// Native-decoration fallback: when true the OS draws the title bar and resize
    /// edges and the custom title bar is skipped.
    pub native_decorations: bool,
    /// Whether the player page reports unresponsive (title suffix "(Unresponsive)").
    pub unresponsive: bool,
    /// Whether a downloaded update is ready (shows the title-bar update button).
    pub update_ready: bool,
    /// Offline screen state; `None` shows the page slot.
    pub offline: Option<OfflineView>,
    /// Whether the account dropdown menu is open.
    account_menu_open: bool,
    /// Whether the sign-out confirmation dialog is open.
    sign_out_confirm: bool,
    /// Small artwork cache for the account avatar.
    images: ArtworkStore,
    page_slot: Box<dyn PageSlot>,
    player_bar_slot: Box<dyn PlayerBarSlot>,
    applied_theme: Option<ThemeTokens>,
    backdrop: paint::Backdrop,
}

impl std::fmt::Debug for Shell {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Shell")
            .field("route", &self.vm.route)
            .field("sidebar_collapsed", &self.sidebar_collapsed)
            .field("native_decorations", &self.native_decorations)
            .finish()
    }
}

impl Shell {
    /// Creates a shell with the fallback demo page and player-bar slots.
    pub fn new(theme: ThemeTokens) -> Self {
        Self {
            vm: ViewModel::new(theme),
            search: String::new(),
            sidebar_collapsed: false,
            sidebar_width: SIDEBAR_DEFAULT_WIDTH,
            hover_preview: None,
            focus_search: false,
            #[cfg(test)]
            bar_rects: Vec::new(),
            narrow: false,
            sidebar_overlay: false,
            #[cfg(test)]
            sidebar_area: Rect::NOTHING,
            home_rect: Rect::NOTHING,
            tab_boxes: TabBoxes::default(),
            last_route: Route::Home,
            sidebar_view: SidebarView::default(),
            sidebar_ui: SidebarUi::default(),
            synced_query: String::new(),
            native_decorations: false,
            unresponsive: false,
            update_ready: false,
            offline: None,
            account_menu_open: false,
            sign_out_confirm: false,
            images: ArtworkStore::default(),
            page_slot: {
                #[cfg(debug_assertions)]
                {
                    Box::new(DemoPages)
                }
                #[cfg(not(debug_assertions))]
                {
                    Box::new(ReleasePages)
                }
            },
            backdrop: paint::Backdrop::default(),
            player_bar_slot: Box::new(FallbackPlayerBar),
            applied_theme: None,
        }
    }

    /// Replaces the page slot with the pages engineer's renderer.
    pub fn set_page_slot(&mut self, slot: Box<dyn PageSlot>) {
        self.page_slot = slot;
    }

    /// Replaces the player-bar slot with the widgets engineer's bar.
    pub fn set_player_bar_slot(&mut self, slot: Box<dyn PlayerBarSlot>) {
        self.player_bar_slot = slot;
    }

    /// Sets the sidebar's filter and hovered playlist (screenshots and tests).
    pub fn set_sidebar_preview(&mut self, filter: &str, hovered: Option<&str>) {
        filter.clone_into(&mut self.sidebar_ui.filter);
        self.sidebar_ui.force_hover = hovered.map(str::to_owned);
        // In a narrow window there is nothing to see unless the sidebar is open.
        self.sidebar_overlay |= !filter.is_empty() || hovered.is_some();
    }

    /// Shows the top bar with a hovered tab, search text or a focused search
    /// field (screenshots).
    pub fn set_topbar_preview(&mut self, hovered: Option<&str>, search: &str, focused: bool) {
        self.hover_preview = hovered.map(str::to_owned);
        search.clone_into(&mut self.search);
        self.focus_search = focused;
    }

    /// Playlists laid out in the sidebar last frame.
    pub fn sidebar_drawn(&self) -> usize {
        self.sidebar_ui.drawn
    }

    /// Replaces the account picture's artwork store, so screenshots and tests
    /// can supply a photo without the network.
    pub fn set_artwork_store(&mut self, images: ArtworkStore) {
        self.images = images;
    }

    /// Puts an already decoded picture in that store.
    pub fn preload_artwork(&mut self, ctx: &egui::Context, url: &str, image: egui::ColorImage) {
        let _ = self.images.preload(ctx, url, image);
    }

    /// Opens or closes the account dropdown menu (used by screenshots/tests).
    pub fn set_account_menu_open(&mut self, open: bool) {
        self.account_menu_open = open;
    }

    /// Shows or hides the sign-out confirmation dialog (used by screenshots/tests).
    pub fn set_sign_out_confirmation(&mut self, open: bool) {
        self.sign_out_confirm = open;
    }

    /// Whether the account menu is open.
    pub fn account_menu_open(&self) -> bool {
        self.account_menu_open
    }

    /// Whether the sign-out confirmation dialog is open.
    pub fn sign_out_confirmation_open(&self) -> bool {
        self.sign_out_confirm
    }

    /// Applies the view-model theme to the egui context if it changed.
    pub fn sync_theme(&mut self, ctx: &egui::Context) {
        let tokens = self.vm.theme.clone();
        if self.applied_theme.as_ref() != Some(&tokens) {
            tokens.apply_egui(ctx);
            // Our own title bar is dark already; this covers a system-drawn frame.
            ctx.send_viewport_cmd(egui::ViewportCommand::SetTheme(egui::SystemTheme::Dark));
            self.applied_theme = Some(tokens);
        }
    }

    /// Renders the complete shell into a root `Ui` and returns emitted actions.
    ///
    /// The method never calls `request_repaint`; egui wakes on input, and the controller
    /// wakes the UI when an external event changes the view model.
    pub fn show(&mut self, ui: &mut Ui) -> Vec<ShellAction> {
        let ctx = ui.ctx().clone();
        components::install_system_fallback_fonts(&ctx);
        self.sync_theme(&ctx);
        crate::widgets::play_disc::set_state(&ctx, self.vm.player.state.track_state);
        let tokens = self.vm.theme.clone();
        let mut actions = Vec::new();
        // Moving from a top tab back to Home is immediate: no page fade/rise
        // and no tab-box glide.
        let instant_home = is_top_tab_route(&self.last_route) && self.vm.route == Route::Home;
        self.last_route = self.vm.route.clone();

        // One page background; the bars and content panel are see-through over it.
        let screen = ui.max_rect();
        let titled = !self.native_decorations && !self.vm.window.fullscreen;
        self.narrow = screen.width() < SIDEBAR_OVERLAY_BELOW;
        self.sidebar_overlay &= self.narrow;
        self.backdrop.paint(ui.painter(), screen, &tokens);

        if titled {
            egui::Panel::top("ytm-titlebar")
                .exact_size(TITLE_BAR_HEIGHT)
                .resizable(false)
                .frame(egui::Frame::new().fill(paint::chrome_fill(&tokens)))
                .show(ui, |ui| self.title_bar(ui, &tokens, &mut actions));
        }
        let banner = self.account_banner_due(&ctx);
        // Until the app is ready nothing below the title bar is built.
        let cover = loading_screen::advance(&ctx, self.vm.startup.as_ref());
        if let Cover::Full { visible } = cover {
            egui::CentralPanel::default()
                .frame(egui::Frame::new().fill(egui::Color32::BLACK))
                .show(ui, |ui| {
                    if visible && let Some(startup) = &self.vm.startup {
                        let rect = ui.max_rect();
                        loading_screen::paint(ui, &tokens, startup, rect, 1.0);
                    }
                });
            if !self.native_decorations && !self.vm.window.maximized {
                resize_edges(ui);
            }
            return actions;
        }
        egui::Panel::top("ytm-navbar")
            .exact_size(NAV_BAR_HEIGHT)
            .resizable(false)
            .show_separator_line(false)
            .frame(egui::Frame::new().fill(paint::chrome_fill(&tokens)).inner_margin(
                egui::Margin::symmetric(if screen.width() < 420.0 { 8 } else { 16 }, 10),
            ))
            .show(ui, |ui| self.nav_bar(ui, &tokens, &mut actions));
        egui::Panel::bottom("ytm-playerbar")
            .exact_size(self.player_bar_slot.height())
            .resizable(false)
            .frame(
                egui::Frame::new()
                    // No vertical margin: the content is already the whole height,
                    // and anything more would draw over the sidebar.
                    .inner_margin(egui::Margin::symmetric(12, 0)),
            )
            .show_separator_line(false)
            .show(ui, |ui| {
                // A quiet light behind the transport controls and a hairline along
                // the top edge of the bar.
                let bar =
                    Rect::from_min_max(Pos2::new(screen.left(), ui.max_rect().top()), screen.max);
                let lit = ui.painter().with_clip_rect(bar);
                // Plain black, so the page light stops at a quiet hairline.
                let fill = tokens.bar.to_color32();
                lit.rect_filled(bar, CornerRadius::ZERO, fill);
                let pixel = 1.0 / lit.pixels_per_point();
                lit.rect_filled(
                    Rect::from_min_size(bar.min, Vec2::new(bar.width(), pixel)),
                    CornerRadius::ZERO,
                    tokens.border.to_color32(),
                );
                let bar_actions = self.player_bar_slot.show(ui, &self.vm, &tokens);
                actions.extend(bar_actions.into_iter().map(ShellAction::Ui));
            });
        // Never so wide that the page has no room.
        let widest = (screen.width() - 420.0).clamp(SIDEBAR_MIN_WIDTH, SIDEBAR_MAX_WIDTH);
        let collapsed = self.sidebar_collapsed || self.narrow;
        let sidebar_width = if collapsed {
            SIDEBAR_COLLAPSED_WIDTH
        } else {
            self.sidebar_width.clamp(SIDEBAR_MIN_WIDTH, widest)
        };
        // Opening and closing glides; dragging the edge does not.
        let open = motion::glide(
            ui.ctx(),
            egui::Id::unique("ytm-sidebar-open"),
            if collapsed { 0.0 } else { 1.0 },
            motion::SLIDE,
        );
        let sidebar_width = if open > 0.0 && open < 1.0 {
            let full = self.sidebar_width.clamp(SIDEBAR_MIN_WIDTH, widest);
            egui::lerp(SIDEBAR_COLLAPSED_WIDTH..=full, motion::ease_out(open))
        } else {
            sidebar_width
        };
        let side = egui::Panel::left("ytm-sidebar")
            .exact_size(sidebar_width)
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(paint::chrome_fill(&tokens))
                    // No bottom margin: the list runs up to the player bar.
                    .inner_margin(egui::Margin {
                        left: if collapsed { 6 } else { 10 },
                        right: if collapsed { 6 } else { 10 },
                        top: 4,
                        bottom: 0,
                    }),
            )
            .show(ui, |ui| {
                // Over the strip the overlay draws the same entries, so one of them.
                if !self.sidebar_overlay {
                    self.sidebar(ui, &tokens, collapsed, &mut actions);
                }
            });
        #[cfg(test)]
        {
            self.sidebar_area = side.response.rect;
        }
        if self.sidebar_overlay {
            self.sidebar_over_page(ui, &tokens, side.response.rect, &mut actions);
        }
        if !collapsed {
            self.sidebar_resize(ui, &tokens, side.response.rect, widest, &mut actions);
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::new().inner_margin(egui::Margin {
                left: 18,
                right: 18,
                top: 12,
                bottom: 0,
            }))
            .show(ui, |ui| {
                if self.vm.confirm_sign_in {
                    self.confirm_sign_in_bar(ui, &tokens, &mut actions);
                    ui.add_space(8.0);
                }
                let cached_visible = self.offline.as_ref().is_some_and(|offline| {
                    offline.cached_content_available && content_is_ready(&self.vm.content)
                });
                if let Some(offline) = self.offline.clone() {
                    if let PlayerAvailability::Unavailable { reason } = &self.vm.player.availability
                    {
                        if screens::playback_unavailable_banner(ui, &tokens, reason) {
                            actions.push(ShellAction::Ui(UiAction::RetryStream));
                        }
                        ui.add_space(8.0);
                    }
                    if cached_visible {
                        let results = screens::offline_banner(ui, &tokens, &offline);
                        for result in results {
                            actions.push(ShellAction::Offline(result));
                        }
                        ui.add_space(8.0);
                        if self.unresponsive {
                            self.unresponsive_banner(ui, &tokens, &mut actions);
                            ui.add_space(8.0);
                        }
                        // A new page fades in, rising a little. It is complete in the
                        // first frame: only its opacity and place move.
                        let id = egui::Id::unique("ytm-page-in");
                        let page = format!("{:?}", self.vm.route);
                        let t = if instant_home {
                            motion::snap(ui.ctx(), id, &page);
                            1.0
                        } else {
                            motion::changed(ui.ctx(), id, &page, motion::PAGE)
                        };
                        if t < 1.0 {
                            ui.add_space(8.0 * (1.0 - t));
                            ui.multiply_opacity(0.3 + 0.7 * t);
                        }
                        let page_actions = self.page_slot.show(ui, &self.vm, &tokens);
                        actions.extend(page_actions.into_iter().map(ShellAction::Ui));
                    } else {
                        let results = screens::offline_content(ui, &tokens, &offline);
                        for result in results {
                            actions.push(ShellAction::Offline(result));
                        }
                    }
                } else {
                    if let PlayerAvailability::Unavailable { reason } = &self.vm.player.availability
                    {
                        if screens::playback_unavailable_banner(ui, &tokens, reason) {
                            actions.push(ShellAction::Ui(UiAction::RetryStream));
                        }
                        ui.add_space(8.0);
                    }
                    if self.unresponsive {
                        self.unresponsive_banner(ui, &tokens, &mut actions);
                        ui.add_space(8.0);
                    }
                    // A new page fades in, rising a little. It is complete in the
                    // first frame: only its opacity and place move.
                    let id = egui::Id::unique("ytm-page-in");
                    let page = format!("{:?}", self.vm.route);
                    let t = if instant_home {
                        motion::snap(ui.ctx(), id, &page);
                        1.0
                    } else {
                        motion::changed(ui.ctx(), id, &page, motion::PAGE)
                    };
                    if t < 1.0 {
                        ui.add_space(8.0 * (1.0 - t));
                        ui.multiply_opacity(0.3 + 0.7 * t);
                    }
                    let page_actions = self.page_slot.show(ui, &self.vm, &tokens);
                    actions.extend(page_actions.into_iter().map(ShellAction::Ui));
                }
                // Over the page's lower edge, so coming and going moves nothing.
                if banner && !self.vm.confirm_sign_in {
                    // Its height is the last pass's: a wrong one is redone at once.
                    let id = egui::Id::unique("ytm-account-banner-height");
                    let height = ui.ctx().data(|data| data.get_temp::<f32>(id)).unwrap_or(72.0);
                    let mut area = ui.max_rect().shrink2(Vec2::new(0.0, 8.0));
                    area.min.y = area.max.y - height;
                    let over = egui::UiBuilder::new().max_rect(area);
                    let shown = ui
                        .scope_builder(over, |ui| {
                            self.account_banner(ui, &tokens, &mut actions);
                        })
                        .response
                        .rect
                        .height();
                    if (shown - height).abs() > 0.5 {
                        ui.ctx().data_mut(|data| data.insert_temp(id, shown));
                        ui.ctx().request_discard("account banner height");
                    }
                }
            });

        if self.sign_out_confirm {
            self.show_sign_out_confirmation(&ctx, &tokens, &mut actions);
        }

        self.toasts(&ctx, &tokens, &mut actions);
        if let Cover::Fading(alpha) = cover
            && let Some(startup) = &self.vm.startup
        {
            let top = if titled { TITLE_BAR_HEIGHT } else { 0.0 };
            let rect = Rect::from_min_max(screen.min + Vec2::new(0.0, top), screen.max);
            egui::Area::new(egui::Id::unique("ytm-startup-fade"))
                .order(egui::Order::Foreground)
                .fixed_pos(rect.min)
                .show(&ctx, |ui| loading_screen::paint(ui, &tokens, startup, rect, alpha));
        }
        if !self.native_decorations && !self.vm.window.maximized {
            resize_edges(ui);
        }
        actions
    }

    fn account_attention_needed(&self) -> bool {
        matches!(self.vm.account, AccountState::SignedIn(_))
            && (self.vm.account_checking
                || self.vm.account_unconfirmed
                || self.vm.account_context_invalid)
    }

    /// Whether the account banner is up. A check that ends quickly never
    /// shows it.
    fn account_banner_due(&self, ctx: &egui::Context) -> bool {
        let id = egui::Id::unique("ytm-account-checking-since");
        let quiet = self.vm.account_checking
            && !self.vm.account_unconfirmed
            && !self.vm.account_context_invalid;
        if !quiet {
            ctx.data_mut(|data| data.remove::<f64>(id));
            return self.account_attention_needed();
        }
        let now = ctx.input(|input| input.time);
        let since = ctx.data_mut(|data| *data.get_temp_mut_or(id, now));
        let left = CHECKING_QUIET - (now - since);
        if left > 0.0 {
            ctx.request_repaint_after(std::time::Duration::from_secs_f64(left));
            return false;
        }
        self.account_attention_needed()
    }

    /// Quiet bar: the sign-in page opens only on its button.
    fn confirm_sign_in_bar(
        &self,
        ui: &mut Ui,
        tokens: &ThemeTokens,
        actions: &mut Vec<ShellAction>,
    ) {
        let bg = tokens.surface.to_color32();
        egui::Frame::new()
            .fill(bg)
            .stroke(crate::widgets::paint::edge(tokens))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(egui::Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    let text_width = (ui.available_width() - 180.0).max(100.0);
                    ui.allocate_ui_with_layout(
                        Vec2::new(text_width, 0.0),
                        Layout::top_down(Align::LEFT),
                        |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new("Google wants you to confirm your sign-in")
                                        .size(13.0)
                                        .color(components::muted_on(tokens, bg)),
                                )
                                .wrap(),
                            );
                        },
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        for (label, kind, action) in [
                            (
                                "Dismiss",
                                components::ButtonKind::Secondary,
                                UiAction::DismissSignInConfirmation,
                            ),
                            ("Sign in", components::ButtonKind::Secondary, UiAction::OpenSignIn),
                        ] {
                            if components::button(ui, tokens, label, kind, true).clicked() {
                                actions.push(ShellAction::Ui(action));
                            }
                        }
                    });
                });
            });
    }

    fn account_banner(&self, ui: &mut Ui, tokens: &ThemeTokens, actions: &mut Vec<ShellAction>) {
        let bg = tokens.surface.to_color32();
        let (title, detail) = if self.vm.account_checking {
            (
                "Checking your account…",
                "You can browse and play. Likes and playlist changes are off until your account is confirmed.",
            )
        } else if self.vm.account_unconfirmed {
            (
                "Signed in, but the account could not be confirmed",
                "YouTube Music didn't report a channel, handle or account id. You can browse and play; likes and playlist changes are off.",
            )
        } else {
            (
                "Account details could not be confirmed",
                "We couldn't confirm your account details. You can browse and play, but likes and playlist changes are off until you try again.",
            )
        };
        egui::Frame::new()
            .fill(bg)
            .stroke(crate::widgets::paint::edge(tokens))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(egui::Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    let (icon_rect, _) = ui.allocate_exact_size(Vec2::splat(16.0), Sense::hover());
                    components::draw_icon(
                        ui.painter(),
                        icon_rect,
                        Icon::Warning,
                        components::warning_on(tokens, bg),
                    );
                    ui.add_space(2.0);
                    let text_width = (ui.available_width() - 108.0).max(160.0);
                    ui.allocate_ui_with_layout(
                        Vec2::new(text_width, 0.0),
                        Layout::top_down(Align::LEFT),
                        |ui| {
                            ui.spacing_mut().item_spacing.y = 1.0;
                            ui.label(
                                RichText::new(title)
                                    .size(14.5)
                                    .family(crate::widgets::fonts::face(
                                        ui.ctx(),
                                        crate::widgets::fonts::Weight::SemiBold,
                                    ))
                                    .color(components::warning_on(tokens, bg)),
                            );
                            ui.add(
                                egui::Label::new(
                                    RichText::new(detail)
                                        .size(13.0)
                                        .color(components::muted_on(tokens, bg)),
                                )
                                .wrap(),
                            );
                        },
                    );
                    if !self.vm.account_checking {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let response = components::button(
                                ui,
                                tokens,
                                "Try again",
                                components::ButtonKind::Secondary,
                                true,
                            );
                            crate::probe_record!(
                                ui.ctx(),
                                "main",
                                "account.try_again",
                                response.rect,
                                response.has_focus()
                            );
                            if response.clicked() {
                                actions.push(ShellAction::Ui(UiAction::RetryAccountVerification));
                            }
                        });
                    }
                });
            });
    }

    fn account_avatar_button(
        &mut self,
        ui: &mut Ui,
        tokens: &ThemeTokens,
        profile: &ytm_api::AccountProfile,
        rect: Rect,
    ) -> Rect {
        let id = ui.scope_id().with("account-avatar");
        let response = ui.interact(rect, id, Sense::click());
        let painter = ui.painter().clone();
        if self.account_menu_open {
            painter.circle_filled(rect.center(), 18.0, tokens.surface_alt.to_color32());
        }
        crate::widgets::artwork::paint_artwork(
            &painter,
            rect.shrink(2.0),
            &mut self.images,
            ui.ctx(),
            profile.avatar.as_ref(),
            tokens,
            ArtworkShape::Circle,
        );
        if response.has_focus() {
            paint_focus_ring_radius(&painter, rect.shrink(2.0), 17, tokens);
        }
        let open = self.account_menu_open;
        let label = format!("Account menu: {}", profile.name);
        response.widget_info(|| WidgetInfo::selected(Role::Button, true, open, label.clone()));
        crate::probe_record!(ui.ctx(), "main", "account.avatar", rect, response.has_focus());
        let keyboard = response.has_focus()
            && ui.input(|input| input.key_pressed(Key::Enter) || input.key_pressed(Key::Space));
        if response.clicked() || keyboard {
            self.account_menu_open = !self.account_menu_open;
            self.sign_out_confirm = false;
        }
        rect
    }

    fn account_menu(
        &mut self,
        ctx: &egui::Context,
        tokens: &ThemeTokens,
        profile: &ytm_api::AccountProfile,
        anchor: Rect,
    ) {
        let pos = Pos2::new((anchor.right() - 252.0).max(8.0), anchor.bottom() + 6.0);
        let frame = egui::Frame::new()
            .fill(tokens.surface_alt.to_color32())
            .shadow(crate::widgets::paint::soft_shadow(tokens.surface_alt.to_color32()))
            .stroke(crate::widgets::paint::edge(tokens))
            .corner_radius(CornerRadius::same(RADIUS_PANEL))
            .inner_margin(egui::Margin::same(8));
        let mut close_menu = false;
        let mut open_sign_out = false;
        let images = &mut self.images;
        let grow = motion::appear(ctx, egui::Id::unique("ytm-account-menu-in"), motion::POP);
        let area = egui::Area::new(egui::Id::unique("ytm-account-menu"))
            .order(egui::Order::Foreground)
            .fixed_pos(pos)
            .show(ctx, |ui| {
                frame.show(ui, |ui| {
                    ui.set_width(236.0);
                    compact_menu(ui);
                    ui.horizontal(|ui| {
                        let (avatar_rect, _) =
                            ui.allocate_exact_size(Vec2::splat(44.0), Sense::hover());
                        let painter = ui.painter().clone();
                        crate::widgets::artwork::paint_artwork(
                            &painter,
                            avatar_rect,
                            images,
                            ctx,
                            profile.avatar.as_ref(),
                            tokens,
                            ArtworkShape::Circle,
                        );
                        ui.add_space(4.0);
                        ui.vertical(|ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&profile.name)
                                        .size(15.0)
                                        .family(crate::widgets::fonts::face(
                                            ui.ctx(),
                                            crate::widgets::fonts::Weight::SemiBold,
                                        ))
                                        .color(tokens.text.to_color32()),
                                )
                                .truncate(),
                            );
                            if let Some(handle) = &profile.handle {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(handle)
                                            .size(13.0)
                                            .color(tokens.text_muted.to_color32()),
                                    )
                                    .truncate(),
                                );
                            }
                            ui.horizontal(|ui| {
                                if profile.is_premium {
                                    components::premium_badge(ui, tokens);
                                } else if !profile.membership_unknown {
                                    components::badge(
                                        ui,
                                        tokens,
                                        "Free account",
                                        tokens.text_muted.to_color32(),
                                    );
                                }
                            });
                        });
                    });
                    ui.add_space(6.0);
                    ui.separator();
                    ui.add_space(2.0);
                    let sign_out = menu_entry_state(
                        ui,
                        tokens,
                        Some(crate::widgets::icons::Icon::ChevronRight),
                        "Sign out",
                        Some("Sign out on this device"),
                        true,
                        true,
                        None,
                    );
                    crate::probe_record!(
                        ui.ctx(),
                        "main",
                        "account.sign_out",
                        sign_out.rect(),
                        sign_out.has_focus()
                    );
                    if sign_out.clicked() {
                        close_menu = true;
                        open_sign_out = true;
                    }
                });
            });
        if close_menu {
            self.account_menu_open = false;
        }
        if open_sign_out {
            self.sign_out_confirm = true;
        }
        if ctx.input(|input| input.key_pressed(Key::Escape)) {
            self.account_menu_open = false;
        }
        let menu = &area.response;
        motion::pop(ctx, menu.layer_id, menu.rect.right_top(), grow);
        if let Some(pos) = ctx.input(|input| input.pointer.interact_pos())
            && ctx.input(|input| input.pointer.any_click())
            && !area.response.rect.contains(pos)
            && !anchor.expand(4.0).contains(pos)
        {
            self.account_menu_open = false;
        }
    }

    fn show_sign_out_confirmation(
        &mut self,
        ctx: &egui::Context,
        tokens: &ThemeTokens,
        actions: &mut Vec<ShellAction>,
    ) {
        let frame = egui::Frame::new()
            .fill(tokens.surface_alt.to_color32())
            .shadow(crate::widgets::paint::soft_shadow(tokens.surface_alt.to_color32()))
            .stroke(crate::widgets::paint::edge(tokens))
            .corner_radius(CornerRadius::same(12))
            .inner_margin(egui::Margin::same(18));
        let mut cancel = false;
        let mut confirm = false;
        let modal = egui::Modal::new(egui::Id::unique("ytm-sign-out-confirm"))
            .frame(frame)
            .show(ctx, |ui| {
                ui.set_width(360.0);
                ui.label(
                    RichText::new("Sign out of YouTube Music?")
                        .size(17.5)
                        .family(crate::widgets::fonts::face(ui.ctx(), crate::widgets::fonts::Weight::SemiBold))
                        .color(tokens.text.to_color32()),
                );
                ui.add_space(6.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "You'll be signed out on this device. You can sign in again at any time.",
                        )
                        .size(14.0)
                        .color(tokens.text_muted.to_color32()),
                    )
                    .wrap(),
                );
                ui.add_space(14.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let sign_out =
                        components::button(ui, tokens, "Sign out", components::ButtonKind::Danger, true);
                    crate::probe_record!(
                        ui.ctx(),
                        "main",
                        "account.confirm_sign_out",
                        sign_out.rect,
                        sign_out.has_focus()
                    );
                    if sign_out.clicked() {
                        confirm = true;
                    }
                    let cancel_button =
                        components::button(ui, tokens, "Cancel", components::ButtonKind::Secondary, true);
                    crate::probe_record!(
                        ui.ctx(),
                        "main",
                        "account.cancel_sign_out",
                        cancel_button.rect,
                        cancel_button.has_focus()
                    );
                    if cancel_button.clicked() {
                        cancel = true;
                    }
                });
            });
        if confirm {
            self.sign_out_confirm = false;
            actions.push(ShellAction::Ui(UiAction::SignOut));
        } else if cancel || modal.should_close() {
            self.sign_out_confirm = false;
        }
    }

    fn unresponsive_banner(
        &self,
        ui: &mut Ui,
        tokens: &ThemeTokens,
        actions: &mut Vec<ShellAction>,
    ) {
        let bg = tokens.surface.to_color32();
        egui::Frame::new()
            .fill(bg)
            .stroke(crate::widgets::paint::edge(tokens))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(egui::Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    let (icon_rect, _) = ui.allocate_exact_size(Vec2::splat(16.0), Sense::hover());
                    components::draw_icon(
                        ui.painter(),
                        icon_rect,
                        Icon::Warning,
                        components::warning_on(tokens, bg),
                    );
                    ui.add_space(2.0);
                    let text_width = (ui.available_width() - 96.0).max(160.0);
                    ui.allocate_ui_with_layout(
                        Vec2::new(text_width, 0.0),
                        Layout::top_down(Align::LEFT),
                        |ui| {
                            ui.spacing_mut().item_spacing.y = 1.0;
                            ui.label(
                                RichText::new("YouTube Music isn't responding")
                                    .size(14.5)
                                    .family(crate::widgets::fonts::face(
                                        ui.ctx(),
                                        crate::widgets::fonts::Weight::SemiBold,
                                    ))
                                    .color(components::warning_on(tokens, bg)),
                            );
                            ui.add(
                                egui::Label::new(
                                    RichText::new(
                                        "Reload the page. If it keeps happening, restart VYRO.",
                                    )
                                    .size(13.0)
                                    .color(components::muted_on(tokens, bg)),
                                )
                                .wrap(),
                            );
                        },
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if components::button(
                            ui,
                            tokens,
                            "Reload",
                            components::ButtonKind::Secondary,
                            true,
                        )
                        .clicked()
                        {
                            actions.push(ShellAction::Ui(UiAction::Refresh));
                        }
                    });
                });
            });
    }

    fn title_bar(&mut self, ui: &mut Ui, tokens: &ThemeTokens, actions: &mut Vec<ShellAction>) {
        let width = ui.available_width();
        let (rect, bg_response) =
            ui.allocate_exact_size(Vec2::new(width, TITLE_BAR_HEIGHT), Sense::click_and_drag());
        ui.painter().rect_filled(rect, CornerRadius::ZERO, paint::chrome_fill(tokens));
        let border = Rect::from_min_max(Pos2::new(rect.left(), rect.bottom() - 1.0), rect.max);
        // The title bar and the top bar are one surface.
        if tokens.high_contrast {
            ui.painter().rect_filled(border, CornerRadius::ZERO, tokens.border.to_color32());
        }
        if bg_response.drag_started() {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
        }
        if bg_response.double_clicked() {
            actions.push(ShellAction::Ui(UiAction::ToggleMaximizeWindow));
        }
        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(Rect::from_min_max(
                    Pos2::new(rect.left() + 10.0, rect.top()),
                    Pos2::new(rect.right(), rect.bottom()),
                ))
                .layout(Layout::left_to_right(Align::Center)),
        );
        child.spacing_mut().item_spacing = Vec2::new(6.0, 0.0);
        let (logo_rect, _) = child.allocate_exact_size(Vec2::new(18.0, 18.0), Sense::hover());
        components::draw_logo(child.painter(), logo_rect);
        let mut title = String::from("VYRO");
        if self.unresponsive {
            title.push_str(" (Unresponsive)");
        }
        child.label(RichText::new(title).font(crate::widgets::fonts::titlebar_font(14.0)).color(
            if self.unresponsive {
                components::warning_on(tokens, tokens.surface.to_color32())
            } else {
                tokens.text.to_color32()
            },
        ));
        // The update button's slot is always reserved so showing it never shifts the
        // window controls (no title-bar layout flicker when an update becomes ready).
        let update_w = 36.0;
        let right_w = update_w + 28.0 + 6.0 + 40.0 * 3.0;
        let avail = child.available_width();
        child.add_space((avail - right_w).max(0.0));
        child.with_layout(Layout::left_to_right(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            if self.update_ready {
                let (rect, update_response) =
                    ui.allocate_exact_size(Vec2::new(28.0, 28.0), Sense::click());
                let update_response = update_response.hover_tip("Restart to install update");
                update_response.widget_info(|| {
                    egui::WidgetInfo::labeled(egui::Role::Button, true, "Restart to install update")
                });
                if update_response.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                let hover = if update_response.hovered() { 1.0 } else { 0.0 };
                let stops = paint::primary_stops(tokens, hover, false);
                paint::gradient_rect(ui.painter(), rect, f32::from(RADIUS_CONTROL), stops);
                components::draw_icon(
                    ui.painter(),
                    Rect::from_center_size(rect.center(), Vec2::splat(16.0)),
                    Icon::Update,
                    tokens.on_accent().to_color32(),
                );
                if update_response.has_focus() {
                    ui.painter().rect_stroke(
                        rect.shrink(1.0),
                        CornerRadius::same(RADIUS_CONTROL),
                        Stroke::new(2.0, tokens.on_accent().to_color32()),
                        StrokeKind::Inside,
                    );
                }
                if update_response.clicked() {
                    actions.push(ShellAction::RestartToUpdate);
                }
                ui.add_space(8.0);
            } else {
                // Keep the same footprint whether or not the button shows.
                ui.add_space(36.0);
            }
            let miniplayer_button = components::icon_button(
                ui,
                tokens,
                Icon::Miniplayer,
                "Open miniplayer",
                Vec2::new(28.0, 28.0),
                true,
            );
            crate::probe_record!(
                ui.ctx(),
                "main",
                "titlebar.miniplayer",
                miniplayer_button.rect,
                miniplayer_button.has_focus()
            );
            if miniplayer_button.clicked() {
                actions.push(ShellAction::OpenMiniplayer);
            }
            ui.add_space(6.0);
            let minimize_button = components::icon_button(
                ui,
                tokens,
                Icon::Minimize,
                "Minimize",
                Vec2::new(40.0, TITLE_BAR_HEIGHT),
                true,
            );
            crate::probe_record!(
                ui.ctx(),
                "main",
                "titlebar.minimize",
                minimize_button.rect,
                minimize_button.has_focus()
            );
            if minimize_button.clicked() {
                actions.push(ShellAction::Ui(UiAction::MinimizeWindow));
            }
            let maximized = self.vm.window.maximized;
            let max_icon = if maximized { Icon::Restore } else { Icon::Maximize };
            let max_label = if maximized { "Restore" } else { "Maximize" };
            let maximize_button = components::icon_button(
                ui,
                tokens,
                max_icon,
                max_label,
                Vec2::new(40.0, TITLE_BAR_HEIGHT),
                true,
            );
            crate::probe_record!(
                ui.ctx(),
                "main",
                "titlebar.maximize",
                maximize_button.rect,
                maximize_button.has_focus()
            );
            if maximize_button.clicked() {
                actions.push(ShellAction::Ui(UiAction::ToggleMaximizeWindow));
            }
            let close_button = components::icon_button(
                ui,
                tokens,
                Icon::Close,
                "Close",
                Vec2::new(40.0, TITLE_BAR_HEIGHT),
                true,
            );
            crate::probe_record!(
                ui.ctx(),
                "main",
                "titlebar.close",
                close_button.rect,
                close_button.has_focus()
            );
            if close_button.clicked() {
                actions.push(ShellAction::Ui(UiAction::CloseWindow));
            }
        });
    }

    /// The one bar above the page, on one centre line: Home, history
    /// and the page tabs on the left; search, theme, settings and account on the
    /// right; only empty space between. [`bar_plan`] says what a narrow window
    /// gives up.
    fn nav_bar(&mut self, ui: &mut Ui, tokens: &ThemeTokens, actions: &mut Vec<ShellAction>) {
        let row = ui.max_rect();
        let account = self.vm.account.clone();
        let text_width = |ui: &Ui, text: &str, size: f32| {
            let font = FontId::proportional(size);
            ui.painter().layout_no_wrap(text.to_owned(), font, Color32::WHITE).size().x
        };
        let tabs: [(&str, NavIcon, Route); 4] = [
            ("Explore", NavIcon::Explore, Route::Explore),
            ("Library", NavIcon::Library, Route::Library { section: LibrarySection::Songs }),
            ("History", NavIcon::History, Route::History),
            ("Queue", NavIcon::Queue, Route::Queue),
        ];
        let labelled =
            tabs.each_ref().map(|(label, ..)| (text_width(ui, label, 15.0) + TAB_CHROME).ceil());
        let sign_in = if account == AccountState::Expired { "Sign in again" } else { "Sign in" };
        let who = match &account {
            AccountState::SignedIn(profile) => BarAccount::SignedIn {
                premium: profile.is_premium.then(|| components::premium_badge_width(ui)),
                // Measured in the face and size it is drawn in.
                name: crate::widgets::tile::elided_weight(
                    ui,
                    &profile.name,
                    (14.5, crate::widgets::fonts::Weight::Medium),
                    tokens.text.to_color32(),
                    ACCOUNT_NAME_MAX,
                    1,
                )
                .size()
                .x
                .ceil(),
            },
            AccountState::SignedOut | AccountState::Expired => {
                BarAccount::SignedOut { button: (text_width(ui, sign_in, 14.0) + 50.0).ceil() }
            }
        };
        // Home sits in the left column, over the sidebar; with the sidebar open
        // it is labelled.
        let home_text = !self.narrow && !self.sidebar_collapsed;
        let home_width =
            if home_text { (text_width(ui, "Home", 15.0) + 54.0).ceil() } else { CORNER };
        let home_left = ui.ctx().content_rect().left() + AXIS - CORNER * 0.5;
        let lead = home_left - row.left() + home_width;
        let middle = ui.ctx().content_rect().center().x - row.left();
        let open = tabs.iter().position(|(.., route)| route_matches(&self.vm.route, route));
        let plan = bar_plan(row.width(), middle, lead, &labelled, who);
        #[cfg(test)]
        self.bar_rects.clear();

        let at = |x: f32, width: f32| {
            Rect::from_min_size(
                Pos2::new(x, row.center().y - CONTROL * 0.5),
                Vec2::new(width, CONTROL),
            )
        };
        let home_rect = Rect::from_min_size(
            Pos2::new(home_left, row.center().y - CORNER * 0.5),
            Vec2::new(home_width, CORNER),
        );

        // Every place is known before the box is drawn: it follows this frame's
        // layout, never the last one's.
        let mut x = home_rect.right() + WITHIN;
        let history_rects = [plan.back, plan.forward].map(|shown| {
            shown.then(|| {
                let rect = at(x, CONTROL);
                x += CONTROL + WITHIN;
                rect
            })
        });
        let tab_rects: Vec<Rect> = tabs
            .iter()
            .take(plan.tabs)
            .enumerate()
            .map(|(index, _)| {
                let text = match plan.labels {
                    TabLabels::All => true,
                    TabLabels::Open => open == Some(index),
                    TabLabels::None => false,
                };
                let rect = at(x, if text { labelled[index] } else { CONTROL });
                x += rect.width() + TAB_GAP;
                rect
            })
            .collect();
        let boxes = if tokens.high_contrast {
            // No box is drawn, so no entry may keep its dark ink for one.
            self.tab_boxes = TabBoxes::default();
            [BoxShape::NONE; 2]
        } else {
            let at_home = (self.vm.route == Route::Home).then_some(home_rect);
            self.tab_boxes.update(ui.ctx(), at_home, open, &tab_rects)
        };
        for shape in boxes {
            if shape.alpha > 0.0 {
                ui.painter().rect_filled(
                    shape.rect,
                    CornerRadius::same(paint::RADIUS_FIELD),
                    tokens.fill_start.to_color32().gamma_multiply(shape.alpha),
                );
            }
        }
        // Home, back, forward.
        let entry = BarEntry {
            id: egui::Id::unique(("ytm-tab", "Home")),
            label: "Home",
            icon: NavIcon::Home,
            text: home_text,
            active: Some(route_matches(&self.vm.route, &Route::Home)),
            enabled: true,
            hovered: self.hover_preview.as_deref() == Some("Home"),
            tip_beside: None,
            boxes,
        };
        self.home_rect = home_rect;
        let response = bar_entry(ui, tokens, home_rect, &entry);
        crate::probe_record!(ui.ctx(), "main", "topbar.Home", home_rect, response.has_focus());
        #[cfg(test)]
        self.bar_rects.push(("Home".to_owned(), home_rect));
        let at_home = route_matches(&self.vm.route, &Route::Home);
        prefetch_on_rest(ui, &response, &Route::Home, at_home, actions);
        if response.clicked() {
            actions.push(ShellAction::Ui(UiAction::Navigate(Route::Home)));
        }
        let history = [
            (history_rects[0], NavIcon::ChevronLeft, "Back", "back", self.vm.history.can_back()),
            (
                history_rects[1],
                NavIcon::ChevronRight,
                "Forward",
                "forward",
                self.vm.history.can_forward(),
            ),
        ];
        for (rect, icon, label, probe, enabled) in history {
            let Some(rect) = rect else { continue };
            let entry = BarEntry {
                id: egui::Id::unique(("ytm-bar", probe)),
                label,
                icon,
                text: false,
                active: None,
                enabled,
                hovered: self.hover_preview.as_deref() == Some(label),
                tip_beside: None,
                boxes,
            };
            let response = bar_entry(ui, tokens, rect, &entry);
            crate::probe_record!(
                ui.ctx(),
                "main",
                &format!("navbar.{probe}"),
                rect,
                response.has_focus()
            );
            #[cfg(test)]
            self.bar_rects.push((label.to_owned(), rect));
            if response.clicked() {
                actions.push(ShellAction::Ui(if probe == "back" {
                    UiAction::Back
                } else {
                    UiAction::Forward
                }));
            }
        }
        // Page tabs.
        for (index, ((label, icon, route), &rect)) in tabs.into_iter().zip(&tab_rects).enumerate() {
            let text = rect.width() > CONTROL;
            let entry = BarEntry {
                id: egui::Id::unique(("ytm-tab", label)),
                label,
                icon,
                text,
                active: Some(route_matches(&self.vm.route, &route)),
                enabled: true,
                hovered: self.hover_preview.as_deref() == Some(label),
                tip_beside: None,
                boxes,
            };
            let response = bar_entry(ui, tokens, rect, &entry);
            crate::probe_record!(
                ui.ctx(),
                "main",
                &format!("topbar.{label}"),
                rect,
                response.has_focus()
            );
            #[cfg(test)]
            self.bar_rects.push((label.to_owned(), rect));
            prefetch_on_rest(ui, &response, &route, open == Some(index), actions);
            if response.clicked() {
                actions.push(ShellAction::Ui(UiAction::Navigate(route)));
            }
        }

        // The right group, laid from the right edge.
        let mut right = row.right();
        let mut take = |width: f32, gap: f32| {
            let rect = at(right - width, width);
            right = rect.left() - gap;
            rect
        };
        // Places from the right edge; drawn below, left to right.
        let account_width = match who {
            BarAccount::SignedOut { button } if plan.sign_in_text => button,
            _ => CONTROL,
        };
        let account_rect = take(account_width, WITHIN);
        let name_width = match who {
            BarAccount::SignedIn { name, .. } => plan.name.then_some(name),
            BarAccount::SignedOut { .. } => None,
        };
        let name_rect = name_width.map(|width| take(width, WITHIN));
        let premium_rect = match who {
            BarAccount::SignedIn { premium: Some(width), .. } if plan.premium => {
                Some(take(width, WITHIN))
            }
            _ => None,
        };
        // Sixteen points between the icon and the account.
        let _ = take(0.0, BETWEEN - WITHIN * 2.0);
        let gear = plan.gear.then(|| take(CONTROL, WITHIN));

        // The field has its own space, centred on the window.
        let search = at(row.left() + plan.field_left, plan.field_width);
        #[cfg(test)]
        self.bar_rects.push(("Search".to_owned(), search));
        self.search_box(ui, tokens, search, actions);
        if let Some(rect) = gear {
            let entry = BarEntry {
                id: egui::Id::unique(("ytm-tab", "Settings")),
                label: "Settings",
                icon: NavIcon::Settings,
                text: false,
                active: Some(self.vm.route == Route::Settings),
                enabled: true,
                hovered: self.hover_preview.as_deref() == Some("Settings"),
                tip_beside: None,
                boxes,
            };
            let response = bar_entry(ui, tokens, rect, &entry);
            crate::probe_record!(ui.ctx(), "main", "topbar.Settings", rect, response.has_focus());
            #[cfg(test)]
            self.bar_rects.push(("Settings".to_owned(), rect));
            if response.clicked() {
                actions.push(ShellAction::Ui(UiAction::OpenSettings));
            }
        }
        let mut avatar_anchor = None;
        match &account {
            AccountState::SignedIn(profile) => {
                if let Some(rect) = premium_rect {
                    let mut child = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(rect)
                            .layout(Layout::left_to_right(Align::Center)),
                    );
                    components::premium_badge(&mut child, tokens);
                    #[cfg(test)]
                    self.bar_rects.push(("Premium".to_owned(), rect));
                }
                if let Some(rect) = name_rect {
                    let ink = tokens.text.to_color32();
                    let galley = crate::widgets::tile::elided_weight(
                        ui,
                        &profile.name,
                        (14.5, crate::widgets::fonts::Weight::Medium),
                        ink,
                        rect.width(),
                        1,
                    );
                    let top = rect.center().y - galley.size().y * 0.5;
                    ui.painter().galley(Pos2::new(rect.left(), top), galley, ink);
                    #[cfg(test)]
                    self.bar_rects.push(("Name".to_owned(), rect));
                }
                #[cfg(test)]
                self.bar_rects.push(("Account".to_owned(), account_rect));
                avatar_anchor = Some(self.account_avatar_button(ui, tokens, profile, account_rect));
            }
            AccountState::SignedOut | AccountState::Expired => {
                let id = egui::Id::unique("ytm-sign-in");
                let response =
                    sign_in_entry(ui, tokens, account_rect, id, sign_in, plan.sign_in_text);
                crate::probe_record!(
                    ui.ctx(),
                    "main",
                    "topbar.Sign in",
                    account_rect,
                    response.has_focus()
                );
                #[cfg(test)]
                self.bar_rects.push((sign_in.to_owned(), account_rect));
                if response.clicked() {
                    actions.push(ShellAction::Ui(UiAction::OpenSignIn));
                }
            }
        }
        if self.account_menu_open
            && let (AccountState::SignedIn(profile), Some(anchor)) = (&account, avatar_anchor)
        {
            self.account_menu(ui.ctx(), tokens, profile, anchor);
        }
    }

    /// The search field. It is Search: clicking it, typing or Enter opens the
    /// Search page, which reads what is typed here.
    fn search_box(
        &mut self,
        ui: &mut Ui,
        tokens: &ThemeTokens,
        rect: Rect,
        actions: &mut Vec<ShellAction>,
    ) {
        let search_id = egui::Id::unique("ytm-search");
        if std::mem::take(&mut self.focus_search) {
            ui.memory_mut(|memory| memory.request_focus(search_id));
        }
        let on_search = matches!(self.vm.route, Route::Search { .. });
        let had_focus = ui.memory(|memory| memory.has_focus(search_id));
        if let Route::Search { query, .. } = &self.vm.route
            && *query != self.synced_query
        {
            self.synced_query.clone_from(query);
            if !had_focus {
                self.search.clone_from(query);
            }
        }
        let shortcut = !had_focus && crate::pages::shortcuts::search_focus_shortcut(ui.ctx());
        if shortcut {
            ui.memory_mut(|memory| memory.request_focus(search_id));
        }
        // A narrow field has no room for the whole hint.
        let hint = if rect.width() < 300.0 { "Search" } else { "Search songs, albums, artists" };
        let response = crate::widgets::controls::pill_field(
            ui,
            tokens,
            rect,
            search_id,
            &mut self.search,
            hint,
            "Search songs, albums, artists",
            40.0,
        );
        let muted = components::muted_on(tokens, tokens.background.to_color32());
        crate::probe_record!(ui.ctx(), "main", "search.global", rect, response.has_focus());
        let entered = response.lost_focus() && ui.input(|input| input.key_pressed(Key::Enter));
        let end = Pos2::new(rect.right() - 20.0, rect.center().y);
        if !self.search.is_empty() {
            let clear = crate::widgets::controls::icon_button_at(
                ui,
                Rect::from_center_size(end, Vec2::splat(28.0)),
                egui::Id::unique("ytm-search-clear"),
                tokens,
                NavIcon::Close,
                "Clear search",
                false,
                true,
            );
            if clear.clicked() {
                self.search.clear();
                ui.memory_mut(|memory| memory.request_focus(search_id));
            }
        } else if !had_focus && !response.has_focus() {
            let key = Rect::from_center_size(end, Vec2::splat(20.0));
            crate::widgets::paint::control(
                ui.painter(),
                key,
                4.0,
                tokens.surface_raised.to_color32(),
                tokens,
            );
            ui.painter().text(
                key.center(),
                Align2::CENTER_CENTER,
                "/",
                FontId::proportional(13.5),
                muted,
            );
        }
        // Tabbing past it opens nothing.
        if !on_search && (shortcut || response.clicked() || response.changed() || entered) {
            let query = if entered { self.search.trim().to_owned() } else { String::new() };
            actions.push(ShellAction::Ui(UiAction::Navigate(search_route(query))));
        }
        ui.data_mut(|data| {
            data.insert_temp(search_draft_id(), SearchDraft { text: self.search.clone(), entered });
        });
    }

    /// The full sidebar over the page. A press outside it, Escape or opening a
    /// playlist closes it.
    fn sidebar_over_page(
        &mut self,
        ui: &mut Ui,
        tokens: &ThemeTokens,
        strip: Rect,
        actions: &mut Vec<ShellAction>,
    ) {
        let width = self.sidebar_width.clamp(SIDEBAR_MIN_WIDTH, SIDEBAR_MAX_WIDTH);
        let rect = Rect::from_min_size(strip.min, Vec2::new(width, strip.height()));
        let popup = egui::Popup::is_any_open(ui.ctx());
        let before = actions.len();
        egui::Area::new(egui::Id::unique("ytm-sidebar-overlay"))
            .order(egui::Order::Middle)
            .fixed_pos(rect.min)
            .show(ui.ctx(), |ui| {
                // Takes the clicks, so none reaches the page below.
                ui.allocate_rect(rect, Sense::click());
                ui.painter().rect_filled(rect, CornerRadius::ZERO, tokens.surface.to_color32());
                ui.painter().rect_filled(
                    Rect::from_min_max(Pos2::new(rect.right() - 1.0, rect.top()), rect.max),
                    CornerRadius::ZERO,
                    tokens.border.to_color32(),
                );
                let inner = Rect::from_min_max(
                    rect.min + Vec2::new(10.0, 4.0),
                    rect.max - Vec2::new(10.0, 0.0),
                );
                let mut child = ui.new_child(egui::UiBuilder::new().max_rect(inner));
                self.sidebar(&mut child, tokens, false, actions);
            });
        let opened = actions[before..]
            .iter()
            .any(|action| matches!(action, ShellAction::Ui(UiAction::Navigate(_))));
        // The top bar is left alone: its toggle closes the overlay itself.
        let outside = ui.input(|input| {
            input.pointer.any_pressed()
                && input
                    .pointer
                    .interact_pos()
                    .is_some_and(|pos| pos.y >= rect.top() && !rect.contains(pos))
        });
        let escape = !popup
            && ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
        if opened || escape || (outside && !popup) {
            self.sidebar_overlay = false;
            ui.ctx().request_repaint();
        }
    }

    fn sidebar(
        &mut self,
        ui: &mut Ui,
        tokens: &ThemeTokens,
        collapsed: bool,
        actions: &mut Vec<ShellAction>,
    ) {
        // Nothing the sidebar draws may stretch its panel or leave it.
        let area = ui.max_rect();
        let below = if collapsed { CORNER + 6.0 } else { 0.0 };
        let list = Rect::from_min_max(Pos2::new(area.left(), area.top() + below), area.max);
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(list));
        // Room for focus rings at the top and sides, none over the player bar.
        let mut clip = list.expand(4.0);
        clip.max.y = area.bottom();
        child.shrink_clip_rect(clip);
        let mut asked = Vec::new();
        let mut view = None;
        library_sidebar::show(
            &mut child,
            tokens,
            &mut self.images,
            &self.vm,
            self.sidebar_view,
            collapsed,
            &mut self.sidebar_ui,
            &mut asked,
            &mut view,
        );
        ui.allocate_rect(area, Sense::hover());
        // Over the header row, so it is drawn after it.
        self.sidebar_toggle(ui, tokens, area.top() - 3.0, actions);
        actions.extend(asked.into_iter().map(ShellAction::Ui));
        if let Some(view) = view {
            self.sidebar_view = view;
            actions.push(ShellAction::SetSidebarView(view));
        }
    }

    /// Expands or collapses the sidebar; directly below Home in every state.
    fn sidebar_toggle(
        &mut self,
        ui: &mut Ui,
        tokens: &ThemeTokens,
        top: f32,
        actions: &mut Vec<ShellAction>,
    ) {
        let collapsed = if self.narrow { !self.sidebar_overlay } else { self.sidebar_collapsed };
        let label = if collapsed { "Expand sidebar" } else { "Collapse sidebar" };
        let left = ui.ctx().content_rect().left() + AXIS - CORNER * 0.5;
        let rect = Rect::from_min_size(Pos2::new(left, top), Vec2::splat(CORNER));
        let entry = BarEntry {
            id: egui::Id::unique(("ytm-bar", "sidebar_toggle")),
            label,
            icon: NavIcon::Menu,
            text: false,
            active: None,
            enabled: true,
            hovered: self.hover_preview.as_deref() == Some(label),
            tip_beside: Some(self.home_rect),
            // Below the bar: the white box never reaches it.
            boxes: [BoxShape::NONE; 2],
        };
        let response = bar_entry(ui, tokens, rect, &entry);
        crate::probe_record!(ui.ctx(), "main", "navbar.sidebar_toggle", rect, response.has_focus());
        if response.clicked() {
            if self.narrow {
                // A narrow window opens it over the page and saves nothing.
                self.sidebar_overlay = collapsed;
            } else {
                self.sidebar_collapsed = !collapsed;
                actions.push(ShellAction::SetSidebarCollapsed(!collapsed));
            }
        }
    }

    /// The draggable right edge of the sidebar; arrows move it when focused.
    fn sidebar_resize(
        &mut self,
        ui: &mut Ui,
        tokens: &ThemeTokens,
        panel: Rect,
        widest: f32,
        actions: &mut Vec<ShellAction>,
    ) {
        let id = egui::Id::unique("ytm-sidebar-resize");
        let edge = Rect::from_min_max(
            Pos2::new(panel.right() - 3.0, panel.top()),
            Pos2::new(panel.right() + 4.0, panel.bottom()),
        );
        let response = ui.interact(edge, id, Sense::click_and_drag());
        response.widget_info(|| egui::WidgetInfo::labeled(Role::Button, true, "Resize sidebar"));
        ui.memory_mut(|memory| {
            let filter = egui::EventFilter { horizontal_arrows: true, ..Default::default() };
            memory.set_focus_lock_filter(id, filter);
        });
        if response.hovered() || response.dragged() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
        }
        if response.hovered() || response.dragged() || response.has_focus() {
            ui.painter().rect_filled(
                Rect::from_min_size(
                    Pos2::new(panel.right() - 1.0, panel.top()),
                    Vec2::new(2.0, panel.height()),
                ),
                CornerRadius::ZERO,
                tokens.accent.to_color32(),
            );
        }
        let mut save = response.drag_stopped();
        if response.dragged()
            && let Some(pointer) = response.interact_pointer_pos()
        {
            self.sidebar_width = (pointer.x - panel.left()).clamp(SIDEBAR_MIN_WIDTH, widest);
        }
        if response.has_focus() {
            let step = ui.input(|input| {
                f32::from(u8::from(input.key_pressed(Key::ArrowRight)))
                    - f32::from(u8::from(input.key_pressed(Key::ArrowLeft)))
            });
            if step != 0.0 {
                self.sidebar_width = (panel.width() + step * 16.0).clamp(SIDEBAR_MIN_WIDTH, widest);
                save = true;
            }
        }
        if save {
            actions.push(ShellAction::SetSidebarWidth(self.sidebar_width.round() as u16));
        }
    }

    fn toasts(
        &mut self,
        ctx: &egui::Context,
        tokens: &ThemeTokens,
        actions: &mut Vec<ShellAction>,
    ) {
        let stack = egui::Id::unique(crate::windows::settings::TOAST_STACK_ID);
        let now = std::time::Instant::now();
        if self.vm.toasts.iter().any(|toast| toast.is_expired(now)) {
            self.vm.toasts.retain(|toast| !toast.is_expired(now));
        }
        if let Some(until) = self.vm.toasts.iter().filter_map(|toast| toast.expires_at).min() {
            let wait = until.saturating_duration_since(now);
            if wait.is_zero() {
                ctx.request_repaint();
            } else {
                ctx.request_repaint_after(wait);
            }
        }
        if self.vm.toasts.is_empty() {
            ctx.data_mut(|data| data.remove::<Rect>(stack));
            return;
        }
        crate::widgets::fonts::ensure_system_fallback_for_texts(
            ctx,
            self.vm.toasts.iter().map(|toast| toast.message.as_str()),
        );
        let grow = motion::appear(ctx, egui::Id::unique("ytm-toasts-in"), motion::POP);
        let shown = egui::Area::new(egui::Id::unique("ytm-toasts"))
            // Above modals, so a toast stays readable and can be dismissed.
            .order(egui::Order::Tooltip)
            .anchor(Align2::RIGHT_BOTTOM, [-16.0, -(self.player_bar_slot.height() + 14.0)])
            .show(ctx, |ui| {
                ui.set_max_width(360.0);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 6.0;
                    for (index, toast) in self.vm.toasts.iter().enumerate() {
                        let (accent, color_label) = match toast.kind {
                            crate::view_model::ToastKind::Info => {
                                (components::info_color(tokens), "Info")
                            }
                            crate::view_model::ToastKind::Success => {
                                (tokens.success.to_color32(), "Success")
                            }
                            crate::view_model::ToastKind::Warning => {
                                (tokens.warning.to_color32(), "Warning")
                            }
                            crate::view_model::ToastKind::Error => {
                                (tokens.danger.to_color32(), "Error")
                            }
                        };
                        let fill = tokens.surface.to_color32();
                        egui::Frame::new()
                            .fill(fill)
                            .stroke(crate::widgets::paint::edge(tokens))
                            .corner_radius(CornerRadius::same(RADIUS_PANEL))
                            .shadow(ui.visuals().popup_shadow)
                            .inner_margin(egui::Margin::symmetric(10, 8))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    let (mark, _) = ui
                                        .allocate_exact_size(Vec2::new(18.0, 22.0), Sense::hover());
                                    toast_mark(ui.painter(), mark.center(), toast.kind, accent);
                                    let _text = ui.add(
                                        egui::Label::new(
                                            RichText::new(display_text(&toast.message).as_ref())
                                                .size(14.0)
                                                .color(tokens.text.to_color32()),
                                        )
                                        .wrap(),
                                    );
                                    // For the end-to-end run, which reads what is shown.
                                    crate::probe_record!(
                                        ui.ctx(),
                                        "main",
                                        &format!("toast.{color_label}.{}", toast.message),
                                        _text.rect,
                                        false
                                    );
                                    if let Some(action) = toast.action {
                                        let undo = crate::widgets::controls::button(
                                            ui,
                                            tokens,
                                            action.label(),
                                            None,
                                            crate::widgets::controls::ButtonKind::Ghost,
                                            false,
                                            true,
                                            0.0,
                                        );
                                        crate::probe_record!(
                                            ui.ctx(),
                                            "main",
                                            "toast.undo",
                                            undo.rect(),
                                            undo.has_focus()
                                        );
                                        if undo.clicked() {
                                            actions.push(ShellAction::DismissToast(index));
                                            actions.push(ShellAction::Ui(match action {
                                                crate::view_model::ToastAction::UndoClearQueue => {
                                                    UiAction::UndoClearQueue
                                                }
                                                crate::view_model::ToastAction::UndoNotInterested => {
                                                    UiAction::UndoNotInterested
                                                }
                                            }));
                                        }
                                    }
                                    let close = components::icon_button(
                                        ui,
                                        tokens,
                                        Icon::Close,
                                        &format!("Dismiss {color_label} notification"),
                                        Vec2::new(22.0, 22.0),
                                        true,
                                    );
                                    if close.clicked() {
                                        actions.push(ShellAction::DismissToast(index));
                                    }
                                });
                            });
                    }
                });
            });
        // The settings panel is laid out from this, so redraw once it changes.
        motion::pop(ctx, shown.response.layer_id, shown.response.rect.right_bottom(), grow);
        let rect = shown.response.rect;
        if ctx.data(|data| data.get_temp::<Rect>(stack)) != Some(rect) {
            ctx.data_mut(|data| data.insert_temp(stack, rect));
            ctx.request_repaint();
        }
    }
}

/// A distinct shape per toast kind, so severity never depends on colour alone.
fn toast_mark(
    painter: &egui::Painter,
    center: Pos2,
    kind: crate::view_model::ToastKind,
    color: Color32,
) {
    use crate::view_model::ToastKind;
    let rect = Rect::from_center_size(center, Vec2::splat(16.0));
    match kind {
        ToastKind::Success => components::draw_icon(painter, rect, Icon::Check, color),
        ToastKind::Warning => components::draw_icon(painter, rect, Icon::Warning, color),
        ToastKind::Info | ToastKind::Error => {
            painter.circle_stroke(center, 7.0, Stroke::new(1.5, color));
            // "i" for information, "!" for an error.
            let flip = if kind == ToastKind::Info { -1.0 } else { 1.0 };
            painter.line_segment(
                [center + Vec2::new(0.0, -3.8 * flip), center + Vec2::new(0.0, 0.8 * flip)],
                Stroke::new(1.8, color),
            );
            painter.circle_filled(center + Vec2::new(0.0, 3.6 * flip), 1.1, color);
        }
    }
}

/// What the account adds to the bar.
#[derive(Debug, Clone, Copy)]
enum BarAccount {
    SignedIn { premium: Option<f32>, name: f32 },
    SignedOut { button: f32 },
}

/// Which page tabs show their label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TabLabels {
    All,
    /// Only the open page's.
    Open,
    None,
}

/// What the bar shows at one width. Horizontal numbers are from the row's left.
#[derive(Debug, Clone, Copy)]
struct BarPlan {
    /// Width taken by Home; it is never given up.
    home: f32,
    back: bool,
    forward: bool,
    tabs: usize,
    labels: TabLabels,
    gear: bool,
    premium: bool,
    name: bool,
    sign_in_text: bool,
    field_left: f32,
    field_width: f32,
}

impl BarPlan {
    /// The group on the left.
    fn left(&self, labelled: &[f32; 4]) -> f32 {
        let history = [self.back, self.forward].into_iter().filter(|on| *on).count();
        let mut total = self.home + history as f32 * (CONTROL + WITHIN);
        for (index, width) in labelled.iter().take(self.tabs).enumerate() {
            total += if index == 0 { 0.0 } else { TAB_GAP };
            total += if self.labels == TabLabels::All { *width } else { CONTROL };
        }
        if self.labels == TabLabels::Open {
            // Room for the widest, so the field does not move between pages.
            let widest = labelled.iter().copied().fold(CONTROL, f32::max);
            total += widest - CONTROL;
        }
        total
    }

    /// The group on the right.
    fn right(&self, account: BarAccount) -> f32 {
        let mut total = match account {
            BarAccount::SignedIn { premium, name } => {
                let badge = match (premium, self.premium) {
                    (Some(width), true) => width + WITHIN,
                    _ => 0.0,
                };
                CONTROL + badge + if self.name { name + WITHIN } else { 0.0 }
            }
            BarAccount::SignedOut { button } => {
                if self.sign_in_text {
                    button
                } else {
                    CONTROL
                }
            }
        };
        if self.gear {
            total += CONTROL + BETWEEN;
        }
        total
    }

    /// The widest field that can be centred, and the room between the groups.
    fn room_for_field(
        &self,
        room: f32,
        middle: f32,
        labelled: &[f32; 4],
        account: BarAccount,
    ) -> (f32, f32) {
        let start = self.left(labelled) + spacing(room);
        let end = room - self.right(account) - spacing(room);
        (2.0 * (middle - start).min(end - middle), end - start)
    }
}

/// One thing a narrower bar gives up.
type Step = fn(&mut BarPlan);

/// Space kept around the search field.
fn spacing(room: f32) -> f32 {
    if room < 400.0 { WITHIN } else { BETWEEN }
}

/// Lays out the bar in `room` points, whose window centre is at `middle`.
///
/// The search field is always there. As the window narrows the tab labels go
/// first, then the account name, so that the field stays centred and at least
/// [`SEARCH_MIN`] wide. Then it moves off centre, the bold white Premium word
/// is hidden if it still cannot fit, and only then do buttons leave. Home and the
/// avatar (or sign in) always stay.
fn bar_plan(
    room: f32,
    middle: f32,
    home: f32,
    labelled: &[f32; 4],
    account: BarAccount,
) -> BarPlan {
    let mut plan = BarPlan {
        home,
        back: true,
        forward: true,
        tabs: 4,
        labels: TabLabels::All,
        gear: true,
        premium: true,
        name: true,
        sign_in_text: true,
        field_left: 0.0,
        field_width: 0.0,
    };
    // Labels go early: they would leave only a stub of a field.
    let centred: [(f32, Step); 4] = [
        (SEARCH_LABELLED, |plan| plan.labels = TabLabels::Open),
        (SEARCH_ACTIVE, |plan| plan.labels = TabLabels::None),
        (SEARCH_MIN, |plan| plan.name = false),
        (SEARCH_MIN, |plan| plan.sign_in_text = false),
    ];
    for (wanted, step) in centred {
        if plan.room_for_field(room, middle, labelled, account).0 >= wanted {
            break;
        }
        step(&mut plan);
    }
    let squeezed: [Step; 8] = [
        |plan| plan.premium = false,
        |plan| plan.forward = false,
        |plan| plan.tabs = 3,
        |plan| plan.tabs = 2,
        |plan| plan.tabs = 1,
        |plan| plan.tabs = 0,
        |plan| plan.back = false,
        |plan| plan.gear = false,
    ];
    for step in squeezed {
        if plan.room_for_field(room, middle, labelled, account).1 >= SEARCH_MIN {
            break;
        }
        step(&mut plan);
    }
    let (centre_width, gap) = plan.room_for_field(room, middle, labelled, account);
    let widest = (middle * 2.0 * 0.4).clamp(SEARCH_MIN, SEARCH_MAX);
    plan.field_width = if centre_width >= SEARCH_MIN {
        centre_width.min(widest)
    } else {
        gap.clamp(0.0, SEARCH_MIN)
    };
    let start = plan.left(labelled) + spacing(room);
    let end = (room - plan.right(account) - spacing(room) - plan.field_width).max(start);
    plan.field_left = (middle - plan.field_width * 0.5).clamp(start, end);
    plan
}

/// One control of the top bar.
struct BarEntry<'a> {
    id: egui::Id,
    label: &'a str,
    icon: NavIcon,
    /// Shows the label beside the icon.
    text: bool,
    /// `Some` for a page entry: whether its page is open.
    active: Option<bool>,
    enabled: bool,
    /// Looks hovered (screenshots).
    hovered: bool,
    /// The white boxes as drawn this frame.
    boxes: [BoxShape; 2],
    /// Where the tooltip goes, if not below the entry.
    tip_beside: Option<Rect>,
}

/// One white box: where it is and how solid.
#[derive(Clone, Copy)]
struct BoxShape {
    rect: Rect,
    alpha: f32,
}

impl BoxShape {
    const NONE: Self = Self { rect: Rect::NOTHING, alpha: 0.0 };
}

/// Home and the page tabs each have a box of their own, because Back and Forward
/// lie between them and a box may never pass over those. Going from one group to
/// the other, one box fades and shrinks away while the other comes in; among the
/// page tabs, which are neighbours, the box slides.
struct TabBoxes {
    /// Where Home's box is, or was while it fades.
    home: Rect,
    /// The tab the page tabs' box is on, or was on while it fades.
    tab: usize,
    /// How solid the page tabs' box was last frame.
    tabs_alpha: f32,
}

impl TabBoxes {
    /// Home's box and the page tabs' box for this frame. `home` is Home's place
    /// while its page is open; `open` is the open one of the tabs in `rects`.
    fn update(
        &mut self,
        ctx: &egui::Context,
        home: Option<Rect>,
        open: Option<usize>,
        rects: &[Rect],
    ) -> [BoxShape; 2] {
        let id = |part: &str| egui::Id::unique(("ytm-tab-box", part));
        let alpha = |part: &str, on: bool| {
            motion::glide(ctx, id(part), f32::from(u8::from(on)), motion::POP).clamp(0.0, 1.0)
        };
        // Shrinks a little as it fades.
        let scaled = |rect: Rect, alpha: f32| BoxShape {
            rect: Rect::from_center_size(rect.center(), rect.size() * (0.9 + 0.1 * alpha)),
            alpha,
        };
        let home_alpha = alpha("home", home.is_some());
        if let Some(home) = home {
            self.home = home;
        }
        let home_box =
            if home_alpha > 0.0 { scaled(self.home, home_alpha) } else { BoxShape::NONE };

        let open = open.filter(|index| *index < rects.len());
        let tabs_alpha = alpha("tabs", open.is_some());
        self.tab = open.unwrap_or(self.tab);
        let (Some(first), Some(target)) = (rects.first(), rects.get(self.tab)) else {
            self.tabs_alpha = 0.0;
            return [home_box, BoxShape::NONE];
        };
        // Measured from the first page tab, so that a moving layout cannot leave
        // the box over Back or Forward.
        let (dx, width) = (target.left() - first.left(), target.width());
        // A box that was gone does not slide in from where it last was, and one
        // on its way out stays on its tab, which may narrow as it closes.
        let snap = self.tabs_alpha == 0.0 || open.is_none();
        self.tabs_alpha = tabs_alpha;
        let glide = |part: &str, value: f32| {
            if snap {
                motion::glide_snap(ctx, id(part), value);
                value
            } else {
                motion::glide(ctx, id(part), value, motion::SLIDE)
            }
        };
        let (dx, width) = (glide("x", dx), glide("w", width));
        let span = rects.last().map_or(0.0, |last| last.right() - first.left());
        let width = width.min(span);
        let left = first.left() + dx.clamp(0.0, span - width);
        let rect = Rect::from_min_size(Pos2::new(left, target.top()), Vec2::new(width, CONTROL));
        let tabs_box = if tabs_alpha > 0.0 { scaled(rect, tabs_alpha) } else { BoxShape::NONE };
        [home_box, tabs_box]
    }
}

impl Default for TabBoxes {
    fn default() -> Self {
        Self { home: Rect::NOTHING, tab: 0, tabs_alpha: 0.0 }
    }
}

/// `rect` cut at the edges of the box over it, with each piece's box alpha.
fn box_pieces(rect: Rect, boxes: &[BoxShape; 2]) -> Vec<(Rect, f32)> {
    // Only one box can reach a control: the groups are a button or more apart.
    let Some(shape) = boxes.iter().find(|b| b.alpha > 0.0 && b.rect.intersects(rect)) else {
        return vec![(rect, 0.0)];
    };
    let left = shape.rect.left().clamp(rect.left(), rect.right());
    let right = shape.rect.right().clamp(rect.left(), rect.right());
    [(rect.left(), left, 0.0), (left, right, shape.alpha), (right, rect.right(), 0.0)]
        .into_iter()
        .filter(|(from, to, _)| to > from)
        .map(|(from, to, alpha)| (Rect::from_x_y_ranges(from..=to, rect.y_range()), alpha))
        .collect()
}

/// `ink` if it reads on a box this solid, else whichever of white and the dark
/// ink reads best on it.
fn ink_on_box(tokens: &ThemeTokens, ink: Color32, alpha: f32) -> Color32 {
    use crate::widgets::style::{blend, contrast_ratio};
    let under = blend(tokens.fill_start.to_color32(), tokens.surface.to_color32(), alpha);
    if contrast_ratio(ink, under) >= 4.5 {
        return ink;
    }
    [tokens.on_accent().to_color32(), Color32::WHITE, Color32::BLACK]
        .into_iter()
        .find(|ink| contrast_ratio(*ink, under) >= 4.5)
        .unwrap_or(Color32::BLACK)
}

/// A top-bar entry. Hover only brightens it; the open page has a white box
/// with slightly rounded corners.
fn bar_entry(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    rect: Rect,
    entry: &BarEntry<'_>,
) -> egui::Response {
    let sense = if entry.enabled { Sense::click() } else { Sense::hover() };
    let response = ui.interact(rect, entry.id, sense);
    let (label, enabled, active) = (entry.label, entry.enabled, entry.active);
    response.widget_info(|| match active {
        Some(active) => WidgetInfo::selected(Role::Button, enabled, active, label),
        None => WidgetInfo::labeled(Role::Button, enabled, label),
    });
    let hovered = enabled && (entry.hovered || response.hovered());
    if response.hovered() && enabled {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let active = active == Some(true);
    let radius = paint::RADIUS_FIELD;
    let corner = CornerRadius::same(radius);
    let surface = tokens.surface.to_color32();
    if active && tokens.high_contrast {
        ui.painter().rect(
            rect,
            corner,
            tokens.selection.to_color32(),
            Stroke::new(1.5, tokens.text.to_color32()),
            StrokeKind::Inside,
        );
    }
    let muted = components::muted_on(tokens, surface);
    let ink = if !enabled {
        muted.gamma_multiply(0.5)
    } else if hovered {
        Color32::WHITE
    } else if active {
        tokens.text.to_color32()
    } else {
        muted
    };
    let (icon_at, label_at) = if label == "Home" { (20.0, 38.0) } else { (15.0, 27.0) };
    let x = if entry.text { rect.left() + icon_at } else { rect.center().x };
    let icon_rect = Rect::from_center_size(Pos2::new(x, rect.center().y), Vec2::splat(16.0));
    // The entry in the pieces a box edge cuts it into, each in the ink that
    // reads on what is behind that piece.
    for (piece, alpha) in box_pieces(rect, &entry.boxes) {
        let ink = if alpha > 0.0 { ink_on_box(tokens, ink, alpha) } else { ink };
        let painter = ui.painter().with_clip_rect(piece.intersect(ui.clip_rect()));
        if icon_rect.intersects(piece) {
            crate::widgets::icons::paint_icon(&painter, icon_rect, entry.icon, ink);
        }
        if entry.text && piece.right() > rect.left() + label_at {
            painter.text(
                Pos2::new(rect.left() + label_at, rect.center().y),
                Align2::LEFT_CENTER,
                label,
                FontId::proportional(15.0),
                ink,
            );
        }
    }
    if response.has_focus() {
        paint_focus_ring_radius(ui.painter(), rect.shrink(2.0), radius - 1, tokens);
    }
    if entry.text {
        return response;
    }
    let Some(beside) = entry.tip_beside else { return response.hover_tip(label) };
    // To the right of `beside`, clear of the words under and next to the button.
    let mut tip = egui::Tooltip::for_enabled(&response);
    tip.popup = tip.popup.anchor(beside).align(egui::RectAlign::RIGHT);
    tip.show(|ui| {
        ui.label(label);
    });
    response
}

/// The outlined sign-in pill; only its icon when the window is narrow.
fn sign_in_entry(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    rect: Rect,
    id: egui::Id,
    label: &str,
    text: bool,
) -> egui::Response {
    let response = ui.interact(rect, id, Sense::click());
    response.widget_info(|| WidgetInfo::labeled(Role::Button, true, label));
    let fill = if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        tokens.surface_raised.to_color32()
    } else {
        Color32::TRANSPARENT
    };
    let fill = if fill == Color32::TRANSPARENT { tokens.surface_alt.to_color32() } else { fill };
    paint::control(ui.painter(), rect, CONTROL * 0.5, fill, tokens);
    let ink = tokens.text.to_color32();
    let x = if text { rect.left() + 21.0 } else { rect.center().x };
    components::draw_icon(
        ui.painter(),
        Rect::from_center_size(Pos2::new(x, rect.center().y), Vec2::splat(18.0)),
        Icon::SignIn,
        ink,
    );
    if text {
        ui.painter().text(
            Pos2::new(rect.left() + 38.0, rect.center().y),
            Align2::LEFT_CENTER,
            label,
            FontId::proportional(15.0),
            ink,
        );
    }
    if response.has_focus() {
        paint_focus_ring_radius(ui.painter(), rect.shrink(2.0), (CONTROL * 0.5) as u8 - 1, tokens);
    }
    response
}

fn route_matches(current: &Route, item: &Route) -> bool {
    matches!(
        (current, item),
        (Route::Home, Route::Home)
            | (Route::Explore | Route::ExploreDetail { .. }, Route::Explore)
            | (Route::Search { .. }, Route::Search { .. })
            | (Route::Library { .. }, Route::Library { .. })
            | (Route::History, Route::History)
            | (Route::Queue, Route::Queue)
    )
}

/// Routes shown by one of the top bar's page tabs.
fn is_top_tab_route(route: &Route) -> bool {
    matches!(
        route,
        Route::Explore
            | Route::ExploreDetail { .. }
            | Route::Library { .. }
            | Route::History
            | Route::Queue
    )
}

/// Resize handles of the borderless window.
pub fn resize_edges(ui: &mut Ui) {
    let screen = ui.ctx().content_rect();
    let edge = 6.0;
    let corner = 12.0;
    let edges: [(Rect, egui::ResizeDirection, egui::CursorIcon); 8] = [
        (
            Rect::from_min_max(screen.min, Pos2::new(screen.right(), screen.top() + edge)),
            egui::ResizeDirection::North,
            egui::CursorIcon::ResizeNorth,
        ),
        (
            Rect::from_min_max(Pos2::new(screen.left(), screen.bottom() - edge), screen.max),
            egui::ResizeDirection::South,
            egui::CursorIcon::ResizeSouth,
        ),
        (
            Rect::from_min_max(screen.min, Pos2::new(screen.left() + edge, screen.bottom())),
            egui::ResizeDirection::West,
            egui::CursorIcon::ResizeWest,
        ),
        (
            Rect::from_min_max(Pos2::new(screen.right() - edge, screen.top()), screen.max),
            egui::ResizeDirection::East,
            egui::CursorIcon::ResizeEast,
        ),
        (
            Rect::from_min_max(
                screen.min,
                Pos2::new(screen.left() + corner, screen.top() + corner),
            ),
            egui::ResizeDirection::NorthWest,
            egui::CursorIcon::ResizeNorthWest,
        ),
        (
            Rect::from_min_max(
                Pos2::new(screen.right() - corner, screen.top()),
                Pos2::new(screen.right(), screen.top() + corner),
            ),
            egui::ResizeDirection::NorthEast,
            egui::CursorIcon::ResizeNorthEast,
        ),
        (
            Rect::from_min_max(
                Pos2::new(screen.left(), screen.bottom() - corner),
                Pos2::new(screen.left() + corner, screen.bottom()),
            ),
            egui::ResizeDirection::SouthWest,
            egui::CursorIcon::ResizeSouthWest,
        ),
        (
            Rect::from_min_max(
                Pos2::new(screen.right() - corner, screen.bottom() - corner),
                screen.max,
            ),
            egui::ResizeDirection::SouthEast,
            egui::CursorIcon::ResizeSouthEast,
        ),
    ];
    for (i, (rect, direction, cursor)) in edges.into_iter().enumerate() {
        let response = ui.interact(rect, egui::Id::unique(("ytm-resize", i)), Sense::drag());
        if response.hovered() || response.dragged() {
            ui.ctx().set_cursor_icon(cursor);
        }
        if response.drag_started() {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::BeginResize(direction));
        }
    }
}

// ---------------------------------------------------------------------------
// Fallback slots (replaced by the pages / widgets engineers through the traits)
// ---------------------------------------------------------------------------

/// Offline demo page renderer used in development builds until `src/pages/**` is wired in.
#[cfg(debug_assertions)]
struct DemoPages;

#[cfg(debug_assertions)]
impl PageSlot for DemoPages {
    fn show(&mut self, ui: &mut Ui, vm: &ViewModel, tokens: &ThemeTokens) -> Vec<UiAction> {
        let mut actions = Vec::new();
        egui::ScrollArea::vertical().id_salt("demo-pages").auto_shrink([false, false]).show(
            ui,
            |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(vm.route.title())
                            .family(crate::widgets::fonts::face(
                                ui.ctx(),
                                crate::widgets::fonts::Weight::Bold,
                            ))
                            .size(26.0)
                            .color(tokens.text.to_color32()),
                    );
                    ui.add_space(8.0);
                    components::badge(ui, tokens, "Demo", tokens.accent.to_color32());
                    if vm.route == Route::Home {
                        ui.add_space(4.0);
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("Refresh")
                                        .size(13.5)
                                        .color(tokens.text.to_color32()),
                                )
                                .fill(tokens.surface_alt.to_color32())
                                .corner_radius(CornerRadius::same(4)),
                            )
                            .clicked()
                        {
                            actions.push(UiAction::Refresh);
                        }
                    }
                });
                ui.label(
                    RichText::new("Sample data and artwork — no network needed")
                        .size(13.5)
                        .color(components::muted_on(tokens, tokens.background.to_color32())),
                );
                ui.add_space(10.0);
                match &vm.content {
                    ContentState::Home(LoadState::Ready(home)) => {
                        render_home(ui, tokens, home, &mut actions);
                    }
                    ContentState::Home(LoadState::Loading) => {
                        render_skeleton(ui, tokens);
                    }
                    ContentState::Home(LoadState::Failed(error)) => {
                        render_page_error(ui, tokens, error, &mut actions);
                    }
                    ContentState::Home(LoadState::Idle) => {
                        ui.label("Nothing loaded yet.");
                    }
                    ContentState::Settings => {
                        ui.label("Settings opens in its own window (OpenSettings).");
                    }
                    ContentState::SignIn => {
                        ui.label("Sign-in isn't available in this build.");
                    }
                    _ => {
                        ui.label(
                            RichText::new("This page is available in the full app.").color(
                                components::muted_on(tokens, tokens.background.to_color32()),
                            ),
                        );
                    }
                }
                ui.add_space(18.0);
            },
        );
        actions
    }
}

/// Release builds have no demo pages; until the app installs its real page slot
/// this shows a neutral empty state with no demo badge or preview data.
#[cfg(not(debug_assertions))]
struct ReleasePages;

#[cfg(not(debug_assertions))]
impl PageSlot for ReleasePages {
    fn show(&mut self, ui: &mut Ui, vm: &ViewModel, tokens: &ThemeTokens) -> Vec<UiAction> {
        let _ = vm;
        crate::pages::common::empty_state(
            ui,
            tokens,
            crate::widgets::icons::Icon::Info,
            "Nothing to show here",
            "Open a page from the sidebar.",
            None,
        )
    }
}

#[cfg(debug_assertions)]
fn render_page_error(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    error: &ApiError,
    actions: &mut Vec<UiAction>,
) {
    let _ = error;
    let bg = tokens.background.to_color32();
    ui.horizontal(|ui| {
        components::draw_icon(
            ui.painter(),
            Rect::from_min_size(ui.cursor().min, Vec2::splat(16.0)),
            Icon::Warning,
            components::danger_on(tokens, bg),
        );
        ui.add_space(20.0);
        ui.add(
            egui::Label::new(
                RichText::new("Could not load this page. Try again.")
                    .size(14.5)
                    .color(components::danger_on(tokens, bg)),
            )
            .wrap(),
        );
    });
    ui.add_space(6.0);
    if components::button(ui, tokens, "Retry", components::ButtonKind::Secondary, true).clicked() {
        actions.push(UiAction::Refresh);
    }
}

#[cfg(debug_assertions)]
fn render_skeleton(ui: &mut Ui, tokens: &ThemeTokens) {
    for shelf in 0..3 {
        let (title_rect, _) = ui.allocate_exact_size(Vec2::new(160.0, 18.0), Sense::hover());
        ui.painter().rect_filled(
            title_rect,
            CornerRadius::same(4),
            tokens.surface_alt.to_color32(),
        );
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            for _ in 0..5 {
                let (card, _) = ui.allocate_exact_size(Vec2::new(100.0, 140.0), Sense::hover());
                ui.painter().rect_filled(card, CornerRadius::same(8), tokens.surface.to_color32());
                ui.add_space(8.0);
            }
        });
        ui.add_space(14.0);
        let _ = shelf;
    }
}

#[cfg(debug_assertions)]
fn render_home(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    home: &ytm_api::HomePage,
    actions: &mut Vec<UiAction>,
) {
    for shelf in &home.shelves {
        ui.add_space(4.0);
        ui.label(
            RichText::new(&shelf.title)
                .family(crate::widgets::fonts::face(ui.ctx(), crate::widgets::fonts::Weight::Bold))
                .size(19.0)
                .color(tokens.text.to_color32()),
        );
        if let Some(subtitle) = &shelf.subtitle {
            ui.label(
                RichText::new(subtitle)
                    .size(13.0)
                    .color(components::muted_on(tokens, tokens.background.to_color32())),
            );
        }
        ui.add_space(2.0);
        egui::ScrollArea::horizontal().id_salt(&shelf.title).auto_shrink([false, true]).show(
            ui,
            |ui| {
                ui.horizontal(|ui| {
                    for item in &shelf.items {
                        let response = egui::Frame::new()
                            .fill(tokens.surface.to_color32())
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(egui::Margin::same(6))
                            .show(ui, |ui| {
                                ui.vertical(|ui| {
                                    let art_response =
                                        paint_artwork(ui, item.artwork.as_ref(), 100.0, tokens);
                                    art_response.widget_info(|| {
                                        egui::WidgetInfo::labeled(
                                            egui::Role::Button,
                                            true,
                                            format!("{} — {}", item.title, item.subtitle),
                                        )
                                    });
                                    if art_response.clicked() {
                                        actions.extend(crate::widgets::card::item_action(item));
                                    }
                                    ui.add_space(2.0);
                                    ui.add_sized(
                                        [100.0, 18.0],
                                        egui::Label::new(
                                            RichText::new(&item.title)
                                                .size(13.5)
                                                .color(tokens.text.to_color32()),
                                        )
                                        .truncate(),
                                    );
                                    ui.add_sized(
                                        [100.0, 16.0],
                                        egui::Label::new(
                                            RichText::new(&item.subtitle).size(13.0).color(
                                                components::muted_on(
                                                    tokens,
                                                    tokens.surface.to_color32(),
                                                ),
                                            ),
                                        )
                                        .truncate(),
                                    );
                                });
                            });
                        let _ = response;
                    }
                });
            },
        );
        ui.add_space(4.0);
    }
}

#[cfg(debug_assertions)]
fn paint_artwork(
    ui: &mut Ui,
    artwork: Option<&Artwork>,
    size: f32,
    tokens: &ThemeTokens,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
    let painter = ui.painter_at(rect);
    match artwork {
        Some(Artwork { source: ArtworkSource::Generated { seed }, .. }) => {
            let base = seed_color(*seed);
            let accent = seed_color(
                seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407),
            );
            painter.rect_filled(rect, CornerRadius::same(7), base);
            let inner = rect.shrink(size * 0.13);
            painter.rect_filled(
                inner,
                CornerRadius::same(6),
                components::blend(base, accent, 0.55),
            );
            let center = inner.center() + Vec2::new(size * 0.10, -size * 0.10);
            painter.circle_filled(center, size * 0.21, accent);
            let band = Rect::from_min_size(
                Pos2::new(rect.left() + size * 0.10, rect.bottom() - size * 0.23),
                Vec2::new(size * 0.80, size * 0.11),
            );
            let alpha = 36;
            painter.rect_filled(
                band,
                CornerRadius::same(4),
                Color32::from_rgba_unmultiplied(255, 255, 255, alpha),
            );
        }
        Some(Artwork { source: ArtworkSource::Url { .. }, .. }) => {
            painter.rect_filled(rect, CornerRadius::same(7), tokens.surface_alt.to_color32());
            painter.text(
                rect.center(),
                Align2::CENTER_CENTER,
                "art",
                FontId::proportional(13.5),
                components::muted_on(tokens, tokens.surface_alt.to_color32()),
            );
        }
        None => {
            painter.rect_filled(rect, CornerRadius::same(7), tokens.surface_alt.to_color32());
            painter.circle_filled(rect.center(), size * 0.18, tokens.border.to_color32());
        }
    }
    response
}

fn seed_color(seed: u64) -> Color32 {
    let hue = (seed % 360) as f32;
    let lightness = 0.36;
    let chroma: f32 = (1.0 - (2.0 * lightness - 1.0f32).abs()) * 0.55;
    let h = hue / 60.0;
    let x = chroma * (1.0 - (h % 2.0 - 1.0).abs());
    let (r, g, b) = match h as i32 {
        0 => (chroma, x, 0.0),
        1 => (x, chroma, 0.0),
        2 => (0.0, chroma, x),
        3 => (0.0, x, chroma),
        4 => (x, 0.0, chroma),
        _ => (chroma, 0.0, x),
    };
    let m = lightness - chroma / 2.0;
    let channel = |v: f32| ((v + m).clamp(0.0, 1.0) * 255.0).round() as u8;
    Color32::from_rgb(channel(r), channel(g), channel(b))
}

/// Fallback player bar. **SLOT:** the widgets engineer provides `widgets::player_bar`
/// through [`PlayerBarSlot`]; this implementation keeps the shell usable until then.
pub(crate) struct FallbackPlayerBar;

impl PlayerBarSlot for FallbackPlayerBar {
    fn show(&mut self, ui: &mut Ui, vm: &ViewModel, tokens: &ThemeTokens) -> Vec<UiAction> {
        let mut actions = Vec::new();
        let state = &vm.player.state;
        let available = ui.available_width();
        ui.horizontal_centered(|ui| {
            let (art_rect, _) = ui.allocate_exact_size(Vec2::splat(48.0), Sense::hover());
            match &state.track {
                Some(track) => {
                    let seed = track
                        .id
                        .bytes()
                        .fold(0u64, |acc, b| acc.wrapping_mul(131).wrapping_add(u64::from(b)));
                    let base = seed_color(seed);
                    let accent = seed_color(seed.wrapping_add(97));
                    ui.painter().rect_filled(art_rect, CornerRadius::same(6), base);
                    ui.painter().circle_filled(art_rect.center(), 12.0, accent);
                    let _ = track;
                }
                None => {
                    ui.painter().rect_filled(
                        art_rect,
                        CornerRadius::same(6),
                        tokens.surface_alt.to_color32(),
                    );
                    ui.painter().circle_filled(art_rect.center(), 10.0, tokens.border.to_color32());
                }
            }
            ui.add_space(6.0);
            let info_width = if available < 900.0 { 150.0 } else { 210.0 };
            ui.allocate_ui_with_layout(
                Vec2::new(info_width, 46.0),
                Layout::top_down(Align::LEFT),
                |ui| {
                    ui.add_space(3.0);
                    let title = state
                        .track
                        .as_ref()
                        .map(|t| t.title.as_str())
                        .filter(|t| !t.is_empty())
                        .unwrap_or("Nothing playing");
                    ui.add(
                        egui::Label::new(
                            RichText::new(title)
                                .size(15.0)
                                .family(crate::widgets::fonts::face(
                                    ui.ctx(),
                                    crate::widgets::fonts::Weight::SemiBold,
                                ))
                                .color(tokens.text.to_color32()),
                        )
                        .truncate(),
                    );
                    let subtitle = state
                        .track
                        .as_ref()
                        .map(|t| t.author.clone())
                        .filter(|a| !a.is_empty())
                        .unwrap_or_else(|| availability_text(&vm.player.availability));
                    let color = match &vm.player.availability {
                        PlayerAvailability::Unavailable { .. } => {
                            components::danger_on(tokens, tokens.surface.to_color32())
                        }
                        _ => components::muted_on(tokens, tokens.surface.to_color32()),
                    };
                    ui.add(
                        egui::Label::new(RichText::new(subtitle).size(13.0).color(color))
                            .truncate(),
                    );
                },
            );
            ui.add_space(8.0);
            let unavailable =
                matches!(vm.player.availability, PlayerAvailability::Unavailable { .. });
            let play_icon = match state.track_state {
                ytm_core::VideoState::Playing => Icon::Pause,
                ytm_core::VideoState::Buffering => Icon::Spinner,
                _ => Icon::Play,
            };
            let play_label = match state.track_state {
                ytm_core::VideoState::Playing => "Pause",
                ytm_core::VideoState::Buffering => "Buffering",
                _ => "Play",
            };
            if components::icon_button(
                ui,
                tokens,
                Icon::Prev,
                "Previous",
                Vec2::new(34.0, 34.0),
                !unavailable,
            )
            .clicked()
            {
                actions.push(UiAction::Previous);
            }
            if components::icon_button(
                ui,
                tokens,
                play_icon,
                play_label,
                Vec2::new(38.0, 38.0),
                !unavailable,
            )
            .clicked()
            {
                actions.push(UiAction::PlayPause);
            }
            if components::icon_button(
                ui,
                tokens,
                Icon::Next,
                "Next",
                Vec2::new(34.0, 34.0),
                !unavailable,
            )
            .clicked()
            {
                actions.push(UiAction::Next);
            }
            ui.add_space(6.0);
            let seek_width = if available < 1000.0 { 120.0 } else { 220.0 };
            let duration =
                state.track.as_ref().map(|t| f64::from(t.duration_seconds)).unwrap_or(0.0);
            let mut progress = state.video_progress.clamp(0.0, duration.max(0.0));
            if components::float_slider(
                ui,
                tokens,
                &mut progress,
                0.0,
                duration.max(1.0),
                0.5,
                "Seek",
                seek_width,
                duration > 0.0,
            ) {
                actions.push(UiAction::SeekTo(progress));
            }
            ui.label(
                RichText::new(format!(
                    "{} / {}",
                    components::format_duration(state.video_progress),
                    components::format_duration(duration)
                ))
                .size(13.0)
                .color(components::muted_on(tokens, tokens.surface.to_color32())),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let volume_width = if available < 1000.0 { 64.0 } else { 96.0 };
                if let Some(volume) =
                    components::volume_slider(ui, tokens, state.volume, volume_width)
                {
                    actions.push(UiAction::SetVolume(volume));
                }
                let mute_icon = if state.muted || state.volume == 0 {
                    Icon::Mute
                } else if state.volume <= 50 {
                    Icon::VolumeLow
                } else {
                    Icon::VolumeHigh
                };
                let mute_label = if state.muted { "Unmute" } else { "Mute" };
                if components::icon_button(
                    ui,
                    tokens,
                    mute_icon,
                    mute_label,
                    Vec2::new(30.0, 30.0),
                    true,
                )
                .clicked()
                {
                    actions.push(UiAction::ToggleMute);
                }
                let repeat_icon = match state.queue.as_ref().map(|q| q.repeat_mode) {
                    Some(ytm_core::RepeatMode::One) => Icon::RepeatOne,
                    _ => Icon::Repeat,
                };
                if components::icon_button(
                    ui,
                    tokens,
                    repeat_icon,
                    "Repeat",
                    Vec2::new(30.0, 30.0),
                    true,
                )
                .clicked()
                {
                    actions.push(UiAction::CycleRepeatMode);
                }
                let shuffle_active = state.queue.as_ref().is_some_and(|q| q.shuffle_enabled);
                let shuffle = components::icon_button(
                    ui,
                    tokens,
                    Icon::Shuffle,
                    "Shuffle",
                    Vec2::new(30.0, 30.0),
                    true,
                );
                if shuffle.clicked() {
                    actions.push(UiAction::ToggleShuffle);
                }
                let _ = shuffle_active;
            });
        });
        actions
    }
}

fn availability_text(availability: &PlayerAvailability) -> String {
    match availability {
        PlayerAvailability::Idle => "Playback starts on first play".into(),
        PlayerAvailability::Starting => "Starting playback…".into(),
        PlayerAvailability::Running => "Ready".into(),
        PlayerAvailability::Unavailable { .. } => "Playback unavailable".into(),
    }
}

fn content_is_ready(content: &ContentState) -> bool {
    match content {
        ContentState::Home(load) => load.is_ready(),
        ContentState::History(load) => load.is_ready(),
        ContentState::Queue(load) => load.is_ready(),
        ContentState::Explore(load) => load.is_ready(),
        ContentState::Search { load, .. } => load.is_ready(),
        ContentState::Artist { load, .. } => load.is_ready(),
        ContentState::Album { load, .. } => load.is_ready(),
        ContentState::Playlist { load, .. } => load.is_ready(),
        ContentState::Library { load, .. } => load.is_ready(),
        ContentState::Lyrics { link, .. } => link.is_ready(),
        ContentState::Settings | ContentState::SignIn => false,
    }
}

#[cfg(debug_assertions)]
/// Offline demo shell window (used by `ytm-ui-shell` and the screenshot harness).
pub struct DemoShellApp {
    shell: Shell,
}

#[cfg(debug_assertions)]
impl DemoShellApp {
    /// Builds the offline demo shell from `DemoApi`.
    pub fn new(ctx: &egui::Context) -> Self {
        let mut shell = Shell::new(ThemeTokens::dark());
        let api = DemoApi::new();
        let cancel = Cancellation::new();
        let home = block_on(api.home(None, &cancel)).expect("DemoApi home cannot fail");
        let account = block_on(api.account(&cancel)).expect("DemoApi account cannot fail");
        shell.vm.apply_event(UiEvent::Account(account));
        shell.vm.apply_event(UiEvent::PlayerState(Box::default()));
        shell
            .vm
            .apply_event(UiEvent::PageLoaded { route: Route::Home, page: LoadedPage::Home(home) });
        shell.sync_theme(ctx);
        Self { shell }
    }

    /// Access the shell (screenshots/tests).
    pub fn shell(&mut self) -> &mut Shell {
        &mut self.shell
    }
}

#[cfg(debug_assertions)]
impl eframe::App for DemoShellApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        self.shell.vm.theme.background.to_color32().to_normalized_gamma_f32()
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let actions = self.shell.show(ui);
        for action in actions {
            match action {
                ShellAction::Ui(UiAction::MinimizeWindow) => {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                }
                ShellAction::Ui(UiAction::ToggleMaximizeWindow) => {
                    let maximized = ui.input(|i| i.viewport().maximized.unwrap_or(false));
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
                }
                ShellAction::Ui(UiAction::CloseWindow) => {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
                ShellAction::Ui(UiAction::Navigate(route)) => {
                    self.shell.vm.navigate(route);
                }
                ShellAction::Ui(UiAction::Back) => {
                    self.shell.vm.back();
                }
                ShellAction::Ui(UiAction::Forward) => {
                    self.shell.vm.forward();
                }
                ShellAction::DismissToast(index) => self.shell.vm.dismiss_toast(index),
                ShellAction::SetSidebarCollapsed(value) => self.shell.sidebar_collapsed = value,
                ShellAction::SetSidebarWidth(width) => {
                    self.shell.sidebar_width =
                        f32::from(width).clamp(SIDEBAR_MIN_WIDTH, SIDEBAR_MAX_WIDTH);
                }
                ShellAction::SetSidebarView(view) => self.shell.sidebar_view = view,
                ShellAction::Ui(UiAction::DismissSignInConfirmation) => {
                    self.shell.vm.apply_event(UiEvent::ConfirmSignIn(false));
                }
                ShellAction::Ui(UiAction::RetryAccountVerification) => {
                    self.shell.vm.apply_event(UiEvent::AccountStatus {
                        checking: false,
                        unconfirmed: false,
                        context_invalid: false,
                    });
                }
                ShellAction::Ui(_)
                | ShellAction::OpenMiniplayer
                | ShellAction::RestartToUpdate
                | ShellAction::Offline(_) => {}
            }
        }
    }
}

/// Opens the offline demo shell window.
///
/// Returns eframe's error if no window/GL context can be created.
#[cfg(debug_assertions)]
pub fn run_demo_shell() -> eframe::Result {
    if !cfg!(debug_assertions) {
        eprintln!("ytm-ui-shell is a development preview and is disabled in release builds");
        std::process::exit(2);
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([880.0, 560.0])
            .with_title("VYRO — offline demo")
            .with_decorations(false),
        renderer: eframe::Renderer::Glow,
        persist_window: false,
        ..Default::default()
    };
    eframe::run_native(
        "vyro-shell",
        options,
        Box::new(|cc| Ok(Box::new(DemoShellApp::new(&cc.egui_ctx)))),
    )
}

/// Title bar visibility rule (F421): hidden in fullscreen, skipped when the OS
/// draws decorations.
pub fn custom_titlebar_visible(native_decorations: bool, fullscreen: bool) -> bool {
    !native_decorations && !fullscreen
}

/// Asks once for the page of a tab the pointer rests on or focuses.
fn prefetch_on_rest(
    ui: &Ui,
    response: &egui::Response,
    route: &Route,
    open: bool,
    actions: &mut Vec<ShellAction>,
) {
    let hot = response.hovered() || response.has_focus();
    if let Some(route) = crate::widgets::intent::prefetch_on_rest(ui, response, route, open, hot) {
        actions.push(ShellAction::Ui(UiAction::PrefetchRoute { route }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view_model::SidebarState;

    #[test]
    fn a_pointer_resting_on_a_tab_asks_for_its_page_once() {
        let ctx = egui::Context::default();
        let mut app = DemoShellApp::new(&ctx);
        crate::widgets::skeleton::set_still(&ctx, true);
        let frame = |app: &mut DemoShellApp, time: f64, at: Option<egui::Pos2>| {
            let input = egui::RawInput {
                time: Some(time),
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
                events: at.map(egui::Event::PointerMoved).into_iter().collect(),
                ..Default::default()
            };
            let mut actions = Vec::new();
            let mut output = ctx.run_ui(input, |ui| actions = app.shell.show(ui));
            output.textures_delta.clear();
            actions
                .into_iter()
                .filter_map(|action| match action {
                    ShellAction::Ui(UiAction::PrefetchRoute { route }) => Some(route),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let centre = |app: &DemoShellApp, name: &str| {
            app.shell.bar_rects.iter().find(|(label, _)| label == name).expect("tab").1.center()
        };
        frame(&mut app, 0.0, None);
        frame(&mut app, 0.02, None);
        let explore = centre(&app, "Explore");
        assert!(frame(&mut app, 1.0, Some(explore)).is_empty(), "too soon");
        assert!(frame(&mut app, 1.05, None).is_empty(), "still too soon");
        assert_eq!(frame(&mut app, 1.15, None), [Route::Explore]);
        assert!(frame(&mut app, 2.0, None).is_empty(), "once only");
        // The open page is not asked for.
        let home = centre(&app, "Home");
        frame(&mut app, 3.0, Some(home));
        assert!(frame(&mut app, 3.5, None).is_empty());
    }

    #[test]
    fn demo_shell_builds_the_home_view_model_and_renders_once() {
        let ctx = egui::Context::default();
        let mut app = DemoShellApp::new(&ctx);
        // Its covers are never fetched, so their skeletons stay: hold them.
        crate::widgets::skeleton::set_still(&ctx, true);
        assert_eq!(app.shell.vm.route, Route::Home);
        assert!(matches!(app.shell.vm.account, AccountState::SignedIn(_)));
        match &app.shell.vm.content {
            ContentState::Home(LoadState::Ready(home)) => {
                assert!(!home.shelves.is_empty());
                assert!(!home.shelves[0].items.is_empty());
            }
            other => panic!("expected ready home, got {other:?}"),
        }
        let mut last = None;
        for step in 0..4 {
            let input = egui::RawInput { time: Some(step as f64), ..Default::default() };
            let mut output = ctx.run_ui(input, |ui| {
                let actions = app.shell.show(ui);
                assert!(actions.is_empty());
            });
            assert!(!output.shapes.is_empty());
            output.textures_delta.clear();
            last = Some(output);
        }
        // No repaint was requested while idle once startup animations settle.
        let last = last.unwrap();
        let root = last.viewport_output.values().next().expect("root viewport output");
        assert!(
            root.repaint_delay > std::time::Duration::from_secs(60),
            "idle shell requested repaint in {:?}",
            root.repaint_delay
        );
    }

    #[test]
    fn the_search_shortcut_focuses_the_one_field_on_the_search_page() {
        let ctx = egui::Context::default();
        let mut shell = Shell::new(ThemeTokens::dark());
        shell
            .vm
            .navigate(Route::Search { query: String::new(), filter: ytm_api::SearchFilter::All });
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0));
        let mut out = ctx.run_ui(
            egui::RawInput { screen_rect: Some(screen), time: Some(0.0), ..Default::default() },
            |ui| {
                let actions = shell.show(ui);
                assert!(actions.is_empty(), "{actions:?}");
            },
        );
        out.textures_delta.clear();

        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(1.0),
                events: vec![egui::Event::Key {
                    key: egui::Key::F,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::COMMAND,
                }],
                ..Default::default()
            },
            |ui| {
                let actions = shell.show(ui);
                assert!(actions.is_empty(), "{actions:?}");
            },
        );
        out.textures_delta.clear();
        assert_eq!(ctx.memory(|memory| memory.focused()), Some(egui::Id::unique("ytm-search")));
    }

    #[test]
    fn titlebar_visibility_hides_in_fullscreen() {
        assert!(custom_titlebar_visible(false, false));
        assert!(!custom_titlebar_visible(false, true));
        assert!(!custom_titlebar_visible(true, false));
    }

    #[test]
    fn titlebar_visibility_tracks_window_state_fullscreen() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut shell = Shell::new(ThemeTokens::dark());
        shell.vm.apply_event(UiEvent::WindowState(crate::view_model::WindowState {
            maximized: false,
            focused: true,
            fullscreen: true,
            always_on_top: false,
        }));
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 700.0),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            let _ = shell.show(ui);
        });
        let labels: Vec<String> = output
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
        assert!(labels.iter().any(|label| label == "Collapse sidebar"), "{labels:?}");
        for hidden in ["Open miniplayer", "Minimize", "Maximize", "Restore", "Close"] {
            assert!(
                !labels.iter().any(|label| label == hidden),
                "fullscreen still shows {hidden}: {labels:?}"
            );
        }
    }

    #[test]
    fn titlebar_update_button_toggles_without_shifting_window_controls() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut shell = signed_in_shell();
        let controls = |nodes: &[(String, Rect)]| -> Vec<(String, Rect)> {
            let mut found: Vec<(String, Rect)> = nodes
                .iter()
                .filter(|(name, _)| {
                    matches!(
                        name.as_str(),
                        "Open miniplayer" | "Minimize" | "Maximize" | "Restore" | "Close"
                    )
                })
                .cloned()
                .collect();
            found.sort_by(|a, b| a.0.cmp(&b.0));
            found
        };
        let (_, idle_nodes, _) = run_shell(&ctx, &mut shell, 0.0, vec![]);
        let idle_controls = controls(&idle_nodes);
        assert!(!idle_nodes.iter().any(|(name, _)| name == "Restart to install update"));

        shell.update_ready = true;
        let (_, ready_nodes, _) = run_shell(&ctx, &mut shell, 0.1, vec![]);
        let ready_controls = controls(&ready_nodes);
        assert!(
            ready_nodes.iter().any(|(name, _)| name == "Restart to install update"),
            "update-ready button should be shown when an update is downloaded"
        );
        assert_eq!(
            idle_controls, ready_controls,
            "showing the update button must not move the title-bar window controls"
        );

        shell.update_ready = false;
        let (_, back_nodes, _) = run_shell(&ctx, &mut shell, 0.2, vec![]);
        assert_eq!(
            controls(&back_nodes),
            idle_controls,
            "hiding the update button must not shift controls"
        );
    }

    #[test]
    fn titlebar_double_click_toggles_maximize() {
        let ctx = egui::Context::default();
        let mut shell = Shell::new(ThemeTokens::dark());
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 700.0),
            )),
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| {
            let _ = shell.show(ui);
        });
        out.textures_delta.clear();
        let pos = egui::pos2(500.0, 18.0);
        let mut actions = Vec::new();
        for step in 0..4 {
            let events = if step == 0 {
                vec![egui::Event::PointerMoved(pos)]
            } else {
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    },
                ]
            };
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1000.0, 700.0),
                )),
                time: Some(1.0 + step as f64 * 0.05),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                actions.extend(shell.show(ui));
            });
            output.textures_delta.clear();
        }
        // A double click may also navigate Home if the Home button is at x=500
        // only if our point lands on it; choose y=18 (title bar top) left of buttons.
        assert!(
            actions
                .iter()
                .any(|action| matches!(action, ShellAction::Ui(UiAction::ToggleMaximizeWindow))),
            "double click should emit ToggleMaximizeWindow: {actions:?}"
        );
    }

    #[test]
    fn playback_unavailable_keeps_shell_usable_and_offers_try_again() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut shell = Shell::new(ThemeTokens::dark());
        let reason = "Playback stopped unexpectedly several times. Use Try again to restart it.";
        shell.vm.apply_event(UiEvent::PlayerAvailability(PlayerAvailability::Unavailable {
            reason: reason.into(),
        }));
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 700.0));
        let run = |time: f64, events: Vec<egui::Event>, shell: &mut Shell| {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                time: Some(time),
                events,
                ..Default::default()
            };
            let mut actions = Vec::new();
            let mut output = ctx.run_ui(input, |ui| {
                actions = shell.show(ui);
            });
            let nodes: Vec<(String, egui::Rect)> = output
                .platform_output
                .accesskit_update
                .as_ref()
                .map(|update| {
                    update
                        .nodes
                        .iter()
                        .filter_map(|(_, node)| {
                            let label = node.label()?;
                            let bounds = node.bounds()?;
                            let rect = egui::Rect::from_min_max(
                                egui::pos2(bounds.x0 as f32, bounds.y0 as f32),
                                egui::pos2(bounds.x1 as f32, bounds.y1 as f32),
                            );
                            Some((label.to_owned(), rect))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let mut texts = Vec::new();
            fn walk(shape: &egui::Shape, out: &mut Vec<String>) {
                match shape {
                    egui::Shape::Text(text) => out.push(text.galley.text().to_owned()),
                    egui::Shape::Vec(shapes) => {
                        for shape in shapes {
                            walk(shape, out);
                        }
                    }
                    _ => {}
                }
            }
            for clipped in &output.shapes {
                walk(&clipped.shape, &mut texts);
            }
            output.textures_delta.clear();
            (actions, nodes, texts)
        };
        let (_, nodes, texts) = run(0.0, Vec::new(), &mut shell);
        assert!(texts.iter().any(|text| text == "Playback unavailable"), "{texts:?}");
        assert!(texts.iter().any(|text| text == reason), "{texts:?}");
        let labels: Vec<&str> = nodes.iter().map(|(label, _)| label.as_str()).collect();
        assert!(labels.contains(&"Try again"), "{labels:?}");
        // Navigation, Settings and sign-in entry remain available in the shell.
        for expected in ["Home", "Explore", "Settings", "Sign in"] {
            assert!(labels.contains(&expected), "missing {expected:?}: {labels:?}");
        }
        let retry = nodes
            .iter()
            .find(|(label, _)| label == "Try again")
            .map(|(_, rect)| *rect)
            .expect("Try again button");
        let pos = retry.center();
        let click = |pressed: bool| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let _ = run(0.01, vec![egui::Event::PointerMoved(pos), click(true)], &mut shell);
        let (actions, _, _) = run(0.02, vec![click(false)], &mut shell);
        assert!(
            actions.iter().any(|action| matches!(action, ShellAction::Ui(UiAction::RetryStream))),
            "Try again did not emit retry: {actions:?}"
        );
    }

    #[test]
    fn the_top_bar_keeps_one_centre_line_and_nothing_overlaps() {
        for width in [156.0, 240.0, 480.0, 720.0, 860.0, 1000.0, 1280.0, 1900.0, 2560.0] {
            for signed_in in [true, false] {
                let ctx = egui::Context::default();
                let mut shell = library_shell(4);
                if !signed_in {
                    shell.vm.apply_event(UiEvent::Account(AccountState::SignedOut));
                }
                let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(width, 640.0));
                let input = egui::RawInput { screen_rect: Some(screen), ..Default::default() };
                let mut output = ctx.run_ui(input, |ui| {
                    let _ = shell.show(ui);
                });
                output.textures_delta.clear();
                let line = TITLE_BAR_HEIGHT + NAV_BAR_HEIGHT * 0.5;
                let bar = &shell.bar_rects;
                assert!(!bar.is_empty(), "{width}: empty bar");
                for (index, (name, rect)) in bar.iter().enumerate() {
                    assert!((rect.center().y - line).abs() <= 0.5, "{width}: {name} {rect:?}");
                    assert!(screen.contains_rect(*rect), "{width}: {name} {rect:?}");
                    for (other, at) in &bar[index + 1..] {
                        assert!(
                            !rect.shrink(0.5).intersects(at.shrink(0.5)),
                            "{width}: {name} {rect:?} over {other} {at:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_narrowing_bar_keeps_a_centred_field_and_gives_up_labels_first() {
        // Inter at 15 pt, plus the tab padding; the widest account.
        let labelled = [88.0, 84.0, 86.0, 80.0];
        let account = BarAccount::SignedIn { premium: Some(56.0), name: 120.0 };
        let plan = |window: f32| {
            // A narrow window has the strip, so Home is only its icon.
            let home = if window < SIDEBAR_OVERLAY_BELOW { 40.0 } else { 98.0 };
            bar_plan(window - 32.0, window * 0.5 - 16.0, home, &labelled, account)
        };
        let wide = plan(1920.0);
        assert!(wide.labels == TabLabels::All && wide.name && wide.premium);
        assert_eq!(wide.field_width, SEARCH_MAX);
        // At 900 the field sits a little to the right of centre.
        assert!(plan(900.0).field_width >= SEARCH_MIN);
        for window in [2560.0, 1920.0, 1511.0, 1280.0, 1050.0] {
            let plan = plan(window);
            let centre = plan.field_left + plan.field_width * 0.5;
            assert!(plan.field_width >= SEARCH_MIN, "{window}: {}", plan.field_width);
            assert!((centre - (window * 0.5 - 16.0)).abs() < 0.5, "{window}: {centre}");
        }
        let laptop = plan(1280.0);
        assert!(laptop.labels != TabLabels::All && laptop.name, "{laptop:?}");
        // The owner's own width has all four labels beside a 360 pt field.
        let owner = plan(1511.0);
        assert!(owner.labels == TabLabels::All, "{owner:?}");
        assert!(owner.field_width >= SEARCH_LABELLED);
        let small = plan(720.0);
        assert!(!small.name && small.premium && small.gear);
        assert!(small.field_width >= SEARCH_MIN);
        // Only a very narrow bar gives up the Premium word; no "P" pill.
        assert!(!plan(480.0).premium);
    }

    /// Records the opacity and top the page was drawn with.
    struct PageProbe(std::rc::Rc<std::cell::Cell<(f32, f32)>>);

    impl PageSlot for PageProbe {
        fn show(&mut self, ui: &mut Ui, _: &ViewModel, _: &ThemeTokens) -> Vec<UiAction> {
            self.0.set((ui.opacity(), ui.cursor().top()));
            Vec::new()
        }
    }

    #[test]
    fn moving_from_a_top_tab_to_home_is_immediate() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut shell = signed_in_shell();
        let probe = std::rc::Rc::new(std::cell::Cell::new((1.0, 0.0)));
        shell.set_page_slot(Box::new(PageProbe(probe.clone())));
        let run = |ctx: &egui::Context, shell: &mut Shell, time: f64| {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 700.0))),
                time: Some(time),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                let _ = shell.show(ui);
            });
            output.textures_delta.clear();
            output
        };
        let mut time = 0.0;
        let _ = run(&ctx, &mut shell, time);
        time += 0.1;
        for tab in [
            Route::Explore,
            Route::Library { section: LibrarySection::Songs },
            Route::History,
            Route::Queue,
        ] {
            // Home to a top tab still fades and rises as before.
            shell.vm.navigate(tab.clone());
            let _ = run(&ctx, &mut shell, time);
            assert!(probe.get().0 < 1.0, "{tab:?} should still fade in");
            time += 1.0;
            let _ = run(&ctx, &mut shell, time);
            assert_eq!(probe.get().0, 1.0);

            // A top tab back to Home skips the page's fade and rise.
            shell.vm.navigate(Route::Home);
            time += 0.1;
            let _ = run(&ctx, &mut shell, time);
            let (opacity, first_top) = probe.get();
            assert_eq!(opacity, 1.0, "{tab:?} -> Home must not fade in");
            time += 0.1;
            let _ = run(&ctx, &mut shell, time);
            let (opacity, second_top) = probe.get();
            assert_eq!(opacity, 1.0);
            assert!(
                (first_top - second_top).abs() < 0.01,
                "{tab:?}: page rose from {first_top} to {second_top}"
            );
        }
    }

    #[test]
    fn the_account_banner_moves_nothing_and_skips_quick_checks() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut shell = signed_in_shell();
        let probe = std::rc::Rc::new(std::cell::Cell::new((1.0, 0.0)));
        shell.set_page_slot(Box::new(PageProbe(probe.clone())));
        let at = |shell: &mut Shell, time: f64| {
            let (_, _, texts) = run_shell(&ctx, shell, time, Vec::new());
            (texts.iter().any(|t| t == "Checking your account\u{2026}"), probe.get())
        };
        let checking = |on| UiEvent::AccountStatus {
            checking: on,
            unconfirmed: false,
            context_invalid: false,
        };
        at(&mut shell, 0.0);
        let (_, still) = at(&mut shell, 1.0);
        shell.vm.apply_event(checking(true));
        assert_eq!(at(&mut shell, 2.0), (false, still));
        assert_eq!(at(&mut shell, 3.0), (false, still), "still quiet after 1 s");
        at(&mut shell, 4.0);
        assert_eq!(at(&mut shell, 4.1), (true, still), "shown, and nothing moved");
        shell.vm.apply_event(checking(false));
        assert_eq!(at(&mut shell, 5.0), (false, still));
        // Focus lost and gained, and a long pause: no fade, no rise.
        for (time, focused) in [(6.0, false), (60.0, true)] {
            let events = vec![egui::Event::WindowFocused(focused)];
            run_shell(&ctx, &mut shell, time, events);
            assert_eq!(probe.get(), still);
        }
    }

    #[test]
    fn hovering_the_top_bar_does_not_bold_text_or_icons() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut shell = signed_in_shell();
        let frame = |ctx: &egui::Context, shell: &mut Shell, hover: Option<&str>, time: f64| {
            shell.set_topbar_preview(hover, "", false);
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1511.0, 700.0))),
                time: Some(time),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                let _ = shell.show(ui);
            });
            output.textures_delta.clear();
            fn texts(shape: &egui::Shape, out: &mut Vec<(String, egui::FontFamily)>) {
                match shape {
                    egui::Shape::Text(text) => {
                        if let Some(section) = text.galley.job.sections.first() {
                            out.push((
                                text.galley.text().to_owned(),
                                section.format.font_id.family.clone(),
                            ));
                        }
                    }
                    egui::Shape::Vec(shapes) => {
                        for shape in shapes {
                            texts(shape, out);
                        }
                    }
                    _ => {}
                }
            }
            fn count_glyph_shapes(shape: &egui::Shape, inside: Rect, count: &mut usize) {
                match shape {
                    egui::Shape::Vec(shapes) => {
                        for shape in shapes {
                            count_glyph_shapes(shape, inside, count);
                        }
                    }
                    shape => {
                        let at = shape.visual_bounding_rect();
                        if inside.contains_rect(at) && at.width() <= 24.0 && at.height() <= 24.0 {
                            *count += 1;
                        }
                    }
                }
            }
            let mut families = Vec::new();
            let settings = shell
                .bar_rects
                .iter()
                .find(|(name, _)| name == "Settings")
                .map(|(_, rect)| *rect)
                .expect("Settings rect");
            let mut gear_shapes = 0;
            for clipped in &output.shapes {
                texts(&clipped.shape, &mut families);
                count_glyph_shapes(&clipped.shape, settings, &mut gear_shapes);
            }
            (families, gear_shapes)
        };
        let (normal, normal_gear) = frame(&ctx, &mut shell, None, 0.0);
        let (explore_hover, _) = frame(&ctx, &mut shell, Some("Explore"), 0.2);
        let explore = |list: &[(String, egui::FontFamily)]| {
            list.iter().find(|(text, _)| text == "Explore").expect("Explore label").1.clone()
        };
        assert_eq!(explore(&normal), egui::FontFamily::Proportional);
        assert_eq!(explore(&explore_hover), egui::FontFamily::Proportional);
        let (_, settings_hover_gear) = frame(&ctx, &mut shell, Some("Settings"), 0.4);
        assert_eq!(normal_gear, settings_hover_gear, "hover must not thicken the gear icon");
    }

    #[test]
    fn the_top_bar_reaches_every_page() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut shell = signed_in_shell();
        let mut time = 0.0;
        for (label, route) in [
            ("Home", Route::Home),
            ("Explore", Route::Explore),
            ("Library", Route::Library { section: LibrarySection::Songs }),
            ("History", Route::History),
            ("Queue", Route::Queue),
        ] {
            time += 1.0;
            // The page's heading has the same name, so look in the bar only.
            let (_, nodes, _) = run_shell(&ctx, &mut shell, time, vec![]);
            let pos = nodes
                .iter()
                .find(|(name, rect)| {
                    name == label && rect.center().y < TITLE_BAR_HEIGHT + NAV_BAR_HEIGHT
                })
                .map(|(_, rect)| rect.center())
                .expect("tab in the top bar");
            let (actions, ..) = click_at(&ctx, &mut shell, time + 0.1, pos);
            assert!(
                actions.contains(&ShellAction::Ui(UiAction::Navigate(route))),
                "{label}: {actions:?}"
            );
        }
        let (actions, ..) = click_label(&ctx, &mut shell, 10.0, |name| name == "Settings");
        assert!(actions.contains(&ShellAction::Ui(UiAction::OpenSettings)), "{actions:?}");
        let (actions, ..) =
            click_label(&ctx, &mut shell, 11.0, |name| name == "Search songs, albums, artists");
        let open = ShellAction::Ui(UiAction::Navigate(search_route(String::new())));
        assert!(actions.contains(&open), "{actions:?}");
    }

    fn library_shell(count: usize) -> Shell {
        let mut shell = signed_in_shell();
        shell.vm.apply_event(UiEvent::LibrarySidebar(Box::new(crate::demo_library(count))));
        shell
    }

    fn focus_vm() -> crate::view_model::FocusVm {
        crate::view_model::FocusVm {
            status: SidebarState::Ready,
            groups: vec![crate::view_model::FocusGroupVm {
                title: "Deep focus".to_owned(),
                playlists: vec![crate::view_model::SidebarPlaylist {
                    id: "PLfocus1".to_owned(),
                    title: "Focus track".to_owned(),
                    count: Some(40),
                    artwork: None,
                }]
                .into(),
            }]
            .into(),
        }
    }

    #[test]
    fn mood_slider_switches_between_library_and_focus_lists_and_back() {
        use crate::view_model::Mood;
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut shell = library_shell(4);
        shell.vm.apply_event(UiEvent::Focus(Box::new(focus_vm())));
        let (_, nodes, texts) = run_shell(&ctx, &mut shell, 0.0, vec![]);
        assert!(
            nodes.iter().any(|(label, _)| label == "Chill"),
            "{:?}",
            nodes.iter().map(|(label, _)| label.as_str()).collect::<Vec<_>>()
        );
        assert!(
            nodes.iter().any(|(label, _)| label == "Focus"),
            "{:?}",
            nodes.iter().map(|(label, _)| label.as_str()).collect::<Vec<_>>()
        );
        assert!(texts.iter().any(|text| text == "Late night focus"), "{texts:?}");
        assert!(!texts.iter().any(|text| text == "Focus track"), "{texts:?}");

        let (actions, ..) = click_label(&ctx, &mut shell, 1.0, |label| label == "Focus");
        assert!(actions.contains(&ShellAction::Ui(UiAction::SetMood(Mood::Focus))), "{actions:?}");
        shell.vm.apply_event(UiEvent::Mood(Mood::Focus));
        let (_, nodes, texts) = run_shell(&ctx, &mut shell, 1.2, vec![]);
        assert!(texts.iter().any(|text| text == "Deep focus"), "{texts:?}");
        assert!(texts.iter().any(|text| text == "Focus track"), "{texts:?}");
        assert!(!texts.iter().any(|text| text == "Late night focus"), "{texts:?}");
        assert!(
            nodes.iter().any(|(label, _)| label.starts_with("Focus track — ")),
            "{:?}",
            nodes.iter().map(|(label, _)| label.as_str()).collect::<Vec<_>>()
        );
        assert_eq!(shell.vm.theme.background, crate::theme::Color::from_hex(0x00_00_00));

        let (actions, ..) = click_label(&ctx, &mut shell, 2.0, |label| label == "Chill");
        assert!(actions.contains(&ShellAction::Ui(UiAction::SetMood(Mood::Chill))), "{actions:?}");
        shell.vm.apply_event(UiEvent::Mood(Mood::Chill));
        let (_, _, texts) = run_shell(&ctx, &mut shell, 2.2, vec![]);
        assert!(texts.iter().any(|text| text == "Late night focus"), "{texts:?}");
        assert!(!texts.iter().any(|text| text == "Focus track"), "{texts:?}");
        assert_eq!(shell.vm.theme, ThemeTokens::dark());
    }

    #[test]
    fn collapsed_sidebar_has_one_mood_icon_button() {
        use crate::view_model::Mood;
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut shell = library_shell(4);
        shell.vm.apply_event(UiEvent::Focus(Box::new(focus_vm())));
        shell.sidebar_collapsed = true;
        let _ = run_shell(&ctx, &mut shell, 0.0, vec![]);
        let (actions, ..) = click_label(&ctx, &mut shell, 0.1, |label| label == "Switch to Focus");
        assert!(actions.contains(&ShellAction::Ui(UiAction::SetMood(Mood::Focus))), "{actions:?}");
        shell.vm.apply_event(UiEvent::Mood(Mood::Focus));
        let (_, nodes, _) = run_shell(&ctx, &mut shell, 0.2, vec![]);
        assert!(
            nodes.iter().any(|(label, _)| label == "Switch to Chill"),
            "{:?}",
            nodes.iter().map(|(label, _)| label.as_str()).collect::<Vec<_>>()
        );
        let (actions, ..) = click_label(&ctx, &mut shell, 0.3, |label| label == "Switch to Chill");
        assert!(actions.contains(&ShellAction::Ui(UiAction::SetMood(Mood::Chill))), "{actions:?}");
    }

    #[test]
    fn a_tile_opens_and_its_play_button_plays_without_opening() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut shell = library_shell(8);
        let id = "PLdemo_side_0".to_owned();
        let open = ShellAction::Ui(UiAction::Navigate(Route::Playlist { id: id.clone() }));
        let tile = |name: &str| name.starts_with("Late night focus — ");
        let (actions, ..) = click_label(&ctx, &mut shell, 1.0, tile);
        assert_eq!(actions, vec![open.clone()]);
        // The pointer rests on the tile, so its button is there.
        let (actions, ..) =
            click_label(&ctx, &mut shell, 2.0, |name| name == "Play Late night focus");
        assert_eq!(actions, vec![ShellAction::Ui(UiAction::PlayPlaylist { playlist_id: id })]);
    }

    #[test]
    fn resting_on_a_sidebar_playlist_asks_to_prefetch_it_once() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut shell = library_shell(8);
        let (_, nodes, _) = run_shell(&ctx, &mut shell, 0.0, vec![]);
        let rect = nodes
            .iter()
            .find(|(label, _)| label.starts_with("Late night focus — "))
            .map(|(_, rect)| *rect)
            .expect("playlist row");
        let pos = rect.center();
        let (actions, ..) = run_shell(&ctx, &mut shell, 1.0, vec![egui::Event::PointerMoved(pos)]);
        assert!(!actions.contains(&ShellAction::Ui(UiAction::PrefetchRoute {
            route: Route::Playlist { id: "PLdemo_side_0".into() },
        })));
        let (actions, ..) = run_shell(&ctx, &mut shell, 1.15, vec![]);
        assert!(
            actions.contains(&ShellAction::Ui(UiAction::PrefetchRoute {
                route: Route::Playlist { id: "PLdemo_side_0".into() },
            })),
            "{actions:?}"
        );
        let (actions, ..) = run_shell(&ctx, &mut shell, 2.0, vec![]);
        assert!(
            !actions
                .iter()
                .any(|action| matches!(action, ShellAction::Ui(UiAction::PrefetchRoute { .. })))
        );
    }

    #[test]
    fn sidebar_playlist_context_menu_opens_over_cover_in_every_view() {
        for (view, collapsed) in
            [(SidebarView::List, false), (SidebarView::Tiles, false), (SidebarView::List, true)]
        {
            let ctx = egui::Context::default();
            ctx.enable_accesskit();
            let mut shell = library_shell(8);
            shell.sidebar_view = view;
            shell.sidebar_collapsed = collapsed;
            let _ = run_shell(&ctx, &mut shell, 0.0, vec![]);
            let (_, nodes, _) = run_shell(&ctx, &mut shell, 0.01, vec![]);
            let rect = nodes
                .iter()
                .find(|(label, _)| label.starts_with("Late night focus — "))
                .map(|(_, rect)| *rect)
                .expect("playlist row");
            let pos = sidebar_cover_point(rect, view, collapsed);
            let (_, nodes, texts) = right_click_at(&ctx, &mut shell, 1.0, pos);
            let names: Vec<&str> = nodes.iter().map(|(label, _)| label.as_str()).collect();
            for expected in ["Open", "Play", "Remove from library"] {
                assert!(
                    names.contains(&expected),
                    "{view:?} collapsed={collapsed}: missing {expected}: {texts:?}"
                );
            }
            let (actions, ..) = click_label(&ctx, &mut shell, 1.2, |name| name == "Open");
            assert_eq!(
                actions,
                vec![ShellAction::Ui(UiAction::Navigate(Route::Playlist {
                    id: "PLdemo_side_0".into(),
                }))]
            );
            if view == SidebarView::List && !collapsed {
                let (_, nodes, _) = right_click_at(&ctx, &mut shell, 2.0, pos);
                let play = nodes
                    .iter()
                    .filter(|(label, _)| label == "Play")
                    .map(|(_, rect)| *rect)
                    .min_by(|a, b| a.center().distance(pos).total_cmp(&b.center().distance(pos)))
                    .expect("menu Play");
                let (actions, ..) = click_at(&ctx, &mut shell, 2.1, play.center());
                assert_eq!(
                    actions,
                    vec![ShellAction::Ui(UiAction::PlayPlaylist {
                        playlist_id: "PLdemo_side_0".into(),
                    })]
                );
                let _ = right_click_at(&ctx, &mut shell, 3.0, pos);
                let (actions, ..) =
                    click_label(&ctx, &mut shell, 3.1, |name| name == "Remove from library");
                assert_eq!(
                    actions,
                    vec![ShellAction::Ui(UiAction::SetLibrary {
                        target: ytm_api::LibraryTarget::Playlist {
                            playlist_id: "PLdemo_side_0".into(),
                        },
                        add: false,
                    })]
                );
            }
        }
    }

    #[test]
    fn sidebar_playlist_play_button_reflects_playing_and_paused_in_every_view() {
        for (view, collapsed) in
            [(SidebarView::List, false), (SidebarView::Tiles, false), (SidebarView::List, true)]
        {
            let ctx = egui::Context::default();
            ctx.enable_accesskit();
            let mut shell = library_shell(8);
            shell.sidebar_view = view;
            shell.sidebar_collapsed = collapsed;
            shell.vm.library.playing_id = Some("PLdemo_side_0".into());
            shell.vm.player.state.track_state = ytm_core::VideoState::Playing;
            let _ = run_shell(&ctx, &mut shell, 0.0, vec![]);
            let (_, nodes, _) = run_shell(&ctx, &mut shell, 0.01, vec![]);
            let rect = nodes
                .iter()
                .find(|(label, _)| label.starts_with("Late night focus — "))
                .map(|(_, rect)| *rect)
                .expect("playlist row");
            let hover = sidebar_cover_point(rect, view, collapsed);
            let _ = run_shell(&ctx, &mut shell, 0.02, vec![egui::Event::PointerMoved(hover)]);
            let (_, nodes, _) = run_shell(&ctx, &mut shell, 0.03, vec![]);
            assert!(
                nodes.iter().any(|(label, _)| label == "Pause Late night focus"),
                "{view:?} collapsed={collapsed}: playing row has no pause button: {:?}",
                nodes.iter().map(|(label, _)| label.as_str()).collect::<Vec<_>>()
            );
            let (actions, ..) =
                click_label(&ctx, &mut shell, 0.1, |name| name == "Pause Late night focus");
            assert_eq!(actions, vec![ShellAction::Ui(UiAction::PlayPause)]);

            shell.vm.player.state.track_state = ytm_core::VideoState::Paused;
            let _ = run_shell(&ctx, &mut shell, 0.2, vec![egui::Event::PointerMoved(hover)]);
            let (_, nodes, _) = run_shell(&ctx, &mut shell, 0.3, vec![]);
            assert!(
                nodes.iter().any(|(label, _)| label == "Play Late night focus"),
                "{view:?} collapsed={collapsed}: paused row has no play button: {:?}",
                nodes.iter().map(|(label, _)| label.as_str()).collect::<Vec<_>>()
            );
            let (actions, ..) =
                click_label(&ctx, &mut shell, 0.4, |name| name == "Play Late night focus");
            assert_eq!(actions, vec![ShellAction::Ui(UiAction::PlayPause)]);
        }
    }

    #[test]
    fn playing_sidebar_playlist_has_no_accent_outline() {
        for (view, collapsed) in
            [(SidebarView::List, false), (SidebarView::Tiles, false), (SidebarView::List, true)]
        {
            let ctx = egui::Context::default();
            ctx.enable_accesskit();
            let mut shell = library_shell(8);
            shell.sidebar_view = view;
            shell.sidebar_collapsed = collapsed;
            shell.vm.library.playing_id = Some("PLdemo_side_0".into());
            shell.vm.player.state.track_state = ytm_core::VideoState::Playing;
            let run = |shell: &mut Shell, time: f64| {
                let input = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 700.0))),
                    time: Some(time),
                    ..Default::default()
                };
                let mut output = ctx.run_ui(input, |ui| {
                    let _ = shell.show(ui);
                });
                output.textures_delta.clear();
                let row = output.platform_output.accesskit_update.as_ref().and_then(|update| {
                    update.nodes.iter().find_map(|(_, node)| {
                        let label = node.label()?;
                        if !label.starts_with("Late night focus — ") {
                            return None;
                        }
                        let bounds = node.bounds()?;
                        Some(Rect::from_min_max(
                            Pos2::new(bounds.x0 as f32, bounds.y0 as f32),
                            Pos2::new(bounds.x1 as f32, bounds.y1 as f32),
                        ))
                    })
                });
                let accent = ThemeTokens::dark().accent.to_color32();
                fn has_accent_stroke(shape: &egui::Shape, row: Rect, accent: Color32) -> bool {
                    match shape {
                        egui::Shape::Rect(rect) => {
                            rect.stroke.width > 0.0
                                && rect.stroke.color == accent
                                && rect.rect.intersects(row)
                        }
                        egui::Shape::Vec(shapes) => {
                            shapes.iter().any(|s| has_accent_stroke(s, row, accent))
                        }
                        _ => false,
                    }
                }
                let outline = row.is_some_and(|row| {
                    output
                        .shapes
                        .iter()
                        .any(|clipped| has_accent_stroke(&clipped.shape, row, accent))
                });
                (row, outline)
            };
            let _ = run(&mut shell, 0.0);
            let (row, outline) = run(&mut shell, 0.01);
            assert!(row.is_some(), "{view:?} collapsed={collapsed}: playlist row");
            assert!(
                !outline,
                "{view:?} collapsed={collapsed}: playing playlist still has an accent outline"
            );
        }
    }

    #[test]
    fn the_filter_narrows_the_list_and_hundreds_stay_cheap() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut shell = library_shell(500);
        let _ = run_shell(&ctx, &mut shell, 0.0, vec![]);
        let _ = run_shell(&ctx, &mut shell, 0.1, vec![]);
        assert!((1..=16).contains(&shell.sidebar_drawn()), "{}", shell.sidebar_drawn());
        // Only one of the 500 names has this text.
        shell.set_sidebar_preview("sunday morning 63", None);
        let (_, nodes, _) = run_shell(&ctx, &mut shell, 0.2, vec![]);
        assert_eq!(shell.sidebar_drawn(), 1);
        assert!(nodes.iter().any(|(label, _)| label.starts_with("Sunday morning 63 — ")));
    }

    /// Takes its whole height, as the real player bar does.
    struct FullHeightBar;

    impl PlayerBarSlot for FullHeightBar {
        fn show(&mut self, ui: &mut Ui, _: &ViewModel, _: &ThemeTokens) -> Vec<UiAction> {
            let size = Vec2::new(ui.available_width(), PLAYER_BAR_HEIGHT);
            ui.allocate_exact_size(size, Sense::hover());
            Vec::new()
        }
    }

    /// Records how far down the page may draw.
    struct BottomOfPage(std::rc::Rc<std::cell::Cell<f32>>);

    impl PageSlot for BottomOfPage {
        fn show(&mut self, ui: &mut Ui, _: &ViewModel, _: &ThemeTokens) -> Vec<UiAction> {
            self.0.set(ui.max_rect().bottom());
            Vec::new()
        }
    }

    #[test]
    fn the_open_sidebar_shows_the_filter_and_the_playlists_inside_itself() {
        for (size, view, wanted) in [
            (egui::vec2(720.0, 640.0), SidebarView::List, 5),
            // One row of two fits below the mood switch at this height.
            (egui::vec2(720.0, 640.0), SidebarView::Tiles, 2),
            (egui::vec2(1280.0, 800.0), SidebarView::List, 5),
            (egui::vec2(1280.0, 800.0), SidebarView::Tiles, 4),
        ] {
            let ctx = egui::Context::default();
            let mut shell = library_shell(30);
            shell.sidebar_view = view;
            shell.sidebar_overlay = true;
            shell.set_player_bar_slot(Box::new(FullHeightBar));
            let page_bottom = std::rc::Rc::new(std::cell::Cell::new(0.0));
            shell.set_page_slot(Box::new(BottomOfPage(page_bottom.clone())));
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, size);
            let mut shapes = Vec::new();
            for frame in 0..3 {
                let input = egui::RawInput {
                    screen_rect: Some(screen),
                    time: Some(f64::from(frame)),
                    ..Default::default()
                };
                let mut output = ctx.run_ui(input, |ui| {
                    shell.show(ui);
                });
                output.textures_delta.clear();
                shapes = output.shapes;
            }
            let case = format!("{size:?} {view:?}");
            let bottom = shell.sidebar_area.bottom();
            assert!(bottom <= size.y - shell.player_bar_slot.height() + 0.5, "{case}: {bottom}");
            // Content runs up to the player bar, with no empty band.
            let line = size.y - PLAYER_BAR_HEIGHT;
            let (filter_bottom, list_top, list_bottom) = shell.sidebar_ui.edges;
            assert!((list_bottom - line).abs() <= 0.5, "{case}: list ends at {list_bottom}");
            let page = page_bottom.get();
            assert!((page - line).abs() <= 0.5, "{case}: page ends at {page}");
            let gap = list_top - filter_bottom;
            assert!((10.0..=12.0).contains(&gap), "{case}: {gap} under the filter");
            let filter = shell.sidebar_ui.filter_height;
            assert!(filter > 0.0 && filter <= 40.0, "{case}: filter is {filter} high");
            let seen = &shell.sidebar_ui.in_view;
            assert_eq!(seen.first().map(String::as_str), Some("LM"), "{case}");
            assert!(seen.len() >= wanted, "{case}: only {seen:?}");
            for clipped in &shapes {
                if let egui::Shape::Text(text) = &clipped.shape
                    && text.galley.text().contains("songs")
                {
                    let visible = clipped.shape.visual_bounding_rect().intersect(clipped.clip_rect);
                    assert!(
                        !visible.is_positive() || visible.bottom() <= bottom + 0.5,
                        "{case}: {:?} is drawn below the sidebar",
                        text.galley.text()
                    );
                }
            }
        }
    }

    #[test]
    fn a_narrow_window_shows_the_strip_and_keeps_the_saved_choice() {
        let ctx = egui::Context::default();
        let mut shell = library_shell(8);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(720.0, 640.0));
        let input = egui::RawInput { screen_rect: Some(screen), ..Default::default() };
        let mut actions = Vec::new();
        let mut output = ctx.run_ui(input, |ui| actions = shell.show(ui));
        output.textures_delta.clear();
        assert!(shell.sidebar_area.width() <= SIDEBAR_COLLAPSED_WIDTH + 0.5);
        assert!(shell.sidebar_ui.in_view.len() >= 5, "{:?}", shell.sidebar_ui.in_view);
        assert!(!shell.sidebar_collapsed);
        assert!(actions.is_empty(), "{actions:?}");
    }

    #[test]
    fn every_sidebar_state_says_what_it_is() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let cases = [
            (SidebarState::Loading, "Loading playlists"),
            (SidebarState::Ready, "No playlists yet"),
            (SidebarState::Failed("Could not load playlists".into()), "Retry"),
            (SidebarState::Offline, "Offline. Showing your last list."),
        ];
        for (state, expected) in cases {
            let mut shell = signed_in_shell();
            shell.vm.library.state = state;
            let _ = run_shell(&ctx, &mut shell, 0.0, vec![]);
            let (_, nodes, texts) = run_shell(&ctx, &mut shell, 0.1, vec![]);
            assert!(
                nodes.iter().any(|(label, _)| label == expected)
                    || texts.iter().any(|text| text == expected),
                "{expected}: {texts:?}"
            );
        }
    }

    #[test]
    fn nothing_overlaps_at_narrow_widths() {
        for width in [640.0, 720.0, 880.0, 1280.0, 1900.0] {
            let ctx = egui::Context::default();
            ctx.enable_accesskit();
            let mut shell = library_shell(8);
            let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(width, 640.0));
            let input = egui::RawInput { screen_rect: Some(screen), ..Default::default() };
            let mut output = ctx.run_ui(input, |ui| {
                let _ = shell.show(ui);
            });
            output.textures_delta.clear();
            // The top bar's controls, below the title bar.
            let bar: Vec<(String, Rect)> = output
                .platform_output
                .accesskit_update
                .iter()
                .flat_map(|update| update.nodes.iter())
                .filter_map(|(_, node)| {
                    let label = node.label().or_else(|| node.value())?;
                    let bounds = node.bounds()?;
                    let rect = Rect::from_min_max(
                        Pos2::new(bounds.x0 as f32, bounds.y0 as f32),
                        Pos2::new(bounds.x1 as f32, bounds.y1 as f32),
                    );
                    Some((label.to_owned(), rect))
                })
                .filter(|(_, rect)| {
                    rect.center().y > TITLE_BAR_HEIGHT
                        && rect.center().y < TITLE_BAR_HEIGHT + NAV_BAR_HEIGHT
                })
                .collect();
            for (index, (name, rect)) in bar.iter().enumerate() {
                assert!(screen.expand(0.5).contains_rect(*rect), "{width}: {name} {rect:?}");
                for (other, at) in &bar[index + 1..] {
                    assert!(
                        !rect.shrink(1.0).intersects(at.shrink(1.0)),
                        "{width}: {name} {rect:?} over {other} {at:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn tab_and_shift_tab_walk_the_shell_in_reverse_orders() {
        for view in [SidebarView::Tiles, SidebarView::List] {
            walk_the_shell(view);
        }
    }

    fn walk_the_shell(view: SidebarView) {
        let ctx = egui::Context::default();
        let mut shell = library_shell(4);
        shell.sidebar_view = view;
        shell.native_decorations = true;
        let time = std::cell::Cell::new(0.0);
        let press = |shell: &mut Shell, modifiers: egui::Modifiers| {
            for pressed in [true, false] {
                time.set(time.get() + 0.2);
                let key = egui::Event::Key {
                    key: Key::Tab,
                    physical_key: None,
                    pressed,
                    repeat: false,
                    modifiers,
                };
                let _ = run_shell(&ctx, shell, time.get(), vec![key]);
            }
            ctx.memory(|memory| memory.focused())
        };
        let mut forward = Vec::new();
        for _ in 0..200 {
            match press(&mut shell, egui::Modifiers::NONE) {
                Some(id) if forward.contains(&id) => break,
                Some(id) => forward.push(id),
                None if !forward.is_empty() => break,
                None => {}
            }
        }
        for id in ["LM", "PLdemo_side_0", "PLdemo_side_3"] {
            let entry = egui::Id::unique(("sidebar-playlist", id));
            assert!(forward.contains(&entry), "Tab never reached {id}");
            assert!(forward.contains(&entry.with("play")), "Tab never reached {id}'s play button");
        }
        for label in ["Home", "Explore", "Library", "History", "Queue", "Settings"] {
            let tab = egui::Id::unique(("ytm-tab", label));
            assert!(forward.contains(&tab), "Tab never reached {label}");
        }
        for id in ["ytm-search", "sidebar-new", "sidebar-view", "ytm-sidebar-filter"] {
            assert!(forward.contains(&egui::Id::unique(id)), "Tab never reached {id}");
        }
        ctx.memory_mut(|memory| memory.request_focus(*forward.last().unwrap()));
        time.set(time.get() + 1.0);
        let _ = run_shell(&ctx, &mut shell, time.get(), vec![]);
        let mut backward = vec![*forward.last().unwrap()];
        for _ in 1..forward.len() {
            backward.push(press(&mut shell, egui::Modifiers::SHIFT).expect("focus lost"));
        }
        backward.reverse();
        assert_eq!(backward, forward);
    }

    #[test]
    fn the_sidebar_toggle_tooltip_hides_no_text_next_to_it() {
        fn texts(shape: &egui::Shape, out: &mut Vec<(String, Rect)>) {
            match shape {
                egui::Shape::Text(text) => {
                    out.push((text.galley.text().to_owned(), shape.visual_bounding_rect()));
                }
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|shape| texts(shape, out)),
                _ => {}
            }
        }
        let ctx = egui::Context::default();
        ThemeTokens::dark().apply_egui(&ctx);
        let mut shell = signed_in_shell();
        // On the toggle, under Home.
        let at = Pos2::new(AXIS, TITLE_BAR_HEIGHT + 77.0);
        let mut shown = Vec::new();
        for frame in 0..8 {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 700.0))),
                time: Some(f64::from(frame)),
                events: if frame == 1 { vec![egui::Event::PointerMoved(at)] } else { Vec::new() },
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                shell.show(ui);
            });
            output.textures_delta.clear();
            shown.clear();
            output.shapes.iter().for_each(|clipped| texts(&clipped.shape, &mut shown));
        }
        let find = |wanted: &str| {
            shown.iter().find(|(text, _)| text == wanted).unwrap_or_else(|| panic!("{wanted}")).1
        };
        let tip = find("Collapse sidebar");
        for word in ["Home", "Your library", "Chill", "Focus"] {
            assert!(!tip.intersects(find(word)), "{word} is under the tooltip at {tip:?}");
        }
    }

    /// One glyph or word as drawn, and what is painted under its centre.
    struct Ink {
        at: Rect,
        ink: Color32,
        under: Color32,
    }

    /// Every glyph and word of the top 175 points of a frame, in paint order.
    fn inks(shapes: &[egui::epaint::ClippedShape]) -> Vec<Ink> {
        fn flatten<'a>(shape: &'a egui::Shape, clip: Rect, out: &mut Vec<(&'a egui::Shape, Rect)>) {
            match shape {
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| flatten(s, clip, out)),
                shape => out.push((shape, clip)),
            }
        }
        fn paint(top: Color32, below: Color32) -> Color32 {
            let keep = 1.0 - f32::from(top.a()) / 255.0;
            let mix = |t: u8, b: u8| (f32::from(t) + f32::from(b) * keep).round().min(255.0) as u8;
            Color32::from_rgb(
                mix(top.r(), below.r()),
                mix(top.g(), below.g()),
                mix(top.b(), below.b()),
            )
        }
        /// The colour a mesh has at `at`.
        fn mesh_at(mesh: &egui::Mesh, at: Pos2) -> Option<Color32> {
            mesh.indices.as_chunks::<3>().0.iter().find_map(|t| {
                let [a, b, c] = (*t).map(|i| mesh.vertices[i as usize]);
                let cross = |p: Pos2, q: Pos2, r: Pos2| (q - p).rot90().dot(r - p);
                let area = cross(a.pos, b.pos, c.pos);
                let weights = [
                    cross(b.pos, c.pos, at) / area,
                    cross(c.pos, a.pos, at) / area,
                    cross(a.pos, b.pos, at) / area,
                ];
                if area == 0.0 || weights.iter().any(|w| *w < -0.001) {
                    return None;
                }
                let part = |i: usize| {
                    [a, b, c].iter().zip(weights).map(|(v, w)| f32::from(v.color[i]) * w).sum()
                };
                let [r, g, b, a]: [f32; 4] = [part(0), part(1), part(2), part(3)];
                Some(Color32::from_rgba_premultiplied(r as u8, g as u8, b as u8, a as u8))
            })
        }
        let small = |rect: Rect| rect.width() < 24.0 && rect.height() < 24.0;
        let mut flat = Vec::new();
        shapes.iter().for_each(|c| flatten(&c.shape, c.clip_rect, &mut flat));
        let mut out = Vec::new();
        for (index, (shape, clip)) in flat.iter().enumerate() {
            let at = shape.visual_bounding_rect();
            let ink = match shape {
                egui::Shape::Text(text) => {
                    let own = text.galley.job.sections.first().map(|s| s.format.color);
                    let own = own.filter(|color| *color != Color32::PLACEHOLDER);
                    text.override_text_color.or(own).unwrap_or(text.fallback_color)
                }
                egui::Shape::Path(path) if small(at) => match path.stroke.color {
                    egui::epaint::ColorMode::Solid(color) if path.stroke.width > 0.0 => color,
                    _ => path.fill,
                },
                egui::Shape::LineSegment { stroke, .. } if small(at) => stroke.color,
                egui::Shape::Circle(circle) if small(at) => {
                    if circle.fill.a() > 0 {
                        circle.fill
                    } else {
                        circle.stroke.color
                    }
                }
                egui::Shape::Rect(rect) if small(at) => {
                    if rect.fill.a() > 0 {
                        rect.fill
                    } else {
                        rect.stroke.color
                    }
                }
                _ => continue,
            };
            // Text cut by a box edge is judged where this piece of it shows.
            let at = at.intersect(*clip);
            let centre = at.center();
            if centre.y > 175.0 || ink.a() == 0 || !at.is_positive() {
                continue;
            }
            let mut under = Color32::BLACK;
            for (below, clip) in &flat[..index] {
                if !clip.contains(centre) {
                    continue;
                }
                let fill = match below {
                    egui::Shape::Rect(r) if !small(r.rect) && r.rect.contains(centre) => r.fill,
                    egui::Shape::Mesh(mesh) => match mesh_at(mesh, centre) {
                        Some(color) => color,
                        None => continue,
                    },
                    _ => continue,
                };
                under = paint(fill, under);
            }
            out.push(Ink { at, ink: paint(ink, under), under });
        }
        out
    }

    /// Dark ink belongs on the white boxes only: no glyph of the top bar or of
    /// the sidebar's head may vanish, whichever page is open.
    #[test]
    fn every_glyph_near_the_white_boxes_contrasts_with_what_is_under_it() {
        use crate::view_model::Mood;
        let library = Route::Library { section: LibrarySection::Songs };
        let playlist = Route::Playlist { id: "PLdemo_side_3".into() };
        // The playlist has no tab: the box is gone after each tab in turn.
        let mut routes = vec![playlist.clone()];
        for tab in [Route::Home, Route::Explore, library, Route::History, Route::Queue] {
            routes.extend([tab, playlist.clone()]);
        }
        routes.extend([Route::Home, Route::Settings]);
        // The window's width, and whether the sidebar is open in it.
        for (width, open) in [(1280.0, true), (1280.0, false), (720.0, false), (720.0, true)] {
            for mood in [Mood::Chill, Mood::Focus] {
                let ctx = egui::Context::default();
                ctx.enable_accesskit();
                ThemeTokens::dark().apply_egui(&ctx);
                crate::widgets::skeleton::set_still(&ctx, true);
                let mut shell = library_shell(8);
                shell.vm.apply_event(UiEvent::Focus(Box::new(focus_vm())));
                shell.vm.apply_event(UiEvent::Mood(mood));
                let narrow = width < 1000.0;
                shell.sidebar_collapsed = !narrow && !open;
                let mut time = 0.0;
                for route in &routes {
                    let case = format!("{route:?}, {width} wide, open {open}, {mood:?}");
                    shell.vm.navigate(route.clone());
                    // The first frames are the box on its way, the last is it at rest.
                    for (step, wait) in [0.0, 0.03, 0.03, 0.03, 1.0, 1.0].into_iter().enumerate() {
                        time += wait;
                        shell.sidebar_overlay = narrow && open;
                        let size = Vec2::new(width, 700.0);
                        let input = egui::RawInput {
                            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
                            time: Some(time),
                            ..Default::default()
                        };
                        let mut output = ctx.run_ui(input, |ui| {
                            shell.show(ui);
                        });
                        output.textures_delta.clear();
                        assert_eq!(shell.narrow, narrow, "{case}");
                        if time < 1.0 {
                            // The overlay fades in first.
                            continue;
                        }
                        let inks = inks(&output.shapes);
                        let label = if open { "Collapse sidebar" } else { "Expand sidebar" };
                        let toggle = output
                            .platform_output
                            .accesskit_update
                            .iter()
                            .flat_map(|update| update.nodes.iter())
                            .find(|(_, node)| node.label() == Some(label))
                            .and_then(|(_, node)| node.bounds())
                            .unwrap_or_else(|| panic!("no toggle: {case}"));
                        let toggle = Rect::from_min_max(
                            Pos2::new(toggle.x0 as f32, toggle.y0 as f32),
                            Pos2::new(toggle.x1 as f32, toggle.y1 as f32),
                        );
                        let readable = |ink: &Ink, least: f32| {
                            let ratio = crate::widgets::style::contrast_ratio(ink.ink, ink.under);
                            let (at, ink, under) = (ink.at, ink.ink, ink.under);
                            assert!(
                                ratio >= least,
                                "{case}, frame {step}: {ink:?} on {under:?} at {at:?} is {ratio}"
                            );
                        };
                        // The toggle is never under the box, not even on its way.
                        let glyph: Vec<_> =
                            inks.iter().filter(|ink| toggle.contains_rect(ink.at)).collect();
                        assert!(!glyph.is_empty(), "no toggle glyph: {case}");
                        glyph.iter().for_each(|ink| readable(ink, 4.5));
                        if step < 5 {
                            continue;
                        }
                        // At rest: the whole bar, the sidebar's title row and switch.
                        let bar = TITLE_BAR_HEIGHT + NAV_BAR_HEIGHT;
                        let near = inks.iter().filter(|ink| {
                            let at = ink.at.center();
                            at.y > TITLE_BAR_HEIGHT && at.y < if at.x < 268.0 { 175.0 } else { bar }
                        });
                        let mut seen = 0;
                        for ink in near {
                            // The avatar is a picture.
                            let avatar = |(name, rect): &(String, Rect)| {
                                name == "Account" && rect.contains(ink.at.center())
                            };
                            if shell.bar_rects.iter().any(avatar) {
                                continue;
                            }
                            seen += 1;
                            // Back and Forward are dimmed while they lead nowhere.
                            let dimmed = shell.bar_rects.iter().any(|(name, rect)| {
                                rect.contains(ink.at.center())
                                    && (name == "Back" && !shell.vm.history.can_back()
                                        || name == "Forward" && !shell.vm.history.can_forward())
                            });
                            readable(ink, if dimmed { 1.5 } else { 4.5 });
                        }
                        assert!(seen > 12, "only {seen} glyphs: {case}");
                    }
                }
            }
        }
    }

    /// Every change between two bar tabs, seen at several moments, whole or
    /// broken off by another: no box over Back or Forward or anywhere but on
    /// its own group, and every glyph and word readable.
    #[test]
    fn a_tab_change_never_crosses_back_and_forward() {
        let tabs = [
            Route::Home,
            Route::Explore,
            Route::Library { section: LibrarySection::Songs },
            Route::History,
            Route::Queue,
        ];
        let tokens = ThemeTokens::dark();
        let white = tokens.fill_start.to_color32();
        // Width, sidebar collapsed, reduced motion.
        for (width, collapsed, reduced) in [
            (1600.0, false, false),
            (1280.0, false, false),
            (1280.0, true, false),
            (720.0, false, false),
            (1280.0, false, true),
        ] {
            let ctx = egui::Context::default();
            tokens.apply_egui(&ctx);
            crate::widgets::skeleton::set_still(&ctx, true);
            let mut shell = signed_in_shell();
            shell.sidebar_collapsed = collapsed;
            let mut time = 0.0;
            // Draws one frame, checks it and gives the boxes in the bar.
            let mut frame = |shell: &mut Shell, wait: f64, case: &str| {
                time += wait;
                // Set each frame: the shell's first one applies the theme.
                if reduced {
                    ctx.global_style_mut(|style| style.animation_time = 0.0);
                }
                let input = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(width, 700.0))),
                    time: Some(time),
                    ..Default::default()
                };
                let mut output = ctx.run_ui(input, |ui| {
                    shell.show(ui);
                });
                output.textures_delta.clear();
                let bar = TITLE_BAR_HEIGHT..TITLE_BAR_HEIGHT + NAV_BAR_HEIGHT;
                let place = |name: &str| {
                    shell.bar_rects.iter().find(|(n, _)| n == name).map(|(_, rect)| *rect)
                };
                let mut boxes = Vec::new();
                for clipped in &output.shapes {
                    let egui::Shape::Rect(r) = &clipped.shape else { continue };
                    let fill = r.fill;
                    // The box, solid or faded: white times its alpha.
                    let faded = white.gamma_multiply(f32::from(fill.a()) / 255.0);
                    if fill.a() > 0
                        && fill == faded
                        && r.rect.width() > 24.0
                        && r.rect.height() > 24.0
                        && bar.contains(&r.rect.center().y)
                        && r.rect.right() < width * 0.5
                    {
                        boxes.push(r.rect);
                    }
                }
                for rect in &boxes {
                    for name in ["Back", "Forward"] {
                        if let Some(arrow) = place(name) {
                            assert!(!rect.intersects(arrow), "{case}: {rect:?} on {name}");
                        }
                    }
                    let home = place("Home").expect("Home");
                    let tabs = ["Explore", "Library", "History", "Queue"]
                        .into_iter()
                        .filter_map(place)
                        .reduce(Rect::union);
                    assert!(
                        home.expand(0.5).contains_rect(*rect)
                            || tabs.is_some_and(|tabs| tabs.expand(0.5).contains_rect(*rect)),
                        "{case}: {rect:?} is off the tabs"
                    );
                }
                for ink in inks(&output.shapes) {
                    let at = ink.at.center();
                    let Some((name, _)) = shell.bar_rects.iter().find(|(name, rect)| {
                        rect.contains(at)
                            && ["Home", "Back", "Forward", "Explore", "Library", "History", "Queue"]
                                .contains(&name.as_str())
                    }) else {
                        continue;
                    };
                    let dimmed = name == "Back" && !shell.vm.history.can_back()
                        || name == "Forward" && !shell.vm.history.can_forward();
                    let ratio = crate::widgets::style::contrast_ratio(ink.ink, ink.under);
                    assert!(
                        ratio >= if dimmed { 1.5 } else { 4.5 },
                        "{case}: {name} {:?} on {:?} is {ratio}",
                        ink.ink,
                        ink.under
                    );
                }
                boxes
            };
            let moments = [0.0, 0.01, 0.02, 0.02, 0.02, 0.02, 0.02, 0.02, 0.02, 0.5];
            for from in &tabs {
                for to in &tabs {
                    if from == to {
                        continue;
                    }
                    let case = format!(
                        "{from:?} -> {to:?}, {width} wide, collapsed {collapsed}, still {reduced}"
                    );
                    shell.vm.navigate(from.clone());
                    frame(&mut shell, 0.5, &case);
                    frame(&mut shell, 0.5, &case);
                    shell.vm.navigate(to.clone());
                    for (step, wait) in moments.into_iter().enumerate() {
                        let boxes = frame(&mut shell, wait, &format!("{case}, frame {step}"));
                        // Leaving for Home, the tab's box fades on its own tab.
                        if *to == Route::Home {
                            let old = ["Explore", "Library", "History", "Queue"]
                                [tabs.iter().position(|tab| tab == from).expect("a tab") - 1];
                            let rect_of = |name: &str| {
                                shell.bar_rects.iter().find(|(n, _)| n == name).map(|(_, r)| *r)
                            };
                            let (home, old) = (rect_of("Home"), rect_of(old));
                            let (home, old) = (home.expect("Home"), old.expect("the old tab"));
                            for rect in &boxes {
                                let on = if home.contains(rect.center()) { home } else { old };
                                assert!(
                                    on.expand(0.5).contains_rect(*rect),
                                    "{case}, frame {step}: {rect:?} is wider than {on:?}"
                                );
                            }
                        }
                        if reduced || step == moments.len() - 1 {
                            assert_eq!(boxes.len(), 1, "{case}, frame {step}: {boxes:?}");
                        }
                    }
                    // Broken off part way by every other tab, and by going back.
                    for third in &tabs {
                        let case = format!("{case}, then {third:?}");
                        shell.vm.navigate(from.clone());
                        frame(&mut shell, 0.5, &case);
                        shell.vm.navigate(to.clone());
                        frame(&mut shell, 0.01, &case);
                        frame(&mut shell, 0.05, &case);
                        shell.vm.navigate(third.clone());
                        for wait in [0.0, 0.02, 0.04, 0.04, 0.5] {
                            frame(&mut shell, wait, &case);
                        }
                    }
                }
            }
            // The sidebar and the window change under a resting or moving box.
            shell.vm.navigate(tabs[4].clone());
            frame(&mut shell, 0.5, "before collapse");
            shell.sidebar_collapsed = !collapsed;
            for wait in [0.0, 0.03, 0.05, 0.5] {
                frame(&mut shell, wait, "collapse");
            }
        }
    }

    /// CPU cost of a hover sweep and a page change, and whether the window
    /// falls idle after them. Run with `--ignored --nocapture`.
    #[test]
    #[ignore = "a measurement, not a check"]
    fn motion_cost() {
        let ctx = egui::Context::default();
        ThemeTokens::dark().apply_egui(&ctx);
        let mut shell = signed_in_shell();
        let mut time = 0.0;
        let mut frame = |shell: &mut Shell, events: Vec<egui::Event>| {
            time += 1.0 / 60.0;
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
                time: Some(time),
                events,
                ..Default::default()
            };
            let started = std::time::Instant::now();
            let mut output = ctx.run_ui(input, |ui| {
                shell.show(ui);
            });
            let shapes = std::mem::take(&mut output.shapes);
            let primitives = ctx.tessellate(shapes, output.pixels_per_point);
            let spent = started.elapsed().as_secs_f64() * 1000.0;
            output.textures_delta.clear();
            let idle = output.viewport_output[&egui::ViewportId::ROOT].repaint_delay
                > std::time::Duration::from_secs(1);
            (spent, idle, primitives.len())
        };
        for _ in 0..60 {
            frame(&mut shell, Vec::new());
        }
        let report = |name: &str, mut times: Vec<f64>| {
            times.sort_by(f64::total_cmp);
            let mean = times.iter().sum::<f64>() / times.len() as f64;
            println!(
                "{name}: {} frames, mean {mean:.3} ms, p95 {:.3} ms, total {:.1} ms",
                times.len(),
                times[times.len() * 95 / 100],
                mean * times.len() as f64
            );
        };
        let sweep = (0..600)
            .map(|step| {
                let at = Pos2::new(
                    20.0 + (step % 120) as f32 * 10.0,
                    120.0 + (step / 120) as f32 * 110.0,
                );
                frame(&mut shell, vec![egui::Event::PointerMoved(at)]).0
            })
            .collect();
        report("hover sweep", sweep);
        let pages = [Route::Explore, Route::Queue, Route::History, Route::Home];
        let mut change = Vec::new();
        for round in 0..24 {
            shell.vm.route = pages[round % pages.len()].clone();
            for _ in 0..12 {
                change.push(frame(&mut shell, Vec::new()).0);
            }
        }
        report("page change", change);
        frame(&mut shell, vec![egui::Event::PointerGone]);
        for _ in 0..120 {
            frame(&mut shell, Vec::new());
        }
        let busy = (0..60).filter(|_| !frame(&mut shell, Vec::new()).1).count();
        println!("idle frames asking for a repaint: {busy} of 60");
    }

    fn signed_in_shell() -> Shell {
        let mut shell = Shell::new(ThemeTokens::dark());
        let api = ytm_api::DemoApi::new();
        let cancel = Cancellation::new();
        let account = ytm_api::testing::block_on(api.account(&cancel)).expect("demo account");
        shell.vm.apply_event(UiEvent::Account(account));
        shell
    }

    fn run_shell(
        ctx: &egui::Context,
        shell: &mut Shell,
        time: f64,
        events: Vec<egui::Event>,
    ) -> (Vec<ShellAction>, Vec<(String, Rect)>, Vec<String>) {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 700.0))),
            time: Some(time),
            events,
            ..Default::default()
        };
        let mut actions = Vec::new();
        let mut output = ctx.run_ui(input, |ui| {
            actions = shell.show(ui);
        });
        let nodes: Vec<(String, Rect)> = output
            .platform_output
            .accesskit_update
            .as_ref()
            .map(|update| {
                update
                    .nodes
                    .iter()
                    .filter_map(|(_, node)| {
                        let label = node.label().or_else(|| node.value())?;
                        let bounds = node.bounds()?;
                        Some((
                            label.to_owned(),
                            Rect::from_min_max(
                                Pos2::new(bounds.x0 as f32, bounds.y0 as f32),
                                Pos2::new(bounds.x1 as f32, bounds.y1 as f32),
                            ),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut texts = Vec::new();
        fn walk(shape: &egui::Shape, out: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(text) => out.push(text.galley.text().to_owned()),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, out);
                    }
                }
                _ => {}
            }
        }
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut texts);
        }
        output.textures_delta.clear();
        (actions, nodes, texts)
    }

    fn click_label(
        ctx: &egui::Context,
        shell: &mut Shell,
        time: f64,
        find: impl Fn(&str) -> bool,
    ) -> (Vec<ShellAction>, Vec<(String, Rect)>, Vec<String>) {
        let _ = run_shell(ctx, shell, time, vec![]);
        let (_, nodes, _) = run_shell(ctx, shell, time + 0.01, vec![]);
        let pos = nodes
            .iter()
            .find(|(label, _)| find(label))
            .map(|(_, rect)| rect.center())
            .expect("clickable node not found");
        click_at(ctx, shell, time + 0.02, pos)
    }

    fn click_at(
        ctx: &egui::Context,
        shell: &mut Shell,
        time: f64,
        pos: Pos2,
    ) -> (Vec<ShellAction>, Vec<(String, Rect)>, Vec<String>) {
        let press = |pressed: bool| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let _ = run_shell(ctx, shell, time, vec![egui::Event::PointerMoved(pos), press(true)]);
        run_shell(ctx, shell, time + 0.01, vec![press(false)])
    }

    fn right_click_at(
        ctx: &egui::Context,
        shell: &mut Shell,
        time: f64,
        pos: Pos2,
    ) -> (Vec<ShellAction>, Vec<(String, Rect)>, Vec<String>) {
        let press = |pressed: bool| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Secondary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        // Hover first, so the play disc is there to swallow the click if the
        // menu were not on the container.
        let _ = run_shell(ctx, shell, time, vec![egui::Event::PointerMoved(pos)]);
        let _ = run_shell(ctx, shell, time + 0.01, vec![press(true)]);
        let _ = run_shell(ctx, shell, time + 0.02, vec![press(false)]);
        run_shell(ctx, shell, time + 0.03, vec![])
    }

    fn sidebar_cover_point(rect: Rect, view: SidebarView, collapsed: bool) -> Pos2 {
        if collapsed {
            rect.center()
        } else {
            match view {
                SidebarView::List => egui::pos2(rect.left() + 30.0, rect.center().y),
                SidebarView::Tiles => {
                    egui::pos2(rect.left() + rect.width() * 0.5, rect.top() + rect.width() * 0.5)
                }
            }
        }
    }

    #[test]
    fn account_status_banner_uses_contract_texts_and_retry_event() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut shell = signed_in_shell();
        shell.vm.apply_event(UiEvent::AccountStatus {
            checking: true,
            unconfirmed: false,
            context_invalid: false,
        });
        run_shell(&ctx, &mut shell, 0.0, vec![]);
        let (_, nodes, texts) = run_shell(&ctx, &mut shell, 2.0, vec![]);
        assert!(texts.iter().any(|t| t == "Checking your account…"), "{texts:?}");
        assert!(
            texts.iter().any(|t| t == "You can browse and play. Likes and playlist changes are off until your account is confirmed."),
            "{texts:?}"
        );
        assert!(!nodes.iter().any(|(label, _)| label == "Try again"));

        shell.vm.apply_event(UiEvent::AccountStatus {
            checking: false,
            unconfirmed: true,
            context_invalid: false,
        });
        let (_, nodes, texts) = run_shell(&ctx, &mut shell, 2.1, vec![]);
        assert!(
            texts.iter().any(|t| t == "Signed in, but the account could not be confirmed"),
            "{texts:?}"
        );
        assert!(
            texts.iter().any(|t| t
                == "YouTube Music didn't report a channel, handle or account id. You can browse and play; likes and playlist changes are off."),
            "{texts:?}"
        );
        assert!(nodes.iter().any(|(label, _)| label == "Try again"), "{nodes:?}");
        let (actions, _, _) = click_label(&ctx, &mut shell, 2.2, |label| label == "Try again");
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, ShellAction::Ui(UiAction::RetryAccountVerification))),
            "{actions:?}"
        );

        shell.vm.apply_event(UiEvent::AccountStatus {
            checking: false,
            unconfirmed: false,
            context_invalid: true,
        });
        let (_, _, texts) = run_shell(&ctx, &mut shell, 2.4, vec![]);
        assert!(texts.iter().any(|t| t == "Account details could not be confirmed"), "{texts:?}");
    }

    #[test]
    fn the_confirm_sign_in_bar_opens_nothing_until_clicked() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut shell = signed_in_shell();
        shell.vm.apply_event(UiEvent::ConfirmSignIn(true));
        let (actions, _, texts) = run_shell(&ctx, &mut shell, 0.0, vec![]);
        assert!(texts.iter().any(|t| t == "Google wants you to confirm your sign-in"), "{texts:?}");
        assert!(!actions.iter().any(|a| matches!(a, ShellAction::Ui(UiAction::OpenSignIn))));
        for (time, label, wanted) in [
            (0.1, "Sign in", UiAction::OpenSignIn),
            (0.3, "Dismiss", UiAction::DismissSignInConfirmation),
        ] {
            let (actions, _, _) = click_label(&ctx, &mut shell, time, |l| l == label);
            assert!(
                actions.iter().any(|a| matches!(a, ShellAction::Ui(u) if *u == wanted)),
                "{actions:?}"
            );
        }
    }

    #[test]
    fn account_menu_has_avatar_and_sign_out_confirmation() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut shell = signed_in_shell();
        let (_, nodes, _) = run_shell(&ctx, &mut shell, 0.0, vec![]);
        assert!(nodes.iter().any(|(label, _)| label.starts_with("Account menu:")), "{nodes:?}");
        let _ = click_label(&ctx, &mut shell, 0.1, |label| label.starts_with("Account menu:"));
        let (_, nodes, texts) = run_shell(&ctx, &mut shell, 0.2, vec![]);
        assert!(shell.account_menu_open());
        // The Premium badge is plain bold white text, still labelled "Premium".
        assert!(nodes.iter().any(|(label, _)| label == "Premium"), "{nodes:?}");
        assert!(texts.iter().any(|text| text == "Premium"), "{texts:?}");
        // Only the gear: the menu has no Settings entry of its own.
        assert_eq!(nodes.iter().filter(|(label, _)| label == "Settings").count(), 1, "{nodes:?}");
        assert!(nodes.iter().any(|(label, _)| label.starts_with("Sign out")), "{nodes:?}");
        let _ = click_label(&ctx, &mut shell, 0.3, |label| label.starts_with("Sign out —"));
        let (_, nodes, texts) = run_shell(&ctx, &mut shell, 0.4, vec![]);
        assert!(shell.sign_out_confirmation_open());
        assert!(texts.iter().any(|t| t == "Sign out of YouTube Music?"), "{texts:?}");
        assert!(nodes.iter().any(|(label, _)| label == "Cancel"), "{nodes:?}");
        let _ = click_label(&ctx, &mut shell, 0.5, |label| label == "Cancel");
        let (_, _, _) = run_shell(&ctx, &mut shell, 0.6, vec![]);
        assert!(!shell.sign_out_confirmation_open());

        shell.set_account_menu_open(true);
        let _ = run_shell(&ctx, &mut shell, 0.7, vec![]);
        let _ = click_label(&ctx, &mut shell, 0.8, |label| label.starts_with("Sign out —"));
        let (_, nodes, _) = run_shell(&ctx, &mut shell, 0.9, vec![]);
        assert!(shell.sign_out_confirmation_open());
        assert!(nodes.iter().any(|(label, _)| label == "Cancel"), "{nodes:?}");
        let (actions, _, _) = click_label(&ctx, &mut shell, 1.0, |label| label == "Sign out");
        let _ = run_shell(&ctx, &mut shell, 1.1, vec![]);
        assert!(!shell.sign_out_confirmation_open());
        assert!(
            actions.iter().any(|a| matches!(a, ShellAction::Ui(UiAction::SignOut))),
            "{actions:?}"
        );
    }
    #[test]
    fn the_only_sign_in_is_top_right() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut signed_in = signed_in_shell();
        let (_, nodes, _) = run_shell(&ctx, &mut signed_in, 0.0, vec![]);
        assert!(!nodes.iter().any(|(label, _)| label == "Sign in"), "{nodes:?}");
        // Signing out is still available through the account menu.
        signed_in.set_account_menu_open(true);
        let _ = run_shell(&ctx, &mut signed_in, 0.1, vec![]);
        let (_, nodes, _) = run_shell(&ctx, &mut signed_in, 0.15, vec![]);
        assert!(nodes.iter().any(|(label, _)| label.starts_with("Sign out")), "{nodes:?}");

        for (account, label) in
            [(AccountState::SignedOut, "Sign in"), (AccountState::Expired, "Sign in again")]
        {
            let mut shell = Shell::new(ThemeTokens::dark());
            shell.vm.apply_event(UiEvent::Account(account));
            let (_, nodes, _) = run_shell(&ctx, &mut shell, 0.2, vec![]);
            let found: Vec<&Rect> =
                nodes.iter().filter(|(name, _)| name == label).map(|(_, rect)| rect).collect();
            assert_eq!(found.len(), 1, "{label}: {nodes:?}");
            assert!(found[0].center().x > 500.0 && found[0].center().y < 100.0);
        }
    }

    #[test]
    fn account_banner_fits_real_shell_at_minimum_size() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut shell = signed_in_shell();
        shell.vm.apply_event(UiEvent::AccountStatus {
            checking: false,
            unconfirmed: true,
            context_invalid: false,
        });
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(880.0, 560.0));
        let input =
            egui::RawInput { screen_rect: Some(screen), time: Some(1.0), ..Default::default() };
        let mut output = ctx.run_ui(input, |ui| {
            let actions = shell.show(ui);
            assert!(actions.is_empty());
        });
        let nodes: Vec<(String, Rect)> = output
            .platform_output
            .accesskit_update
            .as_ref()
            .map(|update| {
                update
                    .nodes
                    .iter()
                    .filter_map(|(_, node)| {
                        let label = node.label().or_else(|| node.value())?;
                        let bounds = node.bounds()?;
                        Some((
                            label.to_owned(),
                            Rect::from_min_max(
                                Pos2::new(bounds.x0 as f32, bounds.y0 as f32),
                                Pos2::new(bounds.x1 as f32, bounds.y1 as f32),
                            ),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut texts = Vec::new();
        fn walk(shape: &egui::Shape, out: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(text) => out.push(text.galley.text().to_owned()),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, out);
                    }
                }
                _ => {}
            }
        }
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut texts);
        }
        output.textures_delta.clear();
        assert!(
            texts.iter().any(|t| t == "Signed in, but the account could not be confirmed"),
            "{texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|t| t.contains("You can browse and play; likes and playlist changes are off")),
            "{texts:?}"
        );
        let retry = nodes
            .iter()
            .find(|(label, _)| label == "Try again")
            .map(|(_, rect)| *rect)
            .expect("Try again button in banner");
        assert!(screen.contains_rect(retry), "Try again outside 880x560: {retry:?}");
        // The banner and its retry control must fit above the player bar and page.
        let player_top = 560.0 - crate::widgets::player_bar::PLAYER_BAR_HEIGHT;
        assert!(retry.bottom() < player_top, "Try again overlaps player bar: {retry:?}");
        for (label, rect) in &nodes {
            assert!(
                screen.expand(0.5).contains_rect(*rect),
                "{label:?} is outside the 880x560 shell: {rect:?}"
            );
        }
        let search = "Search songs, albums, artists";
        for expected in ["Home", "Explore", search, "Library", "History", "Queue", "Play", "Seek"] {
            assert!(
                nodes.iter().any(|(label, _)| label == expected),
                "missing {expected:?} with banner visible: {:?}",
                nodes.iter().map(|(l, _)| l.as_str()).collect::<Vec<_>>()
            );
        }
    }
}
