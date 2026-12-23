mod background;
mod border;
mod border_image;
mod box_shadow;
mod clip_path;
mod column_rule;
mod form_controls;
mod inline_background;
mod mask;
mod resizer;
mod table_border;
mod text_clip;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::kurbo_css::CssBox;
use crate::color::{Color, ToColorColor};
use crate::debug_overlay::render_debug_overlay;
use crate::filters::convert_filters;
use crate::kurbo_css::NonUniformRoundedRectRadii;
use crate::layers::{ISOLATION_ALPHA, LayerManager, blend_mode};
use crate::sizing::compute_object_fit;
use crate::text::DrawTextContext;
use crate::text_overflow::{ShapedEllipses, TextOverflow};
use crate::{CustomWidgetSceneMap, SELECTION_COLOR};
use anyrender::{Filter, PaintScene, Scene};
use blitz_dom::node::{
    HoistedPaintChild, LayoutFlow, ListItemLayout, ListItemLayoutPosition, Marker, NodeData,
    RasterImageData, SpecialElementData, TextBrush, TextInputData, TextNodeData,
};
use blitz_dom::{BaseDocument, ElementData, Node, NodeId, local_name};
use blitz_traits::devtools::DevtoolSettings;
use inline_background::{InlineBoxes, InlineText};

use style::computed_values::mix_blend_mode::T as MixBlendMode;
use style::computed_values::position::T as Position;
use style::values::computed::{BorderCornerRadius, ColorOrAuto};
use style::{
    dom::TElement,
    properties::{
        ComputedValues, generated::longhands::visibility::computed_value::T as StyloVisibility,
        style_structs::Font,
    },
    values::{
        computed::{CSSPixelLength, Contain, Overflow},
        specified::box_::{DisplayInside, DisplayOutside},
        specified::image::ImageRendering,
    },
};

use kurbo::{self, Affine, BezPath, Insets, Point, Rect, Shape, Size, Stroke, Vec2};
use parley::{Cursor, Selection};
use peniko::{self, BlendMode, Fill, ImageData, ImageSampler};
use style::values::generics::color::GenericColor;
use taffy::Layout;

/// A view of the track positions reported by taffy in physical (left-to-right /
/// top-to-bottom) order. Taffy reports tracks in logical order, which for RTL grid
/// containers is physically reversed.
#[derive(Clone, Copy)]
pub(crate) struct PhysicalTracks<'a> {
    positions: &'a [taffy::Line<f32>],
    reversed: bool,
}

impl<'a> PhysicalTracks<'a> {
    pub(crate) fn from_tracks<S: taffy::CheapCloneStr>(
        tracks: &'a taffy::DetailedGridTracksInfo<S>,
    ) -> Self {
        let positions = tracks.positions.as_slice();
        let reversed = positions
            .first()
            .zip(positions.last())
            .is_some_and(|(first, last)| first.start > last.start);
        Self {
            positions,
            reversed,
        }
    }

    fn get(self, index: usize) -> taffy::Line<f32> {
        if self.reversed {
            self.positions[self.positions.len() - 1 - index]
        } else {
            self.positions[index]
        }
    }

    /// Iterate track positions in physical order
    pub(crate) fn iter(self) -> impl ExactSizeIterator<Item = taffy::Line<f32>> + 'a {
        (0..self.positions.len()).map(move |index| self.get(index))
    }

    /// The physical start position of the first track
    pub(crate) fn origin(self) -> f32 {
        if self.positions.is_empty() {
            0.0
        } else {
            self.get(0).start
        }
    }

    /// Total distance from the start of the first track to the end of the last track
    pub(crate) fn span(self) -> f32 {
        if self.positions.is_empty() {
            0.0
        } else {
            self.get(self.positions.len() - 1).end - self.get(0).start
        }
    }
}

/// A short-lived struct which holds a bunch of parameters for rendering a scene so
/// that we don't have to pass them down as parameters
pub struct BlitzDomPainter<'dom, 'a> {
    /// Input parameters (read only) for generating the Scene
    pub(crate) dom: &'dom BaseDocument,
    pub(crate) scale: f64,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) initial_x: f64,
    pub(crate) initial_y: f64,
    /// The id of the document's root element (cached to avoid re-resolving it for every element)
    pub(crate) root_element_id: Option<NodeId>,
    /// Scrollbar hover/drag state, resolved once per scene like the root element
    #[cfg(feature = "scrollbars")]
    pub(crate) hovered_scrollbar: Option<blitz_dom::node::ScrollbarRef>,
    #[cfg(feature = "scrollbars")]
    pub(crate) scrollbar_drag_target: Option<blitz_dom::node::ScrollbarRef>,
    pub(crate) layer_manager: LayerManager,
    /// Reusable scratch allocations shared by all text layouts painted for this document.
    pub(crate) draw_text_context: RefCell<DrawTextContext>,
    /// Atomic inlines past a `text-overflow` cut, which paint skips.
    hidden_boxes: RefCell<HashSet<NodeId>>,
    shaped_ellipses: RefCell<ShapedEllipses>,
    /// Boxes walked for `background-clip: text` masks so far.
    mask_visits: Cell<u32>,
    /// Raster background tiles drawn so far.
    tiles: Cell<u64>,
    /// Cached selection ranges for O(1) lookup: node_id -> (start_offset, end_offset)
    pub(crate) selection_ranges: HashMap<NodeId, (usize, usize)>,

    // Pre-computed `Scene`s for each CustomWidget
    pub(crate) custom_widget_scenes: &'a CustomWidgetSceneMap,

    /// Elements captured in a view transition, which paint only as their snapshot or
    /// `::view-transition-new()` image (`crate::view_transition`).
    pub(crate) captured: Vec<NodeId>,
    /// The captured element being painted as its own image right now.
    pub(crate) live_capture: Cell<Option<NodeId>>,
}

impl<'dom, 'a> BlitzDomPainter<'dom, 'a> {
    /// Create a new BlitzDomPainter for the given document
    pub fn new(
        dom: &'dom BaseDocument,
        scale: f64,
        width: u32,
        height: u32,
        initial_x: f64,
        initial_y: f64,
        custom_widget_scenes: &'a CustomWidgetSceneMap,
    ) -> Self {
        let selection_ranges: HashMap<NodeId, (usize, usize)> = dom
            .get_text_selection_ranges()
            .into_iter()
            .map(|(node_id, start, end)| (node_id, (start, end)))
            .collect();

        let layer_manager = LayerManager::default();
        let root_element_id = dom.try_root_element().map(|el| el.id);
        // The root's new image is the document itself, so the root still paints.
        let captured = dom
            .view_transition_new_elements()
            .into_iter()
            .filter(|&id| Some(id) != root_element_id)
            .collect();

        Self {
            dom,
            scale,
            width,
            height,
            initial_x,
            initial_y,
            root_element_id,
            #[cfg(feature = "scrollbars")]
            hovered_scrollbar: dom.hovered_scrollbar(),
            #[cfg(feature = "scrollbars")]
            scrollbar_drag_target: dom.scrollbar_drag_target(),
            layer_manager,
            draw_text_context: RefCell::new(DrawTextContext::default()),
            hidden_boxes: RefCell::new(HashSet::new()),
            shaped_ellipses: RefCell::new(ShapedEllipses::new()),
            mask_visits: Cell::new(0),
            tiles: Cell::new(0),
            selection_ranges,
            custom_widget_scenes,
            captured,
            live_capture: Cell::new(None),
        }
    }

