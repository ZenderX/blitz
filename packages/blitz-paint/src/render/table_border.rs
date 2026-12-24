//! The borders of a `border-collapse: collapse` table (CSS 2.1 §17.6.2), painted once from
//! the edges layout resolved.
//!
//! Where edges cross, the widest and then strongest style takes the junction, ties going to
//! the inline-start and block-start arm; arms alike in width, style and colour share it.
//! Every shape of one colour is filled as one path, so a translucent colour is not doubled.
//!
//! Positions are in the table's grid frame (rows from the block start, columns from the
//! inline start) until a segment is placed, then in the grid box's device pixels.

use std::collections::BTreeMap;
use std::ops::Deref;

use anyrender::PaintScene;
use blitz_dom::node::{LayoutFlow, SpecialElementData};
use blitz_dom::{CollapsedBorders, CollapsedEdge, StickyRows};
use kurbo::{Affine, BezPath, Circle, Point, Rect, Size};
use peniko::{Color, Fill};
use style::computed_values::border_collapse::T as BorderCollapse;
use style::computed_values::direction::T as Direction;
use style::values::computed::BorderStyle;
use style::values::specified::box_::DisplayInside;

use super::ElementCx;
use super::border::{dashed_ratios, grooved_edge_colors};
use crate::color::ToColorColor as _;
use crate::kurbo_css::Edge;

/// Dashes or dots in one edge segment, however far a huge box is scaled down into view.
const MAX_MARKS: f64 = 4096.0;

/// The grid lines of a collapsed table, in device pixels.
pub(super) struct TableGrid {
    /// Column lines from the inline start.
    pub(super) columns: Vec<f64>,
    /// Row lines from the block start.
    pub(super) rows: Vec<f64>,
    mirrored: bool,
    flow: LayoutFlow,
    size: Size,
}

impl TableGrid {
    /// A rect of the grid frame in the grid box's own.
    pub(super) fn place(&self, rect: Rect) -> Rect {
        // Taffy's frame is logical: x the inline axis, y the block axis
        let extent = if self.flow.is_vertical() {
            self.size.height
        } else {
            self.size.width
        };
        let (x0, x1) = if self.mirrored {
            (extent - rect.x1, extent - rect.x0)
        } else {
            (rect.x0, rect.x1)
        };
        if !self.flow.is_vertical() {
            return Rect::new(x0, rect.y0, x1, rect.y1);
        }
        let (left, right) = if self.flow.is_block_left_to_right() {
            (rect.y0, rect.y1)
        } else {
            (self.size.width - rect.y1, self.size.width - rect.y0)
        };
        let (top, bottom) = if self.flow.is_inline_bottom_to_top() {
            (self.size.height - x1, self.size.height - x0)
        } else {
            (x0, x1)
        };
        Rect::new(left, top, right, bottom)
    }
}

/// The line before each track and the one after the last, mirrored within `extent`.
fn lines(tracks: &[taffy::Line<f32>], scale: f64, mirror: Option<f64>) -> Option<Vec<f64>> {
    let near = |track: &taffy::Line<f32>| match mirror {
        Some(extent) => extent - f64::from(track.end) * scale,
        None => f64::from(track.start) * scale,
    };
    let last = tracks.last()?;
    let end = match mirror {
        Some(extent) => extent - f64::from(last.start) * scale,
        None => f64::from(last.end) * scale,
    };
    Some(tracks.iter().map(near).chain([end]).collect())
}

/// The square where up to four edges meet.
struct Junction<'a> {
    area: Rect,
    owner: Option<&'a CollapsedEdge>,
}

impl Junction<'_> {
    /// Whether an arm runs across the square rather than stopping at it.
    fn takes(&self, arm: &CollapsedEdge) -> bool {
        // Two-tone edges would paint their shades over each other's
        let two_tone = matches!(
            arm.style,
            BorderStyle::Groove | BorderStyle::Outset | BorderStyle::Ridge | BorderStyle::Inset
        );
        self.owner.is_some_and(|owner| {
            std::ptr::eq(owner, arm)
                || !two_tone
                    && owner.width == arm.width
                    && owner.style == arm.style
                    && owner.color == arm.color
        })
    }
}

/// A CSS border width in whole device pixels, as browsers snap it.
fn device_width(edge: &CollapsedEdge, scale: f64) -> f64 {
    if edge.width > 0.0 {
        (f64::from(edge.width) * scale).floor().max(1.0)
    } else {
        0.0
    }
}

/// The shapes of every edge, one path per colour.
struct Shapes {
    paths: BTreeMap<[u32; 4], (Color, BezPath)>,
    /// The part of the grid box that can show.
    visible: Rect,
}

