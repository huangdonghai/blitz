//! Fragment-tree fragmentation (v2).
//!
//! The v1 model in [`super::fragmentation`] lays the document out once as a continuous flow and
//! cuts it afterwards. This module is the receiving half of the LayoutNG-style model: layout
//! algorithms receive a [`taffy::Fragmentainer`] and a [`taffy::BreakToken`], stop when the
//! fragmentainer is full, and report a fragment for each piece of each box. The pieces form a
//! [`FragmentTree`], which paint, selection and hit testing walk instead of translating one
//! continuous tree per page.
//!
//! Only the data model lives here for now. The layout driver and the algorithm changes that
//! produce fragments are introduced behind the `fragmentation_v2` document flag, so the existing
//! path stays byte-for-byte identical while the new one is built.

// The scaffolding is compiled but not called until the v2 driver is wired up; its unit tests and
// the probe use it. Remove this allowance when the page path starts producing a fragment tree.
#![allow(dead_code)]

use std::collections::{HashMap, HashSet};

use taffy::{
    AvailableSpace, BreakBetween, BreakToken, BreakTokenKind, Display, Fragmentainer, FragmentainerKind, Point,
    Rect, Size,
};

use crate::layout::LayoutPassState;
use super::fragmentation::FlowAxis;
use crate::{BaseDocument, NodeId, dom_node_id, taffy_node_id};

/// The block-axis depth of one page of the document's paper, excluding page margins.
fn page_block_depth(doc: &BaseDocument) -> f32 {
    let vertical = doc.nodes[doc.root_element().id]
        .writing_mode()
        .is_vertical();
    doc.page_box_size()
        .zip(doc.page_box_margin())
        .map(|(paper, margin)| {
            if vertical {
                paper.width - margin.left - margin.right
            } else {
                paper.height - margin.top - margin.bottom
            }
        })
        .unwrap_or(f32::INFINITY)
}

/// What a fragment is, when the plain geometry does not say enough.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FragmentFlags {
    /// The box's first fragment in the sequence.
    pub is_first: bool,
    /// The box's last fragment: its content ended in this fragmentainer.
    pub is_last: bool,
    /// A forced break placed this fragment at the start of its fragmentainer.
    pub forced_break_before: bool,
    /// The box cannot be split; it was carried into this fragmentainer whole.
    pub monolithic: bool,
    /// `box-decoration-break: clone`: the fragment pays its own border and padding.
    pub clones_decoration: bool,
    /// The box paints outside its border box (shadows, outlines, glyph overhang), so paint must
    /// not clip it at the fragment's content edge.
    pub has_ink_overflow: bool,
    /// A page fragment inserted to satisfy `break-before/after: left|right`; it has no content.
    pub is_blank: bool,
    /// This fragment paints only its lines and children. The box itself is painted by another
    /// fragment of the same node: a multi-column container draws its background once, while each
    /// column's slice of its text is a placement of its own.
    pub content_only: bool,
}

/// The lines of an inline formatting context that one fragment holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineRange {
    /// First line in the full text layout.
    pub start: u32,
    /// One past the last line in the full text layout.
    pub end: u32,
}

/// One fragment of one box, in its fragmentainer's coordinates.
#[derive(Clone, Debug, PartialEq)]
pub struct Fragment {
    /// The box that produced this fragment.
    pub node: NodeId,
    /// Index of the fragmentainer this fragment was placed in.
    pub fragmentainer: u32,
    /// The fragment's border-box origin, relative to its fragmentainer.
    pub offset: Point<f32>,
    /// The fragment's border-box size.
    pub size: Size<f32>,
    /// What the fragment is.
    pub flags: FragmentFlags,
    /// For an inline root, the lines of its text layout this fragment holds. `None` for a box
    /// whose content is boxes rather than lines.
    pub lines: Option<LineRange>,
    /// The CSS page name the page's content is printed under, as a hash. Set on the page's root
    /// fragment; `None` for an unnamed page.
    pub page_name: Option<u64>,
    /// Where the next fragmentainer resumes this box, when its content did not end here.
    pub break_token: Option<BreakToken>,
    /// The page-local rectangle this fragment's subtree paints inside, in CSS pixels. `None`
    /// means the whole page area. A multi-column container gives each column (or spanning run)
    /// its own placement, clipped to the band it was placed in; hit testing prunes a fragment
    /// whose clip does not hold the point, so a box drawn into two columns is only found where
    /// the reader can see it.
    pub clip: Option<Rect<f32>>,
    /// Column rules this fragment paints, page-local, in CSS pixels. Only a multi-column
    /// container's fragment carries them; the rules span the columns of the row this fragment
    /// holds, including columns the content did not reach.
    pub column_rules: Vec<Rect<f32>>,
    /// Fragments of this box's children, in paint order.
    pub children: Vec<Fragment>,
    /// Margin-note anchors this fragment's lines carry, in document order. The page driver
    /// collects them so notes can be placed against the fragment they were anchored in.
    pub margin_anchors: Vec<crate::node::MarginNoteAnchor>,
}

impl Fragment {
    /// A fragment of `node` with no children.
    pub fn new(node: NodeId, fragmentainer: u32, offset: Point<f32>, size: Size<f32>) -> Self {
        Self {
            node,
            fragmentainer,
            offset,
            size,
            flags: FragmentFlags::default(),
            lines: None,
            page_name: None,
            break_token: None,
            clip: None,
            column_rules: Vec::new(),
            children: Vec::new(),
            margin_anchors: Vec::new(),
        }
    }

    /// Whether this fragment is the box's first one.
    pub fn is_first(&self) -> bool {
        self.flags.is_first
    }

    /// Whether the box's content ends in this fragment.
    pub fn is_last(&self) -> bool {
        self.flags.is_last
    }
}

/// Every fragment a paginated layout produced, indexed by fragmentainer.
///
/// A fragmentainer is a page (or a column, for a nested multi-column context). The tree keeps the
/// page-level fragments in order; a box that spans pages appears once per page it reaches.
#[derive(Clone, Debug, Default)]
pub struct FragmentTree {
    /// The top-level fragments of each fragmentainer, in fragmentainer order.
    pages: Vec<Fragment>,
}

impl FragmentTree {
    /// An empty tree.
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of fragmentainers the flow was cut into.
    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    /// The top-level fragment of fragmentainer `index`, if it exists.
    pub fn page(&self, index: usize) -> Option<&Fragment> {
        self.pages.get(index)
    }

    /// The top-level fragment of fragmentainer `index`, if it exists.
    pub fn page_mut(&mut self, index: usize) -> Option<&mut Fragment> {
        self.pages.get_mut(index)
    }

    /// Append one fragmentainer's top-level fragment.
    ///
    /// The driver appends in fragmentainer order. The fragment's `fragmentainer` field must equal
    /// the position it is appended at; this is checked in debug builds.
    pub fn push_page(&mut self, fragment: Fragment) {
        debug_assert_eq!(
            fragment.fragmentainer,
            self.pages.len() as u32,
            "a fragment tree receives its pages in order"
        );
        self.pages.push(fragment);
    }

    /// Iterate over the pages in order.
    pub fn pages(&self) -> impl Iterator<Item = &Fragment> {
        self.pages.iter()
    }

    /// The fragments that belong to `node` on `page`, in paint order.
    pub fn fragments_of<'a>(
        &'a self,
        page: usize,
        node: NodeId,
    ) -> impl Iterator<Item = &'a Fragment> + 'a {
        self.pages.get(page).into_iter().flat_map(move |page| {
            page.children
                .iter()
                .filter(move |fragment| fragment.node == node)
        })
    }

    /// The line ranges of every inline-root fragment on `page`, in paint order.
    pub fn text_fragments(&self, page: usize) -> Vec<(NodeId, u32, u32)> {
        fn collect(fragment: &Fragment, out: &mut Vec<(NodeId, u32, u32)>) {
            if let Some(lines) = fragment.lines {
                out.push((fragment.node, lines.start, lines.end));
            }
            for child in &fragment.children {
                collect(child, out);
            }
        }

        let mut out = Vec::new();
        if let Some(page) = self.pages.get(page) {
            collect(page, &mut out);
        }
        out
    }
}

impl BaseDocument {
    /// The line ranges of every inline-root fragment on every page.
    ///
    /// Used by the probes and by callers that need to know which text each page holds before the
    /// fragment-tree painter lands.
    pub fn page_text_fragments(&self) -> Vec<Vec<(crate::NodeId, u32, u32)>> {
        let Some(tree) = &self.fragment_tree else {
            return Vec::new();
        };
        (0..tree.page_count())
            .map(|page| tree.text_fragments(page))
            .collect()
    }
}

/// The sequence of fragmentainers a fragmented layout is filling.
///
/// A page driver creates one with the page kind and depth. A multi-column container creates a
/// nested one with the column kind; the outer sequence pauses until the nested one is exhausted.
#[derive(Clone, Debug)]
pub struct FragmentationContext {
    /// The fragmentainers this context will hand out, in order.
    fragmentainers: Vec<Fragmentainer>,
    /// The next fragmentainer to hand out.
    next: usize,
    /// The fragments produced so far.
    tree: FragmentTree,
}

impl FragmentationContext {
    /// A context that will fill `count` fragmentainers of `block_size` each.
    pub fn new(kind: FragmentainerKind, block_size: f32, count: usize) -> Self {
        let fragmentainers = (0..count)
            .map(|index| Fragmentainer {
                index: index as u32,
                kind,
                block_offset: index as f32 * block_size,
                block_size,
                full_block_size: block_size,
                is_first: index == 0,
                is_last: index + 1 == count,
            })
            .collect();
        Self {
            fragmentainers,
            next: 0,
            tree: FragmentTree::new(),
        }
    }

    /// The fragmentainer the driver should lay out into next.
    pub fn current(&self) -> Option<Fragmentainer> {
        self.fragmentainers.get(self.next).copied()
    }

    /// Mark the current fragmentainer as filled and move to the next.
    pub fn advance(&mut self) {
        if self.next < self.fragmentainers.len() {
            self.next += 1;
        }
    }

    /// How many fragmentainers have been handed out.
    pub fn used(&self) -> usize {
        self.next
    }

    /// The fragments produced so far.
    pub fn tree(&self) -> &FragmentTree {
        &self.tree
    }

    /// Take the fragments produced so far.
    pub fn into_tree(self) -> FragmentTree {
        self.tree
    }

    /// Record a fragmentainer's top-level fragment.
    pub fn push_page(&mut self, fragment: Fragment) {
        self.tree.push_page(fragment);
    }
}

/// Build one box's fragment from the layouts this pass just committed.
///
/// The layout tree holds one layout per node, so this runs immediately after each
/// fragmentainer's layout pass, before the next one overwrites it. A break token owned by this
/// box says which child starts the next page; a token owned by a descendant says which child
/// continues and is passed down. Children after the resume point belong to a later page.
fn build_fragment(
    doc: &BaseDocument,
    node_id: crate::NodeId,
    fragmentainer: u32,
    offset: Point<f32>,
    layout: &taffy::Layout,
    incoming_token: Option<BreakToken>,
    token: Option<BreakToken>,
    line_starts: &HashMap<crate::NodeId, u32>,
) -> Fragment {
    build_fragment_in(
        doc,
        node_id,
        fragmentainer,
        offset,
        layout,
        incoming_token,
        token,
        line_starts,
        None,
        false,
    )
}

/// [`build_fragment`], confined to the slice of the page a multi-column band holds.
///
/// The band gives the subtree a page-local block window `(start, end)`: an inline root keeps
/// only the lines whose block position falls inside it, and a box keeps only the children that
/// reach into it. The window travels down unchanged because every descendant's offset is
/// already absolute on the page, so one rectangle describes the whole subtree. A flow without a
/// window builds every descendant it has.
/// The layout children in the order Taffy's block item list counts them.
///
/// Taffy enumerates a container's children after filtering out `display: none` boxes, so a
/// `BreakToken`'s `child_index` counts only those laid-out children. The fragment builder
/// must use the same list when it maps a token back to the children it covers; indexing the
/// unfiltered list shifts every cut after a hidden child, attaching later pages' boxes to
/// this page and leaving the pages they came from empty.
fn token_indexed_children(doc: &BaseDocument, node_id: crate::NodeId) -> Option<Vec<NodeId>> {
    let children = doc.nodes[node_id].layout_children.borrow();
    children.as_ref().map(|children| {
        children
            .iter()
            .copied()
            .filter(|&child_id| doc.nodes[child_id].taffy_display() != Display::None)
            .collect()
    })
}

