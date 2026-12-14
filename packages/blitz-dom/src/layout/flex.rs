//! Fragmentation of flex containers.
//!
//! The flex algorithm lays every item out in one pass. A column container stacks its items
//! along the block axis and a wrapping row container stacks its flex lines; the v1 planner can
//! read the laid-out subtree and pick the same break points a block flow would use, including
//! forced breaks and line edges inside an item. This slices the container at that cut and
//! returns the token the next page resumes at; the fragment tree keeps only the part of each
//! item that belongs to the page.
//!
//! A non-wrapping row is one band as tall as its tallest item; it stays whole and overflows a
//! page rather than being cut across its items.

use taffy::{BreakBetween, BreakToken, BreakTokenKind, Fragmentainer};

use crate::BaseDocument;
use crate::layout::fragmentation::{FlowAxis, cut_bands, edges_of};

/// Whether the flex subtree asks for a forced break anywhere inside it.
///
/// A single-line row container is otherwise monolithic, but a forced break inside one of
/// its items still has to be honoured: the planner cuts the container at that break, and the
/// fragment tree keeps the item's part on each page.
pub(crate) fn subtree_has_forced_break(doc: &BaseDocument, node_id: crate::NodeId) -> bool {
    let node = &doc.nodes[node_id];
    let forced = node.primary_styles().is_some_and(|styles| {
        use style::values::computed::BreakBetween as StyleBreakBetween;
        let is_forced = |value: StyleBreakBetween| {
            matches!(
                value,
                StyleBreakBetween::Always
                    | StyleBreakBetween::Page
                    | StyleBreakBetween::Left
                    | StyleBreakBetween::Right
                    | StyleBreakBetween::Column
                    | StyleBreakBetween::Region
            )
        };
        is_forced(styles.clone_break_before()) || is_forced(styles.clone_break_after())
    });
    if forced {
        return true;
    }
    let children = node.layout_children.borrow();
    children.as_ref().is_some_and(|children| {
        children
            .iter()
            .any(|&child| subtree_has_forced_break(doc, child))
    })
}

/// Cut a laid-out flex container at the break a block flow would choose.
pub(crate) fn fragment_flex(
    doc: &BaseDocument,
    container: crate::NodeId,
    full_height: f32,
    fragmentainer: Fragmentainer,
    break_token: Option<BreakToken>,
) -> Option<(f32, Option<BreakToken>)> {
    let node = &doc.nodes[container];
    let layout = node.unrounded_layout();
    let start_y = match break_token {
        Some(token)
            if token.kind == BreakTokenKind::Flex
                && token.node == crate::taffy_node_id(container) =>
        {
            token.consumed_block_size
        }
        _ => 0.0,
    };
    let cross = (layout.size.width
        - layout.border.left
        - layout.border.right
        - layout.padding.left
        - layout.padding.right)
        .max(0.0);
    let basis = cross;

    // The v1 planner reads the flex subtree the same way it reads a block flow: forced breaks,
    // legal block and line edges, `widows`/`orphans`, `break-inside: avoid` and the rule that a
    // box too tall for a fragmentainer is cut. Its cut then becomes this fragment's end.
    let (edges, units, spans, _headers, _extent) = edges_of(
        doc,
        container,
        basis,
        FlowAxis::Y,
        false,
        false,
        0.0,
        Some(fragmentainer.full_block_size),
        // The items of the flex container take no part in the page-name sequence; Chrome
        // lets the container ask for the page, not the items inside it.
        true,
        // The v1 planner keeps the plan it has always built.
        false,
    );
    let bands = cut_bands(
        &edges,
        &units,
        &spans,
        start_y,
        fragmentainer.block_size,
        cross,
        full_height,
    );
    let cut = bands.first()?.end.min(full_height);
    // The block layout keeps a box's own insets on every fragment and lets paint slice the edge
    // at the break; the flex fragment follows the same shape so the flex box and its block
    // reference agree on where the border and content sit.
    let top_inset = layout.border.top + layout.padding.top;
    let bottom_inset = layout.border.bottom + layout.padding.bottom;
    let content_start = start_y.max(top_inset);
    let last = cut >= full_height - 0.5;
    let content_end = if last {
        (full_height - bottom_inset).max(content_start)
    } else {
        cut
    };
    let height = top_inset + (content_end - content_start).max(0.0) + bottom_inset;
    if last {
        return Some((height, None));
    }
    let token = BreakToken {
        kind: BreakTokenKind::Flex,
        node: crate::taffy_node_id(container),
        child_index: 0,
        line_index: 0,
        text_offset: 0,
        consumed_block_size: cut,
        forced_break: BreakBetween::Auto,
        page_name: None,
    };
    Some((height, Some(token)))
}