    /// Draw the current tree to current render surface
    /// Eventually we'll want the surface itself to be passed into the render function, along with things like the viewport
    ///
    /// This assumes styles are resolved and layout is complete.
    /// Make sure you do those before trying to render
    pub fn paint_scene(&self, scene: &mut impl PaintScene) {
        if self.dom.has_pending_critical_resources() {
            return;
        }

        // Simply render the document (the root element (note that this is not the same as the root node)))
        // scene.reset();
        let viewport_scroll = self.dom.as_ref().viewport_scroll();

        // A document without a root element (e.g. an empty iframe sub-document) has
        // nothing to paint.
        let Some(root_element) = self.dom.as_ref().try_root_element() else {
            return;
        };
        let root_id = root_element.id;
        let bg_width = (self.width as f32).max(root_element.final_layout().size.width);
        let bg_height = (self.height as f32).max(root_element.final_layout().size.height);

        let background_color = {
            let html_color = root_element
                .primary_styles()
                .map(|s| s.clone_background_color())
                .unwrap_or(GenericColor::TRANSPARENT_BLACK);
            if html_color == GenericColor::TRANSPARENT_BLACK {
                root_element
                    .children
                    .iter()
                    .find_map(|id| {
                        self.dom
                            .as_ref()
                            .get_node(*id)
                            .filter(|node| node.data.is_element_with_tag_name(&local_name!("body")))
                    })
                    .and_then(|body| body.primary_styles())
                    .map(|style| {
                        let current_color = style.clone_color();
                        style
                            .clone_background_color()
                            .resolve_to_absolute(&current_color)
                    })
            } else {
                let current_color = root_element.primary_styles().unwrap().clone_color();
                Some(html_color.resolve_to_absolute(&current_color))
            }
        };

        if let Some(bg_color) = background_color {
            let bg_color = bg_color.as_srgb_color();
            let rect = Rect::from_origin_size(
                (self.initial_x, self.initial_y),
                (bg_width as f64, bg_height as f64),
            );
            scene.fill(Fill::NonZero, Affine::IDENTITY, bg_color, None, &rect);
        }

        // The root clip rectangle is the viewport (in screen coordinates, with the
        // initial offset already subtracted). Elements outside of this are culled, and
        // scrollports narrow this rectangle further for their descendants.
        let viewport_clip_rect = Rect::new(0.0, 0.0, self.width as f64, self.height as f64);

        self.render_element(
            scene,
            root_id,
            Affine::translate(Vec2 {
                x: self.initial_x - (viewport_scroll.x * self.scale),
                y: self.initial_y - (viewport_scroll.y * self.scale),
            }),
            viewport_clip_rect,
            None,
        );

        // Render debug overlay
        if self.dom.devtools().highlight_hover {
            if let Some(node_id) = self.dom.as_ref().get_hover_node_id() {
                render_debug_overlay(
                    scene,
                    self.dom,
                    node_id,
                    self.scale,
                    self.initial_x,
                    self.initial_y,
                );
            }
        }
        if let Some(node_id) = self.dom.devtools().highlight_node {
            // Only nodes with element data have a layout to visualise
            if self
                .dom
                .as_ref()
                .get_node(node_id)
                .is_some_and(|node| node.element_data().is_some())
            {
                render_debug_overlay(
                    scene,
                    self.dom,
                    node_id,
                    self.scale,
                    self.initial_x,
                    self.initial_y,
                );
            }
        }
    }