#[allow(clippy::too_many_arguments)]
fn build_fragment_in(
    doc: &BaseDocument,
    node_id: crate::NodeId,
    fragmentainer: u32,
    mut offset: Point<f32>,
    layout: &taffy::Layout,
    incoming_token: Option<BreakToken>,
    token: Option<BreakToken>,
    line_starts: &HashMap<crate::NodeId, u32>,
    window: Option<(f32, f32)>,
    physical: bool,
) -> Fragment {
    let node = &doc.nodes[node_id];
    // A vertical flow's fragment tree is read in physical page coordinates: the band plan is
    // physical while Taffy's unrounded layouts are logical (the block axis is `y`), so a
    // vertical subtree uses the physicalised `final_layout` instead. Horizontal flows keep the
    // unrounded layouts, where the two spaces agree.
    let layout_of = |id: crate::NodeId| -> taffy::Layout {
        if physical {
            *doc.nodes[id].final_layout()
        } else {
            *doc.nodes[id].unrounded_layout()
        }
    };
    // A multi-column container fragments its flow into real fragmentainers: each column was
    // laid out on its own, and its placement is already built and saved. The box itself is
    // painted once, with the saved columns placed and clipped like pages.
    if node.is_multicol_box() {
        if let Some(columns) = node.column_layout.borrow().as_deref() {
            return build_stored_multicol_fragment(
                doc,
                node_id,
                fragmentainer,
                offset,
                layout,
                incoming_token,
                token,
                columns,
            );
        }
        // A container whose columns are not laid out one fragmentainer at a time — screen,
        // vertical writing modes, spanning content — is still cut from one continuous flow.
        if node.break_plan.is_some() {
            return build_multicol_fragment(
                doc,
                node_id,
                fragmentainer,
                offset,
                layout,
                incoming_token,
                token,
                line_starts,
                physical,
            );
        }
    }
    // Whether this page continues a fragment the previous page started. A box that merely
    // produces a token for the next page is still first on this one.
    let continued = incoming_token
        .is_some_and(|token| is_dom_ancestor(doc, node_id, dom_node_id(token.node)));
    let mut fragment = Fragment {
        node: node_id,
        fragmentainer,
        offset,
        size: layout.size,
        flags: FragmentFlags::default(),
        lines: None,
        page_name: None,
        break_token: token.filter(|token| token.node == taffy_node_id(node_id)),
        clip: None,
        column_rules: Vec::new(),
        children: Vec::new(),
        margin_anchors: Vec::new(),
    };
    // Whether a page-local block range reaches the band window. A box outside it belongs to
    // another column (or another page row) and is not built here.
    let reaches = |top: f32, bottom: f32| match window {
        Some((start, end)) => bottom > start + 0.5 && top < end - 0.5,
        None => true,
    };

    // An inline root holds lines, not boxes. Its full text layout is on the node; the fragment
    // records which lines of that layout belong to this page.
    if node.flags.is_inline_root() {
        // The box's own origin, before a band window shifts the fragment to its first line.
        let box_offset = offset;
        if let Some(text) = node
            .element_data()
            .and_then(|element| element.inline_layout_data.as_ref())
        {
            let line_count = text.layout.len() as u32;
            let mut start = line_starts.get(&node_id).copied().unwrap_or(0);
            let mut end = match token {
                Some(token)
                    if token.kind == BreakTokenKind::Inline
                        && token.node == taffy_node_id(node_id) =>
                {
                    token.line_index
                }
                _ => line_count,
            };
            // A band keeps only the lines whose page-local block top falls inside its window:
            // the same rule the container's own inline root follows, applied to a paragraph the
            // band reaches through a wrapper. The fragment then starts at its first kept line,
            // which is how the painter draws a windowed line range.
            if let Some((window_start, window_end)) = window {
                let scale = text.layout.scale();
                let base = offset.y + layout.border.top + layout.padding.top;
                let mut kept: Option<(u32, u32)> = None;
                let mut first_line = 0.0;
                for (index, block_start) in text.line_block_starts().into_iter().enumerate() {
                    let top = base + block_start / scale;
                    if top >= window_start - 0.5 && top < window_end - 0.5 {
                        match kept.as_mut() {
                            Some(kept) => kept.1 = index as u32 + 1,
                            None => {
                                first_line = block_start / scale;
                                kept = Some((index as u32, index as u32 + 1));
                            }
                        }
                    }
                }
                let Some((first, last)) = kept else {
                    // No line of this root reaches the band: the placement holds no text, and
                    // none of its atomic children can be on the page either.
                    fragment.lines = None;
                    return fragment;
                };
                start = first;
                end = last;
                offset.y += first_line;
                fragment.offset.y += first_line;
            }
            fragment.lines = Some(LineRange { start, end });
            fragment.flags.is_first = start == 0;
            fragment.flags.is_last = end >= line_count;
            fragment.margin_anchors = text.margin_anchors.clone();
        }
        // Atomic inline boxes on the page (an inline-block, an inline-table) are real box
        // fragments too: build them under the inline root so paint and hit testing see them
        // where the line placed them.
        let children = node.layout_children.borrow();
        if let Some(children) = children.as_ref() {
            let page_area_height = doc
                .page_box_size()
                .zip(doc.page_box_margin())
                .map(|(paper, margin)| paper.height - margin.top - margin.bottom)
                .unwrap_or(f32::INFINITY);
            for &child_id in children.iter() {
                let child = &doc.nodes[child_id];
                if child.taffy_display() == Display::None || child.is_out_of_flow() {
                    continue;
                }
                let child_layout = layout_of(child_id);
                // An atomic box with no inline size can still paint: an inline-grid sized by an
                // auto column from a stretched grandchild reports width 0 while its content
                // overflows the line. Only a box with no extent at all has nothing to draw.
                if child_layout.size.width <= 0.0 && child_layout.size.height <= 0.0 {
                    continue;
                }
                // A printed page's line painter draws an atomic box that fits the page itself;
                // only one that continues past the fragmentainer becomes a fragment of its own.
                // A screen page has no fragmentainer (its area is unbounded above), and there
                // the box's background, border and content are painted from its own fragment.
                if page_area_height.is_finite()
                    && child_layout.size.height <= page_area_height + 0.5
                {
                    continue;
                }
                let child_offset = Point {
                    x: offset.x + child_layout.location.x,
                    y: offset.y + child_layout.location.y,
                };
                let child_fragment = build_fragment_in(
                    doc,
                    child_id,
                    fragmentainer,
                    child_offset,
                    &child_layout,
                    None,
                    None,
                    line_starts,
                    None,
                    physical,
                );
                fragment.children.push(child_fragment);
            }
        }
        // A positioned inline root (an inline-block, say) can be the containing block of its
        // own absolute descendants; they are part of its paint subtree like any box's. A
        // printed page keeps its established output for now: the box may be split across
        // pages, and a hoisted box must not be painted on each of its fragments.
        if doc.page_box_size().is_none() {
            attach_hoisted_out_of_flow(
                doc,
                node_id,
                &mut fragment,
                box_offset,
                line_starts,
                physical,
            );
        }
        return fragment;
    }

    // A table's grid lays its cells out directly, not through the row wrappers' layouts, so the
    // fragment is built from the cell list. The rows this fragment holds are those between the
    // incoming and outgoing table tokens; the next fragment starts at `consumed_block_size`.
    if node.flags.is_table_root() {
        if let Some(crate::node::SpecialElementData::TableRoot(table)) =
            node.element_data().map(|element| &element.special_data)
        {
            let table_taffy = taffy_node_id(node_id);
            let plan = super::table::TablePaginationPlan::for_table(table);
            let static_plan = plan.as_deref().and_then(|plan| plan.static_plan.as_ref());
            let (start_row, token_shift, incoming_table_token) = match incoming_token {
                Some(token)
                    if token.kind == BreakTokenKind::Table && token.node == table_taffy =>
                {
                    (token.child_index as usize, token.consumed_block_size, true)
                }
                _ => (0, 0.0, false),
            };
            // Page fragments place cells from the cached grid's logical layouts, so
            // continuation pages do not need to re-physicalise the whole table grid.
            let logical_table_geometry = doc.page_box_size().is_some() && window.is_none();
            // The table's rows stack along the flow's block axis: physical y for a horizontal
            // writing mode and physical x for a vertical one. The tokens carry the logical
            // offset; the fragment tree's cells are physical, so the shift comes from the first
            // cell of the resumed row.
            let vertical = doc.nodes[node_id].writing_mode().is_vertical();
            let vertical_rl = vertical && doc.nodes[node_id].writing_mode().is_vertical_rl();
            let block_of = |layout: &taffy::Layout| {
                if vertical { layout.location.x } else { layout.location.y }
            };
            let block_size_of = |layout: &taffy::Layout| {
                if vertical { layout.size.width } else { layout.size.height }
            };
            let mut row_blocks = Vec::new();
            let mut fallback_row_tops = Vec::new();
            let mut fallback_row_bottoms = Vec::new();
            if static_plan.is_none() || !logical_table_geometry {
                let row_count = table.rows.len();
                if static_plan.is_none() {
                    fallback_row_tops = vec![f32::INFINITY; row_count];
                    fallback_row_bottoms = vec![f32::NEG_INFINITY; row_count];
                }
                if !logical_table_geometry {
                    row_blocks = vec![f32::INFINITY; row_count];
                }
                for cell in &table.cells {
                    let row = cell.row as usize;
                    if !logical_table_geometry && row < row_blocks.len() {
                        let layout = layout_of(cell.node_id);
                        row_blocks[row] = row_blocks[row].min(block_of(&layout));
                    }
                    if static_plan.is_none() && row < fallback_row_tops.len() {
                        let layout = doc.nodes[cell.node_id].unrounded_layout();
                        fallback_row_tops[row] =
                            fallback_row_tops[row].min(layout.location.y);
                        fallback_row_bottoms[row] = fallback_row_bottoms[row]
                            .max(layout.location.y + layout.size.height);
                    }
                }
            }
            let logical_row_tops: &[f32] = match static_plan {
                Some(plan) => &plan.row_tops,
                None => &fallback_row_tops,
            };
            let logical_row_bottoms: &[f32] = match static_plan {
                Some(plan) => &plan.row_cell_bottoms,
                None => &fallback_row_bottoms,
            };
            let outgoing_split = token.and_then(|token| {
                if token.kind == BreakTokenKind::Table && token.node == table_taffy {
                    let row = token.child_index as usize;
                    if row < logical_row_tops.len()
                        && logical_row_tops[row].is_finite()
                        && token.consumed_block_size > logical_row_tops[row] + 0.5
                    {
                        Some((
                            row,
                            token
                                .consumed_block_size
                                .min(logical_row_bottoms[row]),
                        ))
                    } else {
                        None
                    }
                } else {
                    None
                }
            });
            let end_row = match token {
                Some(token)
                    if token.kind == BreakTokenKind::Table && token.node == table_taffy =>
                {
                    let row = token.child_index as usize;
                    // A token whose consumed size is past the resumed row's top cut inside
                    // that row: this fragment holds the row too, and the next one resumes it.
                    if row < logical_row_tops.len()
                        && logical_row_tops[row].is_finite()
                        && token.consumed_block_size > logical_row_tops[row] + 0.5
                    {
                        row + 1
                    } else {
                        row
                    }
                }
                // No token: every cell belongs to this fragment. `table.rows` can be empty for
                // a table built from display: table-cell boxes (a table-cell span in a
                // display: table div), whose cells still have row indices.
                _ => usize::MAX,
            };
            let incoming_split_row = if incoming_table_token
                && start_row < logical_row_tops.len()
                && logical_row_tops[start_row].is_finite()
                && token_shift > logical_row_tops[start_row] + 0.5
            {
                Some(start_row)
            } else {
                None
            };
            let slice_start = if incoming_table_token { token_shift } else { 0.0 };
            let slice_end = outgoing_split.map_or(f32::INFINITY, |(_, cut)| cut);
            let shift = if !vertical && incoming_table_token {
                // A cut inside a row carries the exact flow position the fragment resumes at.
                token_shift
            } else if start_row == 0 {
                0.0
            } else if start_row < row_blocks.len() && row_blocks[start_row].is_finite() {
                row_blocks[start_row]
            } else {
                token_shift
            };
            fragment.flags.is_first = !continued;
            fragment.flags.is_last = !token
                .is_some_and(|token| is_dom_ancestor(doc, node_id, dom_node_id(token.node)));
            // A continuation repeats the header rows at the top and every page repeats
            // the footer rows at the bottom when they avoid breaking inside and fit the
            // section-height budget; the body rows sit between them.
            let container_depth = window
                .map(|(start, end)| end - start)
                .unwrap_or_else(|| page_block_depth(doc));
            let footer_candidate = if doc.page_box_size().is_some() && window.is_none() {
                static_plan
                    .map_or_else(|| super::table::repeated_footer_start(table), |plan| plan.footer_start)
            } else {
                None
            };
            let header_cells: Vec<&super::table::TableCell> = match static_plan {
                Some(plan) => plan
                    .header_cells
                    .iter()
                    .filter_map(|&index| table.cells.get(index as usize))
                    .collect(),
                None => table
                    .cells
                    .iter()
                    .filter(|cell| table.repeat_header_rows.contains(&cell.row))
                    .collect(),
            };
            let header_present = start_row > 0 && !table.repeat_header_rows.is_empty();
            let mut header_height_raw = 0.0;
            let header_top = if header_present {
                let mut top = f32::INFINITY;
                let mut bottom = f32::NEG_INFINITY;
                for cell in &header_cells {
                    let layout = layout_of(cell.node_id);
                    top = top.min(block_of(&layout));
                    bottom = bottom.max(block_of(&layout) + block_size_of(&layout));
                }
                header_height_raw = (bottom - top).max(0.0);
                top
            } else {
                f32::INFINITY
            };
            let footer_height_raw = if footer_candidate.is_some() {
                static_plan.map_or_else(
                    || super::table::repeated_rows_height(doc, table, &table.repeat_footer_rows),
                    |plan| plan.footer_raw,
                )
            } else {
                0.0
            };
            let (header_fits, footer_fits) = super::table::repeated_sections_fit(
                header_height_raw,
                footer_height_raw,
                container_depth,
            );
            let header = (header_present && header_fits && header_top.is_finite())
                .then_some((header_top, header_height_raw));
            let header_advance = if header.is_some() {
                let last_header = table
                    .repeat_header_rows
                    .iter()
                    .copied()
                    .max()
                    .unwrap_or(0) as usize;
                if last_header + 1 < logical_row_tops.len()
                    && logical_row_tops[last_header + 1].is_finite()
                {
                    logical_row_tops[last_header + 1].max(header_height_raw)
                } else {
                    header_height_raw
                }
            } else {
                0.0
            };
            let header_height = header_advance;
            let footer_repeats = footer_candidate.is_some() && footer_fits;
            let footer_height = if footer_repeats { footer_height_raw } else { 0.0 };
            let footer_start = if footer_repeats { footer_candidate } else { None };
            let table_block_size = if vertical {
                fragment.size.width
            } else {
                fragment.size.height
            };
            if header.is_some() {
                for cell in header_cells {
                    if logical_table_geometry {
                        let layout = doc.nodes[cell.node_id].unrounded_layout();
                        if layout.size.width <= 0.0 && layout.size.height <= 0.0 {
                            continue;
                        }
                        if let Some(child_fragment) = build_sliced_table_subtree(
                            doc,
                            cell.node_id,
                            fragmentainer,
                            offset,
                            table_block_size,
                            vertical,
                            vertical_rl,
                            0.0,
                            f32::NEG_INFINITY,
                            f32::INFINITY,
                            layout.location.y,
                            layout.location.x,
                        ) {
                            fragment.children.push(child_fragment);
                        }
                        continue;
                    }
                    let child_layout = layout_of(cell.node_id);
                    if child_layout.size.width <= 0.0 && child_layout.size.height <= 0.0 {
                        continue;
                    }
                    // The repeated header keeps the table's block-start inset before it,
                    // matching the first fragment's cell geometry in both axes.
                    let child_offset = Point {
                        x: offset.x + child_layout.location.x,
                        y: offset.y + child_layout.location.y,
                    };
                    let block = if vertical { child_offset.x } else { child_offset.y };
                    if !reaches(block, block + block_size_of(&child_layout)) {
                        continue;
                    }
                    let child_fragment = build_fragment_in(
                        doc,
                        cell.node_id,
                        fragmentainer,
                        child_offset,
                        &child_layout,
                        None,
                        None,
                        line_starts,
                        window,
                        physical,
                    );
                    fragment.children.push(child_fragment);
                }
            }

            let body_end_row = footer_start.map_or(end_row, |footer_start| {
                end_row.min(footer_start)
            });
            let mut body_page_cells: Vec<&super::table::TableCell> = Vec::new();
            if let Some(plan) = static_plan {
                let row_count = table.rows.len();
                let row_start = start_row.min(row_count);
                let row_end = body_end_row.min(row_count);
                if plan.cells_row_ordered {
                    for row in row_start..row_end {
                        for &index in &plan.cells_by_row[row] {
                            if let Some(cell) = table.cells.get(index as usize) {
                                body_page_cells.push(cell);
                            }
                        }
                    }
                } else {
                    let mut indices = Vec::new();
                    for row in row_start..row_end {
                        indices.extend_from_slice(&plan.cells_by_row[row]);
                    }
                    indices.sort_unstable();
                    for index in indices {
                        if let Some(cell) = table.cells.get(index as usize) {
                            body_page_cells.push(cell);
                        }
                    }
                }
            } else {
                for cell in &table.cells {
                    let row = cell.row as usize;
                    if row >= start_row && row < body_end_row {
                        body_page_cells.push(cell);
                    }
                }
            }
            for cell in body_page_cells {
                let row = cell.row as usize;
                let split_row = incoming_split_row == Some(row)
                    || outgoing_split.is_some_and(|(split, _)| split == row);
                if logical_table_geometry || split_row {
                    let layout = doc.nodes[cell.node_id].unrounded_layout();
                    if layout.size.width <= 0.0 && layout.size.height <= 0.0 {
                        continue;
                    }
                    if let Some(child_fragment) = build_sliced_table_subtree(
                        doc,
                        cell.node_id,
                        fragmentainer,
                        offset,
                        table_block_size,
                        vertical,
                        vertical_rl,
                        header_height - slice_start,
                        slice_start,
                        slice_end,
                        layout.location.y,
                        layout.location.x,
                    ) {
                        fragment.children.push(child_fragment);
                    }
                    continue;
                }
                let child_layout = layout_of(cell.node_id);
                if child_layout.size.width <= 0.0 && child_layout.size.height <= 0.0 {
                    continue;
                }
                let child_offset = if vertical_rl {
                    // A resumed row's physical x was mirrored from its global block offset
                    // against the page slice's width, so add the consumed flow offset back
                    // to place it in this page's coordinates (right-aligned, like painting).
                    let consumed = if incoming_table_token { token_shift } else { 0.0 };
                    Point {
                        x: offset.x + child_layout.location.x + consumed - header_height,
                        y: offset.y + child_layout.location.y,
                    }
                } else if vertical {
                    Point {
                        x: offset.x + child_layout.location.x - shift + header_height,
                        y: offset.y + child_layout.location.y,
                    }
                } else {
                    Point {
                        x: offset.x + child_layout.location.x,
                        y: offset.y + child_layout.location.y - shift + header_height,
                    }
                };
                let block = if vertical { child_offset.x } else { child_offset.y };
                if !reaches(block, block + block_size_of(&child_layout)) {
                    continue;
                }
                let child_fragment = build_fragment_in(
                    doc,
                    cell.node_id,
                    fragmentainer,
                    child_offset,
                    &child_layout,
                    None,
                    None,
                    line_starts,
                    window,
                    physical,
                );
                fragment.children.push(child_fragment);
            }
            if let Some(footer_start) = footer_start {
                let footer_cells: Vec<&super::table::TableCell> = match static_plan {
                    Some(plan) if plan.footer_start == Some(footer_start) => plan
                        .footer_cells
                        .iter()
                        .filter_map(|&index| table.cells.get(index as usize))
                        .collect(),
                    _ => table
                        .cells
                        .iter()
                        .filter(|cell| (cell.row as usize) >= footer_start)
                        .collect(),
                };
                let mut footer_top = f32::INFINITY;
                for cell in &footer_cells {
                    let layout = doc.nodes[cell.node_id].unrounded_layout();
                    footer_top = footer_top.min(layout.location.y);
                }
                if footer_top.is_finite() {
                    let table_block_size = if vertical {
                        fragment.size.width
                    } else {
                        fragment.size.height
                    };
                    for cell in footer_cells {
                        if logical_table_geometry {
                            let unrounded = doc.nodes[cell.node_id].unrounded_layout();
                            if unrounded.size.width <= 0.0 && unrounded.size.height <= 0.0 {
                                continue;
                            }
                            let display_offset = table_block_size - footer_height - footer_top;
                            if let Some(child_fragment) = build_sliced_table_subtree(
                                doc,
                                cell.node_id,
                                fragmentainer,
                                offset,
                                table_block_size,
                                vertical,
                                vertical_rl,
                                display_offset,
                                f32::NEG_INFINITY,
                                f32::INFINITY,
                                unrounded.location.y,
                                unrounded.location.x,
                            ) {
                                fragment.children.push(child_fragment);
                            }
                            continue;
                        }
                        let child_layout = layout_of(cell.node_id);
                        if child_layout.size.width <= 0.0 && child_layout.size.height <= 0.0 {
                            continue;
                        }
                        let unrounded = doc.nodes[cell.node_id].unrounded_layout();
                        let rel = unrounded.location.y - footer_top;
                        let block_size = unrounded.size.height;
                        let child_offset = if vertical {
                            let x = if vertical_rl {
                                offset.x + footer_height - rel - block_size
                            } else {
                                offset.x + table_block_size - footer_height + rel
                            };
                            Point {
                                x,
                                y: offset.y + child_layout.location.y,
                            }
                        } else {
                            Point {
                                x: offset.x + child_layout.location.x,
                                y: offset.y + table_block_size - footer_height + rel,
                            }
                        };
                        let block = if vertical { child_offset.x } else { child_offset.y };
                        if !reaches(block, block + block_size_of(&child_layout)) {
                            continue;
                        }
                        let child_fragment = build_fragment_in(
                            doc,
                            cell.node_id,
                            fragmentainer,
                            child_offset,
                            &child_layout,
                            None,
                            None,
                            line_starts,
                            window,
                            physical,
                        );
                        fragment.children.push(child_fragment);
                    }
                }
            }
            if doc.page_box_size().is_none() {
                attach_hoisted_out_of_flow(doc, node_id, &mut fragment, offset, line_starts, physical);
            }
            return fragment;
        }
    }

    // A sliced flex container holds the flex lines (or, for a column, the items) between its
    // incoming and outgoing flex tokens, shifted so the continuation's first band sits at the
    // top of the page.
    if node.taffy_display() == Display::Flex {
        let flex_taffy = taffy_node_id(node_id);
        let flex_token = |token: BreakToken| {
            token.kind == BreakTokenKind::Flex && token.node == flex_taffy
        };
        if incoming_token.is_some_and(flex_token) || token.is_some_and(flex_token) {
            // The flex algorithm lays its items out in the container's axes, where `y` is the
            // block axis in every writing mode — physicalise mirrors those coordinates only
            // when the tree is read for painting. The token's cut is the same block offset,
            // so the window is measured along `y` in the logical layouts; a vertical physical
            // fragment then mirrors each item's physical position and shift along x.
            let vertical_physical = physical && node.writing_mode().is_vertical();
            let reversed = node.writing_mode().is_vertical_rl();
            let draw_layout = if vertical_physical {
                *node.unrounded_layout()
            } else {
                layout_of(node_id)
            };
            let block_start_inset = draw_layout.border.top + draw_layout.padding.top;
            let start = match incoming_token.filter(|token| flex_token(*token)) {
                Some(token) => token.consumed_block_size,
                None => 0.0,
            };
            // The container's layout size is this fragment's, not the full flow's; the
            // children still carry their continuous positions, so their furthest edge is the
            // flow's content end.
            let mut max_extent: f32 = 0.0;
            let children = node.layout_children.borrow();
            if let Some(children) = children.as_ref() {
                for &child_id in children.iter() {
                    let child = &doc.nodes[child_id];
                    if child.taffy_display() == Display::None || child.is_out_of_flow() {
                        continue;
                    }
                    let child_layout = if vertical_physical {
                        *child.unrounded_layout()
                    } else {
                        layout_of(child_id)
                    };
                    let extent = child_layout.location.y + child_layout.size.height;
                    max_extent = max_extent.max(extent);
                }
            }
            let content_end = max_extent;
            let end = match token.filter(|token| flex_token(*token)) {
                Some(token) => token.consumed_block_size.min(content_end),
                None => content_end,
            };
            // The fragment's content starts at the cut unless the first fragment's own inset
            // comes later; the item window is measured from the cut itself.
            let content_start = start.max(block_start_inset);
            let paint_shift = content_start - block_start_inset;
            fragment.flags.is_first = !continued;
            fragment.flags.is_last = !token
                .is_some_and(|token| is_dom_ancestor(doc, node_id, dom_node_id(token.node)));

            if let Some(children) = children.as_ref() {
                for &child_id in children.iter() {
                    let child = &doc.nodes[child_id];
                    if child.taffy_display() == Display::None || child.is_out_of_flow() {
                        continue;
                    }
                    let slice_layout = if vertical_physical {
                        *child.unrounded_layout()
                    } else {
                        layout_of(child_id)
                    };
                    let block_size = slice_layout.size.height;
                    if block_size <= 0.0 {
                        continue;
                    }
                    let block_start = slice_layout.location.y;
                    if block_start + block_size <= content_start + 0.5
                        || block_start >= end - 0.5
                    {
                        continue;
                    }
                    let (child_layout, child_offset) = if vertical_physical {
                        let physical_child = *child.final_layout();
                        let shift = if reversed { paint_shift } else { -paint_shift };
                        (
                            physical_child,
                            Point {
                                x: offset.x + physical_child.location.x + shift,
                                y: offset.y + physical_child.location.y,
                            },
                        )
                    } else {
                        (
                            slice_layout,
                            Point {
                                x: offset.x + slice_layout.location.x,
                                y: offset.y + slice_layout.location.y - paint_shift,
                            },
                        )
                    };
                    let window = (content_start - block_start, end - block_start);
                    let child_fragment = build_fragment_windowed(
                        doc,
                        child_id,
                        fragmentainer,
                        child_offset,
                        &child_layout,
                        window,
                        line_starts,
                        physical,
                    );
                    fragment.children.push(child_fragment);
                }
            }
            if doc.page_box_size().is_none() {
                attach_hoisted_out_of_flow(doc, node_id, &mut fragment, offset, line_starts, physical);
            }
            return fragment;
        }
    }

    // A sliced grid container holds the item rows between its incoming and outgoing grid
    // tokens, shifted so the continuation's first row sits at the top of the page.
    if node.taffy_display() == Display::Grid {
        let grid_taffy = taffy_node_id(node_id);
        let grid_token = |token: BreakToken| {
            token.kind == BreakTokenKind::Grid && token.node == grid_taffy
        };
        if (incoming_token.is_some_and(grid_token) || token.is_some_and(grid_token))
            && let Some(rows) = crate::layout::grid::grid_row_bands(doc, node_id)
        {
            let (start_row, shift) = match incoming_token.filter(|token| grid_token(*token)) {
                Some(token) => (token.child_index as usize, token.consumed_block_size),
                None => (0, 0.0),
            };
            let end_row = match token.filter(|token| grid_token(*token)) {
                Some(token) => token.child_index as usize,
                None => usize::MAX,
            };
            fragment.flags.is_first = !continued;
            fragment.flags.is_last = !token
                .is_some_and(|token| is_dom_ancestor(doc, node_id, dom_node_id(token.node)));

            let vertical_physical = physical && node.writing_mode().is_vertical();
            let reversed = node.writing_mode().is_vertical_rl();
            let children = node.layout_children.borrow();
            if let Some(children) = children.as_ref() {
                for &child_id in children.iter() {
                    let child = &doc.nodes[child_id];
                    if child.taffy_display() == Display::None || child.is_out_of_flow() {
                        continue;
                    }
                    let slice_layout = if vertical_physical {
                        *child.unrounded_layout()
                    } else {
                        layout_of(child_id)
                    };
                    let top = slice_layout.location.y;
                    let bottom = top + slice_layout.size.height;
                    // An item spanning rows belongs to every page a track it covers lands on;
                    // the page clip shows its slice.
                    let in_page = rows.iter().enumerate().any(|(row, (row_top, row_bottom))| {
                        row >= start_row
                            && row < end_row
                            && top < *row_bottom - 0.5
                            && bottom > *row_top + 0.5
                    });
                    if !in_page {
                        continue;
                    }
                    let (child_layout, child_offset) = if vertical_physical {
                        let physical_child = *child.final_layout();
                        let block_shift = if reversed { shift } else { -shift };
                        (
                            physical_child,
                            Point {
                                x: offset.x + physical_child.location.x + block_shift,
                                y: offset.y + physical_child.location.y,
                            },
                        )
                    } else {
                        (
                            slice_layout,
                            Point {
                                x: offset.x + slice_layout.location.x,
                                y: offset.y + slice_layout.location.y - shift,
                            },
                        )
                    };
                    let block = offset.y + slice_layout.location.y - shift;
                    if !reaches(block, block + slice_layout.size.height) {
                        continue;
                    }
                    let child_fragment = build_fragment_in(
                        doc,
                        child_id,
                        fragmentainer,
                        child_offset,
                        &child_layout,
                        None,
                        None,
                        line_starts,
                        window,
                        physical,
                    );
                    fragment.children.push(child_fragment);
                }
            }
            if doc.page_box_size().is_none() {
                attach_hoisted_out_of_flow(doc, node_id, &mut fragment, offset, line_starts, physical);
            }
            return fragment;
        }
    }

    let Some(children) = token_indexed_children(doc, node_id) else {
        fragment.flags.is_first = true;
        fragment.flags.is_last = true;
        if doc.page_box_size().is_none() {
            attach_hoisted_out_of_flow(doc, node_id, &mut fragment, offset, line_starts, physical);
        }
        return fragment;
    };
    // Children before the incoming token's resume point were placed in an earlier
    // fragmentainer. Their layouts are still in the tree, but they do not belong to this page.
    let start_index = match incoming_token {
        Some(token) if token.node == taffy_node_id(node_id) => token.child_index as usize,
        Some(token) => children
            .iter()
            .position(|&child| is_dom_ancestor(doc, child, dom_node_id(token.node)))
            .unwrap_or(0),
        None => 0,
    };
    let mut child_token_index = None;
    let cut = match token {
        None => children.len(),
        Some(token) if token.node == taffy_node_id(node_id) => token.child_index as usize,
        Some(token) => {
            match children
                .iter()
                .position(|&child| is_dom_ancestor(doc, child, dom_node_id(token.node)))
            {
                Some(index) => {
                    child_token_index = Some(index);
                    index + 1
                }
                None => children.len(),
            }
        }
    };

    fragment.flags.is_first = !continued;
    fragment.flags.is_last = !token
        .is_some_and(|token| is_dom_ancestor(doc, node_id, dom_node_id(token.node)));

    for (index, &child_id) in children
        .iter()
        .enumerate()
        .skip(start_index)
        .take(cut.saturating_sub(start_index))
    {
        let child = &doc.nodes[child_id];
        if child.taffy_display() == Display::None || child.is_out_of_flow() {
            continue;
        }
        let child_layout = layout_of(child_id);
        let child_offset = Point {
            x: offset.x + child_layout.location.x,
            y: offset.y + child_layout.location.y,
        };
        // A child that lies wholly above or below the band belongs to another column; the band
        // placement's clip would hide it, and building it only multiplies the fragments (and
        // the line ranges selection sees).
        let reach = child_layout
            .size
            .height
            .max(child_layout.scrollable_overflow_rect.bottom);
        if !reaches(child_offset.y, child_offset.y + reach) {
            continue;
        }
        let child_token = if child_token_index == Some(index) {
            token
        } else {
            None
        };
        let child_fragment = build_fragment_in(
            doc,
            child_id,
            fragmentainer,
            child_offset,
            &child_layout,
            incoming_token,
            child_token,
            line_starts,
            window,
            physical,
        );
        fragment.children.push(child_fragment);
    }

    // A screen page paints in the v1 painter's order: a box's children are static content,
    // then floats, then positioned boxes (CSS 2.1 Appendix E step 8), and a `z-index: -1` box
    // paints before the content it stands behind. The fragment list is the paint order, so
    // paint and hit testing stack the page the way the reader sees it.
    let screen = doc.page_box_size().is_none();
    if screen {
        let flex_or_grid = matches!(node.taffy_display(), Display::Flex | Display::Grid);
        fragment
            .children
            .sort_by_key(|child| paint_order(doc, child.node, flex_or_grid));
    }

    attach_hoisted_out_of_flow(doc, node_id, &mut fragment, offset, line_starts, physical);

    fragment
}

