use super::made_images::Kind;
use super::text_clip::TextClip;
use super::{ElementCx, PhysicalTracks, to_image_quality, to_peniko_image};
use crate::color::{Color, ToColorColor};
use crate::gradient::to_peniko_gradient;
use crate::layers::{ISOLATION_ALPHA, background_blend_mode};
use anyrender::PaintScene;
use blitz_dom::node::{ImageData, ImageResourceData, SliceKey, SpecialElementData};
use kurbo::{self, Affine, BezPath, Point, Rect, Shape, Size, Vec2};
use peniko::{self, BlendMode, Fill};
use style::{
    properties::{
        generated::longhands::{
            background_attachment::single_value::computed_value::T as StyloBackgroundAttachment,
            background_clip::single_value::computed_value::T as StyloBackgroundClip,
            background_origin::single_value::computed_value::T as StyloBackgroundOrigin,
            mask_origin::single_value::computed_value::T as StyloMaskOrigin,
        },
        style_structs::{Background, SVG},
    },
    values::{
        computed::{
            BackgroundRepeat, Gradient as StyloGradient, Image as ComputedImage, LengthPercentage,
            background::BackgroundSize,
        },
        generics::image::GenericImage,
        specified::background::BackgroundRepeatKeyword,
    },
};

#[cfg(feature = "tracing")]
use tracing::warn;

mod pattern;
use pattern::{GradientTile, Period, RasterTile, Tile};

/// Background tiles one paint fills one by one; layers past it repeat a pattern
const MAX_TILE_FILLS: u64 = 1 << 14;
/// A layer of this few visible tiles is filled tile by tile even past the budget
const FEW_TILES: u64 = 16;
/// Device px past the viewport whose tiles are drawn, for a blur to bring into view
const CULL_MARGIN: f64 = 128.0;

/// A box from the CSS box model. Abstracts over the (structurally identical)
/// computed value types of the `background-clip`/`background-origin` and
/// `mask-clip`/`mask-origin` properties.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(clippy::enum_variant_names)] // The variants are named after the CSS keywords
pub(super) enum BoxModelBox {
    BorderBox,
    PaddingBox,
    ContentBox,
    /// `mask-clip: no-clip`: the mask painting area is not clipped to a box.
    NoClip,
}

// Also covers MaskClip as the type is the same. The SVG geometry boxes are mask-only
// values; an element with a CSS layout box uses the content box for `fill-box` and the
// border box for `stroke-box` and `view-box` (css-masking-1, `mask-clip` and `mask-origin`).
impl From<StyloBackgroundClip> for BoxModelBox {
    fn from(value: StyloBackgroundClip) -> Self {
        match value {
            StyloBackgroundClip::BorderBox
            | StyloBackgroundClip::StrokeBox
            | StyloBackgroundClip::ViewBox => Self::BorderBox,
            StyloBackgroundClip::PaddingBox => Self::PaddingBox,
            StyloBackgroundClip::ContentBox | StyloBackgroundClip::FillBox => Self::ContentBox,
            StyloBackgroundClip::NoClip => Self::NoClip,

            // TODO: support BorderArea
            StyloBackgroundClip::BorderArea => Self::BorderBox,
            // The text mask applies inside the border box (`text_clip.rs`)
            StyloBackgroundClip::Text => Self::BorderBox,
        }
    }
}

impl From<StyloBackgroundOrigin> for BoxModelBox {
    fn from(value: StyloBackgroundOrigin) -> Self {
        match value {
            StyloBackgroundOrigin::BorderBox => Self::BorderBox,
            StyloBackgroundOrigin::PaddingBox => Self::PaddingBox,
            StyloBackgroundOrigin::ContentBox => Self::ContentBox,
        }
    }
}

impl From<StyloMaskOrigin> for BoxModelBox {
    fn from(value: StyloMaskOrigin) -> Self {
        match value {
            StyloMaskOrigin::BorderBox | StyloMaskOrigin::StrokeBox | StyloMaskOrigin::ViewBox => {
                Self::BorderBox
            }
            StyloMaskOrigin::PaddingBox => Self::PaddingBox,
            StyloMaskOrigin::ContentBox | StyloMaskOrigin::FillBox => Self::ContentBox,
        }
    }
}

/// The styles and image data for a single layer of a CSS image layer list
/// (`background-image` or `mask-image`). The `background-*` and `mask-*`
/// properties share computed value types, which allows the layer painting code
/// to be shared.
pub(super) struct ImageLayerStyles<'a> {
    /// The computed value of the `background-image`/`mask-image` layer
    pub stylo_image: &'a ComputedImage,
    /// The loaded image resource if `stylo_image` is a `url()` image
    pub image_data: Option<&'a ImageResourceData>,
    pub position_x: &'a LengthPercentage,
    pub position_y: &'a LengthPercentage,
    pub repeat: &'a BackgroundRepeat,
    pub size: &'a BackgroundSize,
    pub clip: BoxModelBox,
    pub origin: BoxModelBox,
    pub attachment: StyloBackgroundAttachment,
}

impl<'a> ImageLayerStyles<'a> {
    pub(super) fn from_background(
        bg_styles: &'a Background,
        image_data: &'a [Option<ImageResourceData>],
        idx: usize,
    ) -> Self {
        Self {
            stylo_image: &bg_styles.background_image.0[idx],
            image_data: image_data.get(idx).and_then(Option::as_ref),
            position_x: get_cyclic(&bg_styles.background_position_x.0, idx),
            position_y: get_cyclic(&bg_styles.background_position_y.0, idx),
            repeat: get_cyclic(&bg_styles.background_repeat.0, idx),
            size: get_cyclic(&bg_styles.background_size.0, idx),
            clip: (*get_cyclic(&bg_styles.background_clip.0, idx)).into(),
            origin: (*get_cyclic(&bg_styles.background_origin.0, idx)).into(),
            attachment: *get_cyclic(&bg_styles.background_attachment.0, idx),
        }
    }

