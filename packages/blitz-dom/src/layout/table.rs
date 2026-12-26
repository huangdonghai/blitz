use blitz_traits::node_id::NodeId;
use std::{collections::HashMap, ops::Range, sync::Arc};
use style::logical_geometry::WritingMode;
use style::media_queries::MediaType;
use style::properties::ComputedValues;

use atomic_refcell::AtomicRefCell;
use markup5ever::local_name;
use style::typed_om::NumericBaseType;
use style::values::computed::calc::CalcPercentageLeaf;
use style::values::computed::length_percentage::{
    CalcLengthPercentage, CalcNode, ComputedLeaf, Unpacked as UnpackedLengthPercentage,
};
use style::values::computed::table::CaptionSide;
use stylo_taffy::WritingModeExt as _;
use style::values::computed::{Length, LengthPercentage};
use style::values::generics::Optional;
use style::values::specified::box_::{DisplayInside, DisplayOutside};
use style::{
    Atom, computed_values::border_collapse::T as BorderCollapse,
    computed_values::table_layout::T as TableLayout, values::computed::BorderStyle,
};
use style_traits::values::specified::AllowedNumericType;
use taffy::{
    DetailedGridInfo, LayoutPartialTree as _, ResolveOrZero, TrackSizingFunction, style_helpers,
};

use crate::BaseDocument;
use crate::layout::LayoutPassState;

use super::damage::{CONSTRUCT_BOX, CONSTRUCT_DESCENDENT, CONSTRUCT_FC};
use super::{
    construct::{
        LayoutChildren, collect_layout_children, create_anonymous_block_node,
        queue_anonymous_inline_root,
    },
    resolve_calc_value,
};

pub struct TableTreeWrapper<'a, 'doc> {
    pub(crate) doc: &'a mut LayoutPassState<'doc>,
    pub(crate) ctx: Arc<TableContext>,
}

// Deliberately not `Clone`: `style` may hold raw pointers into `calc_values`.
#[derive(Debug)]
pub struct TableContext {
    pub style: taffy::Style<Atom>,
    pub writing_mode: WritingMode,
    pub cells: Vec<TableCell>,
    /// Absolutely positioned descendants of the table's row groups and rows (and of the
    /// table itself). They take no part in the table grid.
    pub oof_children: Vec<(NodeId, taffy::Position)>,
    pub rows: Vec<TableRow>,
    pub repeat_header_rows: Vec<u16>,
    pub repeat_footer_rows: Vec<u16>,
    pub repeat_header_height: f32,
    pub repeat_footer_height: f32,
    pub repeat_extra_height: f32,
    pub columns: Vec<TableColumn>,
    pub computed_grid_info: AtomicRefCell<Option<DetailedGridInfo<Atom>>>,
    /// Page-break data derived once from the unfragmented grid and the styles of the
    /// table's rows and cells. Invalidated with the table node's layout cache.
    pub(crate) pagination_plan: AtomicRefCell<Option<Arc<TablePaginationPlan>>>,
    /// The slice of the table's own flow contained by each multicol band.
    /// `None` until the surrounding fragmentation pass records it.
    pub fragment_slices: AtomicRefCell<Vec<TableFragmentSlice>>,
    pub border_collapse: BorderCollapse,
    /// The resolved collapsed outer border widths (CSS 2.1 §17.6.2.1), in physical
    /// sides. Zero when `border_collapse` is `Separate`.
    pub collapsed_border: taffy::Rect<f32>,
    /// Backing storage for `calc()` track sizes synthesised by the table layout code.
    /// Taffy stores calc values as raw pointers, so these must outlive the `style`.
    #[allow(dead_code)]
    calc_values: Vec<LengthPercentage>,
}

#[derive(Clone, Copy, Debug)]
pub struct TableFragmentSlice {
    pub band: usize,
    /// In the table's local flow coordinates.
    pub start: f32,
    pub end: f32,
}

// #[derive(Debug, Clone, Eq, PartialEq)]
// pub enum TableItemKind {
//     Row,
//     Cell,
// }

#[derive(Debug, Clone)]
pub struct TableCell {
    // kind: TableItemKind,
    pub node_id: NodeId,
    /// Index (into `TableContext::rows`) of the row the cell originates in
    pub row: u16,
    /// Index of the column the cell originates in
    pub column: u16,
    /// A caption occupies a grid row spanning every column.
    pub caption: bool,
    /// The caption is on the block-start side of the table.
    pub caption_top: bool,
    style: taffy::Style<Atom>,
}

/// Tracks the current column position while walking the table's cells, so that
/// cells are assigned the same columns Taffy's dense auto-placement will give them
/// (skipping columns still occupied by rowspan cells from earlier rows).
#[derive(Debug, Default)]
struct ColumnCursor {
    /// The column the next cell in the current row will be placed in
    col: u16,
    /// The total number of columns seen so far
    num_columns: u16,
    /// For each column, the number of further rows it is occupied by a rowspan cell
    rowspans: Vec<u16>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TableParent {
    Table,
    RowGroup(NodeId),
    Row,
}

impl ColumnCursor {
    fn start_row(&mut self) {
        self.col = 0;
        for remaining in self.rowspans.iter_mut() {
            *remaining = remaining.saturating_sub(1);
        }
    }

    /// Advance past occupied columns, returning the column of the next cell
    fn next_free(&mut self) -> u16 {
        while self.rowspans.get(self.col as usize).is_some_and(|r| *r > 0) {
            self.col += 1;
        }
        self.col
    }

    fn place(&mut self, colspan: u16, rowspan: u16) {
        let end = self.col + colspan;
        if self.rowspans.len() < end as usize {
            self.rowspans.resize(end as usize, 0);
        }
        for remaining in &mut self.rowspans[self.col as usize..end as usize] {
            *remaining = rowspan - 1;
        }
        self.col = end;
        self.num_columns = self.num_columns.max(end);
    }
}

#[derive(Debug, Clone)]
pub struct TableColumn {
    pub node_id: NodeId,
    /// The column group (if any) that contains the column
    pub group: Option<NodeId>,
}

#[derive(Debug, Clone)]
pub struct TableRow {
    // kind: TableItemKind,
    pub node_id: NodeId,
    /// The row group (if any) that contains the row
    pub group: Option<NodeId>,
    /// The row's specified `height`, if it is a length
    pub height: Option<f32>,
    /// Whether the row or any cell originating in it (and spanning only this row) has a
    /// specified length `height`. Such rows do not receive excess table height when there
    /// are unconstrained rows to receive it instead.
    pub is_constrained: bool,
    /// An empty grid row standing for a table box with no body rows.
    pub synthetic: bool,
}

impl TableContext {
    pub(crate) fn clear_pagination_plan(&self) {
        *self.pagination_plan.borrow_mut() = None;
    }
}

/// The used width of one border side: border widths are not adjusted for
/// border-style in computed styles, so a border with `none`/`hidden` style
/// must be treated as zero-width.
/// The writing mode the table's grid runs in (the table's own)
#[cfg_attr(not(feature = "writing-mode"), allow(unused_variables))]
fn table_wm(doc: &BaseDocument, table_root_node_id: NodeId) -> WritingMode {
    #[cfg(feature = "writing-mode")]
    {
        if doc.try_root_element().map(|root| root.id) == Some(table_root_node_id) {
            doc.root_layout_wm(table_root_node_id)
        } else {
            doc.nodes[table_root_node_id].writing_mode()
        }
    }
    #[cfg(not(feature = "writing-mode"))]
    {
        WritingMode::empty()
    }
}

/// Convert a table part's style into the table's writing mode
fn table_taffy_style(style: &ComputedValues, table_wm: WritingMode) -> taffy::Style<Atom> {
    stylo_taffy::to_taffy_style_in(style, table_wm)
}

/// A row, cell or caption keeps its physical `block-size` and `inline-size`:
/// Stylo has already resolved them to width/height, while the table grid
/// places rows along the block axis. Only the box sides need the writing-mode
/// transpose used by ordinary layout.
fn table_part_style(style: &ComputedValues, table_wm: WritingMode) -> taffy::Style<Atom> {
    let mut out = table_taffy_style(style, table_wm);
    if table_wm.is_vertical() {
        out.size = stylo_taffy::to_taffy_style(style).size;
    }
    out
}

fn caption_extent(styles: &ComputedValues, style: &taffy::Style<Atom>) -> f32 {
    use style::computed_values::line_height::T as LineHeight;

    let font = styles.get_font();
    let font_size = font.font_size.used_size.0.px();
    let content = if style.size.height.tag() == taffy::CompactLength::LENGTH_TAG {
        style.size.height.value()
    } else {
        match font.line_height {
            LineHeight::Normal => font_size * 1.2,
            LineHeight::Number(number) => font_size * number.0,
            LineHeight::Length(length) => length.0.px(),
        }
    };
    let margin = style.margin.resolve_or_zero(None, resolve_calc_value);
    let mut extent = content + margin.top + margin.bottom;
    if style.box_sizing == taffy::BoxSizing::ContentBox {
        let padding = style.padding.resolve_or_zero(None, resolve_calc_value);
        let border = style.border.resolve_or_zero(None, resolve_calc_value);
        extent += padding.top + padding.bottom + border.top + border.bottom;
    }
    extent
}

fn side_width(width: app_units::Au, style: BorderStyle) -> f32 {
    if style.none_or_hidden() {
        0.0
    } else {
        width.to_f32_px()
    }
}

/// A physical side of a table grid edge, as CSS 2.1 §17.6.2.1 names borders.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CollapsedSide {
    Top,
    Right,
    Bottom,
    Left,
}

/// The origin classes of CSS 2.1 §17.6.2.1, lowest to highest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum CollapsedOrigin {
    Table,
    ColumnGroup,
    Column,
    RowGroup,
    Row,
    Cell,
}

/// One border competing for a collapsed grid edge.
#[derive(Clone, Copy, Debug)]
struct CollapsedCandidate {
    width: f32,
    style: BorderStyle,
    origin: CollapsedOrigin,
    /// Zero for the physical before side of the edge (left/top), one for after
    /// (right/bottom).
    order: u8,
}

impl CollapsedCandidate {
    fn beats(self, other: Self, prefer_after: bool) -> bool {
        if self.style == BorderStyle::Hidden {
            return other.style != BorderStyle::Hidden;
        }
        if other.style == BorderStyle::Hidden {
            return false;
        }
        if self.width != other.width {
            return self.width > other.width;
        }
        let rank = |style| match style {
            BorderStyle::Double => 8,
            BorderStyle::Solid => 7,
            BorderStyle::Dashed => 6,
            BorderStyle::Dotted => 5,
            BorderStyle::Ridge => 4,
            BorderStyle::Outset => 3,
            BorderStyle::Groove => 2,
            BorderStyle::Inset => 1,
            BorderStyle::None => 0,
            BorderStyle::Hidden => u8::MAX,
        };
        let style = rank(self.style);
        let other_style = rank(other.style);
        if style != other_style {
            return style > other_style;
        }
        if self.origin != other.origin {
            return self.origin > other.origin;
        }
        let order = |candidate: Self| {
            if prefer_after {
                1 - candidate.order
            } else {
                candidate.order
            }
        };
        order(self) < order(other)
    }
}

