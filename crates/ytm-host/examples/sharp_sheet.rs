//! Text and cover comparison sheet; run through `tools/sharp-sheet.sh`.
//!
//! `render DIR` writes our painter's sheets (before = legacy text and the old
//! cover path, after) and a page with the same content for a browser to draw.
//! `compose DIR OUT` puts the three side by side, at 1:1 and 4x.

#[path = "../tests/support/soft.rs"]
mod soft;

use std::fmt::Write as _;
use std::path::Path;

use egui::{Color32, ColorImage, FontId, Rect, pos2, vec2};
use ytm_ui::images::{ArtworkStore, DecodeLimits, decode_artwork, target_pixels};
use ytm_ui::theme::ThemeTokens;
use ytm_ui::widgets::artwork::{ArtworkShape, paint_artwork, snap_to_pixels};
use ytm_ui::widgets::fonts::{TextMode, Weight, face};

const WIDTH: f32 = 440.0;
const HEIGHT: f32 = 560.0;
const SCALES: [f32; 3] = [1.0, 1.25, 1.5];
const WHITE: u8 = 255;
const GREY: u8 = 170;

/// x, y, size, CSS weight, grey level, text.
const TEXT: &[(f32, f32, f32, u16, u8, &str)] = &[
    (72.0, 14.0, 14.0, 500, WHITE, "Liked Music"),
    (72.0, 34.0, 12.0, 400, GREY, "Playlist • 100 songs"),
    (72.0, 70.0, 14.0, 500, WHITE, "Illumination (Extended Mix)"),
    (72.0, 90.0, 12.0, 400, GREY, "Kitty Valley, Ällo Ρ Жж • 3:47"),
    (10.0, 122.0, 32.0, 700, WHITE, "Your library"),
    (10.0, 168.0, 24.0, 700, WHITE, "Quick picks"),
    (10.0, 204.0, 18.0, 600, WHITE, "Recently played"),
    (10.0, 232.0, 11.0, 400, GREY, "11 Minimum illicit rhythm 0123456789"),
    (10.0, 250.0, 12.0, 400, GREY, "12 Minimum illicit rhythm 0123456789"),
    (10.0, 269.0, 13.0, 400, GREY, "13 Minimum illicit rhythm 0123456789"),
    (10.0, 289.0, 14.0, 400, WHITE, "14 Minimum illicit rhythm 0123456789"),
    (10.0, 311.0, 16.0, 400, WHITE, "16 Minimum illicit rhythm 01234"),
    (10.0, 335.0, 20.0, 400, GREY, "20 Minimum illicit rhythm"),
    (10.0, 364.0, 14.0, 500, 0, "Home  Explore  Library"),
];
/// The white chip behind the black text.
const CHIP: [f32; 4] = [6.0, 362.0, 180.0, 22.0];
/// x, y, width, height of each picture, and which source it shows.
const COVERS: &[([f32; 4], usize)] = &[
    ([10.0, 10.0, 48.0, 48.0], 0),
    ([10.0, 66.0, 48.0, 48.0], 1),
    ([10.0, 400.0, 150.0, 150.0], 0),
    ([170.0, 400.0, 150.0, 150.0], 1),
    ([330.0, 400.0, 74.0, 74.0], 0),
];

fn weight(css: u16) -> Option<Weight> {
    match css {
        500 => Some(Weight::Medium),
        600 => Some(Weight::SemiBold),
        700 => Some(Weight::Bold),
        _ => None,
    }
}

/// Synthetic pictures with fine detail: rings, one-pixel lines and hard edges.
/// A square album cover and a 16:9 video thumbnail.
fn sources() -> [image::RgbImage; 2] {
    let picture = |w: u32, h: u32| {
        image::RgbImage::from_fn(w, h, |x, y| {
            let (dx, dy) = (x as f32 - w as f32 * 0.5, y as f32 - h as f32 * 0.5);
            let rings = ((dx * dx + dy * dy) * 0.004).sin() > 0.0;
            if y < h / 6 {
                let line = (x / 7 + y / 3) % 2 == 0;
                image::Rgb(if line { [250, 250, 250] } else { [20, 20, 20] })
            } else if x < w / 4 {
                image::Rgb(if (x + y) % 24 < 4 { [255, 210, 0] } else { [120, 0, 40] })
            } else if dx.abs() + dy.abs() < h as f32 * 0.3 {
                image::Rgb([230, 40, 60])
            } else {
                image::Rgb(if rings { [40, 170, 220] } else { [10, 30, 70] })
            }
        })
    };
    [picture(544, 544), picture(640, 360)]
}

