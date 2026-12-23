//! Where an atomic inline box sits in its line: the baseline it takes from its content,
//! and the offset `vertical-align` moves it by.

use parley::BoxAlign;
use style::values::computed::{CSSPixelLength, Display};
use style::values::generics::box_::{BaselineShift, BaselineShiftKeyword};
use style::values::specified::box_::{AlignmentBaseline, DisplayInside};
use taffy::Position;

use super::line_fonts::{FontMetrics, font_metrics};
use super::replaced::is_replaced_element;
use crate::{BaseDocument, NodeId, local_name, stylo_to_parley};

/// The end of the content a baseline is taken from.
#[derive(Clone, Copy, PartialEq)]
enum End {
    First,
    Last,
}

/// A laid-out border box: its height, and its padding and border widths.
#[derive(Clone, Copy)]
pub(crate) struct BorderBox {
    pub(crate) height: f32,
    pub(crate) padding_border: taffy::Rect<f32>,
}

impl BaseDocument {
    /// The baseline of an atomic inline box, from the top of its border box. `None`
    /// when it has none, and so sits by its bottom margin edge.
    ///
    /// `taffy_first` is the first baseline its own layout reported.
    pub(crate) fn atomic_baseline(
        &mut self,
        node_id: NodeId,
        border_box: BorderBox,
        taffy_first: Option<f32>,
    ) -> Option<f32> {
        let node = &self.nodes[node_id];
        let inside = node.primary_styles()?.clone_display().inside();
        // A button centres its content itself, and an empty one sits by its content box
        if node.data.is_element_with_tag_name(&local_name!("button")) {
            let end = match inside {
                DisplayInside::Flex | DisplayInside::Grid => End::First,
                _ => End::Last,
            };
            let content_bottom = border_box.height - border_box.padding_border.bottom;
            let baseline = self.content_baseline(node_id, border_box, end);
            return Some(baseline.unwrap_or(content_bottom));
        }
        match inside {
            DisplayInside::Flex => {
                taffy_first.or_else(|| self.content_baseline(node_id, border_box, End::First))
            }
            // Taffy reports a grid's baseline only from items aligned to it
            DisplayInside::Grid | DisplayInside::Table => self
                .content_baseline(node_id, border_box, End::First)
                .or(taffy_first),
            _ if node.clips_own_overflow() => None,
            _ => self.content_baseline(node_id, border_box, End::Last),
        }
    }

    fn content_baseline(
        &mut self,
        node_id: NodeId,
        border_box: BorderBox,
        end: End,
    ) -> Option<f32> {
        let node = &self.nodes[node_id];
        let element = node.element_data()?;
        let tag = &element.name.local;
        if *tag == local_name!("input") || *tag == local_name!("select") {
            return match element.attr(local_name!("type")) {
                Some("checkbox" | "radio") => Some(border_box.height),
                Some("range" | "color" | "image" | "file" | "hidden") => None,
                _ => self.control_text_baseline(node_id, border_box),
            };
        }
        if is_replaced_element(tag) || *tag == local_name!("textarea") {
            return None;
        }

        if node.flags.is_inline_root()
            && let Some(inline) = element.inline_layout_data.as_deref()
        {
            let mut lines = inline
                .layout
                .lines()
                .filter(|line| line.metrics().line_height > 0.0);
            let line = match end {
                End::First => lines.next(),
                End::Last => lines.next_back(),
            };
            return line.map(|line| {
                line.metrics().baseline / inline.layout.scale() + border_box.padding_border.top
            });
        }

        let mut children = node.layout_children.borrow().clone()?;
        if end == End::Last {
            children.reverse();
        }
        children.into_iter().find_map(|child_id| {
            let child = &self.nodes[child_id];
            let style = child.style();
            #[cfg(feature = "floats")]
            if style.float.is_floated() {
                return None;
            }
            if style.display == taffy::Display::None || style.position == Position::Absolute {
                return None;
            }
            let layout = *child.unrounded_layout();
            let child_box = BorderBox {
                height: layout.size.height,
                padding_border: layout.padding + layout.border,
            };
            self.content_baseline(child_id, child_box, end)
                .map(|baseline| layout.location.y + baseline)
        })
    }

    /// The baseline of the one line a text control centres in its content box.
    fn control_text_baseline(&mut self, node_id: NodeId, border_box: BorderBox) -> Option<f32> {
        let font = self.css_font_metrics(node_id)?;
        let pb = border_box.padding_border;
        let content_height = border_box.height - pb.top - pb.bottom;
        Some(pb.top + (content_height - font.ascent - font.descent) / 2.0 + font.ascent)
    }

    /// The metrics of `node_id`'s font, in CSS pixels.
    fn css_font_metrics(&mut self, node_id: NodeId) -> Option<FontMetrics> {
        let style = stylo_to_parley::style(node_id, &*self.nodes[node_id].primary_styles()?);
        let scale = self.viewport.scale();
        let mut font_ctx = self.font_ctx.lock().unwrap();
        let font = font_metrics(&mut self.layout_ctx, &mut font_ctx, scale, &style);
        Some(FontMetrics {
            ascent: (font.ascent / scale).round(),
            descent: (font.descent / scale).round(),
            line_height: font.line_height / scale,
            x_height: font.x_height / scale,
            font_size: font.font_size / scale,
        })
    }

    /// Where `vertical-align` puts a box `height` tall (its margin box) whose own
    /// baseline is `ascent` below its top. All lengths are CSS pixels.
    pub(crate) fn box_align(&mut self, node_id: NodeId, height: f32, ascent: f32) -> BoxAlign {
        let node = &self.nodes[node_id];
        let Some(style) = node.primary_styles() else {
            return BoxAlign::Baseline(ascent);
        };
        let alignment = style.clone_alignment_baseline();
        let shift = style.clone_baseline_shift();
        let display: Display = style.clone_display();
        drop(style);
        let parent = node.layout_parent.get();
        // Internal table boxes take `vertical-align` for their cells' content
        if display.is_contents() {
            return BoxAlign::Baseline(ascent);
        }
        let parent_font = |doc: &mut Self| {
            parent
                .and_then(|id| doc.css_font_metrics(id))
                .unwrap_or_default()
        };
        let aligned = match alignment {
            AlignmentBaseline::Baseline => ascent,
            AlignmentBaseline::TextTop => parent_font(self).ascent,
            AlignmentBaseline::TextBottom => height - parent_font(self).descent,
            AlignmentBaseline::Middle => (height + parent_font(self).x_height) / 2.0,
        };
        let raise = match shift {
            BaselineShift::Keyword(BaselineShiftKeyword::Top) => return BoxAlign::Top,
            BaselineShift::Keyword(BaselineShiftKeyword::Bottom) => return BoxAlign::Bottom,
            BaselineShift::Keyword(BaselineShiftKeyword::Sub) => {
                -(parent_font(self).font_size / 5.0 + 1.0)
            }
            BaselineShift::Keyword(BaselineShiftKeyword::Super) => {
                parent_font(self).font_size / 3.0 + 1.0
            }
            BaselineShift::Keyword(BaselineShiftKeyword::Center) => 0.0,
            // A percentage is of the box's own line height
            BaselineShift::Length(length) => {
                // The initial value needs no font to be shaped
                let zero = length.to_length().is_some_and(|length| length.px() == 0.0);
                if zero {
                    0.0
                } else {
                    let line_height = self
                        .css_font_metrics(node_id)
                        .map_or(0.0, |font| font.line_height);
                    length.resolve(CSSPixelLength::new(line_height)).px()
                }
            }
        };
        BoxAlign::Baseline(aligned + raise)
    }
}