    /// Renders a node, but is guaranteed that the node is an element
    /// This is because the font_size is calculated from layout resolution and all text is rendered directly here, instead
    /// of a separate text stroking phase.
    ///
    /// In Blitz, text styling gets its attributes from its container element/resolved styles
    /// In other libraries, text gets its attributes from a `text` element - this is not how HTML works.
    ///
    /// Approaching rendering this way guarantees we have all the styles we need when rendering text with not having
    /// to traverse back to the parent for its styles, or needing to pass down styles
    pub(crate) fn render_element(
        &self,
        scene: &mut impl PaintScene,
        node_id: NodeId,
        parent_style_transform: Affine,
        clip_rect: Rect,
        enclosing_clip: Option<&ContentClip<'_>>,
    ) {
        if self.captured.contains(&node_id) && self.live_capture.get() != Some(node_id) {
            return;
        }
        let node = &self.dom.as_ref().tree()[node_id];

        // Early return if the element is hidden
        if matches!(node.style().display, taffy::Display::None) {
            return;
        }

        // Only draw elements with a style
        let Some(styles) = node.primary_styles() else {
            return;
        };

        // Hide inputs with type=hidden
        // Implemented here rather than using the style engine for performance reasons
        if node.local_name() == "input" && node.attr(local_name!("type")) == Some("hidden") {
            return;
        }

        // A hidden box paints nothing of its own, but its groups and clips still hold the
        // descendants which `visibility` shows again
        let is_visible = styles.get_inherited_box().visibility == StyloVisibility::Visible;

        let effects = styles.get_effects();
        let opacity = effects.opacity;
        if opacity == 0.0 {
            return;
        }
        let has_opacity = opacity < 1.0;

        // TODO: account for overflow_x vs overflow_y
        let overflow_x = styles.get_box().overflow_x;
        let overflow_y = styles.get_box().overflow_y;
        // `contain: paint` (and stronger values like `strict`/`content`) clips the element's
        // contents to its padding box. Paint containment does not apply to non-atomic inlines
        // or internal table boxes other than table-cell.
        let contain_paint = styles.get_box().clone_contain().contains(Contain::PAINT) && {
            let display = styles.clone_display();
            let is_internal_table_box_other_than_cell = display.outside()
                == DisplayOutside::InternalTable
                && display.inside() != DisplayInside::TableCell;
            !display.is_inline_flow() && !is_internal_table_box_other_than_cell
        };
        let is_image = node
            .element_data()
            .and_then(|e| e.raster_image_data())
            .is_some();
        let is_sub_doc = node
            .element_data()
            .and_then(|el| el.sub_doc_data())
            .is_some();
        let is_text_input = node
            .element_data()
            .and_then(|el| el.text_input_data())
            .is_some();
        // The root element's overflow is propagated to the viewport (which is clipped by the
        // window/surface bounds), so the root element must not clip its own overflow.
        let is_root_element = self.root_element_id == Some(node_id);
        let should_clip = !is_root_element
            && (is_image
                || is_sub_doc
                || is_text_input
                || contain_paint
                || (!node.is_overflow_propagated_body()
                    && (!matches!(overflow_x, Overflow::Visible)
                        || !matches!(overflow_y, Overflow::Visible))));

        // Apply padding/border offset to inline root
        let taffy::Layout {
            size,
            border,
            padding,
            location,
            ..
        } = *node.final_layout();
        let box_position = Vec2::new(location.x as f64, location.y as f64) * self.scale;
        let box_size = Size::new(size.width as f64, size.height as f64);
        let border_box = Rect::from_origin_size(box_position.to_point(), box_size);
        let scaled_pb = (padding + border).map(f64::from);
        let content_position = kurbo::Point {
            x: scaled_pb.left,
            y: scaled_pb.top,
        };
        let content_box_size = kurbo::Size {
            width: (size.width as f64 - scaled_pb.left - scaled_pb.right) * self.scale,
            height: (size.height as f64 - scaled_pb.top - scaled_pb.bottom) * self.scale,
        };

        // Don't render things that are out of view
        let overflow = *node.scrollable_overflow();
        let transform = parent_style_transform
            * Affine::translate(box_position)
            * node.transform().unwrap_or_default();

        let screen_transform = Affine::translate(Vec2 {
            x: -self.initial_x,
            y: -self.initial_y,
        }) * transform;
        // Text strokes and shadows are no part of the scrollable overflow, but still show
        let text_extent = crate::text_shadow::extent(&styles, self.scale)
            + crate::glyph_paint::extent(&styles, self.scale);
        // A border image's outset is ink outside the box, like a text shadow
        let border_width = insets_from_taffy_rect(border.map(|p| f64::from(p) * self.scale));
        let image_outset = border_image::outsets(styles.get_border(), border_width, self.scale)
            .unwrap_or_default();
        let ink = (overflow.union(border_box) + image_outset).inflate(text_extent, text_extent);
        let screen_bbox = screen_transform.transform_rect_bbox(ink);

        let has_released_box = node
            .stacking_context
            .as_ref()
            .is_some_and(|context| context.has_released_box);
        let is_fixed_containing_block = node.establishes_fixed_containing_block();
        // A box released through this one paints past the clips open around it.
        let released_clip_rect = enclosing_clip
            .filter(|_| has_released_box && !is_fixed_containing_block)
            .map_or(clip_rect, ContentClip::outermost_unclipped_rect);

        // Cull elements that fall entirely outside the current clip rectangle. In addition to
        // the viewport, `clip_rect` is narrowed by any ancestor scrollport (see below), so this
        // also culls elements scrolled out of view inside a clipping/scrolling container.
        let outside = |bbox: Rect| {
            bbox.x1 < released_clip_rect.x0
                || bbox.x0 > released_clip_rect.x1
                || bbox.y1 < released_clip_rect.y0
                || bbox.y0 > released_clip_rect.y1
        };
        // The filter is converted here only for a box which its own ink would cull
        let filter_reaches_in = || {
            let size = Size::new(box_size.width * self.scale, box_size.height * self.scale);
            let current_color = styles.get_inherited_text().color;
            convert_filters(
                &effects.filter.0,
                self.dom,
                size.to_rect(),
                self.scale,
                &current_color,
            )
            .is_some_and(|filter| {
                let mut reached = ink;
                reached.x0 += filter.reach.x0;
                reached.y0 += filter.reach.y0;
                reached.x1 += filter.reach.x1;
                reached.y1 += filter.reach.y1;
                if let Some(region) = filter.region {
                    reached = reached.union(region);
                }
                !outside(screen_transform.transform_rect_bbox(reached))
            })
        };
        if outside(screen_bbox) && !filter_reaches_in() {
            return;
        }

        // Optimise zero-area (/very small area) clips by not rendering at all
        let clip_area = content_box_size.width * content_box_size.height;
        let overflow_area =
            node.scrollable_overflow().width() * node.scrollable_overflow().height();
        if should_clip && clip_area < 0.01 && overflow_area < 0.01 {
            return;
        }

        #[cfg(feature = "custom-widget")]
        let custom_widget_scene = self.custom_widget_scenes.get(&(self.dom.id(), node_id));
        #[cfg(not(feature = "custom-widget"))]
        let custom_widget_scene = None;

        // Apply CSS transform property (where transforms are 2d)

        let mut cx = self.element_cx(node, *node.final_layout(), transform, custom_widget_scene);

        // If this element clips its overflow it establishes a scrollport: narrow the clip
        // rectangle passed to descendants to the visible (clipped) region so that content
        // scrolled out of view is culled rather than drawn and clipped away. The box used
        // here matches the clip applied to the content below.
        let child_clip_rect = if should_clip {
            let clip_box = if is_text_input {
                cx.frame.content_box_path()
            } else {
                cx.frame.padding_box_path()
            };
            clip_rect.intersect(screen_transform.transform_rect_bbox(clip_box.bounding_box()))
        } else {
            clip_rect
        };

        // Compute clip-path (if any) and wrap all rendering in a clip layer
        let clip_path_shape = cx.clip_path_shape();
        let has_clip_path = clip_path_shape.is_some();
        let default_clip = cx.frame.border_box_path();
        let mut clip_path_for_layer = clip_path_shape.unwrap_or(default_clip);
        clip_path_for_layer.apply_affine(Affine::scale(self.scale));

        // The backdrop is sampled into the rounded border box (filter-effects-2), before
        // the box paints and outside its blend, isolation and mask groups.
        let current_color = styles.get_inherited_text().color;
        let backdrop_filter = convert_filters(
            &effects.backdrop_filter.0,
            self.dom,
            cx.frame.border_box_path().bounding_box(),
            self.scale,
            &current_color,
        );
        if let Some(backdrop_filter) = backdrop_filter.filter(|_| is_visible) {
            let element_filter = convert_filters(
                &effects.filter.0,
                self.dom,
                cx.frame.border_box_path().bounding_box(),
                self.scale,
                &current_color,
            );
            cx.draw_backdrop(
                scene,
                &self.layer_manager,
                has_clip_path.then_some(&clip_path_for_layer),
                opacity,
                element_filter.map(|f| Arc::new(f.filter)),
                Arc::new(backdrop_filter.filter),
            );
        }

        // A group cannot be left from inside, so one a box is released through opens outside
        // the clips around it, which are re-applied inside it for its other content.
        let released_group_clip = enclosing_clip.filter(|_| {
            has_released_box && !is_fixed_containing_block && node.paints_in_group_layer()
        });

        // The blend group holds everything the box paints, outline and shadows included.
        // The root element is the page group itself, over the canvas it colours.
        let blend_group = if is_root_element {
            None
        } else if effects.mix_blend_mode != MixBlendMode::Normal {
            Some((blend_mode(effects.mix_blend_mode), 1.0))
        } else {
            node.isolates_blended_content()
                .then_some((BlendMode::default(), ISOLATION_ALPHA))
        };
        let blend_layer_pushed = blend_group.is_some_and(|(blend, alpha)| {
            if let Some(released_group_clip) = released_group_clip {
                released_group_clip.step_out(scene);
            }
            let origin = Vec2::new(self.initial_x, self.initial_y);
            let pushed = self.layer_manager.maybe_push_blend_layer(
                scene,
                blend,
                alpha,
                Affine::IDENTITY,
                &(released_clip_rect + origin),
            );
            if let Some(released_group_clip) = released_group_clip {
                released_group_clip.step_back_in(scene);
            }
            pushed
        });

        if is_visible {
            cx.draw_outline(scene);
            cx.draw_outset_box_shadow(scene);
        }

        if let Some(released_group_clip) = released_group_clip {
            released_group_clip.step_out(scene);
        }

        // clip-path clip ayer
        self.layer_manager.maybe_with_layer(
            scene,
            has_clip_path,
            1.0,
            cx.transform,
            &clip_path_for_layer,
            None,
            None,
            |scene| {
                // If the element has a CSS `mask`, then push an isolation layer for the
                // masked content. The mask is applied when the layer is popped below.
                let mask_layer_pushed = cx.maybe_push_css_mask_layer(scene);
                // `cx.transform` is mutated to apply scroll offsets while drawing content.
                // Save it so that the mask can be drawn untransformed by scroll offsets.
                let unscrolled_transform = cx.transform;

                let border_box = cx.frame.border_box_path().bounding_box();
                let filter = convert_filters(
                    &effects.filter.0,
                    self.dom,
                    border_box,
                    self.scale,
                    &current_color,
                );
                let filter_region = filter.as_ref().and_then(|f| f.region);
                // How far the list reaches past the box: x0 and y0 are at most zero.
                let filter_expansion_area = filter.as_ref().map_or(Rect::ZERO, |f| f.reach);
                let filter = filter.map(|f| Arc::new(f.filter));

                let has_effect_layer = has_opacity || filter.is_some();
                // A group never clips its content, so the layer reaches a contained fixed box;
                // only the box's own overflow, or a referenced filter's region, can stop it.
                let reaches_contained_fixed_box = has_released_box
                    && is_fixed_containing_block
                    && !should_clip
                    && filter_region.is_none();

                let group_box = if reaches_contained_fixed_box {
                    border_box.union(*node.scrollable_overflow())
                } else {
                    border_box
                };
                // The group holds its text's ink and shadows and its border image's outset too
                let mut effect_layer_clip = group_box
                    .union(cx.frame.border_box + image_outset)
                    .inflate(text_extent, text_extent);
                effect_layer_clip.x0 += filter_expansion_area.x0;
                effect_layer_clip.y0 += filter_expansion_area.y0;
                effect_layer_clip.x1 += filter_expansion_area.x1;
                effect_layer_clip.y1 += filter_expansion_area.y1;
                // A referenced SVG filter's result is its filter region: a flood fills it,
                // and nothing outside it shows.
                if let Some(region) = filter_region {
                    effect_layer_clip = region;
                }

                // A box released through this group lies under opacity alone: a filter is its
                // containing block.
                let (effect_layer_transform, effect_layer_clip) =
                    if has_released_box && !is_fixed_containing_block {
                        let origin = Vec2::new(self.initial_x, self.initial_y);
                        (Affine::IDENTITY, released_clip_rect + origin)
                    } else {
                        (cx.transform, effect_layer_clip)
                    };

                // Opacity/Filter layer if box has opacity or a filter.
                // Clipped to border-box as it needs to include the background and borders.
                self.layer_manager.maybe_with_layer(
                    scene,
                    has_effect_layer,
                    opacity,
                    effect_layer_transform,
                    &effect_layer_clip,
                    filter,
                    None,
                    |scene| {
                        if let Some(released_group_clip) = released_group_clip {
                            released_group_clip.step_back_in(scene);
                        }

                        // vello sizes a filter layer to what is drawn into it, so the
                        // region is drawn (transparent, which changes no pixel) for a
                        // flood to fill all of it.
                        if let Some(region) = filter_region {
                            scene.fill(
                                Fill::NonZero,
                                cx.transform,
                                Color::TRANSPARENT,
                                None,
                                &region,
                            );
                        }
                        // A positioned cell paints after its table's collapsed borders,
                        // so its background stays inside them
                        let under_borders = cx.is_collapsed_table_cell()
                            && (styles.get_box().position != Position::Static
                                || node.paints_in_group_layer())
                            && !cx.is_stuck_cell();
                        if is_visible {
                            self.layer_manager.maybe_with_layer(
                                scene,
                                under_borders,
                                1.0,
                                cx.transform,
                                &cx.frame.padding_box_path(),
                                None,
                                None,
                                |scene| cx.draw_background(scene),
                            );
                            cx.draw_inset_box_shadow(scene);
                            // Row backgrounds are measured from the table grid box, which
                            // captions move off the box's origin.
                            let box_transform = cx.transform;
                            cx.transform = box_transform
                                * Affine::translate(cx.frame.border_box.origin().to_vec2());
                            cx.draw_table_row_backgrounds(scene, cx.transform, false);
                            cx.transform = box_transform;
                            cx.draw_border(scene);
                        }
                        cx.stroke_devtools(scene);

                        // TODO: allow layers with opacity to be unclipped (overflow: visible)
                        let clip = if is_text_input {
                            &cx.frame.content_box_path()
                        } else {
                            &cx.frame.padding_box_path()
                        };

                        // A collapsed table's outer edges lie half outside its padding box
                        let border_box_path;
                        let clip = if cx.is_collapsed_table() {
                            border_box_path = cx.frame.border_box_path();
                            &border_box_path
                        } else {
                            clip
                        };

                        // Clip layer if box requires clipping. Opacity set to 1.0
                        let clip_layer_used = self.layer_manager.maybe_push_layer(
                            scene,
                            should_clip,
                            1.0, // opacity
                            cx.transform,
                            clip,
                            None,
                            None,
                        );
                        // A released child cannot leave a group layer or its containing block's
                        // clip; of the clips around a group only the re-applied ones are open here.
                        let has_group_layer = blend_layer_pushed
                            || has_clip_path
                            || mask_layer_pushed
                            || has_effect_layer;
                        let enclosing_clip = if has_group_layer {
                            released_group_clip
                        } else {
                            enclosing_clip
                        };
                        let content_clip = ContentClip {
                            shape: clip,
                            transform: cx.transform,
                            unclipped_rect: clip_rect,
                            enclosing: enclosing_clip,
                        };
                        let children_clip = if node.establishes_fixed_containing_block() {
                            None
                        } else if clip_layer_used {
                            Some(&content_clip)
                        } else {
                            enclosing_clip
                        };

                        // Now that background has been drawn, offset cx in order to draw our contents scrolled
                        cx.transform = cx.transform.then_translate(Vec2 {
                            x: -node.scroll_offset().x * self.scale,
                            y: -node.scroll_offset().y * self.scale,
                        });
                        if is_visible {
                            cx.draw_image(scene);
                            #[cfg(feature = "svg")]
                            cx.draw_svg(scene);
                            #[cfg(feature = "custom-widget")]
                            cx.draw_custom_widget(scene);
                            cx.draw_sub_document(scene);
                            cx.draw_input(scene);
                            cx.draw_select(scene);
                            cx.draw_text_input_text(scene, content_position);
                        }
                        // Skips hidden text itself: a span can be visible in a hidden block
                        cx.draw_inline_layout(
                            scene,
                            content_position,
                            child_clip_rect,
                            children_clip,
                        );
                        if is_visible {
                            cx.draw_marker(scene, content_position);
                            cx.draw_column_rules(scene);
                        }
                        cx.draw_children(scene, cx.transform, child_clip_rect, children_clip);
                        self.layer_manager.maybe_pop_layer(scene, clip_layer_used);

                        // Overlay scrollbars, drawn unscrolled above the
                        // clipped content.
                        #[cfg(feature = "scrollbars")]
                        if is_visible {
                            cx.transform = unscrolled_transform;
                            cx.draw_scrollbars(scene);
                        }

                        // The `resize` grip, unscrolled above the content and scrollbars.
                        cx.transform = unscrolled_transform;
                        if is_visible {
                            cx.draw_resizer(scene);
                        }

                        if let Some(released_group_clip) = released_group_clip {
                            released_group_clip.step_out(scene);
                        }
                    },
                );

                // Apply the CSS `mask` (if any) to the content drawn above
                cx.transform = unscrolled_transform;
                cx.maybe_pop_css_mask_layer(scene, mask_layer_pushed);
            },
        );

        if let Some(released_group_clip) = released_group_clip {
            released_group_clip.step_back_in(scene);
        }

        if blend_layer_pushed {
            if let Some(released_group_clip) = released_group_clip {
                released_group_clip.step_out(scene);
            }
            self.layer_manager.maybe_pop_layer(scene, true);
            if let Some(released_group_clip) = released_group_clip {
                released_group_clip.step_back_in(scene);
            }
        }
    }

