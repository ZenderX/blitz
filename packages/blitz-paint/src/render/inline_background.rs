//! What inline elements (`<span>`) paint around their text: background, border, radius,
//! shadows and outline on each of their fragments, and the `opacity`, `filter` and
//! `mix-blend-mode` groups holding their content.
//!
//! A decoration paints as `box-decoration-break: slice` asks: into one box as long as all the
//! fragments laid end to end, of which each line shows its own piece.

use std::cell::OnceCell;
use std::collections::HashMap;
use std::sync::Arc;

use anyrender::{PaintScene, Scene};
use blitz_dom::NodeId;
use blitz_dom::inline_box::{InlineElement, InlineFragment, inline_elements};
use blitz_dom::node::TextLayout;
use kurbo::{Affine, Rect, Vec2};
use parley::{Line, PositionedLayoutItem};
use peniko::Fill;
use style::computed_values::mix_blend_mode::T as MixBlendMode;
use style::properties::ComputedValues;
use style::properties::generated::longhands::{
    background_clip::single_value::computed_value::T as StyloBackgroundClip,
    visibility::computed_value::T as StyloVisibility,
};
use style::values::computed::{CSSPixelLength, OutlineStyle};
use style::values::generics::image::GenericImage;
use style::values::specified::BorderStyle;
use taffy::Layout;

use super::ElementCx;
use super::text_clip::TextClip;
use crate::color::{Color, ToColorColor as _};
use crate::filters::convert_filters;
use crate::layers::blend_mode;
use crate::text::{LineText, LineTransform, split_lines};
use crate::text_overflow::LineCuts;
use crate::text_shadow::recolour;

/// How far past the ends of a sliced box its shadows may show, in device px.
const SLICE_REACH: f64 = 4096.0;

/// The inline formatting context whose inline boxes are painted.
pub(super) struct InlineText<'a> {
    pub(super) layout: &'a TextLayout,
    /// From a line's coordinates to the inline root's border box.
    pub(super) local: LineTransform<'a>,
    pub(super) first_line: Option<&'a ComputedValues>,
    pub(super) cuts: Option<&'a LineCuts>,
    pub(super) vertical_flow: Option<blitz_dom::node::LayoutFlow>,
    /// Built at the first `background-clip: text` fragment.
    pub(super) mask_lines: OnceCell<Vec<MaskLine<'a>>>,
}

/// One line's text, and where in it each node's runs and marks are: a fragment's mask
/// takes its own, as a walk of the line per fragment is quadratic.
pub(super) struct MaskLine<'a> {
    text: LineText<'a>,
    runs_of: HashMap<NodeId, Vec<usize>>,
    marks_of: HashMap<NodeId, Vec<usize>>,
}

impl<'a> MaskLine<'a> {
    fn of(text: LineText<'a>) -> Self {
        let mut runs_of: HashMap<NodeId, Vec<usize>> = HashMap::new();
        for (index, run) in text.runs.iter().enumerate() {
            runs_of.entry(run.node_id()).or_default().push(index);
        }
        let mut marks_of: HashMap<NodeId, Vec<usize>> = HashMap::new();
        for (index, mark) in text.marks.iter().enumerate() {
            marks_of.entry(mark.node_id).or_default().push(index);
        }
        Self {
            text,
            runs_of,
            marks_of,
        }
    }

    /// The line's text held by `nodes`, in line order.
    fn only(&self, nodes: &[NodeId]) -> LineText<'a> {
        let picked = |of: &HashMap<NodeId, Vec<usize>>| {
            let mut indexes: Vec<usize> = nodes
                .iter()
                .filter_map(|node| of.get(node))
                .flatten()
                .copied()
                .collect();
            indexes.sort_unstable();
            indexes.dedup();
            indexes
        };
        let runs = picked(&self.runs_of);
        let is_last = runs
            .last()
            .is_some_and(|&run| run + 1 == self.text.runs.len());
        LineText {
            index: self.text.index,
            line: self.text.line,
            hyphen: self.text.hyphen.filter(|_| is_last),
            marks: picked(&self.marks_of)
                .into_iter()
                .map(|index| self.text.marks[index].clone())
                .collect(),
            runs: runs
                .into_iter()
                .map(|index| self.text.runs[index].clone())
                .collect(),
        }
    }
}

