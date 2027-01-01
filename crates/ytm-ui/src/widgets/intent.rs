//! Delayed intent: a page is prefetched only after the pointer or keyboard
//! focus rests on its card, tab or sidebar row for a moment.

use egui::{Response, Ui};

use crate::route::Route;

/// Seconds the pointer or focus rests before a prefetch is asked for.
pub const PREFETCH_REST: f64 = 0.1;
/// Seconds a card must stay visible before it is prefetched automatically.
pub const VISIBLE_SETTLE: f64 = 0.25;

/// Seconds a pointer rests on a song before it is prepared.
const PREPARE_REST: f32 = 0.3;

/// Asks for `video_id` to be prepared: at every press on it, and once when the
/// pointer has rested on it. A pointer passing over, or a list scrolling under
/// it, asks nothing.
pub fn prepare_on_intent(ui: &Ui, response: &Response, video_id: &str) -> Option<crate::UiAction> {
    let key = response.id.with("prepare-sent");
    if !response.hovered() && !response.is_pointer_button_down_on() {
        ui.data_mut(|data| data.remove::<bool>(key));
        return None;
    }
    let pressed =
        response.is_pointer_button_down_on() && ui.input(|input| input.pointer.primary_pressed());
    // A press asks even after resting did: that may have been turned down.
    if !pressed && ui.data(|data| data.get_temp::<bool>(key)).unwrap_or(false) {
        return None;
    }
    let (still, scrolling) = ui.input(|input| {
        (input.pointer.time_since_last_movement(), input.smooth_scroll_delta != egui::Vec2::ZERO)
    });
    if !pressed && (scrolling || still < PREPARE_REST) {
        ui.ctx().request_repaint_after(std::time::Duration::from_secs_f32(
            (PREPARE_REST - still).max(0.05),
        ));
        return None;
    }
    ui.data_mut(|data| data.insert_temp(key, true));
    Some(crate::UiAction::PrepareTrack { video_id: video_id.to_owned(), hover: !pressed })
}

fn prefetchable(route: &Route) -> bool {
    matches!(route, Route::Album { .. } | Route::Playlist { .. })
}

/// Returns `route` once after it was hovered or focused for [`PREFETCH_REST`].
///
/// `open` means the item is already open or is being clicked this frame: it
/// cancels and forgets the request. `hot` is true while the pointer is over the
/// item (including child buttons drawn over it) or it holds keyboard focus.
pub fn prefetch_on_rest(
    ui: &Ui,
    response: &Response,
    route: &Route,
    open: bool,
    hot: bool,
) -> Option<Route> {
    let key = response.id.with("prefetch-rest");
    if open || !hot || matches!(route, Route::Queue | Route::Settings | Route::SignIn) {
        ui.data_mut(|data| data.remove::<(f64, bool)>(key));
        return None;
    }
    let now = ui.input(|input| input.time);
    let (since, sent) = ui.data(|data| data.get_temp::<(f64, bool)>(key)).unwrap_or((now, false));
    let due = !sent && now - since >= PREFETCH_REST;
    if !due && !sent {
        ui.ctx().request_repaint_after(std::time::Duration::from_secs_f64(
            PREFETCH_REST - (now - since),
        ));
    }
    ui.data_mut(|data| data.insert_temp(key, (since, sent || due)));
    due.then(|| route.clone())
}

/// Returns `route` once after it stayed visible for [`VISIBLE_SETTLE`].
///
/// A card that is only rendered for a frame or two while scrolling is not
/// prefetched: the timer resets if the card misses a rendered frame. `open`
/// cancels the pending prefetch (the card was clicked or is already open).
pub fn prefetch_when_visible(
    ui: &Ui,
    response: &Response,
    route: &Route,
    open: bool,
) -> Option<Route> {
    let key = response.id.with("prefetch-visible");
    if open || !prefetchable(route) {
        ui.data_mut(|data| data.remove::<(f64, u64, bool)>(key));
        return None;
    }
    let now = ui.input(|input| input.time);
    let frame = ui.ctx().cumulative_frame_nr();
    let stored = ui.data(|data| data.get_temp::<(f64, u64, bool)>(key));
    let (mut since, last_frame, mut sent) = stored.unwrap_or((now, frame, false));
    // Missing a rendered frame means the card went away or was covered.
    if last_frame.saturating_add(1) < frame {
        since = now;
        sent = false;
    }
    let due = !sent && now - since >= VISIBLE_SETTLE;
    if !due && !sent {
        let remaining = VISIBLE_SETTLE - (now - since);
        // Many visible cards share one frame: request its settle repaint once
        // (or move it earlier when another card needs it sooner).
        let key = egui::Id::unique("visible-prefetch-repaint");
        let mut request = true;
        ui.ctx().data_mut(|data| {
            if let Some((seen_frame, seen_remaining)) = data.get_temp::<(u64, f64)>(key)
                && seen_frame == frame
                && seen_remaining <= remaining
            {
                request = false;
            } else {
                data.insert_temp(key, (frame, remaining));
            }
        });
        if request {
            ui.ctx().request_repaint_after(std::time::Duration::from_secs_f64(remaining));
        }
    }
    ui.data_mut(|data| data.insert_temp(key, (since, frame, sent || due)));
    due.then(|| route.clone())
}

