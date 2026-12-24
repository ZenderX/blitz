//! `border-image` (css-backgrounds-3 §6): the image is cut into nine slices which are
//! stretched or tiled over the border image area, in place of the border styles.
//!
//! A `url()` image is sampled slice by slice, so no slice blends into its neighbour: a
//! raster slice is copied out and an SVG slice is rendered at the size of its tile.

use anyrender::PaintScene;
#[cfg(feature = "svg")]
use blitz_dom::node::SvgImageData;
use blitz_dom::node::{ImageData as LoadedImage, RasterImageData, SliceKey, SliceSource, Status};
use kurbo::{Affine, Insets, Rect, Size};
use peniko::{Blob, Extend, Fill, ImageAlphaType, ImageData, ImageFormat};
use style::properties::style_structs::Border;
use style::values::computed::{
    Gradient, Image as ComputedImage, Length, NonNegativeLengthOrNumber,
};
use style::values::generics::length::GenericLengthOrNumber;
use style::values::specified::border::BorderImageRepeatKeyword as Repeat;

use crate::gradient::to_peniko_gradient;
use crate::render::made_images::Kind;
use crate::render::{ElementCx, to_image_quality};

/// Device px no outset or width passes, so hostile values stay finite
const MAX_LENGTH: f64 = 1e6;
/// Tiles along one edge; smaller tiles are enlarged to fit
const MAX_EDGE_TILES: f64 = 1024.0;
/// Tiles along each axis of the middle, which multiply
const MAX_MIDDLE_TILES: f64 = 64.0;
/// Image px below which a slice is empty, keeping tile transforms finite
const MIN_SLICE: f64 = 0.01;
/// Pixels along each side of a rendered SVG slice; larger tiles stretch it
#[cfg(feature = "svg")]
const MAX_SVG_SLICE_SIDE: f64 = 4096.0;
/// Pixels in a rendered SVG slice, for the same reason
#[cfg(feature = "svg")]
const MAX_SVG_SLICE_AREA: f64 = (1 << 22) as f64;

/// `max` first: it turns a NaN into zero
#[allow(clippy::manual_clamp)] // `clamp` would keep the NaN
fn bounded(length: f64) -> f64 {
    length.max(0.0).min(MAX_LENGTH)
}

/// How far in device px the border image reaches past the border box, or `None` when
/// the box has no border image that paints. `border` is its border widths in device px.
pub(super) fn outsets(style: &Border, border: Insets, scale: f64) -> Option<Insets> {
    // A url still loading has the reach it will have, which only widens the culling
    if !matches!(
        style.border_image_source,
        ComputedImage::Gradient(_) | ComputedImage::Url(_)
    ) {
        return None;
    }
    let resolve = |outset: &NonNegativeLengthOrNumber, border: f64| {
        bounded(match outset {
            GenericLengthOrNumber::Number(number) => f64::from(number.0) * border,
            GenericLengthOrNumber::Length(length) => f64::from(length.0.px()) * scale,
        })
    };
    let outset = &style.border_image_outset;
    Some(Insets {
        x0: resolve(&outset.3, border.x0),
        y0: resolve(&outset.0, border.y0),
        x1: resolve(&outset.1, border.x1),
        y1: resolve(&outset.2, border.y1),
    })
}

/// One of the nine regions: the part of the image, where it goes, the size of one tile
/// there and how the tiles repeat along each axis.
struct Region {
    source: Rect,
    dest: Rect,
    tile: Size,
    repeat: (Repeat, Repeat),
    max_tiles: f64,
}

impl Region {
    fn is_empty(&self) -> bool {
        self.source.width() < MIN_SLICE
            || self.source.height() < MIN_SLICE
            || self.dest.width() <= 0.0
            || self.dest.height() <= 0.0
    }
}

