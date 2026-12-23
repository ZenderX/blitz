use anyrender::{Filter, PaintScene};
use kurbo::{Affine, Shape};
use peniko::{BlendMode, Compose, Mix};
use std::{cell::Cell, sync::Arc};
use style::computed_values::mix_blend_mode::T as MixBlendMode;
use style::properties::generated::longhands::background_blend_mode::single_value::computed_value::T as BackgroundBlendMode;

const LAYER_LIMIT: u32 = 1024;

/// An opacity just below 1.0, so the renderer keeps a `Mix::Normal` layer as its own
/// buffer instead of a plain clip (see `render::mask`).
pub(crate) const ISOLATION_ALPHA: f32 = 1.0 - f32::EPSILON;

/// `mix-blend-mode` as a blend mode (compositing-1 §10): `plus-lighter` is a
/// Porter-Duff operator, every other value a mix over source-over.
pub(crate) fn blend_mode(mode: MixBlendMode) -> BlendMode {
    let mix = match mode {
        MixBlendMode::PlusLighter => return BlendMode::new(Mix::Normal, Compose::PlusLighter),
        MixBlendMode::Normal => Mix::Normal,
        MixBlendMode::Multiply => Mix::Multiply,
        MixBlendMode::Screen => Mix::Screen,
        MixBlendMode::Overlay => Mix::Overlay,
        MixBlendMode::Darken => Mix::Darken,
        MixBlendMode::Lighten => Mix::Lighten,
        MixBlendMode::ColorDodge => Mix::ColorDodge,
        MixBlendMode::ColorBurn => Mix::ColorBurn,
        MixBlendMode::HardLight => Mix::HardLight,
        MixBlendMode::SoftLight => Mix::SoftLight,
        MixBlendMode::Difference => Mix::Difference,
        MixBlendMode::Exclusion => Mix::Exclusion,
        MixBlendMode::Hue => Mix::Hue,
        MixBlendMode::Saturation => Mix::Saturation,
        MixBlendMode::Color => Mix::Color,
        MixBlendMode::Luminosity => Mix::Luminosity,
    };
    BlendMode::new(mix, Compose::SrcOver)
}

/// A `background-blend-mode` layer's blend mode, `None` for `normal`.
pub(crate) fn background_blend_mode(mode: BackgroundBlendMode) -> Option<BlendMode> {
    let mix = match mode {
        BackgroundBlendMode::Normal => return None,
        BackgroundBlendMode::Multiply => Mix::Multiply,
        BackgroundBlendMode::Screen => Mix::Screen,
        BackgroundBlendMode::Overlay => Mix::Overlay,
        BackgroundBlendMode::Darken => Mix::Darken,
        BackgroundBlendMode::Lighten => Mix::Lighten,
        BackgroundBlendMode::ColorDodge => Mix::ColorDodge,
        BackgroundBlendMode::ColorBurn => Mix::ColorBurn,
        BackgroundBlendMode::HardLight => Mix::HardLight,
        BackgroundBlendMode::SoftLight => Mix::SoftLight,
        BackgroundBlendMode::Difference => Mix::Difference,
        BackgroundBlendMode::Exclusion => Mix::Exclusion,
        BackgroundBlendMode::Hue => Mix::Hue,
        BackgroundBlendMode::Saturation => Mix::Saturation,
        BackgroundBlendMode::Color => Mix::Color,
        BackgroundBlendMode::Luminosity => Mix::Luminosity,
    };
    Some(BlendMode::new(mix, Compose::SrcOver))
}

#[derive(Default)]
pub(crate) struct LayerManager {
    layers_used: Cell<u32>,
    layer_depth: Cell<u32>,
    layers_wanted: Cell<u32>,

    #[allow(unused)] // Only used for debugging. Enabled as required.
    layer_depth_used: Cell<u32>,
}

impl LayerManager {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn maybe_with_layer<S: PaintScene, F: FnOnce(&mut S)>(
        &self,
        scene: &mut S,
        condition: bool,
        opacity: f32,
        transform: Affine,
        shape: &impl Shape,
        filter: Option<Arc<Filter>>,
        backdrop_filter: Option<Arc<Filter>>,
        paint_layer: F,
    ) {
        let layer_used = self.maybe_push_layer(
            scene,
            condition,
            opacity,
            transform,
            shape,
            filter,
            backdrop_filter,
        );
        paint_layer(scene);
        self.maybe_pop_layer(scene, layer_used);
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn maybe_push_layer(
        &self,
        scene: &mut impl PaintScene,
        condition: bool,
        opacity: f32,
        transform: Affine,
        shape: &impl Shape,
        filter: Option<Arc<Filter>>,
        backdrop_filter: Option<Arc<Filter>>,
    ) -> bool {
        if !condition || !self.has_layer_available() {
            return false;
        }

        // Actually push the layer
        if opacity == 1.0 && filter.is_none() && backdrop_filter.is_none() {
            scene.push_clip_layer(transform, shape);
        } else {
            scene.push_layer(
                Mix::Normal,
                opacity,
                transform,
                shape,
                filter,
                backdrop_filter,
            );
        };

        self.count_layer();
        true
    }

    /// Push a layer composited with `blend`, unless the layer limit is reached.
    pub(crate) fn maybe_push_blend_layer(
        &self,
        scene: &mut impl PaintScene,
        blend: BlendMode,
        alpha: f32,
        transform: Affine,
        shape: &impl Shape,
    ) -> bool {
        if !self.has_layer_available() {
            return false;
        }
        scene.push_layer(blend, alpha, transform, shape, None, None);
        self.count_layer();
        true
    }

    fn has_layer_available(&self) -> bool {
        self.layers_wanted.update(|x| x + 1);
        self.layers_used.get() <= LAYER_LIMIT
    }

    fn count_layer(&self) {
        self.layers_used.update(|x| x + 1);
        self.layer_depth.update(|x| x + 1);
        self.layer_depth.update(|x| x.max(self.layer_depth.get()));
    }

    pub(crate) fn maybe_pop_layer(&self, scene: &mut impl PaintScene, condition: bool) {
        if condition {
            scene.pop_layer();
            self.layer_depth.update(|x| x - 1);
        }
    }
}
