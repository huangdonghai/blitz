//! Painting a page from the fragment tree (v2).
//!
//! The v1 painter walks one continuous layout tree and clips it to each band. This painter walks
//! the fragments the v2 layout produced instead: each box is drawn at the position its fragment
//! recorded, and each inline root draws only the lines its fragment holds. A line therefore
//! belongs to exactly one page, and the page's clip is the page area rather than the break point,
//! so glyph ink that reaches past the line box is not shaved by the cut.

use anyrender::PaintScene;
use blitz_dom::{BaseDocument, Fragment, LineRange, NodeId};
use kurbo::{Affine, Rect, Vec2};
use peniko::{Color, Fill};
use style::properties::generated::longhands::box_decoration_break::computed_value::T as BoxDecorationBreak;

use super::background;
use crate::selection::SelectionPaint;
use crate::text::{self, DrawTextContext};

/// Paint one page of a fragment-tree document.
///
/// `origin` is the paper's top-left corner in surface pixels. `clip` is the surface region the
/// page may paint into; the page is clipped to its paper inside it.
pub(crate) fn paint_page(
    scene: &mut impl PaintScene,
    doc: &BaseDocument,
    page: usize,
    origin: Vec2,
    scale: f64,
    clip: Rect,
) {
    let Some(tree) = doc.fragment_tree() else {
        return;
    };
    let Some(fragment) = tree.page(page) else {
        return;
    };
    let Some(page_box) = doc.page_box() else {
        return;
    };

    let paper = Rect::new(
        origin.x,
        origin.y,
        origin.x + f64::from(page_box.size.width) * scale,
        origin.y + f64::from(page_box.size.height) * scale,
    );
    let page_area = Rect::new(
        paper.x0 + f64::from(page_box.margin.left) * scale,
        paper.y0 + f64::from(page_box.margin.top) * scale,
        paper.x1 - f64::from(page_box.margin.right) * scale,
        paper.y1 - f64::from(page_box.margin.bottom) * scale,
    );
    scene.fill(Fill::NonZero, Affine::IDENTITY, Color::WHITE, None, &paper);
    let visible = paper.intersect(clip);
    if visible.area() <= 0.0 {
        return;
    }

    // A document whose root has no principal box paints no page context, exactly as the v1
    // painter's `root_has_principal_box` gate leaves the paper white.
    let root_hidden = doc
        .get_node(doc.root_element().id)
        .is_some_and(|node| node.taffy_display() == taffy::Display::None);
    if !root_hidden {
        let page_background = if fragment.flags.is_blank {
            page_box.blank_background()
        } else if let Some(name) = fragment.page_name {
            page_box
                .named_background(name)
                .unwrap_or_else(|| page_box.background_for_page(page))
        } else {
            page_box.background_for_page(page)
        };
        background::draw_page_background(
            scene,
            &page_background.styles,
            &page_background.images,
            paper,
            page_area,
            visible,
            scale,
        );
    }

    // The page area is the fragmentainer. Clipping here, rather than at the break point, is what
    // lets a line's ink reach the edge of the space the page actually has.
    #[cfg(debug_assertions)]
    if std::env::var_os("CUOTUO_DEBUG_V2_PAINT").is_some() {
        eprintln!("v2 paint page {page}: origin {origin:?} paper {paper:?} area {page_area:?}");
    }
    let page_clip = page_area.intersect(clip);
    scene.push_clip_layer(Fill::NonZero, Affine::IDENTITY, &page_clip);
    let selection = SelectionPaint::new(doc, clip, false);
    let custom_widget_scenes = crate::CustomWidgetSceneMap::new();
    let painter = super::BlitzDomPainter::new(
        doc,
        scale,
        page_clip.width().max(1.0) as u32,
        page_clip.height().max(1.0) as u32,
        0.0,
        0.0,
        &custom_widget_scenes,
        false,
    );
    let mut context = DrawTextContext::default();
    draw_fragment(
        scene,
        doc,
        &painter,
        fragment,
        origin,
        page_box.margin.left,
        page_box.margin.top,
        scale,
        page_clip,
        &selection,
        &mut context,
    );
    scene.pop_layer();
}

