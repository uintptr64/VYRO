//! Renders text and a cover at the display scales Windows offers, with a CPU
//! copy of the Direct3D shader (texel x vertex colour, premultiplied, blended
//! in gamma space, bilinear sampling), and measures the result.
//!
//! `YTMD_SHARP_SHOTS=<dir>` also writes the pictures.

use std::collections::HashMap;
use std::sync::Arc;

use egui::{Color32, ColorImage, Context, TextureId, epaint::ImageData, pos2, vec2};
use ytm_core::{Album, PlayerState, Track, VideoState};
use ytm_ui::ThemeTokens;
use ytm_ui::images::{ArtworkFetcher, ArtworkState, ArtworkStore, ImageError};
use ytm_ui::view_model::ViewModel;
use ytm_ui::widgets::now_card::show_now_card;
use ytm_ui::widgets::player_bar::{PlayerBarState, show_player_bar};
use ytm_ui::widgets::playing::{animate, host_animates, paint_playing, set_playing};

/// The "cover": sharp vertical bands, sampled exactly at any size.
fn cover(side: u32) -> image::RgbImage {
    image::RgbImage::from_fn(side, side, |x, _| {
        let lit = (0..16)
            .filter(|s| ((x as f32 + (*s as f32 + 0.5) / 16.0) / side as f32 * 100.0) % 1.0 < 0.5)
            .count();
        image::Rgb([20 + (lit * 210 / 16) as u8; 3])
    })
}

/// Serves the cover at the size the address asks for.
struct Sized;

impl ArtworkFetcher for Sized {
    fn fetch(&self, url: &str, _max: usize) -> Result<Vec<u8>, ImageError> {
        let side: u32 = url
            .split("=w")
            .nth(1)
            .and_then(|rest| rest.split('-').next())
            .and_then(|w| w.parse().ok())
            .expect("sized address");
        let mut png = std::io::Cursor::new(Vec::new());
        cover(side).write_to(&mut png, image::ImageFormat::Png).expect("png");
        Ok(png.into_inner())
    }
}

struct Picture {
    size: [usize; 2],
    pixels: Vec<[f32; 4]>,
}

/// Takes a frame's texture uploads.
fn apply(textures: &mut HashMap<TextureId, ColorImage>, changes: &mut egui::TexturesDelta) {
    for (id, deltas) in std::mem::take(&mut changes.set) {
        for delta in deltas {
            let ImageData::Color(new) = &delta.image;
            let Some(at) = delta.pos else {
                textures.insert(id, (**new).clone());
                continue;
            };
            let old = textures.get_mut(&id).expect("partial update of a known texture");
            for y in 0..new.height() {
                for x in 0..new.width() {
                    old[(at[0] + x, at[1] + y)] = new[(x, y)];
                }
            }
        }
    }
    changes.clear();
}

/// One frame of `draw` at `scale`, rasterised like the GPU would.
fn render(
    ctx: &Context,
    textures: &mut HashMap<TextureId, ColorImage>,
    scale: f32,
    points: egui::Vec2,
    time: f64,
    mut draw: impl FnMut(&mut egui::Ui),
) -> Picture {
    ctx.set_pixels_per_point(scale);
    let input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, points)),
        max_texture_side: Some(2048),
        time: Some(time),
        ..Default::default()
    };
    let mut output = None;
    for _ in 0..3 {
        let mut out = ctx.run_ui(input.clone(), &mut draw);
        apply(textures, &mut out.textures_delta);
        output = Some(out);
    }
    let output = output.expect("a frame");
    let ppp = output.pixels_per_point;
    assert!((ppp - scale).abs() < 0.001, "{ppp} != {scale}");
    let size = [(points.x * ppp).round() as usize, (points.y * ppp).round() as usize];
    let mut pixels = vec![[0.0, 0.0, 0.0, 255.0]; size[0] * size[1]];
    let primitives = ctx.tessellate(output.shapes, ppp);
    raster(textures, &primitives, ppp, size, &mut pixels, None);
    Picture { size, pixels }
}

