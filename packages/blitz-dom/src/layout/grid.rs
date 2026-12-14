//! Fragmentation of grid containers.
//!
//! A grid lays its items out in rows; this slices the laid-out rows at the fragmentainer edge,
//! like a table slices its rows. Items in one row overlap along the block axis, so the groups
//! of overlapping item spans are the rows. The next page resumes at a row boundary and the
//! fragment tree shifts the continuation so its first row sits at the top.

use taffy::{BreakBetween, BreakToken, BreakTokenKind, DetailedLayoutInfo, Fragmentainer};

use crate::BaseDocument;

/// The grid's row tracks, in the container's border-box coordinates: `(top, bottom)`.
///
/// Taffy records the resolved track positions, which already carry the container's insets,
/// gaps and content alignment. Using the tracks rather than the items' spans lets an item that
/// spans several rows be sliced across the pages those rows occupy instead of merging them into
/// one unbreakable band.
pub(crate) fn grid_row_bands(
    doc: &BaseDocument,
    container: crate::NodeId,
) -> Option<Vec<(f32, f32)>> {
    let element = doc.nodes[container].element_data()?;
    let DetailedLayoutInfo::Grid(info) = &element.detailed_layout_info else {
        return None;
    };
    let bands: Vec<(f32, f32)> = info
        .rows
        .positions
        .iter()
        .filter(|line| line.end > line.start + 0.01)
        .map(|line| (line.start, line.end))
        .collect();
    (!bands.is_empty()).then_some(bands)
}

/// Cut a laid-out grid into the rows that fit one fragmentainer.
/// Whether the subtree asks for a forced break at its start (or end).
///
/// A forced break on a grid item, or inside its content, propagates to the grid's outer
/// edges, exactly as it does for a table cell: the grid moves to the next fragmentainer.
fn subtree_has_forced_break(doc: &BaseDocument, node_id: crate::NodeId, before: bool) -> bool {
    let node = &doc.nodes[node_id];
    let forced = node.primary_styles().is_some_and(|styles| {
        use style::values::computed::BreakBetween as StyleBreakBetween;
        let value = if before {
            styles.clone_break_before()
        } else {
            styles.clone_break_after()
        };
        matches!(
            value,
            StyleBreakBetween::Always
                | StyleBreakBetween::Page
                | StyleBreakBetween::Left
                | StyleBreakBetween::Right
                | StyleBreakBetween::Column
                | StyleBreakBetween::Region
        )
    });
    if forced {
        return true;
    }
    let children = node.layout_children.borrow();
    children.as_ref().is_some_and(|children| {
        children
            .iter()
            .any(|&child| subtree_has_forced_break(doc, child, before))
    })
}

pub(crate) fn fragment_grid(
    doc: &BaseDocument,
    container: crate::NodeId,
    full_height: f32,
    fragmentainer: Fragmentainer,
    break_token: Option<BreakToken>,
) -> Option<(f32, Option<BreakToken>)> {
    let container_taffy = crate::taffy_node_id(container);
    // A forced break on an item moves the whole grid to the next fragmentainer: the grid
    // cannot start before the item that asks for the break.
    let grid_at_start = break_token.map_or(true, |token| token.child_index == 0);
    if !fragmentainer.is_first
        && grid_at_start
        && doc.nodes[container]
            .children
            .iter()
            .any(|&child| subtree_has_forced_break(doc, child, true))
    {
        return Some((
            0.0,
            Some(BreakToken {
                kind: BreakTokenKind::Grid,
                node: container_taffy,
                child_index: 0,
                line_index: 0,
                text_offset: 0,
                consumed_block_size: 0.0,
                forced_break: BreakBetween::Page,
                page_name: None,
            }),
        ));
    }
    if full_height <= fragmentainer.block_size + 0.5 {
        return None;
    }
    let rows = match grid_row_bands(doc, container) {
        Some(rows) if !rows.is_empty() => rows,
        _ => {
            // A grid with no items (a `display: table` box with no table structure lands
            // here) is a single box. In the screen column passes it is sliced at the depth
            // left, resuming from the consumed size, like a table with no rows.
            if !(doc.fragmentation_v2_screen_columns
                && fragmentainer.kind == taffy::FragmentainerKind::Column)
            {
                return None;
            }
            let consumed = match break_token {
                Some(token)
                    if token.kind == BreakTokenKind::Grid && token.node == container_taffy =>
                {
                    token.consumed_block_size
                }
                _ => 0.0,
            };
            let remaining = (full_height - consumed).max(0.0);
            if remaining > fragmentainer.block_size + 0.5 && fragmentainer.block_size > 0.5 {
                return Some((
                    fragmentainer.block_size,
                    Some(BreakToken {
                        kind: BreakTokenKind::Grid,
                        node: container_taffy,
                        child_index: 0,
                        line_index: 0,
                        text_offset: 0,
                        consumed_block_size: consumed + fragmentainer.block_size,
                        forced_break: BreakBetween::Auto,
                        page_name: None,
                    }),
                ));
            }
            return Some((remaining, None));
        }
    };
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