/// The widths a collapsing-border table resolves for its grid edges.
///
/// The outer sides are physical CSS sides; the gaps are the widest internal
/// collapsed border along each of taffy's grid axes (columns and rows), which is
/// what the grid reserves between tracks (`gap`).
struct CollapsedBorderWidths {
    left: f32,
    right: f32,
    top: f32,
    bottom: f32,
    column_gap: f32,
    row_gap: f32,
}

fn collapsed_border_candidate(
    doc: &BaseDocument,
    node_id: NodeId,
    origin: CollapsedOrigin,
    side: CollapsedSide,
    order: u8,
) -> Option<CollapsedCandidate> {
    let styles = doc.nodes[node_id].primary_styles()?;
    let border = styles.get_border();
    let (width, style) = match side {
        CollapsedSide::Top => (border.border_top_width.clone(), border.border_top_style),
        CollapsedSide::Right => (border.border_right_width.clone(), border.border_right_style),
        CollapsedSide::Bottom => (border.border_bottom_width.clone(), border.border_bottom_style),
        CollapsedSide::Left => (border.border_left_width.clone(), border.border_left_style),
    };
    Some(CollapsedCandidate {
        width: side_width(width.0, style),
        style,
        origin,
        order,
    })
}

/// Resolve the collapsed borders of a table by CSS 2.1 §17.6.2.1.
///
/// Every grid edge segment is settled among the borders of the table, the rows,
/// row groups, columns, column groups and the two cells that meet there: `hidden`
/// suppresses the border, wider borders win, then the border-style order, then the
/// origin (cell over row over row group over column over column group over table),
/// and finally the direction (the physical before side wins, or after in RTL).
/// The layout reserves the widest segment of each outer side as the table's border
/// and the widest internal segment of each axis as the grid's gap; the paint side
/// resolves each segment for its own colour and width.
#[allow(clippy::too_many_arguments)]
fn resolve_collapsed_borders(
    doc: &BaseDocument,
    table_node: NodeId,
    rows: &[TableRow],
    columns: &[TableColumn],
    cells: &[TableCell],
    grid_columns: usize,
    wm: WritingMode,
    rtl: bool,
) -> CollapsedBorderWidths {
    let vertical = wm.is_vertical();
    let vertical_rl = vertical && wm.is_vertical_rl();

    let grid_rows = rows.len();
    let mut caption_row = vec![false; grid_rows];
    for cell in cells.iter().filter(|cell| cell.caption) {
        if let Some(flag) = caption_row.get_mut(cell.row as usize) {
            *flag = true;
        }
    }
    let real_rows: Vec<usize> = (0..grid_rows).filter(|row| !caption_row[*row]).collect();

    // Cell occupancy, including spans, so each edge segment finds the cells on
    // both of its sides (a spanned cell contributes to every segment it covers).
    let mut cell_grid = vec![None; grid_rows.saturating_mul(grid_columns)];
    for cell in cells.iter().filter(|cell| !cell.caption) {
        let span = |name| {
            doc.nodes[cell.node_id]
                .attr(name)
                .and_then(|value| value.trim().parse::<usize>().ok())
                .filter(|span| *span > 0)
                .unwrap_or(1)
        };
        let row_end = (cell.row as usize + span(local_name!("rowspan"))).min(grid_rows);
        let column_end = (cell.column as usize + span(local_name!("colspan"))).min(grid_columns);
        for row in cell.row as usize..row_end {
            for column in cell.column as usize..column_end {
                cell_grid[row * grid_columns + column] = Some(cell.node_id);
            }
        }
    }

    let push = |candidates: &mut Vec<CollapsedCandidate>,
                node_id: NodeId,
                origin: CollapsedOrigin,
                side: CollapsedSide,
                order: u8| {
        if let Some(candidate) = collapsed_border_candidate(doc, node_id, origin, side, order) {
            candidates.push(candidate);
        }
    };
    let resolve = |candidates: &[CollapsedCandidate], prefer_after: bool| -> f32 {
        if candidates
            .iter()
            .any(|candidate| candidate.style == BorderStyle::Hidden)
        {
            return 0.0;
        }
        let mut winner: Option<CollapsedCandidate> = None;
        for candidate in candidates.iter().copied() {
            if winner.is_none_or(|current| candidate.beats(current, prefer_after)) {
                winner = Some(candidate);
            }
        }
        match winner {
            Some(candidate)
                if candidate.width > 0.0 && candidate.style != BorderStyle::None =>
            {
                candidate.width
            }
            _ => 0.0,
        }
    };

    // Physical sides of a boundary along taffy's row axis and along its column
    // axis. A horizontal table stacks rows down the page (their boundaries are
    // horizontal edges to the bottom/top); a vertical table stacks them along
    // physical x, so the same boundaries are physical left/right edges.
    let row_sides = if !vertical {
        (CollapsedSide::Bottom, CollapsedSide::Top)
    } else if vertical_rl {
        (CollapsedSide::Left, CollapsedSide::Right)
    } else {
        (CollapsedSide::Right, CollapsedSide::Left)
    };
    let row_outer_start_side = if !vertical {
        CollapsedSide::Top
    } else if vertical_rl {
        CollapsedSide::Right
    } else {
        CollapsedSide::Left
    };
    let row_outer_end_side = if !vertical {
        CollapsedSide::Bottom
    } else if vertical_rl {
        CollapsedSide::Left
    } else {
        CollapsedSide::Right
    };
    let column_sides = if vertical {
        (CollapsedSide::Bottom, CollapsedSide::Top)
    } else {
        (CollapsedSide::Right, CollapsedSide::Left)
    };
    let column_outer_start_side = if vertical {
        CollapsedSide::Top
    } else {
        CollapsedSide::Left
    };
    let column_outer_end_side = if vertical {
        CollapsedSide::Bottom
    } else {
        CollapsedSide::Right
    };

    // The collapsed width of the boundary before `real_rows[boundary]` (or after
    // the last row when `boundary == real_rows.len()`), on one column segment.
    let row_boundary_width = |boundary: usize, column: usize, outer: Option<CollapsedSide>| -> f32 {
        let before_row = boundary
            .checked_sub(1)
            .and_then(|index| real_rows.get(index).copied());
        let after_row = real_rows.get(boundary).copied();
        // An edge inside one row-spanning cell is not a cell edge: no collapsed border
        // lies there.
        if let (Some(before), Some(after)) = (before_row, after_row) {
            let before_cell = cell_grid.get(before * grid_columns + column).copied().flatten();
            let after_cell = cell_grid.get(after * grid_columns + column).copied().flatten();
            if before_cell.is_some() && before_cell == after_cell {
                return 0.0;
            }
        }
        let mut candidates: Vec<CollapsedCandidate> = Vec::new();
        if let Some(row_index) = before_row {
            let row = &rows[row_index];
            push(&mut candidates, row.node_id, CollapsedOrigin::Row, row_sides.0, 0);
            if let Some(group) = row.group {
                push(&mut candidates, group, CollapsedOrigin::RowGroup, row_sides.0, 0);
            }
            if let Some(cell) = cell_grid
                .get(row_index * grid_columns + column)
                .copied()
                .flatten()
            {
                push(&mut candidates, cell, CollapsedOrigin::Cell, row_sides.0, 0);
            }
        }
        if let Some(row_index) = after_row {
            let row = &rows[row_index];
            push(&mut candidates, row.node_id, CollapsedOrigin::Row, row_sides.1, 1);
            if let Some(group) = row.group {
                push(&mut candidates, group, CollapsedOrigin::RowGroup, row_sides.1, 1);
            }
            if let Some(cell) = cell_grid
                .get(row_index * grid_columns + column)
                .copied()
                .flatten()
            {
                push(&mut candidates, cell, CollapsedOrigin::Cell, row_sides.1, 1);
            }
        }
        let edge_side = outer.unwrap_or_else(|| {
            if after_row.is_some() {
                row_sides.1
            } else {
                row_sides.0
            }
        });
        if let Some(edge_side) = outer {
            if let Some(column_node) = columns.get(column) {
                push(
                    &mut candidates,
                    column_node.node_id,
                    CollapsedOrigin::Column,
                    edge_side,
                    2,
                );
                if let Some(group) = column_node.group {
                    push(
                        &mut candidates,
                        group,
                        CollapsedOrigin::ColumnGroup,
                        edge_side,
                        2,
                    );
                }
            }
            push(&mut candidates, table_node, CollapsedOrigin::Table, edge_side, 2);
        }
        let prefer_after = matches!(edge_side, CollapsedSide::Left | CollapsedSide::Right) && rtl;
        resolve(&candidates, prefer_after)
    };

    // The same for a boundary along taffy's column axis, on one row segment.
    let column_boundary_width =
        |boundary: usize, row_index: usize, outer: Option<CollapsedSide>| -> f32 {
            let before_column = boundary.checked_sub(1);
            let after_column = (boundary < grid_columns).then_some(boundary);
            // An edge inside one column-spanning cell carries no collapsed border.
            if let (Some(before), Some(after)) = (before_column, after_column) {
                let before_cell = cell_grid.get(row_index * grid_columns + before).copied().flatten();
                let after_cell = cell_grid.get(row_index * grid_columns + after).copied().flatten();
                if before_cell.is_some() && before_cell == after_cell {
                    return 0.0;
                }
            }
            let mut candidates: Vec<CollapsedCandidate> = Vec::new();
            if let Some(column_index) = before_column {
                if let Some(column_node) = columns.get(column_index) {
                    push(
                        &mut candidates,
                        column_node.node_id,
                        CollapsedOrigin::Column,
                        column_sides.0,
                        0,
                    );
                    if let Some(group) = column_node.group {
                        push(
                            &mut candidates,
                            group,
                            CollapsedOrigin::ColumnGroup,
                            column_sides.0,
                            0,
                        );
                    }
                }
                if let Some(cell) = cell_grid
                    .get(row_index * grid_columns + column_index)
                    .copied()
                    .flatten()
                {
                    push(&mut candidates, cell, CollapsedOrigin::Cell, column_sides.0, 0);
                }
            }
            if let Some(column_index) = after_column {
                if let Some(column_node) = columns.get(column_index) {
                    push(
                        &mut candidates,
                        column_node.node_id,
                        CollapsedOrigin::Column,
                        column_sides.1,
                        1,
                    );
                    if let Some(group) = column_node.group {
                        push(
                            &mut candidates,
                            group,
                            CollapsedOrigin::ColumnGroup,
                            column_sides.1,
                            1,
                        );
                    }
                }
                if let Some(cell) = cell_grid
                    .get(row_index * grid_columns + column_index)
                    .copied()
                    .flatten()
                {
                    push(&mut candidates, cell, CollapsedOrigin::Cell, column_sides.1, 1);
                }
            }
            let edge_side = outer.unwrap_or_else(|| {
                if after_column.is_some() {
                    column_sides.1
                } else {
                    column_sides.0
                }
            });
            if let Some(edge_side) = outer {
                if let Some(row) = rows.get(row_index) {
                    push(&mut candidates, row.node_id, CollapsedOrigin::Row, edge_side, 2);
                    if let Some(group) = row.group {
                        push(&mut candidates, group, CollapsedOrigin::RowGroup, edge_side, 2);
                    }
                }
                push(&mut candidates, table_node, CollapsedOrigin::Table, edge_side, 2);
            }
            let prefer_after = matches!(edge_side, CollapsedSide::Left | CollapsedSide::Right) && rtl;
            resolve(&candidates, prefer_after)
        };

    let real_count = real_rows.len();
    let row_segments: Vec<usize> = if real_count == 0 {
        vec![0]
    } else {
        real_rows.clone()
    };
    let column_segments = grid_columns.max(1);

    // Taffy reserves one gap for every internal grid line on an axis, so the gutter can
    // only carry an internal border when every internal line on that axis has the same
    // width; a mixed set falls back to no gutter (the borders still paint, centered on the
    // shared grid line) rather than spacing lines that have no border at all.
    let uniform_gap = |widths: &[f32]| -> f32 {
        let Some(first) = widths.first().copied() else {
            return 0.0;
        };
        if widths.iter().all(|width| *width == first) {
            first
        } else {
            0.0
        }
    };

    let mut outer_row_start = 0.0f32;
    let mut outer_row_end = 0.0f32;
    let mut row_boundaries = vec![0.0f32; real_count.saturating_sub(1)];
    for column in 0..column_segments {
        outer_row_start =
            outer_row_start.max(row_boundary_width(0, column, Some(row_outer_start_side)));
        outer_row_end =
            outer_row_end.max(row_boundary_width(real_count, column, Some(row_outer_end_side)));
        for boundary in 1..real_count {
            let width = row_boundary_width(boundary, column, None);
            row_boundaries[boundary - 1] = row_boundaries[boundary - 1].max(width);
        }
    }
    let row_gap = uniform_gap(&row_boundaries);

    let mut outer_column_start = 0.0f32;
    let mut outer_column_end = 0.0f32;
    let mut column_boundaries = vec![0.0f32; grid_columns.saturating_sub(1)];
    for row_index in &row_segments {
        outer_column_start = outer_column_start.max(column_boundary_width(
            0,
            *row_index,
            Some(column_outer_start_side),
        ));
        outer_column_end = outer_column_end.max(column_boundary_width(
            grid_columns,
            *row_index,
            Some(column_outer_end_side),
        ));
        for boundary in 1..grid_columns {
            let width = column_boundary_width(boundary, *row_index, None);
            column_boundaries[boundary - 1] = column_boundaries[boundary - 1].max(width);
        }
    }
    let column_gap = uniform_gap(&column_boundaries);

    let (left, right, top, bottom) = if !vertical {
        (outer_column_start, outer_column_end, outer_row_start, outer_row_end)
    } else if vertical_rl {
        (outer_row_end, outer_row_start, outer_column_start, outer_column_end)
    } else {
        (outer_row_start, outer_row_end, outer_column_start, outer_column_end)
    };
    CollapsedBorderWidths {
        left,
        right,
        top,
        bottom,
        column_gap,
        row_gap,
    }
}

