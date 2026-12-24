//! Glyphs an inline layout draws beside its text: the hyphen at the end of a line broken
//! at a soft hyphen (css-text-3 §5.4) and `text-emphasis` marks (css-text-decor-3 §3).

use anyrender::PaintScene;
use blitz_dom::node::TextBrush;
use blitz_dom::util::ToColorColor as _;
use blitz_dom::{BaseDocument, NodeId};
use kurbo::Affine;
use parley::{Layout, PositionedLayoutItem};
use style::values::computed::TextEmphasisPosition;

use crate::color::{Color, ToColorColor as _};
use crate::glyph_paint::{GlyphPaint, Ink, node_ink};
use crate::text::{LineText, LineTransform, is_visible, platform_embolden};
use crate::text_overflow::LineCuts;

/// Draw the hyphen of each of `lines` that breaks at a soft hyphen, after the line's last
/// glyph, in that run's font and its node's colour.
pub(crate) fn draw_line_hyphens(
    scene: &mut impl PaintScene,
    lines: &[LineText<'_>],
    doc: &BaseDocument,
    line_transform: LineTransform<'_>,
    scale: f64,
    cuts: &LineCuts,
) {
    for text in lines {
        let (Some(hyphen), Some(last)) = (text.hyphen, text.runs.last()) else {
            continue;
        };
        let node_id = last.node_id();
        if !is_visible(doc, node_id) {
            continue;
        }
        let glyph_run = &last.glyph_run;
        let x = glyph_run.offset() + glyph_run.advance();
        if !cuts.get(text.index).keeps(x, 0.0) {
            continue;
        }
        let run = glyph_run.run();
        node_text_ink(doc, node_id, scale).draw_glyphs(
            scene,
            run.font(),
            run.font_size(),
            run.normalized_coords(),
            platform_embolden(run.font_size(), scale),
            line_transform(&text.line),
            None,
            std::iter::once(anyrender::Glyph {
                id: hyphen,
                x,
                y: glyph_run.baseline(),
            }),
        );
    }
}

/// Draw the emphasis marks of `lines`, centred over (`over`) or under (`under`) their
/// characters just outside the run's ascent or descent, as Blink places them. A mark is
/// filled with `text-emphasis-color` and stroked as its character is.
pub(crate) fn draw_emphasis_marks(
    scene: &mut impl PaintScene,
    lines: &[LineText<'_>],
    doc: &BaseDocument,
    line_transform: LineTransform<'_>,
    scale: f64,
    cuts: &LineCuts,
) {
    // The paint and side of the node the previous mark belonged to.
    let mut node_paint: Option<(NodeId, Ink, bool)> = None;
    for text in lines.iter().filter(|text| !text.marks.is_empty()) {
        let transform = line_transform(&text.line);
        let cut = cuts.get(text.index);
        for placed in &text.marks {
            let node_id = placed.node_id;
            if !cut.keeps(placed.x, placed.advance) || !is_visible(doc, node_id) {
                continue;
            }
            let (ink, is_under) = match node_paint {
                Some((id, ink, is_under)) if id == node_id => (ink, is_under),
                _ => {
                    let (color, is_under) = emphasis_paint(doc, node_id);
                    let ink = node_ink(doc, node_id, color, scale);
                    node_paint = Some((node_id, ink, is_under));
                    (ink, is_under)
                }
            };
            let (mark_ascent, mark_descent) = first_line_extent(placed.mark);
            let baseline = if is_under {
                placed.baseline + placed.descent + mark_ascent
            } else {
                placed.baseline - placed.ascent - mark_descent
            };
            let origin = (
                placed.x + (placed.advance - placed.mark.full_width()) / 2.0,
                baseline,
            );
            draw_mark(scene, placed.mark, ink, transform, scale, origin);
        }
    }
}

fn glyph_run<'a>(
    item: PositionedLayoutItem<'a, TextBrush>,
) -> Option<parley::GlyphRun<'a, TextBrush>> {
    match item {
        PositionedLayoutItem::GlyphRun(glyph_run) => Some(glyph_run),
        PositionedLayoutItem::InlineBox(_) => None,
    }
}

/// The ascent and descent of a mark layout's only line.
fn first_line_extent(mark: &Layout<TextBrush>) -> (f32, f32) {
    mark.lines().next().map_or((0.0, 0.0), |line| {
        (line.metrics().ascent, line.metrics().descent)
    })
}

/// Draw `mark` with its first baseline at `origin`.
pub(crate) fn draw_mark(
    scene: &mut impl PaintScene,
    mark: &Layout<TextBrush>,
    ink: Ink,
    transform: Affine,
    scale: f64,
    origin: (f32, f32),
) {
    for line in mark.lines() {
        let shift = Affine::translate((
            f64::from(origin.0),
            f64::from(origin.1 - line.metrics().baseline),
        ));
        for glyph_run in line.items().filter_map(glyph_run) {
            let run = glyph_run.run();
            ink.draw_glyphs(
                scene,
                run.font(),
                run.font_size(),
                run.normalized_coords(),
                platform_embolden(run.font_size(), scale),
                transform * shift,
                None,
                glyph_run.positioned_glyphs().map(|glyph| anyrender::Glyph {
                    id: glyph.id as _,
                    x: glyph.x,
                    y: glyph.y,
                }),
            );
        }
    }
}

/// The paint of `node_id`'s text.
fn node_text_ink(doc: &BaseDocument, node_id: NodeId, scale: f64) -> Ink {
    doc.get_node(node_id)
        .and_then(|node| node.primary_styles())
        .map_or_else(
            || GlyphPaint::default().ink(Color::BLACK, scale),
            |styles| {
                let color = styles.get_inherited_text().color.as_color_color();
                GlyphPaint::of(&styles).ink(color, scale)
            },
        )
}

/// `node_id`'s `text-emphasis-color` and whether `text-emphasis-position` puts its marks
/// under the text (`auto` and `over` both draw over horizontal text).
fn emphasis_paint(doc: &BaseDocument, node_id: NodeId) -> (Color, bool) {
    let Some(styles) = doc.get_node(node_id).and_then(|node| node.primary_styles()) else {
        return (Color::BLACK, false);
    };
    let text = styles.get_inherited_text();
    let color = text
        .text_emphasis_color
        .resolve_to_absolute(&styles.clone_color())
        .as_srgb_color();
    let is_under = text
        .text_emphasis_position
        .contains(TextEmphasisPosition::UNDER);
    (color, is_under)
}