/// The start and length of each tile along one axis of `[lo, hi]`. Tiles may overhang it.
fn tiles(
    repeat: Repeat,
    lo: f64,
    hi: f64,
    tile: f64,
    max_tiles: f64,
) -> impl Iterator<Item = (f64, f64)> {
    let length = hi - lo;
    let tile = tile.max(length / max_tiles);
    let (first, size, stride, count) = match repeat {
        Repeat::Stretch => (lo, length, length, 1.0),
        Repeat::Repeat => {
            // A tile sits in the middle, and as many as it takes to each side of it
            let middle = lo + (length - tile) / 2.0;
            let before = ((middle - lo) / tile).ceil().max(0.0);
            let first = middle - before * tile;
            (first, tile, tile, ((hi - first) / tile).ceil())
        }
        Repeat::Round => {
            let count = (length / tile).round().max(1.0);
            (lo, length / count, length / count, count)
        }
        Repeat::Space => {
            let count = (length / tile).floor();
            let gap = (length - count * tile) / (count + 1.0);
            (lo + gap, tile, tile + gap, count)
        }
    };
    (0..count as u32).map(move |index| (first + f64::from(index) * stride, size))
}

fn paint_region(
    scene: &mut impl PaintScene,
    transform: Affine,
    region: &Region,
    brush: anyrender::PaintRef<'_>,
    brush_transform: Option<Affine>,
) {
    let Region {
        source,
        dest,
        tile,
        repeat,
        max_tiles,
    } = *region;
    // Cuts between touching tiles fall on whole device px, leaving no antialiased seam.
    // Spaced tiles keep theirs: rounding would widen a sub-px gap to a whole line
    let visible = |start: f64, size: f64, lo: f64, hi: f64, keyword: Repeat| {
        let (mut from, mut to) = (start.max(lo), (start + size).min(hi));
        if keyword != Repeat::Space {
            (from, to) = (from.round(), to.round());
        }
        (to > from).then_some((from, to))
    };
    for (y, height) in tiles(repeat.1, dest.y0, dest.y1, tile.height, max_tiles) {
        let Some((top, bottom)) = visible(y, height, dest.y0, dest.y1, repeat.1) else {
            continue;
        };
        for (x, width) in tiles(repeat.0, dest.x0, dest.x1, tile.width, max_tiles) {
            let Some((left, right)) = visible(x, width, dest.x0, dest.x1, repeat.0) else {
                continue;
            };
            let (sx, sy) = (width / source.width(), height / source.height());
            let shape = Rect::new(
                source.x0 + (left - x) / sx,
                source.y0 + (top - y) / sy,
                source.x0 + (right - x) / sx,
                source.y0 + (bottom - y) / sy,
            );
            let placement = Affine::translate((x, y))
                * Affine::scale_non_uniform(sx, sy)
                * Affine::translate((-source.x0, -source.y0));
            scene.fill(
                Fill::NonZero,
                transform * placement,
                brush.clone(),
                brush_transform,
                &shape,
            );
        }
    }
}

/// The nine regions of `area` for an image of size `image`, cut `slice` in from its edges
/// and drawn `width` wide.
fn regions(
    area: Rect,
    image: Size,
    slice: Insets,
    width: Insets,
    fill: bool,
    repeat: (Repeat, Repeat),
    unit: f64,
) -> impl Iterator<Item = Region> {
    let xs = [
        (0.0, slice.x0, area.x0, area.x0 + width.x0),
        (
            slice.x0,
            image.width - slice.x1,
            area.x0 + width.x0,
            area.x1 - width.x1,
        ),
        (
            image.width - slice.x1,
            image.width,
            area.x1 - width.x1,
            area.x1,
        ),
    ];
    let ys = [
        (0.0, slice.y0, area.y0, area.y0 + width.y0),
        (
            slice.y0,
            image.height - slice.y1,
            area.y0 + width.y0,
            area.y1 - width.y1,
        ),
        (
            image.height - slice.y1,
            image.height,
            area.y1 - width.y1,
            area.y1,
        ),
    ];
    // The middle scales as the top edge does across and the left edge down, or as their
    // opposites when those have no size
    let factor = |first: (f64, f64), second: (f64, f64)| {
        [first, second]
            .into_iter()
            .find(|&(width, slice)| width > 0.0 && slice >= MIN_SLICE)
            .map_or(unit, |(width, slice)| width / slice)
    };
    let middle = (
        factor((width.y0, slice.y0), (width.y1, slice.y1)),
        factor((width.x0, slice.x0), (width.x1, slice.x1)),
    );

    (0..9).filter_map(move |index| {
        let (column, row) = (index % 3, index / 3);
        let (sx0, sx1, dx0, dx1) = xs[column];
        let (sy0, sy1, dy0, dy1) = ys[row];
        let is_middle = column == 1 && row == 1;
        if is_middle && !fill {
            return None;
        }
        let source = Rect::new(sx0, sy0, sx1.max(sx0), sy1.max(sy0));
        let dest = Rect::new(dx0, dy0, dx1.max(dx0), dy1.max(dy0));
        // Edges keep their aspect ratio; corners and stretched axes fill their place
        let (tile, repeat) = match (column == 1, row == 1) {
            (false, false) => (dest.size(), (Repeat::Stretch, Repeat::Stretch)),
            (true, false) => (
                Size::new(
                    source.width() * dest.height() / source.height(),
                    dest.height(),
                ),
                (repeat.0, Repeat::Stretch),
            ),
            (false, true) => (
                Size::new(
                    dest.width(),
                    source.height() * dest.width() / source.width(),
                ),
                (Repeat::Stretch, repeat.1),
            ),
            (true, true) => (
                Size::new(source.width() * middle.0, source.height() * middle.1),
                repeat,
            ),
        };
        Some(Region {
            source,
            dest,
            tile,
            repeat,
            max_tiles: if is_middle {
                MAX_MIDDLE_TILES
            } else {
                MAX_EDGE_TILES
            },
        })
    })
}