/// Build a `calc(<percent> + <length>)` track sizing function. The calc value is
/// boxed and stored in `calc_values` so that the raw pointer Taffy holds stays valid.
fn percent_plus_length(
    calc_values: &mut Vec<LengthPercentage>,
    percent: f32,
    length: f32,
) -> TrackSizingFunction {
    let node = CalcNode::Sum(
        vec![
            CalcNode::Leaf(ComputedLeaf::Percentage(CalcPercentageLeaf::new(
                percent,
                Optional::Some(NumericBaseType::Length),
            ))),
            CalcNode::Leaf(ComputedLeaf::Length(Length::new(length))),
        ]
        .into(),
    );
    let value = LengthPercentage::new_calc(node, AllowedNumericType::NonNegative);
    let dim = match value.unpack() {
        UnpackedLengthPercentage::Calc(calc) => {
            let ptr = calc as *const CalcLengthPercentage as *const ();
            // SAFETY: the pointer targets the heap allocation owned by `value`, which
            // is kept alive by `calc_values` for as long as the TableContext exists.
            unsafe { taffy::Dimension::from_raw(taffy::CompactLength::calc(ptr)) }
        }
        UnpackedLengthPercentage::Length(len) => style_helpers::length(len.px()),
        UnpackedLengthPercentage::Percentage(p) => style_helpers::percent(p.0),
    };
    calc_values.push(value);
    dim.into()
}

