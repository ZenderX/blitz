//! The collapsing border model (CSS 2.1 §17.6.2): every grid edge takes one winning
//! border, a cell lays out with half of each of its edges and the table with half of its
//! outer ones. `<col>` and `<colgroup>` borders are not read.
//!
//! Edges are resolved after styles are flushed, not at box construction, so that a border
//! that changes without rebuilding the table still moves the layout.
//!
//! Everything here is in the table's grid frame: rows run from the block start and
//! columns from the inline start, so in `direction: rtl` column 0 is the rightmost.

use std::sync::Arc;

use style::color::AbsoluteColor;
use style::computed_values::border_collapse::T as BorderCollapse;
use style::computed_values::direction::T as Direction;
use style::values::specified::border::BorderStyle;
use taffy::{Rect, style_helpers};

use super::table::{TableCell, TableContext};
use super::writing_mode::{sides_from_flow, sides_to_flow};
use crate::node::{LayoutFlow, SpecialElementData};
use crate::{BaseDocument, NodeId};

/// Grid slots beyond which edges are not resolved and boxes keep their own borders:
/// the edge store grows with rows times columns, which a small document can make huge.
const MAX_SLOTS: usize = 1 << 20;

/// The border that won one grid edge segment. `width` is in CSS px and is zero for
/// `none` and `hidden`.
#[derive(Debug, Clone, Copy)]
pub struct CollapsedEdge {
    pub width: f32,
    pub style: BorderStyle,
    pub color: AbsoluteColor,
    rank: u8,
}

/// Who a candidate border belongs to, weakest first.
#[derive(Clone, Copy)]
enum Origin {
    Table,
    RowGroup,
    Row,
    Cell,
}

impl CollapsedEdge {
    const NONE: Self = Self {
        width: 0.0,
        style: BorderStyle::None,
        color: AbsoluteColor::TRANSPARENT_BLACK,
        rank: 0,
    };

    /// Takes `candidate` if it beats this edge (§17.6.2.1). `far` says the candidate's
    /// box lies before the edge, which wins a tie against the box after it.
    fn contest(&mut self, candidate: Self, origin: Origin, far: bool) {
        let rank = (origin as u8) * 2 + u8::from(far);
        let wins = if self.style == BorderStyle::Hidden {
            false
        } else if candidate.style == BorderStyle::Hidden {
            true
        } else if candidate.style == BorderStyle::None {
            false
        } else if self.style == BorderStyle::None {
            true
        } else if candidate.width != self.width {
            candidate.width > self.width
        } else if candidate.style != self.style {
            // Declared weakest to strongest, from `inset` to `double`
            candidate.style as u8 > self.style as u8
        } else {
            rank > self.rank
        };
        if wins {
            *self = Self { rank, ..candidate };
        }
    }
}

/// The resolved edges of a collapsed table, stored by the column boundaries its cells
/// actually use, not by the number of columns they claim.
#[derive(Debug, Clone)]
pub struct CollapsedBorders {
    /// The column lines that some cell starts or ends on, ascending from 0. Segment `s`
    /// spans the tracks from `columns[s]` to `columns[s + 1]`.
    pub columns: Vec<u16>,
    /// The number of row tracks.
    pub rows: usize,
    /// `rows + 1` row lines of `columns.len() - 1` segments each.
    horizontal: Vec<CollapsedEdge>,
    /// `rows` rows of `columns.len()` column boundaries each.
    vertical: Vec<CollapsedEdge>,
}

impl CollapsedBorders {
    /// The edge on row line `line` (0 to `rows`) over column segment `segment`.
    pub fn horizontal(&self, line: usize, segment: usize) -> &CollapsedEdge {
        &self.horizontal[line * (self.columns.len() - 1) + segment]
    }

    /// The edge of row `row` on the column line `columns[boundary]`.
    pub fn vertical(&self, row: usize, boundary: usize) -> &CollapsedEdge {
        &self.vertical[row * self.columns.len() + boundary]
    }

    fn horizontal_mut(&mut self, line: usize, segment: usize) -> &mut CollapsedEdge {
        let segments = self.columns.len() - 1;
        &mut self.horizontal[line * segments + segment]
    }

    fn vertical_mut(&mut self, row: usize, boundary: usize) -> &mut CollapsedEdge {
        let boundaries = self.columns.len();
        &mut self.vertical[row * boundaries + boundary]
    }

    /// The boundary indices a cell starts and ends on.
    fn span(&self, cell: &TableCell) -> (usize, usize) {
        let index = |column: u16| self.columns.partition_point(|&line| line < column);
        (index(cell.column), index(cell.column + cell.colspan))
    }

