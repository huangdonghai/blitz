//! Painting a page from the fragment tree (v2).
//!
//! The v1 painter walks one continuous layout tree and clips it to each band. This painter walks
//! the fragments the v2 layout produced instead: each box is drawn at the position its fragment
//! recorded, and each inline root draws only the lines its fragment holds. A line therefore
//! belongs to exactly one page. The page's clip is its sheet — the bleed area, at present the
//! paper — not the page area: the page area is the layout fragmentainer, so ink that overflows
//! it (hanging punctuation, ink overflow, boxes positioned into the margin) is painted out to the
//! sheet's edge, and only boxes that clip their own overflow are cut inside it.

use anyrender::PaintScene;
use blitz_dom::{BaseDocument, Fragment, LineRange, NodeId};
use kurbo::{Affine, Rect, Vec2};
use peniko::{Color, Fill};
use style::properties::generated::longhands::box_decoration_break::computed_value::T as BoxDecorationBreak;
use style::values::computed::{Contain, Overflow};
use style::values::specified::box_::{DisplayInside, DisplayOutside};

use super::background;
use crate::color::ToColorColor;
use crate::filters::convert_filters;
use crate::selection::{SelectionGeometry, SelectionPaint};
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
    selection: SelectionPaint,
) -> SelectionGeometry {
    let Some(tree) = doc.fragment_tree() else {
        return SelectionGeometry::default();
    };
    let Some(fragment) = tree.page(page) else {
        return SelectionGeometry::default();
    };
    let Some(page_box) = doc.page_box() else {
        return SelectionGeometry::default();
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
        return SelectionGeometry::default();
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

    // The page area lays the flow out; it is not a paint boundary (CSS Page 3 §3, §7.3). The
    // page's content is clipped to its sheet — the bleed area once pages have one — so hanging
    // punctuation and other ink overflow reaches the paper margin instead of being shaved at the
    // page area's edge. Boxes that clip their own overflow still clip inside the sheet.
    #[cfg(debug_assertions)]
    if std::env::var_os("CUOTUO_DEBUG_V2_PAINT").is_some() {
        eprintln!("v2 paint page {page}: origin {origin:?} paper {paper:?} area {page_area:?}");
    }
    scene.push_clip_layer(Fill::NonZero, Affine::IDENTITY, &visible);
    let custom_widget_scenes = crate::CustomWidgetSceneMap::new();
    let painter = super::BlitzDomPainter::new(
        doc,
        scale,
        visible.width().max(1.0) as u32,
        visible.height().max(1.0) as u32,
        0.0,
        0.0,
        &custom_widget_scenes,
        &selection,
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
        visible,
        None,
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
        visible,
        &selection,
        &mut context,
    );
    scene.pop_layer();
    selection.into_geometry()
}

/// Paint a screen document's single page from its fragment tree.
///
/// A screen document has no paper and no page margin: the viewport is the fragmentainer, and
/// its scroll offset decides which part of the page shows. `origin` is the surface position of
/// the document's own origin (so it moves up and left as the document scrolls). The page's
/// fragments are in document coordinates; the tree is a layout product and scrolling does not
/// rebuild it.
pub(crate) fn paint_screen_page(
    scene: &mut impl PaintScene,
    doc: &BaseDocument,
    origin: Vec2,
    scale: f64,
    clip: Rect,
    selection: SelectionPaint,
) -> SelectionGeometry {
    let Some(tree) = doc.fragment_tree() else {
        return SelectionGeometry::default();
    };
    let Some(fragment) = tree.page(0) else {
        return SelectionGeometry::default();
    };
    let viewport = doc.viewport();
    let area_width = (viewport.window_size.0 as f64 / scale) as f32;
    // `origin` moves with the scroll offset, so it is the document origin on the surface,
    // not the viewport's corner: the visible viewport is the region the caller clipped to.
    let page_clip = clip;
    if page_clip.area() <= 0.0 {
        return SelectionGeometry::default();
    }
    // A document whose root has no principal box paints nothing, exactly as the printed page
    // and the v1 screen painter leave the surface to its own background.
    let root_hidden = doc
        .get_node(doc.root_element().id)
        .is_some_and(|node| node.taffy_display() == taffy::Display::None);
    if root_hidden {
        return SelectionGeometry::default();
    }

    // The root element's background, or the body's when the root has none, propagates to the
    // document canvas. The v1 screen painter fills the window with it; a canvas without an
    // `html` box of its own (a stylesheet sets only the body's) still paints the body's colour
    // across the whole viewport.
    let root = doc.root_element();
    let background_color = {
        use style::values::generics::color::GenericColor;
        let html_color = root
            .primary_styles()
            .map(|styles| styles.clone_background_color())
            .unwrap_or(GenericColor::TRANSPARENT_BLACK);
        if html_color == GenericColor::TRANSPARENT_BLACK {
            root.children
                .iter()
                .find_map(|id| {
                    doc.get_node(*id)
                        .filter(|node| {
                            node.data
                                .is_element_with_tag_name(&blitz_dom::local_name!("body"))
                        })
                        .and_then(|body| body.primary_styles())
                        .map(|styles| {
                            let current_color = styles.clone_color();
                            styles
                                .clone_background_color()
                                .resolve_to_absolute(&current_color)
                        })
                })
        } else {
            let current_color = root
                .primary_styles()
                .expect("the root's background resolves only with a style")
                .clone_color();
            Some(html_color.resolve_to_absolute(&current_color))
        }
    };
    if let Some(color) = background_color {
        let color = color.as_srgb_color();
        if color.components[3] > 0.0 {
            // The canvas paints the viewport, wherever the scroll has moved the document
            // origin: `clip` is the visible viewport region on the surface.
            scene.fill(Fill::NonZero, Affine::IDENTITY, color, None, &clip);
        }
    }

    #[cfg(debug_assertions)]
    if std::env::var_os("CUOTUO_DEBUG_V2_PAINT").is_some() {
        eprintln!("v2 paint screen: origin {origin:?} clip {page_clip:?}");
    }
    scene.push_clip_layer(Fill::NonZero, Affine::IDENTITY, &page_clip);
    let custom_widget_scenes = crate::CustomWidgetSceneMap::new();
    let painter = super::BlitzDomPainter::new(
        doc,
        scale,
        page_clip.width().max(1.0) as u32,
        page_clip.height().max(1.0) as u32,
        0.0,
        0.0,
        &custom_widget_scenes,
        &selection,
    );
    let mut context = DrawTextContext::default();
    draw_fragment(
        scene,
        doc,
        &painter,
        fragment,
        Affine::translate(origin),
        Vec2::ZERO,
        origin,
        0.0,
        0.0,
        area_width,
        scale,
        page_clip,
        None,
        Some(Vec2::new(
            doc.viewport_scroll().x,
            doc.viewport_scroll().y,
        )),
        &selection,
        &mut context,
    );
    scene.pop_layer();
    selection.into_geometry()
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
                        );
                    }
                }
            }
        }
    }
}