pub(crate) fn build_table_context(
    doc: &mut BaseDocument,
    table_root_node_id: NodeId,
) -> (TableContext, Vec<NodeId>) {
    let mut cells: Vec<TableCell> = Vec::new();
    let mut oof_children: Vec<(NodeId, taffy::Position)> = Vec::new();
    let mut rows: Vec<TableRow> = Vec::new();
    let mut row: u16;
    let mut cursor = ColumnCursor::default();

    let wm = table_wm(doc, table_root_node_id);
    let root_node = &mut doc.nodes[table_root_node_id];

    let children = std::mem::take(&mut root_node.children);

    let Some(stylo_styles) = root_node.primary_styles() else {
        panic!("Ignoring table because it has no styles");
    };

    let mut style = table_taffy_style(&stylo_styles, wm);
    style.item_is_table = true;
    // Use `dense` row-flow so that each cell scans the row from its
    // leftmost column for the first free track. Without `dense`,
    // `place_definite_secondary_axis_item` keeps a per-item secondary
    // cursor across rows, which means cells in later rows do not
    // backfill columns freed up by rowspan cells from earlier rows.
    style.grid_auto_flow = taffy::GridAutoFlow::RowDense;
    style.grid_auto_columns = Vec::new();
    style.grid_auto_rows = Vec::new();

    // The fixed table layout algorithm only applies when the table has a non-auto width
    let is_fixed = match stylo_styles.clone_table_layout() {
        TableLayout::Fixed => !style.size.width.is_auto(),
        TableLayout::Auto => false,
    };

    let border_collapse = stylo_styles.clone_border_collapse();
    let border_spacing = stylo_styles.clone_border_spacing().0;
    let rtl = stylo_styles.clone_direction() == style::computed_values::direction::T::Rtl;

    drop(stylo_styles);

    let mut columns: Vec<TableColumn> = Vec::new();
    let mut column_sizes: Vec<taffy::TrackSizingFunction> = Vec::new();
    for child_id in children.iter().copied() {
        collect_columns(doc, child_id, wm, &mut columns, &mut column_sizes);
    }
    // Percentage column widths only take effect in the fixed table layout algorithm
    if !is_fixed {
        for column in column_sizes.iter_mut() {
            if column.max.into_raw().tag() == taffy::CompactLength::PERCENT_TAG {
                *column = style_helpers::auto();
            }
        }
    }
    // Percentage widths set on first-row cells: (column index, percentage, padding + border)
    let mut percent_columns: Vec<(u16, f32, f32)> = Vec::new();
    let mut calc_values: Vec<LengthPercentage> = Vec::new();
    let mut top_captions = Vec::<(NodeId, taffy::Style<Atom>, f32)>::new();
    let mut bottom_captions = Vec::<(NodeId, taffy::Style<Atom>, f32)>::new();
    for child_id in children.iter().copied() {
        let Some(styles) = doc.nodes[child_id].primary_styles() else {
            continue;
        };
        if styles.clone_display().outside() != DisplayOutside::TableCaption {
            continue;
        }
        let style = table_part_style(&styles, wm);
        let extent = caption_extent(&styles, &style);
        if matches!(styles.clone_caption_side(), CaptionSide::Top) {
            top_captions.push((child_id, style, extent));
        } else {
            bottom_captions.push((child_id, style, extent));
        }
    }
    let caption_height: f32 = top_captions
        .iter()
        .chain(bottom_captions.iter())
        .map(|(_, _, extent)| *extent)
        .sum();
    let has_top_caption = !top_captions.is_empty();
    let has_bottom_caption = !bottom_captions.is_empty();
    let authored_height = (style.size.height.tag() == taffy::CompactLength::LENGTH_TAG)
        .then(|| style.size.height.value());
    if !wm.is_vertical() && style.size.height.tag() == taffy::CompactLength::LENGTH_TAG {
        style.size.height = style_helpers::length(style.size.height.value() + caption_height);
    }
    for (node_id, _, _) in &top_captions {
        rows.push(TableRow {
            node_id: *node_id,
            group: None,
            height: None,
            is_constrained: true,
            synthetic: false,
        });
    }
    row = top_captions.len() as u16;
    // Header row groups are laid out before other rows, and footer row groups after
    let first_header = children.iter().copied().find(|child_id| {
        doc.nodes[*child_id]
            .display_style()
            .is_some_and(|display| display.inside() == DisplayInside::TableHeaderGroup)
    });
    let first_footer = children.iter().copied().find(|child_id| {
        doc.nodes[*child_id]
            .display_style()
            .is_some_and(|display| display.inside() == DisplayInside::TableFooterGroup)
    });
    let row_group_order = |doc: &BaseDocument, child_id: NodeId| -> u8 {
        if Some(child_id) == first_header {
            return 0;
        }
        if Some(child_id) == first_footer {
            return 2;
        }
        let display = doc.nodes[child_id]
            .primary_styles()
            .map(|s| s.clone_display());
        match display.map(|d| d.inside()) {
            Some(DisplayInside::TableHeaderGroup | DisplayInside::TableFooterGroup) => 1,
            _ => 1,
        }
    };
    for order in 0..3 {
        for child_id in children.iter().copied() {
            if row_group_order(doc, child_id) != order {
                continue;
            }
            collect_table_cells(
                doc,
                child_id,
                wm,
                is_fixed,
                border_collapse,
                TableParent::Table,
                &mut row,
                &mut cursor,
                &mut cells,
                &mut oof_children,
                &mut rows,
                &mut column_sizes,
                &mut percent_columns,
            );
        }
    }
    if !wm.is_vertical()
        && caption_height > 0.0
        && !cells.iter().any(|cell| !cell.caption)
        && let Some(height) = authored_height
    {
        rows.push(TableRow {
            node_id: table_root_node_id,
            group: None,
            height: Some(height),
            is_constrained: true,
            synthetic: true,
        });
    }
    let bottom_row_start = rows.len();
    for (node_id, _, _) in &bottom_captions {
        rows.push(TableRow {
            node_id: *node_id,
            group: None,
            height: None,
            is_constrained: true,
            synthetic: false,
        });
    }
    let first_repeat_group = |inside: DisplayInside| -> Option<NodeId> {
        rows.iter().find_map(|row| {
            let group = row.group?;
            let styles = doc.nodes[group].primary_styles()?;
            let avoids = matches!(
                styles.clone_break_inside(),
                style::values::computed::BreakWithin::Avoid
                    | style::values::computed::BreakWithin::AvoidPage
                    | style::values::computed::BreakWithin::AvoidColumn
            );
            (styles.clone_display().inside() == inside
                && avoids)
            .then_some(group)
        })
    };
    let repeated_header_group = first_repeat_group(DisplayInside::TableHeaderGroup);
    let repeated_footer_group = first_repeat_group(DisplayInside::TableFooterGroup);
    let repeat_header_rows: Vec<u16> = rows
        .iter()
        .enumerate()
        .filter_map(|(index, row)| {
            row.group
                .zip(repeated_header_group)
                .is_some_and(|(group, repeated)| group == repeated)
                .then_some(index as u16)
        })
        .collect();
    let repeat_footer_rows: Vec<u16> = rows
        .iter()
        .enumerate()
        .filter_map(|(index, row)| {
            row.group
                .zip(repeated_footer_group)
                .is_some_and(|(group, repeated)| group == repeated)
                .then_some(index as u16)
        })
        .collect();
    let repeat_rows_height = |row_indices: &[u16]| -> f32 {
        row_indices
            .iter()
            .map(|row_index| {
                cells
                    .iter()
                    .filter(|cell| !cell.caption && cell.row == *row_index)
                    .filter_map(|cell| {
                        let styles = doc.nodes[cell.node_id].primary_styles()?;
                        let height = stylo_taffy::convert::dimension(&styles.clone_height());
                        Some(if height.tag() == taffy::CompactLength::LENGTH_TAG {
                            height.value()
                        } else {
                            caption_extent(&styles, &cell.style)
                        })
                    })
                    .fold(0.0, f32::max)
            })
            .sum()
    };
    let repeat_header_height = repeat_rows_height(&repeat_header_rows).round();
    let repeat_footer_height = repeat_rows_height(&repeat_footer_rows).round();
    let mut fragment_count = 1u32;
    let mut current = doc.nodes[table_root_node_id].parent;
    while let Some(parent) = current {
        let node = &doc.nodes[parent];
        if node.is_multicol_box()
            && let Some(styles) = node.primary_styles()
            && let style::values::computed::ColumnCount::Integer(count) =
                styles.get_column().column_count
        {
            fragment_count *= count.0 as u32;
        }
        current = node.parent;
    }
    // The extra height gave the v1 band plan room to repeat a header in every column the table
    // reached. A v2 page fragments the table through its break tokens (`fragment_table`) or
    // through the band cut's header reservation, both of which take the header's depth off
    // each continuation already, so the padding only lengthened the box: it pushed the last
    // body row of a column past the page and onto a later one.
    let repeat_extra_height = if repeat_header_rows.is_empty() && repeat_footer_rows.is_empty() {
        0.0
    } else if *doc.media_type() == MediaType::print() {
        0.0
    } else {
        fragment_count.saturating_sub(1) as f32
            * (repeat_header_height + repeat_footer_height).max(40.0)
    };
    let remaining_column = if is_fixed {
        style_helpers::minmax(style_helpers::length(0.0), style_helpers::fr(1.0))
    } else {
        style_helpers::auto()
    };
    // Trailing `<col>` columns which contain no cells and have no definite width
    // (i.e. would be zero-width) are dropped, so they don't add border-spacing.
    while column_sizes.len() > cursor.num_columns as usize
        && column_sizes
            .last()
            .is_some_and(|c| c.min.into_raw().tag() == taffy::CompactLength::AUTO_TAG)
    {
        column_sizes.pop();
        columns.pop();
    }
    let num_columns = cursor.num_columns.max(column_sizes.len() as u16);
    column_sizes.resize(num_columns as usize, remaining_column);
    // An auto-layout table with a definite width distributes the room left
    // after fixed and content-sized columns over its auto columns. Taffy's
    // plain `auto` tracks stop at their max-content size, leaving that room
    // unused at the table's inline end.
    if !is_fixed && style.size.width.tag() != taffy::CompactLength::AUTO_TAG {
        for column in &mut column_sizes {
            if column.min.is_auto() && column.max.is_auto() {
                *column = style_helpers::minmax(style_helpers::length(0.0), style_helpers::fr(1.0));
            }
        }
    }
    for (grid_row, (node_id, mut style, _)) in top_captions.into_iter().enumerate() {
        style.grid_column = taffy::Line {
            start: style_helpers::line(1),
            end: style_helpers::span(num_columns),
        };
        style.grid_row = taffy::Line {
            start: style_helpers::line(grid_row as i16 + 1),
            end: style_helpers::span(1),
        };
        cells.push(TableCell {
            node_id,
            row: grid_row as u16,
            column: 0,
            caption: true,
            caption_top: true,
            style,
        });
    }
    for (offset, (node_id, mut style, _)) in bottom_captions.into_iter().enumerate() {
        let grid_row = bottom_row_start + offset;
        style.grid_column = taffy::Line {
            start: style_helpers::line(1),
            end: style_helpers::span(num_columns),
        };
        style.grid_row = taffy::Line {
            start: style_helpers::line(grid_row as i16 + 1),
            end: style_helpers::span(1),
        };
        cells.push(TableCell {
            node_id,
            row: grid_row as u16,
            column: 0,
            caption: true,
            caption_top: false,
            style,
        });
    }
    if is_fixed {
        // In the fixed table layout algorithm, percentage column widths resolve against
        // the table's content width minus the horizontal border-spacing between columns,
        // whereas Taffy resolves percentage tracks against the container's inner width
        // (from which only the outer border-spacing has been removed via padding). Fold
        // the inner border-spacing into the percentage using `calc(N% - N * spacing)`.
        let spacing_x = match border_collapse {
            BorderCollapse::Separate => border_spacing.width.px(),
            BorderCollapse::Collapse => 0.0,
        };
        let inner_spacing = spacing_x * num_columns.saturating_sub(1) as f32;
        let mut percent_track = |percent: f32, extra: f32| -> TrackSizingFunction {
            let extra = extra - percent * inner_spacing;
            if extra == 0.0 {
                style_helpers::percent(percent)
            } else {
                percent_plus_length(&mut calc_values, percent, extra)
            }
        };

        for column in column_sizes.iter_mut() {
            if column.max.is_auto() {
                *column = remaining_column;
            } else if column.max.into_raw().tag() == taffy::CompactLength::PERCENT_TAG {
                *column = percent_track(column.max.into_raw().value(), 0.0);
            }
        }

        // Percentage widths on cells apply to the cell's content box, so the
        // cell's horizontal padding and border must be added to the column width.
        for (col_idx, percent, extra) in percent_columns {
            if let Some(column) = column_sizes.get_mut(col_idx as usize) {
                *column = percent_track(percent, extra);
            }
        }
    }

    style.grid_template_columns = column_sizes.into_iter().map(|dim| dim.into()).collect();
    // A row's `height` is a minimum: the row grows to fit the content of its cells.
    // Excess table height is distributed to unconstrained rows (via the stretching of
    // `auto` tracks) if there are any, and to all rows otherwise. So constrained rows
    // use a `max-content` (rather than `auto`) maximum when there are unconstrained rows.
    let has_unconstrained_rows = rows.iter().any(|row| !row.is_constrained);
    // Chrome distributes a specified table height over rows whose heights are
    // all explicit in proportion to those heights. The table height is a
    // minimum, so each track keeps its authored height as a floor and its
    // share of the remaining room as the flex maximum.
    let proportional_row_heights = style.size.height.tag() == taffy::CompactLength::LENGTH_TAG
        && !rows.is_empty()
        && rows
            .iter()
            .all(|row| row.is_constrained && row.height.is_some_and(|height| height > 0.0));
    let row_height_sum: f32 = rows.iter().filter_map(|row| row.height).sum();
    let row_height_total = style.size.height.value();
    style.grid_template_rows = rows
        .iter()
        .map(|row| {
            if proportional_row_heights {
                let height = row.height.unwrap_or(0.0);
                let share = if row_height_sum > 0.0 {
                    height * row_height_total / row_height_sum
                } else {
                    0.0
                };
                return style_helpers::minmax(
                    style_helpers::length(share),
                    style_helpers::length(share),
                );
            }
            let min = match row.height {
                Some(height) => style_helpers::length(height),
                None => style_helpers::auto(),
            };
            let max = if row.is_constrained && has_unconstrained_rows {
                style_helpers::max_content()
            } else {
                style_helpers::auto()
            };
            style_helpers::minmax(min, max)
        })
        .collect();

    let collapsed = (border_collapse == BorderCollapse::Collapse).then(|| {
        resolve_collapsed_borders(
            doc,
            table_root_node_id,
            &rows,
            &columns,
            &cells,
            num_columns as usize,
            wm,
            rtl,
        )
    });
    style.gap = match border_collapse {
        BorderCollapse::Separate => {
            // In the separated borders model, `border-spacing` also applies between
            // the table border and the outermost cells, in addition to between cells.
            let spacing_x = border_spacing.width.px();
            let spacing_y = border_spacing.height.px();
            let padding = style.padding.resolve_or_zero(None, resolve_calc_value);
            // Captions are outside the table grid: the outer border-spacing
            // separates the table border from the grid's cells, not from a
            // caption sitting on that side.
            style.padding = taffy::Rect {
                left: style_helpers::length(padding.left + spacing_x),
                right: style_helpers::length(padding.right + spacing_x),
                top: style_helpers::length(
                    padding.top + if has_top_caption { 0.0 } else { spacing_y },
                ),
                bottom: style_helpers::length(
                    padding.bottom + if has_bottom_caption { 0.0 } else { spacing_y },
                ),
            };
            taffy::Size {
                width: style_helpers::length(spacing_x),
                height: style_helpers::length(spacing_y),
            }
        }
        BorderCollapse::Collapse => {
            let collapsed = collapsed.as_ref().expect("collapsed borders are resolved");
            // In the collapsed borders model the borders are the gutters between the
            // tracks: the grid's `gap` is the widest internal collapsed border on each
            // axis. The outer borders are the table's `border` (set below).
            taffy::Size {
                width: style_helpers::length(collapsed.column_gap),
                height: style_helpers::length(collapsed.row_gap),
            }
        }
    };
    if repeat_extra_height > 0.0 {
        let padding = style.padding.resolve_or_zero(None, resolve_calc_value);
        style.padding.bottom = style_helpers::length(padding.bottom + repeat_extra_height);
    }
    if let Some(collapsed) = collapsed.as_ref() {
        // The grid's outer borders reserve their resolved collapsed width on each
        // side (in taffy's axes, like every other style field of a vertical table).
        let physical = taffy::Rect {
            left: collapsed.left,
            right: collapsed.right,
            top: collapsed.top,
            bottom: collapsed.bottom,
        };
        let border = wm.logical_rect(physical);
        style.border = taffy::Rect {
            left: style_helpers::length(border.left),
            right: style_helpers::length(border.right),
            top: style_helpers::length(border.top),
            bottom: style_helpers::length(border.bottom),
        };
    }

    let layout_children = cells
        .iter()
        .map(|cell| cell.node_id)
        .chain(oof_children.iter().map(|(node_id, _)| *node_id))
        .collect();
    let root_node = &mut doc.nodes[table_root_node_id];
    root_node.children = children;

    (
        TableContext {
            style,
            writing_mode: wm,
            cells,
            oof_children,
            rows,
            repeat_header_rows,
            repeat_footer_rows,
            repeat_header_height,
            repeat_footer_height,
            repeat_extra_height,
            columns,
            computed_grid_info: AtomicRefCell::new(None),
            pagination_plan: AtomicRefCell::new(None),
            fragment_slices: AtomicRefCell::new(Vec::new()),
            border_collapse,
            collapsed_border: collapsed
                .as_ref()
                .map(|borders| taffy::Rect {
                    left: borders.left,
                    right: borders.right,
                    top: borders.top,
                    bottom: borders.bottom,
                })
                .unwrap_or(taffy::Rect::ZERO),
            calc_values,
        },
        layout_children,
    )
}