/// Forgets a pending visible prefetch after another intent already sent it.
pub fn clear_visible_prefetch(ui: &Ui, response: &Response) {
    ui.data_mut(|data| data.remove::<(f64, u64, bool)>(response.id.with("prefetch-visible")));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route::Route;
    use egui::{Context, RawInput, Rect, Sense, pos2, vec2};

    #[test]
    fn a_song_is_prepared_after_300_ms_of_rest_and_again_at_a_press() {
        let ctx = Context::default();
        let over = pos2(20.0, 20.0);
        let frame = |time: f64, events: Vec<egui::Event>| {
            let mut out = None;
            let input = RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(300.0, 200.0))),
                time: Some(time),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                let (rect, _) = ui.allocate_exact_size(vec2(100.0, 40.0), Sense::hover());
                let response = ui.interact(rect, egui::Id::unique("song"), Sense::click());
                out = prepare_on_intent(ui, &response, "v").or(out.take());
            });
            output.textures_delta.clear();
            out
        };
        let ask = |hover| Some(crate::UiAction::PrepareTrack { video_id: "v".into(), hover });
        frame(0.0, vec![egui::Event::PointerMoved(over)]);
        assert_eq!(frame(0.1, vec![]), None);
        assert_eq!(frame(0.25, vec![]), None);
        assert_eq!(frame(0.45, vec![]), ask(true));
        assert_eq!(frame(1.0, vec![]), None, "once only");
        let press = egui::Event::PointerButton {
            pos: over,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        };
        assert_eq!(frame(1.1, vec![press]), ask(false));
    }

    #[test]
    fn resting_asks_once_and_clicking_does_not_ask() {
        let ctx = Context::default();
        let route = Route::Playlist { id: "PL1".into() };
        let frame = |time: f64, hover: bool, open: bool| {
            let mut out = None;
            let input = RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(300.0, 200.0))),
                time: Some(time),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                let (rect, _) = ui.allocate_exact_size(vec2(100.0, 40.0), Sense::hover());
                let response = ui.interact(rect, egui::Id::unique("row"), Sense::click());
                out = prefetch_on_rest(ui, &response, &route, open, hover);
            });
            output.textures_delta.clear();
            out
        };
        assert_eq!(frame(0.0, true, false), None);
        assert_eq!(frame(0.05, true, false), None);
        assert_eq!(frame(0.12, true, false), Some(route.clone()));
        assert_eq!(frame(0.5, true, false), None, "once only");
        // Away and back starts a fresh rest; a click never asks.
        assert_eq!(frame(0.6, false, false), None);
        assert_eq!(frame(1.0, true, true), None);
        assert_eq!(frame(1.5, true, false), None);
        assert_eq!(frame(1.62, true, false), Some(route));
    }

    #[test]
    fn visible_cards_settle_before_asking_and_reset_after_a_gap() {
        let ctx = Context::default();
        let route = Route::Album { id: "MPREb_1".into() };
        let frame = |time: f64, open: bool| {
            let mut out = None;
            let input = RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(300.0, 200.0))),
                time: Some(time),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                let (rect, _) = ui.allocate_exact_size(vec2(100.0, 40.0), Sense::hover());
                let response = ui.interact(rect, egui::Id::unique("visible-row"), Sense::click());
                out = prefetch_when_visible(ui, &response, &route, open);
            });
            output.textures_delta.clear();
            out
        };
        assert_eq!(frame(0.0, false), None);
        assert_eq!(frame(0.15, false), None);
        assert_eq!(frame(0.26, false), Some(route.clone()));
        assert_eq!(frame(0.5, false), None, "once while continuously visible");
        // A frame without the card (scrolled away) and coming back starts a
        // fresh settle instead of firing on the old timer.
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(300.0, 200.0))),
            time: Some(0.6),
            ..Default::default()
        };
        let mut between = ctx.run_ui(input, |ui| {
            let _ = ui.allocate_exact_size(vec2(100.0, 40.0), Sense::hover());
        });
        between.textures_delta.clear();
        assert_eq!(frame(0.7, false), None);
        assert_eq!(frame(0.8, false), None);
        assert_eq!(frame(0.96, false), Some(route.clone()));
        // Clicking or opening cancels a pending request.
        let open_frame = |time: f64| {
            let mut out = None;
            let input = RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(300.0, 200.0))),
                time: Some(time),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                let (rect, _) = ui.allocate_exact_size(vec2(100.0, 40.0), Sense::hover());
                let response = ui.interact(rect, egui::Id::unique("visible-open"), Sense::click());
                out = prefetch_when_visible(ui, &response, &route, true);
            });
            output.textures_delta.clear();
            out
        };
        let _ = open_frame(1.0);
        assert_eq!(open_frame(1.4), None);
        // A non-prefetchable route is ignored even after settling.
        let artist = Route::Artist { id: "UC1".into() };
        let actor = |time: f64| {
            let mut out = None;
            let input = RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(300.0, 200.0))),
                time: Some(time),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                let (rect, _) = ui.allocate_exact_size(vec2(100.0, 40.0), Sense::hover());
                let response = ui.interact(rect, egui::Id::unique("artist-row"), Sense::click());
                out = prefetch_when_visible(ui, &response, &artist, false);
            });
            output.textures_delta.clear();
            out
        };
        let _ = actor(2.0);
        assert_eq!(actor(2.5), None);
    }
}