/// Build one fragment of a table cell's subtree for a page slice along the table's
/// block axis. A grid lays the cells out once at the table's full size; when a row is
/// taller than a page, its slice clips both the cell box and the block-start/block-end
/// edges of its content, and the line ranges keep only the lines that fit this slice.
#[allow(clippy::too_many_arguments)]
fn build_sliced_table_subtree(
    doc: &BaseDocument,
    node_id: crate::NodeId,
    fragmentainer: u32,
    table_offset: Point<f32>,
    table_block_size: f32,
    vertical: bool,
    vertical_rl: bool,
    display_offset: f32,
    slice_start: f32,
    slice_end: f32,
    abs_block_top: f32,
    abs_inline: f32,
) -> Option<Fragment> {
    let node = &doc.nodes[node_id];
    let layout = *node.unrounded_layout();
    let node_top = abs_block_top;
    let node_bottom = node_top + layout.size.height;
    let vis_top = node_top.max(slice_start);
    let vis_bottom = node_bottom.min(slice_end);
    if vis_bottom <= vis_top + 0.05 {
        return None;
    }
    // `display_offset` maps table logical block coordinates to this fragment's
    // displayed flow: the repeated-header shift minus the slice start.
    let display_start = vis_top + display_offset;
    let display_end = vis_bottom + display_offset;
    let (offset, size) = if vertical {
        let block_x = if vertical_rl {
            table_block_size - display_end
        } else {
            display_start
        };
        (
            Point {
                x: table_offset.x + block_x,
                y: table_offset.y + abs_inline,
            },
            Size {
                width: vis_bottom - vis_top,
                height: layout.size.width,
            },
        )
    } else {
        (
            Point {
                x: table_offset.x + abs_inline,
                y: table_offset.y + display_start,
            },
            Size {
                width: layout.size.width,
                height: vis_bottom - vis_top,
            },
        )
    };
    let mut fragment = Fragment::new(node_id, fragmentainer, offset, size);
    fragment.flags.is_first = vis_top <= node_top + 0.5;
    fragment.flags.is_last = vis_bottom >= node_bottom - 0.5;

    let text = node
        .element_data()
        .and_then(|element| element.inline_layout_data.as_ref());
    if let Some(text) = text {
        let scale = text.layout.scale();
        let content_top = node_top + layout.border.top + layout.padding.top;
        let mut first_line = None;
        let mut end_line = 0usize;
        for (index, line) in text.layout.lines().enumerate() {
            let end_abs = content_top + line.metrics().block_max_coord / scale;
            if end_abs > slice_start + 0.5 && end_abs <= slice_end + 0.5 {
                if first_line.is_none() {
                    first_line = Some(index);
                }
                end_line = index + 1;
            }
        }
        if let Some(start_line) = first_line {
            fragment.lines = Some(LineRange {
                start: start_line as u32,
                end: end_line as u32,
            });
            fragment.margin_anchors = text.margin_anchors.clone();
        }
        // Inline boxes and notes inside the cell are painted with the line range.
        return Some(fragment);
    }

    if let Some(children) = node.layout_children.borrow().as_ref() {
        for &child_id in children.iter() {
            let child = &doc.nodes[child_id];
            if child.taffy_display() == Display::None || child.is_out_of_flow() {
                continue;
            }
            let child_layout = *child.unrounded_layout();
            if let Some(child_fragment) = build_sliced_table_subtree(
                doc,
                child_id,
                fragmentainer,
                table_offset,
                table_block_size,
                vertical,
                vertical_rl,
                display_offset,
                slice_start,
                slice_end,
                node_top + child_layout.location.y,
                abs_inline + child_layout.location.x,
            ) {
                fragment.children.push(child_fragment);
            }
        }
    }
    Some(fragment)
}