    pub(super) fn from_svg(
        svg_styles: &'a SVG,
        image_data: &'a [Option<ImageResourceData>],
        idx: usize,
    ) -> Self {
        Self {
            stylo_image: &svg_styles.mask_image.0[idx],
            image_data: image_data.get(idx).and_then(Option::as_ref),
            position_x: get_cyclic(&svg_styles.mask_position_x.0, idx),
            position_y: get_cyclic(&svg_styles.mask_position_y.0, idx),
            repeat: get_cyclic(&svg_styles.mask_repeat.0, idx),
            size: get_cyclic(&svg_styles.mask_size.0, idx),
            clip: (*get_cyclic(&svg_styles.mask_clip.0, idx)).into(),
            origin: (*get_cyclic(&svg_styles.mask_origin.0, idx)).into(),
            // There is no `mask-attachment` property
            attachment: StyloBackgroundAttachment::Scroll,
        }
    }
}

impl ElementCx<'_, '_> {
    pub(super) fn draw_background(&self, scene: &mut impl PaintScene) {
        self.draw_background_clipped(scene, TextClip::default());
    }

    /// [`Self::draw_background`] with the group that `background-clip: text` opens.
    pub(super) fn draw_background_clipped(
        &self,
        scene: &mut impl PaintScene,
        mut text_clip: TextClip,
    ) {
        let bg_styles = &self.style.get_background();
        let image_data = &self.element.background_images;
        let layer_count = bg_styles.background_image.0.len();

        // The background color is clipped by the clip of the last layer in the list
        let background_clip: BoxModelBox =
            (*get_cyclic(&bg_styles.background_clip.0, layer_count - 1)).into();
        let background_clip_path = self.box_path(background_clip);

        // Background layers blend with each other and the colour only, never the backdrop
        let blends = &bg_styles.background_blend_mode.0;
        let isolated = (0..layer_count).any(|idx| {
            background_blend_mode(*get_cyclic(blends, idx)).is_some()
                && !matches!(bg_styles.background_image.0[idx], GenericImage::None)
        }) && self.context.layer_manager.maybe_push_blend_layer(
            scene,
            BlendMode::default(),
            ISOLATION_ALPHA,
            self.transform,
            &self.frame.border_box_path(),
        );

        // `Some` for a layer clipped to the text, `true` when it scrolls with the content
        let text_clipped = |idx: usize| {
            (*get_cyclic(&bg_styles.background_clip.0, idx) == StyloBackgroundClip::Text).then(
                || {
                    let layer = ImageLayerStyles::from_background(bg_styles, image_data, idx);
                    self.local_scroll_area(&layer).is_some()
                },
            )
        };

        // Draw background color (if any)
        let color_clip = text_clipped(layer_count - 1);
        if color_clip.is_some() && self.bg_color() != Color::TRANSPARENT {
            self.set_text_clip(scene, &mut text_clip, color_clip);
        }
        self.draw_solid_bg(scene, &background_clip_path);

        for idx in (0..layer_count).rev() {
            let layer = ImageLayerStyles::from_background(bg_styles, image_data, idx);
            if layer_paints_nothing(&layer) {
                continue;
            }
            let background_clip_path = match self.local_scroll_area(&layer) {
                Some(area) => self.local_clip_path(area, layer.clip),
                None => self.box_path(layer.clip),
            };
            self.set_text_clip(scene, &mut text_clip, text_clipped(idx));

            let blend = background_blend_mode(*get_cyclic(blends, idx)).filter(|_| isolated);
            let pushed = match blend {
                Some(blend) => self.context.layer_manager.maybe_push_blend_layer(
                    scene,
                    blend,
                    1.0,
                    self.transform,
                    &background_clip_path,
                ),
                None => self.context.layer_manager.maybe_push_layer(
                    scene,
                    true,
                    1.0,
                    self.transform,
                    &background_clip_path,
                    None,
                    None,
                ),
            };
            self.draw_image_layer(scene, &layer);
            self.context.layer_manager.maybe_pop_layer(scene, pushed);
        }
        self.set_text_clip(scene, &mut text_clip, None);
        self.context.layer_manager.maybe_pop_layer(scene, isolated);
    }

    /// The path of the given CSS box model box for this element
    pub(super) fn box_path(&self, css_box: BoxModelBox) -> BezPath {
        match css_box {
            BoxModelBox::BorderBox => self.frame.border_box_path(),
            BoxModelBox::PaddingBox => self.frame.padding_box_path(),
            BoxModelBox::ContentBox => self.frame.content_box_path(),
            BoxModelBox::NoClip => self.unclipped_mask_area().to_path(0.1),
        }
    }

    /// The rect of the given CSS box model box for this element
    fn box_rect(&self, css_box: BoxModelBox) -> Rect {
        match css_box {
            BoxModelBox::BorderBox => self.frame.border_box,
            BoxModelBox::PaddingBox => self.frame.padding_box,
            BoxModelBox::ContentBox => self.frame.content_box,
            BoxModelBox::NoClip => self.unclipped_mask_area(),
        }
    }

