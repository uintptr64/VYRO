//! Renderer-independent conversions: scissor rectangles and texture updates.

use std::collections::HashMap;

use egui::epaint::{ImageData, ImageDelta};
use egui::{Color32, Rect, TextureId};

/// Pixel rectangle `[left, top, right, bottom]` of a clip rectangle, clamped to
/// the target, or `None` when nothing of it is visible.
pub fn scissor(clip: Rect, pixels_per_point: f32, [width, height]: [u32; 2]) -> Option<[u32; 4]> {
    let px = |v: f32, max: u32| (v * pixels_per_point).round().clamp(0.0, max as f32) as u32;
    let r = [
        px(clip.min.x, width),
        px(clip.min.y, height),
        px(clip.max.x, width),
        px(clip.max.y, height),
    ];
    (r[2] > r[0] && r[3] > r[1]).then_some(r)
}

/// One texture update, checked against the texture it goes into.
pub struct Upload<'a> {
    /// Create (or replace) the texture at `size` before writing.
    pub create: bool,
    /// Top-left corner written.
    pub origin: [u32; 2],
    /// Width and height of `pixels`.
    pub size: [u32; 2],
    /// Premultiplied sRGB pixels, row by row.
    pub pixels: &'a [Color32],
}

/// Validates a delta. Returns `None` for an update of an unknown texture or one
/// that would write outside it, which a GPU copy must never do.
pub fn upload<'a>(delta: &'a ImageDelta, existing: Option<[u32; 2]>) -> Option<Upload<'a>> {
    let ImageData::Color(image) = &delta.image;
    let [w, h] = image.resolution();
    let size = [u32::try_from(w).ok()?, u32::try_from(h).ok()?];
    let pixels = image.pixels();
    if w == 0 || h == 0 || pixels.len() != w * h {
        return None;
    }
    let Some(pos) = delta.pos else {
        return Some(Upload { create: true, origin: [0, 0], size, pixels });
    };
    let origin = [u32::try_from(pos[0]).ok()?, u32::try_from(pos[1]).ok()?];
    let full = existing?;
    let inside =
        |axis: usize| origin[axis].checked_add(size[axis]).is_some_and(|e| e <= full[axis]);
    (inside(0) && inside(1)).then_some(Upload { create: false, origin, size, pixels })
}

/// CPU copy of the font atlas (egui's `Managed(0)`), the one texture egui cannot
/// send again after a device loss. Everything else is reloaded by the app.
#[derive(Default)]
pub struct AtlasCopy {
    atlas: HashMap<TextureId, ([u32; 2], Vec<Color32>, egui::TextureOptions)>,
}

impl AtlasCopy {
    /// Mirrors one delta of the atlas; other textures are ignored.
    pub fn apply(&mut self, id: TextureId, delta: &ImageDelta) {
        if id != TextureId::default() {
            return;
        }
        let existing = self.atlas.get(&id).map(|a| a.0);
        let Some(up) = upload(delta, existing) else { return };
        if up.create {
            self.atlas.insert(id, (up.size, up.pixels.to_vec(), delta.options));
            return;
        }
        let Some((size, pixels, _)) = self.atlas.get_mut(&id) else { return };
        let width = up.size[0] as usize;
        for (row, source) in up.pixels.chunks(width).enumerate() {
            let at = (up.origin[1] as usize + row) * size[0] as usize + up.origin[0] as usize;
            pixels[at..at + width].copy_from_slice(source);
        }
    }

    /// Full deltas that recreate the atlas.
    pub fn restore(&self) -> Vec<(TextureId, ImageDelta)> {
        self.atlas
            .iter()
            .map(|(id, (size, pixels, options))| {
                let image =
                    egui::ColorImage::new([size[0] as usize, size[1] as usize], pixels.clone());
                (*id, ImageDelta::full(image, *options))
            })
            .collect()
    }
}

/// Opaque image from mapped RGBA rows that are `pitch` bytes apart.
pub fn image_from_rows(data: &[u8], pitch: usize, [width, height]: [usize; 2]) -> egui::ColorImage {
    let pixels = data
        .chunks(pitch.max(1))
        .take(height)
        .flat_map(|row| row.get(..width * 4).unwrap_or_default().chunks(4))
        .map(|p| egui::Color32::from_rgb(p[0], p[1], p[2]))
        .collect();
    egui::ColorImage::new([width, height], pixels)
}

