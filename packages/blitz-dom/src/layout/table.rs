use blitz_traits::node_id::NodeId;
use std::{collections::HashSet, ops::Range, sync::Arc};

use atomic_refcell::AtomicRefCell;
use markup5ever::local_name;
use style::values::specified::box_::{DisplayInside, DisplayOutside};
use style::{
    Atom, computed_values::border_collapse::T as BorderCollapse,
    computed_values::table_layout::T as TableLayout,
};
use taffy::{
    DetailedGridInfo, LayoutPartialTree as _, ResolveOrZero, TrackSizingFunction, style_helpers,
};

use crate::BaseDocument;

use super::damage::{CONSTRUCT_BOX, CONSTRUCT_DESCENDENT, CONSTRUCT_FC};
use super::resolve_calc_value;
use super::table_borders::CollapsedBorders;

/// HTML's limit on `colspan`, and the most columns a table's grid has
const MAX_COLUMNS: u16 = 1000;
/// Taffy has this many tracks on an axis and stacks every later one on the last
const MAX_ROWS: u16 = 10_000;
/// Rows times columns, which bounds the edge store and the tracks spans cover
const MAX_SLOTS: usize = 1 << 20;

pub struct TableTreeWrapper<'doc> {
    pub(crate) doc: &'doc mut BaseDocument,
    pub(crate) ctx: Arc<TableContext>,
}

#[derive(Debug, Clone)]
pub struct TableContext {
    pub style: taffy::Style<Atom>,
    pub cells: Vec<TableCell>,
    pub rows: Vec<TableRow>,
    pub computed_grid_info: AtomicRefCell<Option<DetailedGridInfo<Atom>>>,
    pub border_collapse: BorderCollapse,
    /// The winning border of every grid edge, when `border-collapse` is `collapse`.
    pub collapsed: Option<CollapsedBorders>,
    /// The border each cell was last laid out with, in a collapsed table.
    pub(crate) cell_insets: Vec<taffy::Rect<f32>>,
    /// The table's `display: table-caption` children, in tree order.
    pub captions: Vec<NodeId>,
    /// The cells past the grid's bounds, stacked under it at its width in tree order.
    pub overflow: Vec<NodeId>,
    /// Whether the grid's bounds left out any row or cell.
    pub truncated: bool,
    /// With captions, the table element's box stands for the table wrapper box and this
    /// is the table grid box within it, as the offset of its border box from the
    /// element's and its size.
    pub grid_box: AtomicRefCell<Option<(taffy::Point<f32>, taffy::Size<f32>)>>,
    /// What the last sticky pass moved.
    pub sticky: AtomicRefCell<StickyRows>,
}

/// The parts of a table which `position: sticky` holds out of their place in the grid.
#[derive(Debug, Clone, Default)]
pub struct StickyRows {
    /// How far each row moved with its row group and itself; empty when none did.
    pub rows: Vec<taffy::Point<f32>>,
    /// The cells which moved, by themselves or with their row.
    pub cells: HashSet<NodeId>,
}

// #[derive(Debug, Clone, Eq, PartialEq)]
// pub enum TableItemKind {
//     Row,
//     Cell,
// }

#[derive(Debug, Clone)]
pub struct TableCell {
    // kind: TableItemKind,
    pub(crate) node_id: NodeId,
    pub(crate) style: taffy::Style<Atom>,
    /// Zero-based grid position and the tracks covered.
    pub(crate) row: u16,
    pub(crate) column: u16,
    pub(crate) rowspan: u16,
    pub(crate) colspan: u16,
    /// The template column a content-box width sizes, and that width with its padding.
    pub(crate) content_column: Option<(usize, f32)>,
}

impl TableCell {
    /// The row lines the cell starts and ends on.
    pub(crate) fn rows(&self) -> (usize, usize) {
        let start = usize::from(self.row);
        (start, start + usize::from(self.rowspan))
    }
}

#[derive(Debug, Clone)]
pub struct TableRow {
    // kind: TableItemKind,
    pub node_id: NodeId,
    pub height: f32,
    /// The row group holding the row, if it is in one.
    pub(crate) group: Option<NodeId>,
}

