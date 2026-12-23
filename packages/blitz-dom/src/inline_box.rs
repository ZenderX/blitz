//! Non-atomic inline boxes (`<span>`), which have no layout box: each is a span of its inline
//! root's text, whose margin, border and padding take their room on the line as edge boxes.
//!
//! Their fragments are rebuilt from the runs and boxes of each line, for paint, client rects
//! and hit testing alike.

use std::collections::HashMap;

use blitz_traits::node_id::NodeId;
use parley::{InlineBoxKind, PositionedLayoutItem};
use style::computed_values::visibility::T as Visibility;
use style::properties::ComputedValues;
use style::values::computed::CSSPixelLength;
use style::values::generics::length::GenericMargin;
use style::values::specified::box_::{DisplayInside, DisplayOutside};
use taffy::Rect;

use crate::NodeTree;
use crate::node::TextLayout;

/// Sets an edge box's id apart from the node id of an atomic box.
const EDGE_ID: u64 = 1 << 63;

/// The most a hostile length may move an edge, in CSS px.
const MAX_SIDE: f32 = 1e6;

/// How far apart two pieces on a line may be and still be one fragment, in layout units.
const JOIN: f32 = 0.5;

pub(crate) fn edge_box_id(node_id: NodeId) -> u64 {
    node_id.as_u64() ^ EDGE_ID
}

/// The inline element whose edge the box with id `id` holds.
pub fn edge_box_owner(id: u64) -> NodeId {
    NodeId::from_u64(id ^ EDGE_ID)
}

/// The margin, border and padding of a non-atomic inline box, in CSS px. All zero in a
/// vertical writing mode, where inline boxes are not decorated.
#[derive(Clone, Copy, Debug)]
pub struct InlineSides {
    pub margin: Rect<f32>,
    pub border: Rect<f32>,
    pub padding: Rect<f32>,
    /// Whether the box starts at its right side.
    pub is_rtl: bool,
}

impl InlineSides {
    /// The sides of `style`, percentages taken of `base`.
    pub fn of(style: &ComputedValues, base: f32) -> Self {
        let zero = Rect {
            left: 0.0,
            right: 0.0,
            top: 0.0,
            bottom: 0.0,
        };
        let is_rtl = !style.writing_mode.is_bidi_ltr();
        if style.writing_mode.is_vertical() {
            return Self {
                margin: zero,
                border: zero,
                padding: zero,
                is_rtl,
            };
        }
        let base = CSSPixelLength::new(base);
        let bounded = |px: f32| {
            if px.is_nan() {
                0.0
            } else {
                px.clamp(-MAX_SIDE, MAX_SIDE)
            }
        };
        let margin = |margin| match margin {
            GenericMargin::LengthPercentage(value) => {
                let value: style::values::computed::LengthPercentage = value;
                bounded(value.resolve(base).px())
            }
            _ => 0.0,
        };
        let padding = |value: style::values::computed::NonNegativeLengthPercentage| {
            bounded(value.0.resolve(base).px()).max(0.0)
        };
        let border = style.get_border();
        let width = |width: &style::values::computed::BorderSideWidth,
                     line: style::values::specified::border::BorderStyle| {
            if line.none_or_hidden() {
                0.0
            } else {
                bounded(width.0.to_f32_px())
            }
        };
        Self {
            margin: Rect {
                left: margin(style.clone_margin_left()),
                right: margin(style.clone_margin_right()),
                top: 0.0,
                bottom: 0.0,
            },
            border: Rect {
                left: width(&border.border_left_width, border.border_left_style),
                right: width(&border.border_right_width, border.border_right_style),
                top: width(&border.border_top_width, border.border_top_style),
                bottom: width(&border.border_bottom_width, border.border_bottom_style),
            },
            padding: Rect {
                left: padding(style.clone_padding_left()),
                right: padding(style.clone_padding_right()),
                top: padding(style.clone_padding_top()),
                bottom: padding(style.clone_padding_bottom()),
            },
            is_rtl,
        }
    }

    /// Whether the box takes room on its line.
    pub fn has_inline_edges(&self) -> bool {
        [self.margin, self.border, self.padding]
            .iter()
            .any(|side| side.left != 0.0 || side.right != 0.0)
    }

    /// Whether the border box reaches past the content area.
    pub fn has_box(&self) -> bool {
        [self.border, self.padding].iter().any(|side| {
            side.left != 0.0 || side.right != 0.0 || side.top != 0.0 || side.bottom != 0.0
        })
    }

    pub fn is_zero(&self) -> bool {
        !self.has_box() && !self.has_inline_edges()
    }

