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
    let (edges, units, spans, _extent) = edges_of(
        doc,
        container,
        basis,
        FlowAxis::Y,
        false,
        false,
        0.0,
        Some(fragmentainer.full_block_size),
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
    if cut >= full_height - 0.5 {
        return Some((full_height - start_y, None));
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
    Some((cut - start_y, Some(token)))
}