    /// Offers a box's borders to the edges around the block of rows and segments it covers.
    fn contest_box(
        &mut self,
        sides: &Rect<CollapsedEdge>,
        origin: Origin,
        rows: (usize, usize),
        segments: (usize, usize),
    ) {
        for segment in segments.0..segments.1 {
            self.horizontal_mut(rows.0, segment)
                .contest(sides.top, origin, false);
            self.horizontal_mut(rows.1, segment)
                .contest(sides.bottom, origin, true);
        }
        for row in rows.0..rows.1 {
            self.vertical_mut(row, segments.0)
                .contest(sides.left, origin, false);
            self.vertical_mut(row, segments.1)
                .contest(sides.right, origin, true);
        }
    }

    /// Half of the widest edge along each side of a block of rows and segments.
    fn insets(&self, rows: (usize, usize), segments: (usize, usize)) -> Rect<f32> {
        let along_row = |line: usize| {
            (segments.0..segments.1)
                .map(|segment| self.horizontal(line, segment).width)
                .fold(0.0, f32::max)
                / 2.0
        };
        let along_column = |boundary: usize| {
            (rows.0..rows.1)
                .map(|row| self.vertical(row, boundary).width)
                .fold(0.0, f32::max)
                / 2.0
        };
        Rect {
            left: along_column(segments.0),
            right: along_column(segments.1),
            top: along_row(rows.0),
            bottom: along_row(rows.1),
        }
    }
}

/// The table's writing mode and direction, which place its boxes' sides on the grid.
#[derive(Clone, Copy)]
struct Frame {
    flow: LayoutFlow,
    mirrored: bool,
}

impl Frame {
    /// Swaps between the table's taffy frame and its grid frame.
    fn mirror<T>(self, mut sides: Rect<T>) -> Rect<T> {
        if self.mirrored {
            std::mem::swap(&mut sides.left, &mut sides.right);
        }
        sides
    }

    /// The borders of `node_id` on the grid's sides.
    fn borders(self, doc: &BaseDocument, node_id: NodeId) -> Option<Rect<CollapsedEdge>> {
        let style = doc.nodes[node_id].primary_styles()?;
        let border = style.get_border();
        let current_color = style.clone_color();
        let edge = |width: f32, style: BorderStyle, color: &style::values::computed::Color| {
            CollapsedEdge {
                width: if style.none_or_hidden() { 0.0 } else { width },
                style,
                color: color.resolve_to_absolute(&current_color),
                rank: 0,
            }
        };
        let physical = Rect {
            left: edge(
                border.border_left_width.0.to_f32_px(),
                border.border_left_style,
                &border.border_left_color,
            ),
            right: edge(
                border.border_right_width.0.to_f32_px(),
                border.border_right_style,
                &border.border_right_color,
            ),
            top: edge(
                border.border_top_width.0.to_f32_px(),
                border.border_top_style,
                &border.border_top_color,
            ),
            bottom: edge(
                border.border_bottom_width.0.to_f32_px(),
                border.border_bottom_style,
                &border.border_bottom_color,
            ),
        };
        Some(self.mirror(sides_to_flow(physical, self.flow)))
    }
}

fn resolve(
    doc: &BaseDocument,
    table_id: NodeId,
    frame: Frame,
    ctx: &TableContext,
) -> Option<CollapsedBorders> {
    let rows = ctx
        .cells
        .iter()
        .map(|cell| usize::from(cell.row) + usize::from(cell.rowspan))
        .fold(ctx.rows.len(), usize::max);
    let mut columns: Vec<u16> = ctx
        .cells
        .iter()
        .flat_map(|cell| [cell.column, cell.column + cell.colspan])
        .chain([0])
        .collect();
    columns.sort_unstable();
    columns.dedup();
    if rows == 0 || columns.len() < 2 || (rows + 1).saturating_mul(columns.len()) > MAX_SLOTS {
        return None;
    }

    let segments = columns.len() - 1;
    let mut borders = CollapsedBorders {
        horizontal: vec![CollapsedEdge::NONE; (rows + 1) * segments],
        vertical: vec![CollapsedEdge::NONE; rows * columns.len()],
        columns,
        rows,
    };

    if let Some(sides) = frame.borders(doc, table_id) {
        borders.contest_box(&sides, Origin::Table, (0, rows), (0, segments));
    }

    let mut start = 0;
    for group_rows in ctx.rows.chunk_by(|a, b| a.group == b.group) {
        let end = start + group_rows.len();
        if let Some(sides) = group_rows[0]
            .group
            .and_then(|group| frame.borders(doc, group))
        {
            borders.contest_box(&sides, Origin::RowGroup, (start, end), (0, segments));
        }
        start = end;
    }

    for (index, row) in ctx.rows.iter().enumerate() {
        if let Some(sides) = frame.borders(doc, row.node_id) {
            borders.contest_box(&sides, Origin::Row, (index, index + 1), (0, segments));
        }
    }

    for cell in &ctx.cells {
        if let Some(sides) = frame.borders(doc, cell.node_id) {
            let span = borders.span(cell);
            borders.contest_box(&sides, Origin::Cell, cell.rows(), span);
        }
    }

    // Row and row group borders do not cross a spanning cell
    for cell in &ctx.cells {
        let (top, bottom) = cell.rows();
        let (left, right) = borders.span(cell);
        for line in top + 1..bottom {
            for segment in left..right {
                *borders.horizontal_mut(line, segment) = CollapsedEdge::NONE;
            }
        }
        for row in top..bottom {
            for boundary in left + 1..right {
                *borders.vertical_mut(row, boundary) = CollapsedEdge::NONE;
            }
        }
    }

    Some(borders)
}

