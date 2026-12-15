use blitz_traits::node_id::NodeId;
use std::{ops::Range, sync::Arc};
use style::logical_geometry::WritingMode;
use style::media_queries::MediaType;
use style::properties::ComputedValues;

use atomic_refcell::AtomicRefCell;
use markup5ever::local_name;
use style::properties::style_structs::Border;
use style::servo_arc::Arc as ServoArc;
use style::typed_om::NumericBaseType;
use style::values::computed::calc::CalcPercentageLeaf;
use style::values::computed::length_percentage::{
    CalcLengthPercentage, CalcNode, ComputedLeaf, Unpacked as UnpackedLengthPercentage,
};
use style::values::computed::table::CaptionSide;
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
    /// The slice of the table's own flow contained by each multicol band.
    /// `None` until the surrounding fragmentation pass records it.
    pub fragment_slices: AtomicRefCell<Vec<TableFragmentSlice>>,
    pub border_style: Option<ServoArc<Border>>,
    pub border_collapse: BorderCollapse,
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
    let mut first_cell_border: Option<ServoArc<Border>> = None;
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
                &mut first_cell_border,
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
        BorderCollapse::Collapse => first_cell_border
            .as_ref()
            .map(|border| {
                let x = side_width(border.border_left_width.0, border.border_left_style).max(
                    side_width(border.border_right_width.0, border.border_right_style),
                );
                let y = side_width(border.border_top_width.0, border.border_top_style).max(
                    side_width(border.border_bottom_width.0, border.border_bottom_style),
                );
                taffy::Size {
                    width: style_helpers::length(x),
                    height: style_helpers::length(y),
                }
            })
            .unwrap_or(taffy::Size::ZERO.map(style_helpers::length)),
    };
    if repeat_extra_height > 0.0 {
        let padding = style.padding.resolve_or_zero(None, resolve_calc_value);
        style.padding.bottom = style_helpers::length(padding.bottom + repeat_extra_height);
    }
    if border_collapse == BorderCollapse::Collapse {
        style.border = taffy::Rect {
            left: style.gap.width,
            right: style.gap.width,
            top: style.gap.height,
            bottom: style.gap.height,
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
            fragment_slices: AtomicRefCell::new(Vec::new()),
            border_collapse,
            border_style: first_cell_border,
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
    first_cell_border: &mut Option<ServoArc<Border>>,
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
                    first_cell_border,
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
                    first_cell_border,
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
                    first_cell_border,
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

            if first_cell_border.is_none() {
                *first_cell_border = Some(stylo_style.clone_border());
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
        self.doc.compute_child_layout(node_id, inputs)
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
        .cells
        .iter()
        .any(|cell| subtree_has_forced_break(doc, cell.node_id, false))
        || table
            .rows
            .iter()
            .any(|row| subtree_has_forced_break(doc, row.node_id, false));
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
    let starts_here = start_row == 0 && token_consumed <= 0.5;
    // A page fragment's block-start margin is paid before its border box; the parent
    // block layout offsets the box by that margin, so the border box must fit in what
    // the page has left after it.
    let available_block_size = if fragmentainer.kind == taffy::FragmentainerKind::Page
        && starts_here
    {
        (fragmentainer.block_size - block_margin_start).max(0.0)
    } else {
        fragmentainer.block_size
    };
    let row_count = table.rows.len();
    // Rows taller than the fragmentainer are sliced across pages for tables whose
    // repeated header would otherwise be left alone on a page and its row overflow the
    // next one. Other page tables keep the established row-granular cut so the print
    // pairs built on it stay unchanged.
    let row_less_slicing = doc.fragmentation_v2_screen_columns
        && fragmentainer.kind == taffy::FragmentainerKind::Column;
    let slices_rows = row_less_slicing
        || (fragmentainer.kind == taffy::FragmentainerKind::Page
            && !table.repeat_header_rows.is_empty());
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

    // The cell locations are relative to the table's border box and already carry the table's
    // insets. A row starts where its first cell starts.
    let mut row_top = vec![f32::INFINITY; row_count];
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
        row_top[row] = row_top[row].min(layout.location.y);
    }
    if row_top.iter().any(|top| !top.is_finite()) {
        return None;
    }

    // A table or row group that asks not to be broken inside moves to the next page when it
    // does not fit the room left here; it is sliced there if it is taller than a page. The
    // first row's forced break-before moves the whole table the same way.
    let table_avoids = doc.nodes[table_node].primary_styles().is_some_and(|styles| {
        matches!(
            styles.clone_break_inside(),
            style::values::computed::BreakWithin::Avoid
                | style::values::computed::BreakWithin::AvoidPage
        )
    });
    let avoids = |node: NodeId| {
        doc.nodes[node].primary_styles().is_some_and(|styles| {
            matches!(
                styles.clone_break_inside(),
                style::values::computed::BreakWithin::Avoid
                    | style::values::computed::BreakWithin::AvoidPage
            )
        })
    };
    let first_row_forced = start_row == 0
        && (table.rows.first().is_some_and(|row| {
            doc.nodes[row.node_id].primary_styles().is_some_and(|styles| {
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
        }) || table
            .cells
            .iter()
            .any(|cell| subtree_has_forced_break(doc, cell.node_id, true)));
    let first_group = table.rows.first().and_then(|row| row.group);
    let mut first_group_last = 0usize;
    while first_group.is_some()
        && first_group_last + 1 < row_count
        && table.rows[first_group_last + 1].group == first_group
    {
        first_group_last += 1;
    }
    // A forced break between the group's rows overrides its avoid: the group is allowed to
    // split there (rowgroup-page-break-inside-avoid-8's `.bb` row).
    let first_group_has_forced = (1..=first_group_last).any(|row| {
        doc.nodes[table.rows[row].node_id]
            .primary_styles()
            .is_some_and(|styles| {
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
    });
    let first_group_avoids = first_group.is_some_and(avoids) && !first_group_has_forced;
    let first_group_height = if first_group.is_some() {
        let bottom = if first_group_last + 1 < row_count {
            row_top[first_group_last + 1]
        } else {
            full_height
        };
        (bottom - row_top[0]).max(0.0)
    } else {
        0.0
    };
    let carry_to_next_page = !fragmentainer.is_first
        && start_row == 0
        && (first_row_forced
            || (table_avoids && full_height > available_block_size + 0.5)
            || (first_group_avoids && first_group_height > fragmentainer.block_size + 0.5));
    if carry_to_next_page {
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

    // A continuation repeats the table's header rows at the top and every page repeats
    // its footer rows at the bottom when they avoid breaking inside and fit the
    // section-height budget. Their heights come off the fragmentainer before the body
    // rows are fitted.
    let footer_start = if fragmentainer.kind == taffy::FragmentainerKind::Page {
        repeated_footer_start(table)
    } else {
        None
    };
    let header_present = start_row > 0 && !table.repeat_header_rows.is_empty();
    let header_raw = if header_present {
        repeated_rows_height(doc, table, &table.repeat_header_rows)
    } else {
        0.0
    };
    let footer_raw = if footer_start.is_some() {
        repeated_rows_height(doc, table, &table.repeat_footer_rows)
    } else {
        0.0
    };
    let (header_fits, footer_fits) =
        repeated_sections_fit(header_raw, footer_raw, fragmentainer.block_size);
    // A repeated header keeps the table's block-start inset before it and the gutter
    // between it and the body; the body continues after the header's original row end.
    let header_height = if header_present && header_fits {
        let last_header = table
            .repeat_header_rows
            .iter()
            .copied()
            .max()
            .unwrap_or(0) as usize;
        if last_header + 1 < row_count && row_top[last_header + 1].is_finite() {
            row_top[last_header + 1].max(header_raw)
        } else {
            header_raw
        }
    } else {
        0.0
    };
    let footer_repeats = footer_start.is_some() && footer_fits;
    let footer_height = if footer_repeats { footer_raw } else { 0.0 };
    let footer_start = if footer_repeats { footer_start } else { None };
    let body_end = footer_start.unwrap_or(row_count);
    // A forced break between rows is taken even when the next row would fit: the author asked
    // for the page to end there (table-page-break-inside-avoid-5's `tr { break-before }`).
    for row in (start_row + 1)..body_end {
        let node = &doc.nodes[table.rows[row].node_id];
        let forced = node.primary_styles().is_some_and(|styles| {
            matches!(
                styles.clone_break_before(),
                style::values::computed::BreakBetween::Always
                    | style::values::computed::BreakBetween::Page
                    | style::values::computed::BreakBetween::Left
                    | style::values::computed::BreakBetween::Right
                    | style::values::computed::BreakBetween::Column
                    | style::values::computed::BreakBetween::Region
            )
        });
        let forced = forced
            || table
                .cells
                .iter()
                .filter(|cell| cell.row as usize == row)
                .any(|cell| subtree_has_forced_break(doc, cell.node_id, true));
        if forced {
            let cut = row_top[row];
            let height = header_height + footer_height + cut - row_top[start_row];
            return Some((
                height,
                Some(taffy::BreakToken {
                    kind: taffy::BreakTokenKind::Table,
                    node: table_taffy,
                    child_index: row as u32,
                    line_index: 0,
                    text_offset: 0,
                    consumed_block_size: cut,
                    forced_break: taffy::BreakBetween::Page,
                    page_name: None,
                }),
            ));
        }
    }
    if !slices_rows {
        // The established row-granular cut: a row that does not fit the room left moves to
        // the next fragmentainer; a row that starts the fragmentainer is placed whole and
        // overflows it rather than being split.
        let content_depth = (available_block_size - header_height - footer_height).max(0.0);
        let mut end_row = start_row;
        while end_row < body_end {
            let bottom = if end_row + 1 < row_count {
                row_top[end_row + 1]
            } else {
                full_height.max(row_top[end_row])
            };
            let height = if start_row == 0 {
                bottom
            } else {
                bottom - row_top[start_row]
            };
            if height > content_depth + 0.5 {
                if end_row == start_row && start_row == 0 && !fragmentainer.is_first {
                    // The table's first row fits a page but not the room left on this page:
                    // move the whole table to the next page. A zero-size token with no
                    // consumed depth is the block layout's signal to carry the box over.
                    return Some((
                        0.0,
                        Some(taffy::BreakToken {
                            kind: taffy::BreakTokenKind::Table,
                            node: table_taffy,
                            child_index: 0,
                            line_index: 0,
                            text_offset: 0,
                            consumed_block_size: 0.0,
                            forced_break: taffy::BreakBetween::Auto,
                            page_name: None,
                        }),
                    ));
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
                    row_top[body_end] - row_top[0]
                } else {
                    row_top[body_end] - row_top[start_row]
                }
            } else if start_row == 0 {
                full_height
            } else {
                full_height - row_top[start_row]
            };
            let height = header_height + body_height + footer_height;
            return Some((height, None));
        }
        let height = header_height + row_top[end_row] - row_top[start_row] + footer_height;
        return Some((
            height,
            Some(taffy::BreakToken {
                kind: taffy::BreakTokenKind::Table,
                node: table_taffy,
                child_index: end_row as u32,
                line_index: 0,
                text_offset: 0,
                consumed_block_size: row_top[end_row],
                forced_break: taffy::BreakBetween::Auto,
                page_name: None,
            }),
        ));
    }
    // Where this fragment's content starts in the table's flow: the border box for the first
    // fragment and the resumed row for a continuation. A token whose consumed size is past the
    // resumed row's top is a cut inside that row, and `resumed` is the part already shown.
    let content_start = if start_row == 0 { 0.0 } else { row_top[start_row] };
    let resumed = match break_token {
        Some(token)
            if token.kind == taffy::BreakTokenKind::Table && token.node == table_taffy =>
        {
            (token.consumed_block_size - content_start).max(0.0)
        }
        _ => 0.0,
    };
    let content_depth =
        (available_block_size - header_height - footer_height).max(0.0);
    let limit = content_start + resumed + content_depth;
    let row_bottom = |row: usize| -> f32 {
        // Fit the row's whole block extent, not only its top: the last row has no following
        // top to stand in for its bottom.
        if row + 1 < row_count {
            row_top[row + 1]
        } else {
            full_height.max(row_top[row])
        }
    };
    let mut end_row = start_row;
    while end_row < body_end && row_bottom(end_row) <= limit + 0.5 {
        end_row += 1;
    }
    if end_row >= body_end {
        // The first fragment starts at the table's border box, so it keeps the table's
        // top insets as well as its bottom ones; a continuation starts where the previous
        // fragment stopped and only reaches from there to the table's end. A repeated
        // footer sits after the body rows, outside the body depth accounted above.
        let body_end = if footer_start.is_some() {
            row_top[body_end]
        } else {
            full_height
        };
        let height = header_height
            + (body_end - content_start - resumed).max(0.0)
            + footer_height;
        return Some((height, None));
    }
    // The row at `end_row` does not fit the depth left here. A row that fits one whole
    // fragmentainer moves to the next one whole; a row taller than a fragmentainer is split
    // at the depth left here, so its content starts in this fragmentainer and continues in
    // the next. A row already split in two continues where it stopped.
    let row_height = row_bottom(end_row) - row_top[end_row];
    let full_available = if fragmentainer.kind == taffy::FragmentainerKind::Page
        && starts_here
    {
        (fragmentainer.full_block_size - block_margin_start).max(0.0)
    } else {
        fragmentainer.full_block_size
    };
    let fits_one = row_height <= full_available + 0.5;
    let (child_index, cut) = if end_row > start_row && fits_one {
        // It fits a fragmentainer but not the room left: move it whole.
        (end_row, row_top[end_row])
    } else if end_row > start_row {
        // Taller than a fragmentainer: split it at the depth left.
        (end_row, limit)
    } else if resumed > 0.5 {
        // A split row continues; show its rest up to the limit.
        (start_row, limit)
    } else if !fits_one {
        // The first row this fragment holds is taller than a fragmentainer: split it.
        (start_row, limit)
    } else if fragmentainer.block_size < fragmentainer.full_block_size - 0.5 {
        // It fits one fragmentainer but not the room left here: move it whole.
        (start_row, content_start)
    } else {
        // It fits the fragmentainer but not under the repeated header rows: split it.
        (start_row, limit)
    };
    let height =
        header_height + (cut - content_start - resumed).max(0.0) + footer_height;
    let token = taffy::BreakToken {
        kind: taffy::BreakTokenKind::Table,
        node: table_taffy,
        child_index: child_index as u32,
        line_index: 0,
        text_offset: 0,
        consumed_block_size: cut,
        forced_break: taffy::BreakBetween::Auto,
        page_name: None,
    };
    Some((height, Some(token)))
}