    fn render_node(
        &self,
        scene: &mut impl PaintScene,
        node_id: NodeId,
        parent_style_transform: Affine,
        clip_rect: Rect,
        enclosing_clip: Option<&ContentClip<'_>>,
    ) {
        if self.hidden_boxes.borrow().contains(&node_id) {
            return;
        }
        let node = &self.dom.as_ref().tree()[node_id];

        match &node.data {
            NodeData::Element(_) | NodeData::AnonymousBlock(_) => self.render_element(
                scene,
                node_id,
                parent_style_transform,
                clip_rect,
                enclosing_clip,
            ),
            NodeData::Text(TextNodeData { .. }) => {
                // Text nodes should never be rendered directly
                // (they should always be rendered as part of an inline layout)
                // unreachable!()
            }
            NodeData::Document(_) => {}
            // NodeData::Doctype => {}
            NodeData::Comment { .. } => {} // NodeData::ProcessingInstruction { .. } => {}
        }
    }

    fn element_cx(
        &'dom self,
        node: &'dom Node,
        layout: Layout,
        transform: Affine,
        custom_widget_scene: Option<&'a Scene>,
    ) -> ElementCx<'dom, 'a> {
        let style = node
            .stylo_element_data()
            .primary_styles()
            .as_ref()
            .map(|styles| (*styles).clone())
            .unwrap_or_else(|| {
                ComputedValues::initial_values_with_font_override(Font::initial_values()).to_arc()
            });

        let scale = self.scale;

        // todo: maybe cache this so we don't need to constantly be figuring it out
        // It is quite a bit of math to calculate during render/traverse
        // Also! we can cache the bezpaths themselves, saving us a bunch of work
        let element = node.element_data().unwrap();

        // A table with captions decorates its grid box, not the captions around it.
        let border_box = match &element.special_data {
            SpecialElementData::TableRoot(table) => *table.grid_box.borrow(),
            _ => None,
        };
        let frame = create_css_rect(&style, &layout, border_box, scale);

        ElementCx {
            context: self,
            frame,
            scale,
            style,
            node,
            element,
            transform,
            #[cfg(feature = "svg")]
            svg: element.svg_data(),
            text_input: element.text_input_data(),
            list_item: element.list_item_data.as_deref(),
            devtools: self.dom.devtools(),
            custom_widget_scene,
        }
    }
}

fn to_image_quality(image_rendering: ImageRendering) -> peniko::ImageQuality {
    match image_rendering {
        ImageRendering::Auto | ImageRendering::Smooth => peniko::ImageQuality::Medium,
        // css-images-3 §5.3: `smooth`, preferring a higher-quality scaler.
        ImageRendering::HighQuality => peniko::ImageQuality::High,
        ImageRendering::CrispEdges => peniko::ImageQuality::Low,
        ImageRendering::Pixelated => peniko::ImageQuality::Low,
    }
}

/// Ensure that the `resized_image` field has a correctly sized image
fn to_peniko_image(image: &RasterImageData, quality: peniko::ImageQuality) -> peniko::ImageBrush {
    peniko::ImageBrush {
        image: ImageData {
            data: image.data.clone(),
            format: peniko::ImageFormat::Rgba8,
            width: image.width,
            height: image.height,
            alpha_type: peniko::ImageAlphaType::Alpha,
        },
        sampler: ImageSampler {
            x_extend: peniko::Extend::Repeat,
            y_extend: peniko::Extend::Repeat,
            quality,
            alpha: 1.0,
        },
    }
}

/// An overflow clip layer open around the content being drawn, which a hoisted child released
/// from it steps out of while it draws.
pub(crate) struct ContentClip<'a> {
    shape: &'a kurbo::BezPath,
    transform: Affine,
    /// The cull rectangle the clip's box inherited, unnarrowed by this clip.
    unclipped_rect: Rect,
    /// The clip layer directly around this one, when only clip layers lie between them and
    /// the box's containing block is above it.
    enclosing: Option<&'a ContentClip<'a>>,
}

impl ContentClip<'_> {
    fn step_out(&self, scene: &mut impl PaintScene) {
        scene.pop_layer();
        if let Some(enclosing) = self.enclosing {
            enclosing.step_out(scene);
        }
    }

    fn step_back_in(&self, scene: &mut impl PaintScene) {
        if let Some(enclosing) = self.enclosing {
            enclosing.step_back_in(scene);
        }
        scene.push_clip_layer(self.transform, self.shape);
    }

    fn outermost_unclipped_rect(&self) -> Rect {
        self.enclosing
            .map_or(self.unclipped_rect, ContentClip::outermost_unclipped_rect)
    }
}

/// What the passes over one inline root's groups share.
#[derive(Clone, Copy)]
struct InlinePass<'a, 'c> {
    text: &'a InlineText<'a>,
    boxes: &'a InlineBoxes,
    /// The atomic inlines inside a group, with their innermost one.
    grouped: &'a [(NodeId, usize)],
    line_local: crate::text::LineTransform<'a>,
    clip_rect: Rect,
    content_clip: Option<&'a ContentClip<'c>>,
}

