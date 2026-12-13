//! Paint a [`blitz_dom::BaseDocument`] by pushing [`anyrender`] drawing commands into
//! an impl [`anyrender::PaintScene`].

#![allow(clippy::collapsible_if)]

mod color;
mod debug_overlay;
mod filters;
mod gradient;
mod kurbo_css;
mod layers;
mod render;
mod selection;
mod sizing;
mod text;

pub use selection::{SelectionEndpoint, SelectionGeometry};

use std::collections::HashMap;

use anyrender::{NullScenePainter, PaintScene, Scene};
use blitz_dom::{BaseDocument, NodeId, util::Color};
use render::BlitzDomPainter;

const FONT_EMBOLDEN_ENABLED: bool = cfg!(any(
    feature = "font-embolden",
    all(feature = "apple-font-embolden", target_os = "macos"),
    all(feature = "apple-font-embolden", target_os = "ios"),
));

/// The default color for text selection highlights
pub const SELECTION_COLOR: Color = Color::from_rgb8(180, 213, 255);

/// Pre-computed `Scene`s for each CustomWidget, keyed by `(document id, node id)`
type CustomWidgetSceneMap = HashMap<(usize, NodeId), Scene>;

/// Paint a [`blitz_dom::BaseDocument`] by pushing drawing commands into
/// an impl [`anyrender::PaintScene`].
///
/// This function assumes that the styles and layout in the [`BaseDocument`] are already
/// resolved. Please ensure that this is the case before trying to paint.
///
/// The implementation of [`PaintScene`] is responsible for handling the commands that are pushed into it.
/// Generally this will involve executing them to draw a rasterized image/texture. But in some cases it may choose to
/// transform them to a vector format (e.g. SVG/PDF) or serialize them in raw form for later use.
pub fn paint_scene(
    scene: &mut impl PaintScene,
    doc: &mut BaseDocument,
    scale: f64,
    width: u32,
    height: u32,
    x_offset: u32,
    y_offset: u32,
) {
    paint_region(
        scene,
        doc,
        scale,
        width,
        height,
        (x_offset.into(), y_offset.into()),
        None,
        false,
    );
}

/// Return the selection geometry the painter uses for a region, in surface
/// pixels. The drawing commands themselves are discarded.
pub fn selection_geometry(
    doc: &mut BaseDocument,
    scale: f64,
    width: u32,
    height: u32,
    x_offset: u32,
    y_offset: u32,
) -> SelectionGeometry {
    paint_region(
        &mut NullScenePainter,
        doc,
        scale,
        width,
        height,
        (x_offset.into(), y_offset.into()),
        None,
        true,
    )
}

/// Paint just one sheet, with its paper origin at the surface origin.
pub fn paint_page(
    scene: &mut impl PaintScene,
    doc: &mut BaseDocument,
    scale: f64,
    width: u32,
    height: u32,
    page: usize,
) {
    let Some(size) = doc.page_box_size() else {
        return;
    };
    // A fragment-tree page's paper is wherever the pages before it end on the canvas;
    // the v1 page plan counts a uniform paper instead.
    let offset = if doc.fragment_tree().is_some() {
        doc.page_stack_origin(page).map_or((0.0, 0.0), |(x, y)| {
            (f64::from(x) * scale, f64::from(y) * scale)
        })
    } else if doc.page_flow_is_vertical() {
        (f64::from(page as f32 * size.width) * scale, 0.0)
    } else {
        (0.0, f64::from(page as f32 * size.height) * scale)
    };
    paint_region(scene, doc, scale, width, height, offset, Some(page), false);
}