/// The paint sort key of one child, in the order the v1 painter uses (see
/// [`crate::layout::paint_tree::node_to_paint_order`]).
fn paint_order(doc: &BaseDocument, node_id: crate::NodeId, flex_or_grid: bool) -> (i32, i32) {
    doc.get_node(node_id)
        .map_or((0, 0), |node| {
            crate::layout::paint_tree::node_to_paint_order(node, flex_or_grid)
        })
}

/// Whether `node` establishes a stacking context for the fragment tree.
///
/// [`Node::is_stacking_context_root`] is the v1 painter's predicate; the screen fragment tree
/// also treats `perspective`, `contain`, `will-change`, `mix-blend-mode` and
/// `backdrop-filter` as context roots, which is what the references expect. The printed page
/// keeps its own predicate and paint order.
fn fragment_stacking_context_root(
    doc: &BaseDocument,
    node_id: crate::NodeId,
    flex_or_grid_item: bool,
) -> bool {
    let Some(node) = doc.get_node(node_id) else {
        return false;
    };
    if node.is_stacking_context_root(flex_or_grid_item) {
        return true;
    }
    let Some(style) = node.primary_styles() else {
        return false;
    };
    use style::values::computed::Perspective;
    use style::values::specified::box_::{Contain, WillChangeBits};
    let box_style = style.get_box();
    if !matches!(box_style.perspective, Perspective::None) {
        return true;
    }
    // Containment does not apply to internal table boxes other than a table cell, nor to
    // internal ruby boxes (CSS Containment 1 §2), so it cannot make them stacking contexts.
    let display = style.clone_display();
    let internal_table_box = display.outside() == style::values::specified::box_::DisplayOutside::InternalTable
        && display.inside() != style::values::specified::box_::DisplayInside::TableCell;
    let internal_ruby_box = node
        .element_data()
        .is_some_and(|element| matches!(&*element.name.local, "rb" | "rbc" | "rt" | "rtc"));
    if !internal_table_box
        && !internal_ruby_box
        && box_style.contain.intersects(Contain::LAYOUT | Contain::PAINT)
    {
        return true;
    }
    if box_style.will_change.bits.intersects(
        WillChangeBits::STACKING_CONTEXT_UNCONDITIONAL
            | WillChangeBits::TRANSFORM
            | WillChangeBits::PERSPECTIVE
            | WillChangeBits::CONTAIN
            | WillChangeBits::OPACITY
            | WillChangeBits::Z_INDEX
            | WillChangeBits::FIXPOS_CB_NON_SVG
            | WillChangeBits::BACKDROP_ROOT,
    ) {
        return true;
    }
    use style::computed_values::mix_blend_mode::T as MixBlendMode;
    let effects = style.get_effects();
    !effects.backdrop_filter.0.is_empty() || effects.mix_blend_mode != MixBlendMode::Normal
}

/// Arrange a screen page's fragments in the stacking order the v1 painter builds.
///
/// The fragment tree is built in layout order, but a stacking-context root with a z-index
/// paints in the nearest ancestor stacking context's layer, not beside its layout siblings.
/// Fragments are in document coordinates, so one can move to that ancestor's child list
/// without changing its geometry. A clipped placement (a multi-column band) and the page root
/// are context boundaries of their own: a box hoisted out of a band would escape the band's
/// clip.
fn arrange_page_stacking(doc: &BaseDocument, fragment: &mut Fragment) {
    let leftover = arrange_stacking(doc, fragment, false, true);
    debug_assert!(
        leftover.is_empty(),
        "the page root is a stacking context and receives every hoisted fragment"
    );
}

/// Sort one fragment's children into stacking layers, returning the ones that belong to an
/// ancestor stacking context.
fn arrange_stacking(
    doc: &BaseDocument,
    fragment: &mut Fragment,
    flex_or_grid_parent: bool,
    page_root: bool,
) -> Vec<Fragment> {
    let children = std::mem::take(&mut fragment.children);
    let flex_or_grid = matches!(
        doc.nodes[fragment.node].taffy_display(),
        Display::Flex | Display::Grid
    );
    let mut local = Vec::with_capacity(children.len());
    let mut from_below = Vec::new();
    for mut child in children {
        from_below.extend(arrange_stacking(doc, &mut child, flex_or_grid, false));
        local.push(child);
    }

    let boundary = page_root || fragment.flags.content_only || fragment.clip.is_some();
    let is_context =
        boundary || fragment_stacking_context_root(doc, fragment.node, flex_or_grid_parent);
    let mut below = Vec::new();
    let mut middle = Vec::new();
    let mut above = Vec::new();
    let mut bubble = Vec::new();
    for child in local {
        let z_index = doc.get_node(child.node).map_or(0, |node| node.z_index());
        let hoistable = !child.flags.content_only
            && child.clip.is_none()
            && z_index != 0
            && fragment_stacking_context_root(doc, child.node, flex_or_grid);
        if hoistable {
            if is_context {
                if z_index < 0 {
                    below.push((z_index, child));
                } else {
                    above.push((z_index, child));
                }
            } else {
                bubble.push(child);
            }
        } else {
            middle.push(child);
        }
    }

    if is_context {
        // A negative z-index box paints behind the context's content, a positive one above it.
        for child in from_below {
            let z_index = doc.get_node(child.node).map_or(0, |node| node.z_index());
            if z_index < 0 {
                below.push((z_index, child));
            } else {
                above.push((z_index, child));
            }
        }
        below.sort_by_key(|(z_index, _)| *z_index);
        above.sort_by_key(|(z_index, _)| *z_index);
        middle.sort_by_key(|child| paint_order(doc, child.node, flex_or_grid));
        let mut ordered = Vec::with_capacity(below.len() + middle.len() + above.len());
        ordered.extend(below.into_iter().map(|(_, fragment)| fragment));
        ordered.extend(middle);
        ordered.extend(above.into_iter().map(|(_, fragment)| fragment));
        fragment.children = ordered;
        Vec::new()
    } else {
        middle.sort_by_key(|child| paint_order(doc, child.node, flex_or_grid));
        fragment.children = middle;
        bubble.extend(from_below);
        bubble
    }
}

/// The layout one fragment is built from: the physicalised (final) one for a vertical subtree,
/// the unrounded one otherwise.
fn fragment_layout(doc: &BaseDocument, node_id: crate::NodeId, physical: bool) -> taffy::Layout {
    if physical {
        *doc.nodes[node_id].final_layout()
    } else {
        *doc.nodes[node_id].unrounded_layout()
    }
}

/// Attach the out-of-flow boxes whose containing block is `node_id`, in paint order.
///
/// They belong to every container kind — an inline root or an atomic inline box can be the
/// containing block of an absolute descendant — and the root's own are attached by the driver.
/// A screen page paints a negative z-index box behind the container's content and every other
/// out-of-flow box above it; the printed page keeps the layout order.
fn attach_hoisted_out_of_flow(
    doc: &BaseDocument,
    node_id: crate::NodeId,
    fragment: &mut Fragment,
    offset: Point<f32>,
    line_starts: &HashMap<crate::NodeId, u32>,
    physical: bool,
) {
    // The document's own root gets its out-of-flow boxes from the driver, against the page's
    // initial containing block.
    if doc
        .try_root_element()
        .is_some_and(|root| root.id == node_id)
    {
        return;
    }
    let screen = doc.page_box_size().is_none();
    let hoisted = doc.nodes[node_id].hoisted_children.borrow();
    if hoisted.is_empty() {
        return;
    }
    let mut below = Vec::new();
    let mut above = Vec::new();
    for &child_id in hoisted.iter() {
        let child_layout = fragment_layout(doc, child_id, physical);
        // An out-of-flow layout's `location` is relative to the containing block's border box:
        // its inset-resolution area already starts at the padding-box edge.
        let child_offset = Point {
            x: offset.x + child_layout.location.x,
            y: offset.y + child_layout.location.y,
        };
        let child_fragment = build_fragment_in(
            doc,
            child_id,
            fragment.fragmentainer,
            child_offset,
            &child_layout,
            None,
            None,
            line_starts,
            None,
            physical,
        );
        if screen {
            let z_index = doc.nodes[child_id].z_index();
            if z_index < 0 {
                below.push((z_index, child_fragment));
            } else {
                above.push((z_index, child_fragment));
            }
        } else {
            above.push((0, child_fragment));
        }
    }
    if screen {
        below.sort_by_key(|(z_index, _)| *z_index);
        above.sort_by_key(|(z_index, _)| *z_index);
        let mut merged: Vec<Fragment> = below.into_iter().map(|(_, fragment)| fragment).collect();
        merged.append(&mut fragment.children);
        merged.extend(above.into_iter().map(|(_, fragment)| fragment));
        fragment.children = merged;
    } else {
        fragment
            .children
            .extend(above.into_iter().map(|(_, fragment)| fragment));
    }
}

/// Build a multi-column container's fragment from its break plan.
///
/// The container's flow was laid out once, continuously, and the plan's bands say where each
/// column (or spanning run) slice of that flow sits. An inline root in the container gets one
/// placement per band holding only the lines that belong to it; the container's box is painted
/// once, by the fragment this function returns. Each placement is clipped to its band, so paint
/// and hit testing see a box only where its column shows it.
fn build_multicol_fragment(
    doc: &BaseDocument,
    node_id: crate::NodeId,
    fragmentainer: u32,
    offset: Point<f32>,
    layout: &taffy::Layout,
    incoming_token: Option<BreakToken>,
    token: Option<BreakToken>,
    line_starts: &HashMap<crate::NodeId, u32>,
    physical: bool,
) -> Fragment {
    build_multicol_fragment_at(
        doc,
        node_id,
        fragmentainer,
        offset,
        layout,
        None,
        incoming_token,
        token,
        line_starts,
        physical,
    )
}

