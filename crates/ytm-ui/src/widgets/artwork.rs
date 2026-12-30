//! Artwork rendering: deterministic generated covers and remote textures.

use egui::epaint::RectShape;
use egui::{
    Color32, CornerRadius, Painter, Rect, Response, Sense, Stroke, StrokeKind, TextureId, Ui, Vec2,
    pos2, vec2,
};
use ytm_api::{Artwork, ArtworkSource};

use crate::images::{ArtworkState, ArtworkStore};
use crate::theme::ThemeTokens;
use crate::widgets::cover_art;
use crate::widgets::icons::{Icon, paint_icon};
use crate::widgets::skeleton::Skeleton;
use crate::widgets::style::{blend, muted_text};

/// Corner radius for artwork tiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtworkShape {
    /// Square cover art (albums, playlists, tracks).
    Square,
    /// Circular avatar (artists).
    Circle,
}

/// Corner radius of a square cover of this size.
pub fn cover_radius(rect: Rect) -> f32 {
    match rect.width().min(rect.height()) {
        side if side < 32.0 => 4.0,
        side if side < 72.0 => 6.0,
        side if side < 100.0 => 8.0,
        _ => 10.0,
    }
}

/// `rect` with its corner and its size on whole physical pixels, so that a
/// picture decoded at that size is drawn texel for pixel, wherever it scrolled.
pub fn snap_to_pixels(rect: Rect, pixels_per_point: f32) -> Rect {
    let ppp = pixels_per_point;
    let min = (rect.min.to_vec2() * ppp).round() / ppp;
    let size = (rect.size() * ppp).round() / ppp;
    Rect::from_min_size(min.to_pos2(), size)
}

/// Allocates `size`, paints `artwork` (generated or remote) and returns the response.
///
/// Only the rendered tile requests its remote URL, so virtualized lists never
/// fetch offscreen artwork.
#[allow(clippy::too_many_arguments)]
pub fn show_artwork(
    ui: &mut Ui,
    images: &mut ArtworkStore,
    artwork: Option<&Artwork>,
    size: Vec2,
    tokens: &ThemeTokens,
    sense: Sense,
    shape: ArtworkShape,
    alt: Option<&str>,
) -> Response {
    let (rect, response) = ui.allocate_exact_size(size, sense);
    let painter = ui.painter().clone();
    paint_artwork(&painter, rect, images, ui.ctx(), artwork, tokens, shape);
    if let Some(alt) = alt {
        let alt = alt.to_owned();
        response.widget_info(|| {
            egui::WidgetInfo::labeled(egui::accesskit::Role::Image, true, alt.clone())
        });
    }
    response
}