#[allow(clippy::too_many_arguments)]
fn paint_region(
    scene: &mut impl PaintScene,
    doc: &mut BaseDocument,
    scale: f64,
    width: u32,
    height: u32,
    offset: (f64, f64),
    page: Option<usize>,
    capture_selection: bool,
) -> SelectionGeometry {
    // A fragment-tree document is painted from its fragments, one page at a time. The v1 painter
    // below reads the continuous layout tree and cannot tell which lines belong to which page.
    if doc.fragment_tree().is_some() {
        if doc.page_box_size().is_some() {
            let surface = peniko::kurbo::Rect::new(0.0, 0.0, f64::from(width), f64::from(height));
            let pages = match page {
                Some(index) => index..index.saturating_add(1),
                None => 0..doc.page_count(),
            };
            // Pages stack along the flow's block axis, each on its own sheet: the stack
            // origin sums the sizes of the sheets before this one. A single-page request
            // offsets the sequence so the requested sheet sits at the surface origin.
            for index in pages {
                let (stack_x, stack_y) = doc.page_stack_origin(index).unwrap_or((0.0, 0.0));
                let origin = peniko::kurbo::Vec2::new(
                    f64::from(stack_x) * scale - offset.0,
                    f64::from(stack_y) * scale - offset.1,
                );
                crate::render::v2::paint_page(scene, doc, index, origin, scale, surface);
            }
            return SelectionGeometry::default();
        }
        // A screen document's viewport is its single page. The fragments are in document
        // coordinates, so the widget's scroll offset moves them under the surface; scrolling
        // does not relayout or rebuild the tree.
        if page.is_none() {
            let surface = peniko::kurbo::Rect::new(0.0, 0.0, f64::from(width), f64::from(height));
            let scroll = doc.viewport_scroll();
            let origin = peniko::kurbo::Vec2::new(
                -scroll.x * scale - offset.0,
                -scroll.y * scale - offset.1,
            );
            crate::render::v2::paint_screen_page(scene, doc, origin, scale, surface);
            return SelectionGeometry::default();
        }
    }

    // Run `.paint()` on every custom widget in the document (and all subdocuments) ahead of time.
    // This helps us avoid borrow-checker issues as we recurse down the tree (`.paint()` require `&mut self`).
    //
    // TODO: Take widget and sub-document visibility into account
    #[allow(unused_mut)]
    let mut custom_widget_scenes: CustomWidgetSceneMap = HashMap::new();
    #[cfg(feature = "custom-widget")]
    build_custom_widget_scenes(&mut custom_widget_scenes, doc, scene, scale);

    let generator = BlitzDomPainter::new(
        doc,
        scale,
        width,
        height,
        -offset.0,
        -offset.1,
        &custom_widget_scenes,
        capture_selection,
    );
    generator.paint_scene(scene, page);
    generator.selection.into_geometry()
}

#[cfg(feature = "custom-widget")]
fn build_custom_widget_scenes(
    custom_widget_scenes: &mut CustomWidgetSceneMap,
    doc: &mut BaseDocument,
    render_ctx: &mut impl anyrender::RenderContext,
    scale: f64,
) {
    let doc_id = doc.id();

    // Process scenes for every custom widget in the document
    let custom_widget_node_ids = doc.custom_widget_node_ids();
    for node_id in custom_widget_node_ids.into_iter() {
        if let Some(scene) = process_custom_widget_node(doc, render_ctx, node_id, scale) {
            custom_widget_scenes.insert((doc_id, node_id), scene);
        }
    }

    // Recurse into sub documents
    let sub_document_node_ids = doc.sub_document_node_ids();
    for node_id in sub_document_node_ids.into_iter() {
        if let Some(sub_doc) = doc.get_node_mut(node_id).and_then(|node| node.subdoc_mut()) {
            let mut inner = sub_doc.inner_mut();
            build_custom_widget_scenes(custom_widget_scenes, &mut inner, render_ctx, scale);
        }
    }
}

#[cfg(feature = "custom-widget")]
fn process_custom_widget_node(
    doc: &mut BaseDocument,
    render_ctx: &mut impl anyrender::RenderContext,
    node_id: NodeId,
    scale: f64,
) -> Option<Scene> {
    use blitz_dom::node::{CustomWidgetStatus, ProxyRenderContext};

    let node = doc.get_node_mut(node_id)?;
    let width = (node.final_layout().size.width as f64 * scale) as u32;
    let height = (node.final_layout().size.height as f64 * scale) as u32;

    if width == 0 || height == 0 {
        return None;
    }

    let style = (*node.stylo_element_data().primary_styles()?).clone();
    let element = node.data.downcast_element_mut()?;
    let widget_data = element.custom_widget_data_mut()?;

    let mut render_ctx = ProxyRenderContext {
        inner: render_ctx,
        resource_ids: &mut widget_data.active_resource_ids,
    };

    if widget_data.status == CustomWidgetStatus::Suspended {
        widget_data.widget.can_create_surfaces(&mut render_ctx);
        widget_data.status = CustomWidgetStatus::Active;
    }

    let widget_scene = widget_data
        .widget
        .paint(&mut render_ctx, &style, width, height, scale);

    Some(widget_scene)
}
