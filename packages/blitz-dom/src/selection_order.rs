//! Selection in the order the text is painted.
//!
//! Note text lives in layouts of its own, outside the paragraph's text
//! stream. Folding a note back into its declaration anchor gives a stable
//! document order, but that is not where the reader sees the note: an
//! interline note is painted in a slot above its line, and a margin note in
//! the page margin. Selection therefore walks the painted text of every
//! inline root, gives each line a page/block/inline key, and orders the
//! segments by those keys. Atomic inlines inside a note (an inline-block
//! badge, say) are also emitted from the note's placeholder rather than from
//! their own root, because their own layout position is not where the note
//! paints them. DOM order is only a tie-breaker for segments that share a
//! position.

use crate::layout::fragmentation::FlowAxis;
use crate::node::{InlineNoteSource, MarginNoteRect, TextLayout, VerticalTextPaint};
use crate::{BaseDocument, Node};
use blitz_traits::node_id::NodeId;
use parley::InlineBoxKind;
use parley::PositionedLayoutItem;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

#[derive(Clone, Debug)]
pub(crate) struct Segment {
    node_id: NodeId,
    range: Range<usize>,
    page: usize,
    lane: u32,
    lane_block: f32,
    lane_priority: u8,
    block: f32,
    inline: f32,
    order: u32,
    /// An atomic inline (an inline-block badge), selected as one unit.
    atomic: bool,
}

#[derive(Clone, Copy)]
struct Lane {
    id: u32,
    block: f32,
    priority: u8,
}

struct RootFrame {
    content_x: f32,
    content_y: f32,
    block_offset: f32,
    vertical: Option<VerticalTextPaint>,
}

impl RootFrame {
    fn new(node: &Node, layout: &TextLayout) -> Self {
        let box_layout = node.final_layout();
        let absolute = layout_position(node);
        Self {
            content_x: absolute.0 + box_layout.border.left + box_layout.padding.left,
            content_y: absolute.1 + box_layout.border.top + box_layout.padding.top,
            block_offset: layout.block_offset,
            vertical: layout.vertical_text,
        }
    }

    /// Map one line's Parley coordinates to physical CSS pixels, relative to
    /// the document flow.
    fn physical(&self, block: f32, inline: f32) -> (f32, f32) {
        let block = block + self.block_offset;
        match self.vertical {
            Some(vertical) => {
                let x = if vertical.block_axis_starts_at_right {
                    vertical.block_extent - block
                } else {
                    block
                };
                let y = if vertical.inline_axis_needs_mirror {
                    vertical.inline_extent - inline
                } else {
                    inline
                };
                (self.content_x + x, self.content_y + y)
            }
            None => (self.content_x + inline, self.content_y + block),
        }
    }
}

/// Position a node in the document's layout coordinates.
///
/// Unlike [`Node::absolute_position`], this does not subtract scroll offsets:
/// scrolling moves every painted box together, so it must not change the
/// order in which those boxes are selected.
fn layout_position(node: &Node) -> (f32, f32) {
    let mut x = 0.0;
    let mut y = 0.0;
    let mut current = Some(node);
    while let Some(node) = current {
        let layout = node.final_layout();
        x += layout.location.x;
        y += layout.location.y;
        current = node.containing_block().map(|id| node.with(id));
    }
    (x, y)
}

fn page_key(page: usize, x: f32, y: f32, vertical: Option<VerticalTextPaint>) -> (usize, f32, f32) {
    match vertical {
        Some(vertical) if vertical.block_axis_starts_at_right => (page, -x, y),
        Some(_) => (page, x, y),
        None => (page, y, x),
    }
}