/// Paints artwork into an already allocated rect.
pub fn paint_artwork(
    painter: &Painter,
    rect: Rect,
    images: &mut ArtworkStore,
    ctx: &egui::Context,
    artwork: Option<&Artwork>,
    tokens: &ThemeTokens,
    shape: ArtworkShape,
) {
    // A circle is drawn in a square, whatever the slot: otherwise it is a pill.
    let rect = match shape {
        ArtworkShape::Square => rect,
        ArtworkShape::Circle => {
            Rect::from_center_size(rect.center(), Vec2::splat(rect.width().min(rect.height())))
        }
    };
    let rect = snap_to_pixels(rect, ctx.pixels_per_point());
    let radius = match shape {
        ArtworkShape::Square => cover_radius(rect),
        ArtworkShape::Circle => rect.width() * 0.5,
    };
    match artwork {
        Some(Artwork { source: ArtworkSource::Generated { seed }, fallback, .. }) => {
            if let Some(fallback) = fallback.as_deref() {
                paint_fallback_cover(painter, rect, images, ctx, fallback, tokens, shape, radius);
            } else {
                paint_generated_art(painter, rect, *seed, tokens, shape);
            }
        }
        Some(Artwork { source: ArtworkSource::Url { url }, fallback, .. }) => {
            let drawn = rect.size();
            // Only a cover that was seen loading fades in, and only once.
            let loaded = egui::Id::unique(("cover-loaded", url));
            match images.texture(ctx, url, [drawn.x, drawn.y]) {
                ArtworkState::Ready { id, width, height } => {
                    let seen = ctx.data(|data| data.get_temp::<bool>(loaded)).is_some();
                    let t = if seen {
                        ctx.animate_bool_with_time(loaded, true, crate::widgets::motion::FADE)
                    } else {
                        1.0
                    };
                    if t < 1.0 {
                        paint_placeholder(painter, rect, tokens, radius, Icon::Album, false);
                        let mut fading = painter.clone();
                        fading.multiply_opacity(t);
                        paint_remote_texture(&fading, rect, id, [width, height], radius, shape);
                    } else {
                        paint_remote_texture(painter, rect, id, [width, height], radius, shape);
                    }
                }
                ArtworkState::Loading => {
                    if !crate::widgets::motion::still(ctx) {
                        ctx.data_mut(|data| data.insert_temp(loaded, true));
                        ctx.animate_bool_with_time(loaded, false, crate::widgets::motion::FADE);
                    }
                    if let Some(fallback) = fallback.as_deref() {
                        paint_fallback_cover(
                            painter, rect, images, ctx, fallback, tokens, shape, radius,
                        );
                    } else {
                        let id = egui::Id::unique(("skeleton-cover", url));
                        Skeleton::quiet(ctx, tokens, id).paint(painter, rect, radius.round() as u8);
                    }
                }
                ArtworkState::Failed => {
                    if let Some(fallback) = fallback.as_deref() {
                        paint_fallback_cover(
                            painter, rect, images, ctx, fallback, tokens, shape, radius,
                        );
                    } else {
                        paint_placeholder(painter, rect, tokens, radius, Icon::Warning, false);
                    }
                }
            }
        }
        None => {
            paint_placeholder(painter, rect, tokens, radius, Icon::Album, false);
        }
    }
    if shape == ArtworkShape::Square {
        crate::widgets::paint::soft_edge(painter, rect, cover_radius(rect), tokens);
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_fallback_cover(
    painter: &Painter,
    rect: Rect,
    images: &mut ArtworkStore,
    ctx: &egui::Context,
    fallback: &ytm_api::CoverFallback,
    tokens: &ThemeTokens,
    shape: ArtworkShape,
    radius: f32,
) {
    let key = format!("{}:{}:{}", fallback.seed, fallback.recap, fallback.title);
    // Match the texture to the physical pixels the picture is drawn at.
    let drawn = rect;
    if let Some((id, width, height)) =
        images.cover_texture(ctx, &key, [drawn.width(), drawn.height()], |width, height| {
            cover_art::draw_cover(fallback, width, height)
        })
    {
        paint_remote_texture(painter, rect, id, [width, height], radius, shape);
    } else {
        paint_generated_art(painter, rect, fallback.seed, tokens, shape);
    }
}

/// Dark backing under cover art, visible only through its one-pixel inset.
const ART_BACKING: Color32 = Color32::from_rgb(18, 11, 26);

fn paint_remote_texture(
    painter: &Painter,
    rect: Rect,
    id: TextureId,
    [width, height]: [u32; 2],
    radius: f32,
    shape: ArtworkShape,
) {
    let radius = radius.round() as u8;
    painter.rect_filled(rect, CornerRadius::same(radius), ART_BACKING);
    let target_ratio = if rect.height() > 0.0 { rect.width() / rect.height() } else { 1.0 };
    let tex_ratio = if height > 0 { width as f32 / height as f32 } else { 1.0 };
    let uv = if tex_ratio > target_ratio {
        let span = (target_ratio / tex_ratio).clamp(0.001, 1.0);
        let min = (1.0 - span) * 0.5;
        Rect::from_min_max(pos2(min, 0.0), pos2(min + span, 1.0))
    } else {
        let span = (tex_ratio / target_ratio).clamp(0.001, 1.0);
        let min = (1.0 - span) * 0.5;
        Rect::from_min_max(pos2(0.0, min), pos2(1.0, min + span))
    };
    // The picture itself is cut round: a clip rect cannot do it.
    let corner = match shape {
        ArtworkShape::Square => CornerRadius::same(radius),
        ArtworkShape::Circle => CornerRadius::same((rect.width() * 0.5).ceil() as u8),
    };
    painter.add(RectShape::filled(rect, corner, Color32::WHITE).with_texture(id, uv));
}

fn paint_placeholder(
    painter: &Painter,
    rect: Rect,
    tokens: &ThemeTokens,
    radius: f32,
    icon: Icon,
    _loading: bool,
) {
    let corner = CornerRadius::same(radius.round() as u8);
    painter.rect_filled(rect, corner, tokens.surface_alt.to_color32());
    let icon_rect =
        Rect::from_center_size(rect.center(), Vec2::splat(rect.width().min(rect.height()) * 0.34));
    let color = muted_text(tokens, tokens.surface_alt.to_color32()).gamma_multiply(0.8);
    paint_icon(painter, icon_rect, icon, color);
}

/// Paints deterministic procedural artwork derived from `seed`.
pub fn paint_generated_art(
    painter: &Painter,
    rect: Rect,
    seed: u64,
    _tokens: &ThemeTokens,
    shape: ArtworkShape,
) {
    let radius = match shape {
        ArtworkShape::Square => cover_radius(rect) as u8,
        ArtworkShape::Circle => (rect.width().min(rect.height()) * 0.5).round() as u8,
    };
    let corner = CornerRadius::same(radius);
    let (base, accent, detail) = palette(seed);
    painter.rect_filled(rect, corner, base);
    let side = rect.width().min(rect.height());
    let inset = match shape {
        ArtworkShape::Square => side * 0.06,
        ArtworkShape::Circle => side * 0.18,
    };
    let inner = rect.shrink(inset);
    let variant = (seed >> 8) % 4;
    match variant {
        0 => {
            // Vinyl / record: disc, grooves and a coloured label.
            let center = inner.center() + vec2(inner.width() * 0.04, inner.height() * 0.06);
            let radius = inner.width().min(inner.height()) * 0.40;
            painter.circle_filled(center, radius, blend(base, Color32::BLACK, 0.55));
            let groove = Stroke::new((radius * 0.045).max(1.0), blend(base, detail, 0.25));
            for ring in [0.82f32, 0.66, 0.52] {
                painter.circle_stroke(center, radius * ring, groove);
            }
            painter.circle_filled(center, radius * 0.34, accent);
            painter.circle_filled(center, radius * 0.08, blend(base, Color32::BLACK, 0.5));
            let sheen = Stroke::new((radius * 0.06).max(1.2), Color32::from_white_alpha(40));
            painter.add(egui::Shape::line(
                (0..12)
                    .map(|i| {
                        let angle = -1.05 + i as f32 * 0.05;
                        center + Vec2::angled(angle) * (radius * 0.74)
                    })
                    .collect(),
                sheen,
            ));
        }
        1 => {
            // Horizon / sunset: sun, layered hills and a band.
            let sun =
                pos2(inner.center().x + inner.width() * 0.14, inner.top() + inner.height() * 0.36);
            painter.circle_filled(sun, inner.width() * 0.23, accent);
            painter.rect_filled(
                Rect::from_min_max(
                    pos2(inner.left(), inner.top() + inner.height() * 0.62),
                    inner.right_bottom(),
                ),
                CornerRadius::same(2),
                blend(base, accent, 0.34),
            );
            let hill = vec![
                pos2(inner.left(), inner.bottom()),
                pos2(inner.left(), inner.top() + inner.height() * 0.70),
                pos2(inner.left() + inner.width() * 0.30, inner.top() + inner.height() * 0.55),
                pos2(inner.left() + inner.width() * 0.58, inner.top() + inner.height() * 0.75),
                pos2(inner.right(), inner.top() + inner.height() * 0.62),
                inner.right_bottom(),
            ];
            painter.add(egui::Shape::convex_polygon(
                hill,
                blend(base, Color32::BLACK, 0.42),
                Stroke::NONE,
            ));
            let detail_wave = vec![
                pos2(inner.left(), inner.top() + inner.height() * 0.80),
                pos2(inner.left() + inner.width() * 0.34, inner.top() + inner.height() * 0.74),
                pos2(inner.left() + inner.width() * 0.66, inner.top() + inner.height() * 0.82),
                pos2(inner.right(), inner.top() + inner.height() * 0.78),
            ];
            painter.add(egui::Shape::line(detail_wave, Stroke::new(2.0, detail)));
        }
        2 => {
            // Abstract geometry: overlapping translucent discs and bars.
            painter.circle_filled(
                pos2(inner.left() + inner.width() * 0.30, inner.top() + inner.height() * 0.34),
                inner.width() * 0.28,
                accent.gamma_multiply(0.88),
            );
            painter.circle_filled(
                pos2(inner.left() + inner.width() * 0.68, inner.top() + inner.height() * 0.56),
                inner.width() * 0.34,
                blend(base, detail, 0.62),
            );
            painter.rect_filled(
                Rect::from_min_size(
                    pos2(inner.left() + inner.width() * 0.12, inner.top() + inner.height() * 0.68),
                    vec2(inner.width() * 0.44, inner.height() * 0.16),
                ),
                CornerRadius::same(3),
                Color32::from_white_alpha(42),
            );
            painter.rect_stroke(
                Rect::from_min_size(
                    pos2(inner.left() + inner.width() * 0.52, inner.top() + inner.height() * 0.10),
                    vec2(inner.width() * 0.36, inner.height() * 0.30),
                ),
                CornerRadius::same(5),
                Stroke::new(1.5, detail),
                StrokeKind::Inside,
            );
        }
        _ => {
            // Waveform / signal stripes.
            for index in 0..7 {
                let t = index as f32 / 6.0;
                let x = inner.left() + inner.width() * (0.10 + 0.80 * t);
                let height = inner.height()
                    * (0.18 + 0.58 * ((index * 37 + (seed as usize % 11)) % 7) as f32 / 6.0);
                let top = inner.center().y - height * 0.5;
                painter.rect_filled(
                    Rect::from_min_size(
                        pos2(x, top),
                        vec2((inner.width() * 0.055).max(2.0), height),
                    ),
                    CornerRadius::same(2),
                    if index % 2 == 0 { accent } else { detail },
                );
            }
            painter.rect_filled(
                Rect::from_min_max(
                    pos2(inner.left(), inner.bottom() - inner.height() * 0.10),
                    inner.right_bottom(),
                ),
                CornerRadius::same(2),
                Color32::from_black_alpha(36),
            );
        }
    }
    painter.rect_stroke(
        rect,
        corner,
        Stroke::new(1.0, Color32::from_black_alpha(36)),
        StrokeKind::Inside,
    );
}

/// Deterministic base/accent/detail palette for generated artwork.
pub fn palette(seed: u64) -> (Color32, Color32, Color32) {
    // Every hue but the violets.
    let pick = |n: u64| {
        let hue = (n % 280) as f32;
        if hue > 235.0 { hue + 80.0 } else { hue }
    };
    let (hue, hue2, hue3) = (pick(seed), pick(seed >> 11), pick(seed >> 23));
    let light = 0.34;
    let base = hsl(hue, 0.48, light);
    let accent = hsl(hue2, 0.68, 0.56);
    let detail = hsl(hue3, 0.55, 0.72);
    (base, accent, detail)
}

fn hsl(hue: f32, saturation: f32, lightness: f32) -> Color32 {
    let hue = hue.rem_euclid(360.0);
    let chroma = (1.0 - (2.0 * lightness - 1.0).abs()) * saturation;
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
    let channel = |value: f32| ((value + m).clamp(0.0, 1.0) * 255.0).round() as u8;
    Color32::from_rgb(channel(r), channel(g), channel(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_palette_is_deterministic_and_theme_aware() {
        assert_eq!(palette(42), palette(42));
        assert_ne!(palette(42), palette(43));
        let (base, accent, detail) = palette(7);
        assert_eq!(hsl(0.0, 1.0, 0.5), Color32::from_rgb(255, 0, 0));
        assert_ne!(base, accent);
        assert_ne!(accent, detail);
    }

    #[test]
    fn fallback_cover_is_drawn_once_and_replaces_a_failed_url() {
        let ctx = egui::Context::default();
        let tokens = ThemeTokens::dark();
        let mut store = ArtworkStore::default();
        let recap = Artwork::fallback(ytm_api::CoverFallback::new("PLrecap_2026", "2026 Recap"));
        for step in 0..2 {
            let mut output = ctx.run_ui(Default::default(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let painter = ui.painter().clone();
                    paint_artwork(
                        &painter,
                        Rect::from_min_size(pos2(0.0, 0.0), Vec2::splat(96.0)),
                        &mut store,
                        ui.ctx(),
                        Some(&recap),
                        &tokens,
                        ArtworkShape::Square,
                    );
                    let _ = step;
                });
            });
            output.textures_delta.clear();
        }
        assert_eq!(store.stats().cover_draws, 1, "fallback cover must be cached");

        let broken = Artwork::url("https://example.com/not-allowed.jpg", 96, 96)
            .with_fallback(ytm_api::CoverFallback::new("PLmix", "Mellow Pop Classics"));
        let mut output = ctx.run_ui(Default::default(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let painter = ui.painter().clone();
                paint_artwork(
                    &painter,
                    Rect::from_min_size(pos2(0.0, 0.0), Vec2::splat(96.0)),
                    &mut store,
                    ui.ctx(),
                    Some(&broken),
                    &tokens,
                    ArtworkShape::Square,
                );
            });
        });
        output.textures_delta.clear();
        assert_eq!(store.stats().cover_draws, 2, "failed URL falls back to a drawn cover");
    }

    #[test]
    fn artwork_show_allocates_requested_size() {
        let ctx = egui::Context::default();
        let tokens = ThemeTokens::dark();
        let mut store = ArtworkStore::default();
        let mut size = None;
        let mut output = ctx.run_ui(Default::default(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let artwork = Artwork::generated(1, 256);
                let response = show_artwork(
                    ui,
                    &mut store,
                    Some(&artwork),
                    vec2(120.0, 120.0),
                    &tokens,
                    Sense::hover(),
                    ArtworkShape::Square,
                    Some("Cover"),
                );
                size = Some(response.rect.size());
            });
        });
        output.textures_delta.clear();
        assert_eq!(size, Some(vec2(120.0, 120.0)));
    }
}