impl Shapes {
    fn add(&mut self, color: Color, shape: impl kurbo::Shape) {
        let key = color.components.map(f32::to_bits);
        let (_, path) = self
            .paths
            .entry(key)
            .or_insert_with(|| (color, BezPath::new()));
        path.extend(shape.path_elements(0.1));
    }

    /// One edge segment filling `rect`, which runs along x when `horizontal`.
    fn edge(&mut self, edge: &CollapsedEdge, rect: Rect, horizontal: bool) {
        if rect.width() <= 0.0 || rect.height() <= 0.0 || !rect.overlaps(self.visible) {
            return;
        }
        let color = edge.color.as_srgb_color();
        if color.components[3] <= 0.0 {
            return;
        }
        let thickness = if horizontal {
            rect.height()
        } else {
            rect.width()
        };
        // The part of the edge between two fractions of its thickness, from top or left
        let strip = |from: f64, to: f64| {
            if horizontal {
                Rect::new(rect.x0, rect.y0 + from, rect.x1, rect.y0 + to)
            } else {
                Rect::new(rect.x0 + from, rect.y0, rect.x0 + to, rect.y1)
            }
        };
        match edge.style {
            BorderStyle::None | BorderStyle::Hidden => {}
            BorderStyle::Solid => self.add(color, rect),
            BorderStyle::Double if thickness >= 3.0 => {
                let line = (thickness / 3.0).round();
                self.add(color, strip(0.0, line));
                self.add(color, strip(thickness - line, thickness));
            }
            BorderStyle::Double => self.add(color, rect),
            // One device pixel cannot hold two tones
            BorderStyle::Groove | BorderStyle::Outset | BorderStyle::Ridge | BorderStyle::Inset
                if thickness < 2.0 =>
            {
                self.add(color, rect);
            }
            // §17.6.2: in this model `inset` is `ridge` and `outset` is `groove`
            BorderStyle::Groove | BorderStyle::Outset | BorderStyle::Ridge | BorderStyle::Inset => {
                let ridge = matches!(edge.style, BorderStyle::Ridge | BorderStyle::Inset);
                let side = if horizontal { Edge::Top } else { Edge::Left };
                let (first, second) = grooved_edge_colors(color, side, ridge);
                let half = (thickness / 2.0).ceil();
                self.add(first, strip(0.0, half));
                self.add(second, strip(half, thickness));
            }
            BorderStyle::Dashed => {
                // Browsers pick the ratio by the width in device pixels here
                let (dash, gap) = dashed_ratios(thickness, 1.0);
                self.dashes(
                    color,
                    rect,
                    horizontal,
                    (dash * thickness, gap * thickness),
                    false,
                );
            }
            // Dots this thin are squares on whole pixels, which stay crisp
            BorderStyle::Dotted if thickness <= 3.0 => {
                self.dashes(color, rect, horizontal, (thickness, thickness), true);
            }
            BorderStyle::Dotted => self.dots(color, rect, horizontal),
        }
    }

    /// The marks, of `count` starting `step` apart at `start`, that can show.
    fn shown(
        &self,
        start: f64,
        step: f64,
        count: f64,
        horizontal: bool,
    ) -> impl Iterator<Item = f64> + use<> {
        let (lo, hi) = if horizontal {
            (self.visible.x0, self.visible.x1)
        } else {
            (self.visible.y0, self.visible.y1)
        };
        let first = ((lo - start) / step).floor().max(0.0);
        let last = ((hi - start) / step).ceil().min(count - 1.0);
        let shown = (last - first + 1.0).max(0.0) as u32;
        (0..shown).map(move |i| start + (first + f64::from(i)) * step)
    }

    /// Dashes of `dash` length which begin and end the segment, the gaps nearest to
    /// `gap` absorbing what is left over.
    fn dashes(
        &mut self,
        color: Color,
        rect: Rect,
        horizontal: bool,
        (dash, gap): (f64, f64),
        snapped: bool,
    ) {
        let (start, length) = if horizontal {
            (rect.x0, rect.width())
        } else {
            (rect.y0, rect.height())
        };
        let fewer = ((length + gap) / (dash + gap))
            .floor()
            .clamp(1.0, MAX_MARKS);
        let spread = |count: f64| (length - count * dash) / (count - 1.0).max(1.0);
        let more = fewer + 1.0;
        let count =
            if spread(more) > 0.0 && (spread(more) - gap).abs() < (spread(fewer) - gap).abs() {
                more
            } else {
                fewer
            };
        // A segment too short for two dashes is one
        let (dash, step) = if count < 2.0 {
            (length, length)
        } else {
            (dash, dash + spread(count))
        };
        for at in self.shown(start, step, count, horizontal) {
            let at = if snapped { at.round() } else { at };
            let mark = if horizontal {
                Rect::new(at, rect.y0, at + dash, rect.y1)
            } else {
                Rect::new(rect.x0, at, rect.x1, at + dash)
            };
            self.add(color, mark);
        }
    }