fn jpeg(picture: &image::RgbImage) -> Vec<u8> {
    let mut bytes = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, 90)
        .encode_image(picture)
        .expect("jpeg");
    bytes
}

/// The decode as it was: the whole picture kept, Catmull-Rom.
fn old_decode(bytes: &[u8], target: [u32; 2]) -> ColorImage {
    let decoded = image::load_from_memory(bytes).expect("decode");
    let grow = (target[0] as f32 / decoded.width() as f32)
        .max(target[1] as f32 / decoded.height() as f32)
        .min(1.0);
    let side = |v: u32| (v as f32 * grow).round() as u32;
    let (w, h) = (side(decoded.width()), side(decoded.height()));
    let rgba = decoded.resize_exact(w, h, image::imageops::FilterType::CatmullRom).into_rgba8();
    ColorImage::from_rgba_unmultiplied([w as usize, h as usize], rgba.as_raw())
}

fn render(mode: TextMode, scale: f32) -> ColorImage {
    let size = [(WIDTH * scale) as usize, (HEIGHT * scale) as usize];
    let files = sources().map(|picture| jpeg(&picture));
    let tokens = ThemeTokens::dark();
    let mut store = ArtworkStore::with_fetcher(std::sync::Arc::new(NoFetch), None);
    let mut old: Vec<Option<egui::TextureHandle>> = vec![None; COVERS.len()];
    let (_, image) = soft::frame(mode, scale, size, |ui| {
        let ctx = ui.ctx().clone();
        let painter = ui.ctx().layer_painter(egui::LayerId::background());
        painter.rect_filled(ui.ctx().content_rect(), 0.0, Color32::BLACK);
        let [x, y, w, h] = CHIP;
        painter.rect_filled(Rect::from_min_size(pos2(x, y), vec2(w, h)), 11.0, Color32::WHITE);
        for &(x, y, size, css, grey, text) in TEXT {
            let family =
                weight(css).map_or(egui::FontFamily::Proportional, |weight| face(&ctx, weight));
            painter.text(
                pos2(x, y),
                egui::Align2::LEFT_TOP,
                text,
                FontId::new(size, family),
                Color32::from_gray(grey),
            );
        }
        for (at, &([x, y, w, h], source)) in COVERS.iter().enumerate() {
            let rect = Rect::from_min_size(pos2(x, y), vec2(w, h));
            if mode == TextMode::Legacy {
                // As it was: decoded for two points less than it was drawn at.
                let target = target_pixels([w - 2.0, h - 2.0], scale);
                let handle = old[at].get_or_insert_with(|| {
                    ctx.load_texture(
                        format!("old-{at}"),
                        old_decode(&files[source], target),
                        egui::TextureOptions::LINEAR,
                    )
                });
                let [tw, th] = handle.resolution();
                let span = (th as f32 / tw as f32).min(1.0);
                let uv = Rect::from_min_max(
                    pos2((1.0 - span) * 0.5, 0.0),
                    pos2((1.0 + span) * 0.5, 1.0),
                );
                painter.add(
                    egui::epaint::RectShape::filled(rect, 6.0, Color32::WHITE)
                        .with_texture(handle.id(), uv),
                );
            } else {
                let url = format!("https://i.ytimg.com/vi/sheet{source}-{w}/a.jpg");
                let drawn = snap_to_pixels(rect, scale).size();
                let target = target_pixels([drawn.x, drawn.y], scale);
                let picture = decode_artwork(&files[source], target, &DecodeLimits::default())
                    .expect("decode");
                store.preload(&ctx, &url, picture);
                let art = ytm_api::Artwork::url(url, 544, 544);
                paint_artwork(
                    &painter,
                    rect,
                    &mut store,
                    &ctx,
                    Some(&art),
                    &tokens,
                    ArtworkShape::Square,
                );
            }
        }
    });
    image
}

struct NoFetch;

impl ytm_ui::images::ArtworkFetcher for NoFetch {
    fn fetch(&self, _: &str, _: usize) -> Result<Vec<u8>, ytm_ui::images::ImageError> {
        Err(ytm_ui::images::ImageError::Http("offline".into()))
    }
}

