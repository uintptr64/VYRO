//! Gradient, glow and transition painting.
//!
//! Gradients are vertex colours on small meshes: no textures and no blur passes.
//! Transitions use egui's animation manager, which only requests repaints while a
//! value is moving, and are instant when the system asks for reduced motion
//! (`Style::animation_time` is zero then).

use egui::epaint::{Mesh, Shape};
use egui::{Color32, CornerRadius, Id, Painter, Pos2, Rect, Stroke, StrokeKind, Ui, pos2, vec2};

use crate::theme::ThemeTokens;

/// Points per rounded corner.
const CORNER_STEPS: usize = 6;

/// Linear interpolation of two colours, alpha included.
pub fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    a.lerp_to_gamma(b, t.clamp(0.0, 1.0))
}

/// The red accent pair (both stops alike).
pub fn accent_stops(tokens: &ThemeTokens) -> [Color32; 2] {
    [tokens.accent_start.to_color32(), tokens.accent_end.to_color32()]
}

/// The white pair under black labels and icons.
pub fn fill_stops(tokens: &ThemeTokens) -> [Color32; 2] {
    [tokens.fill_start.to_color32(), tokens.fill_end.to_color32()]
}

/// Both stops moved towards `other` (hover and pressed states).
pub fn shade(stops: [Color32; 2], other: Color32, t: f32) -> [Color32; 2] {
    [mix(stops[0], other, t), mix(stops[1], other, t)]
}

/// Outline of a rounded rectangle, clockwise, `(point, outward normal)`.
fn outline(rect: Rect, radius: f32) -> Vec<(Pos2, egui::Vec2)> {
    let radius = radius.min(rect.width() * 0.5).min(rect.height() * 0.5).max(0.0);
    let corners = [
        (rect.right() - radius, rect.top() + radius, -90.0_f32),
        (rect.right() - radius, rect.bottom() - radius, 0.0),
        (rect.left() + radius, rect.bottom() - radius, 90.0),
        (rect.left() + radius, rect.top() + radius, 180.0),
    ];
    let mut points = Vec::with_capacity(4 * (CORNER_STEPS + 1));
    for (x, y, from) in corners {
        for step in 0..=CORNER_STEPS {
            let angle = (from + 90.0 * step as f32 / CORNER_STEPS as f32).to_radians();
            let normal = vec2(angle.cos(), angle.sin());
            points.push((Pos2::new(x, y) + normal * radius, normal));
        }
    }
    points
}

/// A rounded rectangle filled left-to-right from `stops[0]` to `stops[1]`, with a
/// one-pixel feathered edge. A radius of half the size gives a pill or circle.
pub fn gradient_rect(painter: &Painter, rect: Rect, radius: f32, stops: [Color32; 2]) {
    painter.add(gradient_shape(painter.pixels_per_point(), rect, radius, stops));
}

/// The shape painted by [`gradient_rect`], for painting behind an already laid
/// out widget with [`Painter::set`].
pub fn gradient_shape(
    pixels_per_point: f32,
    rect: Rect,
    radius: f32,
    stops: [Color32; 2],
) -> Shape {
    if rect.width() <= 0.0 || rect.height() <= 0.0 {
        return Shape::Noop;
    }
    let feather = 0.5 / pixels_per_point;
    let color = |x: f32| mix(stops[0], stops[1], (x - rect.left()) / rect.width());
    let points = outline(rect, radius);
    let n = points.len() as u32;
    let mut mesh = Mesh::default();
    mesh.reserve_vertices(2 * points.len() + 1);
    mesh.reserve_triangles(3 * points.len());
    mesh.colored_vertex(rect.center(), color(rect.center().x));
    for (point, normal) in &points {
        mesh.colored_vertex(*point - *normal * feather, color(point.x));
        mesh.colored_vertex(*point + *normal * feather, Color32::TRANSPARENT);
    }
    for i in 0..n {
        let j = (i + 1) % n;
        let (inner_i, outer_i) = (1 + 2 * i, 2 + 2 * i);
        let (inner_j, outer_j) = (1 + 2 * j, 2 + 2 * j);
        mesh.add_triangle(0, inner_i, inner_j);
        mesh.add_triangle(inner_i, outer_i, outer_j);
        mesh.add_triangle(inner_i, outer_j, inner_j);
    }
    Shape::mesh(mesh)
}

