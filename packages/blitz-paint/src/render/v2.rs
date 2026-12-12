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
use crate::color::ToColorColor;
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
    // This page prints on the paper its context asks for, which may differ from the
    // document's starting sheet.
    let sheet = doc.page_sheet(page).unwrap_or(blitz_dom::PageSheet {
        size: page_box.size,
        margin: page_box.margin,
    });

    let paper = Rect::new(
        origin.x,
        origin.y,
        origin.x + f64::from(sheet.size.width) * scale,
        origin.y + f64::from(sheet.size.height) * scale,
    );
    let page_area = Rect::new(
        paper.x0 + f64::from(sheet.margin.left) * scale,
        paper.y0 + f64::from(sheet.margin.top) * scale,
        paper.x1 - f64::from(sheet.margin.right) * scale,
        paper.y1 - f64::from(sheet.margin.bottom) * scale,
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
        Affine::translate(origin),
        Vec2::new(
            -f64::from(sheet.margin.left),
            -f64::from(sheet.margin.top),
        ),
        origin,
        sheet.margin.left,
        sheet.margin.top,
        sheet.area().width,
        scale,
        page_clip,
        None,
        &selection,
        &mut context,
    );
    draw_margin_notes(
        scene,
        doc,
        &painter,
        page,
        origin,
        sheet.margin.left,
        sheet.margin.top,
        scale,
        page_clip,
        &selection,
        &mut context,
    );
    scene.pop_layer();
}

/// Paint the margin-note groups whose pagination places a piece on `page`.
///
/// A group's page fragments are in the page flow's coordinates: the block axis runs
/// through the whole document and the inline axis is page-local. The note root's own
/// box supplies that inline origin — the block shift is recomputed per fragment — so
/// the same transform works on pages where the root has no line of its own.
#[allow(clippy::too_many_arguments)]
fn draw_margin_notes(
    scene: &mut impl PaintScene,
    doc: &BaseDocument,
    painter: &super::BlitzDomPainter<'_, '_>,
    page: usize,
    paper_origin: Vec2,
    page_area_x: f32,
    page_area_y: f32,
    scale: f64,
    clip: Rect,
    selection: &SelectionPaint,
    context: &mut DrawTextContext,
) {
    // A paginated note box is page-local; the page area sits inside the paper's margin.
    let page_transform = Affine::translate((
        paper_origin.x + f64::from(page_area_x) * scale,
        paper_origin.y + f64::from(page_area_y) * scale,
    )) * Affine::scale(scale);
    for &root_id in doc.margin_note_roots() {
        let Some(node) = doc.get_node(root_id) else {
            continue;
        };
        let Some(text_layout) = node
            .element_data()
            .and_then(|element| element.inline_layout_data.as_ref())
        else {
            continue;
        };
        if text_layout.margin_note_groups.is_empty() {
            continue;
        }
        let position = node.absolute_position(0.0, 0.0);
        let layout = node.final_layout();
        let transform = Affine::translate(Vec2::new(
            paper_origin.x
                + f64::from(page_area_x + position.x + layout.border.left + layout.padding.left)
                    * scale,
            paper_origin.y
                + f64::from(page_area_y + position.y + layout.border.top + layout.padding.top)
                    * scale,
        ));
        for group in &text_layout.margin_note_groups {
            for fragment in &group.page_fragments {
                if fragment.page_index != page {
                    continue;
                }
                let note_transform = transform
                    * Affine::translate((
                        f64::from(group.inline_dx) * scale,
                        f64::from(group.inline_dy) * scale,
                    ));
                text::stroke_margin_note_group(
                    scene,
                    group,
                    Some(fragment),
                    doc,
                    note_transform,
                    page_transform,
                    scale,
                    root_id,
                    clip,
                    selection,
                    context,
                );
                // Atomic boxes inside the note (an inline-block badge, a replaced
                // image) are element boxes, not glyphs; the fragment tree does not
                // carry them, so paint them at the same page-shifted transform the
                // note's text uses.
                let shift = text::margin_note_fragment_shift(
                    group,
                    fragment,
                    doc,
                    note_transform,
                    page_transform,
                    scale,
                    root_id,
                );
                // An atomic box's own layout already carries its inline offset from
                // the note's placement; only the per-page block shift is still
                // missing. The note's `inline_dx`/`inline_dy` apply to its text
                // layout, not to element boxes.
                let atom_transform = transform * Affine::translate(shift);
                for line in group
                    .layout
                    .lines()
                    .skip(fragment.line_start)
                    .take(fragment.line_end.saturating_sub(fragment.line_start))
                {
                    for item in line.items() {
                        let parley::PositionedLayoutItem::InlineBox(inline_box) = item else {
                            continue;
                        };
                        if inline_box.kind != parley::InlineBoxKind::InFlow {
                            continue;
                        }
                        painter.render_element(
                            scene,
                            NodeId::from_u64(inline_box.id),
                            atom_transform,
                            clip,
                            false,
                            None,
                        );
                    }
                }
            }
        }
    }
}