    /// Where an unclipped (`mask-clip: no-clip`) mask layer can show anything: the border
    /// box and everything the element and its descendants paint outside it.
    pub(super) fn unclipped_mask_area(&self) -> Rect {
        self.frame
            .border_box
            .union(*self.node.scrollable_overflow())
    }

    /// Draw a single layer of a CSS image layer list (`background-image` or `mask-image`)
    pub(super) fn draw_image_layer(&self, scene: &mut impl PaintScene, layer: &ImageLayerStyles) {
        match layer.stylo_image {
            GenericImage::None => {
                // Do nothing
            }
            GenericImage::Gradient(gradient) => self.draw_gradient_layer(scene, gradient, layer),
            GenericImage::Url(_) => {
                self.draw_raster_image_layer(scene, layer);
                #[cfg(feature = "svg")]
                self.draw_svg_image_layer(scene, layer);
            }
            GenericImage::LightDark(_) => {
                #[cfg(feature = "tracing")]
                warn!("Implement image layer drawing for ImageLightDark")
            }
            GenericImage::PaintWorklet(_) => {
                #[cfg(feature = "tracing")]
                warn!("Implement image layer drawing for Image::PaintWorklet")
            }
            GenericImage::CrossFade(_) => {
                #[cfg(feature = "tracing")]
                warn!("Implement image layer drawing for Image::CrossFade")
            }
            GenericImage::Image(_) => {
                #[cfg(feature = "tracing")]
                warn!("Implement image layer drawing for Image::Image")
            }
            GenericImage::ImageSet(_) => {
                #[cfg(feature = "tracing")]
                warn!("Implement image layer drawing for Image::ImageSet")
            }
        }
    }

    /// Fill the rows' backgrounds under `transform`, the table grid box's: those in their
    /// place in the grid, or, with `is_stuck`, those `position: sticky` moved out of it.
    pub(super) fn draw_table_row_backgrounds(
        &self,
        scene: &mut impl PaintScene,
        transform: Affine,
        is_stuck: bool,
    ) {
        let SpecialElementData::TableRoot(table) = &self.element.special_data else {
            return;
        };
        // Collapsed rows run between the outer grid lines, under the borders
        let collapsed = self.collapsed_grid();

        let Some(grid_info) = &mut *table.computed_grid_info.borrow_mut() else {
            return;
        };

        let cols = PhysicalTracks::from_tracks(&grid_info.columns);
        let inner_width = cols.span() as f64;

        let rows = PhysicalTracks::from_tracks(&grid_info.rows);
        // Track positions start inside the spacing around the grid, as the cells do
        let left = cols.origin() as f64;
        for (index, (row, row_position)) in table.rows.iter().zip(rows.iter()).enumerate() {
            let shift = table.sticky.borrow().rows.get(index).copied();
            let shift = shift.filter(|&shift| shift != taffy::Point::ZERO);
            if shift.is_some() != is_stuck {
                continue;
            }
            let row_node = &self.context.dom.get_node(row.node_id).unwrap();
            let Some(style) = row_node.primary_styles() else {
                continue;
            };

            let y = row_position.start as f64;
            let height = (row_position.end - row_position.start) as f64;
            let shape = match &collapsed {
                Some(grid) => grid.place(Rect::new(
                    grid.columns[0],
                    grid.rows[index],
                    grid.columns[grid.columns.len() - 1],
                    grid.rows[index + 1],
                )),
                None => {
                    Rect::new(left, y, left + inner_width, y + height).scale_from_origin(self.scale)
                }
            };

            let current_color = style.clone_color();
            let background_color = &style.get_background().background_color;
            let bg_color = background_color
                .resolve_to_absolute(&current_color)
                .as_srgb_color();

            if bg_color != Color::TRANSPARENT {
                // Fill the color
                let transform = shift.map_or(transform, |shift| {
                    let shift = Vec2::new(shift.x.into(), shift.y.into()) * self.scale;
                    transform * Affine::translate(shift)
                });
                scene.fill(Fill::NonZero, transform, bg_color, None, &shape);
            }
        }
    }

    fn bg_color(&self) -> Color {
        self.style
            .get_background()
            .background_color
            .resolve_to_absolute(&self.style.clone_color())
            .as_srgb_color()
    }

    fn draw_solid_bg(&self, scene: &mut impl PaintScene, shape: &BezPath) {
        let bg_color = self.bg_color();

        if bg_color != Color::TRANSPARENT {
            // Fill the color
            scene.fill(Fill::NonZero, self.transform, bg_color, None, shape);
        }
    }

    /// Whether the layer is positioned against the viewport
    /// (`background-attachment: fixed`) rather than the element's origin box.
    /// `fixed` behaves as `scroll` on elements affected by a CSS transform
    /// (the transformed element acts as the layer's containing block).
    fn layer_is_fixed(&self, layer: &ImageLayerStyles) -> bool {
        layer.attachment == StyloBackgroundAttachment::Fixed && !self.is_transformed()
    }