/// What one inline element paints besides its text.
#[derive(Default)]
pub(super) struct Decoration {
    color: Option<Color>,
    /// Anything a fill per fragment cannot paint.
    is_sliced: bool,
    has_outline: bool,
    is_group: bool,
}

/// What one pass over the inline root draws: the content of one group, or of none. Listed
/// ahead, as a search per group is quadratic in the spans of a paragraph.
#[derive(Default)]
struct PassContent {
    /// Indexes into [`InlineBoxes::elements`].
    elements: Vec<usize>,
    /// The groups directly inside it.
    groups: Vec<usize>,
}

/// The inline elements of one inline root which paint something.
#[derive(Default)]
pub(super) struct InlineBoxes {
    elements: Vec<InlineElement<Decoration>>,
    /// The element of each group: an inline element whose content is composited as one.
    groups: Vec<usize>,
    group_of_element: HashMap<NodeId, usize>,
    /// The inline root's own content, then each group's.
    passes: Vec<PassContent>,
}

/// Where `pass` is among the passes: the inline root's own content, then each group's.
pub(super) fn pass_index(pass: Option<usize>) -> usize {
    pass.map_or(0, |group| group + 1)
}

impl InlineBoxes {
    pub(super) fn groups_in(&self, pass: Option<usize>) -> &[usize] {
        self.pass(pass).map_or(&[], |pass| &pass.groups)
    }

    fn pass(&self, pass: Option<usize>) -> Option<&PassContent> {
        self.passes.get(pass_index(pass))
    }

    /// The atomic inlines which `group` paints itself.
    pub(super) fn atomics_in(&self, group: usize) -> impl Iterator<Item = NodeId> + '_ {
        let element = &self.elements[self.groups[group]];
        element
            .fragments
            .iter()
            .flat_map(|fragment| fragment.boxes.iter().copied())
    }

    /// The atomic inlines inside some group, each with its innermost one.
    pub(super) fn grouped_atomics(&self) -> Vec<(NodeId, usize)> {
        let mut innermost: HashMap<NodeId, usize> = HashMap::new();
        // A group comes before the groups inside it
        for group in 0..self.groups.len() {
            for node in self.atomics_in(group) {
                innermost.insert(node, group);
            }
        }
        innermost.into_iter().collect()
    }

    fn elements_in(&self, pass: Option<usize>) -> impl Iterator<Item = &InlineElement<Decoration>> {
        self.pass(pass)
            .into_iter()
            .flat_map(|pass| pass.elements.iter().map(|&index| &self.elements[index]))
    }

    /// The innermost group of `node_id` or of an ancestor below `root`.
    fn group_holding(
        &self,
        dom: &blitz_dom::BaseDocument,
        root: NodeId,
        node_id: NodeId,
    ) -> Option<usize> {
        let mut next = Some(node_id);
        while let Some(id) = next.filter(|&id| id != root) {
            if let Some(&group) = self.group_of_element.get(&id) {
                return Some(group);
            }
            next = dom.get_node(id).and_then(|node| node.parent);
        }
        None
    }
}

impl ElementCx<'_, '_> {
    /// The inline boxes of this inline root which paint something.
    ///
    /// The inline root's own background is painted separately (as a normal block box), so
    /// the walk up from each run stops at it.
    pub(super) fn inline_boxes(&self, text: &InlineText) -> InlineBoxes {
        let dom = self.context.dom;
        let root = self.node.id;
        let layout = self.node.final_layout();
        let base = layout.size.width
            - layout.padding.left
            - layout.padding.right
            - layout.border.left
            - layout.border.right;
        let mut boxes = InlineBoxes {
            elements: inline_elements(dom.tree(), root, text.layout, base, |_, styles| {
                decoration_of(styles)
            }),
            ..InlineBoxes::default()
        };
        boxes.passes.push(PassContent::default());
        for (index, element) in boxes.elements.iter().enumerate() {
            // Elements come outer first, so the groups around this one are known
            let parent = boxes.group_holding(dom, root, element.node_id);
            let own = element.data.is_group.then(|| {
                let group = boxes.groups.len();
                boxes.group_of_element.insert(element.node_id, group);
                boxes.groups.push(index);
                boxes.passes.push(PassContent::default());
                boxes.passes[pass_index(parent)].groups.push(group);
                group
            });
            boxes.passes[pass_index(own.or(parent))]
                .elements
                .push(index);
        }
        boxes
    }