pub(crate) fn build_table_context(
    doc: &mut BaseDocument,
    table_root_node_id: NodeId,
) -> (TableContext, Vec<NodeId>) {
    let mut cells: Vec<TableCell> = Vec::new();
    let mut rows: Vec<TableRow> = Vec::new();
    let mut row = 0u16;
    let mut col = 0u16;

    let root_node = &mut doc.nodes[table_root_node_id];

    let children = root_node.flat_children().into_owned();

    let Some(stylo_styles) = root_node.primary_styles() else {
        panic!("Ignoring table because it has no styles");
    };

    let mut style = stylo_taffy::to_taffy_style(&stylo_styles);
    style.item_is_table = true;
    // Use `dense` row-flow so that each cell scans the row from its
    // leftmost column for the first free track. Without `dense`,
    // `place_definite_secondary_axis_item` keeps a per-item secondary
    // cursor across rows, which means cells in later rows do not
    // backfill columns freed up by rowspan cells from earlier rows.
    style.grid_auto_flow = taffy::GridAutoFlow::RowDense;
    style.grid_auto_columns = Vec::new();
    style.grid_auto_rows = Vec::new();

    let is_fixed = match stylo_styles.clone_table_layout() {
        TableLayout::Fixed => true,
        TableLayout::Auto => false,
    };

    let border_collapse = stylo_styles.clone_border_collapse();
    let border_spacing = stylo_styles.clone_border_spacing().0;

    drop(stylo_styles);

    let mut column_sizes: Vec<taffy::TrackSizingFunction> = Vec::new();
    let mut captions: Vec<NodeId> = Vec::new();
    for child_id in children.iter().copied() {
        let is_caption = doc.nodes[child_id].is_element()
            && doc.nodes[child_id]
                .primary_styles()
                .is_some_and(|s| s.clone_display().outside() == DisplayOutside::TableCaption);
        if is_caption {
            captions.push(child_id);
            continue;
        }
        collect_table_cells(
            doc,
            child_id,
            None,
            is_fixed,
            border_collapse,
            &mut row,
            &mut col,
            &mut cells,
            &mut rows,
            &mut column_sizes,
        );
    }
    let (row_count, overflow) = place_cells(&mut cells, &rows, border_collapse);
    let truncated = !overflow.is_empty() || rows.len() > row_count;
    rows.truncate(row_count);
    column_sizes.resize(col as usize, style_helpers::auto());

    style.grid_template_columns = column_sizes.into_iter().map(|dim| dim.into()).collect();
    style.grid_template_rows = vec![style_helpers::auto(); row_count];

    style.gap = match border_collapse {
        BorderCollapse::Separate => {
            // In the separated borders model, `border-spacing` also applies between
            // the table border and the outermost cells, in addition to between cells.
            let spacing_x = border_spacing.width.px();
            let spacing_y = border_spacing.height.px();
            let padding = style.padding.resolve_or_zero(None, resolve_calc_value);
            style.padding = taffy::Rect {
                left: style_helpers::length(padding.left + spacing_x),
                right: style_helpers::length(padding.right + spacing_x),
                top: style_helpers::length(padding.top + spacing_y),
                bottom: style_helpers::length(padding.bottom + spacing_y),
            };
            taffy::Size {
                width: style_helpers::length(spacing_x),
                height: style_helpers::length(spacing_y),
            }
        }
        // `border-spacing` and the table's padding do not apply to collapsed borders
        BorderCollapse::Collapse => {
            style.padding = taffy::Rect::ZERO.map(style_helpers::length);
            style.border = taffy::Rect::ZERO.map(style_helpers::length);
            taffy::Size::ZERO.map(style_helpers::length)
        }
    };

    let layout_children = cells
        .iter()
        .map(|cell| cell.node_id)
        .chain(captions.iter().copied())
        .chain(overflow.iter().copied())
        .collect();

    (
        TableContext {
            style,
            cells,
            rows,
            computed_grid_info: AtomicRefCell::new(None),
            border_collapse,
            collapsed: None,
            cell_insets: Vec::new(),
            captions,
            overflow,
            truncated,
            grid_box: AtomicRefCell::new(None),
            sticky: AtomicRefCell::default(),
        },
        layout_children,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn collect_table_cells(
    doc: &mut BaseDocument,
    node_id: NodeId,
    group: Option<NodeId>,
    is_fixed: bool,
    border_collapse: BorderCollapse,
    row: &mut u16,
    col: &mut u16,
    cells: &mut Vec<TableCell>,
    rows: &mut Vec<TableRow>,
    columns: &mut Vec<TrackSizingFunction>,
) {
    let node = &mut doc.nodes[node_id];

    if !node.is_element() {
        return;
    }

    let Some(display) = node.primary_styles().map(|s| s.clone_display()) else {
        #[cfg(feature = "tracing")]
        tracing::info!("Ignoring table descendent because it has no styles");
        return;
    };

    if display.outside() == DisplayOutside::None {
        node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
        return;
    }

    match display.inside() {
        DisplayInside::TableRowGroup
        | DisplayInside::TableHeaderGroup
        | DisplayInside::TableFooterGroup
        | DisplayInside::Contents => {
            let group = if display.inside() == DisplayInside::Contents {
                group
            } else {
                Some(node_id)
            };
            let children = doc.nodes[node_id].flat_children().into_owned();
            for child_id in children.iter().copied() {
                doc.nodes[child_id]
                    .remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                collect_table_cells(
                    doc,
                    child_id,
                    group,
                    is_fixed,
                    border_collapse,
                    row,
                    col,
                    cells,
                    rows,
                    columns,
                );
            }
        }
        DisplayInside::TableRow => {
            node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
            // Every row past the bound shares one line, and none of them is laid out
            *row = (*row).min(MAX_ROWS) + 1;
            *col = 0;

            rows.push(TableRow {
                node_id,
                height: 0.0,
                group,
            });

            let children = doc.nodes[node_id].flat_children().into_owned();
            for child_id in children.iter().copied() {
                collect_table_cells(
                    doc,
                    child_id,
                    group,
                    is_fixed,
                    border_collapse,
                    row,
                    col,
                    cells,
                    rows,
                    columns,
                );
            }
        }
        DisplayInside::TableCell => {
            // node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
            let stylo_style = &node.primary_styles().unwrap();
            let colspan: u16 = node
                .attr(local_name!("colspan"))
                .and_then(|val| val.parse::<u32>().ok())
                .unwrap_or(1)
                .clamp(1, u32::from(MAX_COLUMNS.saturating_sub(*col).max(1)))
                as u16;
            let rowspan: u16 = node
                .attr(local_name!("rowspan"))
                .and_then(|val| val.parse::<u16>().ok())
                .map(|v| v.clamp(1, 65534))
                .unwrap_or(1);
            let mut style = stylo_taffy::to_taffy_style(stylo_style);

            let mut content_column = None;
            if *row == 1 {
                let column = match style.size.width.tag() {
                    taffy::CompactLength::LENGTH_TAG => {
                        let len = style.size.width.value();
                        let padding = style.padding.resolve_or_zero(None, resolve_calc_value);
                        let border = style.border.resolve_or_zero(None, resolve_calc_value);
                        if style.box_sizing == taffy::BoxSizing::ContentBox
                            && border_collapse == BorderCollapse::Collapse
                        {
                            content_column =
                                Some((columns.len(), len + padding.left + padding.right));
                        }
                        match style.box_sizing {
                            taffy::BoxSizing::ContentBox => style_helpers::length(
                                len + padding.left + padding.right + border.left + border.right,
                            ),
                            taffy::BoxSizing::BorderBox => style_helpers::length(len),
                        }
                    }
                    taffy::CompactLength::PERCENT_TAG => {
                        if is_fixed {
                            style_helpers::percent(style.size.width.value())
                        } else {
                            style_helpers::auto()
                        }
                    }
                    taffy::CompactLength::AUTO_TAG => style_helpers::auto(),
                    // Dimension values are always length, percentage, auto or calc(),
                    // so any other tag is a calc() value. Pass it through so that
                    // Taffy resolves it against the table's inner width.
                    _ => style.size.width.into(),
                };
                columns.push(column);
            }

            // The margin properties do not apply to table-internal elements
            style.margin = taffy::Rect::ZERO.map(style_helpers::length);

            // Let Taffy auto-place the column. Combined with
            // `grid_auto_flow: RowDense` set on the table root, each cell
            // scans from the first track in its row for a free position,
            // which makes cells automatically skip columns occupied by
            // rowspan cells from earlier rows.
            style.grid_column = taffy::Line {
                start: style_helpers::auto(),
                end: style_helpers::span(colspan),
            };
            style.grid_row = taffy::Line {
                start: style_helpers::line(*row as i16),
                end: style_helpers::span(rowspan),
            };
            style.size.width = style_helpers::auto();
            cells.push(TableCell {
                node_id,
                style,
                row: row.saturating_sub(1),
                column: 0,
                rowspan,
                colspan,
                content_column,
            });

            *col = col.saturating_add(colspan).min(MAX_COLUMNS);
        }
        DisplayInside::Flow
        | DisplayInside::FlowRoot
        | DisplayInside::Flex
        | DisplayInside::WebkitBox
        | DisplayInside::Grid
        | DisplayInside::Ruby
        | DisplayInside::RubyBase
        | DisplayInside::RubyBaseContainer
        | DisplayInside::RubyText
        | DisplayInside::RubyTextContainer => {
            node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
            // Probably a table caption: ignore
            // println!(
            //     "Warning: ignoring non-table typed descendent of table ({:?})",
            //     display.inside()
            // );
        }
        DisplayInside::TableColumnGroup | DisplayInside::TableColumn | DisplayInside::Table => {
            node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
            //Ignore
        }
        DisplayInside::None => {
            node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
            // Ignore
        }
    }
}

/// Clips each `rowspan` at the end of its row group, and gives each cell the column it
/// takes: the first in its row with room for it. A cell which finds none within
/// [`MAX_COLUMNS`], and every cell from the row at which the grid would pass its bounds,
/// is moved out of `cells`. Returns the grid's row count and the cells moved out.
fn place_cells(
    cells: &mut Vec<TableCell>,
    rows: &[TableRow],
    border_collapse: BorderCollapse,
) -> (usize, Vec<NodeId>) {
    let mut group_ends = vec![0; rows.len()];
    for index in (0..rows.len()).rev() {
        group_ends[index] = match rows.get(index + 1) {
            Some(next) if next.group == rows[index].group => group_ends[index + 1],
            _ => index + 1,
        };
    }
    let max_columns = usize::from(MAX_COLUMNS);
    // The rows a grid of `columns` may have
    let capacity = |columns: usize| usize::from(MAX_ROWS).min(MAX_SLOTS / columns.max(1));

    // The first free row of each column
    let mut free_from: Vec<usize> = Vec::new();
    let mut current_row = None;
    // Every column before this one is taken in the current row
    let mut first_free = 0;
    // The columns in use, and those in use above the current row
    let (mut columns, mut columns_above) = (0, 0);
    let mut cut_at = None;
    for cell in cells.iter_mut() {
        let row = usize::from(cell.row);
        if current_row != Some(row) {
            current_row = Some(row);
            first_free = 0;
            columns_above = columns;
        }
        // Stays for a cell which finds no column
        cell.column = MAX_COLUMNS;
        if let Some(&end) = group_ends.get(row) {
            cell.rowspan = usize::from(cell.rowspan).min(end - row) as u16;
        }
        while free_from.get(first_free).is_some_and(|&from| from > row) {
            first_free += 1;
        }

        let width = usize::from(cell.colspan);
        let mut column = first_free;
        while column < max_columns
            && let Some(taken) = (column..(column + width).min(free_from.len()))
                .rev()
                .find(|&index| free_from[index] > row)
        {
            column = taken + 1;
        }
        if column >= max_columns {
            continue;
        }
        let width = width.min(max_columns - column);
        columns = columns.max(column + width);
        if row >= capacity(columns) {
            cut_at = Some(row.min(capacity(columns_above)));
            break;
        }
        if free_from.len() < column + width {
            free_from.resize(column + width, 0);
        }
        free_from[column..column + width].fill(row + usize::from(cell.rowspan));
        cell.colspan = width as u16;
        cell.column = column as u16;
    }

    let row_count = cut_at.unwrap_or_else(|| rows.len().min(capacity(columns)));
    // Cells outside any row are in a table without rows too
    let cell_rows = row_count.max(1);
    let mut overflow = Vec::new();
    cells.retain_mut(|cell| {
        let row = usize::from(cell.row);
        // Cells after the cut were never placed, and their rows are past it
        if row >= cell_rows || cell.column >= MAX_COLUMNS {
            overflow.push(cell.node_id);
            return false;
        }
        cell.rowspan = usize::from(cell.rowspan).min(cell_rows - row) as u16;
        cell.style.grid_row.end = style_helpers::span(cell.rowspan);
        cell.style.grid_column.end = style_helpers::span(cell.colspan);
        // Taffy must agree with the columns the borders are resolved on, and need not
        // search for them. A cell outside any row is left for it to place
        if border_collapse == BorderCollapse::Collapse
            || cell.style.grid_row.start != style_helpers::line(0)
        {
            cell.style.grid_column.start = style_helpers::line(cell.column as i16 + 1);
        }
        true
    });
    (row_count, overflow)
}

pub struct RangeIter(Range<usize>);

impl Iterator for RangeIter {
    type Item = taffy::NodeId;

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(taffy::NodeId::from)
    }
}

impl taffy::TraversePartialTree for TableTreeWrapper<'_> {
    type ChildIter<'a>
        = RangeIter
    where
        Self: 'a;

    #[inline(always)]
    fn child_ids(&self, _node_id: taffy::NodeId) -> Self::ChildIter<'_> {
        RangeIter(0..self.ctx.cells.len())
    }

    #[inline(always)]
    fn child_count(&self, _node_id: taffy::NodeId) -> usize {
        self.ctx.cells.len()
    }

    #[inline(always)]
    fn get_child_id(&self, _node_id: taffy::NodeId, index: usize) -> taffy::NodeId {
        index.into()
    }
}
impl taffy::TraverseTree for TableTreeWrapper<'_> {}