/// A context of loaded and hot data to draw the element from
struct ElementCx<'dom, 'a> {
    context: &'dom BlitzDomPainter<'dom, 'a>,
    frame: CssBox,
    style: style::servo_arc::Arc<ComputedValues>,
    scale: f64,
    node: &'dom Node,
    element: &'dom ElementData,
    transform: Affine,
    #[cfg(feature = "svg")]
    svg: Option<&'dom usvg::Tree>,
    text_input: Option<&'dom TextInputData>,
    list_item: Option<&'dom ListItemLayout>,
    devtools: &'dom DevtoolSettings,
    #[cfg_attr(not(feature = "custom-widget"), expect(unused))]
    custom_widget_scene: Option<&'a Scene>,
}

/// Converts parley BoundingBox into peniko Rect
fn convert_rect(rect: &parley::BoundingBox) -> kurbo::Rect {
    peniko::kurbo::Rect::new(rect.x0, rect.y0, rect.x1, rect.y1)
}

/// What a password input paints for each code point of its value.
const PASSWORD_MASK: char = '\u{2022}';

/// Placeholder text opacity: Firefox's `::placeholder { opacity: 0.54 }`, which over black
/// text matches Chrome's `#757575` placeholder colour.
const PLACEHOLDER_OPACITY: f32 = 0.54;

/// The cursor on a password mask at the same code point as `cursor` is on the real `text`.
fn mask_cursor(text: &str, mask: &parley::Layout<TextBrush>, cursor: Cursor) -> Cursor {
    let code_points = text[..cursor.index()].chars().count();
    Cursor::from_byte_index(
        mask,
        code_points * PASSWORD_MASK.len_utf8(),
        cursor.affinity(),
    )
}

impl ElementCx<'_, '_> {
    /// The element's `backdrop-filter`, in a layer of its own that nothing else of the
    /// element widens. The mask cuts the sample inside that layer.
    fn draw_backdrop(
        &self,
        scene: &mut impl PaintScene,
        layers: &LayerManager,
        clip_path: Option<&BezPath>,
        opacity: f32,
        element_filter: Option<Arc<Filter>>,
        filter: Arc<Filter>,
    ) {
        let is_masked = self.has_css_mask();
        let alpha = if is_masked {
            // The mask's `DestIn` must not reach past this layer
            opacity.min(ISOLATION_ALPHA)
        } else {
            opacity
        };
        // The element's filter may spread the sample, which stays in the box
        let border_box = element_filter
            .is_some()
            .then(|| self.frame.border_box_path());
        let outer_clip = clip_path.or(border_box.as_ref());
        layers.maybe_with_layer(
            scene,
            outer_clip.is_some(),
            1.0,
            self.transform,
            outer_clip.unwrap_or(&BezPath::new()),
            None,
            None,
            |scene| {
                layers.maybe_with_layer(
                    scene,
                    true,
                    alpha,
                    self.transform,
                    &self.frame.border_box_path(),
                    element_filter,
                    Some(filter),
                    |scene| {
                        if is_masked {
                            self.apply_css_mask(scene);
                        }
                    },
                );
            },
        );
    }

    /// Paint overlay scrollbar thumbs for scroll containers: `overflow:
    /// scroll`, or `auto` when the content overflows (never `hidden`/`clip`,
    /// which scroll only programmatically). Thumbs appear on scroll and fade
    /// out after a delay ([`BaseDocument::scrollbar_opacity`]); never-scrolled
    /// containers paint nothing, keeping thumbs out of static reftest
    /// screenshots.
    ///
    /// Geometry comes from [`Node::scrollbar_thumb`], shared with the
    /// thumb-drag hit testing in blitz-dom.
    #[cfg(feature = "scrollbars")]
    fn draw_scrollbars(&self, scene: &mut impl PaintScene) {
        // css-scrollbars-1 scrollbar-color: author thumb/track colors
        use blitz_dom::node::{ScrollbarColor, ScrollbarRef};
        use taffy::AbsoluteAxis;
        let (custom_thumb, custom_track) = match self.node.scrollbar_color() {
            ScrollbarColor::Auto => (None, None),
            ScrollbarColor::Colors { thumb, track } => {
                (Some(thumb.as_srgb_color()), Some(track.as_srgb_color()))
            }
        };

        let drag_target = self.context.scrollbar_drag_target;
        let hovered_thumb = self.context.hovered_scrollbar;

        // scrollbar-color doesn't affect overlay visibility: persistence is
        // UA policy, not author styling.
        let node_id = self.node.id;
        let opacity = self.context.dom.scrollbar_opacity(node_id);
        if opacity == 0.0 {
            return;
        }

        // Default thumb palette for the used color scheme; thumbs paint as
        // fill plus a thin contrast stroke so they read over same-colored
        // content.
        let dark_scheme =
            self.context.dom.viewport().color_scheme == blitz_traits::shell::ColorScheme::Dark;
        let (thumb_rest, thumb_hover, thumb_active, stroke_color) = if dark_scheme {
            (
                Color::from_rgba8(214, 214, 214, 178),
                Color::from_rgba8(190, 190, 190, 222),
                Color::from_rgba8(172, 172, 172, 255),
                Color::from_rgba8(0, 0, 0, 102),
            )
        } else {
            (
                Color::from_rgba8(128, 128, 128, 178),
                Color::from_rgba8(152, 152, 152, 222),
                Color::from_rgba8(170, 170, 170, 255),
                Color::from_rgba8(255, 255, 255, 102),
            )
        };

        // Chromium's hovered/pressed scrollbar contrast ratios.
        const HOVER_CONTRAST: f32 = 1.8;
        const ACTIVE_CONTRAST: f32 = 1.3;

        for axis in [AbsoluteAxis::Vertical, AbsoluteAxis::Horizontal] {
            if !self.node.wants_scrollbar(axis) {
                continue;
            }
            let Some(thumb) = self.node.scrollbar_thumb(axis) else {
                continue;
            };

            let rect = thumb.scale_from_origin(self.scale);

            // Track (only when the author specified a track color)
            if let Some(track_color) = custom_track {
                let padding_box = self.frame.padding_box;
                let track_rect = match axis {
                    AbsoluteAxis::Horizontal => {
                        Rect::new(padding_box.x0, rect.y0, padding_box.x1, rect.y1)
                    }
                    AbsoluteAxis::Vertical => {
                        Rect::new(rect.x0, padding_box.y0, rect.x1, padding_box.y1)
                    }
                };
                scene.fill(
                    Fill::NonZero,
                    self.transform,
                    track_color.multiply_alpha(opacity),
                    None,
                    &track_rect,
                );
            }

            let this = ScrollbarRef { node_id, axis };
            let is_active = drag_target == Some(this);
            let is_hovered = hovered_thumb == Some(this);
            let color = match custom_thumb {
                Some(base) if is_active => crate::color::blend_for_contrast(base, ACTIVE_CONTRAST),
                Some(base) if is_hovered => crate::color::blend_for_contrast(base, HOVER_CONTRAST),
                Some(base) => base,
                None if is_active => thumb_active,
                None if is_hovered => thumb_hover,
                None => thumb_rest,
            };
            let radius = match axis {
                AbsoluteAxis::Horizontal => rect.height() / 2.0,
                AbsoluteAxis::Vertical => rect.width() / 2.0,
            };
            scene.fill(
                Fill::NonZero,
                self.transform,
                color.multiply_alpha(opacity),
                None,
                &rect.to_rounded_rect(radius),
            );
            // Contrast stroke, default thumbs only: an author-specified
            // scrollbar-color is rendered exactly as given.
            if custom_thumb.is_none() {
                let stroke_width = self.scale;
                let stroke_rect = rect.inset(-stroke_width / 2.0);
                scene.stroke(
                    &Stroke::new(stroke_width),
                    self.transform,
                    stroke_color.multiply_alpha(opacity),
                    None,
                    &stroke_rect.to_rounded_rect(radius - stroke_width / 2.0),
                );
            }
        }
    }