/// Collect `<col>` elements (and `display: table-column` elements) along with their
/// widths, which take precedence over cell widths in the fixed table layout algorithm.
/// Columns without a specified width are recorded as `auto`.
fn collect_columns(
    doc: &mut BaseDocument,
    node_id: NodeId,
    wm: WritingMode,
    columns: &mut Vec<TableColumn>,
    column_sizes: &mut Vec<TrackSizingFunction>,
) {
    let node = &doc.nodes[node_id];
    if !node.is_element() {
        return;
    }
    let Some(display) = node.display_style() else {
        return;
    };
    match display.inside() {
        DisplayInside::TableColumnGroup => {
            let first_column = columns.len();
            let children = std::mem::take(&mut doc.nodes[node_id].children);
            for child_id in children.iter().copied() {
                collect_columns(doc, child_id, wm, columns, column_sizes);
            }
            doc.nodes[node_id].children = children;
            for column in &mut columns[first_column..] {
                column.group.get_or_insert(node_id);
            }
        }
        DisplayInside::TableColumn => {
            let style = table_taffy_style(&node.primary_styles().unwrap(), wm);
            let span: u16 = node
                .attr(local_name!("span"))
                .and_then(|val| val.parse::<u16>().ok())
                .map(|v| v.max(1))
                .unwrap_or(1);
            let column: TrackSizingFunction = match style.size.width.tag() {
                taffy::CompactLength::LENGTH_TAG => {
                    // A definite `max-width` clamps the column width; a zero width is treated as auto
                    let mut width = style.size.width.value();
                    if style.max_size.width.into_raw().tag() == taffy::CompactLength::LENGTH_TAG {
                        width = width.min(style.max_size.width.into_raw().value());
                    }
                    if width > 0.0 {
                        style_helpers::length(width)
                    } else {
                        style_helpers::auto()
                    }
                }
                taffy::CompactLength::PERCENT_TAG => {
                    style_helpers::percent(style.size.width.value())
                }
                // Browsers treat calc() widths on columns as auto
                _ => style_helpers::auto(),
            };
            // A definite `min-width` on a column acts as a floor on its width
            let column = match style.min_size.width.into_raw().tag() {
                taffy::CompactLength::LENGTH_TAG if column.max.is_auto() => style_helpers::minmax(
                    style_helpers::length(style.min_size.width.into_raw().value()),
                    style_helpers::auto(),
                ),
                _ => column,
            };
            for _ in 0..span {
                columns.push(TableColumn {
                    node_id,
                    group: None,
                });
                column_sizes.push(column);
            }
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_table_cells(
    doc: &mut BaseDocument,
    node_id: NodeId,
    wm: WritingMode,
    is_fixed: bool,
    border_collapse: BorderCollapse,
    parent: TableParent,
    row: &mut u16,
    cursor: &mut ColumnCursor,
    cells: &mut Vec<TableCell>,
    oof_children: &mut Vec<(NodeId, taffy::Position)>,
    rows: &mut Vec<TableRow>,
    columns: &mut Vec<TrackSizingFunction>,
    percent_columns: &mut Vec<(u16, f32, f32)>,
) {
    let node = &mut doc.nodes[node_id];

    if !node.is_element() && !node.is_anonymous() {
        return;
    }
    let Some(display) = node.display_style() else {
        #[cfg(feature = "tracing")]
        tracing::info!("Ignoring table descendent because it has no styles");
        return;
    };

    if display.outside() == DisplayOutside::None {
        node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
        return;
    }

    // Absolutely positioned boxes are out-of-flow: they are laid out by their containing
    // block rather than as part of the table grid.
    let position = node.primary_styles().unwrap().clone_position();
    if position.is_absolutely_positioned() {
        oof_children.push((node_id, stylo_taffy::convert::position(position)));
        return;
    }

    match display.inside() {
        DisplayInside::TableRowGroup
        | DisplayInside::TableHeaderGroup
        | DisplayInside::TableFooterGroup
        | DisplayInside::Contents => {
            let first_row = rows.len();
            let children = std::mem::take(&mut doc.nodes[node_id].children);
            let wraps_inline_content = children.iter().any(|child_id| {
                let child = &doc.nodes[*child_id];
                (!child.is_element() && !child.text_content().trim().is_empty())
                    || child.display_style().is_some_and(|display| {
                        display.outside() == DisplayOutside::Inline
                            && !matches!(
                                display.inside(),
                                DisplayInside::TableRow
                                    | DisplayInside::TableRowGroup
                                    | DisplayInside::TableHeaderGroup
                                    | DisplayInside::TableFooterGroup
                                    | DisplayInside::TableCell
                                    | DisplayInside::TableColumn
                                    | DisplayInside::TableColumnGroup
                            )
                    })
            });
            if wraps_inline_content {
                let anonymous = create_anonymous_block_node(doc, node_id);
                for child_id in children.iter().copied() {
                    doc.nodes[child_id].parent = Some(anonymous);
                    doc.nodes[child_id].layout_parent.set(Some(anonymous));
                    doc.nodes[anonymous].children.push(child_id);
                }
                queue_anonymous_inline_root(doc, anonymous);
                collect_table_cells(
                    doc,
                    anonymous,
                    wm,
                    is_fixed,
                    border_collapse,
                    TableParent::RowGroup(node_id),
                    row,
                    cursor,
                    cells,
                    oof_children,
                    rows,
                    columns,
                    percent_columns,
                );
                doc.nodes[node_id].children = children;
                if display.inside() != DisplayInside::Contents {
                    for row in &mut rows[first_row..] {
                        row.group.get_or_insert(node_id);
                    }
                }
                return;
            }
            for child_id in children.iter().copied() {
                doc.nodes[child_id]
                    .remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                collect_table_cells(
                    doc,
                    child_id,
                    wm,
                    is_fixed,
                    border_collapse,
                    TableParent::RowGroup(node_id),
                    row,
                    cursor,
                    cells,
                    oof_children,
                    rows,
                    columns,
                    percent_columns,
                );
            }
            doc.nodes[node_id].children = children;
            if display.inside() != DisplayInside::Contents {
                for row in &mut rows[first_row..] {
                    row.group.get_or_insert(node_id);
                }
            }
        }
        DisplayInside::TableRow => {
            node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
            *row += 1;
            cursor.start_row();

            let height = node.primary_styles().and_then(|styles| {
                let style = table_part_style(&styles, wm);
                let block = if wm.is_vertical() {
                    style.size.width
                } else {
                    style.size.height
                };
                (block.tag() == taffy::CompactLength::LENGTH_TAG).then(|| block.value())
            });
            rows.push(TableRow {
                node_id,
                group: None,
                height,
                is_constrained: height.is_some(),
                synthetic: false,
            });

            let children = std::mem::take(&mut doc.nodes[node_id].children);
            for child_id in children.iter().copied() {
                collect_table_cells(
                    doc,
                    child_id,
                    wm,
                    is_fixed,
                    border_collapse,
                    TableParent::Row,
                    row,
                    cursor,
                    cells,
                    oof_children,
                    rows,
                    columns,
                    percent_columns,
                );
            }
            doc.nodes[node_id].children = children;
        }
        DisplayInside::TableCell => {
            // node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
            let stylo_style = &node.primary_styles().unwrap();
            let colspan: u16 = node
                .attr(local_name!("colspan"))
                .and_then(|val| val.parse().ok())
                .unwrap_or(1);
            let rowspan: u16 = node
                .attr(local_name!("rowspan"))
                .and_then(|val| val.parse::<u16>().ok())
                .map(|v| v.clamp(1, 65534))
                .unwrap_or(1);
            let mut style = table_part_style(&stylo_style, wm);
            let col = cursor.next_free();

            // In the collapsed borders model the borders are laid out as gutters between
            // the cells (see the table's `gap`) rather than as part of the cells
            if border_collapse == BorderCollapse::Collapse {
                style.border = taffy::Rect::ZERO.map(style_helpers::length);
            }

            // In the fixed table layout algorithm the widths of columns are not
            // affected by cell contents, so cells must not impose a min-content
            // floor on their tracks.
            if is_fixed {
                style.min_size.width = style_helpers::length(0.0);
            }

            // Column widths from `<col>` elements take precedence over cell widths
            let col_needs_width =
                (col as usize) >= columns.len() || columns[col as usize].max.is_auto();
            if *row == 1 && col_needs_width {
                let column: TrackSizingFunction = match style.size.width.tag() {
                    taffy::CompactLength::LENGTH_TAG => {
                        let len = style.size.width.value();
                        let padding = style.padding.resolve_or_zero(None, resolve_calc_value);
                        let border = style.border.resolve_or_zero(None, resolve_calc_value);
                        match style.box_sizing {
                            taffy::BoxSizing::ContentBox => style_helpers::length(
                                len + padding.left + padding.right + border.left + border.right,
                            ),
                            taffy::BoxSizing::BorderBox => style_helpers::length(len),
                        }
                    }
                    taffy::CompactLength::PERCENT_TAG => {
                        if is_fixed {
                            let extra = match style.box_sizing {
                                taffy::BoxSizing::ContentBox => {
                                    let padding =
                                        style.padding.resolve_or_zero(None, resolve_calc_value);
                                    let border =
                                        style.border.resolve_or_zero(None, resolve_calc_value);
                                    padding.left + padding.right + border.left + border.right
                                }
                                taffy::BoxSizing::BorderBox => 0.0,
                            };
                            // Resolved in `build_table_context` once the column count is known
                            percent_columns.push((col, style.size.width.value(), extra));
                            style_helpers::percent(style.size.width.value())
                        } else {
                            style_helpers::auto()
                        }
                    }
                    taffy::CompactLength::AUTO_TAG => style_helpers::auto(),
                    // Dimension values are always length, percentage, auto or calc(),
                    // so any other tag is a calc() value. Pass it through so that
                    // Taffy resolves it against the table's inner width.
                    _ => style.size.width.into(),
                };
                if (col as usize) < columns.len() {
                    if !column.max.is_auto() {
                        columns[col as usize] = column;
                    }
                } else {
                    columns.resize(col as usize, style_helpers::auto());
                    columns.push(column);
                }
            }

            // The margin properties do not apply to table-internal elements
            style.margin = taffy::Rect::ZERO.map(style_helpers::length);

            // Let Taffy auto-place the column. Combined with
            // `grid_auto_flow: RowDense` set on the table root, each cell
            // scans from the first track in its row for a free position,
            // which makes cells automatically skip columns occupied by
            // rowspan cells from earlier rows.
            style.grid_column = taffy::Line {
                start: style_helpers::auto(),
                end: style_helpers::span(colspan),
            };
            style.grid_row = taffy::Line {
                start: style_helpers::line(*row as i16),
                end: style_helpers::span(rowspan),
            };
            let block = if wm.is_vertical() {
                style.size.width
            } else {
                style.size.height
            };
            if rowspan == 1 && block.tag() == taffy::CompactLength::LENGTH_TAG {
                if let Some(row) = rows.last_mut() {
                    row.is_constrained = true;
                }
            }

            if wm.is_vertical() {
                style.size.height = style_helpers::auto();
            } else {
                style.size.width = style_helpers::auto();
            }
            cells.push(TableCell {
                node_id,
                row: row.saturating_sub(1),
                column: col,
                caption: false,
                caption_top: false,
                style,
            });

            cursor.place(colspan, rowspan);
        }
        DisplayInside::Flow
        | DisplayInside::FlowRoot
        | DisplayInside::Flex
        | DisplayInside::Grid => {
            if node
                .display_style()
                .is_some_and(|display| display.outside() == DisplayOutside::TableCaption)
            {
                return;
            }
            // A non-table child of a table, row group or row is wrapped in an
            // anonymous table cell by CSS 2.1 §17.2.1. A row group also gets
            // an anonymous row around each such child. The child itself is
            // the grid item's layout root: it keeps its own box, background
            // and content, while the synthetic cell contributes no margin.
            let is_anonymous = node.is_anonymous();
            let mut style = {
                let Some(stylo_style) = node.primary_styles() else {
                    return;
                };
                table_part_style(&stylo_style, wm)
            };
            style.margin = taffy::Rect::ZERO.map(style_helpers::length);
            if !is_anonymous {
                let mut layout = LayoutChildren::default();
                collect_layout_children(doc, node_id, &mut layout);
                doc.nodes[node_id]
                    .layout_children
                    .replace(Some(layout.children));
                doc.nodes[node_id].anonymous_blocks = layout.anonymous_blocks;
            }
            let block = if wm.is_vertical() {
                style.size.width
            } else {
                style.size.height
            };
            let height =
                (block.tag() == taffy::CompactLength::LENGTH_TAG).then(|| block.value());

            if parent != TableParent::Row {
                *row += 1;
                cursor.start_row();
                rows.push(TableRow {
                    node_id,
                    group: match parent {
                        TableParent::RowGroup(group) => Some(group),
                        _ => None,
                    },
                    height,
                    is_constrained: height.is_some(),
                    synthetic: false,
                });
            } else if let Some(row) = rows.last_mut() {
                if row.height.is_none() {
                    row.height = height;
                    row.is_constrained = height.is_some();
                }
            }

            let col = cursor.next_free();
            style.grid_column = taffy::Line {
                start: style_helpers::auto(),
                end: style_helpers::span(1),
            };
            style.grid_row = taffy::Line {
                start: style_helpers::line(*row as i16),
                end: style_helpers::span(1),
            };
            style.size.width = style_helpers::auto();
            style.size.height = style_helpers::auto();
            cells.push(TableCell {
                node_id,
                row: row.saturating_sub(1),
                column: col,
                caption: false,
                caption_top: false,
                style,
            });
            cursor.place(1, 1);
        }
        DisplayInside::TableColumnGroup | DisplayInside::TableColumn | DisplayInside::Table => {
            node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
            //Ignore
        }
        DisplayInside::None => {
            node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
            // Ignore
        }
    }
}

pub struct RangeIter(Range<usize>);

impl Iterator for RangeIter {
    type Item = taffy::NodeId;

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(taffy::NodeId::from)
    }
}

impl taffy::TraversePartialTree for TableTreeWrapper<'_, '_> {
    type ChildIter<'a>
        = RangeIter
    where
        Self: 'a;

    #[inline(always)]
    fn child_ids(&self, _node_id: taffy::NodeId) -> Self::ChildIter<'_> {
        RangeIter(0..self.ctx.cells.len())
    }

    #[inline(always)]
    fn child_count(&self, _node_id: taffy::NodeId) -> usize {
        self.ctx.cells.len()
    }

    #[inline(always)]
    fn get_child_id(&self, _node_id: taffy::NodeId, index: usize) -> taffy::NodeId {
        index.into()
    }
}
impl taffy::TraverseTree for TableTreeWrapper<'_, '_> {}

impl taffy::LayoutPartialTree for TableTreeWrapper<'_, '_> {
    type CoreContainerStyle<'a>
        = &'a taffy::Style<Atom>
    where
        Self: 'a;

    type CustomIdent = Atom;

    fn get_core_container_style(&self, _node_id: taffy::NodeId) -> &taffy::Style<Atom> {
        &self.ctx.style
    }

    fn resolve_calc_value(&self, calc_ptr: *const (), parent_size: f32) -> f32 {
        resolve_calc_value(calc_ptr, parent_size)
    }

    fn set_unrounded_layout(&mut self, node_id: taffy::NodeId, layout: &taffy::Layout) {
        let cell = &self.ctx.cells[usize::from(node_id)];
        let node_id = crate::taffy_node_id(cell.node_id);
        let mut layout = *layout;
        if cell.caption {
            // Taffy puts the caption rows inside the table's border box. CSS
            // places them outside it: slide the caption past the border so the
            // table box and the caption meet at the border's outer edge.
            let border =
                self.ctx
                    .style
                    .border
                    .resolve_or_zero(None, resolve_calc_value);
            let wm = self.ctx.writing_mode;
            if wm.is_vertical() {
                if cell.caption_top {
                    if wm.is_vertical_lr() {
                        layout.location.x -= border.left;
                    } else {
                        layout.location.x += border.right;
                    }
                } else if wm.is_vertical_lr() {
                    layout.location.x += border.right;
                } else {
                    layout.location.x -= border.left;
                }
            } else if cell.caption_top {
                layout.location.y -= border.top;
            } else {
                layout.location.y += border.bottom;
            }
        }
        self.doc.set_unrounded_layout(node_id, &layout)
    }

    fn compute_child_layout(
        &mut self,
        node_id: taffy::NodeId,
        inputs: taffy::tree::LayoutInput,
    ) -> taffy::LayoutOutput {
        let cell = &self.ctx.cells[usize::from(node_id)];
        let node_id = crate::taffy_node_id(cell.node_id);
        if self.ctx.border_collapse != BorderCollapse::Collapse {
            return self.doc.compute_child_layout(node_id, inputs);
        }
        // A collapsing-border cell lays out without its own borders: they are the table's
        // collapsed grid borders, which the table reserves as its border and gap
        // (CSS 2.1 §17.6.2). Mark the cell for the duration of its own layout pass.
        let previous = self.doc.collapsed_cell.replace(node_id);
        let output = self.doc.compute_child_layout(node_id, inputs);
        self.doc.collapsed_cell = previous;
        output
    }
}

impl taffy::LayoutGridContainer for TableTreeWrapper<'_, '_> {
    type GridContainerStyle<'a>
        = &'a taffy::Style<Atom>
    where
        Self: 'a;

    type GridItemStyle<'a>
        = &'a taffy::Style<Atom>
    where
        Self: 'a;

    fn get_grid_container_style(&self, node_id: taffy::NodeId) -> Self::GridContainerStyle<'_> {
        self.get_core_container_style(node_id)
    }

    fn get_grid_child_style(&self, child_node_id: taffy::NodeId) -> Self::GridItemStyle<'_> {
        &self.ctx.cells[usize::from(child_node_id)].style
    }

    fn set_detailed_grid_info(
        &mut self,
        _node_id: taffy::NodeId,
        detailed_grid_info: DetailedGridInfo<Atom>,
    ) {
        *self.ctx.computed_grid_info.borrow_mut() = Some(detailed_grid_info);
    }
}

