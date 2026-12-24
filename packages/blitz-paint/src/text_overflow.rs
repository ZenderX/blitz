//! `text-overflow` (css-overflow-4 §3): a line that overflows a box which clips it stops
//! at the last whole glyph cluster that leaves room for an ellipsis. Paint only: layout
//! is untouched. Inline boxes keep their whole backgrounds, as in Chrome.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use anyrender::PaintScene;
use blitz_dom::node::{NodeData, TextBrush, TextLayout};
use blitz_dom::util::ToColorColor as _;
use blitz_dom::{BaseDocument, NodeId};
use kurbo::Affine;
use parley::{InlineBoxKind, Layout, Line, PositionedLayoutItem};
use style::computed_values::direction::T as Direction;
use style::properties::ComputedValues;
use style::values::computed::Overflow;
use style::values::specified::box_::DisplayInside;
use style::values::specified::text::TextOverflowSide;

use crate::glyph_paint::GlyphPaint;
use crate::text::{LineTransform, split_lines};

const ELLIPSIS: &str = "\u{2026}";
/// Characters of a string value that are drawn: a page chooses the string.
const MAX_STRING: usize = 64;
/// Overflow in device px below which a line still fits: layout rounds boxes to pixels.
const SLACK: f32 = 1.0;

/// The span of one line, in its layout's coordinates, that still paints.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Cut {
    pub(crate) left: f32,
    pub(crate) right: f32,
}

impl Cut {
    const NONE: Self = Self {
        left: f32::NEG_INFINITY,
        right: f32::INFINITY,
    };

    /// Whether the glyph, cluster or box at `x` paints: whether its middle is kept.
    pub(crate) fn keeps(self, x: f32, advance: f32) -> bool {
        let middle = x + advance / 2.0;
        self.left <= middle && middle <= self.right
    }

    /// Whether any of `x0..x1` is kept.
    pub(crate) fn overlaps(self, x0: f32, x1: f32) -> bool {
        x1 > self.left && x0 < self.right
    }
}

/// The ellipses shaped in one paint, by the font and inherited text styles they take and
/// their string: a list of truncated labels shares them.
pub(crate) type ShapedEllipses = HashMap<(*const (), *const (), String), Rc<Layout<TextBrush>>>;

/// The cut of each line of one inline layout; lines past the end are whole.
// Shared: every pass over an inline root's groups takes them
#[derive(Clone, Default)]
pub(crate) struct LineCuts(Rc<Vec<Cut>>);

impl LineCuts {
    pub(crate) fn get(&self, line_index: usize) -> Cut {
        self.0.get(line_index).copied().unwrap_or(Cut::NONE)
    }

    fn set(&mut self, line_index: usize, cut: Cut) {
        let cuts = Rc::make_mut(&mut self.0);
        cuts.resize(line_index + 1, Cut::NONE);
        cuts[line_index] = cut;
    }

    /// The cut of one line, for a drawing handed that line alone.
    pub(crate) fn only(&self, line_index: usize) -> Self {
        let mut cuts = Self::default();
        cuts.set(line_index, self.get(line_index));
        cuts
    }

    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }
}

/// What an inline root's lines end in where they overflow.
pub(crate) struct TextOverflow {
    /// The inline root.
    root: NodeId,
    /// The block whose font and colour the ellipses take.
    block: NodeId,
    /// The string at the left and at the right; `None` only clips.
    sides: [Option<String>; 2],
    is_rtl: bool,
    /// A line that ends in an ellipsis whether or not it overflows.
    forced_line: Option<usize>,
    /// The end side cuts the forced line alone: `text-overflow` asks for nothing there.
    forced_only: bool,
}

/// The lines of one inline layout that are cut short.
pub(crate) struct Truncation {
    root: NodeId,
    block: NodeId,
    pub(crate) cuts: LineCuts,
    /// Atomic inlines past a cut.
    pub(crate) hidden_boxes: HashSet<NodeId>,
    layouts: [Option<Rc<Layout<TextBrush>>>; 2],
    /// The line, side and left edge of each ellipsis.
    ellipses: Vec<(usize, usize, f32)>,
}