    /// The scrollable area a `background-attachment: local` layer is laid out in
    /// (css-backgrounds-3 §3.5): the padding box grown by the scrollable overflow and
    /// moved by the scroll offset, so the layer scrolls with the content. `None` unless
    /// the layer is `local` on a scroll container; elsewhere `local` acts as `scroll`.
    fn local_scroll_area(&self, layer: &ImageLayerStyles) -> Option<Rect> {
        if layer.attachment != StyloBackgroundAttachment::Local
            || !(self.style.clone_overflow_x().is_scrollable()
                || self.style.clone_overflow_y().is_scrollable())
        {
            return None;
        }
        let layout = self.node.final_layout();
        let scroll = self.node.scroll_offset();
        let padding_box = self.frame.padding_box;
        Some(Rect::from_origin_size(
            (
                padding_box.x0 - scroll.x * self.scale,
                padding_box.y0 - scroll.y * self.scale,
            ),
            (
                padding_box.width() + layout.scroll_width() as f64 * self.scale,
                padding_box.height() + layout.scroll_height() as f64 * self.scale,
            ),
        ))
    }

    /// The `css_box` of a `local` layer's scrollable `area`. The area holds no border, so
    /// `border-box` is its padding box, as the spec allows for scroll containers.
    fn local_box_rect(&self, area: Rect, css_box: BoxModelBox) -> Rect {
        match css_box {
            // `no-clip` is a mask value, and only background layers are `local`.
            BoxModelBox::BorderBox | BoxModelBox::PaddingBox | BoxModelBox::NoClip => area,
            BoxModelBox::ContentBox => {
                let (padding, content) = (self.frame.padding_box, self.frame.content_box);
                Rect::new(
                    area.x0 + (content.x0 - padding.x0),
                    area.y0 + (content.y0 - padding.y0),
                    area.x1 - (padding.x1 - content.x1),
                    area.y1 - (padding.y1 - content.y1),
                )
            }
        }
    }

    /// A `local` layer's clip: the scrollport (the padding box), narrowed to the scrolled
    /// content box for `content-box`.
    fn local_clip_path(&self, area: Rect, clip: BoxModelBox) -> BezPath {
        match clip {
            BoxModelBox::BorderBox | BoxModelBox::PaddingBox | BoxModelBox::NoClip => {
                self.frame.padding_box_path()
            }
            BoxModelBox::ContentBox => self
                .local_box_rect(area, clip)
                .intersect(self.frame.padding_box)
                .to_path(0.1),
        }
    }

    /// The layer's background positioning area and the transform from its coordinate
    /// space to the scene.
    fn positioning_area(&self, layer: &ImageLayerStyles) -> (Rect, Affine) {
        if self.layer_is_fixed(layer) {
            self.fixed_positioning_area()
        } else if let Some(area) = self.local_scroll_area(layer) {
            (self.local_box_rect(area, layer.origin), self.transform)
        } else {
            (self.box_rect(layer.origin), self.transform)
        }
    }

    /// The background positioning area and the transform from its coordinate
    /// space to the scene for a fixed layer: the viewport, unaffected by any
    /// scrolling.
    fn fixed_positioning_area(&self) -> (Rect, Affine) {
        let viewport_rect = Rect::new(
            0.0,
            0.0,
            self.context.width as f64,
            self.context.height as f64,
        );
        let transform = Affine::translate((self.context.initial_x, self.context.initial_y));
        (viewport_rect, transform)
    }

    /// Whether this element or any of its ancestors has a CSS transform
    ///
    /// TODO: this misses transformed elements whose resolved transform is the
    /// identity (e.g. `transform: translate(0)`), and elements with
    /// `will-change: transform`, both of which should also degrade `fixed`
    /// to `scroll` (see WPT css/css-transforms/transform-fixed-bg-005/008)
    fn is_transformed(&self) -> bool {
        let mut current = Some(self.node.id);
        while let Some(node) = current.and_then(|id| self.context.dom.get_node(id)) {
            if node.transform().is_some() {
                return true;
            }
            current = node.parent;
        }
        false
    }

    #[cfg(feature = "svg")]
    fn draw_svg_image_layer(&self, scene: &mut impl PaintScene, layer: &ImageLayerStyles) {
        use kurbo::Affine;

        let Some(bg_image) = layer.image_data else {
            return;
        };
        let ImageData::Svg(svg) = &bg_image.image else {
            return;
        };

        // A zero-sized `viewBox` disables rendering of the SVG
        if svg.intrinsic_dimensions.degenerate_view_box {
            return;
        }

        let (origin_rect, base_transform) = self.positioning_area(layer);

        let frame_w = (origin_rect.width() / self.scale) as f32;
        let frame_h = (origin_rect.height() / self.scale) as f32;

        let svg_size = svg.tree.size();

        // Size the SVG per the CSS default sizing algorithm
        // (https://drafts.csswg.org/css-images/#default-sizing). An SVG image
        // may lack an intrinsic width, height, and/or aspect ratio, so each is
        // passed separately (usvg's resolved `Tree::size` is only used as the
        // source coordinate space of the rendered tree).
        let intrinsic_width = svg.intrinsic_width().filter(|w| w.is_finite() && *w > 0.0);
        let intrinsic_height = svg.intrinsic_height().filter(|h| h.is_finite() && *h > 0.0);
        let aspect_ratio = match (intrinsic_width, intrinsic_height) {
            (Some(w), Some(h)) => Some(w / h),
            _ => svg.viewbox_aspect_ratio(),
        }
        .filter(|r| r.is_finite() && *r > 0.0);

        let bg_size = compute_layer_size(
            layer,
            frame_w,
            frame_h,
            BackgroundSizeComputeMode::Intrinsic {
                width: intrinsic_width,
                height: intrinsic_height,
                ratio: aspect_ratio,
            },
        );

        if bg_size.width <= 0.0 || bg_size.height <= 0.0 {
            return;
        }

        let x_ratio = (bg_size.width / svg_size.width() as f64) * self.scale;
        let y_ratio = (bg_size.height / svg_size.height() as f64) * self.scale;

        let bg_pos = compute_layer_position(
            layer,
            frame_w - bg_size.width as f32,
            frame_h - bg_size.height as f32,
        );

        let transform = base_transform
            * kurbo::Affine::translate((
                origin_rect.x0 + bg_pos.x * self.scale,
                origin_rect.y0 + bg_pos.y * self.scale,
            ))
            * Affine::scale_non_uniform(x_ratio, y_ratio);

        crate::svg::draw_svg_tree(scene, &svg.tree, transform);
    }