/// Draw a fragment and its children.
///
/// `screen_scroll` is the viewport scroll offset in CSS pixels when the page is a screen
/// document's viewport page. It pins `position: fixed` boxes to the viewport and enables the
/// viewport behaviours a continuous flow has but a printed page does not: opacity/filter groups
/// and `visibility`. A printed page passes `None`. Per-box overflow clipping applies to both:
/// a page's clip is its sheet, so a box that clips its own content has to do so itself.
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
    screen_scroll: Option<Vec2>,
    selection: &SelectionPaint,
    context: &mut DrawTextContext,
) {
    let screen = screen_scroll.is_some();
    let node = doc.get_node(fragment.node);
    if screen {
        // A hidden box paints nothing, and neither does its subtree (`visibility` overrides
        // inside the subtree are not modelled by the v1 painter either).
        if node
            .and_then(|node| node.primary_styles())
            .is_some_and(|styles| {
                use style::properties::generated::longhands::visibility::computed_value::T as Visibility;
                styles.get_inherited_box().visibility != Visibility::Visible
            })
        {
            return;
        }
        // A fully transparent group has nothing to composite.
        if node
            .and_then(|node| node.primary_styles())
            .is_some_and(|styles| styles.get_effects().opacity == 0.0)
        {
            return;
        }
    }
    // `parent_frame` is the transform at the parent's border-box origin, so the child
    // contributes only its offset from that origin. A CSS transform on this box is
    // composed the way the v1 painter composes it, and its subtree moves with it.
    let css = node
        .and_then(|node| node.transform().as_deref().copied())
        .unwrap_or_default();
    // CSS Writing Modes 3 §9.1.3: a `text-combine-upright` composition may advance no more than
    // one em. Its contents are laid out at their natural width and compressed into the square,
    // centred — the same adjustment the v1 painter applies.
    let combine_transform = match node.and_then(|node| super::text_combine_adjustment(node, scale))
    {
        Some((factor, dx)) => {
            let centre = Vec2 {
                x: f64::from(fragment.size.width) * 0.5 * scale,
                y: f64::from(fragment.size.height) * 0.5 * scale,
            };
            Affine::translate(centre)
                * Affine::scale_non_uniform(factor, 1.0)
                * Affine::translate(-centre)
                * Affine::translate(Vec2 {
                    x: dx * scale,
                    y: 0.0,
                })
        }
        None => Affine::IDENTITY,
    };
    let mut delta = Vec2::new(
        (f64::from(fragment.offset.x) - parent_offset.x) * scale,
        (f64::from(fragment.offset.y) - parent_offset.y) * scale,
    );
    // A fixed box whose containing block is the viewport stays where the scroll puts the
    // viewport, not where the document put the box: the page transform carries the scroll, so
    // add it back for this subtree. A fixed box inside a transformed ancestor scrolls with it.
    if let Some(scroll) = screen_scroll.filter(|_| is_viewport_fixed(doc, fragment.node)) {
        delta.x += scroll.x * scale;
        delta.y += scroll.y * scale;
    }
    let frame = parent_frame * Affine::translate(delta) * css * combine_transform;
    // A multi-column container's placements are clipped to their band: the band's rectangle is
    // page-local, like the fragment's own offset, so it moves onto the paper with the page.
    let mut band_clip = inherited_clip;
    let mut pushed_clip = false;
    // A screen fragment whose whole clip is empty paints nothing at all: an empty rectangle
    // cannot become a clip layer, and content must not leak through the missing layer.
    let mut clipped_away = false;
    if let Some(own) = fragment.clip {
        let mut own = Rect::new(
            f64::from(own.left),
            f64::from(own.top),
            f64::from(own.right),
            f64::from(own.bottom),
        );
        // A screen band clips its contents, but a box the band did not cut draws its outline and
        // shadow outside its own edge; the v1 band painter widened each such child's clip by its
        // decoration. The fragment tree stores one clip per placement, so the placement's clip
        // takes the widest bleed of the children that are whole at each flow edge.
        if screen {
            own = widen_band_clip(doc, fragment, own, scale);
        }
        let clipped = band_clip.map_or(own, |inherited| inherited.intersect(own));
        if screen && clipped.area() <= 0.0 {
            clipped_away = true;
        }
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

    // A screen box's rendered group, in the order the v1 painter layers it: CSS `clip`
    // (outermost, it cuts the outline too), the outline and outer shadow, the clip-path, the
    // mask isolation layer, then the opacity/filter group around the content. A printed
    // fragment is one piece of a box that may continue on another page and keeps the page clip.
    let mut css_clip_layer = false;
    let mut clip_path_layer = false;
    let mut mask_layer = false;
    let mut effect_layer = false;
    let mut overflow_layer = false;
    let screen_cx = if screen && !fragment.flags.content_only {
        node.and_then(|node| {
            let element = node.element_data()?;
            let styles = node.primary_styles()?;
            let style_arc = (*styles).clone();
            Some(super::ElementCx {
                context: painter,
                frame: super::create_css_rect(
                    &style_arc,
                    &painted_layout(doc, fragment.node),
                    scale,
                ),
                style: style_arc,
                scale,
                node,
                element,
                transform: frame,
                clip_rect: clip,
                #[cfg(feature = "svg")]
                svg: match element.image_data() {
                    Some(blitz_dom::node::ImageData::Svg(svg)) => Some(svg),
                    _ => None,
                },
                text_input: element.text_input_data(),
                list_item: element.list_item_data.as_deref(),
                devtools: doc.devtools(),
                custom_widget_scene: None,
            })
        })
    } else {
        None
    };
    if let Some(cx) = &screen_cx {
        let css_clip = cx.css_clip_rect();
        if css_clip.is_some_and(|rect| rect.is_zero_area()) {
            clipped_away = true;
        } else if let Some(rect) = css_clip {
            css_clip_layer = painter.layer_manager.maybe_push_layer(
                scene,
                true,
                1.0,
                frame,
                &rect,
                None,
                None,
            );
        }
        if !clipped_away {
            cx.draw_outline(scene);
            cx.draw_outset_box_shadow(scene);
            if let Some(mut shape) = cx.clip_path_shape() {
                shape.apply_affine(Affine::scale(scale));
                clip_path_layer = painter.layer_manager.maybe_push_layer(
                    scene,
                    true,
                    1.0,
                    frame,
                    &shape,
                    None,
                    None,
                );
            }
            mask_layer = cx.maybe_push_css_mask_layer(scene);
        }
    }
    // A screen box is an opacity/filter/backdrop-filter group: the box and its whole subtree
    // composite together.
    if let Some(styles) = node
        .and_then(|node| node.primary_styles())
        .filter(|_| screen && !clipped_away && !fragment.flags.content_only)
    {
        let effects = styles.get_effects();
        let opacity = effects.opacity;
        let filter = convert_filters(&effects.filter.0).map(std::sync::Arc::new);
        let backdrop_filter = convert_filters(&effects.backdrop_filter.0).map(std::sync::Arc::new);
        if opacity < 1.0 || filter.is_some() || backdrop_filter.is_some() {
            let mut shape = Rect::new(
                0.0,
                0.0,
                f64::from(fragment.size.width) * scale,
                f64::from(fragment.size.height) * scale,
            );
            if let Some(filter) = filter.as_ref() {
                let expansion = filter.expansion_rect();
                shape = Rect::new(
                    shape.x0 + expansion.x0,
                    shape.y0 + expansion.y0,
                    shape.x1 + expansion.x1,
                    shape.y1 + expansion.y1,
                );
            }
            effect_layer = painter.layer_manager.maybe_push_layer(
                scene,
                true,
                opacity,
                frame,
                &shape,
                filter,
                backdrop_filter,
            );
        }
    }

    if !clipped_away && !fragment.flags.content_only {
        draw_box(scene, doc, painter, fragment, frame, scale, clip, screen);
    }

    // Content inside a scroll container moves with the container's scroll offset; the box's
    // own background and border do not.
    let (scroll_x, scroll_y) = node
        .map(|node| (node.scroll_offset().x, node.scroll_offset().y))
        .unwrap_or((0.0, 0.0));
    let content_frame = if scroll_x != 0.0 || scroll_y != 0.0 {
        frame * Affine::translate((-scroll_x * scale, -scroll_y * scale))
    } else {
        frame
    };

    // A box that clips its overflow narrows its descendants' clip to its padding box, on a
    // printed page as on screen: the page's own clip is the sheet, so it cannot stand in for a
    // box's scrollport or `contain: paint`. A fragment's geometry is the part of the box this
    // page holds, so a box split across pages clips each piece to that piece.
    let mut child_clip = clip;
    let mut content_hidden = clipped_away;
    if !clipped_away && clips_overflow(doc, fragment.node) {
        let layout = painted_layout(doc, fragment.node);
        let padding_box = Rect::new(
            f64::from(layout.border.left) * scale,
            f64::from(layout.border.top) * scale,
            (f64::from(fragment.size.width) - f64::from(layout.border.right)) * scale,
            (f64::from(fragment.size.height) - f64::from(layout.border.bottom)) * scale,
        );
        let device = frame.transform_rect_bbox(padding_box);
        let clipped = child_clip.intersect(device);
        if clipped.area() > 0.0 {
            // The v1 painter clips a scrollport to its padding box path, so rounded corners
            // cut the content; the rectangle is only the cull region.
            let text_input = node
                .and_then(|node| node.element_data())
                .and_then(|element| element.text_input_data())
                .is_some();
            if let Some(cx) = &screen_cx {
                let shape = if text_input {
                    cx.frame.content_box_path()
                } else {
                    cx.frame.padding_box_path()
                };
                scene.push_clip_layer(Fill::NonZero, frame, &shape);
            } else {
                scene.push_clip_layer(Fill::NonZero, Affine::IDENTITY, &clipped);
            }
            overflow_layer = true;
        } else {
            // A zero-area scrollport hides its content; there is no rectangle to push as a
            // layer, so the content must be skipped rather than drawn through.
            content_hidden = true;
        }
        child_clip = clipped;
    }

    if !content_hidden {
        if let Some(lines) = fragment.lines {
            // The surface position of the page's origin, the frame the v1 painter gives a note
            // group's own boxes. A printed page draws its paginated notes in a page-wide pass
            // instead; a screen note hangs off the lines of its inline root and is drawn here.
            let initial = screen_scroll
                .map(|scroll| paper_origin + Vec2::new(scroll.x * scale, scroll.y * scale));
            draw_lines(
                scene,
                doc,
                painter,
                fragment.node,
                lines,
                fragment.offset.x + page_area_x,
                fragment.size.width,
                fragment.flags.is_first,
                fragment.flags.is_last,
                content_frame,
                paper_origin,
                scale,
                child_clip,
                initial,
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
                content_frame,
                Vec2::new(f64::from(fragment.offset.x), f64::from(fragment.offset.y)),
                paper_origin,
                page_area_x,
                page_area_y,
                page_area_width,
                scale,
                child_clip,
                band_clip,
                screen_scroll,
                selection,
                context,
            );
        }
    }
    if overflow_layer {
        scene.pop_layer();
    }
    // Overlay scrollbars are drawn unscrolled above the clipped content, inside the box's
    // effect group, exactly as the v1 painter draws them.
    #[cfg(feature = "scrollbars")]
    if !clipped_away && !fragment.flags.content_only {
        if let Some(cx) = &screen_cx {
            cx.draw_scrollbars(scene);
        }
    }
    if effect_layer {
        scene.pop_layer();
    }
    if let Some(cx) = &screen_cx {
        cx.maybe_pop_css_mask_layer(scene, mask_layer);
    }
    if clip_path_layer {
        scene.pop_layer();
    }
    if css_clip_layer {
        scene.pop_layer();
    }
    if pushed_clip {
        scene.pop_layer();
    }
}

/// Widen a screen band's clip by the decoration its whole children draw outside their boxes.
///
/// The band does not cut a child along the cross axis, so every child's bleed reaches past the
/// band there; along the flow, only a child whose box does not cross that band edge keeps its
/// decoration (a cut edge is `box-decoration-break: slice` and draws nothing). One clip serves
/// the whole placement, so each edge takes the widest bleed that applies to it.
fn widen_band_clip(
    doc: &BaseDocument,
    fragment: &Fragment,
    clip: Rect,
    scale: f64,
) -> Rect {
    let Some(node) = doc.get_node(fragment.node) else {
        return clip;
    };
    #[cfg(feature = "writing-mode")]
    let flow_vertical = node.writing_mode().is_vertical();
    #[cfg(not(feature = "writing-mode"))]
    let flow_vertical = false;
    let mut cross_low = 0.0f64;
    let mut cross_high = 0.0f64;
    let mut start_bleed = 0.0f64;
    let mut end_bleed = 0.0f64;
    for child in &fragment.children {
        let Some(child_node) = doc.get_node(child.node) else {
            continue;
        };
        let bleed = super::decoration_bleed(child_node);
        let (x0, y0) = (bleed.x0 * scale, bleed.y0 * scale);
        let (x1, y1) = (bleed.x1 * scale, bleed.y1 * scale);
        if flow_vertical {
            cross_low = cross_low.max(y0);
            cross_high = cross_high.max(y1);
            let start = f64::from(child.offset.x);
            let end = f64::from(child.offset.x + child.size.width);
            if start >= clip.x0 - 0.5 {
                start_bleed = start_bleed.max(x0);
            }
            if end <= clip.x1 + 0.5 {
                end_bleed = end_bleed.max(x1);
            }
        } else {
            cross_low = cross_low.max(x0);
            cross_high = cross_high.max(x1);
            let start = f64::from(child.offset.y);
            let end = f64::from(child.offset.y + child.size.height);
            if start >= clip.y0 - 0.5 {
                start_bleed = start_bleed.max(y0);
            }
            if end <= clip.y1 + 0.5 {
                end_bleed = end_bleed.max(y1);
            }
        }
    }
    if flow_vertical {
        Rect::new(
            clip.x0 - start_bleed,
            clip.y0 - cross_low,
            clip.x1 + end_bleed,
            clip.y1 + cross_high,
        )
    } else {
        Rect::new(
            clip.x0 - cross_low,
            clip.y0 - start_bleed,
            clip.x1 + cross_high,
            clip.y1 + end_bleed,
        )
    }
}

/// Whether `node` is a `position: fixed` box positioned against the viewport (its containing
/// block is the root element, not a transformed or otherwise positioned ancestor).
fn is_viewport_fixed(doc: &BaseDocument, node_id: NodeId) -> bool {
    let Some(node) = doc.get_node(node_id) else {
        return false;
    };
    node.taffy_position() == taffy::Position::Fixed
        && node.containing_block().is_some_and(|containing_block| {
            doc.get_node(containing_block)
                .is_some_and(|containing_block| containing_block.containing_block().is_none())
        })
}

/// Whether CSS containment applies to this box.
///
/// It does not apply to internal table boxes other than a table cell, nor to internal ruby
/// boxes (CSS Containment 1 §2), so neither the paint containment clip nor the stacking
/// context it creates exists there.
fn containment_applies(doc: &BaseDocument, node_id: NodeId) -> bool {
    let Some(node) = doc.get_node(node_id) else {
        return false;
    };
    let Some(styles) = node.primary_styles() else {
        return false;
    };
    let display = styles.clone_display();
    let internal_table_box = display.outside() == DisplayOutside::InternalTable
        && display.inside() != DisplayInside::TableCell;
    let internal_ruby_box = node
        .element_data()
        .is_some_and(|element| matches!(&*element.name.local, "rb" | "rbc" | "rt" | "rtc"));
    !internal_table_box && !internal_ruby_box
}

/// Whether a box's own content is clipped by `contain: paint`.
fn paint_containment_clips(doc: &BaseDocument, node_id: NodeId) -> bool {
    doc.get_node(node_id)
        .and_then(|node| node.primary_styles())
        .is_some_and(|styles| {
            styles
                .get_box()
                .clone_contain()
                .contains(Contain::PAINT)
        })
        && containment_applies(doc, node_id)
}

/// Whether a screen box establishes a scrollport that clips its contents.
fn clips_overflow(doc: &BaseDocument, node_id: NodeId) -> bool {
    if doc
        .try_root_element()
        .is_some_and(|root| root.id == node_id)
    {
        return false;
    }
    let Some(node) = doc.get_node(node_id) else {
        return false;
    };
    let Some(styles) = node.primary_styles() else {
        return false;
    };
    let element = node.element_data();
    let is_image = element
        .and_then(|element| element.raster_image_data())
        .is_some();
    let is_sub_doc = element
        .and_then(|element| element.sub_doc_data())
        .is_some();
    let is_text_input = element
        .and_then(|element| element.text_input_data())
        .is_some();
    let display = styles.clone_display();
    let contain_paint = styles.get_box().clone_contain().contains(Contain::PAINT)
        && !display.is_inline_flow()
        && containment_applies(doc, node_id);
    let overflow = styles.get_box();
    is_image
        || is_sub_doc
        || is_text_input
        || contain_paint
        || !matches!(overflow.overflow_x, Overflow::Visible)
        || !matches!(overflow.overflow_y, Overflow::Visible)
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
    screen: bool,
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

    let mut layout = painted_layout(doc, fragment.node);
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
    // A screen document's box is painted with the v1 painter's full box pipeline: an atomic
    // inline, a replaced element, a form control and a list item all carry painting of their
    // own that a page's fragment pass does not draw elsewhere. A printed fragment still only
    // draws the pieces the printed path was built for, so its output stays put.
    let cx = super::ElementCx {
        context: painter,
        frame: css_frame,
        style: style_arc,
        scale,
        node,
        element,
        transform: frame,
        clip_rect: clip,
        #[cfg(feature = "svg")]
        svg: if screen {
            match element.image_data() {
                Some(blitz_dom::node::ImageData::Svg(svg)) => Some(svg),
                _ => None,
            }
        } else {
            None
        },
        text_input: screen.then(|| element.text_input_data()).flatten(),
        list_item: (screen || fragment.flags.is_first)
            .then(|| element.list_item_data.as_deref())
            .flatten(),
        devtools: doc.devtools(),
        custom_widget_scene: None,
    };
    // A CSS mask applies to the element's rendered group. A screen fragment's group is pushed
    // by `draw_fragment` around the box and its subtree; a printed fragment masks its own box.
    let mask_layer = if screen {
        false
    } else {
        cx.maybe_push_css_mask_layer(scene)
    };
    cx.draw_background(scene, Some(fragment));
    if screen {
        // Table parts and shadows that the v1 painter draws with the box's background group.
        // A per-column table fragment holds only some captions, so its bands come from the
        // fragment's own caption children rather than the live layouts.
        cx.draw_caption_bands_of(scene, fragment);
        cx.draw_inset_box_shadow(scene);
        cx.draw_table_row_backgrounds(scene, Some(fragment));
    }
    cx.draw_table_borders(scene, Some(fragment));
    cx.draw_border(scene, Some(fragment));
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
    let content_position = kurbo::Point::new(
        f64::from(layout.border.left + layout.padding.left),
        f64::from(layout.border.top + layout.padding.top),
    );
    if screen {
        cx.draw_sub_document(scene);
        cx.draw_input(scene);
        cx.draw_text_input_text(scene, content_position);
        // `contain: paint` clips the box's own content — including a list marker, which
        // stands outside the principal box — to the padding box, the same scrollport the
        // descendants are cut to below.
        let containment = paint_containment_clips(doc, fragment.node);
        if containment {
            scene.push_clip_layer(Fill::NonZero, frame, &cx.frame.padding_box_path());
        }
        cx.draw_marker(scene, content_position, false);
        if containment {
            scene.pop_layer();
        }
    } else if fragment.flags.is_first {
        // A printed list item's outside marker belongs to its first fragment; later
        // fragments continue the item's flow without repeating the marker.
        cx.draw_marker(scene, content_position, false);
    }
    cx.maybe_pop_css_mask_layer(scene, mask_layer);
}

/// The layout a fragment's box is painted from.
///
/// A screen document's fragment tree is built from the rounded final layouts, which are what the
/// v1 screen painter drew; paint must read the same space. A printed page's fragments come from
/// the unrounded layouts, where logical axes agree with the physical ones.
fn painted_layout(doc: &BaseDocument, node_id: NodeId) -> taffy::Layout {
    let Some(node) = doc.get_node(node_id) else {
        return taffy::Layout::default();
    };
    #[cfg(feature = "writing-mode")]
    let vertical = node.writing_mode().is_vertical();
    #[cfg(not(feature = "writing-mode"))]
    let vertical = false;
    if doc.page_box_size().is_none() || vertical {
        *node.final_layout()
    } else {
        *node.unrounded_layout()
    }
}

/// Paint the lines of one inline-root fragment.
#[allow(clippy::too_many_arguments)]
fn draw_lines(
    scene: &mut impl PaintScene,
    doc: &BaseDocument,
    painter: &super::BlitzDomPainter<'_, '_>,
    node_id: NodeId,
    lines: LineRange,
    _fragment_x: f32,
    fragment_width: f32,
    first_fragment: bool,
    last_fragment: bool,
    frame: Affine,
    paper_origin: Vec2,
    scale: f64,
    clip: Rect,
    screen_initial: Option<Vec2>,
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

    let layout = painted_layout(doc, node_id);
    #[cfg(feature = "writing-mode")]
    let vertical = crate::text::vertical_text(doc, node_id, scale);
    #[cfg(not(feature = "writing-mode"))]
    let vertical = None;

    // The frame is at the fragment's border-box origin; text hangs off its content box.
    // A later fragment of a split box begins at the cut and pays only the decoration at
    // the far edge it still reaches: the block-start inset belongs to the first fragment
    // and the block-end inset to the last one.
    let (origin_x, origin_y, content_block_width) = match vertical.as_ref() {
        #[cfg(feature = "writing-mode")]
        Some(vertical) => {
            let border_left = layout.border.left + layout.padding.left;
            let border_right = layout.border.right + layout.padding.right;
            let (left, right) = if vertical.block_axis_starts_at_right {
                (
                    if last_fragment { border_left } else { 0.0 },
                    if first_fragment { border_right } else { 0.0 },
                )
            } else {
                (
                    if first_fragment { border_left } else { 0.0 },
                    if last_fragment { border_right } else { 0.0 },
                )
            };
            (
                left,
                layout.border.top + layout.padding.top,
                (fragment_width - left - right).max(0.0),
            )
        }
        #[cfg(not(feature = "writing-mode"))]
        Some(_) => unreachable!(),
        None => {
            let top = if first_fragment {
                layout.border.top + layout.padding.top
            } else {
                0.0
            };
            let block_width = (fragment_width
                - layout.border.left
                - layout.border.right
                - layout.padding.left
                - layout.padding.right)
                .max(0.0);
            (
                layout.border.left + layout.padding.left,
                top,
                block_width,
            )
        }
    };
    let content_frame = frame
        * Affine::translate((f64::from(origin_x) * scale, f64::from(origin_y) * scale));

    // The fragment's content box starts at its first line's block-start. Parley places later
    // lines relative to the layout origin, so shift the origin back by the first line's own
    // block offset; the fragment height in the tree was measured the same way. A vertical
    // flow's block axis is physical x (mirrored for `vertical-rl`), and Parley's block extent
    // is the inline root's full text, so the fragment's first line sits at the page's content
    // block-start after shifting by the full extent too.
    // An interline note is painted in the slot before its body line, so a fragment
    // starting at a line starts at that slot. The plain case is the line's own top.
    let first_line_top = if lines.start == 0 {
        0.0
    } else {
        f64::from(if text_layout.interline.is_some() {
            text_layout
                .line_block_starts()
                .get(lines.start as usize)
                .copied()
                .unwrap_or_else(|| first_line.metrics().block_min_coord)
        } else {
            first_line.metrics().block_min_coord
        })
    };
    // The fragment's first line sits at its content box's block start; Parley measured every
    // line from the layout origin, so shift the origin back by that first line's offset. A
    // `vertical-rl` fragment right-aligns the slice inside the page area.
    // A block container's `align-content` (a table cell's `vertical-align`) moves its lines
    // inside the content box; the inline layout stores that shift in `block_offset`, and the
    // v1 painter adds it to the line origin. The fragment tree records the same line range, so
    // the shift moves the lines with it.
    let block_offset = f64::from(text_layout.block_offset) * scale;
    let transform = match vertical.as_ref() {
        #[cfg(feature = "writing-mode")]
        Some(vertical) => {
            let x = if vertical.block_axis_starts_at_right {
                // Glyph block positions are measured from the layout's block-start edge at
                // `block_extent`; place that edge so the slice starting at `first_line_top`
                // fills the fragment's content box from its right edge leftwards.
                block_offset + f64::from(content_block_width) * scale + first_line_top
                    - f64::from(vertical.block_extent)
            } else {
                block_offset - first_line_top
            };
            content_frame * Affine::translate((x, 0.0))
        }
        #[cfg(not(feature = "writing-mode"))]
        Some(_) => unreachable!(),
        None => content_frame * Affine::translate((0.0, block_offset - first_line_top)),
    };
    #[cfg(debug_assertions)]
    if std::env::var_os("CUOTUO_DEBUG_V2_PAINT").is_some() {
        eprintln!(
            "v2 draw {node_id:?} lines {}..{} fragment_x {_fragment_x} first_top {first_line_top}",
            lines.start, lines.end
        );
    }
    let cull_rect = if transform.determinant().abs() < f64::EPSILON {
        Rect::new(f64::NEG_INFINITY, f64::NEG_INFINITY, f64::INFINITY, f64::INFINITY)
    } else {
        // A printed page starts at its paper origin and paints down and right from there.
        // A screen page's document origin moves with the scroll offset, while the surface
        // (and its clip) always starts at the surface origin.
        let cull_origin = if screen_initial.is_some() {
            Vec2::ZERO
        } else {
            paper_origin
        };
        transform.inverse().transform_rect_bbox(Rect::new(
            cull_origin.x,
            cull_origin.y,
            cull_origin.x + 1.0e9,
            cull_origin.y + 1.0e9,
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
            .take((lines.end - lines.start) as usize),
        doc,
        transform,
        scale,
        node_id,
        cull_rect,
        context,
    );

    // Atomic boxes on the body lines (inline-block badges) are element boxes. A
    // printed page skips fitting atomic fragments and expects the line painter to
    // draw them; paint those boxes at the line placement and let render_element draw
    // their own content and selection ranges.
    if screen_initial.is_none() {
        let page_area_height = doc
            .page_box_size()
            .zip(doc.page_box_margin())
            .map(|(paper, margin)| paper.height - margin.top - margin.bottom)
            .unwrap_or(f32::INFINITY);
        let mut painted = Vec::new();
        for line_index in lines.start as usize..lines.end as usize {
            let Some(line) = text_layout.layout.get(line_index) else {
                continue;
            };
            for item in line.items() {
                let parley::PositionedLayoutItem::InlineBox(inline_box) = item else {
                    continue;
                };
                if inline_box.kind != parley::InlineBoxKind::InFlow {
                    continue;
                }
                let id = NodeId::from_u64(inline_box.id);
                if painted.contains(&id) || painted_layout(doc, id).size.height > page_area_height + 0.5 {
                    continue;
                }
                painted.push(id);
                if let Some(atom_transform) = text::inline_atomic_parent_transform(
                    doc,
                    node_id,
                    id,
                    transform,
                    vertical.as_ref(),
                    scale,
                    f64::from(text_layout.block_offset),
                ) {
                    painter.render_element(scene, id, atom_transform, clip);
                }
            }
        }
    }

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
    // Atomic boxes inside an inline note (badges, inline-blocks, images) are element
    // boxes. A printed page skips fitting atomic fragments and expects the line painter
    // to draw them, as the interline loop below does; paint those units here.
    if screen_initial.is_none() {
        let mut painted = Vec::new();
        for line_index in lines.start as usize..lines.end as usize {
            let Some(line) = text_layout.layout.get(line_index) else {
                continue;
            };
            for item in line.items() {
                let parley::PositionedLayoutItem::InlineBox(inline_box) = item else {
                    continue;
                };
                if inline_box.kind != parley::InlineBoxKind::CustomInFlowCentered {
                    continue;
                }
                let Some(Some(fragment)) =
                    text_layout.inline_note_fragments.get(inline_box.index)
                else {
                    continue;
                };
                let Some(source) = text_layout.inline_notes.get(fragment.source_index) else {
                    continue;
                };
                let Some(segment) = source.segments.get(fragment.segment_index) else {
                    continue;
                };
                for unit_range in [&fragment.first_unit_range, &fragment.second_unit_range] {
                    for unit in &segment.units[unit_range.clone()] {
                        let Some(id) = unit.atomic_node_id else {
                            continue;
                        };
                        let id = NodeId::from_u64(id);
                        if painted.contains(&id) {
                            continue;
                        }
                        painted.push(id);
                        if let Some(atom_transform) = text::inline_atomic_parent_transform(
                            doc,
                            node_id,
                            id,
                            transform,
                            vertical.as_ref(),
                            scale,
                            f64::from(text_layout.block_offset),
                        ) {
                            painter.render_element(scene, id, atom_transform, clip);
                        }
                    }
                }
            }
        }
    }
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
                );
            }
        }
    }

    // A screen document's margin notes are never paginated, so each group is drawn against
    // the inline root that anchors it, exactly as the v1 painter does. (A printed page cannot
    // draw them this way: a note continues through pages on which its root has no line at
    // all, so the page-wide `draw_margin_notes` pass paints those from the note roots.)
    if let Some(initial) = screen_initial
        && !text_layout.margin_note_groups.is_empty()
    {
        let page_transform = Affine::translate(initial) * Affine::scale(scale);
        for group in &text_layout.margin_note_groups {
            if !group.page_fragments.is_empty() {
                continue;
            }
            let note_transform = content_frame
                * Affine::translate((
                    f64::from(group.inline_dx) * scale,
                    f64::from(group.inline_dy) * scale,
                ));
            text::stroke_margin_note_group(
                scene,
                group,
                None,
                doc,
                note_transform,
                page_transform,
                scale,
                node_id,
                clip,
                selection,
                context,
            );
            // Atomic boxes inside a screen margin note (an inline-block badge, a replaced
            // image) are element boxes; the screen fragment tree does not record them because
            // their positions are only settled when the margin note is placed. Paint them at
            // the inline root's border-box frame, where their final layout location lives.
            for line in group.layout.lines() {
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
                        frame,
                        clip,
                    );
                }
            }
        }
    }
}