/// The fill of a primary button in its current state: white, a little darker
/// while hovered and darker again while pressed.
pub fn primary_stops(tokens: &ThemeTokens, hover: f32, pressed: bool) -> [Color32; 2] {
    let t = if pressed { 0.22 } else { 0.12 * hover };
    shade(fill_stops(tokens), Color32::BLACK, t)
}

/// The flat neutral fill behind selected rows.
pub fn selected_stops(tokens: &ThemeTokens) -> [Color32; 2] {
    let fill = tokens.text.to_color32().gamma_multiply(0.11);
    [fill, fill]
}

/// Radius of search fields, text fields and the selected tab.
pub const RADIUS_FIELD: u8 = 6;

/// The outline of every surface: none. High Contrast keeps a clear line.
pub fn edge(tokens: &ThemeTokens) -> Stroke {
    if tokens.high_contrast { Stroke::new(1.0, tokens.border.to_color32()) } else { Stroke::NONE }
}

/// The soft rim of an egui `Frame` with this fill, which has no outline.
pub fn soft_shadow(fill: Color32) -> egui::Shadow {
    egui::Shadow { offset: [0, 0], blur: 4, spread: 0, color: fill }
}

/// A control (field, switch, chip, button): a dark fill that melts into the
/// black over its last few points, and no line.
pub fn control(painter: &Painter, rect: Rect, radius: f32, fill: Color32, tokens: &ThemeTokens) {
    feathered(painter, rect, radius, 2.5, fill.gamma_multiply(0.15), fill, true);
    let line = edge(tokens);
    painter.rect_stroke(rect, CornerRadius::same(radius as u8), line, StrokeKind::Inside);
}

/// Brightens what is drawn in `rect` by `t`: a lift that keeps art sharp.
pub fn lift(painter: &Painter, rect: Rect, radius: f32, t: f32) {
    if t > 0.0 {
        let light = (18.0 * t) as u8;
        // Premultiplied with no alpha adds light.
        let add = Color32::from_rgba_premultiplied(light, light, light, 0);
        painter.rect_filled(rect, CornerRadius::same(radius as u8), add);
    }
}

/// The fill of a field and of the Chill/Focus switch.
pub const FIELD_FILL: Color32 = Color32::from_gray(0x14);

/// A rounded rectangle whose last `feather` points melt from `inner` into
/// `edge`. With `fill` the middle is painted too.
fn feathered(
    painter: &Painter,
    rect: Rect,
    radius: f32,
    feather: f32,
    edge: Color32,
    inner: Color32,
    fill: bool,
) {
    if rect.width() <= 2.0 || rect.height() <= 2.0 {
        return;
    }
    let feather = feather.min(rect.width().min(rect.height()) * 0.2);
    let out = outline(rect, radius);
    let core = outline(rect.shrink(feather), (radius - feather).max(2.0));
    let n = out.len() as u32;
    let mut mesh = Mesh::default();
    for (point, _) in &out {
        mesh.colored_vertex(*point, edge);
    }
    for (point, _) in &core {
        mesh.colored_vertex(*point, inner);
    }
    for i in 0..n {
        let j = (i + 1) % n;
        mesh.add_triangle(i, j, n + i);
        mesh.add_triangle(j, n + j, n + i);
    }
    if fill {
        mesh.colored_vertex(rect.center(), inner);
        for i in 0..n {
            mesh.add_triangle(n * 2, n + i, n + (i + 1) % n);
        }
    }
    painter.add(Shape::mesh(mesh));
}

/// A fill with a soft edge: nothing at the rim, `color` a few points inside.
pub fn soft_fill(painter: &Painter, rect: Rect, radius: f32, color: Color32) {
    feathered(painter, rect, radius, 5.0, Color32::TRANSPARENT, color, true);
}

/// The hover of rows and cards: a very dark fill with a feathered edge and no
/// outline, faded in by `t`. High Contrast keeps a clear line.
pub fn hover_fill(painter: &Painter, rect: Rect, radius: f32, tokens: &ThemeTokens, t: f32) {
    if t <= 0.0 {
        return;
    }
    soft_fill(painter, rect, radius, Color32::from_gray(0x16).gamma_multiply(t));
    if tokens.high_contrast {
        let line = Stroke::new(1.0, tokens.text.to_color32());
        painter.rect_stroke(rect, CornerRadius::same(radius as u8), line, StrokeKind::Inside);
    }
}