/// What the nine slices are cut from
enum Source<'a> {
    Gradient(&'a Gradient),
    Raster(&'a RasterImageData),
    #[cfg(feature = "svg")]
    Svg(&'a SvgImageData),
}

/// The default sizing algorithm (css-images-3 §5.3) for an SVG with no
/// `background-size`: its natural size, completed or contained by the area in CSS px.
#[cfg(feature = "svg")]
fn svg_size(svg: &SvgImageData, area: Size) -> Size {
    let natural = |length: Option<f32>| {
        length
            .map(f64::from)
            .filter(|length| length.is_finite() && *length > 0.0)
    };
    let width = natural(svg.intrinsic_width());
    let height = natural(svg.intrinsic_height());
    let ratio = match (width, height) {
        (Some(width), Some(height)) => Some(width / height),
        _ => svg.viewbox_aspect_ratio().map(f64::from),
    }
    .filter(|ratio| ratio.is_finite() && *ratio > 0.0);
    match (width, height, ratio) {
        (Some(width), Some(height), _) => Size::new(width, height),
        (Some(width), None, ratio) => {
            Size::new(width, ratio.map_or(area.height, |ratio| width / ratio))
        }
        (None, Some(height), ratio) => {
            Size::new(ratio.map_or(area.width, |ratio| height * ratio), height)
        }
        (None, None, Some(ratio)) => {
            let width = area.width.min(area.height * ratio);
            Size::new(width, width / ratio)
        }
        (None, None, None) => area,
    }
}

/// The pixels of `image` inside `[x0, y0, x1, y1]`, which lies within it, at `size`:
/// every pixel, or the nearest ones of a smaller copy
fn crop(
    image: &RasterImageData,
    [x0, y0, x1, y1]: [u32; 4],
    [width, height]: [u32; 2],
) -> Option<Blob<u8>> {
    let pixels = image.data.data();
    let stride = image.width as usize * 4;
    let (from, to) = (x0 as usize * 4, x1 as usize * 4);
    let mut out = Vec::with_capacity(width as usize * height as usize * 4);
    // The source pixel under the middle of pixel `at` of `count`
    let nearest = |at: u32, count: u32, length: u32| {
        ((u64::from(at) * 2 + 1) * u64::from(length) / (u64::from(count) * 2)) as usize
    };
    for row in 0..height {
        let row = y0 as usize + nearest(row, height, y1 - y0);
        let line = pixels.get(row * stride + from..row * stride + to)?;
        if width == x1 - x0 {
            out.extend_from_slice(line);
        } else {
            for column in 0..width {
                let at = nearest(column, width, x1 - x0) * 4;
                out.extend_from_slice(line.get(at..at + 4)?);
            }
        }
    }
    Some(Blob::new(std::sync::Arc::new(out)))
}

impl ElementCx<'_, '_> {
    fn border_image_source(&self) -> Option<Source<'_>> {
        match &self.style.get_border().border_image_source {
            ComputedImage::Gradient(gradient) => Some(Source::Gradient(gradient)),
            ComputedImage::Url(_) => {
                let loaded = self.element.border_images.first()?.as_ref()?;
                if loaded.status != Status::Ok {
                    return None;
                }
                match &loaded.image {
                    LoadedImage::Raster(image) => Some(Source::Raster(image)),
                    #[cfg(feature = "svg")]
                    LoadedImage::Svg(svg) => Some(Source::Svg(svg)),
                    LoadedImage::None => None,
                }
            }
            _ => None,
        }
    }

    /// The brush for one region of a `url()` image, and the transform mapping it to
    /// the image's px.
    fn slice_brush(
        &self,
        source: &Source<'_>,
        region: &Region,
        image: Size,
    ) -> Option<(peniko::ImageBrush, Affine)> {
        let bits = [
            region.source.x0,
            region.source.y0,
            region.source.x1,
            region.source.y1,
        ]
        .map(f64::to_bits);
        let slices = &self.element.border_image_slices;
        let cache = self.context.dom.slice_cache();
        let (data, width, height, alpha_type, placement) = match source {
            Source::Gradient(_) => return None,
            Source::Raster(raster) => {
                // Percent slices miss whole px by a rounding error, which must not
                // pull in the neighbour's row or column
                let bounds = [
                    (region.source.x0 + MIN_SLICE).floor().max(0.0) as u32,
                    (region.source.y0 + MIN_SLICE).floor().max(0.0) as u32,
                    ((region.source.x1 - MIN_SLICE).ceil() as u32).min(raster.width),
                    ((region.source.y1 - MIN_SLICE).ceil() as u32).min(raster.height),
                ];
                let [x0, y0, x1, y1] = bounds;
                let (width, height) = (x1.checked_sub(x0)?, y1.checked_sub(y0)?);
                if width == 0 || height == 0 {
                    return None;
                }
                let wanted = SliceKey {
                    source: SliceSource::Image(raster.data.id()),
                    part: [bits[0], bits[1], bits[2], bits[3], 0, 0],
                    size: [width, height],
                };
                let size @ [made_width, made_height] =
                    self.context.made_images.grant(wanted, Kind::Slice);
                let key = SliceKey { size, ..wanted };
                let data =
                    slices.get_or_insert_with(cache, key, None, || crop(raster, bounds, size))?;
                let placement = Affine::translate((f64::from(x0), f64::from(y0)))
                    * Affine::scale_non_uniform(
                        f64::from(width) / f64::from(made_width),
                        f64::from(height) / f64::from(made_height),
                    );
                (
                    data,
                    made_width,
                    made_height,
                    ImageAlphaType::Alpha,
                    placement,
                )
            }
            #[cfg(feature = "svg")]
            Source::Svg(svg) => {
                let first = |repeat, lo, hi, tile| {
                    tiles(repeat, lo, hi, tile, region.max_tiles)
                        .next()
                        .map(|(_, size)| size)
                };
                let Region {
                    source: from,
                    dest,
                    tile,
                    repeat,
                    ..
                } = *region;
                let across = first(repeat.0, dest.x0, dest.x1, tile.width)?;
                let down = first(repeat.1, dest.y0, dest.y1, tile.height)?;
                let side = |length: f64| length.ceil().clamp(1.0, MAX_SVG_SLICE_SIDE);
                let (width, height) = (side(across), side(down));
                let shrink = (MAX_SVG_SLICE_AREA / (width * height)).sqrt().min(1.0);
                let width = (width * shrink).floor().max(1.0) as u32;
                let height = (height * shrink).floor().max(1.0) as u32;
                // An SVG without a size of its own takes one from the box, which
                // changes what a slice of it shows
                let wanted = SliceKey {
                    source: SliceSource::Tree(std::sync::Arc::as_ptr(&svg.tree) as usize),
                    part: [
                        bits[0],
                        bits[1],
                        bits[2],
                        bits[3],
                        image.width.to_bits(),
                        image.height.to_bits(),
                    ],
                    size: [width, height],
                };
                let size @ [width, height] = self.context.made_images.grant(wanted, Kind::Slice);
                let scale = (
                    f64::from(width) / from.width(),
                    f64::from(height) / from.height(),
                );
                // Without a natural size or a `viewBox` the user units are CSS px
                let dimensions = &svg.intrinsic_dimensions;
                let tree = svg.tree.size();
                let fits = dimensions.width.is_some()
                    || dimensions.height.is_some()
                    || dimensions.view_box_size.is_some();
                let fit = if fits {
                    Affine::scale_non_uniform(
                        image.width / f64::from(tree.width()),
                        image.height / f64::from(tree.height()),
                    )
                } else {
                    Affine::IDENTITY
                };
                let [a, b, c, d, e, f] = (Affine::scale_non_uniform(scale.0, scale.1)
                    * Affine::translate((-from.x0, -from.y0))
                    * fit)
                    .as_coeffs()
                    .map(|value| value as f32);
                let transform = resvg::tiny_skia::Transform::from_row(a, b, c, d, e, f);
                let key = SliceKey { size, ..wanted };
                let source: std::sync::Arc<usvg::Tree> = std::sync::Arc::clone(&svg.tree);
                let data = slices.get_or_insert_with(cache, key, Some(source), || {
                    crate::svg::rasterise(&svg.tree, transform, width, height)
                })?;
                let placement = Affine::translate((from.x0, from.y0))
                    * Affine::scale_non_uniform(1.0 / scale.0, 1.0 / scale.1);
                (
                    data,
                    width,
                    height,
                    ImageAlphaType::AlphaPremultiplied,
                    placement,
                )
            }
        };
        let brush = peniko::ImageBrush::new(ImageData {
            data,
            format: ImageFormat::Rgba8,
            alpha_type,
            width,
            height,
        })
        .with_extend(Extend::Pad)
        .with_quality(to_image_quality(self.style.clone_image_rendering()));
        Some((brush, placement))
    }

    /// Paint the box's `border-image`. False when it has none or its image has not
    /// loaded, and the border styles paint instead.
    pub(super) fn draw_border_image(&self, scene: &mut impl PaintScene) -> bool {
        let style = self.style.get_border();
        let Some(source) = self.border_image_source() else {
            return false;
        };
        let scale = self.scale;
        let border = self.frame.border_width;
        let Some(outset) = outsets(style, border, scale) else {
            return false;
        };
        let area = self.frame.border_box + outset;
        if !(area.width() > 0.0 && area.height() > 0.0) {
            return true;
        }
        // The size of the image in its own px, and the device px of one of them
        let (image, unit) = match &source {
            Source::Gradient(_) => (area.size(), 1.0),
            Source::Raster(raster) => (
                Size::new(f64::from(raster.width), f64::from(raster.height)),
                scale,
            ),
            #[cfg(feature = "svg")]
            Source::Svg(svg) => {
                // A zero-sized `viewBox` disables rendering of the SVG
                if svg.intrinsic_dimensions.degenerate_view_box {
                    return true;
                }
                (svg_size(svg, area.size() / scale), scale)
            }
        };
        if !(image.width > 0.0 && image.height > 0.0) {
            return true;
        }

        // A slice number counts image px, and CSS px of the area for a gradient
        let slice = &style.border_image_slice;
        let cut = |value: &style::values::computed::NumberOrPercentage, size: f64| {
            use style::values::computed::NumberOrPercentage::{Number, Percentage};
            match value {
                Number(number) => f64::from(*number) * (scale / unit),
                Percentage(percentage) => f64::from(percentage.0) * size,
            }
            .max(0.0)
            .min(size)
        };
        let offsets = &slice.offsets;
        let slices = Insets {
            x0: cut(&offsets.3.0, image.width),
            y0: cut(&offsets.0.0, image.height),
            x1: cut(&offsets.1.0, image.width),
            y1: cut(&offsets.2.0, image.height),
        };

        // Chrome drops the fraction of a device px from each width
        let widths = &style.border_image_width;
        let resolve = |width: &style::values::computed::BorderImageSideWidth,
                       border: f64,
                       slice: f64,
                       size: f64| {
            use style::values::generics::border::GenericBorderImageSideWidth as Width;
            bounded(match width {
                Width::Number(number) => f64::from(number.0) * border,
                Width::LengthPercentage(length) => {
                    let basis = Length::new((size / scale) as f32);
                    f64::from(length.0.resolve(basis).px()) * scale
                }
                Width::Auto => slice * unit,
            })
            .floor()
        };
        let mut width = Insets {
            x0: resolve(&widths.3, border.x0, slices.x0, area.width()),
            y0: resolve(&widths.0, border.y0, slices.y0, area.height()),
            x1: resolve(&widths.1, border.x1, slices.x1, area.width()),
            y1: resolve(&widths.2, border.y1, slices.y1, area.height()),
        };
        // Widths which would overlap shrink together (`f < 1` in the spec)
        let fit = |size: f64, sum: f64| if sum > size { size / sum } else { 1.0 };
        let shrink =
            fit(area.width(), width.x0 + width.x1).min(fit(area.height(), width.y0 + width.y1));
        if shrink < 1.0 {
            width = Insets {
                x0: (width.x0 * shrink).floor(),
                y0: (width.y0 * shrink).floor(),
                x1: (width.x1 * shrink).floor(),
                y1: (width.y1 * shrink).floor(),
            };
        }

        let repeat = &style.border_image_repeat;
        let gradient = match &source {
            Source::Gradient(gradient) => {
                let image_rect = image.to_rect();
                Some(to_peniko_gradient(
                    gradient,
                    image_rect,
                    scale,
                    &self.style.clone_color(),
                ))
            }
            _ => None,
        };
        let regions = regions(
            area,
            image,
            slices,
            width,
            slice.fill,
            (repeat.0, repeat.1),
            unit,
        );
        for region in regions {
            if region.is_empty() {
                continue;
            }
            if let Some((gradient, gradient_transform)) = &gradient {
                paint_region(
                    scene,
                    self.transform,
                    &region,
                    anyrender::PaintRef::Gradient(gradient),
                    *gradient_transform,
                );
            } else if let Some((brush, placement)) = self.slice_brush(&source, &region, image) {
                paint_region(
                    scene,
                    self.transform,
                    &region,
                    anyrender::PaintRef::Image(brush.as_ref()),
                    Some(placement),
                );
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn along(repeat: Repeat, length: f64, tile: f64) -> Vec<(f64, f64)> {
        tiles(repeat, 0.0, length, tile, MAX_EDGE_TILES).collect()
    }

    #[test]
    fn every_keyword_places_its_tiles_as_css_asks() {
        assert_eq!(along(Repeat::Stretch, 100.0, 30.0), [(0.0, 100.0)]);
        // A centred tile, cut at both ends
        assert_eq!(
            along(Repeat::Repeat, 100.0, 40.0),
            [(-10.0, 40.0), (30.0, 40.0), (70.0, 40.0)]
        );
        assert_eq!(
            along(Repeat::Round, 100.0, 45.0),
            [(0.0, 50.0), (50.0, 50.0)]
        );
        assert_eq!(
            along(Repeat::Space, 100.0, 35.0),
            [(10.0, 35.0), (55.0, 35.0)]
        );
        assert_eq!(along(Repeat::Space, 100.0, 101.0), []);
    }

    // Past a paint's cap a raster slice is a smaller copy of the same part
    #[test]
    fn a_smaller_crop_takes_the_nearest_pixels_of_its_part() {
        // 6 by 2, each pixel numbered
        let data: Vec<u8> = (0..12_u8).flat_map(|n| [n; 4]).collect();
        let image = RasterImageData::new(6, 2, std::sync::Arc::new(data));
        let numbers = |size| {
            let crop = crop(&image, [2, 0, 6, 2], size).expect("inside");
            crop.data()
                .chunks(4)
                .map(|pixel| pixel[0])
                .collect::<Vec<_>>()
        };
        assert_eq!(numbers([4, 2]), [2, 3, 4, 5, 8, 9, 10, 11]);
        assert_eq!(numbers([2, 1]), [9, 11]);
    }

    #[test]
    fn a_tiny_tile_cannot_make_an_unbounded_edge() {
        for repeat in [Repeat::Repeat, Repeat::Round, Repeat::Space] {
            for tile in [0.0, 1e-30, f64::MIN_POSITIVE] {
                let count = along(repeat, 1e6, tile).len();
                assert!(count <= MAX_EDGE_TILES as usize + 1, "{count}");
            }
        }
    }
}
