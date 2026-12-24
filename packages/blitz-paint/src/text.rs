use anyrender::PaintScene;
use blitz_dom::{
    BaseDocument, NodeId,
    node::{LayoutFlow, TextBrush, TextLayout},
    util::ToColorColor,
};
use kurbo::{Affine, BezPath, Cap, Circle, Rect, Stroke};
use parley::{Affinity, Cursor, GlyphRun, Layout, Line, PositionedLayoutItem, Selection};
use peniko::Fill;
use smallvec::SmallVec;
use std::collections::HashMap;
use style::properties::ComputedValues;
use style::properties::generated::longhands::text_decoration_style::computed_value::T as TextDecorationStyle;
use style::properties::generated::longhands::visibility::computed_value::T as Visibility;
use style::values::computed::font::{FontStyle, FontSynthesis, FontSynthesisStyle};
use style::values::computed::{
    Length, LengthPercentage, TextDecorationLength, TextDecorationLine, TextUnderlinePosition,
};
use style::values::generics::text::{GenericTextDecorationInset, GenericTextDecorationLength};

use crate::color::Color;
use crate::glyph_paint::GlyphPaint;
use crate::text_overflow::LineCuts;
use crate::{FONT_EMBOLDEN_ENABLED, SELECTION_COLOR};

/// The map from a line's layout coordinates to the scene: one transform for horizontal
/// text, and one per line where vertical lines turn onto the block axis.
pub(crate) type LineTransform<'a> = &'a dyn Fn(&Line<'_, TextBrush>) -> Affine;

/// A glyph run of a [`LineText`].
#[derive(Clone)]
pub(crate) struct TextRun<'a> {
    pub(crate) glyph_run: GlyphRun<'a, TextBrush>,
    /// The advance and source character of each glyph, in vertical text only.
    cells: Vec<(f32, char)>,
}

impl TextRun<'_> {
    pub(crate) fn node_id(&self) -> NodeId {
        self.glyph_run.style().brush.id
    }
}

/// A `text-emphasis` mark and the character cell it sits by.
#[derive(Clone)]
pub(crate) struct EmphasisMark<'a> {
    pub(crate) mark: &'a Layout<TextBrush>,
    pub(crate) node_id: NodeId,
    pub(crate) x: f32,
    pub(crate) advance: f32,
    /// Of the glyph run the character is in.
    pub(crate) baseline: f32,
    pub(crate) ascent: f32,
    pub(crate) descent: f32,
}

/// What one drawing takes of a line. A drawing walks only what it paints: a walk of the
/// whole line per inline group or shadow list is quadratic in the spans of a paragraph.
pub(crate) struct LineText<'a> {
    pub(crate) index: usize,
    pub(crate) line: Line<'a, TextBrush>,
    pub(crate) runs: Vec<TextRun<'a>>,
    /// The hyphen a soft-hyphen break draws after the last of `runs`.
    pub(crate) hyphen: Option<u32>,
    pub(crate) marks: Vec<EmphasisMark<'a>>,
}

/// The entry of `lines` for line `index`; lines are added in order.
fn line_entry<'l, 'a>(
    lines: &'l mut Vec<LineText<'a>>,
    index: usize,
    line: &Line<'a, TextBrush>,
) -> &'l mut LineText<'a> {
    if lines.last().is_none_or(|last| last.index != index) {
        lines.push(LineText {
            index,
            line: *line,
            runs: Vec::new(),
            hyphen: None,
            marks: Vec::new(),
        });
    }
    let last = lines.len() - 1;
    &mut lines[last]
}

/// The lines of `layout`, shared out among `parts` drawings by the node of each run and
/// mark. `extras` adds the hyphens and emphasis marks of an inline formatting context.
pub(crate) fn split_lines<'a>(
    layout: &'a Layout<TextBrush>,
    extras: Option<&'a TextLayout>,
    is_vertical: bool,
    parts: usize,
    mut part_of: impl FnMut(NodeId) -> usize,
) -> Vec<Vec<LineText<'a>>> {
    let mut split: Vec<Vec<LineText<'a>>> = (0..parts).map(|_| Vec::new()).collect();
    for (index, line) in layout.lines().enumerate() {
        let mut last_part = None;
        // The parley run being walked: it holds several glyph runs
        let mut parley_run = None;
        let mut cells = Vec::new().into_iter();
        for item in line.items() {
            let PositionedLayoutItem::GlyphRun(glyph_run) = item else {
                continue;
            };
            let run = glyph_run.run();
            let is_new_run = parley_run.replace(run.index()) != Some(run.index());
            if is_new_run && is_vertical {
                cells = run
                    .visual_clusters()
                    .flat_map(|cluster| {
                        let source = cluster.source_char();
                        cluster.glyphs().map(move |glyph| (glyph.advance, source))
                    })
                    .collect::<Vec<_>>()
                    .into_iter();
            }
            if is_new_run && let Some(text) = extras.filter(|text| !text.emphasis_marks.is_empty())
            {
                let metrics = run.metrics();
                let mut x = glyph_run.offset();
                for cluster in run.visual_clusters() {
                    let advance = cluster.advance();
                    if let Some(mark) = text.emphasis_mark(&cluster) {
                        let node_id = cluster.first_style().brush.id;
                        line_entry(&mut split[part_of(node_id)], index, &line)
                            .marks
                            .push(EmphasisMark {
                                mark,
                                node_id,
                                x,
                                advance,
                                baseline: glyph_run.baseline(),
                                ascent: metrics.ascent,
                                descent: metrics.descent,
                            });
                    }
                    x += advance;
                }
            }
            let part = part_of(glyph_run.style().brush.id);
            last_part = Some(part);
            let glyph_cells = if is_vertical {
                cells.by_ref().take(glyph_run.glyphs().count()).collect()
            } else {
                Vec::new()
            };
            line_entry(&mut split[part], index, &line)
                .runs
                .push(TextRun {
                    glyph_run,
                    cells: glyph_cells,
                });
        }
        if let Some(part) = last_part
            && let Some(hyphen) = extras.and_then(|text| text.line_hyphen(&line))
        {
            line_entry(&mut split[part], index, &line).hyphen = Some(hyphen.glyph_id);
        }
    }
    split
}

