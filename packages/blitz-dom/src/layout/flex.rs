//! Fragmentation of flex containers.
//!
//! The flex algorithm lays every item out in one pass. A column container stacks its items
//! along the block axis and a wrapping row container stacks its flex lines; in both, the groups
//! of overlapping item spans are the units a page may break between. This slices those bands at
//! the fragmentainer edge and returns the token the next page resumes at; the fragment tree
//! shifts the continuation so its first band sits at the top.
//!
//! A non-wrapping row is one band as tall as its tallest item; it stays whole and overflows a
//! page rather than being cut across its items.

use taffy::{BreakBetween, BreakToken, BreakTokenKind, Display, Fragmentainer};

use crate::BaseDocument;

/// The flex container's bands along the block axis, in its border-box coordinates.
///
/// Items in one flex line overlap along the block axis, so the groups of overlapping spans are
/// the lines; a column container's items do not overlap and each is a band of its own.
pub(crate) fn flex_bands(
    doc: &BaseDocument,
    container: crate::NodeId,
) -> Option<Vec<(f32, f32)>> {
    let children = doc.nodes[container].layout_children.borrow();
    let children = children.as_ref()?;
    let mut spans: Vec<(f32, f32)> = Vec::new();
    for &child_id in children.iter() {
        let child = &doc.nodes[child_id];
        if child.taffy_display() == Display::None || child.is_out_of_flow() {
            continue;
        }
        let layout = child.unrounded_layout();
        if layout.size.height <= 0.0 {
            continue;
        }
        spans.push((layout.location.y, layout.location.y + layout.size.height));
    }
    if spans.is_empty() {
        return None;
    }
    spans.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut bands: Vec<(f32, f32)> = Vec::new();
    for (top, bottom) in spans {
        match bands.last_mut() {
            Some(last) if top < last.1 - 0.5 => last.1 = last.1.max(bottom),
            _ => bands.push((top, bottom)),
        }
    }
    Some(bands)
}

/// Cut a laid-out flex container into the bands that fit one fragmentainer.
pub(crate) fn fragment_flex(
    doc: &BaseDocument,
    container: crate::NodeId,
    full_height: f32,
    fragmentainer: Fragmentainer,
    break_token: Option<BreakToken>,
) -> Option<(f32, Option<BreakToken>)> {
    if full_height <= fragmentainer.block_size + 0.5 {
        return None;
    }
    let bands = flex_bands(doc, container)?;
    let container_taffy = crate::taffy_node_id(container);
    let start = match break_token {
        Some(token)
            if token.kind == BreakTokenKind::Flex && token.node == container_taffy =>
        {
            token.child_index as usize
        }
        _ => 0,
    };
    if start >= bands.len() {
        return None;
    }

    let depth = fragmentainer.block_size;
    let mut end = start;
    while end < bands.len() {
        // A band is atomic: it is carried when its bottom does not fit, not cut through.
        let height = if start == 0 {
            bands[end].1
        } else {
            bands[end].1 - bands[start].0
        };
        if height > depth + 0.5 && end > start {
            break;
        }
        end += 1;
    }
    if end >= bands.len() {
        return Some((full_height - bands[start].0, None));
    }
    let height = if start == 0 {
        bands[end - 1].1
    } else {
        bands[end - 1].1 - bands[start].0
    };
    let next_top = bands[end].0;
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
