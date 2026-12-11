//! Fragmentation of grid containers.
//!
//! A grid lays its items out in rows; this slices the laid-out rows at the fragmentainer edge,
//! like a table slices its rows. Items in one row overlap along the block axis, so the groups
//! of overlapping item spans are the rows. The next page resumes at a row boundary and the
//! fragment tree shifts the continuation so its first row sits at the top.

use taffy::{BreakBetween, BreakToken, BreakTokenKind, Display, Fragmentainer};

use crate::BaseDocument;

/// The grid's rows, in the container's border-box coordinates: `(top, bottom)`.
pub(crate) fn grid_row_bands(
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
    let mut rows: Vec<(f32, f32)> = Vec::new();
    for (top, bottom) in spans {
        match rows.last_mut() {
            Some(last) if top < last.1 - 0.5 => last.1 = last.1.max(bottom),
            _ => rows.push((top, bottom)),
        }
    }
    Some(rows)
}

/// Cut a laid-out grid into the rows that fit one fragmentainer.
pub(crate) fn fragment_grid(
    doc: &BaseDocument,
    container: crate::NodeId,
    full_height: f32,
    fragmentainer: Fragmentainer,
    break_token: Option<BreakToken>,
) -> Option<(f32, Option<BreakToken>)> {
    if full_height <= fragmentainer.block_size + 0.5 {
        return None;
    }
    let rows = grid_row_bands(doc, container)?;
    let container_taffy = crate::taffy_node_id(container);
    let start = match break_token {
        Some(token)
            if token.kind == BreakTokenKind::Grid && token.node == container_taffy =>
        {
            token.child_index as usize
        }
        _ => 0,
    };
    if start >= rows.len() {
        return None;
    }

    let depth = fragmentainer.block_size;
    let mut end = start;
    while end < rows.len() {
        let height = if start == 0 {
            rows[end].1
        } else {
            rows[end].1 - rows[start].0
        };
        if height > depth + 0.5 && end > start {
            break;
        }
        end += 1;
    }
    if end >= rows.len() {
        return Some((full_height - rows[start].0, None));
    }
    let height = if start == 0 {
        rows[end - 1].1
    } else {
        rows[end - 1].1 - rows[start].0
    };
    let token = BreakToken {
        kind: BreakTokenKind::Grid,
        node: container_taffy,
        child_index: end as u32,
        line_index: 0,
        text_offset: 0,
        consumed_block_size: rows[end].0,
        forced_break: BreakBetween::Auto,
        page_name: None,
    };
    Some((height, Some(token)))
}