/// [`split_lines`] again, of lines already split. A `part_of` of `None` leaves a run out;
/// parts are numbered from 0 in the order first asked for.
pub(crate) fn split_again<'a>(
    lines: &[LineText<'a>],
    mut part_of: impl FnMut(NodeId) -> Option<usize>,
) -> Vec<Vec<LineText<'a>>> {
    fn grown<'l, 'a>(
        split: &'l mut Vec<Vec<LineText<'a>>>,
        part: usize,
    ) -> &'l mut Vec<LineText<'a>> {
        if split.len() <= part {
            split.resize_with(part + 1, Vec::new);
        }
        &mut split[part]
    }
    let mut split = Vec::new();
    for text in lines {
        let mut last_part = None;
        for run in &text.runs {
            last_part = part_of(run.node_id());
            if let Some(part) = last_part {
                line_entry(grown(&mut split, part), text.index, &text.line)
                    .runs
                    .push(run.clone());
            }
        }
        if let (Some(part), Some(hyphen)) = (last_part, text.hyphen) {
            line_entry(grown(&mut split, part), text.index, &text.line).hyphen = Some(hyphen);
        }
        for mark in &text.marks {
            if let Some(part) = part_of(mark.node_id) {
                line_entry(grown(&mut split, part), text.index, &text.line)
                    .marks
                    .push(mark.clone());
            }
        }
    }
    split
}

/// Per-font-face cache of the OS/2 `usWinAscent / unitsPerEm` ratio, keyed by the font
/// blob's unique id and face index. `None` is cached for fonts without a usable OS/2 or
/// head table so they aren't re-parsed either.
type WinAscentCache = HashMap<(u64, u32), Option<f32>>;

/// The font's OS/2 `usWinAscent`, in the same (device) pixels as `font_size`.
///
/// This is the ascent browsers use as the top of the "em box" when positioning overlines. It
/// is typically taller than the hhea ascent Parley exposes via [`parley::layout::run::RunMetrics`].
/// Returns `None` when the font has no OS/2 table.
fn win_ascent(cache: &mut WinAscentCache, font: &parley::FontData, font_size: f32) -> Option<f32> {
    let ratio = *cache
        .entry((font.data.id(), font.index))
        .or_insert_with(|| win_ascent_ratio(font));
    Some(ratio? * font_size)
}

/// The unitless `usWinAscent / unitsPerEm` ratio for a font face, or `None` when the font
/// has no usable head/OS/2 table.
fn win_ascent_ratio(font: &parley::FontData) -> Option<f32> {
    use skrifa::raw::{FontRef, TableProvider as _};
    let font_ref = FontRef::from_index(font.data.as_ref(), font.index).ok()?;
    let units_per_em = font_ref.head().ok()?.units_per_em();
    let win_ascent = font_ref.os2().ok()?.us_win_ascent();
    Some(win_ascent as f32 / units_per_em as f32)
}

/// Mirrors Blink's `SelectBestDashGap`: choose the gap length (as close as possible to
/// `gap_length`) that fits a whole number of `dash_length` dashes across `stroke_length`,
/// so dashes are evenly distributed and a dash lands at each end of the line.
fn select_best_dash_gap(stroke_length: f64, dash_length: f64, gap_length: f64) -> f64 {
    let available_length = stroke_length + gap_length;
    let min_num_dashes = (available_length / (dash_length + gap_length)).floor();
    let max_num_dashes = min_num_dashes + 1.0;
    let min_num_gaps = min_num_dashes - 1.0;
    let max_num_gaps = max_num_dashes - 1.0;
    if min_num_gaps < 1.0 {
        return gap_length;
    }
    let min_gap = (stroke_length - min_num_dashes * dash_length) / min_num_gaps;
    let max_gap = (stroke_length - max_num_dashes * dash_length) / max_num_gaps;
    if max_gap <= 0.0 || (min_gap - gap_length).abs() < (max_gap - gap_length).abs() {
        min_gap
    } else {
        max_gap
    }
}

