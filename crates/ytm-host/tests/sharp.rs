//! Keeps the sharpness gains: what is drawn, measured on the software copy of
//! the painter.

#[path = "support/soft.rs"]
mod soft;

use egui::{Color32, FontId, Rect, pos2, vec2};
use ytm_ui::widgets::fonts::TextMode;

/// Of the pixels a line of text touches, the share that carries at least 70 %
/// of the text's colour. Soft or thin text has few of them.
fn solid_share(scale: f32, grey: u8) -> f32 {
    let (_, image) = soft::frame(TextMode::Sharp, scale, [400, 40], |ui| {
        ui.ctx().layer_painter(egui::LayerId::background()).text(
            pos2(4.0, 4.0),
            egui::Align2::LEFT_TOP,
            "Minimum illicit rhythm",
            FontId::proportional(14.0),
            Color32::from_gray(grey),
        );
    });
    let ink = image.pixels().iter().filter(|p| p.r() > 16).count();
    let solid =
        image.pixels().iter().filter(|p| u16::from(p.r()) * 10 >= u16::from(grey) * 7).count();
    assert!(ink > 200, "no text drawn");
    solid as f32 / ink as f32
}

/// One test function: the text mode is process-wide.
#[test]
fn text_keeps_contrast_and_covers_are_texel_for_pixel() {
    for scale in [1.0, 1.25, 1.5] {
        for grey in [255, 170] {
            let share = solid_share(scale, grey);
            println!("scale {scale} grey {grey}: {share:.3}");
            assert!(share > FLOOR, "scale {scale} grey {grey}: {share}");
        }
    }
    for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
        covers(scale);
    }
}

const FLOOR: f32 = 0.2;

struct NoFetch;

impl ytm_ui::images::ArtworkFetcher for NoFetch {
    fn fetch(&self, _: &str, _: usize) -> Result<Vec<u8>, ytm_ui::images::ImageError> {
        Err(ytm_ui::images::ImageError::Http("offline".into()))
    }
}

/// A 16:9 source in a square slot at a fractional position, as inside a
/// scrolled list.
fn covers(scale: f32) {
    use ytm_ui::images::{ArtworkStore, DecodeLimits, decode_artwork, target_pixels};
    use ytm_ui::widgets::artwork::{ArtworkShape, paint_artwork, snap_to_pixels};

    let mut file = std::io::Cursor::new(Vec::new());
    image::RgbImage::from_pixel(640, 360, image::Rgb([200, 30, 30]))
        .write_to(&mut file, image::ImageFormat::Png)
        .expect("png");
    let tokens = ytm_ui::theme::ThemeTokens::dark();
    let mut store = ArtworkStore::with_fetcher(std::sync::Arc::new(NoFetch), None);
    let rect = Rect::from_min_size(pos2(10.3, 7.7), vec2(46.0, 46.0));
    let snapped = snap_to_pixels(rect, scale);
    let target = target_pixels([snapped.width(), snapped.height()], scale);
    let mut id = None;
    let mut meshes = Vec::new();
    let url = "https://i.ytimg.com/vi/a/b.jpg";
    let (ctx, _) = soft::frame(TextMode::Sharp, scale, [160, 160], |ui| {
        let ctx = ui.ctx().clone();
        let picture =
            decode_artwork(file.get_ref(), target, &DecodeLimits::default()).expect("decode");
        assert_eq!(
            picture.resolution(),
            [target[0] as usize, target[1] as usize],
            "cut to the slot"
        );
        let (loaded, ..) = store.preload(&ctx, url, picture).expect("preload");
        id = Some(loaded);
        let art = ytm_api::Artwork::url(url, 544, 544);
        let painter = ui.ctx().layer_painter(egui::LayerId::background());
        paint_artwork(&painter, rect, &mut store, &ctx, Some(&art), &tokens, ArtworkShape::Square);
    });
    let mut out = ctx.run_ui(Default::default(), |ui| {
        let ctx = ui.ctx().clone();
        let art = ytm_api::Artwork::url(url, 544, 544);
        let painter = ui.ctx().layer_painter(egui::LayerId::background());
        paint_artwork(&painter, rect, &mut store, &ctx, Some(&art), &tokens, ArtworkShape::Square);
    });
    out.textures_delta.clear();
    for shape in out.shapes {
        if let egui::Shape::Rect(shape) = shape.shape
            && shape.brush.as_ref().is_some_and(|brush| Some(brush.fill_texture_id) == id)
        {
            let uv = shape.brush.as_ref().expect("brush").uv;
            meshes.push((shape.rect, uv));
        }
    }
    let [(drawn, uv)] = meshes[..] else { panic!("one picture at {scale}: {meshes:?}") };
    for edge in [drawn.min.x, drawn.min.y, drawn.width(), drawn.height()] {
        let pixels = edge * scale;
        assert!((pixels - pixels.round()).abs() < 1e-3, "{scale}: {pixels} is between pixels");
    }
    assert_eq!((drawn.width() * scale).round() as u32, target[0], "{scale}");
    assert_eq!((drawn.height() * scale).round() as u32, target[1], "{scale}");
    assert_eq!(uv, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), "{scale}");
}