/// Cut a laid-out table into the rows that fit one fragmentainer.
///
/// Returns the fragment's border-box height and, when rows remain, the token the next
/// fragmentainer resumes at. `None` means the table fits this fragmentainer whole, or that the
/// table uses a shape this slice cannot cut (captions, rowspans, empty rows).
/// Whether the subtree asks for a forced break at its start (or end).
///
/// A forced break on a table cell, or inside its content, propagates to the table's outer
/// edges: the table moves to the next fragmentainer (or ends there) as a whole.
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
    children
        .as_ref()
        .is_some_and(|children| children.iter().any(|&child| subtree_has_forced_break(doc, child, before)))
}

/// A token that ends the parent block after the table, when a cell forces a break after it.
///
/// A forced break after a table cell (or inside its content) propagates to the table's outer
/// edge. The block algorithm already breaks after an item whose own `break-after` is forced;
/// this token does the same for a break that lives on a cell, resuming the parent's flow at
/// the child after the table. It is only produced when the table did not itself continue and
/// another in-flow sibling follows: a trailing forced break asks for no page of its own.
pub(crate) fn forced_break_after(
    doc: &BaseDocument,
    table_node: NodeId,
    height: f32,
) -> Option<taffy::BreakToken> {
    let crate::node::SpecialElementData::TableRoot(table) =
        &doc.nodes[table_node].element_data()?.special_data
    else {
        return None;
    };
    let forced_after = table
        .pagination_plan
        .borrow()
        .as_ref()
        .and_then(|plan| plan.static_plan.as_ref())
        .map(|plan| plan.has_forced_after)
        .unwrap_or_else(|| {
            table
                .cells
                .iter()
                .any(|cell| subtree_has_forced_break(doc, cell.node_id, false))
                || table
                    .rows
                    .iter()
                    .any(|row| subtree_has_forced_break(doc, row.node_id, false))
        });
    if !forced_after {
        return None;
    }
    let parent = doc.nodes[table_node].parent?;
    let parent_taffy = crate::taffy_node_id(parent);
    let children = doc.nodes[parent].layout_children.borrow();
    let children = children.as_ref()?;
    let index = children.iter().position(|&child| child == table_node)?;
    let has_following_content = children[index + 1..].iter().any(|&child| {
        let node = &doc.nodes[child];
        node.taffy_display() != taffy::Display::None && !node.is_out_of_flow()
    });
    if !has_following_content {
        return None;
    }
    let table_layout = doc.nodes[table_node].unrounded_layout();
    let parent_layout = doc.nodes[parent].unrounded_layout();
    let inset = parent_layout.border.top + parent_layout.padding.top;
    let bottom = table_layout.location.y + height;
    Some(taffy::BreakToken {
        kind: taffy::BreakTokenKind::Block,
        node: parent_taffy,
        child_index: (index + 1) as u32,
        line_index: 0,
        text_offset: 0,
        consumed_block_size: (bottom - inset).max(0.0),
        forced_break: taffy::BreakBetween::Page,
        page_name: None,
    })
}

/// Whether repeated header and footer rows fit the CSS Tables 3 §6.2 limits for a
/// fragmentainer of `container_depth`: each group may take up to one quarter of the
/// fragmentainer, and the two together must stay under half of it. Returns whether the
/// header and the footer respectively fit; an absent section has height zero.
pub(crate) fn repeated_sections_fit(
    header_height: f32,
    footer_height: f32,
    container_depth: f32,
) -> (bool, bool) {
    if !container_depth.is_finite() || container_depth <= 0.0 {
        return (false, false);
    }
    let quarter = container_depth * 0.25;
    let header_fits = header_height <= quarter + 0.5;
    let footer_fits = footer_height <= quarter + 0.5;
    if header_fits
        && footer_fits
        && header_height + footer_height > container_depth * 0.5 + 0.5
    {
        (false, false)
    } else {
        (header_fits, footer_fits)
    }
}

/// The first row of a trailing footer group that repeats on every fragment, when the
/// footer rows are the contiguous suffix of the table's rows.
pub(crate) fn repeated_footer_start(table: &TableContext) -> Option<usize> {
    let first = *table.repeat_footer_rows.iter().min()? as usize;
    let row_count = table.rows.len();
    if first >= row_count
        || table.repeat_footer_rows.len() != row_count - first
        || !(first..row_count).all(|row| table.repeat_footer_rows.contains(&(row as u16)))
    {
        return None;
    }
    Some(first)
}