    fn draw_raster_image_layer(&self, scene: &mut impl PaintScene, layer: &ImageLayerStyles) {
        let Some(bg_image) = layer.image_data else {
            return;
        };
        let ImageData::Raster(image_data) = &bg_image.image else {
            return;
        };

        let image_rendering = self.style.clone_image_rendering();
        let quality = to_image_quality(image_rendering);

        let (origin_rect, base_transform) = self.positioning_area(layer);

        let image_width = image_data.width as f64;
        let image_height = image_data.height as f64;

        let (bg_pos, bg_size) = compute_layer_position_and_size(
            layer,
            origin_rect.width() / self.scale,
            origin_rect.height() / self.scale,
            BackgroundSizeComputeMode::Size(image_width as f32, image_height as f32),
        );

        let bg_pos = (bg_pos.to_vec2() * self.scale).to_point();
        let bg_size = bg_size * self.scale;
        if !is_paintable(bg_size) {
            return;
        }

        let x_ratio = bg_size.width / image_width;
        let y_ratio = bg_size.height / image_height;

        let BackgroundRepeat(repeat_x, repeat_y) = layer.repeat;

        let x = raster_axis_tiling(
            *repeat_x,
            origin_rect.x0,
            origin_rect.width(),
            bg_pos.x,
            bg_size.width,
            image_width,
            x_ratio,
        );
        let y = raster_axis_tiling(
            *repeat_y,
            origin_rect.y0,
            origin_rect.height(),
            bg_pos.y,
            bg_size.height,
            image_height,
            y_ratio,
        );

        let tiling = Tiling {
            transform: base_transform,
            x,
            y,
            unit: (x_ratio, y_ratio),
            size: bg_size,
        };
        self.draw_tiles(
            scene,
            &tiling,
            self.tiled_area(layer),
            anyrender::PaintRef::Image(to_peniko_image(image_data, quality).as_ref()),
            None,
            || RasterTile(image_data),
        );
    }

    /// The layer's clip box, in the coordinate space of its positioning area
    fn tiled_area(&self, layer: &ImageLayerStyles) -> Rect {
        if self.layer_is_fixed(layer) {
            self.fixed_positioning_area().0
        } else if let Some(area) = self.local_scroll_area(layer) {
            self.local_box_rect(area, layer.clip)
        } else {
            self.box_rect(layer.clip)
        }
    }

    /// Fill the tiles of a layer which can show in `clip`, or their pattern once where
    /// they are too many.
    fn draw_tiles<T: Tile>(
        &self,
        scene: &mut impl PaintScene,
        tiling: &Tiling,
        clip: Rect,
        brush: anyrender::PaintRef<'_>,
        brush_transform: Option<Affine>,
        tile: impl FnOnce() -> T,
    ) {
        let Tiling {
            transform,
            x,
            y,
            unit,
            size,
        } = *tiling;
        let screen = Rect::new(
            0.0,
            0.0,
            f64::from(self.context.width),
            f64::from(self.context.height),
        )
        .inflate(CULL_MARGIN, CULL_MARGIN)
            + Vec2::new(self.context.initial_x, self.context.initial_y);
        let visible = transform.inverse().transform_rect_bbox(screen);
        // A collapsed transform has no inverse
        let visible = if visible.is_finite() {
            visible.intersect(clip)
        } else {
            clip
        };

        let drawn = Size::new(x.rect_len * unit.0, y.rect_len * unit.1);
        let columns = x.shown(drawn.width, visible.x0, visible.x1);
        let rows = y.shown(drawn.height, visible.y0, visible.y1);
        let count = columns.len() as u64 * rows.len() as u64;
        let filled = self.context.tiles.get();
        if count > FEW_TILES && filled.saturating_add(count) > MAX_TILE_FILLS {
            self.context.tiles.set(filled.saturating_add(1));
            let [a, b, c, d, _, _] = transform.as_coeffs();
            let period = Period {
                size: Size::new(x.period(size.width), y.period(size.height)),
                tile: size,
                scale: (a.hypot(b), c.hypot(d)),
            };
            let origin = Point::new(x.translate, y.translate);
            let covered =
                Rect::from_origin_size(origin, (x.extent(drawn.width), y.extent(drawn.height)));
            let tile = tile();
            let wanted = period.key(&tile);
            let size = self.context.made_images.grant(wanted, Kind::Pattern);
            let data = self.element.border_image_slices.get_or_insert_with(
                self.context.dom.slice_cache(),
                SliceKey { size, ..wanted },
                None,
                || Some(period.render(&tile, size)),
            );
            let Some(data) = data else {
                return;
            };
            let (image, placement) = pattern::brush(data, size, &period, origin);
            // Nearest keeps upright tiles crisp where a period is no whole number of px
            let quality = if b == 0.0 && c == 0.0 {
                peniko::ImageQuality::Low
            } else {
                to_image_quality(self.style.clone_image_rendering())
            };
            let image = image.with_quality(quality);
            scene.fill(
                Fill::NonZero,
                transform,
                anyrender::PaintRef::Image(image.as_ref()),
                Some(placement),
                &covered.intersect(visible),
            );
            return;
        }
        self.context.tiles.set(filled.saturating_add(count));

        let tile_rect = Rect::new(0.0, 0.0, x.rect_len, y.rect_len);
        let first = transform.pre_translate(Vec2::new(x.translate, y.translate));
        for row in rows {
            for column in columns.clone() {
                let offset = Vec2::new(f64::from(column) * x.stride, f64::from(row) * y.stride);
                scene.fill(
                    Fill::NonZero,
                    first
                        .pre_translate(offset)
                        .pre_scale_non_uniform(unit.0, unit.1),
                    brush.clone(),
                    brush_transform,
                    &tile_rect,
                );
            }
        }
    }