/// A text decoration resolved from a single "decorating box" (an element that
/// sets `text-decoration-line`), ready to be drawn over a glyph run. Because the
/// `text-decoration-*` properties do not inherit, decorations are propagated from
/// ancestors rather than inherited, so a run may be covered by several of these.
///
/// Only the run-independent (style-derived) values are stored here so an instance
/// can be cached on the ancestor stack and reused across every run within the same
/// decorating box. The `text-decoration-inset` and `text-underline-offset` values
/// depend on the run's advance/font-size and are resolved lazily when drawing.
#[derive(Clone)]
struct ResolvedDecoration {
    line: TextDecorationLine,
    style: TextDecorationStyle,
    color: Color,
    thickness: TextDecorationLength,
    /// `text-underline-offset`; `None` for `auto`. Resolved per run.
    underline_offset: Option<LengthPercentage>,
    /// Whether `text-underline-position: under` is in effect.
    underline_under: bool,
    /// Whether `text-underline-position: from-font` is in effect.
    underline_from_font: bool,
    /// `text-decoration-inset`. Resolved per run.
    inset: GenericTextDecorationInset<LengthPercentage>,
}

/// An element on the current ancestor path (inline root -> run node), caching the
/// values resolved from its computed style so descending into the same node across
/// consecutive runs doesn't re-resolve them.
struct DecorationStackEntry {
    node_id: NodeId,
    /// This node's (inherited) text colour, used for the glyphs of runs whose
    /// innermost node is this one.
    text_color: Color,
    /// `-webkit-text-fill-color` and `-webkit-text-stroke` for the same runs.
    paint: GlyphPaint,
    /// The decoration this node introduces as a decorating box, if any.
    decoration: Option<ResolvedDecoration>,
    /// Whether `font-synthesis-weight` lets runs of this node draw a synthesized bold.
    may_synthesize_weight: bool,
    /// Whether `font-synthesis-style` lets runs of this node draw a synthesized slant:
    /// `oblique-only` allows it for `oblique` but not for `italic`.
    may_synthesize_style: bool,
    /// `visibility`: a run of a hidden node paints neither glyphs nor decorations.
    is_visible: bool,
}

/// Whether the text of `node_id` paints, going by its `visibility`.
pub(crate) fn is_visible(doc: &BaseDocument, node_id: NodeId) -> bool {
    doc.get_node(node_id)
        .and_then(|node| node.primary_styles())
        .is_none_or(|styles| styles.get_inherited_box().visibility == Visibility::Visible)
}

/// Resolve the cached style values for a single node into a [`DecorationStackEntry`].
fn resolve_decoration_entry(doc: &BaseDocument, node_id: NodeId) -> DecorationStackEntry {
    let Some(styles) = doc.get_node(node_id).and_then(|node| node.primary_styles()) else {
        return DecorationStackEntry {
            node_id,
            text_color: Color::BLACK,
            paint: GlyphPaint::default(),
            decoration: None,
            may_synthesize_weight: true,
            may_synthesize_style: true,
            is_visible: true,
        };
    };

    let font = styles.get_font();
    let may_synthesize_weight = font.font_synthesis_weight == FontSynthesis::Auto;
    let may_synthesize_style = match font.font_synthesis_style {
        FontSynthesisStyle::Auto => true,
        FontSynthesisStyle::None => false,
        FontSynthesisStyle::ObliqueOnly => font.font_style != FontStyle::ITALIC,
    };

    let text_color = styles.get_inherited_text().color.as_color_color();
    // Decorations propagate through the box tree, and a `display: contents` element
    // generates no box, so its decorations have no effect on descendants.
    let decoration = if styles.clone_display().is_contents() {
        None
    } else {
        resolve_decoration(&styles)
    };

    DecorationStackEntry {
        node_id,
        text_color,
        paint: GlyphPaint::of(&styles),
        decoration,
        may_synthesize_weight,
        may_synthesize_style,
        is_visible: styles.get_inherited_box().visibility == Visibility::Visible,
    }
}

/// The decoration a box styled `styles` introduces as a decorating box, if any.
fn resolve_decoration(styles: &ComputedValues) -> Option<ResolvedDecoration> {
    let itext = styles.get_inherited_text();
    let text = styles.get_text();
    let text_color = itext.color.as_color_color();
    let drawn_lines = TextDecorationLine::UNDERLINE
        | TextDecorationLine::OVERLINE
        | TextDecorationLine::LINE_THROUGH;
    let line = text.text_decoration_line;
    line.intersects(drawn_lines).then(|| {
        // `text-decoration-color: currentColor` (the initial value) resolves against
        // the decorating box's own colour, not the descendant run's.
        let color = text
            .text_decoration_color
            .as_absolute()
            .map(ToColorColor::as_color_color)
            .unwrap_or_else(|| GlyphPaint::of(styles).decoration_color(text_color));

        ResolvedDecoration {
            line,
            style: text.text_decoration_style,
            color,
            thickness: text.text_decoration_thickness.clone(),
            underline_offset: itext.text_underline_offset.non_auto(),
            underline_under: itext
                .text_underline_position
                .contains(TextUnderlinePosition::UNDER),
            underline_from_font: itext
                .text_underline_position
                .contains(TextUnderlinePosition::FROM_FONT),
            inset: text.text_decoration_inset.clone(),
        }
    })
}