    /// The text each pass over `boxes` draws.
    pub(super) fn pass_lines<'a>(
        &self,
        text: &InlineText<'a>,
        boxes: &InlineBoxes,
    ) -> Vec<Vec<LineText<'a>>> {
        let mut pass_of_node: HashMap<NodeId, usize> = HashMap::new();
        split_lines(
            &text.layout.layout,
            Some(text.layout),
            text.vertical_flow.is_some(),
            boxes.passes.len().max(1),
            |id| {
                if boxes.groups.is_empty() {
                    return 0;
                }
                *pass_of_node.entry(id).or_insert_with(|| {
                    pass_index(boxes.group_holding(self.context.dom, self.node.id, id))
                })
            },
        )
    }

    /// Paint the shadows, backgrounds and borders of the inline boxes of `pass`, outer
    /// under inner. The `::first-line` background covers the runs of line 1, under those of
    /// the inline boxes on it.
    pub(super) fn draw_inline_backgrounds(
        &self,
        scene: &mut impl PaintScene,
        text: &InlineText,
        boxes: &InlineBoxes,
        pass: Option<usize>,
    ) {
        if pass.is_none()
            && let Some(first_line) = text.first_line
            && let Some(line) = text.layout.layout.lines().next()
        {
            self.draw_first_line_background(
                scene,
                &line,
                first_line,
                self.transform * (text.local)(&line),
            );
        }

        for element in boxes.elements_in(pass) {
            if element.data.is_sliced {
                self.draw_sliced_box(scene, text, element);
                continue;
            }
            let Some(color) = element.data.color else {
                continue;
            };
            for fragment in &element.fragments {
                let Some(line) = text.layout.layout.get(fragment.line) else {
                    continue;
                };
                let (y0, y1) = element.block_extent(text.layout, fragment);
                let (x0, x1) = fragment.inline_extent();
                let rect = Rect::new(x0.into(), y0, x1.into(), y1);
                let transform = self.transform * (text.local)(&line);
                scene.fill(Fill::NonZero, transform, color, None, &rect);
            }
        }
    }

    /// Paint the outlines of the inline boxes of `pass`, over their content.
    pub(super) fn draw_inline_outlines(
        &self,
        scene: &mut impl PaintScene,
        text: &InlineText,
        boxes: &InlineBoxes,
        pass: Option<usize>,
    ) {
        for element in boxes.elements_in(pass) {
            if !element.data.has_outline {
                continue;
            }
            let Some(node) = self.context.dom.get_node(element.node_id) else {
                continue;
            };
            // A fragment's outline is whole: it is not sliced
            for fragment in &element.fragments {
                let Some(line) = text.layout.layout.get(fragment.line) else {
                    continue;
                };
                let local = (text.local)(&line);
                let rect = self.fragment_rect(text, element, fragment, local);
                let place = local * Affine::translate(rect.origin().to_vec2());
                let layout = self.fragment_layout(element, rect.width(), rect.height());
                let cx = self
                    .context
                    .element_cx(node, layout, self.transform * place, None);
                cx.draw_outline(scene);
            }
        }
    }

    /// Open the layers of `group`, for the caller to draw its content into. Returns which
    /// of them were opened, for [`Self::pop_inline_group`]; `None` when nothing shows.
    pub(super) fn push_inline_group(
        &self,
        scene: &mut impl PaintScene,
        text: &InlineText,
        boxes: &InlineBoxes,
        group: usize,
    ) -> Option<[bool; 2]> {
        let element = &boxes.elements[boxes.groups[group]];
        let styles = self
            .context
            .dom
            .get_node(element.node_id)?
            .primary_styles()?;
        let effects = styles.get_effects();
        if effects.opacity == 0.0 {
            return None;
        }

        // The border boxes of its fragments, and the atomic inlines in them
        let mut bounds: Option<Rect> = None;
        let mut line_height: f64 = 0.0;
        for fragment in &element.fragments {
            let Some(line) = text.layout.layout.get(fragment.line) else {
                continue;
            };
            let rect = self.fragment_rect(text, element, fragment, (text.local)(&line));
            let rect = (text.local)(&line).transform_rect_bbox(rect);
            line_height = line_height.max(f64::from(line.metrics().line_height));
            bounds = Some(bounds.map_or(rect, |bounds| bounds.union(rect)));
        }
        let mut bounds = bounds?;
        for node in boxes
            .atomics_in(group)
            .filter_map(|id| self.context.dom.get_node(id))
        {
            let layout = node.final_layout();
            let origin = Vec2::new(layout.location.x.into(), layout.location.y.into());
            let size = Vec2::new(layout.size.width.into(), layout.size.height.into());
            let rect = Rect::from_points(
                (origin * self.scale).to_point(),
                ((origin + size) * self.scale).to_point(),
            );
            bounds = bounds.union(rect);
        }

        let current_color = styles.get_inherited_text().color;
        let filter = convert_filters(
            &effects.filter.0,
            self.context.dom,
            bounds,
            self.scale,
            &current_color,
        );
        // Room for what reaches past the boxes: glyph overhangs, shadows and outlines
        let shadows = effects.box_shadow.0.iter().map(|shadow| {
            let base = &shadow.base;
            f64::from(
                base.horizontal.px().abs()
                    + base.vertical.px().abs()
                    + 2.0 * base.blur.px()
                    + shadow.spread.px().abs(),
            ) * self.scale
        });
        let reach = shadows.fold(crate::text_shadow::extent(&styles, self.scale), f64::max);
        let mut clip = bounds.inflate(reach + line_height, reach + line_height);
        if let Some(filter) = &filter {
            clip.x0 += filter.reach.x0;
            clip.y0 += filter.reach.y0;
            clip.x1 += filter.reach.x1;
            clip.y1 += filter.reach.y1;
            if let Some(region) = filter.region {
                clip = region;
            }
        }

        let layers = &self.context.layer_manager;
        let blended = effects.mix_blend_mode != MixBlendMode::Normal
            && layers.maybe_push_blend_layer(
                scene,
                blend_mode(effects.mix_blend_mode),
                1.0,
                self.transform,
                &clip,
            );
        let filtered = layers.maybe_push_layer(
            scene,
            effects.opacity < 1.0 || filter.is_some(),
            effects.opacity,
            self.transform,
            &clip,
            filter.map(|filter| Arc::new(filter.filter)),
            None,
        );
        Some([filtered, blended])
    }

    pub(super) fn pop_inline_group(&self, scene: &mut impl PaintScene, pushed: [bool; 2]) {
        for layer in pushed {
            self.context.layer_manager.maybe_pop_layer(scene, layer);
        }
    }

    /// The border box of `fragment` in its line's coordinates, without what hangs off the
    /// line, on whole device pixels.
    fn fragment_rect(
        &self,
        text: &InlineText,
        element: &InlineElement<Decoration>,
        fragment: &InlineFragment,
        local: Affine,
    ) -> Rect {
        let (y0, y1) = element.block_extent(text.layout, fragment);
        let (x0, x1) = fragment.inline_extent();
        let rect = Rect::new(x0.into(), y0, x1.into(), y1);
        snapped(rect, self.transform * local)
    }

    /// The layout of a box of `element`, `width` by `height` device px.
    fn fragment_layout(
        &self,
        element: &InlineElement<Decoration>,
        width: f64,
        height: f64,
    ) -> Layout {
        let mut layout = Layout::new();
        layout.size.width = (width / self.scale) as f32;
        layout.size.height = (height / self.scale) as f32;
        layout.border = element.sides.border;
        layout.padding = element.sides.padding;
        layout
    }

    fn draw_sliced_box(
        &self,
        scene: &mut impl PaintScene,
        text: &InlineText,
        element: &InlineElement<Decoration>,
    ) {
        let Some(node) = self.context.dom.get_node(element.node_id) else {
            return;
        };
        let Some(styles) = node.primary_styles() else {
            return;
        };
        let is_clipped_to_text = styles
            .get_background()
            .background_clip
            .0
            .contains(&StyloBackgroundClip::Text);
        drop(styles);

        // Each fragment with where its line is and the rectangle it covers on it
        let pieces: Vec<(&InlineFragment, Affine, Rect)> = element
            .fragments
            .iter()
            .filter_map(|fragment| {
                let line = text.layout.layout.get(fragment.line)?;
                let local = (text.local)(&line);
                let rect = self.fragment_rect(text, element, fragment, local);
                (rect.width() > 0.0).then_some((fragment, local, rect))
            })
            .collect();

        let total: f64 = pieces.iter().map(|(_, _, rect)| rect.width()).sum();
        let is_sliced = pieces.len() > 1;
        let mut before = 0.0;
        for (fragment, local, rect) in pieces {
            // A right-to-left box starts at the right end of the unsliced one
            let offset = if element.sides.is_rtl {
                total - before - rect.width()
            } else {
                before
            };
            before += rect.width();
            // The coordinates of the unsliced box, as this line places its piece of it
            let slice = local * Affine::translate((rect.x0 - offset, rect.y0));
            let layout = self.fragment_layout(element, total, rect.height());
            let cx = self
                .context
                .element_cx(node, layout, self.transform * slice, None);
            let mut text_clip = TextClip::default();
            if is_clipped_to_text {
                let mut mask = Scene::new();
                if super::is_drawable(slice) {
                    mask.append_scene(self.record_fragment_mask(text, fragment), slice.inverse());
                }
                text_clip = TextClip::with_text(mask);
            }
            // Only the two ends of the box keep what reaches past them
            if is_sliced {
                let end = offset + rect.width();
                let x0 = if offset < 0.5 {
                    offset - SLICE_REACH
                } else {
                    offset
                };
                let x1 = if end > total - 0.5 {
                    end + SLICE_REACH
                } else {
                    end
                };
                let shown = Rect::new(x0, -SLICE_REACH, x1, rect.height() + SLICE_REACH);
                scene.push_clip_layer(cx.transform, &shown);
            }
            cx.draw_outset_box_shadow(scene);
            cx.draw_background_clipped(scene, text_clip);
            cx.draw_inset_box_shadow(scene);
            cx.draw_border(scene);
            if is_sliced {
                scene.pop_layer();
            }
        }
    }

    /// The coverage of one fragment's text, in opaque black, in the inline root's border box.
    fn record_fragment_mask(&self, text: &InlineText, fragment: &InlineFragment) -> Scene {
        let mut mask = Scene::new();
        if !self.context.take_mask_visits(fragment.nodes.len() + 1) {
            return mask;
        }
        let dom = self.context.dom;
        self.context.draw_text_context.borrow_mut().is_mask = true;
        // Before the line's cuts are set: a box's own inline layout clears them
        for &id in &fragment.boxes {
            if let Some(node) = dom.get_node(id) {
                let location = node.final_layout().location;
                let origin = Vec2::new(location.x.into(), location.y.into()) * self.scale;
                self.context.record_subtree_text(&mut mask, id, origin);
            }
        }
        let mask_lines = text.mask_lines.get_or_init(|| {
            split_lines(
                &text.layout.layout,
                Some(text.layout),
                text.vertical_flow.is_some(),
                1,
                |_| 0,
            )
            .remove(0)
            .into_iter()
            .map(MaskLine::of)
            .collect()
        });
        // A line without text has no entry
        if let Ok(at) = mask_lines.binary_search_by_key(&fragment.line, |line| line.text.index) {
            let lines = [mask_lines[at].only(&fragment.nodes)];
            let context = &mut *self.context.draw_text_context.borrow_mut();
            if let Some(cuts) = text.cuts {
                context.cuts = cuts.only(fragment.line);
            }
            crate::text::stroke_text(
                &mut mask,
                &lines,
                dom,
                text.local,
                self.scale,
                self.node.id,
                text.first_line.filter(|_| fragment.line == 0),
                context,
                text.vertical_flow,
            );
            let cuts = text.cuts.cloned().unwrap_or_default();
            crate::text_marks::draw_line_hyphens(
                &mut mask, &lines, dom, text.local, self.scale, &cuts,
            );
            crate::text_marks::draw_emphasis_marks(
                &mut mask, &lines, dom, text.local, self.scale, &cuts,
            );
            context.cuts.clear();
        }
        self.context.draw_text_context.borrow_mut().is_mask = false;
        recolour(&mut mask, Color::BLACK);
        mask
    }

    /// Fill the `::first-line` background over `line`'s glyph runs, from the first run's
    /// start to the last run's end and over the tallest run's ascent and descent.
    fn draw_first_line_background(
        &self,
        scene: &mut impl PaintScene,
        line: &Line<'_, blitz_dom::node::TextBrush>,
        first_line: &ComputedValues,
        transform: Affine,
    ) {
        let bg_color = first_line
            .get_background()
            .background_color
            .resolve_to_absolute(&first_line.clone_color())
            .as_srgb_color();
        if bg_color == Color::TRANSPARENT {
            return;
        }
        let extent = line
            .items()
            .filter_map(|item| match item {
                PositionedLayoutItem::GlyphRun(glyph_run) => {
                    let metrics = glyph_run.run().metrics();
                    let x = glyph_run.offset() as f64;
                    let baseline = glyph_run.baseline() as f64;
                    Some(Rect::new(
                        x,
                        baseline - metrics.ascent as f64,
                        x + glyph_run.advance() as f64,
                        baseline + metrics.descent as f64,
                    ))
                }
                PositionedLayoutItem::InlineBox(_) => None,
            })
            .reduce(|extent, run| extent.union(run));
        if let Some(rect) = extent {
            scene.fill(Fill::NonZero, transform, bg_color, None, &rect);
        }
    }
}