impl TextOverflow {
    /// The `text-overflow` that applies to the inline root `root`, with line
    /// `forced_line` ending in an ellipsis even if it fits. `None` leaves its lines alone.
    pub(crate) fn of(doc: &BaseDocument, root: NodeId, forced_line: Option<usize>) -> Option<Self> {
        let node = doc.get_node(root)?;
        // An anonymous block takes the value of the block container it sits in
        let block = match node.data {
            NodeData::AnonymousBlock(_) => node.parent?,
            _ => root,
        };
        let styles = doc.get_node(block)?.primary_styles()?;
        let is_block_container = block == root
            || matches!(
                styles.clone_display().inside(),
                DisplayInside::Flow | DisplayInside::FlowRoot | DisplayInside::TableCell
            );
        let is_rtl = styles.get_inherited_box().direction == Direction::Rtl;
        let mut sides = if is_block_container && styles.get_box().overflow_x != Overflow::Visible {
            sides(&styles, is_rtl)
        } else {
            [None, None]
        };
        let end_side = usize::from(!is_rtl);
        let forced_only = forced_line.is_some() && sides[end_side].is_none();
        if forced_only {
            sides[end_side] = Some(ELLIPSIS.to_owned());
        }
        sides.iter().any(Option::is_some).then_some(Self {
            root,
            block,
            sides,
            is_rtl,
            forced_line,
            forced_only,
        })
    }

    /// Cut the lines of `text_layout` that overflow a content box `inline_size` device px
    /// wide. `None` when every line fits.
    pub(crate) fn truncate(
        self,
        doc: &BaseDocument,
        text_layout: &TextLayout,
        inline_size: f32,
        shaped: &mut ShapedEllipses,
    ) -> Option<Truncation> {
        let mut truncation = Truncation {
            root: self.root,
            block: self.block,
            cuts: LineCuts::default(),
            hidden_boxes: HashSet::new(),
            layouts: [None, None],
            ellipses: Vec::new(),
        };
        let end_side = usize::from(!self.is_rtl);
        for (line_index, line) in text_layout.layout.lines().enumerate() {
            let metrics = line.metrics();
            // Floats narrow a line within the content box
            let left = metrics.inline_min_coord.max(0.0);
            let right = if metrics.inline_max_coord > metrics.inline_min_coord {
                inline_size.min(metrics.inline_max_coord)
            } else {
                inline_size
            };
            let mut start = metrics.inline_min_coord + metrics.offset;
            let mut end = start + metrics.advance;
            if self.is_rtl {
                start += metrics.trailing_whitespace;
            } else {
                end -= metrics.trailing_whitespace;
            }
            let mut is_cut = [start < left - SLACK, end > right + SLACK];
            if self.forced_line == Some(line_index) {
                is_cut[end_side] = true;
            } else if self.forced_only {
                is_cut[end_side] = false;
            }
            let mut widths = [None, None];
            for side in 0..2 {
                let Some(string) = self.sides[side].as_deref().filter(|_| is_cut[side]) else {
                    continue;
                };
                let layout = truncation.layouts[side]
                    .get_or_insert_with(|| shape(doc, self.block, string, shaped));
                widths[side] = Some(layout.full_width());
            }
            if widths == [None, None] {
                continue;
            }

            let (mut units, boxes) = units(&line);
            // Trailing white space hangs: an ellipsis never follows it on a line that fits
            units.retain(|&[x0, x1]| {
                if self.is_rtl {
                    x1 > start + 0.01
                } else {
                    x0 < end - 0.01
                }
            });
            let cut = cut_line(&units, [left, right], widths);
            truncation.cuts.set(line_index, cut);
            if let Some(width) = widths[0] {
                truncation.ellipses.push((line_index, 0, cut.left - width));
            }
            if widths[1].is_some() {
                truncation.ellipses.push((line_index, 1, cut.right));
            }
            truncation.hidden_boxes.extend(
                boxes
                    .into_iter()
                    .filter(|&(_, x, width)| !cut.keeps(x, width))
                    .map(|(id, ..)| id),
            );
        }
        (!truncation.ellipses.is_empty()).then_some(truncation)
    }
}

