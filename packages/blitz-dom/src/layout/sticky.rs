//! `position: sticky` boxes.
//!
//! `stylo_taffy` lays a sticky box out in flow, as a `position: relative` one with no
//! inset offset. After the main layout and rounding, this pass shifts each sticky box
//! toward its insets, measured from the current scroll of its nearest scroll container
//! (or of the viewport), and stops it at the edge of its containing block. The shift is
//! added to the box's `final_layout` location, the one field that painting, hit-testing
//! and `absolute_position` all read, so none of them know about sticky.
//!
//! As in Chrome, the insets are measured from the scroll container's padding box less its
//! padding, and a child of that container may move over all of its scrolled content.
//!
//! The in-flow position is never stored: the device-grid rounding rewrites every `final_layout` from
//! `unrounded_layout` on each `resolve_layout`, so the pass always starts from it and a
//! scroll, which sets no damage, is picked up by the next `resolve`.
//!
//! Table rows and row groups are no layout boxes: a sticky one moves the cells which start
//! in its rows, and `TableContext` records the move for the row backgrounds and borders.
//!
//! Boxes placed by an ancestor's sticky shift move with it, because ancestors are shifted
//! first, except a fixed box whose containing block is the viewport, which is shifted back.
//!
//! The root element's `overflow`, and the `<body>`'s when the root's is `visible`, belongs
//! to the viewport: neither makes its descendants' scroll container something else.

use std::collections::HashMap;
use std::sync::Arc;

use crate::layout::device_grid::round_to_device;
use crate::layout::fixed::{establishes_fixed_containing_block, is_fixed_positioned};
use crate::layout::table::{StickyRows, TableContext};
use crate::node::{Node, SpecialElementData};
use crate::{BaseDocument, NodeId};
use style::properties::generated::longhands::position::computed_value::T as Position;
use style::values::computed::{Length, LengthPercentage, Overflow, Percentage};
use style::values::generics::position::Inset;
use style::values::specified::box_::DisplayInside;

/// A box's extent along one axis in document space, with what bounds its shift.
struct Axis {
    /// The border box.
    start: f32,
    size: f32,
    margin_start: f32,
    margin_end: f32,
    /// The containing block's content box.
    container_start: f32,
    container_end: f32,
    /// The scroll container, or the viewport.
    port_start: f32,
    port_end: f32,
    inset_start: Option<f32>,
    inset_end: Option<f32>,
}

impl Axis {
    /// The distance the box moves along this axis. The end inset applies first, so the
    /// start inset wins when both cannot hold.
    fn offset(&self, scale: f32) -> f32 {
        let mut offset: f32 = 0.0;
        if let Some(inset) = self.inset_end {
            offset = offset.min(self.port_end - inset - (self.start + self.size));
        }
        if let Some(inset) = self.inset_start {
            offset = offset.max(self.port_start + inset - self.start);
        }

        // The margin box stays inside the containing block, but a box already outside it
        // is not pulled back.
        let room_after = self.container_end - (self.start + self.size + self.margin_end);
        let room_before = self.container_start - (self.start - self.margin_start);
        let offset = offset.min(room_after.max(0.0)).max(room_before.min(0.0));
        round_to_device(offset, scale)
    }
}

fn is_scroll_container(node: &Node) -> bool {
    node.primary_styles().is_some_and(|style| {
        clips_overflow(style.clone_overflow_x()) || clips_overflow(style.clone_overflow_y())
    })
}

fn clips_overflow(overflow: Overflow) -> bool {
    matches!(
        overflow,
        Overflow::Hidden | Overflow::Scroll | Overflow::Auto
    )
}

/// A rect in document space.
#[derive(Clone, Copy)]
struct Extent {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
}

