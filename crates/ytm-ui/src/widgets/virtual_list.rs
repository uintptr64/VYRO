//! Virtualized vertical list used by every long track/queue/history surface.
//!
//! The scroll area is given the total height up front and only rows intersecting
//! the viewport are built, so 5,000 tracks cost the same per frame as 10 and
//! offscreen artwork is never requested.

use std::cell::Cell;
use std::ops::Range;

use egui::{Align, Context, Id, Layout, Rect, ScrollArea, Ui, UiBuilder, pos2, vec2};

/// Per-frame counters for virtualized lists and card grids.
///
/// Tests and the demo harness use these to prove that only visible rows/cards
/// are laid out, independent of the total list length.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FrameStats {
    /// Rows built by virtual lists this frame.
    pub rows_laid_out: usize,
    /// Cards built by virtual shelves/grids this frame.
    pub cards_laid_out: usize,
    /// Virtual list/grid calls this frame.
    pub lists: usize,
}

thread_local! {
    static FRAME_STATS: Cell<FrameStats> = const { Cell::new(FrameStats {
        rows_laid_out: 0,
        cards_laid_out: 0,
        lists: 0,
    }) };
}

/// Resets the per-frame counters (call before rendering a frame in tests).
pub fn reset_frame_stats() {
    FRAME_STATS.with(|stats| stats.set(FrameStats::default()));
}

/// Counters accumulated since the last [`reset_frame_stats`].
pub fn frame_stats() -> FrameStats {
    FRAME_STATS.with(Cell::get)
}

pub(crate) fn bump_rows(count: usize) {
    if count > 0 {
        FRAME_STATS.with(|stats| {
            let mut next = stats.get();
            next.rows_laid_out = next.rows_laid_out.saturating_add(count);
            stats.set(next);
        });
    }
}

pub(crate) fn bump_cards(count: usize) {
    if count > 0 {
        FRAME_STATS.with(|stats| {
            let mut next = stats.get();
            next.cards_laid_out = next.cards_laid_out.saturating_add(count);
            stats.set(next);
        });
    }
}

fn near_end_id() -> Id {
    Id::unique("ytm-virtual-near-end")
}

/// Clears the near-end marker before a page renders.
pub fn reset_near_end(ctx: &Context) {
    ctx.data_mut(|data| {
        data.remove_temp::<bool>(near_end_id());
    });
}

/// Whether any virtual list on this page reported being near its end.
pub fn consume_near_end(ctx: &Context) -> bool {
    ctx.data_mut(|data| data.remove_temp::<bool>(near_end_id()).unwrap_or(false))
}

fn mark_near_end(ui: &Ui, viewport_max: f32, total_height: f32) {
    if viewport_max >= total_height - 320.0 {
        ui.ctx().data_mut(|data| {
            data.insert_temp(near_end_id(), true);
        });
    }
}

fn bump_lists() {
    FRAME_STATS.with(|stats| {
        let mut next = stats.get();
        next.lists = next.lists.saturating_add(1);
        stats.set(next);
    });
}

/// Cumulative top offset of each row; length is `heights.len() + 1`.
pub fn row_offsets(heights: &[f32], spacing: f32) -> Vec<f32> {
    let mut offsets = Vec::with_capacity(heights.len() + 1);
    let mut cursor = 0.0f32;
    for (index, height) in heights.iter().enumerate() {
        offsets.push(cursor);
        cursor += height.max(0.0);
        if index + 1 < heights.len() {
            cursor += spacing.max(0.0);
        }
    }
    offsets.push(cursor);
    offsets
}

/// Indices of rows intersecting `[viewport_min, viewport_max)`.
pub fn visible_range(offsets: &[f32], viewport_min: f32, viewport_max: f32) -> Range<usize> {
    if offsets.len() < 2 || viewport_max <= viewport_min {
        return 0..0;
    }
    let rows = offsets.len() - 1;
    let start =
        offsets.partition_point(|&offset| offset <= viewport_min).saturating_sub(1).min(rows);
    let end = offsets.partition_point(|&offset| offset < viewport_max).min(rows);
    start..end.max(start)
}

