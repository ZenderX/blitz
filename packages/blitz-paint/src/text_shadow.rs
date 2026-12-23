//! `text-shadow` (css-text-decor-3): the text of an inline layout, redrawn in each shadow's
//! colour behind itself, blurred by a filter layer.

use std::iter::once;
use std::sync::Arc;

use anyrender::filters::{Filter, FilterEffect};
use anyrender::recording::RenderCommand;
use anyrender::{Paint, PaintScene, Scene};
use blitz_dom::node::TextBrush;
use blitz_dom::{BaseDocument, NodeId};
use kurbo::{Affine, Point, Rect, Shape as _, Vec2};
use parley::{Line, PositionedLayoutItem};
use peniko::{Mix, Style};
use style::properties::ComputedValues;

use crate::color::{Color, ToColorColor as _};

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
        let offset = |length: f32| (f64::from(length) * scale).clamp(-MAX_OFFSET, MAX_OFFSET);
        (color.components[3] > 0.0).then(|| Shadow {
            offset: Vec2::new(offset(shadow.horizontal.px()), offset(shadow.vertical.px())),
            // The blur radius is twice the standard deviation
            std_dev: (f64::from(shadow.blur.px()) * scale / 2.0).min(MAX_STD_DEV),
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
/// `record` draws the text of the given nodes, relative to `transform`. It is not called
/// when no node has a shadow, which leaves `scene` untouched.
pub(crate) fn draw_text_shadows<'a>(
    scene: &mut impl PaintScene,
    doc: &BaseDocument,
    lines: impl Iterator<Item = Line<'a, TextBrush>>,
    transform: Affine,
    scale: f64,
    mut record: impl FnMut(&mut Scene, &[NodeId]),
) {
    // Nodes that resolve to the same list draw together, sharing its layers
    let mut groups: Vec<(Vec<Shadow>, Vec<NodeId>)> = Vec::new();
    let mut last_node = None;
    for item in lines.flat_map(|line| line.items()) {
        let PositionedLayoutItem::GlyphRun(glyph_run) = item else {
            continue;
        };
        let node_id = glyph_run.style().brush.id;
        if last_node.replace(node_id) == Some(node_id) {
            continue;
        }
        let Some(styles) = doc.get_node(node_id).and_then(|node| node.primary_styles()) else {
            continue;
        };
        if styles.get_inherited_text().text_shadow.0.is_empty() {
            continue;
        }
        let list: Vec<Shadow> = shadows(&styles, scale).collect();
        if list.is_empty() {
            continue;
        }
        match groups.iter_mut().find(|(other, _)| *other == list) {
            Some((_, nodes)) if nodes.contains(&node_id) => {}
            Some((_, nodes)) => nodes.push(node_id),
            None => groups.push((list, vec![node_id])),
        }
    }

    for (list, nodes) in groups {
        let mut text = Scene::new();
        record(&mut text, &nodes);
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