    /// Round dots, one against each end of the segment.
    fn dots(&mut self, color: Color, rect: Rect, horizontal: bool) {
        let (start, length, thickness) = if horizontal {
            (rect.x0, rect.width(), rect.height())
        } else {
            (rect.y0, rect.height(), rect.width())
        };
        let radius = thickness / 2.0;
        let span = length - thickness;
        let gaps = (span / (2.0 * thickness)).round().clamp(1.0, MAX_MARKS);
        let (first, step, count) = if span > 0.0 {
            (start + radius, span / gaps, gaps + 1.0)
        } else {
            (start + length / 2.0, thickness, 1.0)
        };
        for at in self.shown(first, step, count, horizontal) {
            let center = if horizontal {
                Point::new(at, rect.y0 + radius)
            } else {
                Point::new(rect.x0 + radius, at)
            };
            self.add(color, Circle::new(center, radius));
        }
    }
}

/// A collapsed table's resolved edges laid on its grid lines.
struct Painter<'a> {
    borders: &'a CollapsedBorders,
    grid: TableGrid,
    scale: f64,
}

impl<'a> Painter<'a> {
    fn column(&self, boundary: usize) -> f64 {
        let line = usize::from(self.borders.columns[boundary]);
        self.grid.columns[line.min(self.grid.columns.len() - 1)]
    }

    fn row(&self, line: usize) -> f64 {
        self.grid.rows[line.min(self.grid.rows.len() - 1)]
    }

    fn junction(&self, line: usize, boundary: usize) -> Junction<'a> {
        let borders = self.borders;
        let segments = borders.columns.len() - 1;
        let left = (boundary > 0).then(|| borders.horizontal(line, boundary - 1));
        let up = (line > 0).then(|| borders.vertical(line - 1, boundary));
        let right = (boundary < segments).then(|| borders.horizontal(line, boundary));
        let down = (line < borders.rows).then(|| borders.vertical(line, boundary));

        let widest = |a: Option<&CollapsedEdge>, b: Option<&CollapsedEdge>| {
            [a, b]
                .into_iter()
                .flatten()
                .map(|edge| device_width(edge, self.scale))
                .fold(0.0, f64::max)
        };
        let (width, height) = (widest(up, down), widest(left, right));
        let owner = [left, up, right, down]
            .into_iter()
            .flatten()
            .reduce(|best, arm| {
                // Styles are declared weakest to strongest
                if (arm.width, arm.style as u8) > (best.width, best.style as u8) {
                    arm
                } else {
                    best
                }
            });
        let x = (self.column(boundary) - width / 2.0).round();
        let y = (self.row(line) - height / 2.0).round();
        Junction {
            area: Rect::new(x, y, x + width, y + height),
            owner,
        }
    }

    /// Adds every edge of row line `line`, and of the row below it.
    fn line(&self, line: usize, shapes: &mut Shapes) {
        let borders = self.borders;
        let horizontal = !self.grid.flow.is_vertical();
        for segment in 0..borders.columns.len() - 1 {
            let edge = borders.horizontal(line, segment);
            let width = device_width(edge, self.scale);
            if width == 0.0 {
                continue;
            }
            let (start, end) = (
                self.junction(line, segment),
                self.junction(line, segment + 1),
            );
            let x0 = if start.takes(edge) {
                start.area.x0
            } else {
                start.area.x1
            };
            let x1 = if end.takes(edge) {
                end.area.x1
            } else {
                end.area.x0
            };
            let y = (self.row(line) - width / 2.0).round();
            let rect = self.grid.place(Rect::new(x0, y, x1, y + width));
            shapes.edge(edge, rect, horizontal);
        }
        if line == borders.rows {
            return;
        }
        for boundary in 0..borders.columns.len() {
            let edge = borders.vertical(line, boundary);
            let width = device_width(edge, self.scale);
            if width == 0.0 {
                continue;
            }
            let (start, end) = (
                self.junction(line, boundary),
                self.junction(line + 1, boundary),
            );
            let y0 = if start.takes(edge) {
                start.area.y0
            } else {
                start.area.y1
            };
            let y1 = if end.takes(edge) {
                end.area.y1
            } else {
                end.area.y0
            };
            let x = (self.column(boundary) - width / 2.0).round();
            let rect = self.grid.place(Rect::new(x, y0, x + width, y1));
            shapes.edge(edge, rect, !horizontal);
        }
    }
}