/// Draw a fragment and its children.
#[allow(clippy::too_many_arguments)]
fn draw_fragment(
    scene: &mut impl PaintScene,
    doc: &BaseDocument,
    painter: &super::BlitzDomPainter<'_, '_>,
    fragment: &Fragment,
    paper_origin: Vec2,
    page_area_x: f32,
    page_area_y: f32,
    scale: f64,
    clip: Rect,
    selection: &SelectionPaint,
    context: &mut DrawTextContext,
) {
    draw_box(
        scene,
        doc,
        painter,
        fragment,
        paper_origin.x,
        paper_origin.y,
        page_area_x,
        page_area_y,
        scale,
        clip,
    );
    if let Some(lines) = fragment.lines {
        draw_lines(
            scene,
            doc,
            fragment.node,
            lines,
            fragment.offset.x + page_area_x,
            fragment.offset.y + page_area_y,
            paper_origin,
            scale,
            clip,
            selection,
            context,
        );
    }
    for child in &fragment.children {
        draw_fragment(
            scene,
            doc,
            painter,
            child,
            paper_origin,
            page_area_x,
            page_area_y,
            scale,
            clip,
            selection,
            context,
        );
    }
}

/// Draw one fragment's background and border.
///
/// The frame is the fragment's own border box. `box-decoration-break: slice` (the default) does
/// not draw the edge at a break, so the bottom edge is dropped while the box continues and the
/// top edge while it is a continuation; `clone` keeps every edge on every fragment.
#[allow(clippy::too_many_arguments)]
fn draw_box(
    scene: &mut impl PaintScene,
    doc: &BaseDocument,
    painter: &super::BlitzDomPainter<'_, '_>,
    fragment: &Fragment,
    paper_x: f64,
    paper_y: f64,
    page_area_x: f32,
    page_area_y: f32,
    scale: f64,
    clip: Rect,
) {
    let Some(node) = doc.get_node(fragment.node) else {
        return;
    };
    let Some(element) = node.element_data() else {
        return;
    };
    let Some(styles) = node.primary_styles() else {
        return;
    };
    let style_arc = (*styles).clone();

    let mut layout = *node.unrounded_layout();
    layout.size = fragment.size;
    if styles.get_border().box_decoration_break != BoxDecorationBreak::Clone {
        if !fragment.flags.is_first {
            layout.border.top = 0.0;
            layout.padding.top = 0.0;
        }
        if !fragment.flags.is_last {
            layout.border.bottom = 0.0;
            layout.padding.bottom = 0.0;
        }
    }

    let frame = super::create_css_rect(&style_arc, &layout, scale);
    let origin = Vec2::new(
        paper_x + f64::from(fragment.offset.x + page_area_x) * scale,
        paper_y + f64::from(fragment.offset.y + page_area_y) * scale,
    );
    let cx = super::ElementCx {
        context: painter,
        frame,
        style: style_arc,
        scale,
        node,
        element,
        transform: Affine::translate(origin),
        clip_rect: clip,
        page_content_clip: None,
        band_applied: false,
        frag: None,
        #[cfg(feature = "svg")]
        svg: None,
        text_input: None,
        list_item: None,
        devtools: doc.devtools(),
        custom_widget_scene: None,
    };
    // A CSS mask applies to the element's rendered group, so the box's own paint is drawn
    // through the same isolation layer the v1 painter uses.
    let mask_layer = cx.maybe_push_css_mask_layer(scene);
    cx.draw_background(scene);
    cx.draw_border(scene);
    cx.draw_image(scene);
    #[cfg(feature = "svg")]
    cx.draw_svg(scene);
    cx.maybe_pop_css_mask_layer(scene, mask_layer);
}