    fn draw_gradient_layer(
        &self,
        scene: &mut impl PaintScene,
        gradient: &StyloGradient,
        layer: &ImageLayerStyles,
    ) {
        // For a fixed layer the positioning area (the viewport) already covers
        // everything visible, so it also serves as the clip rect (no extension
        // towards the clip box is needed).
        let (origin_rect, base_transform, clip_rect) = if self.layer_is_fixed(layer) {
            let (viewport_rect, transform) = self.fixed_positioning_area();
            (viewport_rect, transform, viewport_rect)
        } else if let Some(area) = self.local_scroll_area(layer) {
            (
                self.local_box_rect(area, layer.origin),
                self.transform,
                self.local_box_rect(area, layer.clip),
            )
        } else {
            (
                self.box_rect(layer.origin),
                self.transform,
                self.box_rect(layer.clip),
            )
        };

        let (bg_pos, bg_size) = compute_layer_position_and_size(
            layer,
            origin_rect.width() / self.scale,
            origin_rect.height() / self.scale,
            BackgroundSizeComputeMode::Auto,
        );

        let bg_pos = (bg_pos.to_vec2() * self.scale).to_point();
        let bg_size = bg_size * self.scale;
        if !is_paintable(bg_size) {
            return;
        }

        let BackgroundRepeat(repeat_x, repeat_y) = layer.repeat;

        let x = gradient_axis_tiling(
            *repeat_x,
            origin_rect.x0,
            origin_rect.width(),
            clip_rect.x0,
            clip_rect.width(),
            bg_pos.x,
            bg_size.width,
        );
        let y = gradient_axis_tiling(
            *repeat_y,
            origin_rect.y0,
            origin_rect.height(),
            clip_rect.y0,
            clip_rect.height(),
            bg_pos.y,
            bg_size.height,
        );

        let tile_rect = Rect::new(0.0, 0.0, x.rect_len, y.rect_len);
        let current_color = self.style.clone_color();

        let (gradient, gradient_transform) =
            to_peniko_gradient(gradient, tile_rect, self.scale, &current_color);

        let tiling = Tiling {
            transform: base_transform,
            x,
            y,
            unit: (1.0, 1.0),
            size: bg_size,
        };
        self.draw_tiles(
            scene,
            &tiling,
            clip_rect,
            anyrender::PaintRef::Gradient(&gradient),
            gradient_transform,
            || GradientTile::new(&gradient, gradient_transform),
        );
    }
}

/// Whether tiles of this size can show anything
fn is_paintable(size: Size) -> bool {
    size.width > 0.0 && size.height > 0.0 && size.is_finite()
}

fn compute_layer_position_and_size(
    layer: &ImageLayerStyles,
    container_w: f64,
    container_h: f64,
    size_mode: BackgroundSizeComputeMode,
) -> (Point, Size) {
    use BackgroundRepeatKeyword::*;

    let bg_size = compute_layer_size(layer, container_w as f32, container_h as f32, size_mode);

    let bg_pos = compute_layer_position(
        layer,
        (container_w - bg_size.width) as f32,
        (container_h - bg_size.height) as f32,
    );

    let BackgroundRepeat(repeat_x, repeat_y) = layer.repeat;

    let bg_size = if matches!(repeat_x, Round) && matches!(repeat_y, Round) {
        let count = (container_w / bg_size.width).round().max(1.0);
        let width = container_w / count;

        let count = (container_h / bg_size.height).round().max(1.0);
        let height = container_h / count;

        Size::new(width, height)
    } else if matches!(repeat_x, Round) {
        let count = (container_w / bg_size.width).round().max(1.0);
        let width = container_w / count;
        Size::new(width, bg_size.height)
    } else if matches!(repeat_y, Round) {
        let count = (container_h / bg_size.height).round().max(1.0);
        let height = container_h / count;
        Size::new(bg_size.width, height)
    } else {
        bg_size
    };

    (bg_pos, bg_size)
}

#[inline]
fn compute_layer_position(layer: &ImageLayerStyles, width: f32, height: f32) -> Point {
    use style::values::computed::Length;

    let bg_pos_x = layer.position_x.resolve(Length::new(width)).px() as f64;
    let bg_pos_y = layer.position_y.resolve(Length::new(height)).px() as f64;

    Point::new(bg_pos_x, bg_pos_y)
}