impl ElementCx<'_, '_> {
    /// The resolved edges of this box, if it is a collapsed table.
    fn collapsed_borders(&self) -> Option<&CollapsedBorders> {
        match &self.element.special_data {
            SpecialElementData::TableRoot(table) => table.collapsed.as_ref(),
            _ => None,
        }
    }

    pub(super) fn is_collapsed_table(&self) -> bool {
        self.collapsed_borders().is_some()
    }

    /// What `position: sticky` moved of this table, if anything.
    pub(super) fn moved_table_parts(&self) -> Option<impl Deref<Target = StickyRows> + '_> {
        let SpecialElementData::TableRoot(table) = &self.element.special_data else {
            return None;
        };
        Some(table.sticky.borrow()).filter(|sticky| !sticky.cells.is_empty())
    }

    /// Whether this box is a table cell which `position: sticky` moved.
    pub(super) fn is_stuck_cell(&self) -> bool {
        self.node
            .layout_parent
            .get()
            .and_then(|id| self.context.dom.get_node(id))
            .and_then(|node| node.element_data())
            .is_some_and(|element| {
                matches!(&element.special_data,
                    SpecialElementData::TableRoot(table)
                        if table.sticky.borrow().cells.contains(&self.node.id))
            })
    }

    /// A cell whose borders its table paints.
    pub(super) fn is_collapsed_table_cell(&self) -> bool {
        self.style.clone_border_collapse() == BorderCollapse::Collapse
            && self.style.clone_display().inside() == DisplayInside::TableCell
            && self
                .node
                .layout_parent
                .get()
                .and_then(|id| self.context.dom.get_node(id))
                .and_then(|node| node.element_data())
                .is_some_and(|element| {
                    // Cells past the grid's bounds are ordered after it, and paint their own
                    matches!(&element.special_data,
                        SpecialElementData::TableRoot(table) if table.collapsed.is_some()
                            && (self.node.final_layout().order as usize) < table.cells.len())
                })
    }

    pub(super) fn collapsed_grid(&self) -> Option<TableGrid> {
        let SpecialElementData::TableRoot(table) = &self.element.special_data else {
            return None;
        };
        table.collapsed.as_ref()?;
        let info = table.computed_grid_info.borrow();
        let info = info.as_ref()?;
        let size = self.frame.border_box.size();
        let flow = self.element.layout_flow;
        // A vertical flow's `is_inline_bottom_to_top` already covers `rtl`
        let mirrored = self.style.clone_direction() == Direction::Rtl && !flow.is_vertical();
        Some(TableGrid {
            columns: lines(
                &info.columns.positions,
                self.scale,
                mirrored.then_some(size.width),
            )?,
            rows: lines(&info.rows.positions, self.scale, None)?,
            mirrored,
            flow,
            size,
        })
    }

    /// The edges of a collapsed table, over its cells. `transform` is the table box's and
    /// `clip_rect` the part of the screen that can show.
    pub(super) fn draw_table_borders(
        &self,
        scene: &mut impl PaintScene,
        transform: Affine,
        clip_rect: Rect,
    ) {
        let Some(borders) = self.collapsed_borders().filter(|_| self.is_visible()) else {
            return;
        };
        let Some(grid) = self.collapsed_grid() else {
            return;
        };

        let transform = transform * Affine::translate(self.frame.border_box.origin().to_vec2());
        let screen = Affine::translate((-self.context.initial_x, -self.context.initial_y));
        let visible = (screen * transform)
            .inverse()
            .transform_rect_bbox(clip_rect);
        // A degenerate transform has no inverse
        let visible = if visible.is_finite() {
            visible
        } else {
            grid.size.to_rect()
        };

        let painter = Painter {
            borders,
            grid,
            scale: self.scale,
        };
        let mut shapes = Shapes {
            paths: BTreeMap::new(),
            visible,
        };
        for line in 0..=borders.rows {
            // The lines around it bound how far a line's edges reach
            let band = painter.grid.place(Rect::new(
                painter.grid.columns[0],
                painter.row(line.saturating_sub(1)),
                painter.grid.columns[painter.grid.columns.len() - 1],
                painter.row(line + 1),
            ));
            let hidden = !band.inflate(1.0, 1.0).overlaps(visible);
            if !hidden {
                painter.line(line, &mut shapes);
            }
        }
        for (color, path) in shapes.paths.values() {
            scene.fill(Fill::NonZero, transform, *color, None, path);
        }
    }
}