/// Draw a fragment and its children.
#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_arguments)]
fn draw_fragment(
    scene: &mut impl PaintScene,
    doc: &BaseDocument,
    painter: &super::BlitzDomPainter<'_, '_>,
    fragment: &Fragment,
    parent_frame: Affine,
    parent_offset: Vec2,
    paper_origin: Vec2,
    page_area_x: f32,
    page_area_y: f32,
    page_area_width: f32,
    scale: f64,
    clip: Rect,
    inherited_clip: Option<Rect>,
    selection: &SelectionPaint,
    context: &mut DrawTextContext,
) {
    // `parent_frame` is the transform at the parent's border-box origin, so the child
    // contributes only its offset from that origin. A CSS transform on this box is
    // composed the way the v1 painter composes it, and its subtree moves with it.
    let css = doc
        .get_node(fragment.node)
        .and_then(|node| node.transform().as_deref().copied())
        .unwrap_or_default();
    let delta = Vec2::new(
        (f64::from(fragment.offset.x) - parent_offset.x) * scale,
        (f64::from(fragment.offset.y) - parent_offset.y) * scale,
    );
    let frame = parent_frame * Affine::translate(delta) * css;
    // A multi-column container's placements are clipped to their band: the band's rectangle is
    // page-local, like the fragment's own offset, so it moves onto the paper with the page.
    let mut band_clip = inherited_clip;
    let mut pushed_clip = false;
    if let Some(own) = fragment.clip {
        let own = Rect::new(
            f64::from(own.left),
            f64::from(own.top),
            f64::from(own.right),
            f64::from(own.bottom),
        );
        let clipped = band_clip.map_or(own, |inherited| inherited.intersect(own));
        if clipped.area() > 0.0 {
            let device = Rect::new(
                paper_origin.x + (f64::from(page_area_x) + clipped.x0) * scale,
                paper_origin.y + (f64::from(page_area_y) + clipped.y0) * scale,
                paper_origin.x + (f64::from(page_area_x) + clipped.x1) * scale,
                paper_origin.y + (f64::from(page_area_y) + clipped.y1) * scale,
            );
            scene.push_clip_layer(Fill::NonZero, Affine::IDENTITY, &device);
            pushed_clip = true;
        }
        band_clip = Some(clipped);
    }
    if !fragment.flags.content_only {
        draw_box(scene, doc, painter, fragment, frame, scale, clip);
    }
    if let Some(lines) = fragment.lines {
        draw_lines(
            scene,
            doc,
            painter,
            fragment.node,
            lines,
            fragment.offset.x + page_area_x,
            page_area_x,
            page_area_width,
            frame,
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
            frame,
            Vec2::new(f64::from(fragment.offset.x), f64::from(fragment.offset.y)),
            paper_origin,
            page_area_x,
            page_area_y,
            page_area_width,
            scale,
            clip,
            band_clip,
            selection,
            context,
        );
    }
    if pushed_clip {
        scene.pop_layer();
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
    frame: Affine,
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

    // A multi-column container's rules belong to the box, not to its content: they span the
    // columns of the row this fragment holds, including a declared column no content reached.
    let column_rules = if fragment.column_rules.is_empty() {
        None
    } else {
        use style::values::computed::BorderStyle;
        let column = style_arc.get_column();
        if matches!(
            column.column_rule_style,
            BorderStyle::None | BorderStyle::Hidden
        ) {
            None
        } else {
            let width = column.column_rule_width.0.to_f32_px().max(0.0);
            let colour = column
                .column_rule_color
                .resolve_to_absolute(&style_arc.clone_color())
                .as_srgb_color();
            (width > 0.0 && colour != Color::TRANSPARENT).then_some((width, colour))
        }
    };

    let css_frame = super::create_css_rect(&style_arc, &layout, scale);
    let cx = super::ElementCx {
        context: painter,
        frame: css_frame,
        style: style_arc,
        scale,
        node,
        element,
        transform: frame,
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
    if let Some((width, colour)) = column_rules {
        let half = width / 2.0;
        for rule in &fragment.column_rules {
            let centre = (rule.left + rule.right) / 2.0;
            let local = |x: f32, y: f32| {
                frame
                    * kurbo::Point::new(
                        (f64::from(x) - f64::from(fragment.offset.x)) * scale,
                        (f64::from(y) - f64::from(fragment.offset.y)) * scale,
                    )
            };
            let top_left = local(centre - half, rule.top);
            let bottom_right = local(centre + half, rule.bottom);
            let rect = Rect::new(top_left.x, top_left.y, bottom_right.x, bottom_right.y);
            scene.fill(Fill::NonZero, Affine::IDENTITY, colour, None, &rect);
        }
    }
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
    painter: &super::BlitzDomPainter<'_, '_>,
    node_id: NodeId,
    lines: LineRange,
    fragment_x: f32,
    page_area_left: f32,
    page_area_width: f32,
    frame: Affine,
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
    // The frame is at the fragment's border-box origin; text hangs off its content box.
    let content_frame = frame
        * Affine::translate((
            f64::from(layout.border.left + layout.padding.left) * scale,
            f64::from(layout.border.top + layout.padding.top) * scale,
        ));

    #[cfg(feature = "writing-mode")]
    let vertical = crate::text::vertical_text(doc, node_id, scale);
    #[cfg(not(feature = "writing-mode"))]
    let vertical = None;

    // How wide the fragment's content box is along the block axis. For a horizontal flow
    // that is the inline root's own layout width. A `vertical-rl` root measures its inline
    // axis there instead, and the page shows a slice of its block axis right-aligned to
    // the page area, so the slice's depth is what the page area has left of the root's
    // content edge.
    #[cfg(feature = "writing-mode")]
    let vertical_slice = vertical.is_some_and(|vertical| vertical.block_axis_starts_at_right);
    #[cfg(not(feature = "writing-mode"))]
    let vertical_slice = false;
    let content_block_width = if vertical_slice {
        (page_area_width
            - (fragment_x - page_area_left + layout.border.left + layout.padding.left))
            .max(0.0)
    } else {
        (layout.size.width
            - layout.border.left
            - layout.border.right
            - layout.padding.left
            - layout.padding.right)
            .max(0.0)
    };

    // The fragment's content box starts at its first line's block-start. Parley places later
    // lines relative to the layout origin, so shift the origin back by the first line's own
    // block offset; the fragment height in the tree was measured the same way. A vertical
    // flow's block axis is physical x (mirrored for `vertical-rl`), and Parley's block extent
    // is the inline root's full text, so the fragment's first line sits at the page's content
    // block-start after shifting by the full extent too.
    // An interline note is painted in the slot before its body line, so a fragment
    // starting at a line starts at that slot. The plain case is the line's own top.
    let first_line_top = f64::from(if text_layout.interline.is_some() {
        text_layout
            .line_block_starts()
            .get(lines.start as usize)
            .copied()
            .unwrap_or_else(|| first_line.metrics().block_min_coord)
    } else {
        first_line.metrics().block_min_coord
    });
    // The fragment's first line sits at its content box's block start; Parley measured every
    // line from the layout origin, so shift the origin back by that first line's offset. A
    // `vertical-rl` fragment right-aligns the slice inside the page area.
    let transform = match vertical.as_ref() {
        #[cfg(feature = "writing-mode")]
        Some(vertical) => {
            let x = if vertical.block_axis_starts_at_right {
                f64::from(content_block_width) * scale + first_line_top
                    - f64::from(vertical.block_extent)
            } else {
                -first_line_top
            };
            content_frame * Affine::translate((x, 0.0))
        }
        #[cfg(not(feature = "writing-mode"))]
        Some(_) => unreachable!(),
        None => content_frame * Affine::translate((0.0, -first_line_top)),
    };
    #[cfg(debug_assertions)]
    if std::env::var_os("CUOTUO_DEBUG_V2_PAINT").is_some() {
        eprintln!(
            "v2 draw {node_id:?} lines {}..{} fragment_x {fragment_x} first_top {first_line_top}",
            lines.start, lines.end
        );
    }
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

    // Inline and interline notes hang off the lines of this fragment. Both layouts are
    // separate from the paragraph's line stream, so the body text above never draws
    // them; each one is culled to this page's clip.
    text::stroke_inline_notes(
        scene,
        text_layout,
        doc,
        transform,
        scale,
        node_id,
        cull_rect,
        selection,
        context,
        lines.start as usize..lines.end as usize,
    );
    text::stroke_interline_notes(
        scene,
        text_layout,
        doc,
        transform,
        scale,
        node_id,
        cull_rect,
        selection,
        context,
    );
    // Atomic boxes inside the interlinear slots are element boxes; paint each one
    // that belongs to a slot of this fragment's lines, at the same layout transform
    // the note glyphs use.
    if let Some(stream) = text_layout.interline.as_ref() {
        let slots: Vec<usize> = text_layout
            .interline_body_slots
            .iter()
            .enumerate()
            .filter(|(line, _)| *line >= lines.start as usize && *line < lines.end as usize)
            .map(|(_, &slot)| slot)
            .collect();
        for (index, interline_line) in text_layout.interline_lines.iter().enumerate() {
            if !slots.contains(&interline_line.slot_index) {
                continue;
            }
            let Some(stream_line) = stream.layout.get(index) else {
                continue;
            };
            for item in stream_line.items() {
                let parley::PositionedLayoutItem::InlineBox(inline_box) = item else {
                    continue;
                };
                if inline_box.kind != parley::InlineBoxKind::InFlow {
                    continue;
                }
                painter.render_element(
                    scene,
                    NodeId::from_u64(inline_box.id),
                    transform,
                    clip,
                    false,
                    None,
                );
            }
        }
    }

    // Margin notes cannot be drawn from the fragment alone: a note continues through
    // pages on which the inline root that owns it has no line at all, so a page-wide
    // pass (`draw_margin_notes`) paints them from the note roots instead.
}