fn compute_layer_size(
    layer: &ImageLayerStyles,
    container_w: f32,
    container_h: f32,
    mode: BackgroundSizeComputeMode,
) -> kurbo::Size {
    use style::values::computed::Length;
    use style::values::generics::length::GenericLengthPercentageOrAuto as Lpa;

    let (width, height): (f32, f32) = match layer.size {
        BackgroundSize::ExplicitSize { width, height } => {
            let width = width.map(|w| w.0.resolve(Length::new(container_w)));
            let height = height.map(|h| h.0.resolve(Length::new(container_h)));

            match (width, height) {
                (Lpa::LengthPercentage(width), Lpa::LengthPercentage(height)) => {
                    let width = width.px();
                    let height = height.px();
                    match mode {
                        BackgroundSizeComputeMode::Auto => (width, height),
                        BackgroundSizeComputeMode::Size(_, _) => (width, height),
                        BackgroundSizeComputeMode::Intrinsic { .. } => (width, height),
                    }
                }
                (Lpa::LengthPercentage(width), Lpa::Auto) => {
                    let width = width.px();
                    let height = match mode {
                        BackgroundSizeComputeMode::Auto => container_h,
                        BackgroundSizeComputeMode::Size(bg_w, bg_h) => bg_h / bg_w * width,
                        BackgroundSizeComputeMode::Intrinsic { height, ratio, .. } => ratio
                            .map(|ratio| width / ratio)
                            .or(height)
                            .unwrap_or(container_h),
                    };
                    (width, height)
                }
                (Lpa::Auto, Lpa::LengthPercentage(height)) => {
                    let height = height.px();
                    let width = match mode {
                        BackgroundSizeComputeMode::Auto => container_w,
                        BackgroundSizeComputeMode::Size(bg_w, bg_h) => bg_w / bg_h * height,
                        BackgroundSizeComputeMode::Intrinsic { width, ratio, .. } => ratio
                            .map(|ratio| height * ratio)
                            .or(width)
                            .unwrap_or(container_w),
                    };
                    (width, height)
                }
                (Lpa::Auto, Lpa::Auto) => match mode {
                    BackgroundSizeComputeMode::Auto => (container_w, container_h),
                    BackgroundSizeComputeMode::Size(bg_w, bg_h) => (bg_w, bg_h),
                    BackgroundSizeComputeMode::Intrinsic {
                        width,
                        height,
                        ratio,
                    } => default_sizing(width, height, ratio, container_w, container_h),
                },
            }
        }
        BackgroundSize::Cover => match mode {
            BackgroundSizeComputeMode::Auto => (container_w, container_h),
            BackgroundSizeComputeMode::Size(bg_w, bg_h) => {
                // Scale to the smallest size that covers both axes
                let ratio = (container_w / bg_w).max(container_h / bg_h);
                (bg_w * ratio, bg_h * ratio)
            }
            BackgroundSizeComputeMode::Intrinsic { ratio, .. } => match ratio {
                // Scale the aspect ratio to the smallest size that covers both axes
                Some(ratio) => {
                    let scale = (container_w / ratio).max(container_h);
                    (scale * ratio, scale)
                }
                // No intrinsic aspect ratio: fill the positioning area
                None => (container_w, container_h),
            },
        },
        BackgroundSize::Contain => match mode {
            BackgroundSizeComputeMode::Auto => (container_w, container_h),
            BackgroundSizeComputeMode::Size(bg_w, bg_h) => {
                // Scale to the largest size contained by both axes
                let ratio = (container_w / bg_w).min(container_h / bg_h);
                (bg_w * ratio, bg_h * ratio)
            }
            BackgroundSizeComputeMode::Intrinsic { ratio, .. } => match ratio {
                // Scale the aspect ratio to the largest size contained by both axes
                Some(ratio) => {
                    let scale = (container_w / ratio).min(container_h);
                    (scale * ratio, scale)
                }
                // No intrinsic aspect ratio: fill the positioning area
                None => (container_w, container_h),
            },
        },
    };

    kurbo::Size {
        width: width as f64,
        height: height as f64,
    }
}

enum BackgroundSizeComputeMode {
    Auto,
    Size(f32, f32),
    /// Intrinsic dimensions of an image which may lack an intrinsic width,
    /// height, and/or aspect ratio (e.g. SVG), sized per the CSS default
    /// sizing algorithm (https://drafts.csswg.org/css-images/#default-sizing)
    Intrinsic {
        width: Option<f32>,
        height: Option<f32>,
        ratio: Option<f32>,
    },
}

/// The CSS default sizing algorithm for the unconstrained (`auto auto`) case:
/// resolve the concrete object size from whichever intrinsic dimensions exist,
/// falling back to the default object size (the background positioning area).
fn default_sizing(
    width: Option<f32>,
    height: Option<f32>,
    ratio: Option<f32>,
    container_w: f32,
    container_h: f32,
) -> (f32, f32) {
    match (width, height) {
        (Some(w), Some(h)) => (w, h),
        (Some(w), None) => (w, ratio.map(|r| w / r).unwrap_or(container_h)),
        (None, Some(h)) => (ratio.map(|r| h * r).unwrap_or(container_w), h),
        (None, None) => match ratio {
            // Intrinsic aspect ratio only: size as if `contain` were specified
            Some(ratio) => {
                let scale = (container_w / ratio).min(container_h);
                (scale * ratio, scale)
            }
            None => (container_w, container_h),
        },
    }
}

/// The placement and tiling of a background layer along one axis: a
/// translation applied to the layer as a whole, the length of each filled
/// rect, and the number of explicit tiles with the stride between them.
#[derive(Clone, Copy)]
struct AxisTiling {
    /// Translation (in device pixels) positioning the first tile
    translate: f64,
    /// Length of each filled rect, in the coordinate space of the fill's transform
    rect_len: f64,
    /// Number of explicitly drawn tiles
    count: u32,
    /// Stride (in device pixels) between the starts of consecutive tiles
    stride: f64,
}