#[cfg(test)]
mod circle_tests {
    use super::*;
    use crate::images::{DecodeLimits, decode_artwork};

    fn png(width: u32, height: u32) -> Vec<u8> {
        let image = image::RgbaImage::from_fn(width, height, |x, y| {
            image::Rgba([(x % 256) as u8, (y % 256) as u8, 120, 255])
        });
        let mut bytes = Vec::new();
        image
            .write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png)
            .expect("png");
        bytes
    }

    #[test]
    fn a_circular_photo_has_no_corners_at_any_scale() {
        for scale in [1.0, 1.25, 1.5] {
            for [width, height] in [[200, 200], [320, 180], [180, 320]] {
                let image =
                    decode_artwork(&png(width, height), [128, 128], &DecodeLimits::default())
                        .expect("decode");
                let size = image.resolution().map(|side| side as u32);
                let ctx = egui::Context::default();
                ctx.set_pixels_per_point(scale);
                let rect = Rect::from_min_size(pos2(10.3, 10.6), Vec2::splat(32.0));
                let mut texture = None;
                let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                    let handle = ui.ctx().load_texture("photo", image.clone(), Default::default());
                    let painter = ui.ctx().layer_painter(egui::LayerId::background());
                    let shape = ArtworkShape::Circle;
                    paint_remote_texture(&painter, rect, handle.id(), size, 16.0, shape);
                    texture = Some(handle);
                });
                let id = texture.expect("texture").id();
                output.textures_delta.clear();
                let primitives = ctx.tessellate(output.shapes, output.pixels_per_point);
                let distances: Vec<f32> = primitives
                    .iter()
                    .filter_map(|clipped| match &clipped.primitive {
                        egui::epaint::Primitive::Mesh(mesh) if mesh.texture_id == id => Some(mesh),
                        _ => None,
                    })
                    .flat_map(|mesh| mesh.vertices.iter())
                    .map(|vertex| vertex.pos.distance(rect.center()))
                    .collect();
                assert!(distances.len() > 16, "{scale} {width}x{height}: {distances:?}");
                // A square picture would reach 21 points out, at its corners.
                assert!(
                    distances.iter().all(|distance| *distance <= 17.5),
                    "{scale} {width}x{height}: {distances:?}"
                );
            }
        }
    }
}