fn page(fonts: &Path) -> String {
    let mut html = String::from("<!doctype html><meta charset=utf-8><style>\n");
    for (css, name) in [(400, "Regular"), (500, "Medium"), (600, "SemiBold"), (700, "Bold")] {
        let _ = writeln!(
            html,
            "@font-face{{font-family:S;font-weight:{css};src:url('file://{}/Inter-{name}.ttf')}}",
            fonts.display()
        );
    }
    html.push_str(
        "body{margin:0;background:#000;font-family:S}div,img{position:absolute;white-space:pre}\n\
         img{object-fit:cover;border-radius:6px}</style>\n",
    );
    let [x, y, w, h] = CHIP;
    let _ = writeln!(
        html,
        "<div style='left:{x}px;top:{y}px;width:{w}px;height:{h}px;background:#fff;border-radius:11px'></div>"
    );
    for &(x, y, size, css, grey, text) in TEXT {
        let _ = writeln!(
            html,
            "<div style='left:{x}px;top:{y}px;font-size:{size}px;font-weight:{css};color:rgb({grey},{grey},{grey})'>{text}</div>"
        );
    }
    for &([x, y, w, h], source) in COVERS {
        let _ = writeln!(
            html,
            "<img src='source{source}.jpg' style='left:{x}px;top:{y}px;width:{w}px;height:{h}px'>"
        );
    }
    html
}

fn save(image: &image::RgbImage, path: &Path) {
    image.save(path).expect("write png");
}

fn to_rgb(image: &ColorImage) -> image::RgbImage {
    let [w, h] = image.resolution();
    image::RgbImage::from_fn(w as u32, h as u32, |x, y| {
        let p = image[(x as usize, y as usize)];
        image::Rgb([p.r(), p.g(), p.b()])
    })
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["render", dir] => {
            let dir = Path::new(dir);
            std::fs::create_dir_all(dir).expect("dir");
            let fonts = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/fonts");
            std::fs::write(dir.join("reference.html"), page(&fonts)).expect("html");
            for (at, picture) in sources().iter().enumerate() {
                std::fs::write(dir.join(format!("source{at}.jpg")), jpeg(picture)).expect("jpg");
            }
            for scale in SCALES {
                let percent = (scale * 100.0) as u32;
                for (name, mode) in [("before", TextMode::Legacy), ("after", TextMode::Sharp)] {
                    let path = dir.join(format!("{name}-{percent}.png"));
                    save(&to_rgb(&render(mode, scale)), &path);
                    println!(
                        "{} ({})",
                        path.display(),
                        ytm_ui::widgets::fonts::describe_text_mode()
                    );
                }
            }
        }
        ["compose", dir] => {
            let dir = Path::new(dir);
            for scale in SCALES {
                let percent = (scale * 100.0) as u32;
                let parts = ["before", "after", "reference"].map(|name| {
                    image::open(dir.join(format!("{name}-{percent}.png"))).expect("part").to_rgb8()
                });
                let (w, h) = parts[0].dimensions();
                let mut sheet = image::RgbImage::from_pixel(w * 3 + 16, h, image::Rgb([90, 0, 90]));
                for (at, part) in parts.iter().enumerate() {
                    image::imageops::replace(&mut sheet, part, i64::from((w + 8) * at as u32), 0);
                }
                save(&sheet, &dir.join(format!("side-{percent}.png")));
                // 4x: the sidebar rows, the small sizes and a large cover.
                for (crop, [x, y, cw, ch]) in [
                    ("rows", [0.0, 0.0, 230.0, 118.0]),
                    ("sizes", [0.0, 228.0, 230.0, 160.0]),
                    ("cover", [10.0, 400.0, 100.0, 100.0]),
                ] {
                    let p = |v: f32| (v * scale) as u32;
                    let (cw, ch) = (p(cw), p(ch));
                    let mut big =
                        image::RgbImage::from_pixel(cw * 12 + 32, ch * 4, image::Rgb([90, 0, 90]));
                    for (at, part) in parts.iter().enumerate() {
                        let piece = image::imageops::crop_imm(part, p(x), p(y), cw, ch).to_image();
                        let piece = image::imageops::resize(
                            &piece,
                            cw * 4,
                            ch * 4,
                            image::imageops::FilterType::Nearest,
                        );
                        let left = i64::from((cw * 4 + 16) * at as u32);
                        image::imageops::replace(&mut big, &piece, left, 0);
                    }
                    save(&big, &dir.join(format!("4x-{crop}-{percent}.png")));
                }
            }
        }
        _ => eprintln!("usage: sharp_sheet render|compose DIR"),
    }
}
