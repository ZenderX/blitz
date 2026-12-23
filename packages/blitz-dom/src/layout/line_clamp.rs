//! `-webkit-line-clamp` (css-overflow-4, legacy `-webkit-box`). The box ends after its
//! Nth line, counted through the blocks of its own formatting context. Later lines are
//! still laid out and paint as overflow, as in Chrome.

use blitz_traits::node_id::NodeId;
use parley::Layout;
use style::computed_values::_moz_box_orient::T as BoxOrient;
use style::values::specified::box_::DisplayInside;
use taffy::{
    BlockContext, CoreStyle as _, Display, LayoutInput, LayoutOutput, MaybeMath as _,
    MaybeResolve as _, RequestedAxis, ResolveOrZero as _, RunMode, Size, compute_block_layout,
};

use super::resolve_calc_value;
use crate::BaseDocument;
use crate::node::{LineClampCut, Node, TextBrush, TextLayout};

/// The lines the box of `node` keeps, if it is a `-webkit-box` the style adjuster turned
/// into a clamped block.
pub(crate) fn clamped_lines(node: &Node) -> Option<usize> {
    let styles = node.primary_styles()?;
    let style = styles.get_box();
    let lines = usize::try_from(style._webkit_line_clamp.0).ok()?;
    let is_clamp = lines > 0
        && style._moz_box_orient == BoxOrient::Vertical
        && style.original_display.inside() == DisplayInside::WebkitBox
        && style.display.inside() == DisplayInside::FlowRoot
        && node
            .element_data()
            .is_some_and(|el| !el.layout_flow.is_vertical());
    is_clamp.then_some(lines)
}

/// The lines of one inline layout, without the empty one after a trailing forced break.
fn line_count(text: &TextLayout) -> usize {
    if text.text.is_empty() && text.layout.inline_boxes().is_empty() {
        return 0;
    }
    let lines = text.layout.len();
    let trailing = lines > 1
        && text
            .layout
            .get(lines - 1)
            .is_some_and(|line| line.text_range().is_empty());
    lines - usize::from(trailing)
}

/// `height` of an inline layout less the lines after its first `keep`. Line coordinates
/// are rounded to the font's metrics, so they can miss the line boxes by a pixel.
pub(crate) fn kept_height(text: &Layout<TextBrush>, height: f32, keep: usize) -> f32 {
    let dropped: f32 = text
        .lines()
        .skip(keep)
        .map(|line| line.metrics().line_height)
        .sum();
    height - dropped
}

/// One walk of a clamped box's content, in tree order.
struct Walk {
    owner: NodeId,
    /// Lines left before the clamp point.
    remaining: usize,
    /// Text after the clamp point: the clamp point's line ends in an ellipsis.
    text_follows: bool,
    /// A box with height after the clamp point.
    box_follows: bool,
    /// The inline root holding the clamp point.
    point: Option<NodeId>,
    cuts: Vec<(NodeId, Option<usize>)>,
}

impl BaseDocument {
    /// The line of `text` that ends in the clamp's ellipsis.
    pub fn line_clamp_ellipsis(&self, text: &TextLayout) -> Option<usize> {
        let cut = text.clamp?;
        cut.ellipsis.then(|| cut.keep - 1)
    }

    /// Lift the cut of every inline root that is no longer under its clamped box. A box
    /// which stops clamping is not laid out as one again, so nothing else would.
    pub(crate) fn drop_stale_line_clamps(&mut self) {
        let mut roots = std::mem::take(&mut self.clamped_roots);
        roots.retain(|&root| {
            let Some(owner) = self.clamp_of(root).map(|cut| cut.owner) else {
                return false;
            };
            // A root moved out of the box, or a box which stopped clamping
            let is_live = self.has_ancestor(root, owner)
                && self
                    .nodes
                    .get(owner)
                    .is_some_and(|node| clamped_lines(node).is_some());
            if !is_live {
                self.clear_caches_up_to(root, owner);
                if let Some(text) = self.nodes[root]
                    .element_data_mut()
                    .and_then(|el| el.inline_layout_data.as_mut())
                {
                    text.clamp = None;
                }
            }
            is_live
        });
        self.clamped_roots = roots;
    }

    fn has_ancestor(&self, node_id: NodeId, ancestor: NodeId) -> bool {
        let parent = |id| self.nodes.get(id).and_then(|node| node.parent);
        std::iter::successors(Some(node_id), |&id| parent(id)).any(|id| id == ancestor)
    }

