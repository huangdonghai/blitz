use std::collections::{HashMap, HashSet};

use parley::{AlignmentOptions, IndentOptions};
use style::logical_geometry::PhysicalSide;
use style::values::computed::CSSPixelLength;
use taffy::{BoxSizing, CoreStyle as _, MaybeResolve as _, ResolveOrZero as _, Size};

use crate::layout::construct::build_margin_note_content_layout;
use crate::layout::fragmentation::{BreakPlan, FlowAxis};
use crate::layout::resolve_calc_value;
use crate::node::{
    MarginNoteGroup, MarginNotePageFragment, MarginNoteRect, MarginNoteSide, RubyPair,
    RubyPlacement, TextBrush, TextLayout,
};
use crate::stylo_to_parley;
use crate::{BaseDocument, NodeId};

#[derive(Clone, Copy)]
struct Rect {
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
}

impl Rect {
    fn new(left: f32, top: f32, right: f32, bottom: f32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    fn page_width(self) -> f32 {
        self.right - self.left
    }

    fn page_height(self) -> f32 {
        self.bottom - self.top
    }
}

impl From<Rect> for MarginNoteRect {
    fn from(rect: Rect) -> Self {
        Self {
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: rect.bottom,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct RootGeometry {
    border_x: f32,
    border_y: f32,
    content_x: f32,
    content_y: f32,
    content_width: f32,
    content_height: f32,
    vertical: bool,
    block_starts_at_right: bool,
    block_start_side: PhysicalSide,
    block_end_side: PhysicalSide,
    inline_start_side: PhysicalSide,
}

struct Plan {
    root_id: NodeId,
    note_id: NodeId,
    side: MarginNoteSide,
    band: Rect,
    declaration_stack: f32,
    order: u32,
    root: RootGeometry,
    wm: stylo_taffy::WritingMode,
    content_inline: f32,
    content_block: f32,
    outer_block: f32,
    margin: taffy::Rect<f32>,
    padding: taffy::Rect<f32>,
    border: taffy::Rect<f32>,
    text: String,
    layout: parley::layout::Layout<TextBrush>,
    ruby_ranges: Vec<std::ops::Range<usize>>,
    ruby_pairs: Vec<RubyPair>,
    ruby_placements: Vec<RubyPlacement>,
    emphasis_ranges: Vec<(std::ops::Range<usize>, crate::util::Color)>,
}

struct PendingNote {
    root_id: NodeId,
    note_id: NodeId,
    side: MarginNoteSide,
    band: Rect,
    declaration_stack: f32,
    order: u32,
    root: RootGeometry,
    wm: stylo_taffy::WritingMode,
    content_inline: f32,
    margin: taffy::Rect<f32>,
    padding: taffy::Rect<f32>,
    border: taffy::Rect<f32>,
    block_edges: f32,
    noncontent_block: f32,
    declared_block: Option<f32>,
    min_block: Option<f32>,
    max_block: Option<f32>,
    border_box_sizing: bool,
    content: TextLayout,
}

pub(crate) struct PlacedGroup {
    pub(crate) root_id: NodeId,
    pub(crate) root: RootGeometry,
    pub(crate) wm: stylo_taffy::WritingMode,
    pub(crate) group: MarginNoteGroup,
    pub(crate) block_start_inset: f32,
    pub(crate) block_end_inset: f32,
    pub(crate) margin: taffy::Rect<f32>,
    pub(crate) padding: taffy::Rect<f32>,
    pub(crate) border: taffy::Rect<f32>,
}

fn side_physical(wm: stylo_taffy::WritingMode, side: MarginNoteSide) -> PhysicalSide {
    match side {
        MarginNoteSide::InlineStart => wm.inline_start_physical_side(),
        MarginNoteSide::InlineEnd => wm.inline_end_physical_side(),
    }
}

fn page_rect(doc: &BaseDocument) -> Rect {
    if let Some(page) = doc.page_box.as_ref() {
        let area = page.area();
        Rect::new(0.0, 0.0, area.width, area.height)
    } else {
        let viewport = doc.stylist.device().au_viewport_size();
        Rect::new(
            0.0,
            0.0,
            viewport.width.to_f32_px(),
            viewport.height.to_f32_px(),
        )
    }
}

fn rect_side(rect: taffy::Rect<f32>, side: PhysicalSide) -> f32 {
    match side {
        PhysicalSide::Top => rect.top,
        PhysicalSide::Bottom => rect.bottom,
        PhysicalSide::Left => rect.left,
        PhysicalSide::Right => rect.right,
    }
}

fn page_side(rect: Rect, side: PhysicalSide) -> f32 {
    match side {
        PhysicalSide::Top => rect.top,
        PhysicalSide::Bottom => rect.bottom,
        PhysicalSide::Left => rect.left,
        PhysicalSide::Right => rect.right,
    }
}

/// Read a value from a rect expressed in the logical axes of `wm`.
fn logical_rect_side(
    rect: taffy::Rect<f32>,
    wm: stylo_taffy::WritingMode,
    physical: PhysicalSide,
) -> f32 {
    if physical == wm.inline_start_physical_side() {
        rect.left
    } else if physical == wm.inline_end_physical_side() {
        rect.right
    } else if physical == wm.block_start_physical_side() {
        rect.top
    } else {
        rect.bottom
    }
}

fn physical_side_index(side: PhysicalSide) -> u8 {
    match side {
        PhysicalSide::Top => 0,
        PhysicalSide::Right => 1,
        PhysicalSide::Bottom => 2,
        PhysicalSide::Left => 3,
    }
}

fn stack_position(page: Rect, root: &RootGeometry, progress: f32) -> f32 {
    if root.vertical {
        let physical = if root.block_starts_at_right {
            root.content_x + root.content_width - progress
        } else {
            root.content_x + progress
        };
        if root.block_starts_at_right {
            page.right - physical
        } else {
            physical - page.left
        }
    } else {
        root.content_y + progress - page.top
    }
}

fn root_progress(page: Rect, root: &RootGeometry, stack: f32) -> f32 {
    if root.vertical {
        let physical = if root.block_starts_at_right {
            page.right - stack
        } else {
            page.left + stack
        };
        if root.block_starts_at_right {
            root.content_x + root.content_width - physical
        } else {
            physical - root.content_x
        }
    } else {
        page.top + stack - root.content_y
    }
}

fn root_static_margins(doc: &BaseDocument, wm: stylo_taffy::WritingMode) -> (f32, f32) {
    let Some(root) = doc.try_root_element() else {
        return (0.0, 0.0);
    };
    let (_, layout) = doc.physical_unrounded_geometry(root.id);
    let physical = layout.margin;

    // CSS lets `body` establish the page's writing mode while the root keeps the
    // value it was computed with. Carry the author's logical inline margins
    // across the orthogonal axes instead of reading the now-unused physical side.
    let root_wm = root.writing_mode();
    if root_wm.is_vertical() != wm.is_vertical() {
        let start = rect_side(physical, root_wm.inline_start_physical_side());
        let end = rect_side(physical, root_wm.inline_end_physical_side());
        let fallback_start = rect_side(physical, wm.inline_start_physical_side());
        let fallback_end = rect_side(physical, wm.inline_end_physical_side());
        return (
            if start != 0.0 { start } else { fallback_start }.max(0.0),
            if end != 0.0 { end } else { fallback_end }.max(0.0),
        );
    }

    (
        rect_side(physical, wm.inline_start_physical_side()).max(0.0),
        rect_side(physical, wm.inline_end_physical_side()).max(0.0),
    )
}

fn resolve_side(
    declared: stylo_to_parley::stylo::HutuNoteSide,
    start: f32,
    end: f32,
) -> MarginNoteSide {
    match declared {
        stylo_to_parley::stylo::HutuNoteSide::InlineStart => MarginNoteSide::InlineStart,
        stylo_to_parley::stylo::HutuNoteSide::InlineEnd => MarginNoteSide::InlineEnd,
        stylo_to_parley::stylo::HutuNoteSide::Auto => {
            if end > start {
                MarginNoteSide::InlineEnd
            } else {
                MarginNoteSide::InlineStart
            }
        }
    }
}

fn available_margin_band(
    doc: &BaseDocument,
    root_id: NodeId,
    page: Rect,
    wm: stylo_taffy::WritingMode,
    side: MarginNoteSide,
    start_margin: f32,
    end_margin: f32,
    block_start: Option<f32>,
) -> Option<Rect> {
    let physical = side_physical(wm, side);
    let page_outer = page_side(page, physical);
    let floor = if matches!(side, MarginNoteSide::InlineStart) {
        start_margin
    } else {
        end_margin
    };
    let mut edge = if matches!(physical, PhysicalSide::Left | PhysicalSide::Top) {
        page_outer + floor
    } else {
        page_outer - floor
    };
    let mut found = floor > 0.01;
    let root_id_to_skip = doc.try_root_element().map(|root| root.id);

    let mut ancestors = Vec::new();
    let mut current = Some(root_id);
    while let Some(id) = current {
        let node = &doc.nodes[id];
        if node
            .element_data()
            .is_some_and(|element| element.layout_data.is_some())
        {
            ancestors.push(id);
        }
        current = node.parent;
    }
    ancestors.reverse();

    for id in ancestors {
        if Some(id) == root_id_to_skip {
            continue;
        }
        let (pos, layout) = doc.physical_unrounded_geometry(id);
        let border = taffy::Rect {
            left: pos.x,
            top: pos.y,
            right: pos.x + layout.size.width,
            bottom: pos.y + layout.size.height,
        };
        let (outside, inside) = match physical {
            PhysicalSide::Left => (border.left - layout.margin.left, border.left),
            PhysicalSide::Right => (border.right + layout.margin.right, border.right),
            PhysicalSide::Top => (border.top - layout.margin.top, border.top),
            PhysicalSide::Bottom => (border.bottom + layout.margin.bottom, border.bottom),
        };
        if (inside - outside).abs() <= 0.01 || !outside.is_finite() || !inside.is_finite() {
            continue;
        }
        let touches = matches!(physical, PhysicalSide::Left | PhysicalSide::Top)
            .then(|| outside <= edge + 0.01 && inside > edge + 0.01)
            .unwrap_or_else(|| outside >= edge - 0.01 && inside < edge - 0.01);
        if !touches {
            continue;
        }
        edge = inside;
        found = true;
    }
    if !found {
        return None;
    }
    // The ancestor walk measures margins along the anchor's chain, while the band spans the
    // page block axis. An in-flow text fragment closer to the page edge would sit under the
    // note, so bound the band by the inline root fragments in the region the note can reach:
    // from the declaration line's block-start toward the block-end.
    if let Some(tree) = doc.fragment_tree.as_ref() {
        let paged = doc.page_box.is_some();
        #[cfg(feature = "writing-mode")]
        let (vertical, reversed) = if wm.is_vertical_rl() {
            (true, true)
        } else if wm.is_vertical_lr() {
            (true, false)
        } else {
            (false, false)
        };
        #[cfg(not(feature = "writing-mode"))]
        let (vertical, reversed) = (false, false);
        let reachable = |fragment: &crate::layout::fragmentation_v2::Fragment| {
            match block_start {
                _ if paged => true,
                None => true,
                Some(start) if vertical && reversed => fragment.offset.x <= start + 0.01,
                Some(start) if vertical => {
                    fragment.offset.x + fragment.size.width >= start - 0.01
                }
                Some(start) => fragment.offset.y + fragment.size.height >= start - 0.01,
            }
        };
        fn clamp(
            doc: &BaseDocument,
            fragment: &crate::layout::fragmentation_v2::Fragment,
            physical: PhysicalSide,
            page_outer: f32,
            edge: &mut f32,
            paged: bool,
            reachable: &impl Fn(&crate::layout::fragmentation_v2::Fragment) -> bool,
        ) {
            let mut margin_note = false;
            let mut ancestor = Some(fragment.node);
            while let Some(id) = ancestor {
                let node = &doc.nodes[id];
                margin_note |= node.primary_styles().is_some_and(|style| {
                    style.clone__hutu_note_placement()
                        == stylo_to_parley::stylo::HutuNotePlacement::Margin
                });
                ancestor = node.parent;
            }
            let margin = if paged {
                doc.nodes[fragment.node].final_layout().margin
            } else {
                doc.physical_unrounded_geometry(fragment.node).1.margin
            };
            let side_margin = match physical {
                PhysicalSide::Left => margin.left,
                PhysicalSide::Right => margin.right,
                PhysicalSide::Top => margin.top,
                PhysicalSide::Bottom => margin.bottom,
            };
            if fragment.lines.is_some()
                && !doc.nodes[fragment.node].is_out_of_flow()
                && !margin_note
                && side_margin >= -0.01
                && reachable(fragment)
            {
                let side = match physical {
                    PhysicalSide::Left => fragment.offset.x,
                    PhysicalSide::Right => fragment.offset.x + fragment.size.width,
                    PhysicalSide::Top => fragment.offset.y,
                    PhysicalSide::Bottom => fragment.offset.y + fragment.size.height,
                };
                match physical {
                    PhysicalSide::Left | PhysicalSide::Top => {
                        if side > page_outer + 0.01 {
                            *edge = edge.min(side);
                        }
                    }
                    PhysicalSide::Right | PhysicalSide::Bottom => {
                        if side < page_outer - 0.01 {
                            *edge = edge.max(side);
                        }
                    }
                }
            }
            for child in &fragment.children {
                clamp(doc, child, physical, page_outer, edge, paged, reachable);
            }
        }
        for page in tree.pages() {
            clamp(doc, page, physical, page_outer, &mut edge, paged, &reachable);
        }
    }
    let thickness = (edge - page_outer).abs();
    if thickness <= 0.01 {
        return None;
    }
    if wm.is_vertical() {
        let top = if matches!(physical, PhysicalSide::Top) {
            page.top
        } else {
            page.bottom - thickness
        };
        Some(Rect::new(page.left, top, page.right, top + thickness))
    } else {
        let left = if matches!(physical, PhysicalSide::Left) {
            page.left
        } else {
            page.right - thickness
        };
        Some(Rect::new(left, page.top, left + thickness, page.bottom))
    }
}

fn root_geometry(doc: &BaseDocument, root_id: NodeId) -> Option<RootGeometry> {
    let node = doc.get_node(root_id)?;
    let (pos, layout) = doc.physical_unrounded_geometry(root_id);
    let wm = node.writing_mode();
    let content_x = pos.x + layout.border.left + layout.padding.left;
    let content_y = pos.y + layout.border.top + layout.padding.top;
    let content_width = layout.size.width
        - layout.border.left
        - layout.border.right
        - layout.padding.left
        - layout.padding.right;
    let content_height = layout.size.height
        - layout.border.top
        - layout.border.bottom
        - layout.padding.top
        - layout.padding.bottom;
    Some(RootGeometry {
        border_x: pos.x,
        border_y: pos.y,
        content_x,
        content_y,
        content_width,
        content_height,
        vertical: wm.is_vertical(),
        block_starts_at_right: wm.block_start_physical_side() == PhysicalSide::Right,
        block_start_side: wm.block_start_physical_side(),
        block_end_side: wm.block_end_physical_side(),
        inline_start_side: wm.inline_start_physical_side(),
    })
}

fn padding_border_box(content: Rect, padding: taffy::Rect<f32>, border: taffy::Rect<f32>) -> Rect {
    Rect::new(
        content.left - padding.left - border.left,
        content.top - padding.top - border.top,
        content.right + padding.right + border.right,
        content.bottom + padding.bottom + border.bottom,
    )
}

fn margin_box(border: Rect, margin: taffy::Rect<f32>) -> Rect {
    Rect::new(
        border.left - margin.left,
        border.top - margin.top,
        border.right + margin.right,
        border.bottom + margin.bottom,
    )
}

fn block_flow_start(plan: &BreakPlan, rect: MarginNoteRect) -> f32 {
    match plan.axis {
        FlowAxis::Y => rect.top,
        FlowAxis::X if plan.reversed => plan.measure - rect.right,
        FlowAxis::X => rect.left,
    }
}

fn block_flow_end(plan: &BreakPlan, rect: MarginNoteRect) -> f32 {
    match plan.axis {
        FlowAxis::Y => rect.bottom,
        FlowAxis::X if plan.reversed => plan.measure - rect.left,
        FlowAxis::X => rect.right,
    }
}

fn block_start_at_flow(
    plan: &BreakPlan,
    band: &crate::layout::fragmentation::Band,
    flow: f32,
) -> f32 {
    let local = flow - band.start;
    match plan.axis {
        FlowAxis::Y => band.origin.y + local,
        FlowAxis::X if plan.reversed => band.origin.x + plan.depth - local,
        FlowAxis::X => band.origin.x + local,
    }
}

fn expand_side(rect: &mut Rect, side: PhysicalSide, amount: f32) {
    if amount == 0.0 {
        return;
    }
    match side {
        PhysicalSide::Top => rect.top -= amount,
        PhysicalSide::Right => rect.right += amount,
        PhysicalSide::Bottom => rect.bottom += amount,
        PhysicalSide::Left => rect.left -= amount,
    }
}

fn expand_fragment_box(
    mut rect: Rect,
    insets: taffy::Rect<f32>,
    wm: stylo_taffy::WritingMode,
    block_start: PhysicalSide,
    block_end: PhysicalSide,
    first: bool,
    last: bool,
) -> Rect {
    expand_side(
        &mut rect,
        wm.inline_start_physical_side(),
        rect_side(insets, wm.inline_start_physical_side()),
    );
    expand_side(
        &mut rect,
        wm.inline_end_physical_side(),
        rect_side(insets, wm.inline_end_physical_side()),
    );
    if first {
        expand_side(&mut rect, block_start, rect_side(insets, block_start));
    }
    if last {
        expand_side(&mut rect, block_end, rect_side(insets, block_end));
    }
    rect
}

fn line_block_extents(group: &MarginNoteGroup, scale: f32) -> Vec<(f32, f32)> {
    let Some(first) = group.layout.get(0) else {
        return Vec::new();
    };
    let origin = first.metrics().block_min_coord;
    group
        .layout
        .lines()
        .map(|line| {
            (
                (line.metrics().block_min_coord - origin) / scale,
                (line.metrics().block_max_coord - origin) / scale,
            )
        })
        .collect()
}

/// Slice each placed note into page-local fragments at complete line boundaries.
///
/// The note is shaped and broken once in continuous coordinates. A page break
/// only chooses a range of those lines and translates it to the same-side note
/// band within the next page's area; it never re-breaks the note, so a long
/// margin note costs one text layout regardless of how many pages it spans.
fn paginate_margin_groups(plan: Option<&BreakPlan>, scale: f32, groups: &mut [PlacedGroup]) {
    let Some(plan) = plan else {
        return;
    };
    if plan.bands.is_empty() {
        return;
    }

    let mut occupied = HashMap::<(usize, u8, bool, u8), f32>::new();
    for placed in groups.iter_mut() {
        let lines = line_block_extents(&placed.group, scale);
        if lines.is_empty() {
            continue;
        }
        let group_flow_start = block_flow_start(&plan, placed.group.content_box);
        let group_flow_end = block_flow_end(&plan, placed.group.content_box);
        let Some(start_band) = plan
            .bands
            .iter()
            .position(|band| group_flow_start < band.end && group_flow_end > band.start)
        else {
            continue;
        };

        let side = side_physical(placed.wm, placed.group.side);
        let stack_key = (
            physical_side_index(side),
            placed.root.vertical,
            physical_side_index(placed.root.block_start_side),
        );
        let mut line_cursor = 0usize;
        for (band_index, band) in plan.bands.iter().enumerate().skip(start_band) {
            if line_cursor >= lines.len() {
                break;
            }
            let page_depth = (band.end - band.start).max(1.0);
            let first = line_cursor == 0;
            let desired = if first {
                (group_flow_start - band.start).max(0.0)
            } else {
                placed.block_start_inset
            };
            let key = (band_index, stack_key.0, stack_key.1, stack_key.2);
            let start_local = desired.max(*occupied.get(&key).unwrap_or(&f32::NEG_INFINITY));
            if start_local >= page_depth - 0.01 {
                continue;
            }

            let mut end = line_cursor;
            while end < lines.len() {
                let extent = lines[end].1 - lines[line_cursor].0;
                let end_inset = if end + 1 == lines.len() {
                    placed.block_end_inset
                } else {
                    0.0
                };
                if start_local + extent + end_inset <= page_depth + 0.01 {
                    end += 1;
                } else if end == line_cursor {
                    if band_index + 1 < plan.bands.len() {
                        // Keep a line box intact: if it cannot fit in the
                        // remaining page area, leave it for the next page.
                        break;
                    }
                    // There is no later page band. Preserve the indivisible
                    // tail line and let normal page overflow clipping apply.
                    end += 1;
                    break;
                } else {
                    break;
                }
            }
            if end == line_cursor {
                continue;
            }

            let last = end == lines.len();
            let extent = lines[end - 1].1 - lines[line_cursor].0;
            let end_inset = if last { placed.block_end_inset } else { 0.0 };
            let content_start = block_start_at_flow(
                &plan,
                band,
                band.start + start_local,
            );
            let content_end = block_start_at_flow(
                &plan,
                band,
                band.start + start_local + extent,
            );
            let content = if placed.root.vertical {
                Rect::new(
                    content_start.min(content_end),
                    placed.group.content_box.top,
                    content_start.max(content_end),
                    placed.group.content_box.bottom,
                )
            } else {
                Rect::new(
                    placed.group.content_box.left,
                    content_start.min(content_end),
                    placed.group.content_box.right,
                    content_start.max(content_end),
                )
            };
            let padding = expand_fragment_box(
                content,
                placed.padding,
                placed.wm,
                placed.root.block_start_side,
                placed.root.block_end_side,
                first,
                last,
            );
            let border = expand_fragment_box(
                padding,
                placed.border,
                placed.wm,
                placed.root.block_start_side,
                placed.root.block_end_side,
                first,
                last,
            );
            let margin = expand_fragment_box(
                border,
                placed.margin,
                placed.wm,
                placed.root.block_start_side,
                placed.root.block_end_side,
                first,
                last,
            );
            let selected_start = lines[line_cursor].0;
            let original_content_start = match plan.axis {
                FlowAxis::Y => placed.group.content_box.top + selected_start,
                FlowAxis::X if plan.reversed => {
                    placed.group.content_box.right - selected_start
                }
                FlowAxis::X => placed.group.content_box.left + selected_start,
            };
            let (shift_x, shift_y) = match plan.axis {
                FlowAxis::Y => (0.0, content_start - original_content_start),
                FlowAxis::X => (content_start - original_content_start, 0.0),
            };

            placed.group.page_fragments.push(MarginNotePageFragment {
                page_index: band_index,
                line_start: line_cursor,
                line_end: end,
                shift_x,
                shift_y,
                content_box: content.into(),
                padding_box: padding.into(),
                border_box: border.into(),
                margin_box: margin.into(),
                content_block_extent: extent,
            });
            *occupied.entry(key).or_insert(f32::NEG_INFINITY) =
                start_local + extent + end_inset;
            line_cursor = end;
        }
    }
}

fn inline_content_start(
    band: Rect,
    wm: stylo_taffy::WritingMode,
    padding: taffy::Rect<f32>,
    border: taffy::Rect<f32>,
    margin: taffy::Rect<f32>,
    content_inline: f32,
) -> f32 {
    let side = wm.inline_start_physical_side();
    let inset = logical_rect_side(margin, wm, side)
        + logical_rect_side(border, wm, side)
        + logical_rect_side(padding, wm, side);
    if matches!(side, PhysicalSide::Top | PhysicalSide::Left) {
        page_side(band, side) + inset
    } else {
        page_side(band, side) - inset - content_inline
    }
}

fn note_indent(
    style: &style::properties::ComputedValues,
    content_inline: f32,
    scale: f32,
) -> (f32, IndentOptions) {
    let indent = style.clone_text_indent();
    (
        indent
            .length
            .resolve(CSSPixelLength::new(content_inline.max(0.0)))
            .px()
            * scale,
        IndentOptions {
            each_line: indent.each_line,
            hanging: indent.hanging,
        },
    )
}

fn content_extent(value: Option<f32>, natural: f32, border_box: bool, noncontent: f32) -> f32 {
    value
        .map(|value| {
            if border_box {
                (value - noncontent).max(0.0)
            } else {
                value.max(0.0)
            }
        })
        .unwrap_or(natural)
}

/// Where a fragment-tree document's note anchors sit in a page flow.
///
/// v1 cuts one continuous layout, so a note's block position is one absolute flow coordinate.
/// A fragment tree keeps only one page's slice at a time, so there is no such coordinate to
/// read. This flow gives page `i` the window `[i * depth, (i + 1) * depth)` of a synthetic
/// frame and records where each anchor line sits inside its own page's window; the placement
/// and pagination code then stacks and slices notes exactly as it does against a v1
/// `BreakPlan`.
pub(crate) struct NoteFlow {
    /// Synthetic geometry of each inline root that carries anchors. The block origin reads
    /// as the flow's zero; the inline-axis fields stay page-local, like the painter's.
    roots: HashMap<NodeId, RootGeometry>,
    /// Flow coordinate of each note's anchor line, keyed by the note node.
    declarations: HashMap<NodeId, f32>,
}

/// Build the page flow a fragment tree presents to margin-note placement.
///
/// Returns `None` when the document has no anchors: an empty flow cannot move a note, and
/// the caller then needs neither the tree walk nor the band list.
fn fragment_tree_note_flow(doc: &BaseDocument) -> Option<(BreakPlan, NoteFlow)> {
    let tree = doc.fragment_tree.as_ref()?;
    let page = doc.page_box.as_ref()?;
    let root_id = doc.try_root_element()?.id;
    #[cfg(feature = "writing-mode")]
    let wm = doc.root_layout_wm(root_id);
    #[cfg(not(feature = "writing-mode"))]
    let wm = stylo_taffy::WritingMode::empty();
    let (axis, reversed) = if wm.is_vertical_rl() {
        (FlowAxis::X, true)
    } else if wm.is_vertical_lr() {
        (FlowAxis::X, false)
    } else if wm.is_vertical() {
        return None;
    } else {
        (FlowAxis::Y, false)
    };
    let area = page.area();
    let (depth, cross) = match axis {
        FlowAxis::Y => (area.height, area.width),
        FlowAxis::X => (area.width, area.height),
    };
    if depth <= 1.0 {
        return None;
    }
    let scale = doc.viewport().scale();
    let vertical = axis == FlowAxis::X;

    let mut anchors = Vec::new();
    for (root_id, node) in doc.nodes.iter() {
        if let Some(text) = node
            .element_data()
            .and_then(|element| element.inline_layout_data.as_ref())
        {
            anchors.extend(
                text.margin_anchors
                    .iter()
                    .copied()
                    .map(|anchor| (root_id, anchor)),
            );
        }
    }
    if anchors.is_empty() {
        return None;
    }
    let mut seen = HashSet::new();
    anchors.retain(|(_, anchor)| seen.insert(anchor.node_id));

    /// Where one inline root's fragment sits in the page flow.
    struct LineFragment {
        line_start: u32,
        line_end: u32,
        page: u32,
        /// Page-local block position of the fragment's first line.
        block_start: f32,
        /// The first line's block coordinate in the text layout, in CSS pixels.
        first_block: f32,
    }
    fn collect(
        doc: &BaseDocument,
        fragment: &crate::layout::fragmentation_v2::Fragment,
        axis: FlowAxis,
        reversed: bool,
        scale: f32,
        out: &mut HashMap<NodeId, Vec<LineFragment>>,
    ) {
        if let Some(lines) = fragment.lines {
            let node = &doc.nodes[fragment.node];
            let first = node
                .element_data()
                .and_then(|element| element.inline_layout_data.as_ref())
                .and_then(|text| text.layout.get(lines.start as usize));
            if let Some(first) = first {
                // The painter places a fragment's first line at its content edge: the
                // content box's block start for a horizontal flow, the block-start edge
                // of the content box for a vertical one.
                let layout = match axis {
                    FlowAxis::X => *node.final_layout(),
                    FlowAxis::Y => *node.unrounded_layout(),
                };
                let block_start = match axis {
                    FlowAxis::Y => {
                        fragment.offset.y + layout.border.top + layout.padding.top
                    }
                    FlowAxis::X if reversed => {
                        fragment.offset.x + layout.size.width
                            - layout.border.right
                            - layout.padding.right
                    }
                    FlowAxis::X => {
                        fragment.offset.x + layout.border.left + layout.padding.left
                    }
                };
                out.entry(fragment.node).or_default().push(LineFragment {
                    line_start: lines.start,
                    line_end: lines.end,
                    page: fragment.fragmentainer,
                    block_start,
                    first_block: first.metrics().block_min_coord / scale,
                });
            }
        }
        for child in &fragment.children {
            collect(doc, child, axis, reversed, scale, out);
        }
    }
    let mut fragments: HashMap<NodeId, Vec<LineFragment>> = HashMap::new();
    for index in 0..tree.page_count() {
        if let Some(page_fragment) = tree.page(index) {
            collect(doc, page_fragment, axis, reversed, scale, &mut fragments);
        }
    }

    let mut flow = NoteFlow {
        roots: HashMap::new(),
        declarations: HashMap::new(),
    };
    for &(root_id, anchor) in &anchors {
        let node = &doc.nodes[root_id];
        let Some(text) = node
            .element_data()
            .and_then(|element| element.inline_layout_data.as_ref())
        else {
            continue;
        };
        let Some(line) = text.layout.get(anchor.line_index) else {
            continue;
        };
        let Some(candidates) = fragments.get(&root_id) else {
            continue;
        };
        let line_index = anchor.line_index as u32;
        let block_min = line.metrics().block_min_coord / scale;
        let mut chosen: Option<(f32, u32)> = None;
        for candidate in candidates {
            if line_index < candidate.line_start || line_index >= candidate.line_end {
                continue;
            }
            let offset = block_min - candidate.first_block;
            let local = if vertical && reversed {
                candidate.block_start - offset
            } else {
                candidate.block_start + offset
            };
            // A cloned page row repeats a line range on every page it was shifted onto;
            // only the copy whose line lands inside the page is where it is painted.
            if local >= -0.5 && local <= depth + 0.5 {
                chosen = Some((local, candidate.page));
                break;
            }
            chosen.get_or_insert((local, candidate.page));
        }
        let Some((local, page_index)) = chosen else {
            continue;
        };
        // A line within rounding of the page edge must still land inside its page's
        // window, or pagination would treat the note as starting after the page.
        let local = local.clamp(0.0, depth);
        flow.declarations.insert(
            anchor.node_id,
            page_index as f32 * depth + if vertical && reversed { depth - local } else { local },
        );

        if !flow.roots.contains_key(&root_id) {
            let Some(mut geometry) = root_geometry(doc, root_id) else {
                continue;
            };
            match axis {
                FlowAxis::Y => {
                    let inset = geometry.content_y - geometry.border_y;
                    geometry.content_y = 0.0;
                    geometry.border_y = -inset;
                }
                FlowAxis::X => {
                    let inset = geometry.content_x - geometry.border_x;
                    geometry.content_x = 0.0;
                    geometry.border_x = -inset;
                    // The block progress is mapped against the page area's right edge,
                    // which is what the reversed branch of `stack_position` subtracts.
                    geometry.content_width = depth;
                }
            }
            flow.roots.insert(root_id, geometry);
        }
    }
    if flow.declarations.is_empty() {
        return None;
    }

    // A paginated note box is page-local: the block window still counts the sheets
    // before it so the anchor's flow coordinate finds its band, but the page's own
    // origin is applied by the painter, once, from the paper.
    let bands = (0..tree.page_count())
        .map(|index| crate::layout::fragmentation::Band {
            start: index as f32 * depth,
            end: (index + 1) as f32 * depth,
            origin: taffy::Point::ZERO,
            cross,
            depth,
            row: 0,
            content_end: (index + 1) as f32 * depth,
        })
        .collect();
    let plan = BreakPlan {
        axis,
        stride: match axis {
            FlowAxis::Y => page.size.height,
            FlowAxis::X => page.size.width,
        },
        bands,
        reversed,
        measure: if reversed { depth } else { 0.0 },
        depth,
        page_depth: None,
        page_stride: None,
        page_rows: 0,
        nested_rows: false,
        rules: Vec::new(),
        flow_end: tree.page_count() as f32 * depth,
        cross_start: 0.0,
    };
    Some((plan, flow))
}

/// Measure and stack the margin notes for the current document, without deciding which page
/// each note group lands on. The page plan (v1) or the fragment tree (v2) paginates the result.
pub(crate) fn place_margin_note_groups(
    doc: &mut BaseDocument,
    flow: Option<&NoteFlow>,
) -> Vec<PlacedGroup> {
    let scale = doc.viewport().scale();
    let page = page_rect(doc);
    let mut anchors = Vec::new();
    for (root_id, node) in doc.nodes.iter_mut() {
        if let Some(text) = node
            .element_data_mut()
            .and_then(|element| element.inline_layout_data.as_mut())
        {
            anchors.extend(
                text.margin_anchors
                    .iter()
                    .copied()
                    .map(|anchor| (root_id, anchor)),
            );
            text.margin_note_groups.clear();
        }
    }
    doc.has_margin_notes = !anchors.is_empty();
    doc.margin_note_roots.clear();
    doc.margin_note_roots
        .extend(anchors.iter().map(|(root_id, _)| *root_id));
    doc.margin_note_roots.sort_unstable();
    doc.margin_note_roots.dedup();
    if anchors.is_empty() {
        return Vec::new();
    }

    let mut seen = HashSet::new();
    anchors.retain(|(_, anchor)| seen.insert(anchor.node_id));
    anchors.sort_by_key(|(_, anchor)| (anchor.line_index, anchor.order));

    let mut root_cache =
        HashMap::<NodeId, (RootGeometry, stylo_taffy::WritingMode, f32, f32)>::new();
    let mut root_margin_cache = HashMap::<u8, (f32, f32)>::new();
    let mut declarations = HashMap::new();
    for &(root_id, anchor) in &anchors {
        if !root_cache.contains_key(&root_id) {
            let node = &doc.nodes[root_id];
            let geometry = match flow.and_then(|flow| flow.roots.get(&root_id)) {
                Some(geometry) => *geometry,
                None if flow.is_some() => continue,
                None => match root_geometry(doc, root_id) {
                    Some(geometry) => geometry,
                    None => continue,
                },
            };
            let wm = node.writing_mode();
            let (start_margin, end_margin) = *root_margin_cache
                .entry(wm.bits())
                .or_insert_with(|| root_static_margins(doc, wm));
            root_cache.insert(root_id, (geometry, wm, start_margin, end_margin));
        }
        if let Some(flow) = flow {
            // A fragment tree has no continuous layout to read a line's block position
            // from; the flow recorded where the line was painted on its page instead.
            let Some(&declaration) = flow.declarations.get(&anchor.node_id) else {
                continue;
            };
            declarations.insert(anchor.node_id, declaration);
            continue;
        }
        let node = &doc.nodes[root_id];
        let Some(text) = node
            .element_data()
            .and_then(|element| element.inline_layout_data.as_ref())
        else {
            continue;
        };
        let Some(line) = text.layout.get(anchor.line_index) else {
            continue;
        };
        let block = line.metrics().block_min_coord / scale + text.block_offset;
        declarations.insert(anchor.node_id, block.max(0.0));
    }

    let mut placements = HashMap::new();
    let mut bands = HashMap::new();
    for &(root_id, anchor) in &anchors {
        let Some((_, wm, start_margin, end_margin)) = root_cache.get(&root_id).copied() else {
            continue;
        };
        let Some(note_style) = doc.nodes[anchor.node_id].primary_styles() else {
            continue;
        };
        let side = resolve_side(note_style.clone__hutu_note_side(), start_margin, end_margin);
        let Some(&(geometry, _, _, _)) = root_cache.get(&root_id) else {
            continue;
        };
        let block_start = declarations.get(&anchor.node_id).map(|&declaration| {
            if geometry.vertical {
                if geometry.block_starts_at_right {
                    geometry.content_x + geometry.content_width - declaration
                } else {
                    geometry.content_x + declaration
                }
            } else {
                geometry.content_y + declaration
            }
        });
        let band = available_margin_band(
            doc,
            root_id,
            page,
            wm,
            side,
            start_margin,
            end_margin,
            block_start,
        )
        .unwrap_or_else(|| {
            let physical = side_physical(wm, side);
            match physical {
                PhysicalSide::Top => Rect::new(page.left, page.top, page.right, page.top),
                PhysicalSide::Bottom => {
                    Rect::new(page.left, page.bottom, page.right, page.bottom)
                }
                PhysicalSide::Left => {
                    Rect::new(page.left, page.top, page.left, page.bottom)
                }
                PhysicalSide::Right => {
                    Rect::new(page.right, page.top, page.right, page.bottom)
                }
            }
        });
        let band = bands
            .entry((root_id, side))
            .and_modify(|existing: &mut Rect| {
                existing.left = existing.left.max(band.left);
                existing.top = existing.top.max(band.top);
                existing.right = existing.right.min(band.right);
                existing.bottom = existing.bottom.min(band.bottom);
            })
            .or_insert(band);
        placements.insert(anchor.node_id, (side, *band));
    }

    let mut pending = Vec::with_capacity(anchors.len());
    let font_ctx = doc.font_ctx.clone();
    let mut font_ctx = font_ctx.lock().unwrap();
    let layout_ctx = &mut doc.layout_ctx;
    let nodes = &doc.nodes;
    for &(root_id, anchor) in &anchors {
        let Some((geometry, wm, _, _)) = root_cache.get(&root_id).copied() else {
            continue;
        };
        let Some(&(side, band)) = placements.get(&anchor.node_id) else {
            continue;
        };
        let note_node = &nodes[anchor.node_id];
        let taffy_style = note_node.layout_style_in(wm);
        let thickness = if geometry.vertical {
            band.page_height()
        } else {
            band.page_width()
        };
        let basis = Size {
            width: Some(thickness),
            height: Some(thickness),
        };
        let margin = taffy_style
            .margin()
            .resolve_or_zero(basis, &resolve_calc_value);
        let padding = taffy_style
            .padding()
            .resolve_or_zero(basis, &resolve_calc_value);
        let border = taffy_style
            .border()
            .resolve_or_zero(basis, &resolve_calc_value);
        let inline_start = wm.inline_start_physical_side();
        let inline_end = wm.inline_end_physical_side();
        let noncontent_inline = logical_rect_side(padding, wm, inline_start)
            + logical_rect_side(border, wm, inline_start)
            + logical_rect_side(padding, wm, inline_end)
            + logical_rect_side(border, wm, inline_end);
        let inline_edges = noncontent_inline
            + logical_rect_side(margin, wm, inline_start)
            + logical_rect_side(margin, wm, inline_end);
        let border_box = taffy_style.box_sizing() == BoxSizing::BorderBox;

        let declared_inline = if geometry.vertical {
            taffy_style.size().height
        } else {
            taffy_style.size().width
        };
        let min_inline = if geometry.vertical {
            taffy_style.min_size().height
        } else {
            taffy_style.min_size().width
        };
        let max_inline = if geometry.vertical {
            taffy_style.max_size().height
        } else {
            taffy_style.max_size().width
        };
        let mut content_inline = content_extent(
            declared_inline.maybe_resolve(thickness, &resolve_calc_value),
            (thickness - inline_edges).max(0.0),
            border_box,
            noncontent_inline,
        );
        if let Some(min) = min_inline
            .maybe_resolve(thickness, &resolve_calc_value)
            .map(|value| content_extent(Some(value), 0.0, border_box, noncontent_inline))
        {
            content_inline = content_inline.max(min);
        }
        if let Some(max) = max_inline
            .maybe_resolve(thickness, &resolve_calc_value)
            .map(|value| content_extent(Some(value), f32::INFINITY, border_box, noncontent_inline))
        {
            content_inline = content_inline.min(max);
        }

        let base_direction = nodes[root_id]
            .primary_styles()
            .map(|style| {
                stylo_to_parley::base_direction(style.clone_direction(), style.clone_unicode_bidi())
            })
            .unwrap_or(parley::BaseDirection::Ltr);
        let content = build_margin_note_content_layout(
            nodes,
            layout_ctx,
            &mut font_ctx,
            anchor.node_id,
            scale,
            wm.is_vertical(),
            base_direction,
        );
        if content.text.is_empty() && content.layout.inline_boxes().len() == 0 {
            continue;
        }
        let block_start = geometry.block_start_side;
        let block_end = geometry.block_end_side;
        let block_edges = logical_rect_side(margin, wm, block_start)
            + logical_rect_side(padding, wm, block_start)
            + logical_rect_side(border, wm, block_start)
            + logical_rect_side(margin, wm, block_end)
            + logical_rect_side(padding, wm, block_end)
            + logical_rect_side(border, wm, block_end);
        let noncontent_block = block_edges
            - logical_rect_side(margin, wm, block_start)
            - logical_rect_side(margin, wm, block_end);
        let declared_block = if geometry.vertical {
            taffy_style.size().width
        } else {
            taffy_style.size().height
        };
        let min_block = if geometry.vertical {
            taffy_style.min_size().width
        } else {
            taffy_style.min_size().height
        };
        let max_block = if geometry.vertical {
            taffy_style.max_size().width
        } else {
            taffy_style.max_size().height
        };
        let block_basis = if geometry.vertical {
            page.page_width()
        } else {
            page.page_height()
        };
        // An anchor without a declaration has no line to lean on — its layout was not
        // committed, or a fragment tree has no window for it — and placing it at the
        // page's block start would invent a note that was never anchored.
        let Some(&declaration) = declarations.get(&anchor.node_id) else {
            continue;
        };
        let declaration_stack = stack_position(page, &geometry, declaration);
        pending.push(PendingNote {
            root_id,
            note_id: anchor.node_id,
            side,
            band,
            declaration_stack,
            order: anchor.order,
            root: geometry,
            wm,
            content_inline,
            margin,
            padding,
            border,
            block_edges,
            noncontent_block,
            declared_block: declared_block.maybe_resolve(block_basis, &resolve_calc_value),
            min_block: min_block.maybe_resolve(block_basis, &resolve_calc_value),
            max_block: max_block.maybe_resolve(block_basis, &resolve_calc_value),
            border_box_sizing: border_box,
            content,
        });
    }
    drop(font_ctx);

    let root_taffy = crate::taffy_node_id(doc.root_element().id);
    let round_layout = doc.round_layout;
    let mut pass = crate::layout::LayoutPassState::new(doc);
    let mut plans = Vec::with_capacity(pending.len());
    for mut note in pending {
        #[cfg(feature = "writing-mode")]
        {
            pass.layout_wm = note.wm;
        }
        pass.measure_margin_note_layout(
            &mut note.content.layout,
            note.content_inline,
            scale,
            note.wm.is_vertical(),
        );

        #[cfg(feature = "writing-mode")]
        if note.wm.is_vertical() {
            let orientation = pass.nodes[note.root_id]
                .primary_styles()
                .map(|style| stylo_to_parley::text_orientation(style.clone_text_orientation()))
                .unwrap_or(parley::TextOrientation::Mixed);
            note.content
                .layout
                .apply_vertical_shaping_compatibility(&note.content.text, orientation);
        }
        #[cfg(feature = "writing-mode")]
        note.content.layout.set_vertical(note.wm.is_vertical());
        note.content
            .layout
            .clear_advances(&note.content.text, &note.content.ruby_ranges);
        let Some(note_style) = pass.nodes[note.note_id].primary_styles() else {
            continue;
        };
        let (indent, indent_options) = note_indent(&note_style, note.content_inline, scale);
        note.content.layout.set_text_indent(indent, indent_options);
        note.content
            .layout
            .break_all_lines(Some((note.content_inline * scale).max(0.0)));
        note.content.layout.align(
            stylo_to_parley::text_align(note_style.clone_text_align()),
            AlignmentOptions {
                align_when_overflowing: false,
                last_line_alignment: stylo_to_parley::text_align_last(
                    note_style.clone_text_align_last(),
                ),
            },
        );
        let ruby_placements = super::inline::resolve_ruby_placements(
            &note.content.layout,
            &note.content.ruby_pairs,
            note.wm.is_vertical().then_some(!note.wm.is_vertical_lr()),
        );
        let mut content_block = content_extent(
            note.declared_block,
            note.content.layout.height() / scale,
            note.border_box_sizing,
            note.noncontent_block,
        );
        if let Some(min) = note.min_block.map(|value| {
            content_extent(
                Some(value),
                0.0,
                note.border_box_sizing,
                note.noncontent_block,
            )
        }) {
            content_block = content_block.max(min);
        }
        if let Some(max) = note.max_block.map(|value| {
            content_extent(
                Some(value),
                f32::INFINITY,
                note.border_box_sizing,
                note.noncontent_block,
            )
        }) {
            content_block = content_block.min(max);
        }
        plans.push(Plan {
            root_id: note.root_id,
            note_id: note.note_id,
            side: note.side,
            band: note.band,
            declaration_stack: note.declaration_stack,
            order: note.order,
            root: note.root,
            wm: note.wm,
            content_inline: note.content_inline,
            content_block,
            outer_block: content_block + note.block_edges,
            margin: note.margin,
            padding: note.padding,
            border: note.border,
            text: note.content.text,
            layout: note.content.layout,
            ruby_ranges: note.content.ruby_ranges,
            ruby_pairs: note.content.ruby_pairs,
            ruby_placements,
            emphasis_ranges: note.content.emphasis_ranges,
        });
    }
    let mut ordered = plans.iter_mut().collect::<Vec<_>>();
    ordered.sort_by(|left, right| {
        let left_side = side_physical(left.wm, left.side);
        let right_side = side_physical(right.wm, right.side);
        physical_side_index(left_side)
            .cmp(&physical_side_index(right_side))
            .then_with(|| left.root.vertical.cmp(&right.root.vertical))
            .then_with(|| {
                physical_side_index(left.root.block_start_side)
                    .cmp(&physical_side_index(right.root.block_start_side))
            })
            .then_with(|| {
                left.declaration_stack
                    .total_cmp(&right.declaration_stack)
                    .then_with(|| left.order.cmp(&right.order))
            })
    });
    let mut occupied = f32::NEG_INFINITY;
    let mut stack_key = None;
    let mut placed_groups = Vec::with_capacity(ordered.len());
    for plan in ordered {
        let key = (
            physical_side_index(side_physical(plan.wm, plan.side)),
            plan.root.vertical,
            physical_side_index(plan.root.block_start_side),
        );
        if stack_key != Some(key) {
            stack_key = Some(key);
            occupied = f32::NEG_INFINITY;
        }
        let start = occupied.max(plan.declaration_stack);
        let block_start_progress = root_progress(page, &plan.root, start)
            + logical_rect_side(plan.margin, plan.wm, plan.root.block_start_side);
        let content_block_start = block_start_progress
            + logical_rect_side(plan.border, plan.wm, plan.root.block_start_side)
            + logical_rect_side(plan.padding, plan.wm, plan.root.block_start_side);
        let inline_start = inline_content_start(
            plan.band,
            plan.wm,
            plan.padding,
            plan.border,
            plan.margin,
            plan.content_inline,
        );

        let content = if plan.root.vertical {
            let x = if plan.root.block_starts_at_right {
                plan.root.content_x + plan.root.content_width
                    - content_block_start
                    - plan.content_block
            } else {
                plan.root.content_x + content_block_start
            };
            Rect::new(
                x,
                inline_start,
                x + plan.content_block,
                inline_start + plan.content_inline,
            )
        } else {
            let y = plan.root.content_y + content_block_start;
            Rect::new(
                inline_start,
                y,
                inline_start + plan.content_inline,
                y + plan.content_block,
            )
        };
        let padding_box = Rect::new(
            content.left - plan.padding.left,
            content.top - plan.padding.top,
            content.right + plan.padding.right,
            content.bottom + plan.padding.bottom,
        );
        let border = padding_border_box(content, plan.padding, plan.border);
        let margin_box = margin_box(border, plan.margin);
        let inline_dx = if plan.root.vertical {
            0.0
        } else {
            content.left - plan.root.content_x
        };
        let inline_dy = if plan.root.vertical {
            let root_starts_at_bottom = plan.root.inline_start_side == PhysicalSide::Bottom;
            let content_inline_start = if root_starts_at_bottom {
                content.bottom
            } else {
                content.top
            };
            let root_inline_start = if root_starts_at_bottom {
                plan.root.content_y + plan.root.content_height
            } else {
                plan.root.content_y
            };
            content_inline_start - root_inline_start
        } else {
            0.0
        };
        let first_block = plan
            .layout
            .get(0)
            .map(|line| line.metrics().block_min_coord)
            .unwrap_or(0.0);
        let delta = content_block_start * scale - first_block;
        let offsets = vec![delta; plan.layout.len()];
        plan.layout.shift_line_block_offsets(&offsets);

        let container_pb = if plan.root.vertical {
            taffy::Rect {
                left: content.top - plan.root.border_y,
                top: 0.0,
                right: 0.0,
                bottom: 0.0,
            }
        } else {
            taffy::Rect {
                left: content.left - plan.root.border_x,
                top: 0.0,
                right: 0.0,
                bottom: 0.0,
            }
        };
        let line_box_top = if plan.root.vertical {
            0.0
        } else {
            plan.root.content_y - plan.root.border_y
        };
        pass.place_inline_boxes_in_layout(
            &plan.layout,
            Size {
                width: Some(plan.content_inline),
                height: Some(plan.content_block),
            },
            Size {
                width: plan.content_inline,
                height: plan.content_block,
            },
            container_pb,
            line_box_top,
            if plan.wm.is_bidi_ltr() {
                taffy::Direction::Ltr
            } else {
                taffy::Direction::Rtl
            },
            scale,
            plan.root.vertical,
        );
        let group = MarginNoteGroup {
            node_id: plan.note_id,
            side: plan.side,
            text: std::mem::take(&mut plan.text),
            layout: std::mem::take(&mut plan.layout),
            ruby_ranges: std::mem::take(&mut plan.ruby_ranges),
            ruby_pairs: std::mem::take(&mut plan.ruby_pairs),
            ruby_placements: std::mem::take(&mut plan.ruby_placements),
            emphasis_ranges: std::mem::take(&mut plan.emphasis_ranges),
            inline_dx,
            inline_dy,
            content_box: content.into(),
            padding_box: padding_box.into(),
            border_box: border.into(),
            margin_box: margin_box.into(),
            content_inline_extent: plan.content_inline,
            content_block_extent: plan.content_block,
            page_fragments: Vec::new(),
        };
        let block_start = plan.root.block_start_side;
        let block_end = plan.root.block_end_side;
        let block_start_inset = logical_rect_side(plan.margin, plan.wm, block_start)
            + logical_rect_side(plan.border, plan.wm, block_start)
            + logical_rect_side(plan.padding, plan.wm, block_start);
        let block_end_inset = logical_rect_side(plan.margin, plan.wm, block_end)
            + logical_rect_side(plan.border, plan.wm, block_end)
            + logical_rect_side(plan.padding, plan.wm, block_end);
        placed_groups.push(PlacedGroup {
            root_id: plan.root_id,
            root: plan.root,
            wm: plan.wm,
            group,
            block_start_inset,
            block_end_inset,
            margin: plan.margin,
            padding: plan.padding,
            border: plan.border,
        });
        occupied = start + plan.outer_block;
    }

    // Placing the note's inline boxes writes their logical layouts into `unrounded_layout`;
    // physicalise once more so their `final_layout` (which the painter reads) carries the
    // same position without needing a second resolve pass.
    if !placed_groups.is_empty() {
        #[cfg(feature = "writing-mode")]
        pass.physicalise_and_round_layout(root_taffy, round_layout);
        #[cfg(not(feature = "writing-mode"))]
        if round_layout {
            taffy::round_layout(&mut pass, root_taffy);
        } else {
            pass.copy_unrounded_layout(root_taffy);
        }
    }

    placed_groups
}

pub(crate) fn resolve_margin_notes(doc: &mut BaseDocument) {
    let scale = doc.viewport().scale();
    let page_plan = doc
        .try_root_element()
        .and_then(|root| root.break_plan.as_deref().cloned());
    // A fragment-tree document has no page plan: the tree itself says which lines each
    // page holds, and the synthetic flow turns that into the page windows the placement
    // and pagination code expects.
    let (plan, flow) = match page_plan {
        Some(plan) => (Some(plan), None),
        None => match fragment_tree_note_flow(doc) {
            Some((plan, flow)) => (Some(plan), Some(flow)),
            None => (None, None),
        },
    };
    let mut placed_groups = place_margin_note_groups(doc, flow.as_ref());
    paginate_margin_groups(plan.as_ref(), scale, &mut placed_groups);
    let mut pass = crate::layout::LayoutPassState::new(doc);
    for placed in placed_groups.drain(..) {
        let node = &mut pass.nodes[placed.root_id];
        if let Some(text) = node
            .element_data_mut()
            .and_then(|element| element.inline_layout_data.as_mut())
        {
            text.margin_note_groups.push(placed.group);
        }
    }
}