/// An inset in px, or `None` for `auto`. Anchor positioning is not enabled.
fn resolve_inset(inset: &Inset<Percentage, LengthPercentage>, basis: f32) -> Option<f32> {
    match inset {
        Inset::LengthPercentage(value) => Some(value.resolve(Length::new(basis)).px()),
        Inset::Auto
        | Inset::AnchorFunction(_)
        | Inset::AnchorSizeFunction(_)
        | Inset::AnchorContainingCalcFunction(_) => None,
    }
}

impl BaseDocument {
    /// Document-space origin of a node's border box, from the final layout.
    fn final_origin(&self, id: NodeId) -> taffy::Point<f32> {
        let mut origin = taffy::Point::ZERO;
        let mut current = Some(id);
        while let Some(id) = current {
            let node = &self.nodes[id];
            origin.x += node.final_layout().location.x;
            origin.y += node.final_layout().location.y;
            current = node.layout_parent.get();
        }
        origin
    }

    /// Shift every sticky box toward its insets. Runs after rounding, so each box starts
    /// from its in-flow position. A fixed box inside a shifted one gets the shifts carried
    /// since its nearest fixed ancestor back, if its containing block is the viewport.
    pub(crate) fn layout_sticky_boxes(&mut self) {
        // Pre-order, so a box is placed after its ancestors and before its descendants,
        // which measure from where it ends up.
        let mut stack = vec![(self.root_element().id, taffy::Point::ZERO)];
        while let Some((id, carried_shift)) = stack.pop() {
            let Some(node) = self.nodes.get(id) else {
                continue;
            };
            let position = node.primary_styles().map(|style| style.clone_position());
            let child_shift = match position {
                Some(Position::Sticky) => add(carried_shift, self.layout_sticky_box(id)),
                Some(Position::Fixed) => {
                    if carried_shift != taffy::Point::ZERO {
                        self.cancel_sticky_shift(id, carried_shift);
                    }
                    taffy::Point::ZERO
                }
                _ => carried_shift,
            };

            let row_shifts = self.layout_sticky_rows(id);
            if let Some(children) = self.nodes[id].layout_children.borrow().as_ref() {
                stack.extend(children.iter().rev().map(|&child| {
                    let row_shift = row_shifts.get(&child);
                    let shift = row_shift.map_or(child_shift, |&row| add(child_shift, row));
                    (child, shift)
                }));
            }
        }
    }

    /// The nearest scroll container of a box whose layout parent is `from`, or `None` for
    /// the viewport. A fixed box leaves the scrollers between it and its containing block.
    fn scroll_container_from(&self, from: NodeId) -> Option<NodeId> {
        let mut current = Some(from);
        while let Some(id) = current {
            let node = &self.nodes[id];
            if is_scroll_container(node)
                && id != self.root_element().id
                && !node.is_overflow_propagated_body()
            {
                return Some(id);
            }
            current = node.layout_parent.get();
            if is_fixed_positioned(node) {
                while let Some(id) = current {
                    if establishes_fixed_containing_block(&self.nodes[id]) {
                        break;
                    }
                    current = self.nodes[id].layout_parent.get();
                }
            }
        }
        None
    }