impl taffy::LayoutPartialTree for TableTreeWrapper<'_> {
    type CoreContainerStyle<'a>
        = &'a taffy::Style<Atom>
    where
        Self: 'a;

    type CustomIdent = Atom;

    fn get_core_container_style(&self, _node_id: taffy::NodeId) -> &taffy::Style<Atom> {
        &self.ctx.style
    }

    fn resolve_calc_value(&self, calc_ptr: *const (), parent_size: f32) -> f32 {
        resolve_calc_value(calc_ptr, parent_size)
    }

    fn set_unrounded_layout(&mut self, node_id: taffy::NodeId, layout: &taffy::Layout) {
        let node_id = crate::taffy_node_id(self.ctx.cells[usize::from(node_id)].node_id);
        self.doc.set_unrounded_layout(node_id, layout)
    }

    fn compute_child_layout(
        &mut self,
        node_id: taffy::NodeId,
        inputs: taffy::tree::LayoutInput,
    ) -> taffy::LayoutOutput {
        let cell = &self.ctx.cells[usize::from(node_id)];
        let node_id = crate::taffy_node_id(cell.node_id);
        self.doc.compute_child_layout(node_id, inputs)
    }
}

impl taffy::LayoutGridContainer for TableTreeWrapper<'_> {
    type GridContainerStyle<'a>
        = &'a taffy::Style<Atom>
    where
        Self: 'a;

    type GridItemStyle<'a>
        = &'a taffy::Style<Atom>
    where
        Self: 'a;

    fn get_grid_container_style(&self, node_id: taffy::NodeId) -> Self::GridContainerStyle<'_> {
        self.get_core_container_style(node_id)
    }

    fn get_grid_child_style(&self, child_node_id: taffy::NodeId) -> Self::GridItemStyle<'_> {
        &self.ctx.cells[usize::from(child_node_id)].style
    }

    fn set_detailed_grid_info(
        &mut self,
        _node_id: taffy::NodeId,
        detailed_grid_info: DetailedGridInfo<Atom>,
    ) {
        *self.ctx.computed_grid_info.borrow_mut() = Some(detailed_grid_info);
    }
}
