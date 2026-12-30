//! A software copy of the D3D11 painter: the same meshes, linear sampling,
//! text curve and gamma-space blending (no dither), so that what Windows draws
//! can be looked at and measured where there is no Direct3D. Shared by
//! `tests/sharp.rs` and `examples/sharp_sheet.rs`.

use std::collections::HashMap;

use egui::epaint::{ImageData, Primitive, Vertex};
use egui::{ColorImage, Context, FullOutput, TextureId};

#[derive(Default)]
pub struct Soft {
    textures: HashMap<TextureId, ColorImage>,
}

impl Soft {
    pub fn update(&mut self, out: &mut FullOutput) {
        for (id, deltas) in &out.textures_delta.set {
            for delta in deltas {
                let ImageData::Color(image) = &delta.image;
                match delta.pos {
                    None => {
                        self.textures.insert(*id, image.as_ref().clone());
                    }
                    Some([x, y]) => {
                        let target = self.textures.get_mut(id).expect("texture");
                        for row in 0..image.resolution()[1] {
                            for col in 0..image.resolution()[0] {
                                target[(x + col, y + row)] = image[(col, row)];
                            }
                        }
                    }
                }
            }
        }
        out.textures_delta.clear();
    }

    /// The frame over black, as opaque pixels.
    pub fn render(
        &self,
        ctx: &Context,
        out: FullOutput,
        [width, height]: [usize; 2],
    ) -> ColorImage {
        let ppp = out.pixels_per_point;
        let mut target = vec![[0.0f32; 3]; width * height];
        for clipped in ctx.tessellate(out.shapes, ppp) {
            let Primitive::Mesh(mesh) = clipped.primitive else { continue };
            let Some(texture) = self.textures.get(&mesh.texture_id) else { continue };
            let text = mesh.texture_id == TextureId::default() && ytm_host::text_correction();
            let clip = clipped.clip_rect;
            let left = (clip.min.x * ppp).round().max(0.0) as usize;
            let top = (clip.min.y * ppp).round().max(0.0) as usize;
            let right = ((clip.max.x * ppp).round().max(0.0) as usize).min(width);
            let bottom = ((clip.max.y * ppp).round().max(0.0) as usize).min(height);
            for tri in mesh.indices.as_chunks::<3>().0 {
                let mut v: [Vertex; 3] = std::array::from_fn(|i| mesh.vertices[tri[i] as usize]);
                for vertex in &mut v {
                    vertex.pos = (vertex.pos.to_vec2() * ppp).to_pos2();
                }
                let edge = |a: egui::Pos2, b: egui::Pos2, x: f32, y: f32| {
                    (b.x - a.x) * (y - a.y) - (b.y - a.y) * (x - a.x)
                };
                let mut area = edge(v[0].pos, v[1].pos, v[2].pos.x, v[2].pos.y);
                if area < 0.0 {
                    v.swap(1, 2);
                    area = -area;
                }
                if area <= 0.0 {
                    continue;
                }
                let xs = v.map(|v| v.pos.x);
                let ys = v.map(|v| v.pos.y);
                let from = |values: [f32; 3], least: usize| {
                    (values.into_iter().fold(f32::MAX, f32::min).floor().max(0.0) as usize)
                        .max(least)
                };
                let to = |values: [f32; 3], most: usize| {
                    (values.into_iter().fold(f32::MIN, f32::max).ceil().max(0.0) as usize).min(most)
                };
                for y in from(ys, top)..to(ys, bottom) {
                    for x in from(xs, left)..to(xs, right) {
                        let (cx, cy) = (x as f32 + 0.5, y as f32 + 0.5);
                        let mut w = [0.0; 3];
                        let mut inside = true;
                        for i in 0..3 {
                            let (a, b) = (v[(i + 1) % 3].pos, v[(i + 2) % 3].pos);
                            let value = edge(a, b, cx, cy);
                            // Top-left rule: a shared edge is drawn once.
                            let top_left = (a.y == b.y && b.x > a.x) || b.y < a.y;
                            inside &= value > 0.0 || (value == 0.0 && top_left);
                            w[i] = value / area;
                        }
                        if !inside {
                            continue;
                        }
                        let mix = |f: &dyn Fn(&Vertex) -> f32| {
                            w[0] * f(&v[0]) + w[1] * f(&v[1]) + w[2] * f(&v[2])
                        };
                        let t = sample(texture, mix(&|v| v.uv.x), mix(&|v| v.uv.y));
                        let color: [f32; 4] = std::array::from_fn(|c| {
                            mix(&|v| f32::from(v.color.to_array()[c])) / 255.0
                        });
                        let mut src: [f32; 4] = std::array::from_fn(|c| color[c] * t[c]);
                        if text && (0..3).all(|c| (t[c] - t[3]).abs() < 0.002) {
                            let straight = std::array::from_fn(|c| color[c] / color[3].max(0.004));
                            let a = ytm_host::text_curve::alpha(t[3], straight);
                            src = std::array::from_fn(|c| color[c] * a);
                        }
                        let pixel = &mut target[y * width + x];
                        for c in 0..3 {
                            pixel[c] = (src[c] + pixel[c] * (1.0 - src[3])).clamp(0.0, 1.0);
                        }
                    }
                }
            }
        }
        let pixels = target
            .into_iter()
            .map(|p| {
                let [r, g, b] = p.map(|v| (v * 255.0).round() as u8);
                egui::Color32::from_rgb(r, g, b)
            })
            .collect();
        ColorImage::new([width, height], pixels)
    }
}