/// Draws triangles over `pixels`; `areas` are scissor rectangles that do not
/// overlap.
fn raster(
    textures: &HashMap<TextureId, ColorImage>,
    primitives: &[egui::ClippedPrimitive],
    ppp: f32,
    size: [usize; 2],
    pixels: &mut [[f32; 4]],
    areas: Option<&[[i32; 4]]>,
) {
    for clipped in primitives {
        let egui::epaint::Primitive::Mesh(mesh) = &clipped.primitive else { continue };
        let texture = &textures[&mesh.texture_id];
        let [tw, th] = texture.resolution();
        let texel = |x: f32, y: f32| {
            let x = (x.max(0.0) as usize).min(tw - 1);
            let y = (y.max(0.0) as usize).min(th - 1);
            texture[(x, y)].to_array().map(f32::from)
        };
        let clip = clipped.clip_rect;
        for triangle in mesh.indices.chunks(3) {
            let v = [0, 1, 2].map(|i| mesh.vertices[triangle[i] as usize]);
            let p = v.map(|v| (v.pos.to_vec2() * ppp).to_pos2());
            let area = (p[1] - p[0]).x * (p[2] - p[0]).y - (p[1] - p[0]).y * (p[2] - p[0]).x;
            if area.abs() < 1e-6 {
                continue;
            }
            let bounds = egui::Rect::from_points(&p)
                .intersect(egui::Rect::from_min_max(
                    pos2(clip.min.x * ppp, clip.min.y * ppp),
                    pos2(clip.max.x * ppp, clip.max.y * ppp),
                ))
                .intersect(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    vec2(size[0] as f32, size[1] as f32),
                ));
            for y in bounds.min.y.floor() as usize..bounds.max.y.ceil().max(0.0) as usize {
                for x in bounds.min.x.floor() as usize..bounds.max.x.ceil().max(0.0) as usize {
                    let c = pos2(x as f32 + 0.5, y as f32 + 0.5);
                    let outside = areas.is_some_and(|areas| {
                        let (x, y) = (x as i32, y as i32);
                        !areas.iter().any(|a| x >= a[0] && y >= a[1] && x < a[2] && y < a[3])
                    });
                    if outside || x >= size[0] || y >= size[1] || !bounds.contains(c) {
                        continue;
                    }
                    let edge = |a: egui::Pos2, b: egui::Pos2| {
                        ((b - a).x * (c - a).y - (b - a).y * (c - a).x) / area
                    };
                    let w = [edge(p[1], p[2]), edge(p[2], p[0]), edge(p[0], p[1])];
                    if w.iter().any(|w| *w < -1e-4) {
                        continue;
                    }
                    let mix = |f: &dyn Fn(usize) -> f32| w[0] * f(0) + w[1] * f(1) + w[2] * f(2);
                    let tx = mix(&|i| v[i].uv.x) * tw as f32 - 0.5;
                    let ty = mix(&|i| v[i].uv.y) * th as f32 - 0.5;
                    let (fx, fy) = (tx - tx.floor(), ty - ty.floor());
                    let (tx, ty) = (tx.floor(), ty.floor());
                    let quad = [
                        texel(tx, ty),
                        texel(tx + 1.0, ty),
                        texel(tx, ty + 1.0),
                        texel(tx + 1.0, ty + 1.0),
                    ];
                    let source: [f32; 4] = std::array::from_fn(|k| {
                        let top = quad[0][k] * (1.0 - fx) + quad[1][k] * fx;
                        let low = quad[2][k] * (1.0 - fx) + quad[3][k] * fx;
                        let colour = mix(&|i| f32::from(v[i].color.to_array()[k]));
                        (top * (1.0 - fy) + low * fy) * colour / 255.0
                    });
                    let target = &mut pixels[y * size[0] + x];
                    let keep = 1.0 - source[3] / 255.0;
                    for k in 0..3 {
                        target[k] = source[k] + target[k] * keep;
                    }
                }
            }
        }
    }
}

impl Picture {
    fn save(&self, name: &str) {
        let Some(dir) = std::env::var_os("YTMD_SHARP_SHOTS") else { return };
        std::fs::create_dir_all(&dir).expect("shot directory");
        self.save_to(std::path::Path::new(&dir).join(name));
    }