/// What the inline box styled by `styles` paints besides its text, if anything.
fn decoration_of(styles: &ComputedValues) -> Option<Decoration> {
    // `display: contents` makes no box
    if styles.clone_display().is_contents() {
        return None;
    }
    let effects = styles.get_effects();
    let is_group = effects.opacity < 1.0
        || !effects.filter.0.is_empty()
        || effects.mix_blend_mode != MixBlendMode::Normal;
    // A hidden box still holds the content which `visibility` shows again
    if styles.get_inherited_box().visibility != StyloVisibility::Visible {
        return is_group.then(|| Decoration {
            is_group,
            ..Decoration::default()
        });
    }

    let background = styles.get_background();
    let color = background
        .background_color
        .resolve_to_absolute(&styles.clone_color())
        .as_srgb_color();
    let color = (color != Color::TRANSPARENT).then_some(color);
    let has_image = background
        .background_image
        .0
        .iter()
        .any(|image| !matches!(image, GenericImage::None));
    let is_clipped = background
        .background_clip
        .0
        .iter()
        .any(|clip| *clip != StyloBackgroundClip::BorderBox);

    let border = styles.get_border();
    let paints = |width: f32, style: BorderStyle| width > 0.0 && !style.none_or_hidden();
    let has_border = paints(
        border.border_top_width.0.to_f32_px(),
        border.border_top_style,
    ) || paints(
        border.border_right_width.0.to_f32_px(),
        border.border_right_style,
    ) || paints(
        border.border_bottom_width.0.to_f32_px(),
        border.border_bottom_style,
    ) || paints(
        border.border_left_width.0.to_f32_px(),
        border.border_left_style,
    );
    let is_round = [
        &border.border_top_left_radius,
        &border.border_top_right_radius,
        &border.border_bottom_right_radius,
        &border.border_bottom_left_radius,
    ]
    .iter()
    .any(|radius| {
        // Any length or percentage which is not zero
        let base = CSSPixelLength::new(100.0);
        radius.0.width.0.resolve(base).px() > 0.0 && radius.0.height.0.resolve(base).px() > 0.0
    });
    let has_shadow = !effects.box_shadow.0.is_empty();
    let outline = styles.get_outline();
    let has_outline = outline.outline_width.0.to_f32_px() > 0.0
        && !matches!(
            outline.outline_style,
            OutlineStyle::BorderStyle(BorderStyle::None | BorderStyle::Hidden)
        );

    let has_fill = color.is_some() || has_image;
    let is_sliced = has_image || has_border || has_shadow || (has_fill && (is_clipped || is_round));
    (is_group || is_sliced || has_outline || color.is_some()).then_some(Decoration {
        color,
        is_sliced,
        has_outline,
        is_group,
    })
}

/// `rect` moved onto whole device pixels, as block boxes are, when `transform` only
/// translates: a clip through part of a pixel lets the clipped-out colour show at its edge.
fn snapped(rect: Rect, transform: Affine) -> Rect {
    let [a, b, c, d, x, y] = transform.as_coeffs();
    if [a, b, c, d] != [1.0, 0.0, 0.0, 1.0] {
        return rect;
    }
    let offset = Vec2::new(x, y);
    (rect + offset).round() - offset
}