/// The run-dependent geometry used to position and size a decoration, captured from a
/// single glyph run. Firefox draws a decoration once for the whole decorating box using
/// the box's own font, so we prefer the values from a run whose innermost node *is* the
/// decorating box (its own text), falling back to the first run it covers.
#[derive(Clone)]
struct DecorationRunGeometry {
    /// The line's baseline (shared by every run on the line).
    baseline: f32,
    ascent: f32,
    descent: f32,
    underline_offset: f32,
    underline_size: f32,
    strikethrough_size: f32,
    font: parley::FontData,
    font_size: f32,
    css_font_size: f64,
}

/// A decoration accumulated across the runs of a single line for one decorating box.
///
/// The `text-decoration-*` properties describe the whole box, so we gather the horizontal
/// extent it covers on the line (`min_x`/`max_x`) and the font geometry to draw with, then
/// paint a single line spanning the box rather than one segment per run.
struct LineDecoration {
    node_id: NodeId,
    deco: ResolvedDecoration,
    min_x: f64,
    max_x: f64,
    /// Geometry from a run whose innermost node is the decorating box itself.
    own: Option<DecorationRunGeometry>,
    /// Geometry from the first run the box covers (fallback when it has no own text on
    /// this line, e.g. it only wraps differently-sized descendants).
    first: Option<DecorationRunGeometry>,
}

/// The two times a line's decorations are painted: underlines and overlines go under
/// the glyphs, line-throughs over them (css-text-decor-3 §5).
#[derive(Clone, Copy, PartialEq, Eq)]
enum DecorationPass {
    UnderText,
    OverText,
}

/// Reusable scratch storage for drawing text across all inline formatting contexts in a
/// document. The vectors are cleared between uses without releasing their allocations.
#[derive(Default)]
pub(crate) struct DrawTextContext {
    stack: Vec<DecorationStackEntry>,
    path_scratch: Vec<NodeId>,
    deco_boxes: Vec<LineDecoration>,
    /// Where in `deco_boxes` each node's box still takes runs. Hidden text ends them all:
    /// a box's next visible run then starts a new segment.
    open_boxes: HashMap<NodeId, usize>,
    win_ascent_ratios: WinAscentCache,
    /// What `text-overflow` leaves of each line.
    pub(crate) cuts: LineCuts,
    /// Text is being recorded as a `background-clip: text` mask.
    pub(crate) is_mask: bool,
}

/// Resolve the CSS `text-decoration-thickness` to a device-pixel size.
///
/// - Percentages are resolved against the font size,
/// - `from-font` uses the metrics from Parley,
/// - `auto` uses a thickness of `font-size / 10` (minimum: 1px).
///
/// The result is floored to a whole number of device pixels (minimum 1), matching
/// browsers, which snap decoration thickness to whole pixels.
fn decoration_size(
    thickness: &TextDecorationLength,
    metric_size: f32,
    css_font_size: f64,
    scale: f64,
) -> f32 {
    (match thickness {
        GenericTextDecorationLength::LengthPercentage(lp) => {
            lp.resolve(Length::new(css_font_size as f32)).px() as f64 * scale
        }
        GenericTextDecorationLength::FromFont => metric_size as f64,
        GenericTextDecorationLength::Auto => (css_font_size / 10.0).max(1.0) * scale,
    })
    .floor()
    .max(1.0) as f32
}