    fn save_to(&self, path: impl AsRef<std::path::Path>) {
        let out = image::RgbImage::from_fn(self.size[0] as u32, self.size[1] as u32, |x, y| {
            let p = self.pixels[y as usize * self.size[0] + x as usize];
            image::Rgb([p[0], p[1], p[2]].map(|v| v.round().clamp(0.0, 255.0) as u8))
        });
        out.save(path).expect("shot");
    }

    /// Mean difference from the cover drawn at exactly these pixels.
    fn error(&self) -> f32 {
        let side = self.size[0] as u32;
        let reference = cover(side);
        let (from, to) = (20, side - 20);
        let sum: f32 = (from..to)
            .flat_map(|y| (from..to).map(move |x| (x, y)))
            .map(|(x, y)| {
                let shown = self.pixels[(y * side + x) as usize][0];
                (shown - f32::from(reference.get_pixel(x, y)[0])).abs()
            })
            .sum();
        sum / ((to - from) * (to - from)) as f32
    }
}

const SCALES: [f32; 4] = [1.0, 1.25, 1.5, 2.0];

#[test]
fn a_cover_is_fetched_at_the_size_it_is_drawn() {
    for scale in SCALES {
        let mut errors = Vec::new();
        // The second host's addresses are left alone: the picture before the
        // size was raised.
        for (name, host) in [("after", "lh3.googleusercontent.com"), ("before", "i.ytimg.com")] {
            let url = format!("https://{host}/cover=w240-h240-l90-rj");
            let ctx = Context::default();
            let mut store = ArtworkStore::with_fetcher(Arc::new(Sized), None);
            let mut textures = HashMap::new();
            let side = 256.0;
            ctx.set_pixels_per_point(scale);
            for _ in 0..500 {
                let mut frame = ctx.run_ui(Default::default(), |_| {});
                apply(&mut textures, &mut frame.textures_delta);
                if let ArtworkState::Ready { .. } = store.texture(&ctx, &url, [side, side]) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            let draw = |ui: &mut egui::Ui| {
                let ArtworkState::Ready { id, .. } = store.texture(ui.ctx(), &url, [side, side])
                else {
                    return;
                };
                let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(side, side));
                let uv = egui::Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
                ui.painter().image(id, rect, uv, Color32::WHITE);
            };
            // Uploads made since the last frame.
            apply(&mut textures, &mut ctx.tex_manager().write().take_delta());
            let picture = render(&ctx, &mut textures, scale, vec2(side, side), 0.0, draw);
            picture.save(&format!("cover-{}-{name}.png", (scale * 100.0) as u32));
            errors.push(picture.error());
        }
        // Every scale draws this cover larger than the 240 pixels the parser
        // asked for.
        println!("cover scale={scale} error after={:.1} before={:.1}", errors[0], errors[1]);
        assert!(errors[0] < errors[1] * 0.8, "{scale}: {errors:?}");
    }
}

/// `YTMD_SHARP_FONT=<file.ttf>` draws the pictures with that face instead.
#[test]
fn text_pictures() {
    let face = std::env::var_os("YTMD_SHARP_FONT").map(|p| std::fs::read(p).expect("font file"));
    let variants = [("after", false, true), ("binned", true, true), ("unhinted", false, false)];
    for scale in SCALES {
        for (name, binned, hinted) in variants {
            let ctx = Context::default();
            ytm_ui::widgets::fonts::install_app_fonts(&ctx);
            if let Some(bytes) = face.clone() {
                ctx.add_font(egui::epaint::text::FontInsert::new(
                    "sharp-face",
                    egui::FontData::from_owned(bytes),
                    vec![egui::epaint::text::InsertFontFamily {
                        family: egui::FontFamily::Proportional,
                        priority: egui::epaint::text::FontPriority::Highest,
                    }],
                ));
            }
            ThemeTokens::dark().apply_egui(&ctx);
            ctx.all_styles_mut(|style| {
                style.visuals.text_options.subpixel_binning = binned;
                style.visuals.text_options.font_hinting = hinted;
            });
            let picture = render(&ctx, &mut HashMap::new(), scale, vec2(420.0, 150.0), 0.0, |ui| {
                ui.painter().rect_filled(ui.max_rect(), 0.0, ui.visuals().panel_fill);
                for (size, text) in [
                    (30.0, "Silence Kills"),
                    (20.0, "Listen again: illumination 0123456789"),
                    (15.0, "Song title with minimum width, Il1 rn m"),
                    (13.0, "Album • Scrim • Magdalena Bay • 3:45"),
                    (12.0, "Remixes Deluxe, 73K views"),
                ] {
                    ui.label(egui::RichText::new(text).size(size));
                }
            });
            picture.save(&format!("text-{}-{name}.png", (scale * 100.0) as u32));
        }
    }
}

