//! One period of a tiled background, made on the CPU and repeated by one image fill, for
//! the layers whose tiles are too many to fill one by one.

use std::hash::{DefaultHasher, Hash, Hasher};

use blitz_dom::node::{SliceKey, SliceSource};
use color::Srgb;
use kurbo::{Affine, Point, Size};
use peniko::{Blob, Extend, Gradient, GradientKind, ImageAlphaType, ImageData, ImageFormat};

/// Pixels along each side of a pattern; a longer period is stretched
const MAX_SIDE: f64 = 512.0;
/// Samples along each side of a pixel which more than one point decides
const SAMPLES: u32 = 4;
/// Pixels past which a pattern takes two of them along each side, for time's sake
const LARGE: u32 = 1 << 16;

/// What one tile shows, in premultiplied sRGB
pub(super) trait Tile {
    /// What names these pixels among all tiles
    fn source(&self) -> SliceSource;

    /// The colour `point` from the tile's corner, in device px
    fn sample(&self, point: Point, tile: Size) -> [f32; 4];
}

pub(super) struct RasterTile<'a>(pub(super) &'a blitz_dom::node::RasterImageData);

impl Tile for RasterTile<'_> {
    fn source(&self) -> SliceSource {
        SliceSource::Image(self.0.data.id())
    }

    fn sample(&self, point: Point, tile: Size) -> [f32; 4] {
        let image = self.0;
        let index = |at: f64, length: f64, pixels: u32| {
            ((at / length * f64::from(pixels)) as u32).min(pixels.saturating_sub(1)) as usize
        };
        let x = index(point.x, tile.width, image.width);
        let y = index(point.y, tile.height, image.height);
        let at = (y * image.width as usize + x) * 4;
        let Some(&[r, g, b, a]) = image.data.data().get(at..at + 4) else {
            return [0.0; 4];
        };
        let alpha = f32::from(a) / 255.0;
        let channel = |value: u8| f32::from(value) / 255.0 * alpha;
        [channel(r), channel(g), channel(b), alpha]
    }
}

pub(super) struct GradientTile<'a> {
    gradient: &'a Gradient,
    /// From the tile to the space the gradient is defined in
    to_gradient: Affine,
    stops: Vec<(f32, [f32; 4])>,
}

impl<'a> GradientTile<'a> {
    pub(super) fn new(gradient: &'a Gradient, transform: Option<Affine>) -> Self {
        Self {
            gradient,
            to_gradient: transform.map_or(Affine::IDENTITY, Affine::inverse),
            stops: gradient
                .stops
                .iter()
                .map(|stop| {
                    let color = stop.color.to_alpha_color::<Srgb>().premultiply();
                    (stop.offset, color.components)
                })
                .collect(),
        }
    }

    /// Where `point` lies along the gradient, before it is extended
    fn offset(&self, point: Point) -> f64 {
        match self.gradient.kind {
            GradientKind::Linear(line) => {
                let along = line.end - line.start;
                (point - line.start).dot(along) / along.hypot2()
            }
            // CSS radial gradients have one centre
            GradientKind::Radial(circles) => {
                let from = f64::from(circles.start_radius);
                let to = f64::from(circles.end_radius);
                ((point - circles.end_center).hypot() - from) / (to - from)
            }
            GradientKind::Sweep(sweep) => {
                let arm = point - sweep.center;
                let angle = arm.y.atan2(arm.x).rem_euclid(std::f64::consts::TAU);
                let from = f64::from(sweep.start_angle);
                (angle - from) / (f64::from(sweep.end_angle) - from)
            }
        }
    }
}