    fn draw_inline_layout(
        &self,
        scene: &mut impl PaintScene,
        pos: Point,
        clip_rect: Rect,
        content_clip: Option<&ContentClip<'_>>,
    ) {
        if self.node.flags.is_inline_root() {
            let text_layout = self.element
                .inline_layout_data
                .as_ref()
                .unwrap_or_else(|| {
                    panic!("Tried to render node marked as inline root that does not have an inline layout: {:?}", self.node);
                });

            let mut origin = Affine::translate((pos.x * self.scale, pos.y * self.scale));

            let first_line = self.node.first_line_styles();

            let flow = self.element.layout_flow;
            let layout = self.node.final_layout();
            let content = Size::new(
                (layout.size.width
                    - layout.padding.left
                    - layout.padding.right
                    - layout.border.left
                    - layout.border.right) as f64
                    * self.scale,
                (layout.size.height
                    - layout.padding.top
                    - layout.padding.bottom
                    - layout.border.top
                    - layout.border.bottom) as f64
                    * self.scale,
            );
            if flow == LayoutFlow::CombinedText {
                origin *=
                    crate::vertical_text::combined_text_transform(&text_layout.layout, content);
            }
            // From a line to the inline root's border box, and to the scene
            let line_local = |line: &parley::Line<'_, TextBrush>| {
                crate::vertical_text::line_transform(flow, content, line)
                    .map_or(origin, |line_transform| origin * line_transform)
            };
            let line_transform =
                |line: &parley::Line<'_, TextBrush>| self.transform * line_local(line);
            let vertical_flow = flow.is_vertical().then_some(flow);

            // A `background-clip: text` mask holds the text alone: no backgrounds,
            // selection or shadows
            let is_mask = self.context.draw_text_context.borrow().is_mask;

            let clamped_line = self.context.dom.line_clamp_ellipsis(text_layout);
            let overflow = TextOverflow::of(self.context.dom, self.node.id, clamped_line);
            let overflow = overflow.and_then(|overflow| {
                let inline_size = if flow.is_vertical() {
                    content.height
                } else {
                    content.width
                };
                let shaped = &mut self.context.shaped_ellipses.borrow_mut();
                overflow.truncate(self.context.dom, text_layout, inline_size as f32, shaped)
            });
            if let Some(overflow) = &overflow {
                let mut hidden = self.context.hidden_boxes.borrow_mut();
                hidden.extend(&overflow.hidden_boxes);
            }

            let inline_text = InlineText {
                layout: text_layout,
                local: &line_local,
                first_line: first_line.as_deref(),
                cuts: overflow.as_ref().map(|overflow| &overflow.cuts),
                vertical_flow,
            };
            let boxes = if is_mask {
                InlineBoxes::default()
            } else {
                self.inline_boxes(&inline_text)
            };
            // A group paints its own atomic inlines, so the children pass skips them
            let grouped: Vec<(NodeId, usize)> = {
                let mut hidden = self.context.hidden_boxes.borrow_mut();
                let mut grouped = boxes.grouped_atomics();
                grouped.retain(|&(id, _)| hidden.insert(id));
                grouped.sort_by_key(|&(_, group)| group);
                grouped
            };
            let pass = InlinePass {
                text: &inline_text,
                boxes: &boxes,
                grouped: &grouped,
                line_local: &line_local,
                clip_rect,
                content_clip,
            };
            self.draw_inline_pass(scene, &pass, None);

            if let Some(overflow) = &overflow {
                overflow.draw_ellipses(
                    scene,
                    self.context.dom,
                    text_layout,
                    &line_transform,
                    self.transform,
                    self.scale,
                    !is_mask,
                );
            }
        }
    }

    fn draw_text_input_text(&self, scene: &mut impl PaintScene, pos: Point) {
        // Render the text in text inputs
        if let Some(input_data) = self.text_input {
            // For single-line inputs, add an offset to vertically center the text input layout
            // within the content box of it's node.
            let y_offset = self.node.text_input_v_centering_offset(self.scale);
            let pos = Point {
                x: pos.x,
                y: pos.y + y_offset,
            };

            // Apply the scroll offset (stored in CSS pixels, scaled here to device pixels) so
            // that the caret stays visible. Single-line inputs scroll horizontally; multi-line
            // inputs scroll vertically.
            let scroll_offset = input_data.scroll_offset as f64 * self.scale;
            let (scroll_x, scroll_y) = if input_data.is_multiline {
                (0.0, scroll_offset)
            } else {
                (scroll_offset, 0.0)
            };

            let transform = self.transform
                * Affine::translate((pos.x * self.scale - scroll_x, pos.y * self.scale - scroll_y));

            let editor = &input_data.editor;
            let text = editor.raw_text();
            let dom = self.context.dom;
            let is_password = self
                .node
                .attr(local_name!("type"))
                .is_some_and(|t| t.eq_ignore_ascii_case("password"));
            // The editor keeps the real value; only the painted text is masked.
            let mask = (is_password && !text.is_empty()).then(|| {
                let bullets = PASSWORD_MASK.to_string().repeat(text.chars().count());
                dom.layout_control_text(self.node.id, &bullets)
            });
            let placeholder = self
                .node
                .attr(local_name!("placeholder"))
                .filter(|placeholder| text.is_empty() && !placeholder.is_empty())
                .map(|placeholder| {
                    // A single-line input shows its placeholder with line breaks stripped.
                    let placeholder = if input_data.is_multiline {
                        placeholder.to_string()
                    } else {
                        placeholder.replace(['\r', '\n'], "")
                    };
                    dom.layout_control_text(self.node.id, &placeholder)
                });

            let is_mask = self.context.draw_text_context.borrow().is_mask;
            if self.node.is_focussed() && !is_mask {
                let (selection_rects, caret) = match &mask {
                    // Caret and selection keep their code point offsets, measured on the bullets.
                    Some(mask) => {
                        let selection = editor.raw_selection();
                        let masked = Selection::new(
                            mask_cursor(text, mask, selection.anchor()),
                            mask_cursor(text, mask, selection.focus()),
                        );
                        let caret = editor
                            .cursor_geometry(1.5)
                            .map(|_| masked.focus().geometry(mask, 1.5));
                        (masked.geometry(mask), caret)
                    }
                    None => (editor.selection_geometry(), editor.cursor_geometry(1.5)),
                };
                // Render selection/caret
                for (rect, _line_idx) in selection_rects.iter() {
                    scene.fill(
                        Fill::NonZero,
                        transform,
                        SELECTION_COLOR,
                        None,
                        &convert_rect(rect),
                    );
                }
                if let Some(cursor) = caret {
                    let color = self.style.get_inherited_text().color;
                    let caret_color = match &self.style.get_inherited_ui().caret_color.0 {
                        ColorOrAuto::Auto => color,
                        ColorOrAuto::Color(caret_color) => caret_color.resolve_to_absolute(&color),
                    };

                    scene.fill(
                        Fill::NonZero,
                        transform,
                        caret_color.as_srgb_color(),
                        None,
                        &convert_rect(&cursor),
                    );
                };
            }

            // Render text
            let (layout, opacity) = match (&mask, &placeholder) {
                (Some(mask), _) => (mask, 1.0),
                (None, Some(placeholder)) => (placeholder, PLACEHOLDER_OPACITY),
                (None, None) => (editor.try_layout().unwrap(), 1.0),
            };
            self.context.layer_manager.maybe_with_layer(
                scene,
                opacity < 1.0,
                opacity,
                self.transform,
                &self.frame.content_box,
                None,
                None,
                |scene| self.draw_control_text(scene, layout, transform),
            );
        }
    }

    /// Text laid out apart from an inline formatting context, and its shadows.
    fn draw_control_text(
        &self,
        scene: &mut impl PaintScene,
        layout: &parley::Layout<TextBrush>,
        transform: Affine,
    ) {
        let dom = self.context.dom;
        let context = &mut *self.context.draw_text_context.borrow_mut();
        if !context.is_mask {
            let local_origin = self.transform.inverse() * transform;
            crate::text_shadow::draw_text_shadows(
                scene,
                dom,
                layout.lines(),
                self.transform,
                self.scale,
                |shadow, nodes| {
                    context.only_nodes.extend(nodes);
                    crate::text::stroke_text(
                        shadow,
                        layout.lines().enumerate(),
                        dom,
                        &|_| local_origin,
                        self.scale,
                        self.node.id,
                        None,
                        context,
                        None,
                    );
                    context.only_nodes.clear();
                },
            );
        }
        crate::text::stroke_text(
            scene,
            layout.lines().enumerate(),
            dom,
            &|_| transform,
            self.scale,
            self.node.id,
            None,
            context,
            None,
        );
    }

    fn draw_marker(&self, scene: &mut impl PaintScene, pos: Point) {
        if let Some(ListItemLayout {
            marker,
            position: ListItemLayoutPosition::Outside(layout),
        }) = self.list_item
        {
            // Right align and pad the bullet when rendering outside
            let x_padding = match marker {
                Marker::Char(_) => 8.0,
                Marker::String(_) => 0.0,
            };
            let x_offset = -(layout.full_width() / layout.scale() + x_padding);

            // Align the marker with the baseline of the first line of text in the list item
            let y_offset = if let Some(first_text_line) = &self
                .element
                .inline_layout_data
                .as_ref()
                .and_then(|text_layout| text_layout.layout.lines().next())
            {
                (first_text_line.metrics().baseline
                    - layout.lines().next().unwrap().metrics().baseline)
                    / layout.scale()
            } else {
                0.0
            };

            let pos = Point {
                x: pos.x + x_offset as f64,
                y: pos.y + y_offset as f64,
            };

            let transform =
                self.transform * Affine::translate((pos.x * self.scale, pos.y * self.scale));

            self.draw_control_text(scene, layout, transform);
        }
    }

    fn is_visible(&self) -> bool {
        self.style.get_inherited_box().visibility == StyloVisibility::Visible
    }

    fn draw_children(
        &self,
        scene: &mut impl PaintScene,
        parent_style_transform: Affine,
        clip_rect: Rect,
        content_clip: Option<&ContentClip<'_>>,
    ) {
        // Negative z_index hoisted nodes

        if let Some(hoisted) = &self.node.stacking_context {
            for hoisted_child in hoisted.neg_z_hoisted_children() {
                self.draw_hoisted_child(
                    scene,
                    hoisted_child,
                    parent_style_transform,
                    clip_rect,
                    content_clip,
                );
            }
        }

        // Regular children. A cell held out of its place by `position: sticky` covers the
        // collapsed borders, which stay on the grid, so it waits for them.
        let sticky = self.moved_table_parts();
        let stuck = sticky.as_ref().map(|sticky| &sticky.cells);
        if let Some(children) = &*self.node.paint_children.borrow() {
            for child_id in children {
                if stuck.is_none_or(|cells| !cells.contains(child_id)) {
                    self.render_node(
                        scene,
                        *child_id,
                        parent_style_transform,
                        clip_rect,
                        content_clip,
                    );
                }
            }
        }

        // Over the cells and their content, under positioned boxes
        self.draw_table_borders(scene, parent_style_transform, clip_rect);

        if let Some(cells) = stuck {
            let origin = self.frame.border_box.origin().to_vec2();
            let grid_transform = parent_style_transform * Affine::translate(origin);
            if self.is_visible() {
                self.draw_table_row_backgrounds(scene, grid_transform, true);
            }
            for child_id in self.node.paint_children.borrow().iter().flatten() {
                if cells.contains(child_id) {
                    self.render_node(
                        scene,
                        *child_id,
                        parent_style_transform,
                        clip_rect,
                        content_clip,
                    );
                }
            }
        }

        // Positive z_index hoisted nodes
        if let Some(hoisted) = &self.node.stacking_context {
            for hoisted_child in hoisted.pos_z_hoisted_children() {
                self.draw_hoisted_child(
                    scene,
                    hoisted_child,
                    parent_style_transform,
                    clip_rect,
                    content_clip,
                );
            }
        }
    }

    /// Draw a hoisted child at its `position`, inside the clip of the boxes it was hoisted
    /// past; one whose containing block lies above the stacking context steps out of the
    /// `content_clip` chain meanwhile, staying in its group effects.
    fn draw_hoisted_child(
        &self,
        scene: &mut impl PaintScene,
        child: &HoistedPaintChild,
        parent_style_transform: Affine,
        clip_rect: Rect,
        content_clip: Option<&ContentClip<'_>>,
    ) {
        let released_clip = content_clip.filter(|_| child.escapes_context_clip);
        if let Some(released_clip) = released_clip {
            released_clip.step_out(scene);
        }
        let clip_rect = released_clip.map_or(clip_rect, ContentClip::outermost_unclipped_rect);

        let pos = kurbo::Vec2 {
            x: child.position.x as f64 * self.scale,
            y: child.position.y as f64 * self.scale,
        };
        let clip = child.clip.map(|clip| {
            Rect::new(
                clip.left as f64 * self.scale,
                clip.top as f64 * self.scale,
                clip.right as f64 * self.scale,
                clip.bottom as f64 * self.scale,
            )
        });
        // A descendant can step out only of clip layers still open directly around it.
        let open_clip = content_clip.filter(|_| released_clip.is_none() && clip.is_none());
        self.layer_manager.maybe_with_layer(
            scene,
            clip.is_some(),
            1.0,
            parent_style_transform,
            &clip.unwrap_or(Rect::ZERO),
            None,
            None,
            |scene| {
                self.render_node(
                    scene,
                    child.node_id,
                    parent_style_transform.pre_translate(pos),
                    clip_rect,
                    open_clip,
                )
            },
        );

        if let Some(released_clip) = released_clip {
            released_clip.step_back_in(scene);
        }
    }

    #[cfg(feature = "svg")]
    fn draw_svg(&self, scene: &mut impl PaintScene) {
        use style::properties::generated::longhands::object_fit::computed_value::T as ObjectFit;

        let Some(svg) = self.svg else {
            return;
        };

        let width = self.frame.content_box.width() as u32;
        let height = self.frame.content_box.height() as u32;
        let svg_size = svg.size();

        let x = self.frame.content_box.origin().x;
        let y = self.frame.content_box.origin().y;

        // let object_fit = self.style.clone_object_fit();
        let object_position = self.style.clone_object_position();

        // Apply object-fit algorithm
        let container_size = taffy::Size {
            width: width as f32,
            height: height as f32,
        };
        let object_size = taffy::Size {
            width: svg_size.width(),
            height: svg_size.height(),
        };
        let paint_size = compute_object_fit(container_size, Some(object_size), ObjectFit::Contain);

        // Compute object-position
        let x_offset = object_position.horizontal.resolve(
            CSSPixelLength::new(container_size.width - paint_size.width) / self.scale as f32,
        ) * self.scale as f32;
        let y_offset = object_position.vertical.resolve(
            CSSPixelLength::new(container_size.height - paint_size.height) / self.scale as f32,
        ) * self.scale as f32;
        let x = x + x_offset.px() as f64;
        let y = y + y_offset.px() as f64;

        let x_scale = paint_size.width as f64 / object_size.width as f64;
        let y_scale = paint_size.height as f64 / object_size.height as f64;

        let transform = self
            .transform
            .pre_scale_non_uniform(x_scale, y_scale)
            .then_translate(Vec2 { x, y });

        crate::svg::draw_svg_tree(scene, svg, transform);
    }

    fn draw_image(&self, scene: &mut impl PaintScene) {
        if let Some(image) = self.element.raster_image_data() {
            let width = self.frame.content_box.width() as u32;
            let height = self.frame.content_box.height() as u32;
            let x = self.frame.content_box.origin().x;
            let y = self.frame.content_box.origin().y;

            let object_fit = self.style.clone_object_fit();
            let object_position = self.style.clone_object_position();
            let image_rendering = self.style.clone_image_rendering();
            let quality = to_image_quality(image_rendering);
            let image_orientation = self.style.clone_image_orientation();

            // Apply object-fit algorithm
            let container_size = taffy::Size {
                width: width as f32,
                height: height as f32,
            };
            let (natural_width, natural_height) = image.displayed_size(image_orientation);
            let object_size = taffy::Size {
                width: natural_width as f32,
                height: natural_height as f32,
            };
            let paint_size = compute_object_fit(container_size, Some(object_size), object_fit);

            // Compute object-position
            let x_offset = object_position.horizontal.resolve(
                CSSPixelLength::new(container_size.width - paint_size.width) / self.scale as f32,
            ) * self.scale as f32;
            let y_offset = object_position.vertical.resolve(
                CSSPixelLength::new(container_size.height - paint_size.height) / self.scale as f32,
            ) * self.scale as f32;
            let x = x + x_offset.px() as f64;
            let y = y + y_offset.px() as f64;

            let x_scale = paint_size.width as f64 / object_size.width as f64;
            let y_scale = paint_size.height as f64 / object_size.height as f64;
            let transform = self
                .transform
                .pre_translate(Vec2 { x, y })
                .pre_scale_non_uniform(x_scale, y_scale)
                * image.display_transform(image_orientation);

            scene.draw_image(to_peniko_image(image, quality).as_ref(), transform);
        }
    }

    /// Draw the inline boxes and text of one group of an inline root, `None` for what lies
    /// in no group, then the groups inside it.
    fn draw_inline_pass(
        &self,
        scene: &mut impl PaintScene,
        pass: &InlinePass<'_, '_>,
        group: Option<usize>,
    ) {
        let InlinePass {
            text,
            boxes,
            grouped,
            line_local,
            clip_rect,
            content_clip,
        } = *pass;
        let text_layout = text.layout;
        let first_line = text.first_line;
        let vertical_flow = text.vertical_flow;
        let line_transform = |line: &parley::Line<'_, TextBrush>| self.transform * line_local(line);
        // A `background-clip: text` mask holds the text alone
        let is_mask = self.context.draw_text_context.borrow().is_mask;

        // Inline boxes' decorations, behind the text and selection highlight
        if !is_mask {
            self.draw_inline_backgrounds(scene, text, boxes, group);
        }

        // Render text selection highlight (if any) using cached selection ranges
        let selection = self.context.selection_ranges.get(&self.node.id);
        if let Some(&(sel_start, sel_end)) = selection.filter(|_| !is_mask && group.is_none()) {
            crate::text::draw_text_selection(
                scene,
                &text_layout.layout,
                &line_transform,
                sel_start,
                sel_end,
            );
        }

        // `None` draws every run; an empty list draws none
        let nodes = boxes.nodes_in(group);
        if nodes.is_none_or(|nodes| !nodes.is_empty()) {
            let nodes: HashSet<NodeId> = nodes.unwrap_or_default().iter().copied().collect();
            let line_range = boxes.lines_in(group, text_layout.layout.len());
            let lines = || {
                line_range
                    .clone()
                    .filter_map(|index| Some((index, text_layout.layout.get(index)?)))
            };
            let mut draw_text_context = self.context.draw_text_context.borrow_mut();
            if let Some(cuts) = text.cuts {
                draw_text_context.cuts.clone_from(cuts);
            }

            // Shadows of all the text, under all of it
            if !is_mask {
                crate::text_shadow::draw_text_shadows(
                    scene,
                    self.context.dom,
                    lines().map(|(_, line)| line),
                    self.transform,
                    self.scale,
                    |shadow, shadowed| {
                        let shadowed: Vec<NodeId> = shadowed
                            .iter()
                            .copied()
                            .filter(|node| nodes.is_empty() || nodes.contains(node))
                            .collect();
                        if shadowed.is_empty() {
                            return;
                        }
                        let line_transform = line_local;
                        draw_text_context.only_nodes.extend(&shadowed);
                        crate::text::stroke_text(
                            shadow,
                            lines(),
                            self.context.dom,
                            line_transform,
                            self.scale,
                            self.node.id,
                            first_line,
                            &mut draw_text_context,
                            vertical_flow,
                        );
                        crate::text_marks::draw_line_hyphens(
                            shadow,
                            text_layout,
                            self.context.dom,
                            line_transform,
                            self.scale,
                            line_range.clone(),
                            &draw_text_context.only_nodes,
                            &draw_text_context.cuts,
                        );
                        crate::text_marks::draw_emphasis_marks(
                            shadow,
                            text_layout,
                            self.context.dom,
                            line_transform,
                            self.scale,
                            line_range.clone(),
                            &draw_text_context.only_nodes,
                            &draw_text_context.cuts,
                        );
                        draw_text_context.only_nodes.clear();
                    },
                );
            }

            // Render text
            draw_text_context.only_nodes.extend(&nodes);
            crate::text::stroke_text(
                scene,
                lines(),
                self.context.dom,
                &line_transform,
                self.scale,
                self.node.id,
                first_line,
                &mut draw_text_context,
                vertical_flow,
            );
            crate::text_marks::draw_line_hyphens(
                scene,
                text_layout,
                self.context.dom,
                &line_transform,
                self.scale,
                line_range.clone(),
                &draw_text_context.only_nodes,
                &draw_text_context.cuts,
            );
            crate::text_marks::draw_emphasis_marks(
                scene,
                text_layout,
                self.context.dom,
                &line_transform,
                self.scale,
                line_range.clone(),
                &draw_text_context.only_nodes,
                &draw_text_context.cuts,
            );
            draw_text_context.only_nodes.clear();
            draw_text_context.cuts.clear();
        }

        if !is_mask {
            self.draw_inline_outlines(scene, text, boxes, group);
        }

        for &child in boxes.groups_in(group) {
            let Some(layers) = self.push_inline_group(scene, text, boxes, child) else {
                continue;
            };
            self.draw_inline_pass(scene, pass, Some(child));
            let first = grouped.partition_point(|&(_, group)| group < child);
            for &(id, _) in grouped[first..].iter().take_while(|&&(_, g)| g == child) {
                self.context.hidden_boxes.borrow_mut().remove(&id);
                self.render_node(scene, id, self.transform, clip_rect, content_clip);
                self.context.hidden_boxes.borrow_mut().insert(id);
            }
            self.pop_inline_group(scene, layers);
        }
    }

    #[cfg(feature = "custom-widget")]
    fn draw_custom_widget(&self, scene: &mut impl PaintScene) {
        if let Some(widget_scene) = self.custom_widget_scene {
            let x = self.frame.content_box.origin().x;
            let y = self.frame.content_box.origin().y;
            let transform = self.transform.then_translate(Vec2 { x, y });

            // TODO: eliminate clone
            scene.append_scene(widget_scene.clone(), transform);
        }
    }

    fn draw_sub_document(&self, scene: &mut impl PaintScene) {
        if let Some(sub_doc) = self.element.sub_doc_data().map(|doc| doc.inner()) {
            let scale = self.scale;
            let width = self.frame.content_box.width() as u32;
            let height = self.frame.content_box.height() as u32;

            // TODO: Support arbitrary transforms of subdocuments
            let translation = self.transform.translation();
            let initial_x = translation.x + self.frame.content_box.origin().x;
            let initial_y = translation.y + self.frame.content_box.origin().y;
            // let transform = self.transform.then_translate(Vec2 { x, y });

            let painter = BlitzDomPainter::new(
                &sub_doc,
                scale,
                width,
                height,
                initial_x,
                initial_y,
                self.custom_widget_scenes,
            );
            painter.paint_scene(scene);
        }
    }

    fn stroke_devtools(&self, scene: &mut impl PaintScene) {
        if self.devtools.show_layout {
            let shape = &self.frame.border_box;
            let stroke = Stroke::new(self.scale);

            let stroke_color = match self.node.style().display {
                taffy::Display::Block | taffy::Display::FlowRoot => {
                    Color::new([1.0, 0.0, 0.0, 1.0])
                }
                taffy::Display::Flex => Color::new([0.0, 1.0, 0.0, 1.0]),
                taffy::Display::Grid => Color::new([0.0, 0.0, 1.0, 1.0]),
                taffy::Display::None => Color::new([0.0, 0.0, 1.0, 1.0]),
            };

            scene.stroke(&stroke, self.transform, stroke_color, None, &shape);
        }
    }
}
impl<'dom, 'a> std::ops::Deref for ElementCx<'dom, 'a> {
    type Target = BlitzDomPainter<'dom, 'a>;
    fn deref(&self) -> &Self::Target {
        self.context
    }
}