/// Draws a single decoration line of the given `text-decoration-style` spanning
/// `[x0, x0 + width]`. `baseline` is the line's baseline and `offset` positions the line
/// relative to it (`y = baseline - offset + size / 2`, growing downward). Geometry is built
/// explicitly (rather than relying on backend dash support) so it renders consistently
/// across renderers.
///
/// `double_dir` points away from the text (`+1` = down, `-1` = up) and is used to place the
/// second line of a `double` decoration.
#[allow(clippy::too_many_arguments)]
fn draw_decoration_line(
    scene: &mut impl PaintScene,
    transform: Affine,
    scale: f64,
    x0: f64,
    width: f64,
    baseline: f32,
    offset: f32,
    size: f32,
    brush: &anyrender::Paint,
    double_dir: f64,
    deco_style: TextDecorationStyle,
    inset_start: f64,
    inset_end: f64,
) {
    // Inset the line from the box's start/end edges (assumes LTR: start is the left edge).
    // Negative insets extend the line past the text.
    let x = x0 + inset_start;
    let w = width - inset_start - inset_end;
    if w <= 0.0 {
        return;
    }
    let y = (baseline - offset + size / 2.0) as f64;
    let size = size as f64;
    let butt_stroke = Stroke::new(size).with_caps(Cap::Butt);

    match deco_style {
        TextDecorationStyle::MozNone => {
            // no line. Equivalent to `text-decoration-line: none`
        }
        // `solid`
        TextDecorationStyle::Solid => {
            let line = kurbo::Line::new((x, y), (x + w, y));
            scene.stroke(&butt_stroke, transform, brush, None, &line);
        }
        // Two lines, each `size` thick, separated by a 1px (CSS) gap. This
        // matches Chrome, where the second line is offset by `thickness + 1px`
        // and sits further from the text (below for underline, above for
        // overline).
        TextDecorationStyle::Double => {
            let one_css_px = scale;
            for cy in [y, y + double_dir * (size + one_css_px)] {
                let line = kurbo::Line::new((x, cy), (x + w, cy));
                scene.stroke(&butt_stroke, transform, brush, None, &line);
            }
        }
        // Round dots (diameter = line thickness) spaced one dot apart.
        TextDecorationStyle::Dotted => {
            let radius = size / 2.0;
            let step = 2.0 * size;
            let mut cx = x + radius;
            while cx <= x + w - radius {
                let dot = Circle::new((cx, y), radius);
                scene.fill(Fill::NonZero, transform, brush, None, &dot);
                cx += step;
            }
        }
        // Dashes as filled rectangles. Dash/gap lengths are relative to the
        // thickness (matching Blink): thinner lines use proportionally longer
        // dashes and gaps so they don't read as dotted or solid.
        TextDecorationStyle::Dashed => {
            let (dash_ratio, gap_ratio) = if size >= 3.0 { (2.0, 1.0) } else { (3.0, 2.0) };
            let dash = size * dash_ratio;
            let nominal_gap = size * gap_ratio;
            // Nudge the gap so a whole number of dashes fits the run evenly.
            let gap = if w > 2.0 * dash {
                select_best_dash_gap(w, dash, nominal_gap)
            } else {
                nominal_gap
            };
            let mut dx = x;
            while dx < x + w {
                let end = (dx + dash).min(x + w);
                let rect = Rect::new(dx, y - size / 2.0, end, y + size / 2.0);
                scene.fill(Fill::NonZero, transform, brush, None, &rect);
                dx += dash + gap;
            }
        }
        // A squiggle built from alternating quadratic Béziers.
        TextDecorationStyle::Wavy => {
            let amplitude = size;
            let half_wave = (2.0 * size).max(1.0);
            let mut path = BezPath::new();
            path.move_to((x, y));
            let mut px = x;
            let mut up = true;
            while px < x + w {
                let nx = (px + half_wave).min(x + w);
                // A quad Bézier reaches half the control-point offset at its
                // midpoint, so use `2 * amplitude` to hit the target peak.
                let ctrl_y = if up {
                    y - 2.0 * amplitude
                } else {
                    y + 2.0 * amplitude
                };
                path.quad_to(((px + nx) / 2.0, ctrl_y), (nx, y));
                px = nx;
                up = !up;
            }
            let stroke = Stroke::new(size).with_caps(Cap::Round);
            scene.stroke(&stroke, transform, brush, None, &path);
        }
    }
}

/// Paint the decorations accumulated for one line, one line per decorating box.
fn flush_line_decorations(
    scene: &mut impl PaintScene,
    transform: Affine,
    scale: f64,
    deco_boxes: &[LineDecoration],
    win_ascent_ratios: &mut WinAscentCache,
    pass: DecorationPass,
) {
    let under_text = pass == DecorationPass::UnderText;
    // Draw innermost boxes first so ancestors' decorations paint on top, matching the
    // per-run drawing order this replaced (`stack.iter().rev()`).
    for acc in deco_boxes.iter().rev() {
        let deco = &acc.deco;
        // Prefer the decorating box's own font; fall back to the first run it covers.
        let Some(geom) = acc.own.as_ref().or(acc.first.as_ref()) else {
            continue;
        };
        let width = acc.max_x - acc.min_x;
        if width <= 0.0 {
            continue;
        }
        let brush = anyrender::Paint::from(deco.color);

        // `text-decoration-inset` shortens (or, when negative, extends) the line from the
        // inline-start/end edges. Percentages resolve against the decoration line length
        // (the box's total advance on this line); `auto` is no inset.
        let (inset_start, inset_end) = match &deco.inset {
            GenericTextDecorationInset::LengthPercentage { start, end } => {
                // The extent is in device pixels; convert to CSS pixels so the resolved
                // result can be scaled back.
                let line_length = Length::new((width / scale) as f32);
                (
                    start.resolve(line_length).px() as f64 * scale,
                    end.resolve(line_length).px() as f64 * scale,
                )
            }
            GenericTextDecorationInset::Auto => (0.0, 0.0),
        };

        if under_text && deco.line.contains(TextDecorationLine::UNDERLINE) {
            let size = decoration_size(
                &deco.thickness,
                geom.underline_size,
                geom.css_font_size,
                scale,
            );

            // `text-underline-offset` moves the underline away from the text. `auto` leaves
            // a gap of half the thickness under the baseline, as Blink does; otherwise it
            // resolves against the font size (percentages relative to 1em).
            let extra_underline_offset = deco
                .underline_offset
                .as_ref()
                .map(|lp| lp.resolve(Length::new(geom.css_font_size as f32)).px() as f64 * scale)
                .unwrap_or(0.0);

            // `text-underline-position: under` places the underline below the glyph box
            // (below descenders) rather than at the font's suggested position near the
            // alphabetic baseline. We anchor the top of the line at the descent so it clears
            // descending glyphs like "gqy".
            let base_offset = if deco.underline_under {
                -geom.descent
            } else if deco.underline_from_font {
                geom.underline_offset
            } else if deco.underline_offset.is_none() {
                -(size / 2.0).ceil().max(1.0)
            } else {
                0.0
            };
            // On a whole pixel, or a thin line smears over two
            let top = (geom.baseline - base_offset + extra_underline_offset as f32).round();
            let offset = geom.baseline - top;

            // A `double` underline extends downward, away from the text.
            draw_decoration_line(
                scene,
                transform,
                scale,
                acc.min_x,
                width,
                geom.baseline,
                offset,
                size,
                &brush,
                1.0,
                deco.style,
                inset_start,
                inset_end,
            );
        }
        if under_text && deco.line.contains(TextDecorationLine::OVERLINE) {
            // Fonts don't provide a dedicated overline metric, so reuse the underline
            // thickness. The line sits at the top of the "em box": its lower edge rests on
            // the ascent so it clears the glyphs, and it extends upward from there.
            //
            // Browsers use the OS/2 `usWinAscent` for this edge, which is taller than the
            // hhea-based ascent Parley reports; using the smaller value would draw the
            // overline too low. Fall back to Parley's ascent for fonts without a usable
            // OS/2 table.
            let size = decoration_size(
                &deco.thickness,
                geom.underline_size,
                geom.css_font_size,
                scale,
            );
            let ascent =
                win_ascent(win_ascent_ratios, &geom.font, geom.font_size).unwrap_or(geom.ascent);
            let offset = ascent + size;

            // A `double` overline extends upward, away from the text.
            draw_decoration_line(
                scene,
                transform,
                scale,
                acc.min_x,
                width,
                geom.baseline,
                offset,
                size,
                &brush,
                -1.0,
                deco.style,
                inset_start,
                inset_end,
            );
        }
        if !under_text && deco.line.contains(TextDecorationLine::LINE_THROUGH) {
            let size = decoration_size(
                &deco.thickness,
                geom.strikethrough_size,
                geom.css_font_size,
                scale,
            );

            // Centre the line-through a third of the ascent above the baseline, matching
            // Chrome (which places it `2/3 * ascent` below the text-top). Parley's
            // `strikethrough_offset` (the font's `yStrikeoutPosition`) sits lower and would
            // draw the line too close to the baseline.
            let ascent =
                win_ascent(win_ascent_ratios, &geom.font, geom.font_size).unwrap_or(geom.ascent);
            let offset = ascent / 3.0 + size / 2.0;

            draw_decoration_line(
                scene,
                transform,
                scale,
                acc.min_x,
                width,
                geom.baseline,
                offset,
                size,
                &brush,
                1.0,
                deco.style,
                inset_start,
                inset_end,
            );
        }
    }
}