/// Pictures of the playing-song card and the bars; `YTMD_SHARP_SHOTS` only.
#[test]
fn card_and_bar_pictures() {
    let app = |album: bool| {
        let tokens = ThemeTokens::dark();
        let mut vm = ViewModel::new(tokens);
        let mut track = Track::placeholder("song");
        track.title = "Silence Kills".into();
        track.author = "MRJay".into();
        track.channel_id = "UC1".into();
        track.duration_seconds = 195;
        track.album = album.then(|| Album { id: "MPREb_1".into(), text: "Tokyo 4AM".into() });
        vm.player.state = PlayerState {
            track_state: VideoState::Paused,
            track: Some(track),
            ..Default::default()
        };
        vm
    };
    let cards = [
        ("card", true, 1.0, 1100.0),
        ("card-no-album", false, 1.0, 1100.0),
        ("card-150", true, 1.5, 1100.0),
        ("card-narrow-360", true, 1.0, 360.0),
        ("card-smallest-156", true, 1.0, 156.0),
    ];
    for (name, album, scale, width) in cards {
        let ctx = Context::default();
        ytm_ui::widgets::fonts::install_app_fonts(&ctx);
        let vm = app(album);
        vm.theme.apply_egui(&ctx);
        let mut bar = PlayerBarState::new();
        bar.card.open();
        let picture = render(&ctx, &mut HashMap::new(), scale, vec2(width, 360.0), 1.0, |ui| {
            ui.painter().rect_filled(ui.max_rect(), 0.0, ui.visuals().panel_fill);
            ui.add_space(ui.available_height() - 90.0);
            let _ = show_player_bar(ui, &vm.player, &vm.theme, &mut bar);
            let _ = show_now_card(ui, &vm, &vm.theme, &mut bar);
        });
        picture.save(&format!("{name}.png"));
    }
    for (name, playing, time) in [
        ("bars-1", true, 1.0),
        ("bars-2", true, 1.25),
        ("bars-3", true, 1.5),
        ("bars-paused", false, 1.0),
    ] {
        let ctx = Context::default();
        let picture = render(&ctx, &mut HashMap::new(), 4.0, vec2(24.0, 24.0), time, |ui| {
            set_playing(ui.ctx(), playing);
            ui.painter().rect_filled(ui.max_rect(), 0.0, Color32::BLACK);
            paint_playing(ui.painter(), ui.max_rect(), Color32::WHITE);
        });
        picture.save(&format!("{name}.png"));
    }
}

/// Glyphs on a page: plain, under a see-through overlay, under text, cut off by
/// a clip rectangle, and one scrolled out of sight.
fn glyphs(ui: &mut egui::Ui, playing: bool) {
    set_playing(ui.ctx(), playing);
    ui.painter().rect_filled(ui.max_rect(), 0.0, ui.visuals().panel_fill);
    ui.label("A page with text around the bars");
    let glyph = |x: f32, y: f32| egui::Rect::from_min_size(pos2(x, y), vec2(24.0, 24.0));
    for at in [glyph(20.3, 40.7), glyph(90.0, 40.0), glyph(96.0, 44.0), glyph(160.0, 40.0)] {
        paint_playing(ui.painter(), at, Color32::WHITE);
    }
    let mut clipped = ui.painter().clone();
    clipped.set_clip_rect(egui::Rect::from_min_size(pos2(200.0, 40.0), vec2(30.0, 14.0)));
    paint_playing(&clipped, glyph(210.0, 40.0), Color32::RED);
    paint_playing(ui.painter(), glyph(20.0, -100.0), Color32::RED);
    let over = egui::Rect::from_min_size(pos2(12.0, 52.0), vec2(30.0, 30.0));
    ui.painter().rect_filled(over, 6.0, Color32::from_black_alpha(120));
    let font = egui::FontId::proportional(18.0);
    ui.painter().text(pos2(170.0, 52.0), egui::Align2::CENTER_CENTER, "Ag", font, Color32::YELLOW);
}