/// Bilinear, clamped, like the painter's sampler.
fn sample(image: &ColorImage, u: f32, v: f32) -> [f32; 4] {
    let [w, h] = image.resolution();
    let x = u * w as f32 - 0.5;
    let y = v * h as f32 - 0.5;
    let (x0, y0) = (x.floor(), y.floor());
    let (fx, fy) = (x - x0, y - y0);
    let at = |dx: f32, dy: f32| {
        let x = (x0 + dx).clamp(0.0, (w - 1) as f32) as usize;
        let y = (y0 + dy).clamp(0.0, (h - 1) as f32) as usize;
        image[(x, y)].to_array().map(|c| f32::from(c) / 255.0)
    };
    let (a, b, c, d) = (at(0.0, 0.0), at(1.0, 0.0), at(0.0, 1.0), at(1.0, 1.0));
    std::array::from_fn(|i| {
        let top = a[i] + (b[i] - a[i]) * fx;
        let bottom = c[i] + (d[i] - c[i]) * fx;
        top + (bottom - top) * fy
    })
}

/// A context set up as the app sets up its own, in `mode`, and one frame of
/// `add` rendered at `scale` into `size` physical pixels.
pub fn frame(
    mode: ytm_ui::widgets::fonts::TextMode,
    scale: f32,
    size: [usize; 2],
    mut add: impl FnMut(&mut egui::Ui),
) -> (Context, ColorImage) {
    ytm_ui::widgets::fonts::set_text_mode(mode, true);
    ytm_host::set_text_correction(mode == ytm_ui::widgets::fonts::TextMode::Sharp);
    let ctx = Context::default();
    ytm_ui::widgets::fonts::install_app_fonts(&ctx);
    ytm_ui::widgets::fonts::configure_text_options(&ctx);
    let tokens = ytm_ui::theme::ThemeTokens::dark();
    tokens.apply_egui(&ctx);
    ctx.set_pixels_per_point(scale);
    let mut soft = Soft::default();
    let points = egui::vec2(size[0] as f32, size[1] as f32) / scale;
    let mut last = None;
    for _ in 0..3 {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, points)),
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| add(ui));
        soft.update(&mut out);
        last = Some(out);
    }
    let image = soft.render(&ctx, last.expect("a frame"), size);
    (ctx, image)
}
