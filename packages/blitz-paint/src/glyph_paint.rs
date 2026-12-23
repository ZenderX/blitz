//! `-webkit-text-fill-color` and `-webkit-text-stroke` (compat standard): how the glyphs
//! of a node are painted.

use anyrender::{Glyph, Paint, PaintScene};
use blitz_dom::{BaseDocument, NodeId};
use kurbo::{Affine, Join, Stroke, Vec2};
use parley::FontData;
use peniko::{Fill, StyleRef};
use skrifa::MetadataProvider as _;
use skrifa::instance::Size;
use style::properties::ComputedValues;

use crate::color::{Color, ToColorColor as _};

/// Widest stroke in device px: its cost grows with the area it covers.
const MAX_WIDTH: f64 = 500.0;
/// Skia's default miter limit.
const MITER_LIMIT: f64 = 4.0;

/// The fill and stroke a node's style asks for, before `currentcolor` is known.
#[derive(Clone, Copy, Default)]
pub(crate) struct GlyphPaint {
    /// `None` is `currentcolor`.
    fill: Option<Color>,
    /// Width in CSS px, and the colour, `None` for `currentcolor`.
    stroke: Option<(f64, Option<Color>)>,
}

/// The colours and stroke glyphs are drawn with.
#[derive(Clone, Copy)]
pub(crate) struct Ink {
    pub fill: Color,
    /// Width in device px and colour.
    stroke: Option<(f64, Color)>,
}

impl GlyphPaint {
    pub(crate) fn of(styles: &ComputedValues) -> Self {
        let text = styles.get_inherited_text();
        let own_color = |color: &style::values::computed::Color| {
            (!color.is_currentcolor())
                .then(|| color.resolve_to_absolute(&text.color).as_srgb_color())
        };
        let width = f64::from(text._webkit_text_stroke_width.to_f32_px());
        Self {
            fill: own_color(&text._webkit_text_fill_color),
            stroke: (width > 0.0).then(|| (width, own_color(&text._webkit_text_stroke_color))),
        }
    }

    /// The paint for a node whose used `color` is `current`.
    pub(crate) fn ink(self, current: Color, scale: f64) -> Ink {
        Ink {
            fill: self.fill.unwrap_or(current),
            stroke: self.stroke.and_then(|(width, color)| {
                let color = color.unwrap_or(current);
                (color.components[3] > 0.0).then_some((device_width(width, scale), color))
            }),
        }
    }

    /// The paint of a `background-clip: text` mask: as in Chrome, a transparent stroke
    /// widens the text it clips to.
    pub(crate) fn mask_ink(self, scale: f64) -> Ink {
        Ink {
            fill: Color::BLACK,
            stroke: self
                .stroke
                .map(|(width, _)| (device_width(width, scale), Color::BLACK)),
        }
    }

    /// The colour of a `currentcolor` decoration: Blink takes a stroke colour of its own
    /// over the fill colour.
    pub(crate) fn decoration_color(self, current: Color) -> Color {
        match self.stroke {
            Some((_, Some(color))) if color.components[3] > 0.0 => color,
            _ => self.fill.unwrap_or(current),
        }
    }
}

/// The paint of `node_id`'s glyphs, with `color` in place of its fill.
pub(crate) fn node_ink(doc: &BaseDocument, node_id: NodeId, color: Color, scale: f64) -> Ink {
    let paint = doc
        .get_node(node_id)
        .and_then(|node| node.primary_styles())
        .map(|styles| GlyphPaint::of(&styles))
        .unwrap_or_default();
    Ink {
        fill: color,
        ..paint.ink(color, scale)
    }
}

/// How far in device px the stroke of `styles` reaches past the glyph outlines.
pub(crate) fn extent(styles: &ComputedValues, scale: f64) -> f64 {
    let width = f64::from(
        styles
            .get_inherited_text()
            ._webkit_text_stroke_width
            .to_f32_px(),
    );
    device_width(width, scale) * MITER_LIMIT / 2.0
}

#[allow(clippy::manual_clamp)] // `clamp` keeps a NaN
fn device_width(width: f64, scale: f64) -> f64 {
    // `max` first: it turns a NaN into zero
    (width * scale).max(0.0).min(MAX_WIDTH)
}

impl Ink {
    /// Draw `glyphs` filled, then stroked over the fill.
    #[allow(clippy::too_many_arguments)] // Those of `PaintScene::draw_glyphs`
    pub(crate) fn draw_glyphs(
        &self,
        scene: &mut impl PaintScene,
        font: &FontData,
        font_size: f32,
        coords: &[i16],
        embolden: Vec2,
        transform: Affine,
        glyph_transform: Option<Affine>,
        glyphs: impl Iterator<Item = Glyph> + Clone,
    ) {
        draw(
            scene,
            font,
            font_size,
            coords,
            embolden,
            Fill::NonZero.into(),
            self.fill,
            transform,
            glyph_transform,
            glyphs.clone(),
        );
        let Some((width, color)) = self.stroke else {
            return;
        };
        let Ok(font_ref) = skrifa::FontRef::from_index(font.data.as_ref(), font.index) else {
            return;
        };
        // A colour glyph has its own colours, which a stroke would only paint again
        let color_glyphs = font_ref.color_glyphs();
        let bitmaps = font_ref.bitmap_strikes();
        let outlined = glyphs.filter(|glyph| {
            let id = skrifa::GlyphId::new(glyph.id);
            color_glyphs.get(id).is_none()
                && bitmaps.glyph_for_size(Size::new(font_size), id).is_none()
        });
        // Skia widens the stroke by a synthesized bold, about the font's own outline
        let stroke = Stroke::new(width + 2.0 * embolden.x.max(embolden.y))
            .with_join(Join::Miter)
            .with_miter_limit(MITER_LIMIT);
        draw(
            scene,
            font,
            font_size,
            coords,
            Vec2::ZERO,
            (&stroke).into(),
            color,
            transform,
            glyph_transform,
            outlined,
        );
    }
}

#[allow(clippy::too_many_arguments)] // Those of `PaintScene::draw_glyphs`
fn draw(
    scene: &mut impl PaintScene,
    font: &FontData,
    font_size: f32,
    coords: &[i16],
    embolden: Vec2,
    style: StyleRef<'_>,
    color: Color,
    transform: Affine,
    glyph_transform: Option<Affine>,
    glyphs: impl Iterator<Item = Glyph> + Clone,
) {
    scene.draw_glyphs(
        font,
        font_size,
        !crate::FONT_EMBOLDEN_ENABLED, // hint
        coords,
        embolden,
        style,
        &Paint::from(color),
        1.0, // alpha
        transform,
        glyph_transform,
        glyphs,
    );
}