    /// The distance the insets of `styled` move `border_box`, which lies in `parent`.
    /// `containing_block` is in document space, as `border_box` is.
    fn sticky_shift(
        &self,
        styled: NodeId,
        parent: NodeId,
        border_box: Extent,
        margin: taffy::Rect<f32>,
        mut containing_block: Extent,
    ) -> taffy::Point<f32> {
        let Some(style) = self.nodes[styled].primary_styles() else {
            return taffy::Point::ZERO;
        };
        let position = style.get_position();
        if [
            &position.top,
            &position.bottom,
            &position.left,
            &position.right,
        ]
        .iter()
        .all(|inset| matches!(inset, Inset::Auto))
        {
            return taffy::Point::ZERO;
        }

        let scroller = self.scroll_container_from(parent);
        let port = match scroller {
            Some(id) => {
                let layout = self.nodes[id].final_layout();
                let scroll = self.nodes[id].scroll_offset();
                let content = content_box(self.final_origin(id), layout);
                if id == parent {
                    // The containing block of the scroller's children is all it scrolls
                    containing_block = Extent {
                        width: content.width + layout.scroll_width(),
                        height: content.height + layout.scroll_height(),
                        ..content
                    };
                }
                Extent {
                    x: content.x + scroll.x as f32,
                    y: content.y + scroll.y as f32,
                    ..content
                }
            }
            None => {
                let size = self.stylist.device().au_viewport_size();
                let scroll = self.viewport_scroll();
                Extent {
                    x: scroll.x as f32,
                    y: scroll.y as f32,
                    width: size.width.to_f32_px(),
                    height: size.height.to_f32_px(),
                }
            }
        };

        let horizontal = Axis {
            start: border_box.x,
            size: border_box.width,
            margin_start: margin.left,
            margin_end: margin.right,
            container_start: containing_block.x,
            container_end: containing_block.x + containing_block.width,
            port_start: port.x,
            port_end: port.x + port.width,
            inset_start: resolve_inset(&position.left, port.width),
            inset_end: resolve_inset(&position.right, port.width),
        };
        let vertical = Axis {
            start: border_box.y,
            size: border_box.height,
            margin_start: margin.top,
            margin_end: margin.bottom,
            container_start: containing_block.y,
            container_end: containing_block.y + containing_block.height,
            port_start: port.y,
            port_end: port.y + port.height,
            inset_start: resolve_inset(&position.top, port.height),
            inset_end: resolve_inset(&position.bottom, port.height),
        };

        let scale = self.viewport.scale();
        taffy::Point {
            x: horizontal.offset(scale),
            y: vertical.offset(scale),
        }
    }

    /// The content box of `parent`, or of its grid when `parent` is a captioned table.
    fn containing_block_of(&self, parent: NodeId, is_table_part: bool) -> Extent {
        let node = &self.nodes[parent];
        let mut layout = *node.final_layout();
        let mut origin = self.final_origin(parent);
        if is_table_part
            && let Some(table) = table_context(node)
            && let Some((offset, size)) = *table.grid_box.borrow()
        {
            origin = add(origin, offset);
            layout.size = size;
        }
        content_box(origin, &layout)
    }

    /// Shift a sticky box toward its insets; returns the shift.
    fn layout_sticky_box(&mut self, id: NodeId) -> taffy::Point<f32> {
        let Some(parent_id) = self.nodes[id].layout_parent.get() else {
            return taffy::Point::ZERO;
        };

        let layout = *self.nodes[id].final_layout();
        let origin = self.final_origin(id);
        let border_box = Extent {
            x: origin.x,
            y: origin.y,
            width: layout.size.width,
            height: layout.size.height,
        };
        // A table's other layout children are its captions
        let is_cell = table_context(&self.nodes[parent_id]).is_some()
            && self.nodes[id]
                .primary_styles()
                .is_some_and(|style| style.clone_display().inside() == DisplayInside::TableCell);
        let containing_block = self.containing_block_of(parent_id, is_cell);

        let shift = self.sticky_shift(id, parent_id, border_box, layout.margin, containing_block);
        if shift != taffy::Point::ZERO {
            self.shift_box(id, shift);
            if is_cell && let Some(table) = table_context(&self.nodes[parent_id]) {
                table.sticky.borrow_mut().cells.insert(id);
            }
        }
        shift
    }

    fn shift_box(&mut self, id: NodeId, shift: taffy::Point<f32>) {
        let location = &mut self.nodes[id].final_layout_mut().location;
        location.x += shift.x;
        location.y += shift.y;
        // Hit-testing prunes on stored overflow, which no scroll recomputes
        self.widen_ancestors_to(id);
    }