    fn is_left(&self, kind: InlineBoxKind) -> bool {
        (kind == InlineBoxKind::SpanStart) != self.is_rtl
    }

    /// The room the edge box of `kind` takes on the line.
    pub(crate) fn edge_width(&self, kind: InlineBoxKind) -> f32 {
        if self.is_left(kind) {
            self.margin.left + self.border.left + self.padding.left
        } else {
            self.margin.right + self.border.right + self.padding.right
        }
    }
}

/// The piece of an inline box on one line, in layout units.
pub struct InlineFragment {
    pub line: usize,
    x0: f32,
    x1: f32,
    /// White space hanging off the left and right ends of the line, which nothing paints.
    hang: [f32; 2],
    pub baseline: f32,
    ascent: f32,
    descent: f32,
    has_run: bool,
    /// The nodes of the visible runs in it.
    pub nodes: Vec<NodeId>,
    /// Its atomic inlines.
    pub boxes: Vec<NodeId>,
}

impl InlineFragment {
    /// The left and right of the border box.
    pub fn inline_extent(&self) -> (f32, f32) {
        let x0 = self.x0 + self.hang[0];
        (x0, (self.x1 - self.hang[1]).max(x0))
    }
}

/// One inline element and its fragments.
pub struct InlineElement<T> {
    pub node_id: NodeId,
    pub data: T,
    pub sides: InlineSides,
    /// Ascent and descent of the element's own font, once a run of its own is seen.
    font: Option<(f32, f32)>,
    pub fragments: Vec<InlineFragment>,
}

impl<T> InlineElement<T> {
    /// Top and bottom of `fragment`'s border box: the content area of the element's own
    /// font around the baseline, and its padding and border around that.
    pub fn block_extent(&self, text: &TextLayout, fragment: &InlineFragment) -> (f64, f64) {
        let nested = fragment
            .has_run
            .then_some((fragment.ascent, fragment.descent));
        let strut = text.layout.strut().map(|s| (s.ascent, s.descent));
        let (mut ascent, mut descent) = self
            .font
            .or(nested)
            .or(strut)
            .unwrap_or((fragment.ascent, fragment.descent));
        let baseline = f64::from(fragment.baseline);
        if !self.sides.has_box() {
            return (baseline - f64::from(ascent), baseline + f64::from(descent));
        }
        // Chrome rounds the content area before adding the sides
        (ascent, descent) = (ascent.round(), descent.round());
        let scale = text.layout.scale();
        let above = (self.sides.padding.top + self.sides.border.top) * scale;
        let below = (self.sides.padding.bottom + self.sides.border.bottom) * scale;
        (
            baseline - f64::from(ascent + above),
            baseline + f64::from(descent + below),
        )
    }
}