/// The same area as `rects`, as rectangles that do not overlap: ones that do
/// are merged into the rectangle around both.
#[cfg(target_os = "windows")]
pub fn disjoint(
    rects: &[windows::Win32::Foundation::RECT],
) -> Vec<windows::Win32::Foundation::RECT> {
    let boxes: Vec<[i32; 4]> = rects.iter().map(|r| [r.left, r.top, r.right, r.bottom]).collect();
    merged(&boxes)
        .into_iter()
        .map(|[left, top, right, bottom]| windows::Win32::Foundation::RECT {
            left,
            top,
            right,
            bottom,
        })
        .collect()
}

/// Merges overlapping `[left, top, right, bottom]` boxes until none overlap.
pub fn merged(boxes: &[[i32; 4]]) -> Vec<[i32; 4]> {
    let mut out: Vec<[i32; 4]> = Vec::new();
    for &(mut next) in boxes {
        while let Some(at) = out
            .iter()
            .position(|o| o[0] < next[2] && next[0] < o[2] && o[1] < next[3] && next[1] < o[3])
        {
            let o = out.swap_remove(at);
            next = [o[0].min(next[0]), o[1].min(next[1]), o[2].max(next[2]), o[3].max(next[3])];
        }
        out.push(next);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{ColorImage, TextureOptions, pos2};

    fn image(w: usize, h: usize, value: u8) -> ColorImage {
        ColorImage::new([w, h], vec![Color32::from_gray(value); w * h])
    }

    #[test]
    fn scissor_is_clamped_and_empty_is_skipped() {
        let clip = Rect::from_min_max(pos2(-5.0, 2.0), pos2(1000.0, 10.0));
        assert_eq!(scissor(clip, 1.5, [300, 200]), Some([0, 3, 300, 15]));
        let outside = Rect::from_min_max(pos2(400.0, 0.0), pos2(500.0, 10.0));
        assert_eq!(scissor(outside, 1.0, [300, 200]), None);
        assert_eq!(scissor(Rect::NOTHING, 1.0, [300, 200]), None);
    }

    #[test]
    fn partial_updates_must_fit_an_existing_texture() {
        let part = ImageDelta::partial([3, 3], image(2, 2, 1), TextureOptions::LINEAR);
        assert!(upload(&part, None).is_none());
        assert!(upload(&part, Some([4, 8])).is_none());
        assert!(upload(&part, Some([5, 5])).is_some_and(|u| !u.create));
    }

    #[test]
    fn atlas_copy_follows_updates_and_ignores_other_textures() {
        let mut copy = AtlasCopy::default();
        let id = TextureId::default();
        copy.apply(TextureId::Managed(7), &ImageDelta::full(image(2, 2, 9), Default::default()));
        copy.apply(id, &ImageDelta::full(image(3, 2, 0), Default::default()));
        copy.apply(id, &ImageDelta::partial([1, 1], image(2, 1, 5), Default::default()));
        let restored = copy.restore();
        assert_eq!(restored.len(), 1);
        let ImageData::Color(full) = &restored[0].1.image;
        let gray: Vec<u8> = full.pixels().iter().map(|p| p.r()).collect();
        assert_eq!(gray, [0, 0, 0, 0, 5, 5]);
    }

    #[test]
    fn mapped_rows_skip_the_padding_and_drop_alpha() {
        let data = [1, 2, 3, 0, 9, 9, 9, 9, 4, 5, 6, 7, 9, 9, 9, 9];
        let image = image_from_rows(&data, 8, [1, 2]);
        assert_eq!(image.resolution(), [1, 2]);
        assert_eq!(image.pixels()[0], egui::Color32::from_rgb(1, 2, 3));
        assert_eq!(image.pixels()[1], egui::Color32::from_rgb(4, 5, 6));
    }

    #[test]
    fn overlapping_boxes_become_one_and_others_stay() {
        let out = merged(&[[0, 0, 4, 4], [8, 0, 9, 1], [3, 3, 6, 6], [5, 0, 7, 4]]);
        assert_eq!(out.len(), 2, "{out:?}");
        assert!(out.contains(&[0, 0, 7, 6]) && out.contains(&[8, 0, 9, 1]), "{out:?}");
    }
}