    /// Shift the cells of a table's sticky row groups, then of its sticky rows; returns
    /// what each moved cell was shifted by.
    fn layout_sticky_rows(&mut self, table_id: NodeId) -> HashMap<NodeId, taffy::Point<f32>> {
        let Some(table) = table_context(&self.nodes[table_id]).cloned() else {
            return HashMap::new();
        };
        // Forget the last pass: the cells are back in flow
        *table.sticky.borrow_mut() = StickyRows::default();
        let is_sticky = |id: NodeId| {
            self.nodes[id]
                .primary_styles()
                .is_some_and(|style| style.clone_position() == Position::Sticky)
        };

        // Runs of rows which move together: each sticky group, then each sticky row
        let mut runs: Vec<(NodeId, std::ops::Range<usize>)> = Vec::new();
        let mut start = 0;
        for rows in table.rows.chunk_by(|a, b| a.group == b.group) {
            let end = start + rows.len();
            if let Some(group) = rows[0].group.filter(|&group| is_sticky(group)) {
                runs.push((group, start..end));
            }
            start = end;
        }
        for (index, row) in table.rows.iter().enumerate() {
            if is_sticky(row.node_id) {
                runs.push((row.node_id, index..index + 1));
            }
        }
        if runs.is_empty() {
            return HashMap::new();
        }

        let mut cells_by_row = vec![Vec::new(); table.rows.len()];
        for cell in &table.cells {
            if let Some(row) = cells_by_row.get_mut(cell.rows().0) {
                row.push((cell.node_id, cell.rows().1 - cell.rows().0));
            }
        }

        let containing_block = self.containing_block_of(table_id, true);
        let table_origin = self.final_origin(table_id);
        let mut row_shifts = vec![taffy::Point::ZERO; table.rows.len()];
        for (styled, rows) in runs {
            let cells = cells_by_row[rows.clone()].iter().flatten();
            // A spanning cell is taller than its row
            let is_single_row = rows.len() == 1 && cells.clone().any(|&(_, span)| span == 1);
            let Some(bounds) = cells
                .filter(|&&(_, span)| !is_single_row || span == 1)
                .map(|&(cell, _)| {
                    let layout = self.nodes[cell].final_layout();
                    taffy::Rect {
                        left: layout.location.x,
                        right: layout.location.x + layout.size.width,
                        top: layout.location.y,
                        bottom: layout.location.y + layout.size.height,
                    }
                })
                .reduce(|a, b| taffy::Rect {
                    left: a.left.min(b.left),
                    right: a.right.max(b.right),
                    top: a.top.min(b.top),
                    bottom: a.bottom.max(b.bottom),
                })
            else {
                continue;
            };
            let border_box = Extent {
                x: table_origin.x + bounds.left,
                y: table_origin.y + bounds.top,
                width: bounds.right - bounds.left,
                height: bounds.bottom - bounds.top,
            };
            let margin = taffy::Rect::ZERO;
            let shift = self.sticky_shift(styled, table_id, border_box, margin, containing_block);
            if shift == taffy::Point::ZERO {
                continue;
            }
            for index in rows {
                row_shifts[index] = add(row_shifts[index], shift);
                for &(cell, _) in &cells_by_row[index] {
                    self.shift_box(cell, shift);
                }
            }
        }

        let mut moved = HashMap::new();
        let mut sticky = table.sticky.borrow_mut();
        for (cells, &shift) in cells_by_row.iter().zip(&row_shifts) {
            if shift != taffy::Point::ZERO {
                moved.extend(cells.iter().map(|&(cell, _)| (cell, shift)));
            }
        }
        sticky.cells.extend(moved.keys().copied());
        sticky.rows = row_shifts;
        moved
    }
}

fn add(a: taffy::Point<f32>, b: taffy::Point<f32>) -> taffy::Point<f32> {
    taffy::Point {
        x: a.x + b.x,
        y: a.y + b.y,
    }
}

fn table_context(node: &Node) -> Option<&Arc<TableContext>> {
    match &node.element_data()?.special_data {
        SpecialElementData::TableRoot(table) => Some(table),
        _ => None,
    }
}