/// The inline elements of the inline root `root` which `want` keeps, each before the
/// elements inside it. Percentages are of `base` CSS px.
pub fn inline_elements<T>(
    nodes: &NodeTree,
    root: NodeId,
    text: &TextLayout,
    base: f32,
    mut want: impl FnMut(NodeId, &ComputedValues) -> Option<T>,
) -> Vec<InlineElement<T>> {
    let scale = text.layout.scale();
    let mut found: Vec<InlineElement<T>> = Vec::new();
    // Index into `found` of each node walked; `None` when it is not kept
    let mut walked: HashMap<NodeId, Option<usize>> = HashMap::new();
    let mut path: Vec<NodeId> = Vec::new();

    for (line_index, line) in text.layout.lines().enumerate() {
        let metrics = line.metrics();
        let line_start = metrics.inline_min_coord + metrics.offset;
        let line_end = line_start + metrics.advance;
        // Parley reports no trailing white space for a right-to-left run, so it is summed
        // here: the space at the logical end of the run at the line's left
        let left_hang: f32 = match line.runs().next() {
            Some(run) if text.layout.is_rtl() && run.is_rtl() => run
                .clusters()
                // Logical order: the sum restarts at each cluster which is no space
                .fold(0.0, |spaces, cluster| {
                    if cluster.is_space_or_nbsp() {
                        spaces + cluster.advance()
                    } else {
                        0.0
                    }
                }),
            _ => 0.0,
        };
        for item in line.items() {
            let (node_id, x0, x1, run, atomic, edge) = match item {
                PositionedLayoutItem::GlyphRun(glyph_run) => {
                    let x0 = glyph_run.offset();
                    let font = glyph_run.run().metrics();
                    (
                        Some(glyph_run.style().brush.id),
                        x0,
                        x0 + glyph_run.advance(),
                        Some((glyph_run.baseline(), font.ascent, font.descent)),
                        None,
                        None,
                    )
                }
                PositionedLayoutItem::InlineBox(ibox) => {
                    let (x0, x1) = (ibox.x, ibox.x + ibox.width);
                    match ibox.kind {
                        InlineBoxKind::InFlow => {
                            let id = NodeId::from_u64(ibox.id);
                            let parent = nodes.get(id).and_then(|node| node.parent);
                            (parent, x0, x1, None, Some(id), None)
                        }
                        InlineBoxKind::SpanStart | InlineBoxKind::SpanEnd => {
                            let id = edge_box_owner(ibox.id);
                            (Some(id), x0, x1, None, None, Some(ibox.kind))
                        }
                        InlineBoxKind::OutOfFlow | InlineBoxKind::CustomOutOfFlow => continue,
                    }
                }
            };

            path.clear();
            let mut next = node_id;
            while let Some(id) = next.filter(|&id| id != root) {
                let Some(node) = nodes.get(id) else {
                    break;
                };
                // A block ends the inline boxes: an anonymous root has one for a parent
                let is_inline = node.primary_styles().is_some_and(|styles| {
                    let display = styles.clone_display();
                    display.is_contents() || is_inline_box(&styles)
                });
                if !is_inline {
                    break;
                }
                path.push(id);
                next = node.parent;
            }

            let is_visible_run = run.is_some()
                && node_id
                    .and_then(|id| nodes.get(id))
                    .and_then(|node| node.primary_styles())
                    .is_some_and(|styles| {
                        styles.get_inherited_box().visibility == Visibility::Visible
                    });
            for &id in path.iter().rev() {
                let index = *walked.entry(id).or_insert_with(|| {
                    let styles = nodes.get(id)?.primary_styles()?;
                    let data = want(id, &styles)?;
                    found.push(InlineElement {
                        node_id: id,
                        data,
                        sides: InlineSides::of(&styles, base),
                        font: None,
                        fragments: Vec::new(),
                    });
                    Some(found.len() - 1)
                });
                let Some(element) = index.map(|index| &mut found[index]) else {
                    continue;
                };
                let is_own = node_id == Some(id);
                // An element's own margin lies outside its border box
                let (mut x0, mut x1) = (x0, x1);
                if let Some(kind) = edge.filter(|_| is_own) {
                    if element.sides.is_left(kind) {
                        x0 += element.sides.margin.left * scale;
                    } else {
                        x1 -= element.sides.margin.right * scale;
                    }
                }
                if let Some((_, ascent, descent)) = run.filter(|_| is_own) {
                    element.font.get_or_insert((ascent, descent));
                }
                let joins = element.fragments.last().is_some_and(|last| {
                    last.line == line_index && x0 <= last.x1 + JOIN && x1 >= last.x0 - JOIN
                });
                if !joins {
                    element.fragments.push(InlineFragment {
                        line: line_index,
                        x0,
                        x1,
                        hang: [0.0; 2],
                        baseline: metrics.baseline,
                        ascent: metrics.ascent,
                        descent: metrics.descent,
                        has_run: false,
                        nodes: Vec::new(),
                        boxes: Vec::new(),
                    });
                }
                let Some(fragment) = element.fragments.last_mut() else {
                    continue;
                };
                fragment.x0 = fragment.x0.min(x0);
                fragment.x1 = fragment.x1.max(x1);
                // A line's white space hangs off the end its direction reads towards
                if text.layout.is_rtl() {
                    if fragment.x0 <= line_start + JOIN {
                        fragment.hang[0] = left_hang;
                    }
                } else if fragment.x1 >= line_end - JOIN {
                    fragment.hang[1] = metrics.trailing_whitespace;
                }
                if let Some((baseline, ascent, descent)) = run
                    && (is_own || !fragment.has_run)
                {
                    fragment.baseline = baseline;
                    fragment.ascent = ascent;
                    fragment.descent = descent;
                    fragment.has_run = true;
                }
                if let Some(atomic) = atomic {
                    fragment.boxes.push(atomic);
                } else if let Some(node_id) = node_id.filter(|_| is_visible_run)
                    && fragment.nodes.last() != Some(&node_id)
                {
                    fragment.nodes.push(node_id);
                }
            }
        }
    }
    found
}

/// Whether `style` makes a non-atomic inline box.
pub(crate) fn is_inline_box(style: &ComputedValues) -> bool {
    let display = style.clone_display();
    display.outside() == DisplayOutside::Inline && display.inside() == DisplayInside::Flow
}