/// The edge of a cover or a card: its last point or two fade into the black,
/// so that it has no line and does not stand out. High Contrast draws a line.
pub fn soft_edge(painter: &Painter, rect: Rect, radius: f32, tokens: &ThemeTokens) {
    if tokens.high_contrast {
        let line = Stroke::new(1.0, tokens.outline.to_color32());
        painter.rect_stroke(rect, CornerRadius::same(radius as u8), line, StrokeKind::Inside);
        return;
    }
    let back = tokens.background.to_color32();
    // Narrow, so that artwork stays sharp to its edge.
    feathered(painter, rect, radius, 1.5, back.gamma_multiply(0.8), Color32::TRANSPARENT, false);
}

/// A filled circle with the left-to-right gradient.
pub fn gradient_circle(painter: &Painter, center: Pos2, radius: f32, stops: [Color32; 2]) {
    gradient_rect(
        painter,
        Rect::from_center_size(center, vec2(radius, radius) * 2.0),
        radius,
        stops,
    );
}

/// A soft half-ellipse of light: `color` at `center`, fading to nothing at `radius`.
pub fn glow(painter: &Painter, center: Pos2, radius: egui::Vec2, color: Color32) {
    if color.a() == 0 || radius.x <= 0.0 || radius.y <= 0.0 {
        return;
    }
    const SEGMENTS: u32 = 32;
    // (distance from the centre, strength) approximating a gaussian falloff.
    const RINGS: [(f32, f32); 4] = [(0.3, 0.72), (0.55, 0.36), (0.78, 0.11), (1.0, 0.0)];
    let mut mesh = Mesh::default();
    mesh.colored_vertex(center, color);
    for (distance, strength) in RINGS {
        for i in 0..SEGMENTS {
            let angle = std::f32::consts::TAU * i as f32 / SEGMENTS as f32;
            let offset = vec2(angle.cos() * radius.x, angle.sin() * radius.y) * distance;
            mesh.colored_vertex(center + offset, color.gamma_multiply(strength));
        }
    }
    for i in 0..SEGMENTS {
        let j = (i + 1) % SEGMENTS;
        mesh.add_triangle(0, 1 + i, 1 + j);
        for ring in 0..RINGS.len() as u32 - 1 {
            let (a, b) = (1 + ring * SEGMENTS, 1 + (ring + 1) * SEGMENTS);
            mesh.add_triangle(a + i, b + i, b + j);
            mesh.add_triangle(a + i, b + j, a + j);
        }
    }
    painter.add(Shape::mesh(mesh));
}

/// The dark theme's background light: deep purple near the top right and a
/// fainter pool low down, both fading to nothing. The caller keeps the mesh.
pub fn backdrop(screen: Rect, color: Color32) -> Mesh {
    const SEGMENTS: u32 = 48;
    // (distance from the centre, strength): flat at both ends, so no visible edge.
    const RINGS: [(f32, f32); 5] = [(0.2, 0.92), (0.4, 0.71), (0.6, 0.41), (0.8, 0.13), (1.0, 0.0)];
    let mut mesh = Mesh::default();
    let mut pool = |center: Pos2, radius: egui::Vec2, color: Color32| {
        let base = mesh.vertices.len() as u32;
        mesh.colored_vertex(center, color);
        for (distance, strength) in RINGS {
            for i in 0..SEGMENTS {
                let angle = std::f32::consts::TAU * i as f32 / SEGMENTS as f32;
                let offset = vec2(angle.cos() * radius.x, angle.sin() * radius.y) * distance;
                mesh.colored_vertex(center + offset, color.gamma_multiply(strength));
            }
        }
        for i in 0..SEGMENTS {
            let j = (i + 1) % SEGMENTS;
            mesh.add_triangle(base, base + 1 + i, base + 1 + j);
            for ring in 0..RINGS.len() as u32 - 1 {
                let (a, b) = (base + 1 + ring * SEGMENTS, base + 1 + (ring + 1) * SEGMENTS);
                mesh.add_triangle(a + i, b + i, b + j);
                mesh.add_triangle(a + i, b + j, a + j);
            }
        }
    };
    let (w, h) = (screen.width(), screen.height());
    pool(pos2(screen.right() - w * 0.2, screen.top()), vec2(w * 0.55, h * 0.65), color);
    pool(
        pos2(screen.left() + w * 0.32, screen.bottom()),
        vec2(w * 0.38, h * 0.34),
        color.gamma_multiply(0.55),
    );
    mesh
}

