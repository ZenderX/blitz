//! `text-shadow` (css-text-decor-3): the text of an inline layout, redrawn in each shadow's
//! colour behind itself, blurred by a filter layer.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::iter::once;
use std::sync::Arc;

use anyrender::filters::{Filter, FilterEffect};
use anyrender::recording::RenderCommand;
use anyrender::{Paint, PaintScene, Scene};
use blitz_dom::{BaseDocument, NodeId};
use kurbo::{Affine, Point, Rect, Shape as _, Vec2};
use peniko::{Mix, Style};
use style::properties::ComputedValues;

use crate::color::{Color, ToColorColor as _};
use crate::text::{LineText, split_again};

/// Each shadow is a layer, so a list is cut off rather than growing without bound.
const MAX_SHADOWS: usize = 32;
/// Widest blur in device px: the filter's textures grow with it.
const MAX_STD_DEV: f64 = 50.0;
/// Farthest offset in device px, past any render target.
const MAX_OFFSET: f64 = 16384.0;

#[derive(Clone, Copy, PartialEq)]
struct Shadow {
    offset: Vec2,
    std_dev: f64,
    color: Color,
}

// Offsets and deviations are finite, so equality is total
impl Eq for Shadow {}

impl Hash for Shadow {
    fn hash<H: Hasher>(&self, state: &mut H) {
        for length in [self.offset.x, self.offset.y, self.std_dev] {
            length.to_bits().hash(state);
        }
        for component in self.color.components {
            component.to_bits().hash(state);
        }
    }
}

/// `value` within `min..=max`, and 0 for no number; never `-0.0`, which hashes apart.
fn finite(value: f64, min: f64, max: f64) -> f64 {
    if value.is_nan() {
        0.0
    } else {
        value.clamp(min, max) + 0.0
    }
}

impl Shadow {
    /// How far the blur reaches past the shape it blurs.
    fn blur_reach(&self) -> f64 {
        (self.std_dev * 3.0).ceil()
    }
}

/// The visible shadows of `styles`, in the order they are listed.
fn shadows(styles: &ComputedValues, scale: f64) -> impl Iterator<Item = Shadow> + '_ {
    let list = &styles.get_inherited_text().text_shadow.0;
    list.iter().take(MAX_SHADOWS).filter_map(move |shadow| {
        let color = shadow
            .color
            .resolve_to_absolute(&styles.clone_color())
            .as_srgb_color();
        let offset = |length: f32| finite(f64::from(length) * scale, -MAX_OFFSET, MAX_OFFSET);
        (color.components[3] > 0.0).then(|| Shadow {
            offset: Vec2::new(offset(shadow.horizontal.px()), offset(shadow.vertical.px())),
            // The blur radius is twice the standard deviation
            std_dev: finite(f64::from(shadow.blur.px()) * scale / 2.0, 0.0, MAX_STD_DEV),
            color,
        })
    })
}

/// How far in device px the shadows of `styles` reach past the text they are cast by.
pub(crate) fn extent(styles: &ComputedValues, scale: f64) -> f64 {
    shadows(styles, scale)
        .map(|shadow| shadow.offset.x.abs().max(shadow.offset.y.abs()) + shadow.blur_reach())
        .fold(0.0, f64::max)
}

/// Draw the shadows of the text in `lines` under `transform`.
///
/// `record` draws the text of the lines it is given, relative to `transform`. It is not
/// called when no node has a shadow, which leaves `scene` untouched.
pub(crate) fn draw_text_shadows<'a>(
    scene: &mut impl PaintScene,
    doc: &BaseDocument,
    lines: &[LineText<'a>],
    transform: Affine,
    scale: f64,
    mut record: impl FnMut(&mut Scene, &[LineText<'a>]),
) {
    // Nodes that resolve to the same list draw together, sharing its layers
    let mut lists: Vec<Vec<Shadow>> = Vec::new();
    let mut group_of_list: HashMap<Vec<Shadow>, usize> = HashMap::new();
    let mut group_of_node: HashMap<NodeId, Option<usize>> = HashMap::new();
    let groups = split_again(lines, |node_id| {
        *group_of_node.entry(node_id).or_insert_with(|| {
            let styles = doc.get_node(node_id)?.primary_styles()?;
            if styles.get_inherited_text().text_shadow.0.is_empty() {
                return None;
            }
            let list: Vec<Shadow> = shadows(&styles, scale).collect();
            if list.is_empty() {
                return None;
            }
            Some(*group_of_list.entry(list).or_insert_with_key(|list| {
                lists.push(list.clone());
                lists.len() - 1
            }))
        })
    });

    for (list, lines) in lists.into_iter().zip(groups) {
        let mut text = Scene::new();
        record(&mut text, &lines);
        let Some(bounds) = bounds(&text) else {
            continue;
        };
        // The first shadow is on top
        for shadow in list.iter().rev() {
            let mut cast = text.clone();
            recolour(&mut cast, shadow.color);
            let is_blurred = shadow.std_dev > 0.0;
            if is_blurred {
                let blur = FilterEffect::blur(shadow.std_dev as f32);
                let reach = shadow.blur_reach();
                scene.push_layer(
                    Mix::Normal,
                    1.0,
                    transform,
                    &(bounds + shadow.offset).inflate(reach, reach),
                    Some(Arc::new(Filter::linear_list(once(blur)))),
                    None,
                );
            }
            scene.append_scene(cast, transform * Affine::translate(shadow.offset));
            if is_blurred {
                scene.pop_layer();
            }
        }
    }
}

/// A rectangle holding everything text drawing recorded in `text`.
fn bounds(text: &Scene) -> Option<Rect> {
    text.commands
        .iter()
        .filter_map(|command| match command {
            RenderCommand::GlyphRun(run) => {
                // Generous: ink leaves the pen position by up to an em, or more in scripts
                let stroke = match &run.style {
                    Style::Stroke(stroke) => stroke.width * stroke.miter_limit,
                    Style::Fill(_) => 0.0,
                };
                let reach = f64::from(run.font_size) * 2.0 + stroke;
                run.glyphs
                    .iter()
                    .map(|glyph| {
                        let origin = Point::new(f64::from(glyph.x), f64::from(glyph.y));
                        Rect::from_points(origin, origin).inflate(reach, reach)
                    })
                    .reduce(|all, one| all.union(one))
                    .map(|rect| run.transform.transform_rect_bbox(rect))
            }
            RenderCommand::Fill(fill) => Some(
                fill.transform
                    .transform_rect_bbox(fill.shape.bounding_box()),
            ),
            RenderCommand::Stroke(stroke) => {
                let width = stroke.style.width;
                let rect = stroke.shape.bounding_box().inflate(width, width);
                Some(stroke.transform.transform_rect_bbox(rect))
            }
            _ => None,
        })
        .reduce(|all, one| all.union(one))
}

/// Paint everything text drawing recorded in `text` in `color`.
pub(crate) fn recolour(text: &mut Scene, color: Color) {
    for command in &mut text.commands {
        match command {
            RenderCommand::GlyphRun(run) => run.brush = Paint::Solid(color),
            RenderCommand::Fill(fill) => fill.brush = Paint::Solid(color),
            RenderCommand::Stroke(stroke) => stroke.brush = Paint::Solid(color),
            _ => {}
        }
    }
}
