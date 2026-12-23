//! `background-clip: text` (css-backgrounds-4): the clipped background layers paint into an
//! isolated group, then keep only what the text of the element's subtree covers, through a
//! `DestIn` layer as in `mask.rs`.
//!
//! The coverage is Chrome's: it takes each box where layout put it, ignoring the
//! transforms, scroll offsets, overflow clips and opacity of descendants.

use anyrender::{PaintScene, Scene};
use blitz_dom::NodeId;
use kurbo::{Affine, Vec2};
use peniko::{BlendMode, Compose, Mix};
use style::properties::generated::longhands::visibility::computed_value::T as StyloVisibility;

use super::{BlitzDomPainter, ElementCx};
use crate::color::Color;
use crate::layers::ISOLATION_ALPHA;
use crate::text_shadow::recolour;

/// Boxes all the masks of one paint may visit: nested clipped boxes each walk their
/// subtree, which grows with the square of the depth.
pub(super) const MAX_VISITS: u32 = 1 << 18;

/// The group open for the clipped layers of one background.
#[derive(Default)]
pub(super) struct TextClip {
    /// Whether the open group's layers scroll with the content; `None` when none is open.
    open: Option<bool>,
    /// The subtree's text, recorded once for every group of the background.
    text: Option<Scene>,
}

impl TextClip {
    /// A clip to `text`, in the coordinates of the box whose background it clips.
    pub(super) fn with_text(text: Scene) -> Self {
        Self {
            open: None,
            text: Some(text),
        }
    }
}

impl ElementCx<'_, '_> {
    /// Close and open groups so that what is painted next is clipped as `want` says:
    /// `None` unclipped, else to the text, scrolled with the content when `true`.
    pub(super) fn set_text_clip(
        &self,
        scene: &mut impl PaintScene,
        clip: &mut TextClip,
        want: Option<bool>,
    ) {
        if clip.open == want {
            return;
        }
        if let Some(is_local) = clip.open {
            let text = clip.text.get_or_insert_with(|| self.record_text_mask());
            let scroll = if is_local {
                let offset = self.node.scroll_offset();
                Vec2::new(offset.x, offset.y) * self.scale
            } else {
                Vec2::ZERO
            };
            scene.push_layer(
                BlendMode::new(Mix::Normal, Compose::DestIn),
                1.0,
                self.transform,
                &self.frame.border_box_path(),
                None,
                None,
            );
            scene.append_scene(text.clone(), self.transform * Affine::translate(-scroll));
            scene.pop_layer(); // Mask (DestIn) layer
            scene.pop_layer(); // Isolation layer
        }
        if want.is_some() {
            scene.push_layer(
                Mix::Normal,
                ISOLATION_ALPHA,
                self.transform,
                &self.frame.border_box_path(),
                None,
                None,
            );
        }
        clip.open = want;
    }

    /// The coverage of the text of this element and its descendants, in opaque black,
    /// relative to the element's border box.
    fn record_text_mask(&self) -> Scene {
        let mut text = Scene::new();
        self.context.draw_text_context.borrow_mut().is_mask = true;
        self.context
            .record_subtree_text(&mut text, self.node.id, Vec2::ZERO);
        self.context.draw_text_context.borrow_mut().is_mask = false;
        recolour(&mut text, Color::BLACK);
        text
    }
}

impl BlitzDomPainter<'_, '_> {
    /// Count `visits` against the paint's budget; `false` once it is spent.
    pub(super) fn take_mask_visits(&self, visits: usize) -> bool {
        let taken = self.mask_visits.get();
        if taken >= MAX_VISITS {
            return false;
        }
        let visits = u32::try_from(visits).unwrap_or(MAX_VISITS);
        self.mask_visits.set(taken.saturating_add(visits));
        true
    }

    pub(super) fn record_subtree_text(&self, scene: &mut Scene, root: NodeId, root_origin: Vec2) {
        // Depth first without recursion: the order of the coverage does not matter
        let mut stack = vec![(root, root_origin)];
        while let Some((node_id, origin)) = stack.pop() {
            if !self.take_mask_visits(1) {
                return;
            }

            let Some(node) = self.dom.get_node(node_id) else {
                continue;
            };
            if node.element_data().is_none() || matches!(node.style().display, taffy::Display::None)
            {
                continue;
            }
            let is_visible = node.primary_styles().is_some_and(|styles| {
                styles.get_inherited_box().visibility == StyloVisibility::Visible
            });
            if !is_visible || self.hidden_boxes.borrow().contains(&node_id) {
                continue;
            }

            let layout = *node.final_layout();
            let cx = self.element_cx(node, layout, Affine::translate(origin), None);
            let content_position = kurbo::Point {
                x: f64::from(layout.padding.left + layout.border.left),
                y: f64::from(layout.padding.top + layout.border.top),
            };
            cx.draw_text_input_text(scene, content_position);
            cx.draw_inline_layout(scene, content_position, kurbo::Rect::ZERO, None);

            if let Some(children) = &*node.layout_children.borrow() {
                for &child_id in children {
                    let Some(child) = self.dom.get_node(child_id) else {
                        continue;
                    };
                    if child.element_data().is_some() {
                        let location = child.final_layout().location;
                        let offset = Vec2::new(location.x.into(), location.y.into()) * self.scale;
                        stack.push((child_id, origin + offset));
                    }
                }
            }
        }
    }
}