impl Truncation {
    /// Draw the ellipses, and with `with_shadows` the shadows the block casts from them.
    #[allow(clippy::too_many_arguments)] // The state of the line pass being drawn
    pub(crate) fn draw_ellipses(
        &self,
        scene: &mut impl PaintScene,
        doc: &BaseDocument,
        text_layout: &TextLayout,
        line_local: LineTransform<'_>,
        element_transform: Affine,
        scale: f64,
        with_shadows: bool,
    ) {
        let Some(block) = doc.get_node(self.block) else {
            return;
        };
        let Some(styles) = block.primary_styles() else {
            return;
        };
        let first_line = doc.get_node(self.root).and_then(|n| n.first_line_styles());
        let mut ellipses = self.ellipses.iter().peekable();
        for (line_index, line) in text_layout.layout.lines().enumerate() {
            while let Some(&(_, side, x)) = ellipses.next_if(|ellipsis| ellipsis.0 == line_index) {
                let Some(layout) = &self.layouts[side] else {
                    continue;
                };
                let style = first_line
                    .as_deref()
                    .filter(|_| line_index == 0)
                    .unwrap_or(&styles);
                let color = style.get_inherited_text().color.as_color_color();
                let ink = GlyphPaint::of(style).ink(color, scale);
                let local = line_local(&line);
                let transform = element_transform * local;
                let origin = (x, line.metrics().baseline);
                if with_shadows {
                    let lines = split_lines(layout, None, false, 1, |_| 0).remove(0);
                    crate::text_shadow::draw_text_shadows(
                        scene,
                        doc,
                        &lines,
                        element_transform,
                        scale,
                        |shadow, _| {
                            crate::text_marks::draw_mark(shadow, layout, ink, local, scale, origin);
                        },
                    );
                }
                crate::text_marks::draw_mark(scene, layout, ink, transform, scale, origin);
            }
        }
    }
}

fn shape(
    doc: &BaseDocument,
    block: NodeId,
    string: &str,
    shaped: &mut ShapedEllipses,
) -> Rc<Layout<TextBrush>> {
    let styles = doc.get_node(block).and_then(|node| node.primary_styles());
    let Some(styles) = styles else {
        return Rc::new(doc.layout_block_text(block, string));
    };
    let font: *const _ = styles.get_font();
    let text: *const _ = styles.get_inherited_text();
    let key = (font.cast(), text.cast(), string.to_owned());
    shaped
        .entry(key)
        .or_insert_with(|| Rc::new(doc.layout_block_text(block, string)))
        .clone()
}

/// The strings `text-overflow` puts at the left and right of a line.
fn sides(styles: &ComputedValues, is_rtl: bool) -> [Option<String>; 2] {
    let value = &styles.get_text().text_overflow;
    let string = |side: &TextOverflowSide| match side {
        TextOverflowSide::Clip => None,
        TextOverflowSide::Ellipsis => Some(ELLIPSIS.to_owned()),
        TextOverflowSide::String(string) => Some(string.0.chars().take(MAX_STRING).collect()),
    };
    // One value is the end side; two are left and right
    if !value.sides_are_logical {
        [string(&value.first), string(&value.second)]
    } else if is_rtl {
        [string(&value.second), None]
    } else {
        [None, string(&value.second)]
    }
}