/// [`build_multicol_fragment`], optionally for one explicit row of a nested container.
///
/// A nested container's rows lie in the parent's flow; the parent column that reaches the
/// container builds only the row that belongs to its band. Without an explicit row the whole
/// container is drawn at its flow position and the parent's clip selects what shows (the path
/// a container under a wrapper takes).
#[allow(clippy::too_many_arguments)]
fn build_multicol_fragment_at(
    doc: &BaseDocument,
    node_id: crate::NodeId,
    fragmentainer: u32,
    offset: Point<f32>,
    layout: &taffy::Layout,
    row_override: Option<u32>,
    incoming_token: Option<BreakToken>,
    token: Option<BreakToken>,
    line_starts: &HashMap<crate::NodeId, u32>,
    physical: bool,
) -> Fragment {
    let node = &doc.nodes[node_id];
    let plan = node
        .break_plan
        .as_deref()
        .expect("a multi-column fragment is built from its plan");
    let vertical = plan.axis == FlowAxis::X;
    // A vertical container's band plan is in physical page coordinates, while the unrounded
    // layouts are logical; read the physicalised geometry so the two agree. The caller's offset
    // is already physical when it built the container in a physical subtree.
    let physical_layout;
    let offset = if vertical && !physical {
        let (position, layout) = doc.physical_unrounded_geometry(node_id);
        physical_layout = layout;
        Point {
            x: position.x,
            y: position.y,
        }
    } else {
        physical_layout = *layout;
        offset
    };
    let layout = &physical_layout;
    // Every descendant of a vertical container is read in the same physical space.
    let child_physical = physical || vertical;
    // A paged container's plan cuts its flow into page rows; the page driver hands the row it
    // resumed at through the token, and the row's content belongs at the top of this page. A
    // container inside another column has rows stacked in the parent's flow instead: it draws
    // the row the parent column reaches, or every row where the flow put them when no band
    // handed one down.
    let nested = plan.nested_rows;
    let paged = plan.page_depth.is_some() && plan.page_rows > 0;
    let last_row = plan.page_rows.saturating_sub(1) as u32;
    let node_taffy = taffy_node_id(node_id);
    let column_token = |token: BreakToken| {
        token.kind == BreakTokenKind::Column && token.node == node_taffy
    };
    let only_row = nested && row_override.is_some();
    let row = if nested {
        row_override.map_or(0, |row| row.min(last_row))
    } else if paged {
        incoming_token
            .filter(|token| column_token(*token))
            .map_or(0, |token| token.child_index.min(last_row))
    } else {
        0
    };
    let stride = plan
        .page_stride
        .unwrap_or_else(|| plan.page_depth.unwrap_or(0.0));
    // A vertical container's block axis is physical x, so the page row this page holds is moved
    // back along x instead of y. The rows of a `vertical-rl` flow are laid right to left: row
    // zero sits at the grid's right edge and the rows after it step left, so the distance back to
    // the page's content edge is counted from the grid's left end. (The page-row origins in
    // [`super::multicol::LayoutPassState::flow_bands`] already start from `insets.bottom`.)
    let row_shift = if paged && !nested {
        let shift = if vertical && plan.reversed {
            (plan.page_rows as f32 - row as f32 - 1.0) * stride
        } else {
            row as f32 * stride
        };
        if vertical {
            Point { x: shift, y: 0.0 }
        } else {
            Point { x: 0.0, y: shift }
        }
    } else {
        Point::ZERO
    };
    // A nested row's box fragment covers that row of the container's border box: from the row's
    // top to the lowest content it holds. The box continues into the next parent column, so a
    // row whose content stops before the column does not paint its background to the column's
    // edge.
    let mut box_size = layout.size;
    let mut box_offset = offset;
    if only_row {
        let block_top = row as f32 * stride;
        let row_top = layout.border.top + layout.padding.top + block_top;
        let deepest = plan
            .bands
            .iter()
            .filter(|band| band.row == row)
            .map(|band| band.origin.y + (band.content_end - band.start).max(0.0))
            .fold(row_top, f32::max);
        let bottom_inset = layout.border.bottom + layout.padding.bottom;
        box_size.height =
            (deepest - block_top + if row >= last_row { bottom_inset } else { 0.0 }).max(0.0);
        box_offset.y += block_top;
    }

    let mut fragment = Fragment {
        node: node_id,
        fragmentainer,
        offset: box_offset,
        size: box_size,
        flags: FragmentFlags::default(),
        lines: None,
        page_name: None,
        break_token: token.filter(|token| column_token(*token)),
        clip: None,
        column_rules: Vec::new(),
        children: Vec::new(),
        margin_anchors: Vec::new(),
    };
    // `box-decoration-break: slice` draws the container's own start edge on its first fragment
    // and its end edge on the last, exactly as it does for any box cut across pages. A nested
    // container drawn whole in one band keeps both edges; a row fragment takes the edges of
    // the row it holds.
    fragment.flags.is_first = if only_row {
        row == 0
    } else {
        nested || !paged || row == 0
    };
    fragment.flags.is_last = if only_row {
        row >= last_row
    } else {
        nested || !paged || row >= last_row
    };

    // The column rules of this row, shifted onto the page it fragments. A vertical container's
    // rules run along the block axis and no painter draws them yet; the tests that need them
    // have no column gap.
    if !vertical {
        for rule in plan.rules.iter().filter(|rule| {
            !paged
                || if nested {
                    !only_row || rule.row == row
                } else {
                    rule.row == row
                }
        }) {
            fragment.column_rules.push(Rect {
                left: offset.x + rule.left,
                top: offset.y + rule.top - row_shift.y,
                right: offset.x + rule.right,
                bottom: offset.y + rule.top + rule.depth - row_shift.y,
            });
        }
    }

    // The container's own lines, when it is an inline root. Parley measured every line from the
    // content box; a band holds the lines whose block top falls inside its flow slice.
    let text = node
        .element_data()
        .and_then(|element| element.inline_layout_data.as_ref());
    let line_starts_css = text.map(|text| {
        let scale = text.layout.scale();
        text.line_block_starts()
            .into_iter()
            .map(|start| start / scale)
            .collect::<Vec<f32>>()
    });
    let line_count = line_starts_css.as_ref().map_or(0, Vec::len) as u32;
    let insets_top = if vertical {
        if plan.reversed {
            layout.border.right + layout.padding.right
        } else {
            layout.border.left + layout.padding.left
        }
    } else {
        layout.border.top + layout.padding.top
    };
    let children: Vec<crate::NodeId> = node
        .layout_children
        .borrow()
        .as_ref()
        .map(|children| children.to_vec())
        .unwrap_or_default();

    for band in plan
        .bands
        .iter()
        .filter(|band| {
            if nested {
                !only_row || band.row == row
            } else if paged {
                band.row == row
            } else {
                true
            }
        })
    {
        let rect = plan.fragment_rect(band);
        let clip = Rect {
            left: offset.x + rect.left - row_shift.x,
            top: offset.y + rect.top - row_shift.y,
            right: offset.x + rect.right - row_shift.x,
            bottom: offset.y + rect.bottom - row_shift.y,
        };
        let translate = plan.translate(band);
        let band_depth = (band.end - band.start).max(0.0);
        // The band's `end` is the far edge of its fragmentainer, which a last band reaches past
        // the content that actually stopped there. Only the content slice belongs to the band:
        // the next run's boxes are not this band's to draw.
        let slice_end = band.content_end.max(band.start);

        // The lines this band holds: a line belongs to the band whose flow slice its top falls
        // in. A line taller than the band is still drawn whole; the clip shaves what overflows.
        let mut line_range = None;
        let mut first_line = 0.0;
        if let Some(starts) = line_starts_css.as_ref() {
            let mut start_index = None;
            let mut end_index = 0u32;
            for (index, start) in starts.iter().enumerate() {
                let top = insets_top + start;
                if top >= band.start - 0.5 && top < slice_end - 0.5 {
                    if start_index.is_none() {
                        start_index = Some(index as u32);
                        first_line = *start;
                    }
                    end_index = index as u32 + 1;
                }
            }
            line_range = start_index.map(|start| LineRange {
                start,
                end: end_index,
            });
        }

        // A reversed vertical flow enters the page at its right edge. The band's
        // slice is already right-aligned inside its page row, but `translate` is measured
        // against the whole row grid, so adding it would put the placement off the page; the
        // painter right-aligns a `vertical-rl` fragment's first line to the page area anyway,
        // and what the fragment needs is the page-local left edge of the band's content.
        let reversed_vertical = vertical && plan.reversed && paged && !nested;
        let content_span = (slice_end - band.start).max(0.0);
        let band_block_left = band.origin.x - row_shift.x;
        // The page-local block slice this band shows. Every descendant's offset is already
        // absolute on the page, so the one window describes the whole subtree: nested
        // paragraphs keep only this column's lines and nested boxes only the children that
        // reach into it. A vertical flow's fragment coordinates are not the physical block
        // axis the bands are laid on, so it keeps building the whole subtree.
        let window = if vertical {
            None
        } else {
            // `translate` maps the slice's start onto the band's row origin, so the mapped
            // page position of `band.start` is the row origin itself.
            let start = offset.y + band.origin.y - row_shift.y;
            Some((start, start + content_span))
        };
        let mut placement_offset = Point {
            x: offset.x + translate.x - row_shift.x,
            y: offset.y + translate.y - row_shift.y,
        };
        if reversed_vertical {
            placement_offset.x =
                offset.x + band_block_left + (band_depth - content_span).max(0.0);
        } else if vertical {
            placement_offset.x += first_line;
        } else {
            placement_offset.y += first_line;
        }
        let mut placement = Fragment::new(
            node_id,
            fragmentainer,
            placement_offset,
            if vertical {
                Size {
                    width: if reversed_vertical {
                        content_span
                    } else {
                        (band_depth - first_line).max(0.0)
                    },
                    height: band.cross,
                }
            } else {
                Size {
                    width: band.cross,
                    height: (band_depth - first_line).max(0.0),
                }
            },
        );
        // The container's background and border are painted by the fragment above; this is the
        // band's slice of its content.
        placement.flags.content_only = true;
        placement.clip = Some(clip);
        placement.lines = line_range;
        if let Some(range) = line_range {
            placement.flags.is_first = range.start == 0;
            placement.flags.is_last = range.end >= line_count;
            if let Some(text) = text {
                placement.margin_anchors = text.margin_anchors.clone();
            }
        }

        // Only the boxes the band's flow slice reaches become placements of this band; the rest
        // of the flow is drawn in the band that holds it.
        for &child_id in &children {
            let child = &doc.nodes[child_id];
            if child.taffy_display() == Display::None || child.is_out_of_flow() {
                continue;
            }
            let child_layout = if child_physical {
                *doc.nodes[child_id].final_layout()
            } else {
                *child.unrounded_layout()
            };
            let (top, bottom) = if vertical {
                // A vertical container's block axis is physical x, and a box whose own height
                // stops at this column's edge can still paint a float (or other overflowing
                // descendant) in the next column.
                let top = plan.flow_block(child_layout.location.x, child_layout.size.width);
                let reach = child_layout
                    .size
                    .width
                    .max(child_layout.scrollable_overflow_rect.right);
                (top, top + reach)
            } else if child_physical {
                let top = plan.flow_block(child_layout.location.x, child_layout.size.width);
                (top, top + child_layout.size.width)
            } else {
                let top = child_layout.location.y;
                (top, top + child_layout.size.height)
            };
            if bottom <= band.start + 0.5 || top >= slice_end - 0.5 {
                continue;
            }
            let mut child_offset = if child_physical {
                // A physical child's absolute page position, moved onto this band.
                let (position, _) = doc.physical_unrounded_geometry(child_id);
                Point {
                    x: position.x + translate.x - row_shift.x,
                    y: position.y + translate.y - row_shift.y,
                }
            } else {
                Point {
                    x: offset.x + child_layout.location.x + translate.x - row_shift.x,
                    y: offset.y + child_layout.location.y + translate.y - row_shift.y,
                }
            };
            if reversed_vertical {
                // The same page-local block start the band's own lines use; a reversed page
                // row's `translate` is measured against the grid, not against the page.
                child_offset.x =
                    offset.x + band_block_left + (band_depth - content_span).max(0.0);
            }
            // A nested multi-column container that outgrew its parent column built its rows
            // into the parent flow; this band holds exactly one of them. Hand the row down so
            // the container draws that row's box and content, not every row it has.
            if !vertical
                && child.is_multicol_box()
                && let Some(child_plan) = child.break_plan.as_deref()
                && child_plan.nested_rows
            {
                let child_stride = child_plan
                    .page_stride
                    .unwrap_or_else(|| child_plan.page_depth.unwrap_or(0.0));
                let child_rows = child_plan.page_rows.max(1) as u32;
                // The rows are laid out from the container's border box: its top margin sits
                // before them in the parent flow and must not be counted as room for a row.
                let border_top = child_layout.location.y;
                let row = if child_stride > 0.5 {
                    (((band.start - border_top) / child_stride).round().max(0.0) as u32)
                        .min(child_rows - 1)
                } else {
                    0
                };
                placement.children.push(build_multicol_fragment_at(
                    doc,
                    child_id,
                    fragmentainer,
                    child_offset,
                    &child_layout,
                    Some(row),
                    None,
                    None,
                    line_starts,
                    child_physical,
                ));
                continue;
            }
            // A table that began before this band is a continuation: its repeated header rows
            // are placed at the band's top and its body rows start below them, as they do on a
            // later page. The band is this column's fragmentainer, so hand the table branch the
            // same token it would take from the page driver.
            if !vertical
                && !child.writing_mode().is_vertical()
                && child.flags.is_table_root()
                && let Some(crate::node::SpecialElementData::TableRoot(table)) =
                    child.element_data().map(|element| &element.special_data)
                && !table.repeat_header_rows.is_empty()
            {
                let table_top = child_layout.location.y;
                let mut row_spans =
                    vec![(f32::INFINITY, f32::NEG_INFINITY); table.rows.len()];
                for cell in &table.cells {
                    let cell_layout = doc.nodes[cell.node_id].unrounded_layout();
                    let top = table_top + cell_layout.location.y;
                    if let Some(span) = row_spans.get_mut(cell.row as usize) {
                        span.0 = span.0.min(top);
                        span.1 = span.1.max(top + cell_layout.size.height);
                    }
                }
                let start_row = row_spans
                    .iter()
                    .position(|(_, end)| end.is_finite() && *end > band.start + 0.5)
                    .unwrap_or(row_spans.len());
                let flow_end_row = row_spans
                    .iter()
                    .position(|(start, _)| start.is_finite() && *start >= slice_end - 0.5)
                    .unwrap_or(row_spans.len());
                if start_row > 0 && start_row < flow_end_row {
                    let mut header_top = f32::INFINITY;
                    let mut header_bottom = f32::NEG_INFINITY;
                    for cell in &table.cells {
                        if !table.repeat_header_rows.contains(&cell.row) {
                            continue;
                        }
                        let cell_layout = doc.nodes[cell.node_id].unrounded_layout();
                        let top = table_top + cell_layout.location.y;
                        header_top = header_top.min(top);
                        header_bottom =
                            header_bottom.max(top + cell_layout.size.height);
                    }
                    let computed_header_height = (header_bottom - header_top).max(0.0);
                    let (header_fits, _) = super::table::repeated_sections_fit(
                        computed_header_height,
                        0.0,
                        band_depth,
                    );
                    let header_height = if header_fits {
                        computed_header_height
                    } else {
                        0.0
                    };
                    // The band's own depth: a band whose cut reserved room for this header
                    // reaches its fragmentainer's edge, so the header and the rows after it
                    // both fit inside it.
                    let resumed_top = row_spans[start_row].0;
                    let available = band_depth - header_height;
                    let mut end_row = start_row;
                    while end_row < flow_end_row {
                        if row_spans[end_row].1 - resumed_top > available + 0.5 {
                            break;
                        }
                        end_row += 1;
                    }
                    let end_row = end_row.max(start_row + 1).min(flow_end_row);
                    let table_taffy = taffy_node_id(child_id);
                    let token = |index: usize| BreakToken {
                        kind: BreakTokenKind::Table,
                        node: table_taffy,
                        child_index: index as u32,
                        line_index: 0,
                        text_offset: 0,
                        consumed_block_size: row_spans[index].0 - table_top,
                        forced_break: BreakBetween::Auto,
                        page_name: None,
                    };
                    let mut table_offset = child_offset;
                    // The table branch shifts the resumed row to the fragment's top: this
                    // band's top is where the container's content begins on the page.
                    table_offset.y = child_offset.y + (band.start - table_top);
                    let outgoing = (end_row < table.rows.len()).then(|| token(end_row));
                    // The repeated header shifts the rows down, so the table's fragments reach
                    // the band's own depth rather than the flow slice the column was cut at.
                    let table_window = window.map(|(start, _)| (start, start + band_depth));
                    placement.children.push(build_fragment_in(
                        doc,
                        child_id,
                        fragmentainer,
                        table_offset,
                        &child_layout,
                        Some(token(start_row)),
                        outgoing,
                        line_starts,
                        table_window,
                        child_physical,
                    ));
                    continue;
                }
            }
            // An inline root holds lines, not boxes: the band keeps only the lines whose flow
            // position it reaches, and the fragment starts at the first of them. Without this,
            // every band's copy of the box would claim every line of the text layout.
            if child.flags.is_inline_root() {
                let (block_top, insets) = if child_physical {
                    let top = plan.flow_block(child_layout.location.x, child_layout.size.width);
                    let insets = if plan.reversed {
                        child_layout.border.right + child_layout.padding.right
                    } else {
                        child_layout.border.left + child_layout.padding.left
                    };
                    (top, insets)
                } else {
                    (
                        child_layout.location.y,
                        child_layout.border.top + child_layout.padding.top,
                    )
                };
                let Some((range, first)) =
                    band_line_range(doc, child_id, block_top, insets, band.start, slice_end)
                else {
                    continue;
                };
                if child_physical {
                    // The block axis is physical x: `vertical-lr` grows right, `vertical-rl`
                    // left, so the first line's offset moves the placement the other way.
                    if plan.reversed {
                        child_offset.x -= first;
                    } else {
                        child_offset.x += first;
                    }
                } else {
                    child_offset.y += first;
                }
                placement.children.push(build_inline_fragment(
                    doc,
                    child_id,
                    fragmentainer,
                    child_offset,
                    &child_layout,
                    range,
                ));
                continue;
            }
            placement.children.push(build_fragment_in(
                doc,
                child_id,
                fragmentainer,
                child_offset,
                &child_layout,
                None,
                None,
                line_starts,
                window,
                child_physical,
            ));
        }
        if line_range.is_some() || !placement.children.is_empty() {
            fragment.children.push(placement);
        }
    }

    // Out-of-flow boxes positioned against the container as a whole are placed once, where
    // layout put them, not once per band.
    let hoisted: Vec<crate::NodeId> = node
        .hoisted_children
        .borrow()
        .iter()
        .copied()
        .collect();
    for child_id in hoisted {
        let child = &doc.nodes[child_id];
        let child_layout = if child_physical {
            *doc.nodes[child_id].final_layout()
        } else {
            *child.unrounded_layout()
        };
        let child_offset = if child_physical {
            let (position, _) = doc.physical_unrounded_geometry(child_id);
            Point {
                x: position.x,
                y: position.y,
            }
        } else {
            Point {
                x: offset.x + layout.border.left + layout.padding.left + child_layout.location.x,
                y: offset.y + layout.border.top + layout.padding.top + child_layout.location.y,
            }
        };
        fragment.children.push(build_fragment_in(
            doc,
            child_id,
            fragmentainer,
            child_offset,
            &child_layout,
            None,
            None,
            line_starts,
            None,
            child_physical,
        ));
    }

    fragment
}