/// The host's ticks, drawn into two buffers as a flip chain holds them, must
/// look like whole frames of the UI, pixel for pixel.
#[test]
fn ticks_match_whole_frames_at_every_scale() {
    use ytm_host::animate::{self as host, Age, BUFFERS};
    let points = vec2(260.0, 100.0);
    for scale in SCALES {
        // The host's context, and one that only ever paints whole frames.
        let (ctx, whole) = (Context::default(), Context::default());
        let mut textures = HashMap::new();
        let mut whole_textures = HashMap::new();
        for c in [&ctx, &whole] {
            ytm_ui::widgets::fonts::install_app_fonts(c);
            ThemeTokens::dark().apply_egui(c);
        }
        host_animates(&ctx);
        let size = [(points.x * scale).round() as usize, (points.y * scale).round() as usize];
        let pixel_size = [size[0] as u32, size[1] as u32];
        // Playing, then paused: easing down takes ticks too. Each pass starts
        // with new buffers, as after a resize, a restore or a lost device.
        for (playing, start) in [(true, 1.0), (true, 7.0), (false, 9.0)] {
            ctx.set_pixels_per_point(scale);
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, points)),
                time: Some(start),
                ..Default::default()
            };
            let mut output = None;
            for _ in 0..3 {
                let mut out = ctx.run_ui(input.clone(), |ui| glyphs(ui, playing));
                apply(&mut textures, &mut out.textures_delta);
                output = Some(out);
            }
            let output = output.expect("a frame");
            let ppp = output.pixels_per_point;
            let mut primitives = ctx.tessellate(output.shapes, ppp);
            let slots = host::take_slots(&primitives);
            assert_eq!(slots.len(), 5, "the glyph out of sight needs no ticks");
            // Stale or garbage everywhere until drawn.
            let mut buffers = vec![vec![[255.0, 0.0, 255.0, 255.0]; size[0] * size[1]]; 2];
            assert_eq!(buffers.len(), BUFFERS as usize);
            let mut age = Age::default();
            let mut parts = 0;
            // Both learn of a pause at the same moment.
            render(&whole, &mut whole_textures, scale, points, start, |ui| glyphs(ui, playing));
            // Twenty steps cover the 0.25 s ease out at STEP (1/60 s), so the
            // paused pass settles before the end as the whole-frame UI does.
            const STEPS: usize = 20;
            for step in 0..STEPS {
                let time = start + step as f64 * ytm_ui::widgets::playing::STEP + 0.001;
                host::fill(&ctx, &mut primitives, &slots, ppp, |c| animate(c, time));
                let target = &mut buffers[step % 2];
                let areas: Option<Vec<[i32; 4]>> = (step > 0 && age.partial()).then(|| {
                    let damage = host::damage(&primitives, &slots, ppp, pixel_size);
                    let boxes: Vec<[i32; 4]> = damage.iter().map(|d| d.map(|v| v as i32)).collect();
                    ytm_host::geometry::merged(&boxes)
                });
                match &areas {
                    Some(areas) => {
                        parts += 1;
                        let mut changed = 0;
                        for a in areas {
                            for y in a[1]..a[3] {
                                for x in a[0]..a[2] {
                                    target[y as usize * size[0] + x as usize] =
                                        [0.0, 0.0, 0.0, 255.0];
                                    changed += 1;
                                }
                            }
                        }
                        assert!(changed * 4 < size[0] * size[1], "{changed} pixels is not small");
                    }
                    None => target.fill([0.0, 0.0, 0.0, 255.0]),
                }
                raster(&textures, &primitives, ppp, size, target, areas.as_deref());
                age.presented(step > 0);
                let expected = render(&whole, &mut whole_textures, scale, points, time, |ui| {
                    glyphs(ui, playing);
                });
                let wrong = target.iter().zip(&expected.pixels).filter(|(a, b)| a != b).count();
                assert_eq!(wrong, 0, "scale {scale} playing {playing} step {step}");
                if step == 3 {
                    expected.save(&format!("ticks-{}-{playing}.png", (scale * 100.0) as u32));
                }
            }
            assert_eq!(parts, STEPS - BUFFERS as usize, "the first two buffers are drawn whole");
        }
    }
}