fn insets_from_taffy_rect(input: taffy::Rect<f64>) -> Insets {
    Insets {
        x0: input.left,
        y0: input.top,
        x1: input.right,
        y1: input.bottom,
    }
}

/// Convert Stylo and Taffy types into Kurbo types. `border_box` is the box's origin and
/// size when they are not the layout's.
fn create_css_rect(
    style: &ComputedValues,
    layout: &Layout,
    border_box: Option<(taffy::Point<f32>, taffy::Size<f32>)>,
    scale: f64,
) -> CssBox {
    let (origin, size) = border_box.unwrap_or((taffy::Point::ZERO, layout.size));
    // Resolve and rescale
    // We have to scale since document pixels are not same same as rendered pixels
    let width: f64 = size.width as f64;
    let height: f64 = size.height as f64;
    let (x, y) = (origin.x as f64 * scale, origin.y as f64 * scale);
    let border_box = Rect::new(x, y, x + width * scale, y + height * scale);
    let border = insets_from_taffy_rect(layout.border.map(|p| p as f64 * scale));
    let padding = insets_from_taffy_rect(layout.padding.map(|p| p as f64 * scale));
    let outline_width = style.get_outline().outline_width.0.to_f64_px() * scale;

    // Resolve the radii to a length. need to downscale since the radii are in document pixels
    let resolve_w = CSSPixelLength::new(width as _);
    let resolve_h = CSSPixelLength::new(height as _);
    let resolve_radii = |radius: &BorderCornerRadius| -> Vec2 {
        Vec2 {
            x: scale * radius.0.width.0.resolve(resolve_w).px() as f64,
            y: scale * radius.0.height.0.resolve(resolve_h).px() as f64,
        }
    };
    let s_border = style.get_border();
    let border_radii = NonUniformRoundedRectRadii {
        top_left: resolve_radii(&s_border.border_top_left_radius),
        top_right: resolve_radii(&s_border.border_top_right_radius),
        bottom_right: resolve_radii(&s_border.border_bottom_right_radius),
        bottom_left: resolve_radii(&s_border.border_bottom_left_radius),
    };

    CssBox::new(border_box, border, padding, outline_width, border_radii)
}