/// One multi-column container's columns, built while each column's layout was current.
///
/// A column is a fragmentainer of its own: its layout pass resumes from the previous column's
/// break token and commits column-local positions, so the fragment tree cannot be read off the
/// final tree state after the last pass. Each placement here is built at the end of its pass, in
/// the container's border-box coordinates; [`ColumnLayout::translate`] moves them onto the page.
#[derive(Clone, Debug, Default)]
pub struct ColumnLayout {
    /// One content-only placement per column, in flow order.
    pub placements: Vec<Fragment>,
    /// The column rules of the columns, in the container's border-box coordinates.
    pub rules: Vec<Rect<f32>>,
}

impl ColumnLayout {
    /// Move every placement and rule by `offset`, onto the page (or into the parent column)
    /// the container itself was placed in.
    pub fn translate(&self, offset: Point<f32>) -> Self {
        let mut moved = self.clone();
        for placement in &mut moved.placements {
            translate_fragment_in_place(placement, offset);
        }
        for rule in &mut moved.rules {
            rule.left += offset.x;
            rule.right += offset.x;
            rule.top += offset.y;
            rule.bottom += offset.y;
        }
        moved
    }
}

/// Add `offset` to a fragment's and its subtree's positions and clips.
fn translate_fragment_in_place(fragment: &mut Fragment, offset: Point<f32>) {
    fragment.offset.x += offset.x;
    fragment.offset.y += offset.y;
    if let Some(clip) = fragment.clip.as_mut() {
        clip.left += offset.x;
        clip.right += offset.x;
        clip.top += offset.y;
        clip.bottom += offset.y;
    }
    for child in &mut fragment.children {
        translate_fragment_in_place(child, offset);
    }
}

/// Build one column's placement from the layouts its layout pass just committed.
///
/// The pass was run on a fragmentainer of its own, so every box in the container's flow holds
/// its position within this column. The tokens say which children the column holds: the incoming
/// token names the child (or line) the previous column stopped at, and the outgoing one names
/// where this column stopped. `offset`, `size` and `clip` are in the container's border-box
/// coordinates: the column's own position, the depth it covers, and the rectangle it shows.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_column_placement(
    doc: &BaseDocument,
    container: crate::NodeId,
    fragmentainer: u32,
    offset: Point<f32>,
    size: Size<f32>,
    clip: Rect<f32>,
    incoming: Option<BreakToken>,
    outgoing: Option<BreakToken>,
    line_window: Option<(f32, f32)>,
) -> Fragment {
    let node = &doc.nodes[container];
    let container_taffy = taffy_node_id(container);
    let mut placement = Fragment::new(container, fragmentainer, offset, size);
    placement.flags.content_only = true;
    placement.clip = Some(clip);

    let text = node
        .element_data()
        .and_then(|element| element.inline_layout_data.as_ref());
    let line_count = text.map_or(0, |text| text.layout.len() as u32);
    let line_token =
        |token: BreakToken| token.kind == BreakTokenKind::Inline && token.node == container_taffy;

    // The container holds lines of its own: the fragmentainer cut the text at a line boundary,
    // and the tokens carry that boundary as a line index.
    if node.flags.is_inline_root() {
        let start = incoming.filter(|token| line_token(*token)).map_or(0, |token| token.line_index);
        let end = outgoing
            .filter(|token| line_token(*token))
            .map_or(line_count, |token| token.line_index)
            .min(line_count);
        if start < end {
            placement.lines = Some(LineRange { start, end });
            placement.flags.is_first = start == 0;
            placement.flags.is_last = end >= line_count;
            if let Some(text) = text {
                placement.margin_anchors = text.margin_anchors.clone();
            }
        }
        // Atomic inline boxes on this column's lines are box fragments of their own.
        if let Some((window_start, window_end)) = line_window {
            let children = node.layout_children.borrow();
            if let Some(children) = children.as_ref() {
                for &child_id in children.iter() {
                    let child = &doc.nodes[child_id];
                    if child.taffy_display() == Display::None || child.is_out_of_flow() {
                        continue;
                    }
                    let child_layout = *child.unrounded_layout();
                    if child_layout.size.width <= 0.0 || child_layout.size.height <= 0.0 {
                        continue;
                    }
                    let top = offset.y + child_layout.location.y;
                    if top + child_layout.size.height <= window_start + 0.5
                        || top >= window_end - 0.5
                    {
                        continue;
                    }
                    let child_offset = Point {
                        x: offset.x + child_layout.location.x,
                        y: top,
                    };
                    placement.children.push(build_fragment_in(
                        doc,
                        child_id,
                        fragmentainer,
                        child_offset,
                        &child_layout,
                        None,
                        None,
                        &HashMap::new(),
                        None,
                        false,
                    ));
                }
            }
        }
        return placement;
    }

    // The lines of an inline root this column continues are named by its own token, whose line
    // index the builder maps to the first line of the fragment.
    let mut line_starts = HashMap::new();
    if let Some(token) = incoming
        && token.kind == BreakTokenKind::Inline
    {
        line_starts.insert(dom_node_id(token.node), token.line_index);
    }

    let Some(children) = token_indexed_children(doc, container) else {
        return placement;
    };
    // Children before the incoming token's resume point were placed in an earlier column; the
    // outgoing token's child is the last one this column holds.
    let start_index = match incoming {
        Some(token) if token.node == container_taffy => token.child_index as usize,
        Some(token) => children
            .iter()
            .position(|&child| is_dom_ancestor(doc, child, dom_node_id(token.node)))
            .unwrap_or(0),
        None => 0,
    };
    let mut child_token_index = None;
    let cut = match outgoing {
        None => children.len(),
        Some(token) if token.node == container_taffy => token.child_index as usize,
        Some(token) => match children
            .iter()
            .position(|&child| is_dom_ancestor(doc, child, dom_node_id(token.node)))
        {
            Some(index) => {
                child_token_index = Some(index);
                index + 1
            }
            None => children.len(),
        },
    };
    for (index, &child_id) in children
        .iter()
        .enumerate()
        .skip(start_index)
        .take(cut.saturating_sub(start_index))
    {
        let child = &doc.nodes[child_id];
        if child.taffy_display() == Display::None || child.is_out_of_flow() {
            continue;
        }
        let child_layout = *child.unrounded_layout();
        let child_offset = Point {
            x: offset.x + child_layout.location.x,
            y: offset.y + child_layout.location.y,
        };
        let child_token = if child_token_index == Some(index) {
            outgoing
        } else {
            None
        };
        let child_fragment = build_fragment_in(
            doc,
            child_id,
            fragmentainer,
            child_offset,
            &child_layout,
            incoming,
            child_token,
            &line_starts,
            None,
            false,
        );
        placement.children.push(child_fragment);
    }
    placement
}

/// A multi-column container's box fragment, with the columns its layout pass saved.
///
/// The box itself is painted once — its background, border and column rules — and each saved
/// column is a content-only placement clipped to its own rectangle, exactly like a page.
fn build_stored_multicol_fragment(
    doc: &BaseDocument,
    node_id: crate::NodeId,
    fragmentainer: u32,
    offset: Point<f32>,
    layout: &taffy::Layout,
    incoming_token: Option<BreakToken>,
    token: Option<BreakToken>,
    columns: &ColumnLayout,
) -> Fragment {
    let node = &doc.nodes[node_id];
    let mut fragment = Fragment {
        node: node_id,
        fragmentainer,
        offset,
        size: layout.size,
        flags: FragmentFlags::default(),
        lines: None,
        page_name: None,
        break_token: token.filter(|token| token.node == taffy_node_id(node_id)),
        clip: None,
        column_rules: Vec::new(),
        children: Vec::new(),
        margin_anchors: Vec::new(),
    };
    fragment.flags.is_first = !incoming_token
        .is_some_and(|token| is_dom_ancestor(doc, node_id, dom_node_id(token.node)));
    fragment.flags.is_last =
        !token.is_some_and(|token| is_dom_ancestor(doc, node_id, dom_node_id(token.node)));
    for rule in &columns.rules {
        fragment.column_rules.push(Rect {
            left: offset.x + rule.left,
            top: offset.y + rule.top,
            right: offset.x + rule.right,
            bottom: offset.y + rule.bottom,
        });
    }
    for placement in &columns.placements {
        let mut placement = placement.clone();
        translate_fragment_in_place(&mut placement, offset);
        fragment.children.push(placement);
    }
    // Out-of-flow boxes positioned against the container as a whole are placed once, where
    // layout put them, not once per column.
    let hoisted: Vec<crate::NodeId> = node.hoisted_children.borrow().iter().copied().collect();
    for child_id in hoisted {
        let child = &doc.nodes[child_id];
        let child_layout = *child.unrounded_layout();
        let child_offset = Point {
            x: offset.x + layout.border.left + layout.padding.left + child_layout.location.x,
            y: offset.y + layout.border.top + layout.padding.top + child_layout.location.y,
        };
        fragment.children.push(build_fragment_in(
            doc,
            child_id,
            fragmentainer,
            child_offset,
            &child_layout,
            None,
            None,
            &HashMap::new(),
            None,
            false,
        ));
    }
    fragment
}