/// The bar's three lines at 1x and 1.5x; `YTMD_SHARP_SHOTS` only.
#[test]
fn quality_line_pictures() {
    for (scale, width) in [(1.0, 1200.0), (1.5, 1200.0), (1.0, 700.0), (1.0, 360.0), (1.5, 360.0)] {
        let ctx = Context::default();
        ytm_ui::widgets::fonts::install_app_fonts(&ctx);
        let tokens = ThemeTokens::dark();
        let mut vm = ViewModel::new(ThemeTokens::dark());
        tokens.apply_egui(&ctx);
        let mut track = Track::placeholder("song");
        track.title = "Silence Kills (Extended Night Mix)".into();
        track.author = "MRJay".into();
        track.duration_seconds = 195;
        vm.player.state = PlayerState {
            track_state: VideoState::Paused,
            track: Some(track),
            ..Default::default()
        };
        vm.player.stream_detail = Some("Opus · 286 kbps · 48 kHz".into());
        let mut bar = PlayerBarState::new();
        let picture = render(&ctx, &mut HashMap::new(), scale, vec2(width, 90.0), 1.0, |ui| {
            let _ = show_player_bar(ui, &vm.player, &vm.theme, &mut bar);
        });
        picture.save(&format!("quality-{}-{}.png", width as u32, (scale * 100.0) as u32));
    }
}

/// Pictures of the top bar's box part way between tabs, with the demo data.
/// `YTMD_TAB_SHOTS=<dir> cargo test -p ytm-ui --test sharp tab_strip`.
#[test]
fn tab_strip() {
    use ytm_ui::route::Route;
    let Ok(dir) = std::env::var("YTMD_TAB_SHOTS") else { return };
    std::fs::create_dir_all(&dir).expect("shot folder");
    let (width, shown) = (1280.0, vec2(640.0, 100.0));
    for (name, from, to) in [
        ("home-to-explore", Route::Home, Route::Explore),
        ("home-to-queue", Route::Home, Route::Queue),
        ("queue-to-home", Route::Queue, Route::Home),
    ] {
        let ctx = Context::default();
        let mut textures = HashMap::new();
        let mut shell = ytm_ui::shell::Shell::new(ThemeTokens::dark());
        let mut time = 0.0;
        let mut frame = |shell: &mut ytm_ui::shell::Shell, wait: f64| {
            time += wait;
            render(&ctx, &mut textures, 1.0, vec2(width, 700.0), time, |ui| {
                let _ = shell.show(ui);
            })
        };
        shell.vm.navigate(from);
        for _ in 0..4 {
            frame(&mut shell, 0.5);
        }
        let mut steps = vec![frame(&mut shell, 0.1)];
        shell.vm.navigate(to);
        for wait in [0.0, 0.02, 0.03, 0.03, 0.03, 0.5] {
            steps.push(frame(&mut shell, wait));
        }
        // The bar's left part of each step, one under the other.
        let (w, h) = (shown.x as usize, shown.y as usize);
        let pixels = steps
            .iter()
            .flat_map(|step| {
                (0..h).flat_map(move |y| {
                    let row = y * step.size[0];
                    step.pixels[row..row + w].iter().copied()
                })
            })
            .collect();
        let strip = Picture { size: [w, h * steps.len()], pixels };
        strip.save_to(format!("{dir}/{name}.png"));
    }
}
