//! A frame's static geometry packed into one vertex and index buffer.
//!
//! A partial tick only changes the paint-callback meshes, which sit at a few
//! known primitive slots. Packing every other mesh once lets the renderer keep
//! its vertices and indices on the GPU across ticks and upload only the changed
//! meshes, instead of mapping and re-uploading the whole static frame each time.

use egui::epaint::{Primitive, Vertex};
use egui::{ClippedPrimitive, TextureId};

use crate::geometry::scissor;

/// Combined static meshes of one frame.
#[derive(Debug, Default)]
pub struct Batch {
    pub vertices: Vec<Vertex>,
    pub indices: Vec<u32>,
    pub items: Vec<Item>,
}

/// Where one primitive's mesh sits in a [`Batch`], or a placeholder for a
/// changed callback primitive whose live mesh is drawn separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Item {
    /// Index of the primitive in the frame's `ClippedPrimitive` slice.
    pub primitive: usize,
    pub texture: TextureId,
    /// Vertex offset added by `DrawIndexed`. Zero for a changed placeholder.
    pub base_vertex: u32,
    /// First index in the batch's index buffer. Zero for a changed placeholder.
    pub start_index: u32,
    /// Number of indices to draw. Zero for a changed placeholder.
    pub index_count: u32,
    /// Physical clip rectangle `[left, top, right, bottom]`.
    pub scissor: [i32; 4],
    /// Conservative physical bounds of the mesh, intersected with `scissor`;
    /// the scissor itself for a changed placeholder.
    pub bounds: [i32; 4],
}