/// Paint the lines of one inline-root fragment.
#[allow(clippy::too_many_arguments)]
fn draw_lines(
    scene: &mut impl PaintScene,
    doc: &BaseDocument,
    node_id: NodeId,
    lines: LineRange,
    fragment_x: f32,
    fragment_y: f32,
    paper_origin: Vec2,
    scale: f64,
    clip: Rect,
    selection: &SelectionPaint,
    context: &mut DrawTextContext,
) {
    let Some(node) = doc.get_node(node_id) else {
        return;
    };
    let Some(text_layout) = node
        .element_data()
        .and_then(|element| element.inline_layout_data.as_ref())
    else {
        return;
    };
    let Some(first_line) = text_layout.layout.get(lines.start as usize) else {
        return;
    };

    let layout = node.unrounded_layout();
    let content_left = fragment_x + layout.border.left + layout.padding.left;
    let content_top = fragment_y + layout.border.top + layout.padding.top;
    let content_block_width = (layout.size.width
        - layout.border.left
        - layout.border.right
        - layout.padding.left
        - layout.padding.right)
        .max(0.0);

    #[cfg(feature = "writing-mode")]
    let vertical = crate::text::vertical_text(doc, node_id, scale);
    #[cfg(not(feature = "writing-mode"))]
    let vertical = None;

    // The fragment's content box starts at its first line's block-start. Parley places later
    // lines relative to the layout origin, so shift the origin back by the first line's own
    // block offset; the fragment height in the tree was measured the same way. A vertical
    // flow's block axis is physical x (mirrored for `vertical-rl`), and Parley's block extent
    // is the inline root's full text, so the fragment's first line sits at the page's content
    // block-start after shifting by the full extent too.
    let first_line_top = f64::from(first_line.metrics().block_min_coord);
    let device_origin = match vertical.as_ref() {
        #[cfg(feature = "writing-mode")]
        Some(vertical) => {
            let content_left_device = paper_origin.x + f64::from(content_left) * scale;
            let x = if vertical.block_axis_starts_at_right {
                content_left_device
                    + f64::from(content_block_width) * scale
                    + first_line_top
                    - f64::from(vertical.block_extent)
            } else {
                content_left_device - first_line_top
            };
            Vec2::new(x, paper_origin.y + f64::from(content_top) * scale)
        }
        #[cfg(not(feature = "writing-mode"))]
        Some(_) => unreachable!(),
        None => Vec2::new(
            paper_origin.x + f64::from(content_left) * scale,
            paper_origin.y + f64::from(content_top) * scale - first_line_top,
        ),
    };
    #[cfg(debug_assertions)]
    if std::env::var_os("CUOTUO_DEBUG_V2_PAINT").is_some() {
        eprintln!(
            "v2 draw {node_id:?} lines {}..{} fragment ({fragment_x},{fragment_y}) origin {device_origin:?} first_top {first_line_top}",
            lines.start, lines.end
        );
    }
    let transform = Affine::translate(device_origin);
    let cull_rect = if transform.determinant().abs() < f64::EPSILON {
        Rect::new(f64::NEG_INFINITY, f64::NEG_INFINITY, f64::INFINITY, f64::INFINITY)
    } else {
        transform.inverse().transform_rect_bbox(Rect::new(
            paper_origin.x,
            paper_origin.y,
            paper_origin.x + 1.0e9,
            paper_origin.y + 1.0e9,
        ))
    };

    // Inline boxes (badges and other decorated spans) draw their backgrounds behind the glyphs,
    // for the same line range as the text.
    text::draw_inline_backgrounds(
        scene,
        text_layout
            .layout
            .lines()
            .skip(lines.start as usize)
            .take((lines.end - lines.start) as usize),
        doc,
        transform,
        node_id,
        vertical.as_ref(),
    );

    // The highlight is drawn under the glyphs and only for the lines this fragment holds; a
    // selection that spans pages therefore highlights each page's own fragment, never the part
    // clipped away on another page.
    for &range in selection.ranges(node_id) {
        text::draw_text_selection(
            scene,
            selection,
            &text_layout.layout,
            transform,
            range,
            vertical.as_ref(),
            lines.start as usize..lines.end as usize,
        );
    }

    text::stroke_text(
        scene,
        text_layout
            .layout
            .lines()
            .skip(lines.start as usize)
            .take((lines.end - lines.start) as usize)
            .filter(|line| {
                // A cloned page row of a multi-column container carries the full line range,
                // shifted so only its row is on this page. Cull the lines that land elsewhere
                // instead of drawing them into the clip.
                let top = transform * kurbo::Point::new(0.0, f64::from(line.metrics().block_min_coord));
                let bottom =
                    transform * kurbo::Point::new(0.0, f64::from(line.metrics().block_max_coord));
                bottom.y >= clip.y0 && top.y <= clip.y1
            }),
        doc,
        transform,
        scale,
        node_id,
        cull_rect,
        context,
    );
}