/// The content box of a box whose border box starts at `origin`.
fn content_box(origin: taffy::Point<f32>, layout: &taffy::Layout) -> Extent {
    let (border, padding) = (layout.border, layout.padding);
    let width = layout.size.width
        - border.left
        - border.right
        - padding.left
        - padding.right
        - layout.scrollbar_size.width;
    let height = layout.size.height
        - border.top
        - border.bottom
        - padding.top
        - padding.bottom
        - layout.scrollbar_size.height;
    Extent {
        x: origin.x + border.left + padding.left,
        y: origin.y + border.top + padding.top,
        width: width.max(0.0),
        height: height.max(0.0),
    }
}

#[cfg(test)]
mod tests {
    use crate::{Attribute, BaseDocument, DocumentConfig, NodeId, Point, qual_name};
    use blitz_traits::shell::{ColorScheme, Viewport};

    fn layout(lead: u32, section: &str, sticky: &str) -> (BaseDocument, NodeId) {
        layout_with("", "", lead, section, sticky)
    }

    /// Lay out, in a 400x300 viewport with the document scrolled to (0, 0),
    /// `<html style="{html}"><body style="margin:0;{body}"><div 100px>
    /// <div style="height:600px;width:600px;{section}">
    /// <div style="height:{lead}px"><div style="height:40px;width:40px;{sticky}">`.
    /// The sticky box starts at y = 100 + `lead`, and its containing block spans
    /// y 100..700. Returns the document and the sticky box.
    fn layout_with(
        html_style: &str,
        body_style: &str,
        lead: u32,
        section: &str,
        sticky: &str,
    ) -> (BaseDocument, NodeId) {
        let mut doc = BaseDocument::new(DocumentConfig {
            viewport: Some(Viewport::new(400, 300, 1.0, ColorScheme::Light)),
            ..Default::default()
        });
        let root_id = doc.root_node().id;
        let style = |value: &str| {
            vec![Attribute {
                name: qual_name!("style"),
                value: value.to_string(),
            }]
        };

        let mut mutator = doc.mutate();
        // No UA stylesheet is loaded, so every box needs an explicit `display:block`.
        let html = mutator.create_element(
            qual_name!("html"),
            style(&format!("display:block;{html_style}")),
        );
        let body = mutator.create_element(
            qual_name!("body"),
            style(&format!("display:block;margin:0;{body_style}")),
        );
        let spacer = mutator.create_element(qual_name!("div"), style("display:block;height:100px"));
        let section_id = mutator.create_element(
            qual_name!("div"),
            style(&format!("display:block;height:600px;width:600px;{section}")),
        );
        let lead_id = mutator.create_element(
            qual_name!("div"),
            style(&format!("display:block;height:{lead}px")),
        );
        let sticky_id = mutator.create_element(
            qual_name!("div"),
            style(&format!(
                "display:block;height:40px;width:40px;position:sticky;{sticky}"
            )),
        );
        mutator.append_children(section_id, &[lead_id, sticky_id]);
        mutator.append_children(body, &[spacer, section_id]);
        mutator.append_children(html, &[body]);
        mutator.append_children(root_id, &[html]);
        drop(mutator);

        doc.resolve(0.0);
        (doc, sticky_id)
    }

    fn scroll_to(doc: &mut BaseDocument, x: f64, y: f64) {
        doc.set_viewport_scroll(Point { x, y });
        doc.resolve(0.0);
    }

    fn position(doc: &BaseDocument, id: NodeId) -> (f32, f32) {
        let point = doc.nodes[id].absolute_position(0.0, 0.0);
        (point.x, point.y)
    }

    #[test]
    fn sticks_to_the_top_inset_once_scrolled_past_it() {
        let (mut doc, sticky) = layout(0, "", "top:10px");
        assert_eq!(position(&doc, sticky), (0.0, 100.0), "in flow at scroll 0");

        scroll_to(&mut doc, 0.0, 50.0);
        assert_eq!(
            position(&doc, sticky),
            (0.0, 100.0),
            "still below the inset"
        );

        scroll_to(&mut doc, 0.0, 250.0);
        assert_eq!(position(&doc, sticky), (0.0, 260.0), "scroll + inset");
    }