/// Cached heights and cumulative offsets for a variable-height list.
///
/// Pages whose row layout only changes when their data or width changes keep one
/// of these across frames, so an idle frame reuses the offsets instead of
/// allocating and recomputing them.
#[derive(Debug, Default)]
pub struct RowLayout {
    key: Option<u64>,
    heights: Vec<f32>,
    offsets: Vec<f32>,
}

impl RowLayout {
    /// Starts a frame for `key`. Returns `true` when the layout changed and the
    /// caller must push each row height and call [`Self::finish`].
    pub fn begin(&mut self, key: u64) -> bool {
        let changed = self.key != Some(key);
        if changed {
            self.key = Some(key);
            self.heights.clear();
        }
        changed
    }

    /// Records one row height for a changed layout.
    pub fn push_height(&mut self, height: f32) {
        self.heights.push(height);
    }

    /// Recomputes offsets after all heights were pushed.
    pub fn finish(&mut self, spacing: f32) {
        self.offsets = row_offsets(&self.heights, spacing);
    }

    /// Drops cached vectors, e.g. when the window is hidden.
    pub fn clear(&mut self) {
        self.key = None;
        self.heights = Vec::new();
        self.offsets = Vec::new();
    }

    /// Row heights recorded for the current layout key.
    pub fn heights(&self) -> &[f32] {
        &self.heights
    }

    /// Cumulative top offsets for the recorded heights.
    pub fn offsets(&self) -> &[f32] {
        &self.offsets
    }
}

/// Like [`show_rows`], but reuses a cached [`RowLayout`].
pub fn show_rows_layout<R>(
    ui: &mut Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    layout: &RowLayout,
    mut add_row: impl FnMut(&mut Ui, usize, Rect) -> R,
) -> Vec<R> {
    let heights = layout.heights();
    let offsets = layout.offsets();
    if heights.is_empty() || offsets.len() != heights.len() + 1 {
        return Vec::new();
    }
    bump_lists();
    let total_height = offsets.last().copied().unwrap_or(0.0);
    let mut results = Vec::new();
    ScrollArea::vertical().id_salt(id_salt).auto_shrink([false, false]).show_viewport(
        ui,
        |ui, viewport| {
            ui.set_height(total_height);
            let range = visible_range(offsets, viewport.min.y, viewport.max.y);
            mark_near_end(ui, viewport.max.y, total_height);
            bump_rows(range.len());
            let origin = ui.min_rect().min;
            let width = ui.available_width();
            for index in range {
                let top = offsets[index];
                let height = heights[index];
                let rect = Rect::from_min_size(pos2(origin.x, origin.y + top), vec2(width, height));
                let inner = ui
                    .scope_builder(
                        UiBuilder::new().max_rect(rect).layout(Layout::top_down(Align::LEFT)),
                        |row_ui| {
                            row_ui.set_min_size(rect.size());
                            row_ui.push_id(index, |row_ui| add_row(row_ui, index, rect)).inner
                        },
                    )
                    .inner;
                results.push(inner);
            }
        },
    );
    results
}

/// Renders only the visible rows of a variable-height virtual list.
///
/// `add_row` receives the row index and its full-width rectangle; the row's own
/// height is `heights[index]`. The return value collects each visible row's
/// result in order.
pub fn show_rows<R>(
    ui: &mut Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    heights: &[f32],
    spacing: f32,
    mut add_row: impl FnMut(&mut Ui, usize, Rect) -> R,
) -> Vec<R> {
    if heights.is_empty() {
        return Vec::new();
    }
    bump_lists();
    let offsets = row_offsets(heights, spacing);
    let total_height = offsets.last().copied().unwrap_or(0.0);
    let mut results = Vec::new();
    ScrollArea::vertical().id_salt(id_salt).auto_shrink([false, false]).show_viewport(
        ui,
        |ui, viewport| {
            ui.set_height(total_height);
            let range = visible_range(&offsets, viewport.min.y, viewport.max.y);
            mark_near_end(ui, viewport.max.y, total_height);
            bump_rows(range.len());
            let origin = ui.min_rect().min;
            let width = ui.available_width();
            for index in range {
                let top = offsets[index];
                let height = heights[index];
                let rect = Rect::from_min_size(pos2(origin.x, origin.y + top), vec2(width, height));
                let inner = ui
                    .scope_builder(
                        UiBuilder::new().max_rect(rect).layout(Layout::top_down(Align::LEFT)),
                        |row_ui| {
                            row_ui.set_min_size(rect.size());
                            row_ui.push_id(index, |row_ui| add_row(row_ui, index, rect)).inner
                        },
                    )
                    .inner;
                results.push(inner);
            }
        },
    );
    results
}