    /// Clear the layout caches from `node_id` up to `ancestor`, or to the root.
    fn clear_caches_up_to(&mut self, node_id: NodeId, ancestor: NodeId) {
        let mut next = Some(node_id);
        while let Some(id) = next {
            let Some(node) = self.nodes.get_mut(id) else {
                return;
            };
            node.cache_mut().clear();
            next = node.parent.filter(|_| id != ancestor);
        }
    }

    fn clamp_of(&self, node_id: NodeId) -> Option<LineClampCut> {
        let element = self.nodes.get(node_id)?.element_data()?;
        element.inline_layout_data.as_ref()?.clamp
    }

    /// Lay out a clamped box: once to break its lines, again if the lines each inline
    /// root keeps changed, then end its auto height at the clamp point.
    pub(crate) fn compute_line_clamp_layout(
        &mut self,
        node_id: taffy::NodeId,
        inputs: LayoutInput,
        lines: usize,
    ) -> LayoutOutput {
        // Lines are only there after a full layout, so a height measurement runs one.
        let is_measure =
            inputs.run_mode == RunMode::ComputeSize && inputs.axis != RequestedAxis::Horizontal;
        let inner = LayoutInput {
            run_mode: if is_measure {
                RunMode::PerformLayout
            } else {
                inputs.run_mode
            },
            ..inputs
        };
        let id = crate::dom_node_id(node_id);
        let mut output = self.lay_out_unclamped(node_id, inner);
        if inner.run_mode != RunMode::PerformLayout {
            return output;
        }

        let mut walk = Walk {
            owner: id,
            remaining: lines,
            text_follows: false,
            box_follows: false,
            point: None,
            cuts: Vec::new(),
        };
        let mut end = self.walk_clamp(id, &mut walk);
        if self.apply_cuts(&walk) {
            output = self.lay_out_unclamped(node_id, inner);
            walk.cuts.clear();
            walk.remaining = lines;
            walk.point = None;
            walk.text_follows = false;
            walk.box_follows = false;
            end = self.walk_clamp(id, &mut walk);
            self.apply_cuts(&walk);
        }
        // A full layout at another width moved what a cached final layout had placed. Only
        // then: clearing on every measure doubles the work at each level of nesting.
        let placed = self.nodes[id].unrounded_layout().size.width;
        if is_measure && placed > 0.0 && (placed - output.size.width).abs() > 0.5 {
            self.nodes[id].cache_mut().clear();
        }

        let is_cut = walk.text_follows || walk.box_follows;
        // A clamped inline root ends its own height, in `compute_inline_layout`
        if let Some(end) = end.filter(|_| is_cut && !self.nodes[id].flags.is_inline_root()) {
            self.end_at_clamp_point(id, inputs, end, &mut output);
        }
        output
    }