/// Writes `sides`, given in the table's taffy frame, into a box's own style and its
/// parent's view of it.
fn set_border(
    doc: &mut BaseDocument,
    node_id: NodeId,
    frame: Frame,
    sides: Rect<f32>,
    clear_padding: bool,
) {
    let node = &mut doc.nodes[node_id];
    let physical = sides_from_flow(sides, frame.flow).map(style_helpers::length);
    let (flow, parent_flow) = node.element_data().map_or((frame.flow, frame.flow), |el| {
        (el.layout_flow, el.parent_layout_flow)
    });
    let zero = Rect::zero();

    let style = node.style_mut();
    style.border = sides_to_flow(physical, flow);
    if clear_padding {
        style.padding = zero;
    }
    if let Some(style) = node
        .element_data_mut()
        .and_then(|el| el.parent_frame_style.as_deref_mut())
    {
        style.border = sides_to_flow(physical, parent_flow);
        if clear_padding {
            style.padding = zero;
        }
    }
}

/// Resolves a collapsed table's edges and lays its boxes' borders out from them. Runs
/// after the table's subtree has had its styles flushed, which restores full borders.
pub(crate) fn apply_collapsed_borders(doc: &mut BaseDocument, table_id: NodeId) {
    let Some(ctx) = table_context(doc, table_id) else {
        return;
    };
    if ctx.border_collapse != BorderCollapse::Collapse {
        return;
    }
    let Some((flow, direction)) = doc.nodes[table_id]
        .element_data()
        .map(|el| el.layout_flow)
        .zip(
            doc.nodes[table_id]
                .primary_styles()
                .map(|style| style.clone_direction()),
        )
    else {
        return;
    };
    // A vertical flow's `sides_to_flow` already orders the inline sides
    let frame = Frame {
        flow,
        mirrored: direction == Direction::Rtl && !flow.is_vertical(),
    };

    // Past the slot budget the boxes keep the borders the flush gave them
    let Some(borders) = resolve(doc, table_id, frame, &ctx) else {
        return;
    };
    let cell_insets: Vec<Rect<f32>> = ctx
        .cells
        .iter()
        .map(|cell| frame.mirror(borders.insets(cell.rows(), borders.span(cell))))
        .collect();
    let table_insets =
        frame.mirror(borders.insets((0, borders.rows), (0, borders.columns.len() - 1)));
    drop(ctx);

    set_border(doc, table_id, frame, table_insets, true);
    for (index, &inset) in cell_insets.iter().enumerate() {
        let Some(ctx) = table_context(doc, table_id) else {
            return;
        };
        let cell_id = ctx.cells[index].node_id;
        // Taffy's cache does not see style, and a neighbour's change moves this border
        let moved = ctx.cell_insets.get(index) != Some(&inset);
        drop(ctx);
        set_border(doc, cell_id, frame, inset, false);
        if moved {
            doc.nodes[cell_id].cache_mut().clear();
        }
    }

    let Some(SpecialElementData::TableRoot(ctx)) = doc.nodes[table_id]
        .element_data_mut()
        .map(|el| &mut el.special_data)
    else {
        return;
    };
    let ctx = Arc::make_mut(ctx);
    ctx.style.border = table_insets.map(style_helpers::length);
    for (cell, &inset) in ctx.cells.iter_mut().zip(&cell_insets) {
        cell.style.border = inset.map(style_helpers::length);
        // A content-box width on a first-row cell sizes its column, borders included
        if let Some((column, width)) = cell.content_column
            && let Some(track) = ctx.style.grid_template_columns.get_mut(column)
        {
            let length: taffy::TrackSizingFunction =
                style_helpers::length(width + inset.left + inset.right);
            *track = length.into();
        }
    }
    ctx.cell_insets = cell_insets;
    ctx.collapsed = Some(borders);
}

fn table_context(doc: &BaseDocument, table_id: NodeId) -> Option<Arc<TableContext>> {
    match &doc.nodes[table_id].element_data()?.special_data {
        SpecialElementData::TableRoot(ctx) => Some(Arc::clone(ctx)),
        _ => None,
    }
}