/// Fix-height virtual list convenience (all rows share `row_height`).
///
/// Offsets are computed arithmetically so a 5,000-row list costs the same as a
/// 10-row list per frame.
pub fn show_uniform_rows<R>(
    ui: &mut Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    row_height: f32,
    total_rows: usize,
    spacing: f32,
    mut add_row: impl FnMut(&mut Ui, usize, Rect) -> R,
) -> Vec<R> {
    if total_rows == 0 {
        return Vec::new();
    }
    bump_lists();
    let row_height = row_height.max(0.0);
    let spacing = spacing.max(0.0);
    let stride = (row_height + spacing).max(0.1);
    let total_height =
        total_rows as f32 * row_height + (total_rows.saturating_sub(1)) as f32 * spacing;
    let mut results = Vec::new();
    ScrollArea::vertical().id_salt(id_salt).auto_shrink([false, false]).show_viewport(
        ui,
        |ui, viewport| {
            ui.set_height(total_height);
            let start = ((viewport.min.y / stride).floor().max(0.0) as usize).min(total_rows);
            let end = ((viewport.max.y / stride).ceil().max(0.0) as usize).min(total_rows);
            mark_near_end(ui, viewport.max.y, total_height);
            bump_rows(end.saturating_sub(start));
            let origin = ui.min_rect().min;
            let width = ui.available_width();
            for index in start..end.max(start) {
                let top = index as f32 * stride;
                let rect =
                    Rect::from_min_size(pos2(origin.x, origin.y + top), vec2(width, row_height));
                let inner = ui
                    .scope_builder(
                        UiBuilder::new().max_rect(rect).layout(Layout::top_down(Align::LEFT)),
                        |row_ui| {
                            row_ui.set_min_size(rect.size());
                            row_ui.push_id(index, |row_ui| add_row(row_ui, index, rect)).inner
                        },
                    )
                    .inner;
                results.push(inner);
            }
        },
    );
    results
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{CentralPanel, Context, Pos2, RawInput, Rect, vec2};

    #[test]
    fn visible_range_is_bounded_for_five_thousand_rows() {
        let heights = vec![56.0; 5000];
        let offsets = row_offsets(&heights, 2.0);
        assert_eq!(offsets.len(), 5001);
        assert_eq!(visible_range(&offsets, 0.0, 600.0), 0..11);
        let deep = 2500.0 * 58.0;
        let range = visible_range(&offsets, deep, deep + 600.0);
        assert!(range.start >= 2490 && range.end <= 2520, "{range:?}");
        assert!(visible_range(&offsets, 1e9, 1e9 + 10.0).is_empty());
        assert_eq!(visible_range(&[], 0.0, 10.0), 0..0);
    }

    #[test]
    fn uniform_rows_build_only_the_visible_window() {
        let ctx = Context::default();
        let mut built = 0usize;
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(800.0, 600.0))),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            CentralPanel::default().show(ui, |ui| {
                let built_ref = &mut built;
                let _ =
                    show_uniform_rows(ui, "uniform-5000", 56.0, 5000, 2.0, |_ui, index, rect| {
                        *built_ref += 1;
                        assert!(rect.height() == 56.0);
                        assert!(index < 5000);
                    });
            });
        });
        output.textures_delta.clear();
        assert!(built > 0 && built < 40, "built {built} rows for 5000 tracks");
    }

    #[test]
    fn five_thousand_track_rows_only_build_the_visible_window() {
        let ctx = Context::default();
        let mut built = 0usize;
        let heights = vec![56.0; 5000];
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(800.0, 600.0))),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            CentralPanel::default().show(ui, |ui| {
                let built_ref = &mut built;
                let _ = show_rows(ui, "long-list", &heights, 2.0, |_ui, index, rect| {
                    *built_ref += 1;
                    assert!(rect.height() == 56.0);
                    assert!(index < 5000);
                });
            });
        });
        output.textures_delta.clear();
        assert!(built > 0 && built < 40, "built {built} rows for 5000 tracks");
    }
}