/// Block-axis height of the cells in `rows`, from the logical layouts Taffy kept.
pub(crate) fn repeated_rows_height(
    doc: &BaseDocument,
    table: &TableContext,
    rows: &[u16],
) -> f32 {
    let mut top = f32::INFINITY;
    let mut bottom = f32::NEG_INFINITY;
    for cell in &table.cells {
        if rows.contains(&cell.row) {
            let layout = doc.nodes[cell.node_id].unrounded_layout();
            top = top.min(layout.location.y);
            bottom = bottom.max(layout.location.y + layout.size.height);
        }
    }
    if top.is_finite() {
        (bottom - top).max(0.0)
    } else {
        0.0
    }
}

pub(crate) fn fragment_table(
    doc: &BaseDocument,
    table: &TableContext,
    table_node: NodeId,
    full_height: f32,
    fragmentainer: taffy::Fragmentainer,
    break_token: Option<taffy::BreakToken>,
    block_margin_start: f32,
) -> Option<(f32, Option<taffy::BreakToken>)> {
    let table_taffy = crate::taffy_node_id(table_node);
    let (start_row, token_consumed) = match break_token {
        Some(token) if token.kind == taffy::BreakTokenKind::Table && token.node == table_taffy => {
            (token.child_index as usize, token.consumed_block_size)
        }
        _ => (0, 0.0),
    };
    let row_count = table.rows.len();
    // Rows taller than the fragmentainer are sliced across pages for tables whose
    // repeated header would otherwise be left alone on a page and its row overflow the
    // next one. Other page tables keep the established row-granular cut so the print
    // pairs built on it stay unchanged.
    let row_less_slicing = doc.fragmentation_v2_screen_columns
        && fragmentainer.kind == taffy::FragmentainerKind::Column;
    if row_count == 0 && !row_less_slicing {
        return None;
    }
    if row_count == 0 {
        // A table built from display: table-cell boxes has cells but no row wrappers. A
        // forced break on one of them still propagates to the table's outer edge: the whole
        // table moves to the next fragmentainer when content precedes it here.
        let cell_forced_before = table
            .cells
            .iter()
            .any(|cell| subtree_has_forced_break(doc, cell.node_id, true));
        if !fragmentainer.is_first && cell_forced_before {
            return Some((
                0.0,
                Some(taffy::BreakToken {
                    kind: taffy::BreakTokenKind::Table,
                    node: table_taffy,
                    child_index: 0,
                    line_index: 0,
                    text_offset: 0,
                    consumed_block_size: 0.0,
                    forced_break: taffy::BreakBetween::Page,
                    page_name: None,
                }),
            ));
        }
        // A table with no rows is a single box. A box taller than the fragmentainer still
        // has to show its depth on every fragment: slice it at the fragmentainer's depth and
        // resume from the consumed size, the way a box with no fragmentable content of its
        // own is cut. Without rows there is no row token to resume at, so the token carries
        // the consumed block size alone.
        let consumed = match break_token {
            Some(token)
                if token.kind == taffy::BreakTokenKind::Table && token.node == table_taffy =>
            {
                token.consumed_block_size
            }
            _ => 0.0,
        };
        let remaining = (full_height - consumed).max(0.0);
        if remaining > fragmentainer.block_size + 0.5 && fragmentainer.block_size > 0.5 {
            return Some((
                fragmentainer.block_size,
                Some(taffy::BreakToken {
                    kind: taffy::BreakTokenKind::Table,
                    node: table_taffy,
                    child_index: 0,
                    line_index: 0,
                    text_offset: 0,
                    consumed_block_size: consumed + fragmentainer.block_size,
                    forced_break: taffy::BreakBetween::Auto,
                    page_name: None,
                }),
            ));
        }
        return Some((remaining, None));
    }
    if start_row >= row_count {
        return None;
    }

    let plan = match table.pagination_plan.borrow().clone() {
        Some(plan) => plan,
        None => Arc::new(TablePaginationPlan::build(doc, table, table_node, full_height)),
    };
    let static_plan = plan.static_plan.as_ref()?;
    let geometry = TableCutGeometry::new(
        fragmentainer,
        block_margin_start,
        doc.fragmentation_v2_screen_columns,
    );
    let cut = plan.cut(static_plan, geometry, start_row, token_consumed)?;
    let token = cut.next.map(|next| taffy::BreakToken {
        kind: taffy::BreakTokenKind::Table,
        node: table_taffy,
        child_index: next.child_index,
        line_index: 0,
        text_offset: 0,
        consumed_block_size: next.consumed_block_size,
        forced_break: next.forced_break,
        page_name: None,
    });
    Some((cut.height, token))
}

/// A table's page-cut data built once from the unfragmented grid.
///
/// The static half holds geometry and style facts that are the same on every page:
/// logical row tops, row -> cell indices, forced-break positions and repeated
/// header/footer measurements. The cut map fills a chain of continuation pages for one
/// fragmentainer geometry in a single sweep, so later pages only look up their resume
/// state instead of rescanning the table.
#[derive(Debug)]
pub(crate) struct TablePaginationPlan {
    pub(crate) static_plan: Option<TableStaticPlan>,
    cuts: AtomicRefCell<HashMap<TableCutKey, TablePageCut>>,
}

/// Grid- and style-derived facts shared by every page of one table. Logical coordinates:
/// cells keep their Taffy placements, independent of the page a fragment lands on.
#[derive(Debug)]
pub(crate) struct TableStaticPlan {
    pub(crate) full_height: f32,
    pub(crate) row_count: usize,
    /// Top of each row's first cell in the table's logical block axis.
    pub(crate) row_tops: Vec<f32>,
    /// Furthest block end among each row's cells (the build path clips split rows with it).
    pub(crate) row_cell_bottoms: Vec<f32>,
    /// Indices into `TableContext::cells` for each row, preserving cell order within the row.
    pub(crate) cells_by_row: Vec<Vec<u32>>,
    /// Whether the original cell list is already ordered by row. When false, page builders
    /// sort the rows of a page by original cell index to keep paint order exact.
    pub(crate) cells_row_ordered: bool,
    pub(crate) header_cells: Vec<u32>,
    pub(crate) footer_cells: Vec<u32>,
    pub(crate) footer_start: Option<usize>,
    pub(crate) header_raw: f32,
    pub(crate) footer_raw: f32,
    /// Header height including the block-start inset and gutter, as consumed by the body.
    pub(crate) header_advance: f32,
    pub(crate) has_repeat_header: bool,
    pub(crate) table_avoids: bool,
    pub(crate) first_row_forced: bool,
    pub(crate) first_group_avoids: bool,
    pub(crate) first_group_height: f32,
    /// `next_forced_before[i]` is the first row at or after `i` whose own or a cell
    /// descendant's `break-before` is forced; `row_count` when there is none.
    pub(crate) next_forced_before: Vec<usize>,
    pub(crate) has_forced_after: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct TableCutGeometry {
    is_page: bool,
    is_column: bool,
    is_first: bool,
    screen_columns: bool,
    block_size: u32,
    full_block_size: u32,
    block_margin_start: u32,
}

type TableCutKey = (TableCutGeometry, usize, u32);

#[derive(Clone, Copy, Debug)]
struct TablePageCut {
    height: f32,
    next: Option<TableNextCut>,
}

#[derive(Clone, Copy, Debug)]
struct TableNextCut {
    child_index: u32,
    consumed_block_size: f32,
    forced_break: taffy::BreakBetween,
}

const MAX_TABLE_PLAN_PAGES: usize = 4096;

impl TableCutGeometry {
    fn new(
        fragmentainer: taffy::Fragmentainer,
        block_margin_start: f32,
        screen_columns: bool,
    ) -> Self {
        Self {
            is_page: fragmentainer.kind == taffy::FragmentainerKind::Page,
            is_column: fragmentainer.kind == taffy::FragmentainerKind::Column,
            is_first: fragmentainer.is_first,
            screen_columns,
            block_size: fragmentainer.block_size.to_bits(),
            full_block_size: fragmentainer.full_block_size.to_bits(),
            block_margin_start: block_margin_start.to_bits(),
        }
    }
}

impl TablePaginationPlan {
    pub(crate) fn build(
        doc: &BaseDocument,
        table: &TableContext,
        table_node: NodeId,
        full_height: f32,
    ) -> Self {
        let static_plan = Self::build_static(doc, table, table_node, full_height);
        Self {
            static_plan,
            cuts: AtomicRefCell::new(HashMap::new()),
        }
    }