/// The left and right of each glyph cluster and atomic inline of `line`, left to right,
/// and the node, left and width of each atomic inline.
#[allow(clippy::type_complexity)] // Named by the doc comment, built once
fn units(line: &Line<'_, TextBrush>) -> (Vec<[f32; 2]>, Vec<(NodeId, f32, f32)>) {
    let mut units: Vec<[f32; 2]> = Vec::new();
    let mut boxes = Vec::new();
    // parley splits a run at each style change, so its glyphs are walked once across them
    let mut run_index = None;
    let mut glyphs = Vec::new().into_iter();
    for item in line.items() {
        match item {
            PositionedLayoutItem::GlyphRun(glyph_run) => {
                let run = glyph_run.run();
                if run_index.replace(run.index()) != Some(run.index()) {
                    glyphs = run
                        .visual_clusters()
                        .flat_map(|cluster| {
                            cluster
                                .glyphs()
                                .enumerate()
                                .map(|(index, glyph)| (index == 0, glyph.advance))
                        })
                        .collect::<Vec<_>>()
                        .into_iter();
                }
                let mut x = glyph_run.offset();
                for (starts_cluster, advance) in glyphs.by_ref().take(glyph_run.glyphs().count()) {
                    match units.last_mut() {
                        Some(unit) if !starts_cluster => unit[1] += advance,
                        _ => units.push([x, x + advance]),
                    }
                    x += advance;
                }
            }
            PositionedLayoutItem::InlineBox(inline_box) => {
                run_index = None;
                if inline_box.kind == InlineBoxKind::InFlow {
                    units.push([inline_box.x, inline_box.x + inline_box.width]);
                    let id = NodeId::from_u64(inline_box.id);
                    boxes.push((id, inline_box.x, inline_box.width));
                }
            }
        }
    }
    (units, boxes)
}

/// What stays of a line of `units` between `edges`, with room for an ellipsis of each
/// width in `ellipses`; `None` leaves that side whole. The first unit from the other
/// side is never dropped, however narrow the room.
fn cut_line(units: &[[f32; 2]], edges: [f32; 2], ellipses: [Option<f32>; 2]) -> Cut {
    let mut cut = Cut::NONE;
    if let Some(width) = ellipses[0] {
        let limit = edges[0] + width - 0.01;
        let last = units.iter().map(|u| u[0]).fold(f32::NEG_INFINITY, f32::max);
        let fitting = units.iter().map(|u| u[0]).filter(|&x| x >= limit);
        cut.left = fitting.fold(last, f32::min);
    }
    if let Some(width) = ellipses[1] {
        let limit = edges[1] - width + 0.01;
        let first = units.iter().map(|u| u[1]).fold(f32::INFINITY, f32::min);
        let fitting = units.iter().map(|u| u[1]).filter(|&x| x <= limit);
        cut.right = fitting.fold(first, f32::max);
    }
    cut
}

#[cfg(test)]
mod tests {
    use super::*;

    const UNITS: [[f32; 2]; 4] = [[0.0, 10.0], [10.0, 20.0], [20.0, 30.0], [30.0, 40.0]];

    #[test]
    fn a_cut_stops_at_the_last_cluster_that_leaves_room() {
        let cut = cut_line(&UNITS, [0.0, 35.0], [None, Some(8.0)]);
        assert_eq!(cut.right, 20.0);
        assert_eq!(cut.left, f32::NEG_INFINITY);
        let cut = cut_line(&UNITS, [5.0, 40.0], [Some(8.0), None]);
        assert_eq!(cut.left, 20.0);
    }

    // A box narrower than one glyph must still show that there is text
    #[test]
    fn the_first_cluster_is_never_dropped() {
        assert_eq!(cut_line(&UNITS, [0.0, 2.0], [None, Some(8.0)]).right, 10.0);
        assert_eq!(cut_line(&UNITS, [38.0, 40.0], [Some(8.0), None]).left, 30.0);
    }

    // line-clamp forces an ellipsis onto a last line that fits
    #[test]
    fn a_line_that_fits_keeps_all_its_text_before_a_forced_ellipsis() {
        assert_eq!(
            cut_line(&UNITS, [0.0, 100.0], [None, Some(8.0)]).right,
            40.0
        );
    }
}