    #[test]
    fn is_released_at_the_end_of_its_containing_block() {
        let (mut doc, sticky) = layout(0, "", "top:0");
        scroll_to(&mut doc, 0.0, 650.0);
        assert_eq!(
            position(&doc, sticky),
            (0.0, 650.0),
            "still stuck, 690 < 700"
        );

        scroll_to(&mut doc, 0.0, 690.0);
        assert_eq!(
            position(&doc, sticky),
            (0.0, 660.0),
            "bottom edge on the container's end at 700"
        );
    }

    #[test]
    fn a_stuck_box_returns_to_its_flow_position_when_scrolled_back() {
        let (mut doc, sticky) = layout(0, "", "top:0");
        scroll_to(&mut doc, 0.0, 250.0);
        scroll_to(&mut doc, 0.0, 250.0);
        assert_eq!(position(&doc, sticky), (0.0, 250.0), "repeat resolves hold");

        scroll_to(&mut doc, 0.0, 0.0);
        assert_eq!(position(&doc, sticky), (0.0, 100.0));
    }

    #[test]
    fn bottom_inset_pulls_a_box_below_the_viewport_up_to_its_edge() {
        let (mut doc, sticky) = layout(400, "", "bottom:0");
        assert_eq!(position(&doc, sticky), (0.0, 260.0), "bottom edge at 300");

        scroll_to(&mut doc, 0.0, 400.0);
        assert_eq!(position(&doc, sticky), (0.0, 500.0), "already inside");
    }

    #[test]
    fn left_inset_sticks_horizontally() {
        let (mut doc, sticky) = layout(0, "", "left:5px");
        scroll_to(&mut doc, 50.0, 0.0);
        assert_eq!(position(&doc, sticky), (55.0, 100.0));
    }

    #[test]
    fn insets_are_not_a_relative_offset() {
        // As a relative inset, `top:30px` would move the box to y = 130.
        let (doc, sticky) = layout(0, "", "top:30px");
        assert_eq!(position(&doc, sticky), (0.0, 100.0));
    }

    fn scroll_container_to(doc: &mut BaseDocument, container: NodeId, y: f64) {
        *doc.nodes[container].scroll_offset_mut() = Point { x: 0.0, y };
        doc.resolve(0.0);
    }

    fn parent_of(doc: &BaseDocument, id: NodeId) -> NodeId {
        doc.nodes[id].parent.expect("parent")
    }

    /// `overflow: hidden` is a scroll container too, so the viewport scroll is not the
    /// box's to stick against.
    #[test]
    fn a_box_in_an_inner_scroller_follows_that_scroller_alone() {
        let (mut doc, sticky) = layout(50, "overflow:hidden;height:100px", "top:10px");
        let section = parent_of(&doc, sticky);
        append_child(&mut doc, section, "display:block;height:500px");
        scroll_to(&mut doc, 0.0, 20.0);
        assert_eq!(position(&doc, sticky), (0.0, 150.0), "in flow");

        scroll_container_to(&mut doc, section, 60.0);
        assert_eq!(
            position(&doc, sticky),
            (0.0, 110.0),
            "scroller's top + inset"
        );
    }

    #[test]
    fn a_child_of_the_scroller_sticks_over_all_its_scrolled_content() {
        let (mut doc, lead) = layout(0, "overflow:auto;height:100px", "position:static");
        let section = parent_of(&doc, lead);
        let sticky = append_child(
            &mut doc,
            section,
            "display:block;position:sticky;top:0;height:20px;width:20px",
        );
        append_child(&mut doc, section, "display:block;height:500px");
        scroll_container_to(&mut doc, section, 400.0);
        // `absolute_position` takes the scroller's offset off
        assert_eq!(position(&doc, sticky), (0.0, 100.0), "the scroller's top");
        assert_eq!(doc.hit(5.0, 105.0).map(|hit| hit.node_id), Some(sticky));
    }

