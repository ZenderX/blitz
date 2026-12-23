//! Glyphs an inline layout draws beside its text: the hyphen at the end of a line broken
//! at a soft hyphen (css-text-3 §5.4) and `text-emphasis` marks (css-text-decor-3 §3).

use std::collections::HashSet;
use std::ops::Range;

use anyrender::PaintScene;
use blitz_dom::node::{TextBrush, TextLayout};
use blitz_dom::util::ToColorColor as _;
use blitz_dom::{BaseDocument, NodeId};
use kurbo::Affine;
use parley::{Layout, PositionedLayoutItem};
use style::values::computed::TextEmphasisPosition;

use crate::color::{Color, ToColorColor as _};
use crate::glyph_paint::{GlyphPaint, Ink, node_ink};
use crate::text::{LineTransform, is_visible, platform_embolden};
use crate::text_overflow::LineCuts;

/// Draw the hyphen of each line of `text_layout` that breaks at a soft hyphen, after the
/// line's last glyph, in that run's font and its node's colour.
#[allow(clippy::too_many_arguments)] // The state of the line pass being drawn
pub(crate) fn draw_line_hyphens(
    scene: &mut impl PaintScene,
    text_layout: &TextLayout,
    doc: &BaseDocument,
    line_transform: LineTransform<'_>,
    scale: f64,
    line_range: Range<usize>,
    only_nodes: &HashSet<NodeId>,
    cuts: &LineCuts,
) {
    for line_index in line_range {
        let Some(line) = text_layout.layout.get(line_index) else {
            continue;
        };
        let transform = line_transform(&line);
        let Some(hyphen) = text_layout.line_hyphen(&line) else {
            continue;
        };
        let Some(glyph_run) = line.items().filter_map(glyph_run).last() else {
            continue;
        };
        let node_id = glyph_run.style().brush.id;
        if (!only_nodes.is_empty() && !only_nodes.contains(&node_id)) || !is_visible(doc, node_id) {
            continue;
        }
        let x = glyph_run.offset() + glyph_run.advance();
        if !cuts.get(line_index).keeps(x, 0.0) {
            continue;
        }
        let run = glyph_run.run();
        node_text_ink(doc, node_id, scale).draw_glyphs(
            scene,
            run.font(),
            run.font_size(),
            run.normalized_coords(),
            platform_embolden(run.font_size(), scale),
            transform,
            None,
            std::iter::once(anyrender::Glyph {
                id: hyphen.glyph_id,
                x,
                y: glyph_run.baseline(),
            }),
        );
    }
}

/// Draw each emphasis mark of `text_layout`, centred over (`over`) or under (`under`) its
/// character just outside the run's ascent or descent, as Blink places it. The mark is
/// filled with `text-emphasis-color` and stroked as its character is.
#[allow(clippy::too_many_arguments)] // The state of the line pass being drawn
pub(crate) fn draw_emphasis_marks(
    scene: &mut impl PaintScene,
    text_layout: &TextLayout,
    doc: &BaseDocument,
    line_transform: LineTransform<'_>,
    scale: f64,
    line_range: Range<usize>,
    only_nodes: &HashSet<NodeId>,
    cuts: &LineCuts,
) {
    if text_layout.emphasis_marks.is_empty() {
        return;
    }
    // The paint and side of the node the previous mark belonged to.
    let mut node_paint: Option<(NodeId, Ink, bool)> = None;
    for line_index in line_range {
        let Some(line) = text_layout.layout.get(line_index) else {
            continue;
        };
        let transform = line_transform(&line);
        let cut = cuts.get(line_index);
        let mut drawn_run = None;
        for glyph_run in line.items().filter_map(glyph_run) {
            let run = glyph_run.run();
            // Every glyph run of one run is walked at once, from the first's offset.
            if drawn_run == Some(run.index()) {
                continue;
            }
            drawn_run = Some(run.index());
            let metrics = run.metrics();
            let mut x = glyph_run.offset();
            for cluster in run.visual_clusters() {
                let advance = cluster.advance();
                if let Some(mark) = text_layout
                    .emphasis_mark(&cluster)
                    .filter(|_| cut.keeps(x, advance))
                {
                    let node_id = cluster.first_style().brush.id;
                    if (!only_nodes.is_empty() && !only_nodes.contains(&node_id))
                        || !is_visible(doc, node_id)
                    {
                        x += advance;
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
                    let (mark_ascent, mark_descent) = first_line_extent(mark);
                    let baseline = if is_under {
                        glyph_run.baseline() + metrics.descent + mark_ascent
                    } else {
                        glyph_run.baseline() - metrics.ascent - mark_descent
                    };
                    let origin = (x + (advance - mark.full_width()) / 2.0, baseline);
                    draw_mark(scene, mark, ink, transform, scale, origin);
                }
                x += advance;
            }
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