    fn lay_out_unclamped(&mut self, node_id: taffy::NodeId, inputs: LayoutInput) -> LayoutOutput {
        let id = crate::dom_node_id(node_id);
        if self.nodes[id].flags.is_inline_root() {
            self.compute_inline_layout(id, inputs, None::<&mut BlockContext<'_>>)
        } else {
            compute_block_layout(self, node_id, inputs, None)
        }
    }

    /// Where the clamp point falls below the top of the border box of `node_id`.
    fn walk_clamp(&mut self, node_id: NodeId, walk: &mut Walk) -> Option<f32> {
        let node = &self.nodes[node_id];
        let layout = *node.unrounded_layout();
        let top_inset = layout.padding.top + layout.border.top;

        if node.flags.is_inline_root() {
            let text = node.element_data()?.inline_layout_data.as_deref()?;
            let count = line_count(text);
            if count == 0 {
                return None;
            }
            if walk.point.is_some() {
                walk.text_follows = true;
                // Chrome keeps the height of one line for every block past the clamp
                walk.cuts.push((node_id, Some(1)));
                return None;
            }
            if count < walk.remaining {
                walk.remaining -= count;
                walk.cuts.push((node_id, None));
                return None;
            }
            let keep = walk.remaining;
            walk.point = Some(node_id);
            walk.text_follows |= count > keep;
            walk.cuts.push((node_id, Some(keep)));
            let bottom = kept_height(&text.layout, text.layout.height(), keep);
            return Some(top_inset + bottom / self.viewport.scale());
        }

        let children = node.layout_children.borrow().clone().unwrap_or_default();
        if children.is_empty() {
            walk.box_follows |= walk.point.is_some() && layout.size.height > 0.0;
        }
        let mut end = None;
        for child_id in children {
            let child = &self.nodes[child_id];
            let style = child.style();
            if style.display == Display::None {
                continue;
            }
            #[cfg(feature = "floats")]
            let is_floated = style.float.is_floated();
            #[cfg(not(feature = "floats"))]
            let is_floated = false;
            let is_in_flow = style.position != taffy::Position::Absolute && !is_floated;
            let is_same_context = style.display == Display::Block
                && !style.overflow.x.is_scroll_container()
                && !style.overflow.y.is_scroll_container()
                && !child.flags.is_table_root()
                && !child.is_ruby_container();
            let child_layout = *child.unrounded_layout();
            if is_in_flow && is_same_context {
                if let Some(y) = self.walk_clamp(child_id, walk) {
                    let y = self.bottom_of(child_id, y);
                    end = Some(child_layout.location.y + y);
                }
            } else {
                let has_text = self.skip_independent(child_id, walk);
                if is_in_flow && walk.point.is_some() {
                    walk.text_follows |= has_text;
                    walk.box_follows |= child_layout.size.height > 0.0;
                }
            }
        }
        end
    }

    /// The bottom of a block holding the clamp point `y` below its top.
    fn bottom_of(&self, node_id: NodeId, y: f32) -> f32 {
        let node = &self.nodes[node_id];
        let layout = node.unrounded_layout();
        if node.style().size.height.is_auto() {
            y + layout.padding.bottom + layout.border.bottom
        } else {
            layout.size.height
        }
    }

    /// Whether an independent box holds text. Its lines are not counted, and any cut an
    /// earlier layout left on them for this clamp is lifted.
    fn skip_independent(&mut self, node_id: NodeId, walk: &mut Walk) -> bool {
        let node = &self.nodes[node_id];
        let mut has_text = false;
        if node.flags.is_inline_root()
            && let Some(text) = node
                .element_data()
                .and_then(|el| el.inline_layout_data.as_deref())
        {
            has_text = line_count(text) > 0;
            if text.clamp.is_some_and(|cut| cut.owner == walk.owner) {
                walk.cuts.push((node_id, None));
            }
        }
        let children = node.layout_children.borrow().clone().unwrap_or_default();
        for child_id in children {
            has_text |= self.skip_independent(child_id, walk);
        }
        has_text
    }

    /// Store the walk's cuts; whether any root now keeps a different number of lines.
    fn apply_cuts(&mut self, walk: &Walk) -> bool {
        let mut changed = false;
        for &(node_id, keep) in &walk.cuts {
            let Some(text) = self.nodes[node_id]
                .element_data_mut()
                .and_then(|el| el.inline_layout_data.as_mut())
            else {
                continue;
            };
            let is_changed = text.clamp.map(|cut| cut.keep) != keep;
            text.clamp = keep.map(|keep| LineClampCut {
                owner: walk.owner,
                keep,
                ellipsis: walk.point == Some(node_id) && walk.text_follows,
            });
            if keep.is_some() {
                self.clamped_roots.insert(node_id);
            }
            if is_changed {
                self.clear_caches_up_to(node_id, walk.owner);
                changed = true;
            }
        }
        changed
    }

    fn end_at_clamp_point(
        &self,
        node_id: NodeId,
        inputs: LayoutInput,
        end: f32,
        output: &mut LayoutOutput,
    ) {
        let style = self.nodes[node_id].style();
        if inputs.known_dimensions.height.is_some() || !style.size.height.is_auto() {
            return;
        }
        let padding = style
            .padding
            .resolve_or_zero(inputs.parent_size.width, resolve_calc_value);
        let border = style
            .border
            .resolve_or_zero(inputs.parent_size.width, resolve_calc_value);
        let inset = padding.top + padding.bottom + border.top + border.bottom;
        let adjustment = if style.box_sizing == taffy::BoxSizing::ContentBox {
            Size {
                width: 0.0,
                height: inset,
            }
        } else {
            Size::ZERO
        };
        let min = style
            .min_size()
            .maybe_resolve(inputs.parent_size, resolve_calc_value)
            .maybe_add(adjustment);
        let max = style
            .max_size()
            .maybe_resolve(inputs.parent_size, resolve_calc_value)
            .maybe_add(adjustment);
        output.size.height = (end + padding.bottom + border.bottom)
            .maybe_clamp(min.height, max.height)
            .max(inset);
    }
}