impl Batch {
    /// Packs every drawable unchanged mesh primitive in frame order and keeps a
    /// placeholder for each changed primitive that has a visible scissor, so
    /// changed and static primitives stay in exact frame order. Callback
    /// primitives, primitives without a visible scissor and empty or invalid
    /// static meshes are skipped. A changed primitive is kept even when its
    /// mesh is empty or invalid right now: its live mesh is checked when drawn.
    pub fn cook(
        primitives: &[ClippedPrimitive],
        pixels_per_point: f32,
        size: [u32; 2],
        changed: &[usize],
    ) -> Self {
        let mut batch = Self::default();
        for (primitive, clipped) in primitives.iter().enumerate() {
            let Primitive::Mesh(mesh) = &clipped.primitive else { continue };
            let Some(clip) = scissor(clipped.clip_rect, pixels_per_point, size) else { continue };
            let scissor = clip.map(|v| v as i32);
            if changed.contains(&primitive) {
                batch.items.push(Item {
                    primitive,
                    texture: mesh.texture_id,
                    base_vertex: 0,
                    start_index: 0,
                    index_count: 0,
                    scissor,
                    bounds: scissor,
                });
                continue;
            }
            if mesh.vertices.is_empty() || mesh.indices.is_empty() || !mesh.is_valid() {
                continue;
            }

            let (mut min_x, mut min_y) = (f32::INFINITY, f32::INFINITY);
            let (mut max_x, mut max_y) = (f32::NEG_INFINITY, f32::NEG_INFINITY);
            for vertex in &mesh.vertices {
                let (x, y) = (vertex.pos.x * pixels_per_point, vertex.pos.y * pixels_per_point);
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
            // A pixel of slack for antialiased or rounded edges.
            let bounds = [
                (min_x.floor() as i32 - 1).max(scissor[0]),
                (min_y.floor() as i32 - 1).max(scissor[1]),
                (max_x.ceil() as i32 + 1).min(scissor[2]),
                (max_y.ceil() as i32 + 1).min(scissor[3]),
            ];
            if bounds[0] >= bounds[2] || bounds[1] >= bounds[3] {
                continue;
            }

            let base_vertex = batch.vertices.len() as u32;
            let start_index = batch.indices.len() as u32;
            let index_count = mesh.indices.len() as u32;
            batch.vertices.extend_from_slice(&mesh.vertices);
            batch.indices.extend_from_slice(&mesh.indices);
            batch.items.push(Item {
                primitive,
                texture: mesh.texture_id,
                base_vertex,
                start_index,
                index_count,
                scissor,
                bounds,
            });
        }
        batch
    }
}

/// The parts of `scissor` inside each damage rectangle, skipping empty ones.
pub fn scissored(scissor: [i32; 4], damage: &[[u32; 4]]) -> Vec<[i32; 4]> {
    damage
        .iter()
        .filter_map(|&[left, top, right, bottom]| {
            let inside = [
                scissor[0].max(left as i32),
                scissor[1].max(top as i32),
                scissor[2].min(right as i32),
                scissor[3].min(bottom as i32),
            ];
            (inside[0] < inside[2] && inside[1] < inside[3]).then_some(inside)
        })
        .collect()
}

/// Whether `bounds` overlaps any damage rectangle.
pub fn visible(bounds: [i32; 4], damage: &[[u32; 4]]) -> bool {
    bounds[0] < bounds[2]
        && bounds[1] < bounds[3]
        && damage.iter().any(|&[left, top, right, bottom]| {
            bounds[0] < right as i32
                && (left as i32) < bounds[2]
                && bounds[1] < bottom as i32
                && (top as i32) < bounds[3]
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Color32, Pos2, Rect, pos2};

    fn mesh(clip: Rect, positions: &[[f32; 2]], indices: &[u32]) -> ClippedPrimitive {
        let mesh = egui::epaint::Mesh {
            texture_id: TextureId::Managed(1),
            vertices: positions
                .iter()
                .map(|&[x, y]| Vertex { pos: pos2(x, y), uv: Pos2::ZERO, color: Color32::WHITE })
                .collect(),
            indices: indices.to_vec(),
        };
        ClippedPrimitive { clip_rect: clip, primitive: Primitive::Mesh(mesh) }
    }

    fn clip(left: f32, top: f32, right: f32, bottom: f32) -> Rect {
        Rect::from_min_max(pos2(left, top), pos2(right, bottom))
    }

    #[test]
    fn cooking_offsets_indices_and_skips_undrawable_primitives() {
        let primitives = vec![
            mesh(clip(0.0, 0.0, 20.0, 20.0), &[[2.0; 2], [4.0, 6.0]], &[0, 1, 0]),
            // Empty indices.
            mesh(clip(0.0, 0.0, 20.0, 20.0), &[[1.0; 2]], &[]),
            // Index past the mesh.
            mesh(clip(0.0, 0.0, 20.0, 20.0), &[[1.0; 2]], &[0, 5]),
            // Off screen: no scissor.
            mesh(clip(200.0, 0.0, 220.0, 20.0), &[[201.0; 2], [205.0, 5.0]], &[0, 1, 0]),
            mesh(clip(0.0, 0.0, 20.0, 20.0), &[[8.0; 2], [10.0, 12.0]], &[1, 0, 1, 1]),
        ];
        let batch = Batch::cook(&primitives, 1.0, [100, 100], &[]);
        assert_eq!(batch.items.len(), 2, "{:?}", batch.items);
        let (first, second) = (&batch.items[0], &batch.items[1]);
        assert_eq!((first.primitive, second.primitive), (0, 4));
        assert_eq!((first.base_vertex, first.start_index, first.index_count), (0, 0, 3));
        assert_eq!((second.base_vertex, second.start_index, second.index_count), (2, 3, 4));
        assert_eq!(batch.vertices.len(), 4);
        assert_eq!(batch.indices, [0, 1, 0, 1, 0, 1, 1]);
        for item in &batch.items {
            let start = item.start_index as usize;
            let end = start + item.index_count as usize;
            for &index in &batch.indices[start..end] {
                assert!(index + item.base_vertex < batch.vertices.len() as u32);
            }
        }
    }

    #[test]
    fn bounds_cull_far_items_and_keep_background_and_glyph() {
        let primitives = vec![
            mesh(clip(0.0, 0.0, 100.0, 100.0), &[[0.0; 2], [100.0, 100.0]], &[0, 1, 0]),
            mesh(clip(45.0, 45.0, 65.0, 65.0), &[[50.0; 2], [60.0, 60.0]], &[0, 1, 0]),
            mesh(clip(480.0, 10.0, 580.0, 60.0), &[[500.0, 10.0], [550.0, 50.0]], &[0, 1, 0]),
        ];
        let batch = Batch::cook(&primitives, 1.0, [1000, 500], &[]);
        assert_eq!(batch.items.len(), 3);
        let damage = [[50, 50, 62, 62]];
        assert!(visible(batch.items[0].bounds, &damage), "background");
        assert!(visible(batch.items[1].bounds, &damage), "glyph");
        assert!(!visible(batch.items[2].bounds, &damage), "far item");
        // Bounds include a pixel of slack and stay inside the scissor.
        assert_eq!(batch.items[1].bounds, [49, 49, 61, 61]);
        assert_eq!(batch.items[2].bounds, [499, 10, 551, 51]);
    }

    #[test]
    fn scissored_intersects_each_damage_rectangle_and_drops_empty_ones() {
        let area = [10, 10, 50, 50];
        let damage = [[0, 0, 20, 20], [40, 40, 100, 100], [60, 0, 70, 10]];
        assert_eq!(scissored(area, &damage), [[10, 10, 20, 20], [40, 40, 50, 50]]);
        assert!(scissored(area, &[[60, 60, 70, 70]]).is_empty());
    }

    #[test]
    fn changed_slots_are_ordered_placeholders_and_static_batch_excludes_their_meshes() {
        let original = vec![
            mesh(clip(0.0, 0.0, 100.0, 100.0), &[[0.0; 2], [100.0, 100.0]], &[0, 1, 0]),
            mesh(clip(40.0, 40.0, 60.0, 60.0), &[[45.0; 2], [55.0, 55.0]], &[0, 1, 0]),
            // A changed slot whose mesh is empty right now still holds its place.
            mesh(clip(0.0, 70.0, 100.0, 90.0), &[], &[]),
            mesh(clip(0.0, 70.0, 100.0, 90.0), &[[10.0, 80.0], [90.0, 80.0]], &[0, 1, 0]),
        ];
        let changed = [1usize, 2];
        let batch = Batch::cook(&original, 1.0, [100, 100], &changed);
        let order: Vec<usize> = batch.items.iter().map(|item| item.primitive).collect();
        assert_eq!(order, [0, 1, 2, 3], "placeholders keep frame order");
        let placeholder = &batch.items[1];
        assert_eq!(placeholder.primitive, 1);
        assert_eq!(placeholder.texture, TextureId::Managed(1));
        assert_eq!(
            (placeholder.base_vertex, placeholder.start_index, placeholder.index_count),
            (0, 0, 0)
        );
        assert_eq!(placeholder.scissor, [40, 40, 60, 60]);
        assert_eq!(placeholder.bounds, placeholder.scissor);
        let empty = &batch.items[2];
        assert_eq!((empty.primitive, empty.index_count), (2, 0));
        let live: Vec<usize> = batch
            .items
            .iter()
            .filter(|item| !changed.contains(&item.primitive))
            .map(|i| i.primitive)
            .collect();
        assert_eq!(live, [0, 3]);
        // The static buffers hold only primitives 0 and 3 (two vertices each).
        assert_eq!(batch.vertices.len(), 4);
        assert_eq!(batch.indices.len(), 6);
        for item in batch.items.iter().filter(|item| !changed.contains(&item.primitive)) {
            let Primitive::Mesh(mesh) = &original[item.primitive].primitive else { unreachable!() };
            let start = item.base_vertex as usize;
            let end = start + mesh.vertices.len();
            assert_eq!(&batch.vertices[start..end], mesh.vertices.as_slice());
        }
        // A draw plan over the cooked items covers the changed slot from its
        // live mesh even though none of its mesh data is in the static batch,
        // and culls the static far item.
        let damage = [[45, 45, 55, 55]];
        let plan: Vec<(usize, bool)> = batch
            .items
            .iter()
            .filter_map(|item| {
                if changed.contains(&item.primitive) {
                    (!scissored(item.scissor, &damage).is_empty()).then_some((item.primitive, true))
                } else {
                    (visible(item.bounds, &damage) && !scissored(item.scissor, &damage).is_empty())
                        .then_some((item.primitive, false))
                }
            })
            .collect();
        assert_eq!(plan, [(0, false), (1, true)]);
    }
}