/// Convert a point in the continuous layout flow to a page and a point on
/// that page. Unpaged documents keep the flow coordinates and page zero.
fn flow_page_key(
    doc: &BaseDocument,
    x: f32,
    y: f32,
    vertical: Option<VerticalTextPaint>,
) -> (usize, f32, f32) {
    let Some(plan) = doc.root_element().break_plan.as_deref() else {
        return page_key(0, x, y, vertical);
    };
    let band = match plan.axis {
        FlowAxis::Y => plan
            .bands
            .iter()
            .enumerate()
            .find(|(_, band)| y < band.end)
            .or_else(|| plan.bands.iter().enumerate().last()),
        FlowAxis::X => {
            let along = if plan.reversed { plan.measure - x } else { x };
            plan.bands
                .iter()
                .enumerate()
                .find(|(_, band)| along < band.end)
                .or_else(|| plan.bands.iter().enumerate().last())
        }
    };
    let Some((index, band)) = band else {
        return page_key(0, x, y, vertical);
    };
    match plan.axis {
        FlowAxis::Y => page_key(
            index,
            band.origin.x + x - plan.cross_start,
            band.origin.y + (y - band.start),
            vertical,
        ),
        FlowAxis::X => {
            let along = if plan.reversed { plan.measure - x } else { x };
            let page_x = if plan.reversed {
                band.origin.x + plan.depth - (along - band.start)
            } else {
                band.origin.x + (along - band.start)
            };
            page_key(index, page_x, y, vertical)
        }
    }
}

/// Where one inline-root fragment's lines are painted on its page, in page-local
/// coordinates. A fragment tree has no continuous flow to order by, so selection
/// reads the position each fragment actually occupies on its page instead.
#[derive(Clone, Copy)]
struct FragmentSpan {
    page: usize,
    /// Global layout block coordinate of the fragment's first and last line.
    block_start: f32,
    block_end: f32,
    /// Page-local physical position of the fragment's content-box block start:
    /// the top for a horizontal flow, the block-start edge (the right for
    /// `vertical-rl`) for a vertical one.
    block_origin: f32,
    /// Page-local physical position of the fragment's content-box inline start.
    inline_origin: f32,
}

/// Collect every inline-root fragment's page and page-local placement.
fn fragment_spans(doc: &BaseDocument) -> Option<HashMap<NodeId, Vec<FragmentSpan>>> {
    let tree = doc.fragment_tree()?;
    doc.page_box()?;
    fn walk(
        doc: &BaseDocument,
        fragment: &crate::Fragment,
        spans: &mut HashMap<NodeId, Vec<FragmentSpan>>,
    ) {
        if let Some(lines) = fragment.lines {
            if let Some(text) = doc
                .get_node(fragment.node)
                .and_then(|node| node.element_data())
                .and_then(|element| element.inline_layout_data.as_ref())
            {
                let starts = text.line_block_starts();
                let block_start = starts.get(lines.start as usize).copied().unwrap_or(0.0);
                let block_end = text
                    .layout
                    .get(lines.end.saturating_sub(1) as usize)
                    .map(|line| line.metrics().block_max_coord)
                    .unwrap_or(block_start);
                let layout = doc
                    .get_node(fragment.node)
                    .map(|node| {
                        if text.vertical_text.is_some() || doc.page_box.is_none() {
                            *node.final_layout()
                        } else {
                            *node.unrounded_layout()
                        }
                    })
                    .unwrap_or_default();
                // A slice's cut edges carry no decoration: the block-start inset
                // belongs to the first fragment and the block-end inset to the last,
                // matching the line painter's placement of the slice.
                let first = fragment.flags.is_first;
                let (block_origin, inline_origin) = match text.vertical_text {
                    Some(vertical) if vertical.block_axis_starts_at_right => (
                        fragment.offset.x
                            + fragment.size.width
                            - if first {
                                layout.border.right + layout.padding.right
                            } else {
                                0.0
                            },
                        fragment.offset.y + layout.border.top + layout.padding.top,
                    ),
                    Some(_) => (
                        fragment.offset.x
                            + if first {
                                layout.border.left + layout.padding.left
                            } else {
                                0.0
                            },
                        fragment.offset.y + layout.border.top + layout.padding.top,
                    ),
                    None => (
                        fragment.offset.y
                            + if first {
                                layout.border.top + layout.padding.top
                            } else {
                                0.0
                            },
                        fragment.offset.x + layout.border.left + layout.padding.left,
                    ),
                };
                spans
                    .entry(fragment.node)
                    .or_default()
                    .push(FragmentSpan {
                        page: fragment.fragmentainer as usize,
                        block_start,
                        block_end,
                        block_origin,
                        inline_origin,
                    });
            }
        }
        for child in &fragment.children {
            walk(doc, child, spans);
        }
    }
    let mut spans: HashMap<NodeId, Vec<FragmentSpan>> = HashMap::new();
    for index in 0..tree.page_count() {
        if let Some(page) = tree.page(index) {
            walk(doc, page, &mut spans);
        }
    }
    for list in spans.values_mut() {
        list.sort_by(|left, right| left.block_start.total_cmp(&right.block_start));
    }
    Some(spans)
}