impl Tile for GradientTile<'_> {
    fn source(&self) -> SliceSource {
        let mut hasher = DefaultHasher::new();
        format!("{:?}{:?}", self.gradient, self.to_gradient).hash(&mut hasher);
        SliceSource::Gradient(hasher.finish())
    }

    fn sample(&self, point: Point, _tile: Size) -> [f32; 4] {
        let offset = self.offset(self.to_gradient * point);
        let offset = match self.gradient.extend {
            Extend::Pad => offset,
            Extend::Repeat => offset.rem_euclid(1.0),
            Extend::Reflect => 1.0 - (offset.rem_euclid(2.0) - 1.0).abs(),
        } as f32;
        let next = self.stops.partition_point(|&(at, _)| at <= offset);
        let before = next.checked_sub(1).and_then(|index| self.stops.get(index));
        match (before, self.stops.get(next)) {
            (Some(&(from, a)), Some(&(to, b))) => {
                let t = (offset - from) / (to - from);
                std::array::from_fn(|i| a[i] + (b[i] - a[i]) * t)
            }
            (Some(&(_, color)), None) | (None, Some(&(_, color))) => color,
            (None, None) => [0.0; 4],
        }
    }
}

/// How one period of the tiling is laid out, in device px before the element's transform
#[derive(Clone, Copy)]
pub(super) struct Period {
    /// From one tile to the next
    pub(super) size: Size,
    /// The tile at the start of the period; the rest of it is a gap
    pub(super) tile: Size,
    /// Screen px in one of these, along each axis
    pub(super) scale: (f64, f64),
}

impl Period {
    /// The key of the pattern of this period, at the size it has when there is room
    pub(super) fn key(&self, tile: &impl Tile) -> SliceKey {
        let (width, height) = self.pixels();
        SliceKey {
            source: tile.source(),
            part: [
                self.size.width,
                self.size.height,
                self.tile.width,
                self.tile.height,
                0.0,
                0.0,
            ]
            .map(f64::to_bits),
            size: [width, height],
        }
    }

    /// The pattern's size in pixels
    fn pixels(&self) -> (u32, u32) {
        let side = |length: f64, scale: f64| (length * scale).round().clamp(1.0, MAX_SIDE) as u32;
        (
            side(self.size.width, self.scale.0),
            side(self.size.height, self.scale.1),
        )
    }

    pub(super) fn render(&self, tile: &impl Tile, [width, height]: [u32; 2]) -> Blob<u8> {
        let step = (
            self.size.width / f64::from(width),
            self.size.height / f64::from(height),
        );
        // One sample is exact where a pixel is a device px and there is no gap
        let exact = |step: f64, scale: f64| (step * scale - 1.0).abs() < 0.01;
        let samples =
            if self.tile == self.size && exact(step.0, self.scale.0) && exact(step.1, self.scale.1)
            {
                1
            } else {
                if width * height > LARGE { 2 } else { SAMPLES }
            };
        let at = |pixel: u32, sample: u32, step: f64| {
            (f64::from(pixel) + (f64::from(sample) + 0.5) / f64::from(samples)) * step
        };
        let mut data = Vec::with_capacity(width as usize * height as usize * 4);
        for y in 0..height {
            for x in 0..width {
                let mut sum = [0.0_f32; 4];
                for j in 0..samples {
                    for i in 0..samples {
                        let point = Point::new(at(x, i, step.0), at(y, j, step.1));
                        if point.x < self.tile.width && point.y < self.tile.height {
                            let color = tile.sample(point, self.tile);
                            sum = std::array::from_fn(|c| sum[c] + color[c]);
                        }
                    }
                }
                let count = (samples * samples) as f32;
                data.extend(sum.map(|v| (v / count * 255.0).round() as u8));
            }
        }
        Blob::new(std::sync::Arc::new(data))
    }
}

/// The brush repeating `data`, the pattern of `period` whose first tile starts at
/// `origin`, and the transform placing it
pub(super) fn brush(
    data: Blob<u8>,
    [width, height]: [u32; 2],
    period: &Period,
    origin: Point,
) -> (peniko::ImageBrush, Affine) {
    let brush = peniko::ImageBrush::new(ImageData {
        data,
        format: ImageFormat::Rgba8,
        alpha_type: ImageAlphaType::AlphaPremultiplied,
        width,
        height,
    })
    .with_extend(Extend::Repeat);
    let transform = Affine::translate(origin.to_vec2())
        * Affine::scale_non_uniform(
            period.size.width / f64::from(width),
            period.size.height / f64::from(height),
        );
    (brush, transform)
}