/// The lines of an inline root whose flow position falls inside a column band, and where the
/// first of them sits relative to the box's content top.
fn band_line_range(
    doc: &BaseDocument,
    node_id: crate::NodeId,
    block_top: f32,
    insets: f32,
    band_start: f32,
    band_end: f32,
) -> Option<(LineRange, f32)> {
    let text = doc.nodes[node_id]
        .element_data()?
        .inline_layout_data
        .as_ref()?;
    let scale = text.layout.scale();
    let starts = text.line_block_starts();
    let mut range: Option<LineRange> = None;
    let mut first = 0.0;
    for (index, start) in starts.iter().enumerate() {
        let top = block_top + insets + start / scale;
        if top >= band_start - 0.5 && top < band_end - 0.5 {
            match range.as_mut() {
                Some(range) => range.end = index as u32 + 1,
                None => {
                    first = start / scale;
                    range = Some(LineRange {
                        start: index as u32,
                        end: index as u32 + 1,
                    });
                }
            }
        }
    }
    range.map(|range| (range, first))
}

/// A fragment of an inline root holding only one column band's lines.
fn build_inline_fragment(
    doc: &BaseDocument,
    node_id: crate::NodeId,
    fragmentainer: u32,
    offset: Point<f32>,
    layout: &taffy::Layout,
    lines: LineRange,
) -> Fragment {
    let node = &doc.nodes[node_id];
    let mut fragment = Fragment::new(node_id, fragmentainer, offset, layout.size);
    fragment.lines = Some(lines);
    fragment.flags.is_first = lines.start == 0;
    let text = node
        .element_data()
        .and_then(|element| element.inline_layout_data.as_ref());
    let line_count = text.map_or(0, |text| text.layout.len() as u32);
    fragment.flags.is_last = lines.end >= line_count;
    if let Some(text) = text {
        fragment.margin_anchors = text.margin_anchors.clone();
    }
    fragment
}

/// Whether `ancestor` is `descendant` or one of its DOM ancestors.
fn is_dom_ancestor(doc: &BaseDocument, ancestor: crate::NodeId, descendant: crate::NodeId) -> bool {
    let mut current = Some(descendant);
    while let Some(id) = current {
        if id == ancestor {
            return true;
        }
        current = doc.get_node(id).and_then(|node| node.parent);
    }
    false
}

/// Append the root's out-of-flow boxes to a page fragment.
///
/// `position: fixed` boxes are laid out against every page's initial containing block, so they
/// repeat. `position: absolute` boxes are placed once, on the first page; fragmenting an
/// absolutely positioned box across the pages its content spans is not implemented yet.
fn attach_root_out_of_flow(
    doc: &BaseDocument,
    root: crate::NodeId,
    fragment: &mut Fragment,
    page_index: usize,
    line_starts: &HashMap<crate::NodeId, u32>,
) {
    let hoisted = doc.nodes[root].hoisted_children.borrow();
    for &child_id in hoisted.iter() {
        let child = &doc.nodes[child_id];
        let fixed = child.taffy_position() == taffy::Position::Fixed;
        if !fixed && page_index != 0 {
            continue;
        }
        let layout = child.unrounded_layout();
        let mut child_fragment = build_fragment(
            doc,
            child_id,
            fragment.fragmentainer,
            layout.location,
            &layout,
            None,
            None,
            line_starts,
        );
        child_fragment.flags.is_first = true;
        child_fragment.flags.is_last = true;
        fragment.children.push(child_fragment);
    }
}

/// Attach the page's out-of-flow boxes with their fragment contexts.
fn attach_root_out_of_flow_fragments(
    state: &crate::layout::LayoutPassState<'_>,
    root: crate::NodeId,
    fragment: &mut Fragment,
    _page_index: usize,
    line_starts: &HashMap<crate::NodeId, u32>,
) {
    let doc: &BaseDocument = state;
    let hoisted = doc.nodes[root].hoisted_children.borrow();
    for &child_id in hoisted.iter() {
        let child = &doc.nodes[child_id];
        let child_taffy = taffy_node_id(child_id);
        let fixed = child.taffy_position() == taffy::Position::Fixed;
        let incoming = state
            .oof_fragment_tokens
            .get(&child_taffy)
            .and_then(|(_, token)| *token);
        // A box belongs to this page when the page's own out-of-flow pass laid it out: its
        // first fragment can be on any page, and a box that finished earlier is not laid out
        // again. Fixed boxes repeat on every page.
        let laid_out_here = state.oof_laid_out.contains(&child_taffy);
        if !fixed && !laid_out_here {
            continue;
        }
        let outgoing = state
            .oof_resume_tokens
            .iter()
            .find(|(node, _)| *node == child_taffy)
            .map(|(_, token)| *token);
        let layout = child.unrounded_layout();
        let mut child_fragment = build_fragment(
            doc,
            child_id,
            fragment.fragmentainer,
            layout.location,
            &layout,
            incoming,
            outgoing,
            line_starts,
        );
        child_fragment.flags.is_first = incoming.is_none();
        child_fragment.flags.is_last = outgoing.is_none();
        fragment.children.push(child_fragment);
    }
}

/// Attach a screen document's root out-of-flow boxes to its single page fragment.
///
/// The continuous layout positions these boxes relative to the root's border box (the initial
/// containing block is anchored at the root's own location), so the root's offset has to be
/// added back to land in document coordinates. A vertical flow reads the physicalised layouts,
/// exactly like the in-flow subtree.
fn attach_screen_out_of_flow(
    doc: &BaseDocument,
    root: crate::NodeId,
    fragment: &mut Fragment,
    line_starts: &HashMap<crate::NodeId, u32>,
    physical: bool,
) {
    let hoisted = doc.nodes[root].hoisted_children.borrow();
    let mut below = Vec::new();
    let mut above = Vec::new();
    for &child_id in hoisted.iter() {
        let child = &doc.nodes[child_id];
        let layout = if physical {
            *child.final_layout()
        } else {
            *child.unrounded_layout()
        };
        let offset = Point {
            x: fragment.offset.x + layout.location.x,
            y: fragment.offset.y + layout.location.y,
        };
        let mut child_fragment = build_fragment_in(
            doc,
            child_id,
            fragment.fragmentainer,
            offset,
            &layout,
            None,
            None,
            line_starts,
            None,
            physical,
        );
        child_fragment.flags.is_first = true;
        child_fragment.flags.is_last = true;
        // A negative z-index box paints behind the page's content, every other one above it.
        let z_index = doc.nodes[child_id].z_index();
        if z_index < 0 {
            below.push((z_index, child_fragment));
        } else {
            above.push((z_index, child_fragment));
        }
    }
    below.sort_by_key(|(z_index, _)| *z_index);
    above.sort_by_key(|(z_index, _)| *z_index);
    let mut merged: Vec<Fragment> = below.into_iter().map(|(_, fragment)| fragment).collect();
    merged.append(&mut fragment.children);
    merged.extend(above.into_iter().map(|(_, fragment)| fragment));
    fragment.children = merged;
}

/// Move a fragment and its subtree up by `dy`, placing it in `page`.
fn shift_fragment(fragment: &mut Fragment, dx: f32, dy: f32, page: u32) {
    fragment.offset.x += dx;
    fragment.offset.y += dy;
    fragment.fragmentainer = page;
    for child in &mut fragment.children {
        shift_fragment(child, dx, dy, page);
    }
}

/// Build one flex item's fragment for the page's flow window.
///
/// The flex container is cut by the v1 planner, which may place the cut inside an item at a
/// child or line edge. The item's own layout is whole; its block children outside the window are
/// left out, so the part before a forced break and the part after it never paint on the same
/// page. A window crossing a child is clipped by the page in paint.
fn build_fragment_windowed(
    doc: &BaseDocument,
    node_id: crate::NodeId,
    fragmentainer: u32,
    offset: Point<f32>,
    layout: &taffy::Layout,
    window: (f32, f32),
    line_starts: &HashMap<crate::NodeId, u32>,
    physical: bool,
) -> Fragment {
    let node = &doc.nodes[node_id];
    if node.flags.is_inline_root() {
        // Line-level windows inside an inline root need the inline fragment machinery; build
        // the whole layout for now, as the monolithic path does.
        return build_fragment_in(
            doc,
            node_id,
            fragmentainer,
            offset,
            layout,
            None,
            None,
            line_starts,
            None,
            physical,
        );
    }

    let vertical_physical = physical && node.writing_mode().is_vertical();
    let mut fragment = Fragment {
        node: node_id,
        fragmentainer,
        offset,
        size: layout.size,
        flags: FragmentFlags::default(),
        lines: None,
        page_name: None,
        break_token: None,
        clip: None,
        column_rules: Vec::new(),
        children: Vec::new(),
        margin_anchors: Vec::new(),
    };
    let block_size = if vertical_physical {
        node.unrounded_layout().size.height
    } else {
        layout.size.height
    };
    fragment.flags.is_first = window.0 <= 0.5;
    fragment.flags.is_last = window.1 >= block_size - 0.5;

    let children = node.layout_children.borrow();
    let Some(children) = children.as_ref() else {
        return fragment;
    };
    for &child_id in children.iter() {
        let child = &doc.nodes[child_id];
        if child.taffy_display() == Display::None || child.is_out_of_flow() {
            continue;
        }
        let logical_child = *child.unrounded_layout();
        // The window is the flex container's block window, and every box below it is laid
        // out in the same axes: `y` is the block axis in every writing mode. A zero-height
        // wrapper around a float has no size of its own but still paints the float, so the
        // overflow reaches into the window too.
        let top = logical_child.location.y;
        let size = logical_child
            .size
            .height
            .max(logical_child.scrollable_overflow_rect.bottom);
        let bottom = top + size;
        if bottom <= window.0 + 0.5 || top >= window.1 - 0.5 {
            continue;
        }
        let child_layout = if physical {
            *child.final_layout()
        } else {
            logical_child
        };
        let child_offset = Point {
            x: offset.x + child_layout.location.x,
            y: offset.y + child_layout.location.y,
        };
        let child_fragment = build_fragment_in(
            doc,
            child_id,
            fragmentainer,
            child_offset,
            &child_layout,
            None,
            None,
            line_starts,
            None,
            physical,
        );
        fragment.children.push(child_fragment);
    }
    fragment
}

/// Mark a cloned continuation page's fragments: none is the box's first fragment, and only
/// the final sheet keeps the box's own end edge.
fn set_page_edges(fragment: &mut Fragment, last: bool) {
    fragment.flags.is_first = false;
    fragment.flags.is_last = fragment.flags.is_last && last;
    for child in &mut fragment.children {
        set_page_edges(child, last);
    }
}

/// Whether the content that resumes at page `index` needs a blank page in front of it to land
/// on the side of the spread its forced break asks for. Page 0 is a right page.
fn blank_page_needed(side: BreakBetween, index: usize) -> bool {
    match side {
        BreakBetween::Left => index % 2 == 0,
        BreakBetween::Right => index % 2 == 1,
        _ => false,
    }
}

