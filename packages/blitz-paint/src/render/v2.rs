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

    let page_background = page_box.background_for_page(page);
    background::draw_page_background(
        scene,
        &page_background.styles,
        &page_background.images,
        paper,
        page_area,
        visible,
        scale,
    );

    // The page area is the fragmentainer. Clipping here, rather than at the break point, is what
    // lets a line's ink reach the edge of the space the page actually has.
    #[cfg(debug_assertions)]
    if std::env::var_os("CUOTUO_DEBUG_V2_PAINT").is_some() {
        eprintln!("v2 paint page {page}: origin {origin:?} paper {paper:?} area {page_area:?}");
    }
    scene.push_clip_layer(Fill::NonZero, Affine::IDENTITY, &page_area.intersect(clip));
    let selection = SelectionPaint::new(doc, clip, false);
    let mut context = DrawTextContext::default();
    draw_fragment(
        scene,
        doc,
        fragment,
        origin,
        page_box.margin.left,
        page_box.margin.top,
        scale,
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
    fragment: &Fragment,
    paper_origin: Vec2,
    page_area_x: f32,
    page_area_y: f32,
    scale: f64,
    selection: &SelectionPaint,
    context: &mut DrawTextContext,
) {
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
            selection,
            context,
        );
    }
    for child in &fragment.children {
        draw_fragment(
            scene,
            doc,
            child,
            paper_origin,
            page_area_x,
            page_area_y,
            scale,
            selection,
            context,
        );
    }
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

    // The fragment's content box starts at its first line's block-start. Parley places later
    // lines relative to the layout origin, so shift the origin back by the first line's own
    // block offset; the fragment height in the tree was measured the same way.
    let first_line_top = f64::from(first_line.metrics().block_min_coord);
    let device_origin = Vec2::new(
        paper_origin.x + f64::from(content_left) * scale,
        paper_origin.y + f64::from(content_top) * scale - first_line_top,
    );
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
        None,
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
            None,
            lines.start as usize..lines.end as usize,
        );
    }

    text::stroke_text(
        scene,
        text_layout
            .layout
            .lines()
            .skip(lines.start as usize)
            .take((lines.end - lines.start) as usize),
        doc,
        transform,
        scale,
        node_id,
        cull_rect,
        context,
    );
}
