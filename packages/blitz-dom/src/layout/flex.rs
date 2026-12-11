//! Fragmentation of flex containers.
//!
//! A column flex container stacks its items along the block axis, so it fragments between
//! items exactly as a block flow does. The flex algorithm lays every item out in one pass; this
//! slices the laid-out items at the fragmentainer edge and returns the token the next page
//! resumes at. The fragment tree shifts the continuation so its first item sits at the top.
//!
//! A row container puts its items across the flow and a wrapping container stacks lines, which
//! are not item boundaries along the block axis; both keep the monolithic path for now.

use style::computed_values::flex_direction::T as FlexDirection;
use taffy::{BreakBetween, BreakToken, BreakTokenKind, Display, Fragmentainer};

use crate::BaseDocument;

/// Cut a laid-out column flex container into the items that fit one fragmentainer.
pub(crate) fn fragment_flex(
    doc: &BaseDocument,
    container: crate::NodeId,
    full_height: f32,
    fragmentainer: Fragmentainer,
    break_token: Option<BreakToken>,
) -> Option<(f32, Option<BreakToken>)> {
    let node = &doc.nodes[container];
    let styles = node.primary_styles()?;
    if !matches!(
        styles.get_position().flex_direction,
        FlexDirection::Column
    ) {
        return None;
    }
    if full_height <= fragmentainer.block_size + 0.5 {
        return None;
    }

    let children = node.layout_children.borrow();
    let children = children.as_ref()?;
    let mut items: Vec<(f32, f32)> = Vec::new();
    for &child_id in children.iter() {
        let child = &doc.nodes[child_id];
        if child.taffy_display() == Display::None || child.is_out_of_flow() {
            continue;
        }
        let layout = child.unrounded_layout();
        items.push((layout.location.y, layout.location.y + layout.size.height));
    }
    if items.is_empty() {
        return None;
    }

    let container_taffy = crate::taffy_node_id(container);
    let start = match break_token {
        Some(token)
            if token.kind == BreakTokenKind::Flex && token.node == container_taffy =>
        {
            token.child_index as usize
        }
        _ => 0,
    };
    if start >= items.len() {
        return None;
    }

    let depth = fragmentainer.block_size;
    let mut end = start;
    while end < items.len() {
        // An item is atomic: it is carried when its bottom does not fit, not cut through.
        let height = if start == 0 {
            items[end].1
        } else {
            items[end].1 - items[start].0
        };
        if height > depth + 0.5 && end > start {
            break;
        }
        end += 1;
    }
    if end >= items.len() {
        return Some((full_height - items[start].0, None));
    }
    let height = if start == 0 {
        items[end - 1].1
    } else {
        items[end - 1].1 - items[start].0
    };
    let next_top = items[end].0;
    let token = BreakToken {
        kind: BreakTokenKind::Flex,
        node: container_taffy,
        child_index: end as u32,
        line_index: 0,
        text_offset: 0,
        consumed_block_size: next_top,
        forced_break: BreakBetween::Auto,
        page_name: None,
    };
    Some((height, Some(token)))
}