    fn build_static(
        doc: &BaseDocument,
        table: &TableContext,
        table_node: NodeId,
        full_height: f32,
    ) -> Option<TableStaticPlan> {
        let row_count = table.rows.len();
        if row_count == 0 {
            return None;
        }

        // A rowspan cell's geometry can be redistributed across rows; the granular page
        // cutter does not handle that case (and its caller expects no table fragment plan).
        let mut row_tops = vec![f32::INFINITY; row_count];
        let mut row_cell_bottoms = vec![f32::NEG_INFINITY; row_count];
        for cell in &table.cells {
            if doc.nodes[cell.node_id]
                .attr(local_name!("rowspan"))
                .and_then(|value| value.trim().parse::<u16>().ok())
                .is_some_and(|span| span != 1)
            {
                return None;
            }
            let layout = doc.nodes[cell.node_id].unrounded_layout();
            let row = cell.row as usize;
            if row >= row_count {
                return None;
            }
            row_tops[row] = row_tops[row].min(layout.location.y);
            row_cell_bottoms[row] =
                row_cell_bottoms[row].max(layout.location.y + layout.size.height);
        }
        if row_tops.iter().any(|top| !top.is_finite()) {
            return None;
        }

        let mut cells_by_row = vec![Vec::new(); row_count];
        for (index, cell) in table.cells.iter().enumerate() {
            cells_by_row[cell.row as usize].push(index as u32);
        }
        let cells_row_ordered = table
            .cells
            .windows(2)
            .all(|pair| pair[0].row <= pair[1].row);

        let header_rows = &table.repeat_header_rows;
        let footer_rows = &table.repeat_footer_rows;
        let footer_start = repeated_footer_start(table);
        let has_repeat_header = !header_rows.is_empty();
        let mut header_cells = Vec::new();
        let mut footer_cells = Vec::new();
        let mut header_top = f32::INFINITY;
        let mut header_bottom = f32::NEG_INFINITY;
        let mut footer_top = f32::INFINITY;
        let mut footer_bottom = f32::NEG_INFINITY;
        for (index, cell) in table.cells.iter().enumerate() {
            let layout = doc.nodes[cell.node_id].unrounded_layout();
            if header_rows.contains(&cell.row) {
                header_cells.push(index as u32);
                header_top = header_top.min(layout.location.y);
                header_bottom = header_bottom.max(layout.location.y + layout.size.height);
            }
            if let Some(footer_start) = footer_start {
                if cell.row as usize >= footer_start {
                    footer_cells.push(index as u32);
                }
                if footer_rows.contains(&cell.row) {
                    footer_top = footer_top.min(layout.location.y);
                    footer_bottom =
                        footer_bottom.max(layout.location.y + layout.size.height);
                }
            }
        }
        let repeated_rows_height = |top: f32, bottom: f32| -> f32 {
            if top.is_finite() {
                (bottom - top).max(0.0)
            } else {
                0.0
            }
        };
        let header_raw = repeated_rows_height(header_top, header_bottom);
        let footer_raw = if footer_start.is_some() {
            repeated_rows_height(footer_top, footer_bottom)
        } else {
            0.0
        };
        let last_header = header_rows
            .iter()
            .copied()
            .max()
            .unwrap_or(0) as usize;
        let header_advance = if has_repeat_header {
            if last_header + 1 < row_count && row_tops[last_header + 1].is_finite() {
                row_tops[last_header + 1].max(header_raw)
            } else {
                header_raw
            }
        } else {
            header_raw
        };

        let avoids = |node: NodeId| {
            doc.nodes[node].primary_styles().is_some_and(|styles| {
                matches!(
                    styles.clone_break_inside(),
                    style::values::computed::BreakWithin::Avoid
                        | style::values::computed::BreakWithin::AvoidPage
                )
            })
        };
        let row_forces_before = |node: NodeId| {
            doc.nodes[node].primary_styles().is_some_and(|styles| {
                matches!(
                    styles.clone_break_before(),
                    style::values::computed::BreakBetween::Always
                        | style::values::computed::BreakBetween::Page
                        | style::values::computed::BreakBetween::Left
                        | style::values::computed::BreakBetween::Right
                        | style::values::computed::BreakBetween::Column
                        | style::values::computed::BreakBetween::Region
                )
            })
        };
        let table_avoids = avoids(table_node);
        let first_row_forced = table
            .rows
            .first()
            .is_some_and(|row| row_forces_before(row.node_id))
            || table
                .cells
                .iter()
                .any(|cell| subtree_has_forced_break(doc, cell.node_id, true));
        let first_group = table.rows.first().and_then(|row| row.group);
        let mut first_group_last = 0usize;
        while first_group.is_some()
            && first_group_last + 1 < row_count
            && table.rows[first_group_last + 1].group == first_group
        {
            first_group_last += 1;
        }
        let first_group_has_forced = (1..=first_group_last)
            .any(|row| row_forces_before(table.rows[row].node_id));
        let first_group_avoids = first_group.is_some_and(avoids) && !first_group_has_forced;
        let first_group_height = if first_group.is_some() {
            let bottom = if first_group_last + 1 < row_count {
                row_tops[first_group_last + 1]
            } else {
                full_height
            };
            (bottom - row_tops[0]).max(0.0)
        } else {
            0.0
        };

        let mut next_forced_before = vec![row_count; row_count + 1];
        let mut nearest_for_forced = row_count;
        for row in (0..row_count).rev() {
            let forced = row_forces_before(table.rows[row].node_id)
                || cells_by_row[row].iter().any(|&index| {
                    subtree_has_forced_break(
                        doc,
                        table.cells[index as usize].node_id,
                        true,
                    )
                });
            if forced {
                nearest_for_forced = row;
            }
            next_forced_before[row] = nearest_for_forced;
        }
        let has_forced_after = table
            .cells
            .iter()
            .any(|cell| subtree_has_forced_break(doc, cell.node_id, false));
        let has_forced_after = has_forced_after
            || table
                .rows
                .iter()
                .any(|row| subtree_has_forced_break(doc, row.node_id, false));

        Some(TableStaticPlan {
            full_height,
            row_count,
            row_tops,
            row_cell_bottoms,
            cells_by_row,
            cells_row_ordered,
            header_cells,
            footer_cells,
            footer_start,
            header_raw,
            footer_raw,
            header_advance,
            has_repeat_header,
            table_avoids,
            first_row_forced,
            first_group_avoids,
            first_group_height,
            next_forced_before,
            has_forced_after,
        })
    }

    /// The table's registered pagination plan, if it has one.
    pub(crate) fn for_table(table: &TableContext) -> Option<Arc<TablePaginationPlan>> {
        table.pagination_plan.borrow().clone()
    }

    fn cut(
        &self,
        plan: &TableStaticPlan,
        geometry: TableCutGeometry,
        start_row: usize,
        token_consumed: f32,
    ) -> Option<TablePageCut> {
        let initial_key = (geometry, start_row, token_consumed.to_bits());
        if let Some(cut) = self.cuts.borrow().get(&initial_key) {
            return Some(*cut);
        }
        let mut cuts = self.cuts.borrow_mut();
        let mut row = start_row;
        let mut consumed = token_consumed;
        for _ in 0..MAX_TABLE_PLAN_PAGES {
            let key = (geometry, row, consumed.to_bits());
            if cuts.contains_key(&key) {
                break;
            }
            let Some(cut) = Self::compute_cut(plan, geometry, row, consumed) else {
                break;
            };
            cuts.insert(key, cut);
            match cut.next {
                Some(next) => {
                    let next_row = next.child_index as usize;
                    let next_consumed = next.consumed_block_size;
                    if next_row == row && next_consumed.to_bits() == consumed.to_bits() {
                        break;
                    }
                    row = next_row;
                    consumed = next_consumed;
                }
                None => break,
            }
        }
        cuts.get(&initial_key).copied()
    }

    fn compute_cut(
        plan: &TableStaticPlan,
        geometry: TableCutGeometry,
        start_row: usize,
        token_consumed: f32,
    ) -> Option<TablePageCut> {
        let row_count = plan.row_count;
        if start_row >= row_count {
            return None;
        }
        let is_first = geometry.is_first;
        let block_size = f32::from_bits(geometry.block_size);
        let full_block_size = f32::from_bits(geometry.full_block_size);
        let block_margin_start = f32::from_bits(geometry.block_margin_start);
        let is_page = geometry.is_page;
        let starts_here = start_row == 0 && token_consumed <= 0.5;
        let available_block_size = if is_page && starts_here {
            (block_size - block_margin_start).max(0.0)
        } else {
            block_size
        };
        let row_less_slicing = geometry.screen_columns && geometry.is_column;
        let slices_rows = row_less_slicing || (is_page && plan.has_repeat_header);
        let row_top = |row: usize| -> f32 { plan.row_tops[row] };
        let row_bottom = |row: usize| -> f32 {
            if row + 1 < row_count {
                plan.row_tops[row + 1]
            } else {
                plan.full_height.max(plan.row_tops[row])
            }
        };

        let carry_to_next_page = !is_first
            && start_row == 0
            && (plan.first_row_forced
                || (plan.table_avoids && plan.full_height > available_block_size + 0.5)
                || (plan.first_group_avoids && plan.first_group_height > block_size + 0.5));
        if carry_to_next_page {
            return Some(TablePageCut {
                height: 0.0,
                next: Some(TableNextCut {
                    child_index: 0,
                    consumed_block_size: 0.0,
                    forced_break: taffy::BreakBetween::Page,
                }),
            });
        }

        let footer_candidate = if is_page { plan.footer_start } else { None };
        let header_present = start_row > 0 && plan.has_repeat_header;
        let header_raw = if header_present {
            plan.header_raw
        } else {
            0.0
        };
        let footer_raw = if footer_candidate.is_some() {
            plan.footer_raw
        } else {
            0.0
        };
        let (header_fits, footer_fits) =
            repeated_sections_fit(header_raw, footer_raw, block_size);
        let header_height = if header_present && header_fits {
            plan.header_advance
        } else {
            0.0
        };
        let footer_repeats = footer_candidate.is_some() && footer_fits;
        let footer_height = if footer_repeats { footer_raw } else { 0.0 };
        let footer_start = if footer_repeats { footer_candidate } else { None };
        let body_end = footer_start.unwrap_or(row_count);

        // Forced breaks between rows end the page before the forced row. The first forced
        // row after the resume point comes from the precomputed row index.
        let forced_row = plan.next_forced_before[start_row + 1];
        if forced_row < body_end {
            let cut = row_top(forced_row);
            let height = header_height + footer_height + cut - row_top(start_row);
            return Some(TablePageCut {
                height,
                next: Some(TableNextCut {
                    child_index: forced_row as u32,
                    consumed_block_size: cut,
                    forced_break: taffy::BreakBetween::Page,
                }),
            });
        }

        if !slices_rows {
            // Row-granular cut: a row that does not fit moves whole; a row that starts the
            // fragmentainer overflows rather than splitting.
            let content_depth = (available_block_size - header_height - footer_height).max(0.0);
            let mut end_row = start_row;
            while end_row < body_end {
                let bottom = row_bottom(end_row);
                let height = if start_row == 0 {
                    bottom
                } else {
                    bottom - row_top(start_row)
                };
                if height > content_depth + 0.5 {
                    if end_row == start_row && start_row == 0 && !is_first {
                        return Some(TablePageCut {
                            height: 0.0,
                            next: Some(TableNextCut {
                                child_index: 0,
                                consumed_block_size: 0.0,
                                forced_break: taffy::BreakBetween::Auto,
                            }),
                        });
                    }
                    if end_row > start_row {
                        break;
                    }
                }
                end_row += 1;
            }
            if end_row >= body_end {
                let body_height = if footer_start.is_some() {
                    if start_row == 0 {
                        row_top(body_end) - row_top(0)
                    } else {
                        row_top(body_end) - row_top(start_row)
                    }
                } else if start_row == 0 {
                    plan.full_height
                } else {
                    plan.full_height - row_top(start_row)
                };
                let height = header_height + body_height + footer_height;
                return Some(TablePageCut { height, next: None });
            }
            let height =
                header_height + row_top(end_row) - row_top(start_row) + footer_height;
            return Some(TablePageCut {
                height,
                next: Some(TableNextCut {
                    child_index: end_row as u32,
                    consumed_block_size: row_top(end_row),
                    forced_break: taffy::BreakBetween::Auto,
                }),
            });
        }

        // Where this fragment's content starts in the table's flow: the border box for the
        // first fragment and the resumed row for a continuation. A token consumed past the
        // resumed row's top is a cut inside that row.
        let content_start = if start_row == 0 {
            0.0
        } else {
            row_top(start_row)
        };
        let resumed = (token_consumed - content_start).max(0.0);
        let content_depth = (available_block_size - header_height - footer_height).max(0.0);
        let limit = content_start + resumed + content_depth;
        let mut end_row = start_row;
        while end_row < body_end && row_bottom(end_row) <= limit + 0.5 {
            end_row += 1;
        }
        if end_row >= body_end {
            let body_end_offset = if footer_start.is_some() {
                row_top(body_end)
            } else {
                plan.full_height
            };
            let height = header_height
                + (body_end_offset - content_start - resumed).max(0.0)
                + footer_height;
            return Some(TablePageCut { height, next: None });
        }
        let row_height = row_bottom(end_row) - row_top(end_row);
        let full_available = if is_page && starts_here {
            (full_block_size - block_margin_start).max(0.0)
        } else {
            full_block_size
        };
        let fits_one = row_height <= full_available + 0.5;
        let (child_index, cut) = if end_row > start_row && fits_one {
            (end_row, row_top(end_row))
        } else if end_row > start_row {
            (end_row, limit)
        } else if resumed > 0.5 {
            (start_row, limit)
        } else if !fits_one {
            (start_row, limit)
        } else if block_size < full_block_size - 0.5 {
            (start_row, content_start)
        } else {
            (start_row, limit)
        };
        let height =
            header_height + (cut - content_start - resumed).max(0.0) + footer_height;
        Some(TablePageCut {
            height,
            next: Some(TableNextCut {
                child_index: child_index as u32,
                consumed_block_size: cut,
                forced_break: taffy::BreakBetween::Auto,
            }),
        })
    }
}