impl BaseDocument {
    /// Lay the root flow out into page fragmentainers (v2) and store the fragment tree.
    ///
    /// This is the first vertical slice: the root's block flow is cut between its in-flow
    /// children, and an inline root is still monolithic. Inline roots, floats, out-of-flow boxes
    /// and nested fragmentainers follow in the same driver once their layout algorithms can
    /// return break tokens.
    pub(crate) fn resolve_paged_fragmentation_v2(&mut self) {
        self.fragment_tree = None;
        let count_only = self.page_count_only_layout;
        let Some(page_box) = self.page_box.clone() else {
            return;
        };
        let start_area = page_box.area();
        if start_area.width <= 1.0 || start_area.height <= 1.0 {
            if count_only {
                self.counted_page_count = Some(0);
            }
            return;
        }
        // The page the flow starts on is the name its first content asks for.
        let starting_sheet_name = self.starting_page_name_hash();

        let root = self.root_element().id;
        let root_taffy = taffy_node_id(root);
        let round_layout = self.round_layout;
        let mut tree = FragmentTree::new();
        // A flow that cannot advance must not spin forever; the cap is also the page-count guard
        // a malformed document with an empty forced break would need.
        const MAX_PAGES: usize = 4096;
        let mut token: Option<BreakToken> = None;
        // The first line each in-progress inline root will lay out on the next page. At most one
        // inline root can be in progress at a page boundary, because the block flow stops at the
        // first child that reports a continuation.
        let mut line_starts: HashMap<crate::NodeId, u32> = HashMap::new();

        let mut content_page = 0usize;
        // How much of the root's block axis the page sequence has consumed. A page
        // that ends at a break consumes at most its own depth; the last one carries
        // the content that overflowed it, which is paper the sequence still needs.
        let mut consumed_block = 0.0f32;
        let mut vertical_flow = false;
        let mut oof_tokens: HashMap<taffy::NodeId, taffy::BreakToken> = HashMap::new();
        // Out-of-flow boxes that have already had their first fragment placed. A box that the
        // page's out-of-flow pass lays out again without a resume token is not painted twice.
        let mut placed_oof: HashSet<taffy::NodeId> = HashSet::new();
        // The name the page before this one settled on. A break whose page name differs from
        // it is a page-name break, and the new page counts as named content for the sequence.
        let mut last_page_name: Option<u64> = None;
        for _ in 0..MAX_PAGES {
            let page_index = tree.page_count();
            // `break-before/after: left|right` asks for a side of the spread. Pages alternate
            // right (even index), left (odd index); an empty page fills the wrong side.
            if let Some(token) = token {
                if blank_page_needed(token.forced_break, page_index) {
                    let mut blank = Fragment::new(root, page_index as u32, Point::ZERO, Size::ZERO);
                    blank.flags.is_blank = true;
                    if !count_only {
                        attach_root_out_of_flow(self, root, &mut blank, page_index, &line_starts);
                    }
                    tree.push_page(blank);
                    continue;
                }
            }

            // The paper the content that starts this page asks for: the name its break
            // token carries (an unnamed page when the token names none), or the document's
            // starting name on the first page.
            let sheet_name = match token {
                Some(token) => self.resume_page_name(&token),
                None => starting_sheet_name,
            };
            let sheet = page_box.sheet_for_page(page_index, sheet_name, false);
            let area = sheet.area();
            let mut state = LayoutPassState::new(self);
            #[cfg(feature = "writing-mode")]
            let vertical = {
                state.layout_wm = state.layout_wm_of(crate::dom_node_id(root_taffy));
                state.layout_wm.is_vertical()
            };
            #[cfg(not(feature = "writing-mode"))]
            let vertical = false;
            vertical_flow = vertical;
            // The fragmentainer runs along the logical block axis: the page area's width is
            // the block depth of a vertical flow.
            let block_size = if vertical { area.width } else { area.height };
            let fragmentainer = Fragmentainer {
                index: page_index as u32,
                kind: FragmentainerKind::Page,
                block_offset: 0.0,
                block_size,
                full_block_size: block_size,
                // The root starts at the top of every page, not only the first one. A block
                // uses this to tell whether anything precedes it on the page.
                is_first: true,
                is_last: false,
            };
            #[cfg(feature = "writing-mode")]
            let available_space = if vertical {
                Size {
                    width: AvailableSpace::Definite(area.width),
                    height: AvailableSpace::Definite(area.height),
                }
                .transpose()
            } else {
                Size {
                    width: AvailableSpace::Definite(area.width),
                    height: AvailableSpace::Definite(area.height),
                }
            };
            #[cfg(not(feature = "writing-mode"))]
            let available_space = Size {
                width: AvailableSpace::Definite(area.width),
                height: AvailableSpace::Definite(area.height),
            };
            state.oof_page_fragment = Some(fragmentainer);
            state.oof_fragment_tokens = oof_tokens
                .iter()
                .map(|(node, token)| {
                    let mut continuation = fragmentainer;
                    continuation.is_first = false;
                    (*node, (continuation, Some(*token)))
                })
                .collect();
            let (logical_layout, next_token, _consumed, page_name) =
                taffy::compute_root_layout_fragmented(
                    &mut state,
                    root_taffy,
                    available_space,
                    fragmentainer,
                    token,
                    token.and_then(|token| token.page_name) != last_page_name,
                );
            let block_depth = if vertical { area.width } else { area.height };
            consumed_block += if next_token.is_some() {
                logical_layout.size.height.min(block_depth)
            } else {
                logical_layout.size.height
            };
            // The layouts the page produced are in the flow's logical axes; the fragment tree
            // and painter read physical page coordinates, exactly like the v1 path's
            // physicalise step.
            let mut fragment = if count_only {
                // Page counting needs only the break tokens and consumed depth; skip the
                // whole-tree physicalisation and fragment construction.
                let mut fragment =
                    Fragment::new(root, page_index as u32, Point::ZERO, Size::ZERO);
                fragment.flags.is_first = content_page == 0;
                fragment.page_name = sheet_name;
                fragment
            } else {
                #[cfg(feature = "writing-mode")]
                state.physicalise_and_round_layout(root_taffy, round_layout);
                let layout = if vertical_flow {
                    *state.nodes[root].final_layout()
                } else {
                    *state.nodes[root].unrounded_layout()
                };
                let mut fragment = build_fragment_in(
                    &state,
                    root,
                    page_index as u32,
                    layout.location,
                    &layout,
                    token,
                    next_token,
                    &line_starts,
                    None,
                    vertical_flow,
                );
                fragment.flags.is_first = content_page == 0;
                // The page prints under the name its first content asks for; the running
                // name the layout returns decides whether the next page starts a new sequence.
                fragment.page_name = sheet_name;
                fragment
            };
            last_page_name = page_name;
            // Keep the boxes whose first fragment lands here and those continuing from the
            // previous page; a fitting box that the page pass merely re-laid is not attached.
            // An out-of-flow box whose static position sits on this page's in-flow end belongs
            // to the next page, exactly where a block-flow break at that boundary would put
            // it (page-name breaks inside a wrapper, for example).
            let laid_out = std::mem::take(&mut state.oof_laid_out);
            // The page's in-flow content ends at the last in-flow child's border box, not at the
            // root's margin box: a trailing child margin must not claim an out-of-flow box whose
            // static position sits on the page-name break.
            let root_layout = *state.nodes[root].unrounded_layout();
            let content_start = root_layout.location.y;
            let content_end = {
                let mut content_end = content_start;
                let root_children = state.nodes[root].layout_children.borrow();
                if let Some(root_children) = root_children.as_ref() {
                    for &child in root_children.iter() {
                        let child_node = &state.nodes[child];
                        if child_node.taffy_display() == Display::None
                            || child_node.is_out_of_flow()
                        {
                            continue;
                        }
                        let child_layout = child_node.unrounded_layout();
                        content_end =
                            content_end.max(child_layout.location.y + child_layout.size.height);
                    }
                }
                content_end
            };
            let content_has = content_end > content_start + 0.5;
            state.oof_laid_out = laid_out
                .into_iter()
                .filter(|node| {
                    if placed_oof.contains(node) {
                        return state.oof_fragment_tokens.contains_key(node);
                    }
                    if !content_has {
                        return true;
                    }
                    let node_layout = *state.nodes[dom_node_id(*node)].unrounded_layout();
                    let static_start = node_layout.location.y;
                    static_start < content_end - 0.5
                })
                .collect();
            for node in &state.oof_laid_out {
                placed_oof.insert(*node);
            }
            if !count_only {
                attach_root_out_of_flow_fragments(&state, root, &mut fragment, page_index, &line_starts);
            }
            tree.push_page(fragment);
            content_page += 1;

            let next_oof = state.oof_resume_tokens.clone();
            line_starts.clear();
            if let Some(token) = next_token {
                if token.kind == BreakTokenKind::Inline {
                    line_starts.insert(dom_node_id(token.node), token.line_index);
                }
            }
            for (node, token) in &next_oof {
                if token.kind == BreakTokenKind::Inline {
                    line_starts.insert(dom_node_id(*node), token.line_index);
                }
            }
            let next_oof_map: HashMap<taffy::NodeId, taffy::BreakToken> =
                next_oof.iter().copied().collect();

            if next_token.is_none() && next_oof_map.is_empty() {
                break;
            }
            if token == next_token && oof_tokens == next_oof_map {
                // The layout did not advance: stop rather than repeat the same fragment.
                break;
            }
            token = next_token;
            oof_tokens = next_oof_map;
        }

        // A box that asked for more space than a page and could not be fragmented (an empty
        // body with a height, a monolithic block) still prints its overflow across the pages
        // its extent reaches: add the paper the root's own block size and anchored boxes reach,
        // so page backgrounds and `:first`/`:left`/`:right` rules cover it. The pages the loop
        // already filled count as far as each one reached; the last page carries the overflow.
        let block_depth = if vertical_flow {
            start_area.width
        } else {
            start_area.height
        };
        // Boxes anchored to the root (absolute/fixed) stand in the fragmented flow too: their
        // monolithic content extends the page stack even when the root itself is empty
        // (`overflowing-block-002-print`, the content-anchored page stack probe).
        fn anchored_extent(doc: &BaseDocument, container: crate::NodeId) -> f32 {
            let mut far = 0.0f32;
            let hoisted = doc.nodes[container].hoisted_children.borrow();
            for &child in hoisted.iter() {
                let node = &doc.nodes[child];
                let layout = node.unrounded_layout();
                let reached = layout.location.y
                    + layout.size.height.max(layout.scrollable_overflow_rect.bottom)
                    + layout.margin.bottom.max(0.0);
                far = far
                    .max(reached)
                    .max(anchored_extent(doc, child));
            }
            far
        }
        let root_reach = consumed_block.max(anchored_extent(self, root));
        if count_only {
            let mut pages = tree.page_count();
            if root_reach > 0.0 {
                let pages_for_root = (root_reach / block_depth).ceil() as usize;
                pages = pages.max(pages_for_root);
            }
            self.counted_page_count = Some(pages);
            self.fragment_tree = None;
            self.nodes[root].break_plan = None;
            return;
        }
        if root_reach > 0.0 {
            let pages_for_root = (root_reach / block_depth).ceil() as usize;
            // The overflow is the last content page's continuation, so each extra sheet
            // repeats that page one fragmentainer further along the block axis; the page
            // clip then shows the slice v1's bands showed.
            let last_content_page = tree.page_count().checked_sub(1);
            let base = last_content_page.and_then(|index| tree.page(index).cloned());
            let mut extra = 0usize;
            while tree.page_count() < pages_for_root {
                let page_index = tree.page_count();
                extra += 1;
                match base.clone() {
                    Some(mut fragment) => {
                        let shift = -(extra as f32 * block_depth);
                        if vertical_flow {
                            shift_fragment(&mut fragment, shift, 0.0, page_index as u32);
                        } else {
                            shift_fragment(&mut fragment, 0.0, shift, page_index as u32);
                        }
                        // Only the last continuation holds the content's own end edge;
                        // the sheets before it are cut and pay no end decoration.
                        let last = extra + 1
                            == pages_for_root - last_content_page.unwrap_or(0);
                        set_page_edges(&mut fragment, last);
                        tree.push_page(fragment);
                    }
                    None => tree.push_page(Fragment::new(
                        root,
                        page_index as u32,
                        Point::ZERO,
                        Size::ZERO,
                    )),
                }
            }
        }

        let mut page_names = HashSet::new();
        for page in tree.pages() {
            if let Some(name) = page.page_name {
                page_names.insert(name);
            }
        }
        self.resolve_named_page_backgrounds(&page_names);
        self.fragment_tree = Some(tree);
        self.nodes[root].break_plan = None;
    }

    /// Lay a screen document's continuous flow out once and record it as a single Page fragment.
    ///
    /// A screen document does not fragment: it keeps every box where the continuous layout put
    /// it and scrolls the viewport over the result, so this pass is the v1 screen layout with a
    /// fragment tree recorded on top. The page is fragmentainer zero and its fragments are in
    /// document coordinates; the viewport and its scroll offset only enter when the page is
    /// painted or hit tested. Multi-column containers still cut their own flow into column
    /// bands (they have no page fragmentainer), and the band builder records those placements in
    /// the same tree the printed path uses.
    ///
    /// A vertical flow's block axis is physical x, so its fragments are built from the
    /// physicalised layouts; a horizontal flow keeps the unrounded (logical) ones, which agree
    /// with the physical space.
    pub(crate) fn resolve_screen_fragmentation_v2(&mut self) {
        self.fragment_tree = None;
        let root = self.root_element().id;
        let root_taffy = taffy_node_id(root);
        let round_layout = self.round_layout;
        let viewport = self.stylist.device().au_viewport_size();
        let mut available_space = Size {
            width: AvailableSpace::Definite(viewport.width.to_f32_px()),
            height: AvailableSpace::Definite(viewport.height.to_f32_px()),
        };
        let (layout, mut fragment) = {
            let mut state = LayoutPassState::new(self);
            #[cfg(feature = "writing-mode")]
            let vertical = {
                state.layout_wm = state.layout_wm_of(crate::dom_node_id(root_taffy));
                state.layout_wm.is_vertical()
            };
            #[cfg(not(feature = "writing-mode"))]
            let vertical = false;
            #[cfg(feature = "writing-mode")]
            if vertical {
                // Taffy lays a vertical flow out in logical axes; the available space is
                // transposed so the viewport's physical height is the flow's block depth.
                available_space = available_space.transpose();
            }
            taffy::compute_root_layout(&mut state, root_taffy, available_space);
            #[cfg(feature = "writing-mode")]
            state.physicalise_and_round_layout(root_taffy, round_layout);
            #[cfg(not(feature = "writing-mode"))]
            if round_layout {
                taffy::round_layout(&mut state, root_taffy);
            } else {
                state.copy_unrounded_layout(root_taffy);
            }
            // The v1 screen painter draws the rounded final layouts. A screen fragment tree
            // must describe the same geometry, or every fractional edge (a 1px outline, a
            // column rule) lands on a different pixel. Lend the final layouts to
            // `unrounded_layout` for the walk — the multicol band builder reads that space for
            // a horizontal flow — and put the originals back afterwards so CSSOM geometry and
            // damage still see the unrounded values.
            let mut swapped: Vec<(crate::NodeId, taffy::Layout)> = Vec::new();
            if !vertical {
                let ids: Vec<crate::NodeId> = state
                    .tree()
                    .iter()
                    .filter(|(_, node)| {
                        matches!(
                            node.data,
                            crate::NodeData::Element(_)
                                | crate::NodeData::AnonymousBlock(_)
                                | crate::NodeData::Document(_)
                        )
                    })
                    .map(|(id, _)| id)
                    .collect();
                for id in ids {
                    let final_layout = *state.nodes[id].final_layout();
                    let unrounded = *state.nodes[id].unrounded_layout();
                    if unrounded != final_layout {
                        *state.nodes[id].unrounded_layout_mut() = final_layout;
                        swapped.push((id, unrounded));
                    }
                }
            }
            let layout = if vertical {
                *state.nodes[root].final_layout()
            } else {
                *state.nodes[root].unrounded_layout()
            };
            let line_starts = HashMap::new();
            let mut fragment = build_fragment_in(
                &state,
                root,
                0,
                layout.location,
                &layout,
                None,
                None,
                &line_starts,
                None,
                vertical,
            );
            fragment.flags.is_first = true;
            fragment.flags.is_last = true;
            attach_screen_out_of_flow(&state, root, &mut fragment, &line_starts, vertical);
            for (id, unrounded) in swapped {
                *state.nodes[id].unrounded_layout_mut() = unrounded;
            }
            (layout, fragment)
        };
        debug_assert_eq!(
            fragment.offset, layout.location,
            "the screen page fragment starts at the root's own position"
        );
        // A z-indexed stacking context paints in the nearest ancestor context's layer, not in
        // layout order; arrange the whole page once its fragments are all present.
        arrange_page_stacking(self, &mut fragment);
        let mut tree = FragmentTree::new();
        tree.push_page(fragment);
        self.fragment_tree = Some(tree);
        // The root's own break plan described the v1 page sequence; the tree now carries the
        // placements paint and hit testing read.
        self.nodes[root].break_plan = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fragmentation_context_hands_out_fragmentainers_in_order() {
        let mut context = FragmentationContext::new(FragmentainerKind::Page, 100.0, 3);
        let first = context.current().expect("first page");
        assert_eq!(
            (first.index, first.block_offset, first.is_first, first.is_last),
            (0, 0.0, true, false)
        );

        context.advance();
        let second = context.current().expect("second page");
        assert_eq!(
            (second.index, second.block_offset, second.is_first, second.is_last),
            (1, 100.0, false, false)
        );

        context.advance();
        context.advance();
        assert_eq!(context.current(), None, "the sequence ends after its last page");
        assert_eq!(context.used(), 3);
    }

    #[test]
    fn a_tree_indexes_fragments_by_page_and_node() {
        let node = NodeId::default();
        let mut tree = FragmentTree::new();
        let mut page = Fragment::new(
            node,
            0,
            Point::ZERO,
            Size {
                width: 10.0,
                height: 10.0,
            },
        );
        page.children.push(Fragment::new(
            node,
            0,
            Point::ZERO,
            Size {
                width: 5.0,
                height: 5.0,
            },
        ));
        tree.push_page(page);

        assert_eq!(tree.page_count(), 1);
        assert_eq!(tree.fragments_of(0, node).count(), 1);
        assert_eq!(tree.fragments_of(1, node).count(), 0);
    }
}