fn line_key(
    doc: &BaseDocument,
    node_id: NodeId,
    frame: &RootFrame,
    layout: &TextLayout,
    block: f32,
    inline: f32,
    spans: Option<&HashMap<NodeId, Vec<FragmentSpan>>>,
) -> (usize, f32, f32) {
    let scale = layout.layout.scale();
    if let Some(span) = spans
        .and_then(|spans| spans.get(&node_id))
        .and_then(|list| {
            list.iter()
                .find(|span| block >= span.block_start - 0.5 && block <= span.block_end + 0.5)
        })
    {
        let delta = (block - span.block_start) / scale;
        let inline_css = inline / scale;
        let inline = match frame.vertical {
            Some(vertical) if vertical.inline_axis_needs_mirror => {
                vertical.inline_extent - inline_css
            }
            _ => inline_css,
        };
        let (x, y) = match frame.vertical {
            Some(vertical) if vertical.block_axis_starts_at_right => {
                (span.block_origin - delta, span.inline_origin + inline)
            }
            Some(_) => (span.block_origin + delta, span.inline_origin + inline),
            None => (span.inline_origin + inline, span.block_origin + delta),
        };
        return page_key(span.page, x, y, frame.vertical);
    }
    let (x, y) = frame.physical(block / scale, inline / scale);
    flow_page_key(doc, x, y, frame.vertical)
}

fn margin_key(
    page: usize,
    x: f32,
    y: f32,
    vertical: Option<VerticalTextPaint>,
) -> (usize, f32, f32) {
    // A margin note's boxes are already in page coordinates. Do not run them
    // through `flow_page_key` a second time.
    page_key(page, x, y, vertical)
}

/// Build or reuse the painted-order segments for the current layout.
fn segments(doc: &BaseDocument) -> Arc<Vec<Segment>> {
    if let Some((epoch, segments)) = doc.selection_segments.borrow().as_ref()
        && *epoch == doc.selection_order_epoch
    {
        return Arc::clone(segments);
    }
    let segments = Arc::new(build_segments(doc));
    *doc.selection_segments.borrow_mut() = Some((doc.selection_order_epoch, Arc::clone(&segments)));
    segments
}