impl AxisTiling {
    /// The tiles, each `length` long, which reach into `lo..hi`
    fn shown(&self, length: f64, lo: f64, hi: f64) -> std::ops::Range<u32> {
        if hi <= lo {
            return 0..0;
        }
        if self.stride <= 0.0 {
            return 0..self.count.min(1);
        }
        let first = (((lo - self.translate - length) / self.stride).floor() + 1.0).max(0.0);
        let end = ((hi - self.translate) / self.stride)
            .ceil()
            .min(f64::from(self.count));
        first as u32..(end as u32).max(first as u32)
    }

    /// From one image tile of `size` to the next
    fn period(&self, size: f64) -> f64 {
        if self.count > 1 { self.stride } else { size }
    }

    /// From the first tile's start to the end of the last, each `length` long
    fn extent(&self, length: f64) -> f64 {
        f64::from(self.count.saturating_sub(1)) * self.stride + length
    }
}

/// The tiles of one layer
struct Tiling {
    /// From the positioning area's space to the scene
    transform: Affine,
    x: AxisTiling,
    y: AxisTiling,
    /// Device px in one unit of `rect_len`
    unit: (f64, f64),
    /// One image tile, in device px
    size: Size,
}

/// Per-axis placement and tiling for a raster image layer. `Repeat`/`Round`
/// produce a single fill covering the whole positioning area (relying on the
/// image brush repeating), while `Space` produces `count` explicit tiles
/// spaced `stride` apart.
///
/// The fill rect is in image pixel coordinates (the drawing transform is
/// pre-scaled by `ratio`), while translations are in device pixels.
fn raster_axis_tiling(
    repeat: BackgroundRepeatKeyword,
    origin_start: f64,
    origin_len: f64,
    bg_pos: f64,
    tile_len: f64,
    image_len: f64,
    ratio: f64,
) -> AxisTiling {
    use BackgroundRepeatKeyword::*;

    match repeat {
        Repeat | Round => {
            let extend_len = extend(bg_pos, tile_len);
            AxisTiling {
                translate: origin_start - extend_len,
                rect_len: (origin_len + extend_len) / ratio,
                count: 1,
                stride: 0.0,
            }
        }
        Space => {
            let (count, stride) = compute_space_count_and_stride(origin_len, tile_len);
            AxisTiling {
                translate: origin_start + if count == 1 { bg_pos } else { 0.0 },
                rect_len: image_len,
                count,
                stride,
            }
        }
        NoRepeat => AxisTiling {
            translate: origin_start + bg_pos,
            rect_len: image_len,
            count: 1,
            stride: 0.0,
        },
    }
}

/// Per-axis placement and tiling for a gradient layer. Unlike raster images,
/// gradients cannot rely on brush repetition, so `Repeat`/`Round` also produce
/// explicit tiles. When the clip box extends beyond the origin box, tiling
/// starts from the clip box edge so the pattern covers the whole clipped area.
fn gradient_axis_tiling(
    repeat: BackgroundRepeatKeyword,
    origin_start: f64,
    origin_len: f64,
    clip_start: f64,
    clip_len: f64,
    bg_pos: f64,
    tile_len: f64,
) -> AxisTiling {
    use BackgroundRepeatKeyword::*;

    match repeat {
        Repeat | Round => {
            // The clip and origin boxes are nested, so the clip box extends
            // beyond the origin box iff it does so at either end
            let clip_is_outer =
                clip_start < origin_start || clip_start + clip_len > origin_start + origin_len;
            let (area_start, area_len) = if clip_is_outer {
                (clip_start, clip_len)
            } else {
                (origin_start, origin_len)
            };
            let extend_len = extend((origin_start - area_start) + bg_pos, tile_len);
            let count = ((area_len + extend_len) / tile_len).ceil() as u32;
            AxisTiling {
                translate: area_start - extend_len,
                rect_len: tile_len,
                count,
                stride: tile_len,
            }
        }
        Space => {
            let (count, stride) = compute_space_count_and_stride(origin_len, tile_len);
            AxisTiling {
                translate: origin_start + if count == 1 { bg_pos } else { 0.0 },
                rect_len: tile_len,
                count,
                stride,
            }
        }
        NoRepeat => AxisTiling {
            translate: origin_start + bg_pos,
            rect_len: tile_len,
            count: 1,
            stride: 0.0,
        },
    }
}

fn compute_space_count_and_stride(bg_size: f64, size: f64) -> (u32, f64) {
    let modulo = bg_size % size;
    let count = (((bg_size - modulo) / size) as u32).max(1);
    let stride = if count > 1 {
        modulo / (count - 1) as f64
    } else {
        0.0
    } + size;

    (count, stride)
}

/// Whether drawing the layer is guaranteed to paint nothing, making its clip
/// layer unnecessary
fn layer_paints_nothing(layer: &ImageLayerStyles) -> bool {
    match layer.stylo_image {
        GenericImage::None => true,
        GenericImage::Url(_) => layer.image_data.is_none(),
        _ => false,
    }
}

#[inline]
pub(super) fn get_cyclic<T>(values: &[T], layer_index: usize) -> &T {
    &values[layer_index % values.len()]
}

fn extend(offset: f64, length: f64) -> f64 {
    let extend_length = offset % length;
    if extend_length > 0.0 {
        length - extend_length
    } else {
        -extend_length
    }
}