    #[test]
    fn overflow_clip_is_no_scroll_container() {
        let (mut doc, sticky) = layout(0, "overflow:clip", "top:0");
        scroll_to(&mut doc, 0.0, 250.0);
        assert_eq!(position(&doc, sticky), (0.0, 250.0));
    }

    #[test]
    fn body_overflow_propagates_to_the_viewport_when_the_root_is_visible() {
        let (mut doc, sticky) = layout_with("", "overflow-x:hidden", 0, "", "top:0");
        scroll_to(&mut doc, 0.0, 250.0);
        assert_eq!(position(&doc, sticky), (0.0, 250.0), "scroll + inset");
    }

    #[test]
    fn body_is_a_scroll_container_when_the_root_clips_too() {
        let (mut doc, sticky) = layout_with("overflow:hidden", "overflow:hidden", 0, "", "top:0");
        scroll_to(&mut doc, 0.0, 250.0);
        assert_eq!(
            position(&doc, sticky),
            (0.0, 100.0),
            "body never scrolls here"
        );
    }

    /// Append `<div style="{style}">` to `parent` and lay out again.
    fn append_child(doc: &mut BaseDocument, parent: NodeId, style: &str) -> NodeId {
        let mut mutator = doc.mutate();
        let child = mutator.create_element(
            qual_name!("div"),
            vec![Attribute {
                name: qual_name!("style"),
                value: style.to_string(),
            }],
        );
        mutator.append_children(parent, &[child]);
        drop(mutator);
        doc.resolve(0.0);
        child
    }

    const FIXED: &str = "position:fixed;left:50px;top:20px;width:40px;height:30px";

    /// The box is placed from the viewport, so the stuck ancestor's shift must not carry
    /// it; the hit test reaches it outside the ancestor's own box.
    #[test]
    fn a_fixed_box_inside_a_stuck_box_keeps_its_viewport_position() {
        let (mut doc, sticky) = layout(0, "", "top:0");
        let fixed = append_child(&mut doc, sticky, FIXED);
        scroll_to(&mut doc, 0.0, 250.0);
        assert_eq!(position(&doc, sticky), (0.0, 250.0), "stuck");
        assert_eq!(position(&doc, fixed), (50.0, 270.0), "scroll + inset only");
        assert_eq!(doc.hit(55.0, 275.0).map(|hit| hit.node_id), Some(fixed));

        scroll_to(&mut doc, 0.0, 0.0);
        assert_eq!(position(&doc, fixed), (50.0, 20.0), "scrolled back");
    }

    /// A transformed sticky box is the fixed box's containing block, so the fixed box
    /// moves with it: 10px below the stuck box, not 20px below the viewport's top.
    #[test]
    fn a_fixed_box_contained_by_a_stuck_box_moves_with_it() {
        let (mut doc, sticky) = layout(0, "", "top:10px;transform:translate(0)");
        let fixed = append_child(&mut doc, sticky, FIXED);
        scroll_to(&mut doc, 0.0, 250.0);
        assert_eq!(position(&doc, sticky), (0.0, 260.0), "stuck");
        assert_eq!(position(&doc, fixed), (50.0, 280.0));
    }

    #[test]
    fn hit_testing_finds_the_box_where_it_is_stuck() {
        let (mut doc, sticky) = layout(0, "", "top:0");
        scroll_to(&mut doc, 0.0, 250.0);
        assert_eq!(doc.hit(5.0, 255.0).map(|hit| hit.node_id), Some(sticky));
        assert_ne!(
            doc.hit(5.0, 105.0).map(|hit| hit.node_id),
            Some(sticky),
            "its flow position no longer hits it"
        );
    }
}