/// How far a synthesized bold grows each glyph outline, per side, at `font_size` CSS px.
/// Skia's fake bold (which Chromium uses): the outline is stroked by `font_size` times a
/// ratio interpolated from 1/24 at 9px to 1/32 at 36px, clamped outside that range.
fn synthetic_bold_outset(font_size: f64) -> f64 {
    const KEYS: (f64, f64) = (9.0, 36.0);
    const RATIOS: (f64, f64) = (1.0 / 24.0, 1.0 / 32.0);
    let t = ((font_size - KEYS.0) / (KEYS.1 - KEYS.0)).clamp(0.0, 1.0);
    let ratio = RATIOS.0 + (RATIOS.1 - RATIOS.0) * t;
    font_size * ratio / 2.0
}

/// The outline growth every glyph gets on platforms that thicken text (`font-embolden`), for
/// a `font_size` in device pixels.
pub(crate) fn platform_embolden(font_size: f32, scale: f64) -> kurbo::Vec2 {
    if FONT_EMBOLDEN_ENABLED {
        let fs = font_size as f64 / scale;
        kurbo::Vec2::new((0.015125 * fs).min(0.3), (0.0121 * fs).min(0.3))
    } else {
        kurbo::Vec2::default()
    }
}

/// `first_line` is the inline root's `::first-line` style: on line 1 it gives the colour of
/// runs that inherit the root's, and its decoration spans the line.
// The paint state is threaded through as plain arguments, as the callers hold it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn stroke_text(
    scene: &mut impl PaintScene,
    lines: &[LineText<'_>],
    doc: &BaseDocument,
    line_transform: LineTransform<'_>,
    scale: f64,
    inline_root_id: NodeId,
    first_line: Option<&ComputedValues>,
    context: &mut DrawTextContext,
    vertical_flow: Option<LayoutFlow>,
) {
    let first_line_color =
        first_line.map(|style| style.get_inherited_text().color.as_color_color());
    let first_line_decoration = first_line.and_then(resolve_decoration);

    let DrawTextContext {
        stack,
        path_scratch,
        deco_boxes,
        open_boxes,
        win_ascent_ratios,
        cuts,
        is_mask,
    } = context;
    stack.clear();
    path_scratch.clear();
    deco_boxes.clear();

    // Persistent stack mirroring the ancestor path (inline root -> current run's
    // node) as we walk the runs. The `text-decoration-*` properties are *not*
    // inherited; instead a decoration set on an ancestor is propagated to the
    // descendant text it wraps. Rather than re-resolving styles for the whole
    // ancestor chain on every run, we cache each node's resolved values here and,
    // for each run, only resolve styles for the nodes newly descended into (popping
    // as we ascend). `path_scratch` is a reusable buffer for the run's node path.
    for text_line in lines {
        let (line_index, line) = (text_line.index, &text_line.line);
        let transform = line_transform(line);
        let cut = cuts.get(line_index);
        // Decorations accumulated for this line, keyed by decorating box, so each box is
        // painted once (spanning all its runs) using its own font — matching Firefox, which
        // draws one decoration per box rather than one stepped segment per differently-sized
        // run. Clearing preserves the allocation for the next line and inline context.
        deco_boxes.clear();
        if !open_boxes.is_empty() {
            open_boxes.clear();
        }
        let is_first_line = line_index == 0;
        // The fictional `::first-line` box wraps all of line 1, inside the inline root.
        let mut first_line_box =
            first_line_decoration
                .clone()
                .filter(|_| is_first_line)
                .map(|deco| LineDecoration {
                    node_id: inline_root_id,
                    deco,
                    min_x: f64::INFINITY,
                    max_x: f64::NEG_INFINITY,
                    own: None,
                    first: None,
                });

        // All the line's decorations are measured before any glyph draws over them
        for pass in [DecorationPass::UnderText, DecorationPass::OverText] {
            for text_run in &text_line.runs {
                let glyph_run = &text_run.glyph_run;
                if !cut.overlaps(glyph_run.offset(), glyph_run.offset() + glyph_run.advance()) {
                    continue;
                }
                let run = glyph_run.run();
                let font = run.font();
                let font_size = run.font_size();
                let metrics = run.metrics();
                let style = glyph_run.style();
                let synthesis = run.synthesis();

                let css_font_size = font_size as f64 / scale;

                // Reconcile the stack with this run's ancestor path. Build the path
                // (inline root -> run node), keep the shared prefix already on the stack,
                // pop the rest, and resolve styles only for the newly-descended nodes.
                path_scratch.clear();
                let mut walk_id = Some(style.brush.id);
                while let Some(node_id) = walk_id {
                    path_scratch.push(node_id);
                    if node_id == inline_root_id {
                        break;
                    }
                    walk_id = doc.get_node(node_id).and_then(|node| node.parent);
                }
                path_scratch.reverse();

                let shared = stack
                    .iter()
                    .zip(path_scratch.iter())
                    .take_while(|(entry, node_id)| entry.node_id == **node_id)
                    .count();
                stack.truncate(shared);
                for &node_id in &path_scratch[shared..] {
                    stack.push(resolve_decoration_entry(doc, node_id));
                }

                if stack.last().is_some_and(|entry| !entry.is_visible) {
                    if !open_boxes.is_empty() {
                        open_boxes.clear();
                    }
                    continue;
                }

                if pass == DecorationPass::OverText {
                    // The glyph colour comes from the run's own node (the stack top): `color`
                    // inherits, so the innermost inline element already carries the right value.
                    let run_node = stack.last();
                    let mut text_color = run_node.map(|e| e.text_color).unwrap_or(Color::BLACK);
                    // A run that inherits the root's colour inherits the first line's on line 1.
                    if let Some(color) = first_line_color.filter(|_| is_first_line)
                        && stack
                            .first()
                            .is_some_and(|root| root.text_color == text_color)
                    {
                        text_color = color;
                    }
                    let paint = run_node.map(|e| e.paint).unwrap_or_default();
                    let ink = if *is_mask {
                        paint.mask_ink(scale)
                    } else {
                        paint.ink(text_color, scale)
                    };
                    let may_synthesize_weight = run_node.is_none_or(|e| e.may_synthesize_weight);
                    let may_synthesize_style = run_node.is_none_or(|e| e.may_synthesize_style);

                    let glyph_xform = synthesis
                        .skew()
                        .filter(|_| may_synthesize_style)
                        .map(|angle| Affine::skew(angle.to_radians().tan() as f64, 0.0));

                    let mut embolden = platform_embolden(font_size, scale);
                    if synthesis.embolden() && may_synthesize_weight {
                        let outset = synthetic_bold_outset(font_size as f64 / scale) * scale;
                        embolden += kurbo::Vec2::new(outset, outset);
                    }

                    let upright_centres = vertical_flow.and_then(|flow| {
                        let orientation = doc
                            .get_node(style.brush.id)
                            .and_then(|node| node.primary_styles())
                            .map(|styles| styles.clone_text_orientation())?;
                        let centres = crate::vertical_text::upright_cell_centres(
                            glyph_run,
                            &text_run.cells,
                            flow,
                            orientation,
                        );
                        centres.iter().any(Option::is_some).then_some(centres)
                    });
                    let palette_font = doc
                        .get_node(style.brush.id)
                        .and_then(|node| node.primary_styles())
                        .and_then(|styles| crate::font_palette::resolve(doc, &styles, font))
                        .map(|palette| crate::font_palette::font_with_palette(font, palette));
                    let glyph_font = palette_font.as_ref().unwrap_or(font);
                    let to_glyph = |glyph: parley::Glyph| anyrender::Glyph {
                        id: glyph.id as _,
                        x: glyph.x,
                        y: glyph.y,
                    };
                    match &upright_centres {
                        None => ink.draw_glyphs(
                            scene,
                            glyph_font,
                            font_size,
                            run.normalized_coords(),
                            embolden,
                            transform,
                            glyph_xform,
                            glyph_run
                                .positioned_glyphs()
                                .filter(|glyph| cut.keeps(glyph.x, glyph.advance))
                                .map(to_glyph),
                        ),
                        // Sideways glyphs draw as one run; each upright glyph turns about its cell.
                        Some(centres) => {
                            let mut draw = |transform: Affine, glyphs: &[anyrender::Glyph]| {
                                ink.draw_glyphs(
                                    scene,
                                    glyph_font,
                                    font_size,
                                    run.normalized_coords(),
                                    embolden,
                                    transform,
                                    glyph_xform,
                                    glyphs.iter().copied(),
                                );
                            };
                            let glyphs = glyph_run
                                .positioned_glyphs()
                                .zip(centres)
                                .filter(|(glyph, _)| cut.keeps(glyph.x, glyph.advance));
                            let sideways: SmallVec<[anyrender::Glyph; 64]> = glyphs
                                .clone()
                                .filter(|(_, centre)| centre.is_none())
                                .map(|(glyph, _)| to_glyph(glyph))
                                .collect();
                            draw(transform, &sideways);
                            for (glyph, centre) in glyphs {
                                if let Some(centre) = centre {
                                    draw(
                                        crate::vertical_text::upright_glyph_transform(
                                            transform, *centre,
                                        ),
                                        &[to_glyph(glyph)],
                                    );
                                }
                            }
                        }
                    }
                    continue;
                }

                // Accumulate this run's contribution to each decorating box on its ancestor
                // path. The decoration is drawn once per box after the whole line has been
                // walked (see `flush_line_decorations`), so mixed font sizes within a box
                // produce a single straight line rather than one stepped segment per run.
                let geometry = DecorationRunGeometry {
                    baseline: glyph_run.baseline(),
                    ascent: metrics.ascent,
                    descent: metrics.descent,
                    underline_offset: metrics.underline_offset,
                    underline_size: metrics.underline_size,
                    strikethrough_size: metrics.strikethrough_size,
                    font: font.clone(),
                    font_size,
                    css_font_size,
                };
                let run_node_id = style.brush.id;
                let run_x0 = glyph_run.offset();
                let run_x1 = f64::from((run_x0 + glyph_run.advance()).min(cut.right));
                let run_x0 = f64::from(run_x0.max(cut.left));

                for entry in stack.iter() {
                    if entry.decoration.is_none() {
                        continue;
                    }
                    let idx = *open_boxes.entry(entry.node_id).or_insert_with(|| {
                        deco_boxes.push(LineDecoration {
                            node_id: entry.node_id,
                            deco: entry.decoration.clone().unwrap(),
                            min_x: f64::INFINITY,
                            max_x: f64::NEG_INFINITY,
                            own: None,
                            first: None,
                        });
                        deco_boxes.len() - 1
                    });
                    let acc = &mut deco_boxes[idx];
                    acc.min_x = acc.min_x.min(run_x0);
                    acc.max_x = acc.max_x.max(run_x1);
                    if acc.first.is_none() {
                        acc.first = Some(geometry.clone());
                    }
                    // A run whose innermost node is the box itself is the box's own text, so
                    // its font is the one Firefox positions and sizes the decoration with.
                    if entry.node_id == run_node_id {
                        acc.own = Some(geometry.clone());
                    }
                }
                if let Some(acc) = &mut first_line_box {
                    acc.min_x = acc.min_x.min(run_x0);
                    acc.max_x = acc.max_x.max(run_x1);
                    if acc.first.is_none() {
                        acc.first = Some(geometry.clone());
                    }
                    if run_node_id == inline_root_id {
                        acc.own = Some(geometry);
                    }
                }
            }

            if pass == DecorationPass::UnderText
                && let Some(acc) = first_line_box.take()
            {
                // Just inside the inline root's own decoration, which is the first box when set.
                let index = usize::from(
                    deco_boxes
                        .first()
                        .is_some_and(|d| d.node_id == inline_root_id),
                );
                deco_boxes.insert(index, acc);
            }
            flush_line_decorations(scene, transform, scale, deco_boxes, win_ascent_ratios, pass);
        }
    }
}

/// Draw selection highlight rectangles for the given byte range in a layout.
/// Uses Parley's Selection type for accurate geometry calculation.
pub(crate) fn draw_text_selection(
    scene: &mut impl PaintScene,
    layout: &Layout<TextBrush>,
    line_transform: LineTransform<'_>,
    selection_start: usize,
    selection_end: usize,
) {
    let anchor = Cursor::from_byte_index(layout, selection_start, Affinity::Downstream);
    let focus = Cursor::from_byte_index(layout, selection_end, Affinity::Downstream);
    let selection = Selection::new(anchor, focus);

    selection.geometry_with(layout, |rect, line_idx| {
        let Some(line) = layout.get(line_idx) else {
            return;
        };
        let rect = kurbo::Rect::new(rect.x0, rect.y0, rect.x1, rect.y1);
        scene.fill(
            Fill::NonZero,
            line_transform(&line),
            SELECTION_COLOR,
            None,
            &rect,
        );
    });
}