/// Build the visual segments of all inline roots.
fn build_segments(doc: &BaseDocument) -> Vec<Segment> {
    let mut segments = Vec::new();
    let mut order = 0u32;
    let mut next_lane = 0u32;
    let spans = fragment_spans(doc);
    // Atomic inlines (inline-block badges) are painted as part of the line
    // that contains their placeholder, not as independent body boxes. Their
    // own inline roots are skipped; their text is emitted from the placeholder.
    let atomic_inline_roots = atomic_inline_roots(doc);
    for (_, node) in doc.tree().iter() {
        if atomic_inline_roots.contains(&node.id) {
            continue;
        }
        let Some(layout) = node
            .element_data()
            .and_then(|element| element.inline_layout_data.as_ref())
        else {
            continue;
        };
        let frame = RootFrame::new(node, layout);

        // Body lines, in line-item order. This keeps atomic inlines and inline
        // notes between the text runs that surround them.
        let mut inline_notes_seen = HashSet::new();
        for line in layout.layout.lines() {
            let metrics = line.metrics();
            let key = line_key(
                doc,
                node.id,
                &frame,
                layout,
                metrics.block_min_coord,
                metrics.inline_min_coord,
                spans.as_ref(),
            );
            let lane = Lane {
                id: next_lane,
                block: key.1,
                priority: 1,
            };
            next_lane += 1;
            let scale = layout.layout.scale();
            for item in line.items() {
                match item {
                    PositionedLayoutItem::GlyphRun(run) => {
                        push_segment(
                            &mut segments,
                            &mut order,
                            node.id,
                            glyph_run_text_range(&run),
                            lane,
                            key,
                            key.2 + run.offset() / scale,
                        );
                    }
                    PositionedLayoutItem::InlineBox(inline_box) => {
                        let id = NodeId::from_u64(inline_box.id);
                        if let Some(source) = layout
                            .inline_notes
                            .iter()
                            .find(|source| source.node_id == id)
                        {
                            if let Some(Some(fragment)) =
                                layout.inline_note_fragments.get(inline_box.index)
                            {
                                inline_notes_seen.insert(id);
                                push_inline_note_fragment_segments(
                                    &mut segments,
                                    &mut order,
                                    doc,
                                    source,
                                    fragment,
                                    lane,
                                    key,
                                    key.2 + inline_box.x / scale,
                                );
                            }
                        } else if inline_box.kind == InlineBoxKind::InFlow {
                            push_atomic_lines(
                                &mut segments,
                                &mut order,
                                doc,
                                inline_box.id,
                                lane,
                                key,
                                key.2 + inline_box.x / scale,
                            );
                        }
                    }
                }
            }
        }

        // A note-only paragraph can carry an inline note without producing a
        // body line. Put the note at the root's content start so it still
        // participates in visual selection between the surrounding blocks.
        for source in &layout.inline_notes {
            if inline_notes_seen.contains(&source.node_id) {
                continue;
            }
            let key = line_key(doc, node.id, &frame, layout, 0.0, 0.0, spans.as_ref());
            let lane = Lane {
                id: next_lane,
                block: key.1,
                priority: 1,
            };
            next_lane += 1;
            push_inline_note_segments(&mut segments, &mut order, doc, source, lane, key, key.2);
        }

        // Interline notes are ordinary layout lines whose block offsets were
        // shifted into their slots. The stream and the body share the inline
        // root's layout axes, so the same frame maps both.
        if let Some(stream) = layout.interline.as_ref() {
            for line in stream.layout.lines() {
                let metrics = line.metrics();
                let key = line_key(
                    doc,
                    node.id,
                    &frame,
                    layout,
                    metrics.block_min_coord,
                    metrics.inline_min_coord,
                    spans.as_ref(),
                );
                let lane = Lane {
                    id: next_lane,
                    block: key.1,
                    priority: 0,
                };
                next_lane += 1;
                push_interline_line_segments(
                    &mut segments,
                    &mut order,
                    doc,
                    stream,
                    line,
                    lane,
                    key,
                );
            }
        }

        // Margin notes are painted in page coordinates. Each page fragment
        // owns a line range; unpaged groups have a single content box.
        for group in &layout.margin_note_groups {
            let scale = group.layout.scale();
            let group_lane = Lane {
                id: next_lane,
                block: 0.0,
                priority: match group.side {
                    crate::node::MarginNoteSide::InlineStart => 0,
                    crate::node::MarginNoteSide::InlineEnd => 2,
                },
            };
            next_lane += 1;
            let mut fragment_lane: Option<(usize, f32)> = None;
            let first_line_block = group
                .layout
                .lines()
                .next()
                .map(|line| line.metrics().block_min_coord)
                .unwrap_or(0.0);
            for (line_index, line) in group.layout.lines().enumerate() {
                let fragment = if group.page_fragments.is_empty() {
                    None
                } else {
                    group.page_fragments.iter().find(|fragment| {
                        fragment.line_start <= line_index && line_index < fragment.line_end
                    })
                };
                if !group.page_fragments.is_empty() && fragment.is_none() {
                    continue;
                }
                let base = fragment.map_or(group.content_box, |fragment| fragment.content_box);
                let page = fragment.map_or(0, |fragment| fragment.page_index);
                let block_start = fragment
                    .map(|fragment| {
                        group
                            .layout
                            .lines()
                            .nth(fragment.line_start)
                            .map(|line| line.metrics().block_min_coord)
                            .unwrap_or(first_line_block)
                    })
                    .unwrap_or(first_line_block);
                let metrics = line.metrics();
                let block_delta = (metrics.block_min_coord - block_start) / scale;
                let inline_delta = metrics.inline_min_coord / scale;
                // A fragment-tree note fragment is already keyed page-locally, like the
                // body segments; the v1 plan keys both in absolute flow coordinates.
                let (x, y) = margin_physical(base, block_delta, inline_delta, frame.vertical);
                let key = margin_key(page, x, y, frame.vertical);
                let fragment_start = fragment.map_or(0, |fragment| fragment.line_start);
                let lane_block = match fragment_lane {
                    Some((start, block)) if start == fragment_start => block,
                    _ => {
                        fragment_lane = Some((fragment_start, key.1));
                        key.1
                    }
                };
                let lane = Lane {
                    block: lane_block,
                    ..group_lane
                };
                for item in line.items() {
                    match item {
                        PositionedLayoutItem::GlyphRun(run) => {
                            push_segment(
                                &mut segments,
                                &mut order,
                                group.node_id,
                                glyph_run_text_range(&run),
                                lane,
                                key,
                                key.2 + run.offset() / scale,
                            );
                        }
                        PositionedLayoutItem::InlineBox(inline_box)
                            if inline_box.kind == InlineBoxKind::InFlow =>
                        {
                            push_atomic_lines(
                                &mut segments,
                                &mut order,
                                doc,
                                inline_box.id,
                                lane,
                                key,
                                key.2 + inline_box.x / scale,
                            );
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    segments.sort_by(|a, b| {
        a.page
            .cmp(&b.page)
            .then_with(|| a.lane_block.total_cmp(&b.lane_block))
            .then_with(|| a.lane_priority.cmp(&b.lane_priority))
            .then_with(|| a.lane.cmp(&b.lane))
            .then_with(|| a.block.total_cmp(&b.block))
            .then_with(|| a.inline.total_cmp(&b.inline))
            .then_with(|| a.order.cmp(&b.order))
    });
    segments
}

/// The logical text a positioned glyph run covers.
///
/// A run scoped to a line splits into several positioned items (one per style
/// span, plus text-spacing and vertical-shaping slices), and `Run::text_range`
/// reports the whole line for every one of them. Using it per item would emit
/// the line once per span, overlapping in painted order.
fn glyph_run_text_range(
    run: &parley::layout::GlyphRun<'_, crate::node::TextBrush>,
) -> Range<usize> {
    let mut clusters = run.clusters();
    let Some(first) = clusters.next() else {
        return 0..0;
    };
    let mut range = first.text_range();
    for cluster in clusters {
        let cluster = cluster.text_range();
        range.start = range.start.min(cluster.start);
        range.end = range.end.max(cluster.end);
    }
    range
}

fn push_segment(
    segments: &mut Vec<Segment>,
    order: &mut u32,
    node_id: NodeId,
    range: Range<usize>,
    lane: Lane,
    key: (usize, f32, f32),
    inline: f32,
) {
    if range.is_empty() {
        return;
    }
    segments.push(Segment {
        node_id,
        range,
        page: key.0,
        lane: lane.id,
        lane_block: lane.block,
        lane_priority: lane.priority,
        block: key.1,
        inline,
        order: *order,
        atomic: false,
    });
    *order += 1;
}

fn push_inline_note_segments(
    segments: &mut Vec<Segment>,
    order: &mut u32,
    doc: &BaseDocument,
    source: &InlineNoteSource,
    lane: Lane,
    key: (usize, f32, f32),
    inline: f32,
) {
    // Fallback for a note no body line carries (a note-only paragraph): emit
    // the whole note at the root's content start.
    for line in source.layout.lines() {
        for item in line.items() {
            match item {
                PositionedLayoutItem::GlyphRun(run) => {
                    push_segment(
                        segments,
                        order,
                        source.node_id,
                        glyph_run_text_range(&run),
                        lane,
                        key,
                        inline,
                    );
                }
                PositionedLayoutItem::InlineBox(inline_box)
                    if inline_box.kind == InlineBoxKind::InFlow =>
                {
                    push_atomic_lines(segments, order, doc, inline_box.id, lane, key, inline);
                }
                _ => {}
            }
        }
    }
}

/// Emit one painted fragment of an inline note at the body line that carries
/// it.
///
/// A long note continues on the following body lines, and each fragment can
/// land on a different page. The fragment's text ranges and its place on this
/// line are what put it in painted order; emitting the whole note at its first
/// fragment would pull later fragments onto the first fragment's page and line.
#[allow(clippy::too_many_arguments)]
fn push_inline_note_fragment_segments(
    segments: &mut Vec<Segment>,
    order: &mut u32,
    doc: &BaseDocument,
    source: &InlineNoteSource,
    fragment: &crate::node::InlineNoteFragment,
    lane: Lane,
    key: (usize, f32, f32),
    inline: f32,
) {
    let Some(segment) = source.segments.get(fragment.segment_index) else {
        return;
    };
    let Some(line) = source.layout.get(segment.line_index) else {
        return;
    };
    for (text_range, unit_range) in [
        (&fragment.first_range, &fragment.first_unit_range),
        (&fragment.second_range, &fragment.second_unit_range),
    ] {
        // A row can hold only an atomic child (an inline-block badge): its
        // text range is empty, but the badge still paints on this line.
        let row_boxes: Vec<usize> = segment
            .units
            .get(unit_range.clone())
            .map(|units| {
                units
                    .iter()
                    .filter_map(|unit| unit.inline_box_index)
                    .collect()
            })
            .unwrap_or_default();
        for item in line.items() {
            match item {
                PositionedLayoutItem::GlyphRun(run) => {
                    if text_range.is_empty() {
                        continue;
                    }
                    let range = glyph_run_text_range(&run);
                    let start = range.start.max(text_range.start);
                    let end = range.end.min(text_range.end);
                    if start < end {
                        push_segment(
                            segments,
                            order,
                            source.node_id,
                            start..end,
                            lane,
                            key,
                            inline,
                        );
                    }
                }
                PositionedLayoutItem::InlineBox(inline_box)
                    if inline_box.kind == InlineBoxKind::InFlow
                        && row_boxes.contains(&inline_box.index) =>
                {
                    push_atomic_lines(segments, order, doc, inline_box.id, lane, key, inline);
                }
                _ => {}
            }
        }
    }
}

fn push_interline_line_segments(
    segments: &mut Vec<Segment>,
    order: &mut u32,
    doc: &BaseDocument,
    stream: &crate::node::InterlineNoteStream,
    line: parley::layout::Line<'_, crate::node::TextBrush>,
    lane: Lane,
    key: (usize, f32, f32),
) {
    let scale = stream.layout.scale();
    for item in line.items() {
        match item {
            PositionedLayoutItem::GlyphRun(run) => {
                let run_range = glyph_run_text_range(&run);
                for source in &stream.sources {
                    if !source.active {
                        continue;
                    }
                    let start = run_range.start.max(source.text_range.start);
                    let end = run_range.end.min(source.text_range.end);
                    if start >= end {
                        continue;
                    }
                    push_segment(
                        segments,
                        order,
                        source.node_id,
                        start - source.text_range.start..end - source.text_range.start,
                        lane,
                        key,
                        key.2 + run.offset() / scale,
                    );
                }
            }
            PositionedLayoutItem::InlineBox(inline_box)
                if inline_box.kind == InlineBoxKind::InFlow =>
            {
                push_atomic_lines(
                    segments,
                    order,
                    doc,
                    inline_box.id,
                    lane,
                    key,
                    key.2 + inline_box.x / scale,
                );
            }
            _ => {}
        }
    }
}

fn push_atomic_lines(
    segments: &mut Vec<Segment>,
    order: &mut u32,
    doc: &BaseDocument,
    id: u64,
    lane: Lane,
    key: (usize, f32, f32),
    inline: f32,
) {
    let node_id = NodeId::from_u64(id);
    let Some(layout) = doc
        .get_node(node_id)
        .and_then(|node| node.element_data()?.inline_layout_data.as_ref())
    else {
        return;
    };
    let scale = layout.layout.scale();
    for line in layout.layout.lines() {
        push_segment(
            segments,
            order,
            node_id,
            line.text_range(),
            lane,
            key,
            inline + line.metrics().inline_min_coord / scale,
        );
        if let Some(segment) = segments.last_mut() {
            segment.atomic = true;
        }
    }
}

pub(crate) fn atomic_inline_roots(doc: &BaseDocument) -> Arc<HashSet<NodeId>> {
    if let Some((epoch, roots)) = doc.selection_atomic_roots.borrow().as_ref()
        && *epoch == doc.selection_order_epoch
    {
        return Arc::clone(roots);
    }
    let roots = Arc::new(build_atomic_inline_roots(doc));
    *doc.selection_atomic_roots.borrow_mut() =
        Some((doc.selection_order_epoch, Arc::clone(&roots)));
    roots
}

fn build_atomic_inline_roots(doc: &BaseDocument) -> HashSet<NodeId> {
    let mut roots = HashSet::new();
    for (_, node) in doc.tree().iter() {
        let Some(layout) = node
            .element_data()
            .and_then(|element| element.inline_layout_data.as_ref())
        else {
            continue;
        };
        collect_atomic_roots(doc, &layout.layout, &mut roots);
        for source in &layout.inline_notes {
            collect_atomic_roots(doc, &source.layout, &mut roots);
        }
        if let Some(stream) = layout.interline.as_ref() {
            collect_atomic_roots(doc, &stream.layout, &mut roots);
        }
        for group in &layout.margin_note_groups {
            collect_atomic_roots(doc, &group.layout, &mut roots);
        }
    }
    roots
}

fn collect_atomic_roots(
    doc: &BaseDocument,
    layout: &parley::layout::Layout<crate::node::TextBrush>,
    roots: &mut HashSet<NodeId>,
) {
    for line in layout.lines() {
        for item in line.items() {
            let PositionedLayoutItem::InlineBox(inline_box) = item else {
                continue;
            };
            if inline_box.kind != InlineBoxKind::InFlow {
                continue;
            }
            let node_id = NodeId::from_u64(inline_box.id);
            if doc
                .get_node(node_id)
                .and_then(|node| node.element_data()?.inline_layout_data.as_ref())
                .is_some()
            {
                roots.insert(node_id);
            }
        }
    }
}

fn margin_physical(
    rect: MarginNoteRect,
    block_delta: f32,
    inline_delta: f32,
    vertical: Option<VerticalTextPaint>,
) -> (f32, f32) {
    match vertical {
        Some(vertical) => {
            let x = if vertical.block_axis_starts_at_right {
                rect.right - block_delta
            } else {
                rect.left + block_delta
            };
            let y = if vertical.inline_axis_needs_mirror {
                rect.bottom - inline_delta
            } else {
                rect.top + inline_delta
            };
            (x, y)
        }
        None => (rect.left + inline_delta, rect.top + block_delta),
    }
}

fn choose_candidate(
    segments: &[Segment],
    candidates: &[usize],
    offset: usize,
) -> Option<(usize, usize)> {
    let chosen = candidates
        .iter()
        .copied()
        .find(|&index| {
            let range = &segments[index].range;
            offset > 0 && range.start == offset && range.start < range.end
        })
        .or_else(|| {
            candidates.iter().copied().find(|&index| {
                let range = &segments[index].range;
                range.start < offset && offset < range.end
            })
        })
        .or_else(|| {
            candidates.iter().copied().find(|&index| {
                let range = &segments[index].range;
                range.end == offset
            })
        })
        .unwrap_or(*candidates.first()?);
    Some((
        chosen,
        offset.clamp(segments[chosen].range.start, segments[chosen].range.end),
    ))
}

/// Locate both endpoints in one pass over the visual segments. At a line
/// boundary the caret belongs to the following segment, so a run of text after
/// a note starts at the same byte offset as the note's end without ambiguity.
fn locate_pair(
    segments: &[Segment],
    anchor_node: NodeId,
    anchor_offset: usize,
    focus_node: NodeId,
    focus_offset: usize,
) -> Option<((usize, usize), (usize, usize))> {
    let mut anchor_candidates = Vec::new();
    let mut focus_candidates = Vec::new();
    for (index, segment) in segments.iter().enumerate() {
        if segment.node_id == anchor_node
            && segment.range.start <= anchor_offset
            && anchor_offset <= segment.range.end
        {
            anchor_candidates.push(index);
        }
        if segment.node_id == focus_node
            && segment.range.start <= focus_offset
            && focus_offset <= segment.range.end
        {
            focus_candidates.push(index);
        }
    }
    let anchor = choose_candidate(segments, &anchor_candidates, anchor_offset)?;
    let focus = choose_candidate(segments, &focus_candidates, focus_offset)?;
    Some((anchor, focus))
}

/// Selection ranges in painted order, or `None` when an endpoint is not in a
/// layout this module can order.
pub(crate) fn selection_ranges(
    doc: &BaseDocument,
    anchor_node: NodeId,
    anchor_offset: usize,
    focus_node: NodeId,
    focus_offset: usize,
) -> Option<Vec<(NodeId, usize, usize)>> {
    let segments = segments(doc);
    if segments.is_empty() {
        return None;
    }
    let ((anchor_index, anchor_offset), (focus_index, focus_offset)) = locate_pair(
        &segments,
        anchor_node,
        anchor_offset,
        focus_node,
        focus_offset,
    )?;

    let (first_index, mut first_offset, last_index, mut last_offset) =
        if (anchor_index, anchor_offset) <= (focus_index, focus_offset) {
            (anchor_index, anchor_offset, focus_index, focus_offset)
        } else {
            (focus_index, focus_offset, anchor_index, anchor_offset)
        };
    // An atomic inline is one visible box: a press or a drag anywhere on it
    // selects the whole label rather than a glyph at the caret offset.
    if segments[first_index].atomic {
        first_offset = segments[first_index].range.start;
    }
    if segments[last_index].atomic {
        last_offset = segments[last_index].range.end;
    }

    let mut ranges: Vec<(NodeId, usize, usize)> = Vec::new();
    for (index, segment) in segments
        .iter()
        .enumerate()
        .take(last_index + 1)
        .skip(first_index)
    {
        let start = if index == first_index {
            first_offset
        } else {
            segment.range.start
        };
        let end = if index == last_index {
            last_offset
        } else {
            segment.range.end
        };
        let start = start.max(segment.range.start);
        let end = end.min(segment.range.end);
        if start >= end {
            continue;
        }
        if let Some((node_id, _, previous_end)) = ranges.last_mut()
            && *node_id == segment.node_id
            && *previous_end == start
        {
            *previous_end = end;
        } else {
            ranges.push((segment.node_id, start, end));
        }
    }
    Some(ranges)
}
