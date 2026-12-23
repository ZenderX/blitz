//! The font metrics a line box is measured by: its strut, and the parent font
//! `vertical-align` places a box against.

use parley::{FontContext, LayoutContext, TextStyle, WhiteSpaceCollapse};

use crate::node::TextBrush;

/// A style's primary font, in layout units.
#[derive(Clone, Copy, Default)]
pub(crate) struct FontMetrics {
    pub(crate) ascent: f32,
    pub(crate) descent: f32,
    pub(crate) line_height: f32,
    pub(crate) x_height: f32,
    pub(crate) font_size: f32,
}

pub(crate) fn font_metrics(
    layout_ctx: &mut LayoutContext<TextBrush>,
    font_ctx: &mut FontContext,
    scale: f32,
    style: &TextStyle<'_, '_, TextBrush>,
) -> FontMetrics {
    let mut builder = layout_ctx.tree_builder(font_ctx, scale, true, style);
    // The first available font is the one which has the space
    builder.set_white_space_mode(WhiteSpaceCollapse::Preserve);
    builder.push_text(" ");
    let (mut layout, _) = builder.build();
    layout.break_all_lines(None);
    let font_size = style.font_size * scale;
    layout
        .lines()
        .next()
        .and_then(|line| line.runs().next().map(|run| *run.metrics()))
        .map(|run| FontMetrics {
            ascent: run.ascent,
            descent: run.descent,
            line_height: run.line_height,
            x_height: run.x_height.unwrap_or(font_size * 0.5),
            font_size,
        })
        .unwrap_or_default()
}