/// A shade over the bottom of `rect`, clear at its top edge and `color` at the
/// bottom, with no visible start. The bottom corners are rounded.
pub fn fade_up(painter: &Painter, rect: Rect, radius: f32, color: Color32) {
    const ROWS: u32 = 14;
    const CORNER: u32 = 6;
    let straight = rect.bottom() - radius;
    let ys = (0..ROWS)
        .map(|i| rect.top() + (straight - rect.top()) * i as f32 / ROWS as f32)
        .chain((0..=CORNER).map(|i| straight + radius * i as f32 / CORNER as f32));
    let mut mesh = Mesh::default();
    for (row, y) in ys.enumerate() {
        let t = (y - rect.top()) / rect.height();
        let shade = color.gamma_multiply(t * t * (3.0 - 2.0 * t));
        let down = (y - straight).max(0.0);
        let inset = radius - (radius * radius - down * down).max(0.0).sqrt();
        mesh.colored_vertex(pos2(rect.left() + inset, y), shade);
        mesh.colored_vertex(pos2(rect.right() - inset, y), shade);
        if row > 0 {
            let base = 2 * (row as u32 - 1);
            mesh.add_triangle(base, base + 1, base + 3);
            mesh.add_triangle(base, base + 3, base + 2);
        }
    }
    painter.add(Shape::mesh(mesh));
}

/// Whether the window carries the black background with its purple light. The
/// title bar, sidebar and player bar are then see-through.
pub fn has_backdrop(tokens: &ThemeTokens) -> bool {
    !tokens.high_contrast
}

/// Fill of a bar or sidebar over the window background.
pub fn chrome_fill(tokens: &ThemeTokens) -> Color32 {
    if has_backdrop(tokens) { Color32::TRANSPARENT } else { tokens.surface.to_color32() }
}

/// The [`backdrop`] mesh of one window, rebuilt only when its size or colour
/// changes.
#[derive(Debug, Default)]
pub struct Backdrop(Option<(Rect, Color32, std::sync::Arc<Mesh>)>);

impl Backdrop {
    /// Fills `screen` with the background and, in the dark theme, its light.
    pub fn paint(&mut self, painter: &Painter, screen: Rect, tokens: &ThemeTokens) {
        painter.rect_filled(screen, egui::CornerRadius::ZERO, tokens.background.to_color32());
        if !has_backdrop(tokens) {
            return;
        }
        let color = tokens.glow.to_color32();
        let mesh = match &self.0 {
            Some((at, lit, mesh)) if *at == screen && *lit == color => mesh.clone(),
            _ => {
                let mesh = std::sync::Arc::new(backdrop(screen, color));
                self.0 = Some((screen, color, mesh.clone()));
                mesh
            }
        };
        painter.add(Shape::Mesh(mesh));
    }
}

/// Eased `0.0..=1.0` hover/selection progress for `id`.
pub fn transition(ui: &Ui, id: Id, on: bool) -> f32 {
    // Clamped: a clock that jumps (tests, resume from sleep) can overshoot.
    ui.ctx().animate_bool(id, on).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gradient_meshes_are_small_and_skip_empty_shapes() {
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let painter = ui.painter();
            gradient_rect(painter, Rect::ZERO, 4.0, [Color32::RED, Color32::BLUE]);
            glow(painter, Pos2::ZERO, vec2(10.0, 10.0), Color32::TRANSPARENT);
            gradient_circle(painter, Pos2::new(40.0, 40.0), 20.0, [Color32::RED, Color32::BLUE]);
        });
        let meshes: Vec<usize> = output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                Shape::Mesh(mesh) => Some(mesh.vertices.len()),
                _ => None,
            })
            .collect();
        output.textures_delta.clear();
        assert_eq!(meshes, [2 * 4 * (CORNER_STEPS + 1) + 1]);
    }
}

#[cfg(test)]
mod backdrop_tests {
    use super::*;

    #[test]
    fn the_light_fades_to_nothing_and_leaves_most_of_the_window_black() {
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 800.0));
        let color = Color32::from_rgb(0x2A, 0x06, 0x38);
        let mesh = backdrop(screen, color);
        assert!(mesh.is_valid());
        assert!(mesh.vertices.iter().any(|v| v.color == color));
        // The outer ring of each pool is fully transparent, so there is no edge.
        let per_pool = mesh.vertices.len() / 2;
        for pool in mesh.vertices.chunks(per_pool) {
            assert!(pool[pool.len() - 48..].iter().all(|v| v.color == Color32::TRANSPARENT));
        }
    }
}
