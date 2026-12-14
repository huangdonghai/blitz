//! Multi-column layout: a container that fragments its content into columns.
//!
//! The columns are fragmentainers in a sequence of their own. The container's flow is measured
//! once at one column's width — the only width its text and blocks can be measured at, because
//! a paragraph wrapped at the container's full width would not fit the column it is cut into —
//! and from that measure the column depth is chosen (`column-fill: balance` asks for the
//! shortest depth that still holds the content in the number of columns asked for). In a
//! fragmented context the flow is then laid out once per column: each pass receives a
//! [`taffy::FragmentainerKind::Column`] fragmentainer of that depth and resumes from the
//! previous column's break token, and the column's placement is built from the layouts the
//! pass committed (see `fragmentation_v2::build_column_placement`).
//!
//! A container that still cuts one continuous flow into bands keeps the older model: its flow
//! is laid out once with a very large `Column` fragmentainer, and
//! [`fragmentation`](super::fragmentation) cuts it at legal break points into the bands the
//! fragment tree or the v1 painter draws. That path remains for screen documents, vertical
//! writing modes, and containers that hold a spanning child.
//!
//! In a page sequence ([`taffy::FragmentainerKind::Page`]) a per-column container fills one page
//! row per page invocation (at most `column-count` columns) and returns the flow's own break
//! token; the driver pages on it. Inside another column sequence
//! ([`taffy::FragmentainerKind::Column`]) the container fills one parent column per invocation
//! and continues its own columns in the next parent column.

use taffy::{
    AvailableSpace, BlockContext, BreakBetween, BreakToken, BreakTokenKind, CoreStyle as _,
    Fragmentainer, FragmentainerKind, LayoutInput, LayoutOutput, NodeId, Rect, ResolveOrZero as _,
    RunMode, Size, compute_block_layout,
};
use thin_vec::ThinVec;

use style::values::computed::length::{
    NonNegativeLengthOrAuto, NonNegativeLengthPercentageOrNormal,
};
use style::values::computed::{ColumnCount, Float, LengthPercentage, Overflow};
use style::properties::ComputedValues;
use style::values::specified::box_::{DisplayInside, DisplayOutside};

use super::LayoutPassState;
use super::fragmentation::{
    Band, BreakPlan, CloneSpan, ColumnRule, Edge, FlowAxis, HeaderReservation, Rank, Unit,
    cut_bands_with_headers, edges_of, is_multicol,
};
use super::fragmentation_v2::{ColumnLayout, build_column_placement};
use super::resolve_calc_value;
use crate::{dom_node_id, taffy_node_id};
use crate::node::SpecialElementData;
use super::table::TableFragmentSlice;

/// The column parameters of a multi-column container, in CSS pixels.
struct Columns {
    /// How many columns the container asks for; `0` when the content is to decide.
    count: usize,
    /// The width of one column's content box.
    width: f32,
    /// The space between two columns.
    gap: f32,
    /// Whether the columns are filled in order rather than balanced.
    sequential: bool,
}

impl Columns {
    /// `column-count`, `column-width`, `column-gap` and `column-fill` as the multicol sizing
    /// algorithm needs them (CSS Multi-column 3 §5.1).
    fn measure(styles: &ComputedValues, content_width: f32, basis: f32) -> Self {
        let count = match styles.clone_column_count() {
            ColumnCount::Integer(number) => number.0.max(1) as usize,
            ColumnCount::Auto => 0,
        };
        let wanted = match styles.clone_column_width() {
            NonNegativeLengthOrAuto::LengthPercentage(length) => Some(length.0.px()),
            NonNegativeLengthOrAuto::Auto => None,
        };
        let gap = match styles.clone_column_gap() {
            NonNegativeLengthPercentageOrNormal::LengthPercentage(value) => {
                resolve(&value.0, basis).unwrap_or(0.0)
            }
            // `normal` is one em of the container's own font.
            NonNegativeLengthPercentageOrNormal::Normal => styles.clone_font_size().computed_size.px(),
        };
        use style::properties::generated::longhands::column_fill::computed_value::T as ColumnFill;
        let sequential = matches!(styles.clone_column_fill(), ColumnFill::Auto);

        let (count, width) = match (count, wanted) {
            // Both given: the number of columns is at least the requested one, and each column
            // is no narrower than the requested width.
            (count, Some(wanted)) => {
                let mut columns = ((content_width + gap) / (wanted + gap)).floor() as usize;
                columns = columns.max(count).max(1);
                let mut width = (content_width - gap * (columns as f32 - 1.0)) / columns as f32;
                if width < wanted && columns > 1 {
                    columns -= 1;
                    width = (content_width - gap * (columns as f32 - 1.0)) / columns as f32;
                }
                (columns, width.max(1.0))
            }
            (count, None) => {
                let columns = count.max(1);
                (
                    columns,
                    ((content_width - gap * (columns as f32 - 1.0)) / columns as f32).max(1.0),
                )
            }
        };

        Self {
            count,
            width,
            gap,
            sequential,
        }
    }
}

/// A computed length in CSS pixels; a percentage resolves against `basis`.
fn resolve(value: &LengthPercentage, basis: f32) -> Option<f32> {
    use style::values::computed::Au;
    Some(value.to_used_value(Au::from_f32_px(basis)).to_f32_px())
}

fn has_line_content(doc: &crate::BaseDocument, node_id: crate::NodeId) -> bool {
    doc.nodes[node_id].children.iter().any(|&child_id| {
        let child = &doc.nodes[child_id];
        if !child.is_element() && !child.text_content().trim().is_empty() {
            return true;
        }
        child.primary_styles().is_some_and(|styles| {
            let display = styles.clone_display();
            display.outside() == DisplayOutside::Inline
                && !matches!(
                    display.inside(),
                    DisplayInside::Table
                        | DisplayInside::TableCell
                        | DisplayInside::TableRow
                        | DisplayInside::TableRowGroup
                        | DisplayInside::TableHeaderGroup
                        | DisplayInside::TableFooterGroup
                        | DisplayInside::TableColumn
                        | DisplayInside::TableColumnGroup
                )
        })
    })
}

fn record_table_fragments(
    doc: &crate::BaseDocument,
    node_id: crate::NodeId,
    bands: &[Band],
    axis: FlowAxis,
) {
    if axis != FlowAxis::Y {
        return;
    }
    let node = &doc.nodes[node_id];
    if node.flags.is_table_root()
        && let Some(element) = node.element_data()
        && let SpecialElementData::TableRoot(table) = &element.special_data
    {
        let (position, layout) = doc.physical_unrounded_geometry(node_id);
        let table_start = position.y;
        let table_end = table_start + layout.size.height;
        let slices = bands
            .iter()
            .enumerate()
            .filter_map(|(index, band)| {
                let start = band.start.max(table_start);
                let end = band.end.min(table_end);
                (end > start).then_some(TableFragmentSlice {
                    band: index,
                    start: start - table_start,
                    end: end - table_start,
                })
            })
            .collect();
        *table.fragment_slices.borrow_mut() = slices;
    }
    for child in &node.children {
        record_table_fragments(doc, *child, bands, axis);
    }
}

impl LayoutPassState<'_> {
    /// Lay out a multi-column container; see the module docs.
    ///
    /// `count_hint` is the number of columns a previous pass found its content filled. It is given
    /// only when the container is being measured again at the width those columns get; see the
    /// correction at the end of this function.
    pub(crate) fn compute_multicol_layout(
        &mut self,
        node_id: NodeId,
        inputs: LayoutInput,
        block_ctx: Option<&mut BlockContext<'_>>,
        count_hint: Option<usize>,
    ) -> LayoutOutput {
        let dom_id = dom_node_id(node_id);
        let parent_width = inputs.parent_size.width.unwrap_or(0.0).max(0.0);
        // Which fragmentainer sequence this container is laid out in. A page sequence fragments
        // the container by page rows; a column sequence is a multi-column container that is
        // itself inside a column, whose runs stack continuously inside the parent column.
        let column_context = inputs
            .fragmentainer
            .is_some_and(|fragmentainer| fragmentainer.kind == FragmentainerKind::Column);
        let page_context = inputs
            .fragmentainer
            .is_some_and(|fragmentainer| fragmentainer.kind == FragmentainerKind::Page);
        // Whether the container was measured under a width that is known. An intrinsic query — the
        // max-content or min-content measure a flex row, a float or a shrink-to-fit box asks with —
        // is not, and reading it as the parent's width collapses the box: a flex item with
        // `columns: 2` measured under a parent of nothing at all would ask its two columns to hold
        // the text in one pixel each and draw none of it (`baseline-000`).
        let definite_width = inputs.known_dimensions.width.or(match inputs.available_space.width {
            AvailableSpace::Definite(width) => Some(width),
            _ => None,
        });
        let available_width = definite_width.unwrap_or(parent_width);

        // What the container's own styles say, read before its content is laid out: a borrow of
        // the styles cannot outlive a pass that writes into the same tree. The insets are the
        // container's own box, which the single-column pass adds back on so that its children sit
        // the same distance from its border as they would in one column.
        let (
            columns,
            insets,
            content_width,
            definite,
            outer,
            inline_root,
            auto_width,
            intrinsic_width,
            vertical,
            vertical_rl,
            page_depth,
            page_stride,
        ) = {
            let node = &self.nodes[dom_id];
            let Some(styles) = node.primary_styles() else {
                return LayoutOutput::HIDDEN;
            };
            if !is_multicol(&styles) {
                return LayoutOutput::HIDDEN;
            }
            // Whether the container's width came from the space rather than from the author: an auto
            // width, whether it is stretched to the containing block or shrink-to-fit. That is the
            // line the column division follows — a width the author gave is divided among the columns
            // the author gave, and a width that falls out of the space is divided among the columns
            // the content needed. Both halves are measured: `break-inside-avoid-min-block-size-1`
            // (`inline-size: 500px`) keeps three columns of 160px with a flow that fills two, while
            // `column-box-alignment-rtl` — an auto-width block, two short paragraphs in
            // `column-count: 4` — asks in its own text for the used two columns to be the full width
            // ("the first column aligned with the right side of the block, the second to its direct
            // left"), which is the used count dividing a stretched width too, not only a
            // shrink-to-fit one.
            use style::values::computed::Size as ComputedSize;
            let inline_size = styles.content_inline_size();
            let auto_width = matches!(inline_size, ComputedSize::Auto);
            let intrinsic_width = matches!(
                inline_size,
                ComputedSize::FitContent
                    | ComputedSize::FitContentFunction(_)
                    | ComputedSize::MinContent
                    | ComputedSize::MaxContent
            );
            let style = node.layout_style();
            let padding = style
                .padding()
                .resolve_or_zero(Some(parent_width), resolve_calc_value);
            let border = style
                .border()
                .resolve_or_zero(Some(parent_width), resolve_calc_value);
            let insets = Rect {
                left: padding.left + border.left,
                right: padding.right + border.right,
                top: padding.top + border.top,
                bottom: padding.bottom + border.bottom,
            };
            // A multi-column container's own writing mode defines the axes its columns use,
            // even when its children are only text and the box has no decoration.
            let vertical = node.writing_mode().is_vertical();
            let vertical_rl = node.writing_mode().is_vertical_rl();
            let inline_insets = insets.left + insets.right;
            let block_insets = insets.top + insets.bottom;
            let authored = style_block_size(&styles, inputs);
            let outer = match styles.get_position().box_sizing {
                style::computed_values::box_sizing::T::BorderBox => authored,
                _ => authored.map(|size| size + block_insets),
            };
            let authored_inline = style_inline_size(&styles, inputs);
            let inline_outer = match styles.get_position().box_sizing {
                style::computed_values::box_sizing::T::BorderBox => authored_inline,
                _ => authored_inline.map(|size| size + inline_insets),
            };
            let content_width = inline_outer
                .map(|size| (size - inline_insets).max(0.0))
                .unwrap_or_else(|| (available_width - inline_insets).max(0.0));
            let columns = Columns::measure(&styles, content_width, parent_width);
            let definite = outer.map(|size| (size - block_insets).max(0.0));
            // In print, a multicol container is fragmented inside the page area. Preserve that
            // block-size as the depth of each column so a row of columns belongs to one page.
            // Inside another column the container is not the one the page fragments: its runs
            // stack in the parent column and are cut with it, so it has no page rows of its own.
            let page_depth = self
                .page_box
                .as_ref()
                .filter(|_| !column_context)
                .map(|page| {
                    let area = page.area();
                    let available = match inputs.available_space.height {
                        AvailableSpace::Definite(height) => height,
                        _ if vertical => area.width,
                        _ => area.height,
                    };
                    (available - block_insets).max(1.0)
                });
            // Page rows advance by the paper's block size, not by the column height: the
            // root margin a page repeats sits between the rows.
            let page_stride = self
                .page_box
                .as_ref()
                .filter(|_| !column_context)
                .map(|page| {
                    if vertical {
                        page.size.width
                    } else {
                        page.size.height
                    }
                });
            (
                columns,
                insets,
                content_width,
                definite,
                outer,
                node.flags.is_inline_root(),
                auto_width,
                intrinsic_width,
                vertical,
                vertical_rl,
                page_depth,
                page_stride,
            )
        };
        let column_limit = definite.or(page_depth);
        let definite_width = if intrinsic_width {
            None
        } else {
            definite_width
        };

        // Pass one: this container's flow as a single column.
        let mut columns = columns;
        let mut content_width = content_width;
        if let Some(used) = count_hint.filter(|used| *used >= 1 && *used < columns.count) {
            // A definite width is shared out among the columns the content fills, not among the
            // columns the style names (`widows-orphans-002`: `columns: 4` across 792px whose two
            // paragraphs, kept two lines each by `widows: 2`, fill two columns of 396px, not four
            // of 198). CSS Multi-column 1 §3 balances the content into as few as it needs.
            columns.width = (content_width - columns.gap * (used as f32 - 1.0)) / used as f32;
            columns.count = used;
        }
        // The container's flow is laid out once, continuously, at one column's width: this
        // measure decides the column depth and is the flow the band path cuts. (The per-column
        // path lays the flow out again, once per column, further down.) The flow must not stop
        // at a fragmentainer edge. It still carries the fragmentainer sequence it belongs to,
        // because a multi-column container nested in this flow has to know whether it is inside
        // a column sequence or a page sequence.
        let flow_fragmentainer = inputs.fragmentainer.map(|parent| Fragmentainer {
            index: parent.index,
            kind: FragmentainerKind::Column,
            block_offset: 0.0,
            // Larger than any flow this pass will see; the bands do the cutting.
            block_size: 1.0e7,
            full_block_size: if parent.kind == FragmentainerKind::Column {
                parent.full_block_size
            } else {
                page_depth.unwrap_or(parent.full_block_size)
            },
            is_first: true,
            is_last: false,
        });
        if definite_width.is_none() {
            // Measured intrinsically, the container is one column of that measure (CSS Multicol 1
            // §5): ask the flow what it needs at the incoming constraint, give every column that
            // width, and let the box be as wide as the columns it will ask for together with the
            // gaps between them.
            let probe = LayoutInput {
                known_dimensions: Size {
                    width: None,
                    height: outer,
                },
                available_space: Size {
                    width: inputs.available_space.width,
                    height: inputs.available_space.height,
                },
                fragmentainer: flow_fragmentainer,
                break_token: None,
                ..inputs
            };
            let measured = if inline_root {
                self.compute_inline_layout(dom_id, probe, None)
            } else {
                compute_block_layout(self, node_id, probe, None)
            };
            let one = (measured.size.width - insets.left - insets.right).max(1.0);
            columns.width = one;
            content_width = one;
        }
        let column_inline_size = columns.width + insets.left + insets.right;
        let narrow = LayoutInput {
            known_dimensions: Size {
                width: Some(column_inline_size),
                height: outer,
            },
            available_space: Size {
                width: AvailableSpace::Definite(column_inline_size),
                height: match outer {
                    Some(height) => AvailableSpace::Definite(height),
                    None => AvailableSpace::MaxContent,
                },
            },
            fragmentainer: flow_fragmentainer,
            break_token: None,
            ..inputs
        };
        // A multi-column container starts a new block formatting context, so the parent's
        // collapsing margins do not reach into it: `None` is how the block algorithm is told so.
        let _ = block_ctx;
        let flow = if inline_root {
            self.compute_inline_layout(dom_id, narrow, None)
        } else {
            compute_block_layout(self, node_id, narrow, None)
        };

        // A box that spans every column is as wide as the container, not as wide as a column, so
        // the narrow pass has the wrong measure for it. It is measured again at the container's
        // own width, box by box: the flow keeps the positions the narrow pass gave it, which is
        // what the bands below cut at, and the spanner gets the width — and so the height — it is
        // painted with.
        let spanned = !inline_root && self.holds_spanner(dom_id);
        if spanned {
            // The container's own content height, which is the basis a spanner's percentage height
            // asks for. A height given as a percentage of an auto-height container stays indefinite.
            self.remeasure_spanners(dom_id, content_width, columns.width, definite);
        }

        // Taffy measures in the container's logical axes: width is inline and height is block
        // for both horizontal and vertical writing modes. `FlowAxis` below is the physical axis
        // used by painting, so a vertical flow maps this block depth to physical x there.
        let flow_height = (flow.size.height - insets.top - insets.bottom).max(0.0);
        let axis = if vertical {
            FlowAxis::X
        } else {
            FlowAxis::Y
        };
        let (edges, units, spans, headers, extent) = edges_of(
            &*self,
            dom_id,
            columns.width,
            FlowAxis::Y,
            vertical,
            false,
            0.0,
            if columns.sequential {
                column_limit
            } else {
                None
            },
            false,
            // Only a v2 column pass records the boundaries inside a nested table or flex/grid
            // container: the v1 layout must keep the plan it has always produced.
            inputs.fragmentainer.is_some(),
        );
        // The pass knows where the flow ends: its own height. `extent` only sees the blocks of the
        // flow, and a column of text has none — its lines are the container's own. A definite
        // height clips the box but not its overflow: those lines continue in the next column
        // instead of disappearing.
        let overflow_height = if columns.sequential {
            if vertical {
                (flow.scrollable_overflow_rect.bottom - insets.top).max(0.0)
            } else if edges.len() <= columns.count && has_line_content(&*self, dom_id) {
                (flow.scrollable_overflow_rect.bottom - insets.top).max(0.0)
            } else {
                0.0
            }
        } else {
            0.0
        };
        let flow_end = flow_height.max(extent).max(overflow_height);

        // How tall a column is: the container's own height when it has one, otherwise the
        // shortest height that still holds the flow in the columns asked for.
        //
        // Balancing measures the *flow*, which is `flow_end` and not the box the pass reported:
        // with a height on the container the box stops at that height while the flow runs on
        // below it.
        //
        // A definite height is a ceiling, not a floor: `column-fill: balance` still asks for the
        // shortest columns that hold the flow, and Chrome measures a 300px flow in a 200px-tall
        // two-column box as two columns of 150px — the container keeps its own 200px box. Filling
        // sequentially (`column-fill: auto`) instead fills the height the author gave.
        let (mut bands, mut height, mut page_rows, mut rules) = self.flow_bands(
            dom_id,
            spanned,
            content_width,
            &edges,
            &units,
            &spans,
            &headers,
            &columns,
            insets,
            definite,
            flow_height,
            flow_end,
            page_depth,
            page_stride,
            vertical,
            vertical_rl,
        );
        // A multi-column container inside another column is fragmented by the parent's column
        // sequence, not by a page: when its flow is taller than one parent column, its columns
        // take the parent column's depth and stack as rows inside the parent flow, so the
        // parent's bands carry each row into a later column and page. A container that fits one
        // parent column keeps balancing continuously.
        let parent_depth = inputs
            .fragmentainer
            .filter(|fragmentainer| fragmentainer.kind == FragmentainerKind::Column)
            .map(|fragmentainer| fragmentainer.full_block_size);
        let nested_rows = parent_depth.is_some_and(|depth| {
            column_context
                && !vertical
                && height + insets.top + insets.bottom > depth + 0.5
        });
        let mut band_depth = page_depth;
        let mut band_stride = page_stride;
        if nested_rows
            && let Some(depth) = parent_depth
        {
            band_depth = Some((depth - insets.top - insets.bottom).max(1.0));
            band_stride = Some(depth);
            (bands, height, page_rows, rules) = self.flow_bands(
                dom_id,
                spanned,
                content_width,
                &edges,
                &units,
                &spans,
                &headers,
                &columns,
                insets,
                definite,
                flow_height,
                flow_end,
                band_depth,
                band_stride,
                vertical,
                vertical_rl,
            );
        }

        record_table_fragments(&*self, dom_id, &bands, axis);

        #[cfg(debug_assertions)]
        if std::env::var_os("CUOTUO_DEBUG_FRAGMENTATION").is_some() {
            eprintln!(
                "multicol: count {} width {:.1} gap {:.1} definite {:?} flow {flow_height:.1}..{flow_end:.1} edges {} sequential {} spanner {} height {height:.1} page_depth {band_depth:?} stride {band_stride:?} page_ctx {page_context} col_ctx {column_context} nested_rows {nested_rows} rows {page_rows}",
                columns.count,
                columns.width,
                columns.gap,
                definite,
                edges.len(),
                columns.sequential,
                spanned,
            );
            for (index, band) in bands.iter().enumerate() {
                eprintln!(
                    "  band {index}: {:.1}..{:.1} at ({:.1},{:.1}) cross {:.1}",
                    band.start, band.end, band.origin.x, band.origin.y, band.cross
                );
            }
            // Where the flow may be cut, and what cannot be cut at all: these two decide every
            // band above, so a column that holds the wrong box is explained here.
            let ranks = edges
                .iter()
                .map(|edge| format!("{:.1}:{}", edge.at, edge.rank_name()))
                .collect::<Vec<_>>()
                .join(" ");
            let whole = units
                .iter()
                .map(|unit| {
                    format!(
                        "{:.1}..{:.1}{}",
                        unit.start,
                        unit.end,
                        if unit.flex_item { " item" } else { "" }
                    )
                })
                .collect::<Vec<_>>()
                .join(" ");
            eprintln!("  edges: {ranks}");
            eprintln!("  units: {whole}");
        }

        // How many columns the flow actually filled. For a box measured for its own size that is the
        // number it reports as its width: `columns: 4` whose content cannot be cut into four without
        // breaking `widows` ends up two columns wide — `widows-orphans-002`, whose assert asks for the
        // 4 X's "arranged in a 2 by 2 square" and whose reference is half as wide as we were. A flow
        // cut by spanners has runs, not columns, in its bands, and a sequential fill can spill past
        // the count into rows below; neither is a column count, so both keep the author's.
        let used = if spanned {
            columns.count
        } else {
            bands.len().max(1).min(columns.count)
        };
        // An intrinsically-sized container reports the columns it asks for,
        // even when the content at the measured width filled fewer of them.
        // Its parent needs that width to lay out the column context; the final
        // definite-width pass can still settle on the used count.
        let reported = if definite_width.is_none() {
            columns.count
        } else {
            used
        };
        // A page fragments the container one page row per page: this fragment holds row
        // `current_row` and names the row the next page resumes at. The container is laid out
        // again for every page it reaches, so the flow above is measured once per page — the
        // bands are the same on every page, and only the row this fragment draws changes.
        let page_fragments = page_context && band_depth.is_some() && page_rows > 0;
        let current_row = if page_fragments {
            inputs
                .break_token
                .filter(|token| {
                    token.kind == BreakTokenKind::Column && token.node == node_id
                })
                .map_or(0, |token| {
                    token.child_index.min(page_rows.saturating_sub(1) as u32)
                })
        } else {
            0
        };
        let last_row = page_rows.saturating_sub(1) as u32;
        // How deep the row's columns are. Every row but the last fills its fragmentainer; the
        // last one is as deep as the content that reached it, so the flow after the container
        // starts right below it instead of a whole row further down.
        let row_content_depth = |row: u32| -> f32 {
            if row < last_row {
                band_depth.unwrap_or(0.0)
            } else {
                definite.unwrap_or_else(|| {
                    // A row can hold several runs stacked one below the other; its used depth
                    // is how far the lowest of them reaches, not the deepest column.
                    let stride = band_stride.unwrap_or(0.0);
                    let row_top = insets.top + row as f32 * stride;
                    bands
                        .iter()
                        .filter(|band| band.row == row)
                        .map(|band| {
                            // The block axis is physical x in a vertical flow.
                            let origin = if vertical { band.origin.x } else { band.origin.y };
                            (origin - row_top).max(0.0)
                                + (band.content_end - band.start).max(0.0)
                        })
                        .fold(0.0, f32::max)
                })
            }
        };
        let (mut output_block_depth, mut output_height, mut break_token) = if page_fragments {
            let content = row_content_depth(current_row);
            let top = if current_row == 0 { insets.top } else { 0.0 };
            let bottom = if current_row == last_row { insets.bottom } else { 0.0 };
            let token = (current_row < last_row).then_some(BreakToken {
                kind: BreakTokenKind::Column,
                node: node_id,
                child_index: current_row + 1,
                line_index: 0,
                text_offset: 0,
                consumed_block_size: content,
                forced_break: BreakBetween::Auto,
                page_name: inputs.running_page_name.flatten().or(inputs.page_name),
            });
            (content, content + top + bottom, token)
        } else if nested_rows {
            // The rows are stacked inside the parent column sequence: the box claims one
            // parent column per full row, and the flow after it starts below what the last row
            // actually holds.
            let depth = last_row as f32 * band_stride.unwrap_or_else(|| band_depth.unwrap_or(0.0))
                + row_content_depth(last_row);
            (depth, depth, None)
        } else {
            let depth = match (band_depth, spanned) {
                (Some(depth), false) => page_rows as f32 * depth,
                _ => definite.unwrap_or(height),
            };
            (depth, depth + insets.top + insets.bottom, None)
        };

        // A box of definite width that balanced into fewer columns than it named has to be measured
        // again, because the columns it now uses are wider and its content reflows in them: cutting
        // the first pass's flow into wider bands would leave it laid out for the narrow ones, which
        // is how `widows-orphans-002` came to draw two columns of 198px where its reference draws two
        // of 396. One correction pass is enough — a second asking for fewer still is a flow whose
        // height does not depend on the column width, and the hinted measure reports its own count.
        //
        // The definite-width correction stays horizontal-only: vertical columns derive their
        // breadth from the authored inline size, and re-dividing it by the painted band count
        // collapsed `break-inside-avoid-min-block-size-2`'s three columns into one.
        let vertical_flow = self.nodes[dom_id].primary_styles().is_some_and(|styles| {
            use style::values::computed::WritingModeProperty as Wm;
            matches!(
                styles.get_inherited_box().clone_writing_mode(),
                Wm::VerticalRl | Wm::VerticalLr | Wm::SidewaysRl | Wm::SidewaysLr
            )
        });
        // Only a box whose width was not given is re-measured. A specified width is divided among the
        // columns the style names even when the balanced flow fills fewer — `break-inside-avoid-min-
        // block-size-1` (`columns: 3; inline-size: 500px`) keeps three columns of 160px in its
        // reference — while an auto width, stretched to the containing block or shrink-to-fit, is
        // divided among the columns the content needed: `widows-orphans-002` (`columns: 4`, absolutely
        // positioned) fills two of 396px, and `column-box-alignment-rtl`, a plain auto-width block,
        // asks in its own text that the two columns its flow fills span the whole stretched width.
        // At least two columns must be involved, for the reason in round 43's message.
        if count_hint.is_none()
            && auto_width
            && !spanned
            && !columns.sequential
            && !vertical_flow
            && used >= 2
            && used < columns.count
        {
            return self.compute_multicol_layout(node_id, inputs, block_ctx, Some(used));
        }

        // A multi-column container in a fragmented context fills real fragmentainers: each
        // column is laid out on its own, resuming from the previous column's break token, and
        // the fragment tree places the layouts each pass committed. A container that spans its
        // columns, or a vertical flow, still cuts one continuous flow into bands.
        let screen_columns = self.fragmentation_v2_screen
            && self.fragmentation_v2_screen_columns
            && inputs.run_mode == RunMode::PerformLayout
            && inputs.fragmentainer.is_none();
        let real_fragmentainer = screen_columns
            || inputs.fragmentainer.is_some_and(|fragmentainer| {
                fragmentainer.block_size <= fragmentainer.full_block_size + 0.5
            });
        // A nested container that still cuts one continuous flow into bands cannot hand its
        // rows to us as fragmentainers, so a parent that fragments column by column would
        // lose them (a band-based container reports all of its rows' height and no token).
        let banded_descendant = self.subtree_has_banded_multicol(dom_id);
        let per_column = inputs.run_mode == RunMode::PerformLayout
            && real_fragmentainer
            && !vertical
            && !spanned
            && !banded_descendant;
        if per_column {
            let depth = height.max(1.0);
            let page_index = inputs.fragmentainer.map_or(0, |fragmentainer| fragmentainer.index);
            let max_columns = if screen_columns {
                bands.len().max(columns.count).saturating_add(2)
            } else {
                columns.count
            };
            let (column_layout, content_end, outgoing) = self.lay_out_column_fragments(
                dom_id,
                node_id,
                inputs,
                inline_root,
                column_inline_size,
                outer,
                &columns,
                insets,
                depth,
                page_index,
                max_columns,
            );
            // A `Column` token this container produced itself only moved the container whole
            // into the next parent column; the flow has not started yet.
            let continued = inputs.break_token.is_some_and(|token| {
                !(token.kind == BreakTokenKind::Column && token.node == node_id)
            });
            let last = outgoing.is_none();
            let row_depth = if last {
                definite.unwrap_or(if screen_columns { height } else { content_end })
            } else if column_context {
                // Inside a parent column, each row of columns claims one whole parent column.
                band_stride.unwrap_or(depth)
            } else {
                // A page row is as deep as its columns.
                depth
            };
            output_block_depth = row_depth;
            output_height = row_depth
                + if continued { 0.0 } else { insets.top }
                + if last { insets.bottom } else { 0.0 };
            break_token = outgoing;
            #[cfg(debug_assertions)]
            if std::env::var_os("CUOTUO_DEBUG_FRAGMENTATION").is_some() {
                eprintln!(
                    "  per-column: {} columns of depth {:.1} at page index {page_index}, content end {content_end:.1}, continues {}",
                    column_layout.placements.len(),
                    depth,
                    outgoing.is_some(),
                );
            }
            *self.nodes[dom_id].column_layout.borrow_mut() = Some(Box::new(column_layout));
        } else {
            *self.nodes[dom_id].column_layout.borrow_mut() = None;
        }

        // A paged container laid its columns out one page row per sheet; the rows, and so the
        // sheets, start at the container's own block-start content edge. The v2 page driver
        // fragments by the row grid; the v1 page plan anchors its own pages on the container's
        // rows (but never on a spanning container) and keeps the plan it has always built.
        let plan_page_depth = if page_context || nested_rows {
            band_depth
        } else {
            band_depth.filter(|_| !spanned)
        };
        let plan_page_rows = if plan_page_depth.is_some() { page_rows } else { 0 };
        let reversed_depth = if vertical_rl {
            row_content_depth(current_row).max(1.0)
        } else {
            0.0
        };
        self.nodes[dom_id].break_plan = Some(Box::new(BreakPlan {
            axis,
            stride: columns.width + columns.gap,
            bands,
            // A column sequence is cut along its own block axis.
            reversed: vertical_rl,
            measure: if vertical_rl {
                insets.bottom + output_block_depth
            } else {
                0.0
            },
            // A reversed column is right-aligned inside the block depth its fragment actually
            // holds: a page row is as deep as the content that reached it (a single row shorter
            // than the page is as deep as its columns), and the container's box is exactly that
            // deep, so the band origins are measured against the same depth as the box.
            depth: reversed_depth,
            flow_end: if vertical_rl { flow_end } else { 0.0 },
            page_depth: plan_page_depth,
            page_stride: band_stride,
            page_rows: plan_page_rows,
            nested_rows,
            rules,
            // The flow was measured at one column's width inside this container's content box, so its
            // children begin at the container's own cross inset and the bands must not add it twice.
            cross_start: insets.left,
        }));

        // The container is as tall as one column, not as tall as the flow it was cut from —
        // unless the author gave it a height, which the pass already honoured. A flow cut by a
        // spanner is as tall as all of its runs together.
        LayoutOutput {
            size: Size {
                width: if definite_width.is_some() {
                    available_width
                } else {
                    // As wide as the columns its content filled, with the room between them.
                    let reported = reported as f32;
                    columns.width * reported
                        + columns.gap * (reported - 1.0).max(0.0)
                        + insets.left
                        + insets.right
                },
                height: output_height,
            },
            break_token,
            consumed_block_size: if per_column || page_fragments {
                output_block_depth
            } else {
                flow.consumed_block_size
            },
            ..flow
        }
    }

    /// Lay the container's flow out one column at a time.
    ///
    /// Each pass fills one column of `depth` from the previous column's break token, and the
    /// column's placement is built from the layouts the pass committed, before the next pass
    /// overwrites them. One invocation lays out at most one row (`columns.count` columns): a
    /// page fragment is one page row, and a container inside a parent column sequence stacks
    /// its rows in the parent's columns. `content_end` is the deepest content any column
    /// reached below the container's block-start content edge, and the token is where the flow
    /// continues after the last column (`None` when the flow ended inside the row).
    #[allow(clippy::too_many_arguments)]
    fn lay_out_column_fragments(
        &mut self,
        dom_id: crate::NodeId,
        node_id: NodeId,
        inputs: LayoutInput,
        inline_root: bool,
        column_inline_size: f32,
        outer: Option<f32>,
        columns: &Columns,
        insets: Rect<f32>,
        depth: f32,
        page_index: u32,
        max_columns: usize,
    ) -> (ColumnLayout, f32, Option<BreakToken>) {
        let count = columns.count.max(1);
        let stride = columns.width + columns.gap;
        let node_taffy = node_id;
        let line_token = |token: BreakToken| {
            token.kind == BreakTokenKind::Inline && token.node == node_taffy
        };
        let mut layout = ColumnLayout::default();
        // A `Column` token this container produced itself only asked its parent to move the
        // container whole; there is no progress to resume.
        let mut token = inputs.break_token.filter(|token| {
            !(token.kind == BreakTokenKind::Column && token.node == node_taffy)
        });
        let mut content_end: f32 = 0.0;
        for index in 0..max_columns {
            let fragmentainer = Fragmentainer {
                // The page the container is being laid out for; a fragment's `fragmentainer`
                // is the page index, not the index of the column inside it.
                index: page_index,
                kind: FragmentainerKind::Column,
                block_offset: index as f32 * depth,
                block_size: depth,
                full_block_size: depth,
                // Every column starts fresh: a forced break in front of its first child was
                // already honoured when the previous column stopped there.
                is_first: true,
                is_last: false,
            };
            let pass = LayoutInput {
                run_mode: RunMode::PerformLayout,
                known_dimensions: Size {
                    width: Some(column_inline_size),
                    height: outer,
                },
                available_space: Size {
                    width: AvailableSpace::Definite(column_inline_size),
                    height: match outer {
                        Some(height) => AvailableSpace::Definite(height),
                        None => AvailableSpace::MaxContent,
                    },
                },
                fragmentainer: Some(fragmentainer),
                break_token: token,
                ..inputs
            };
            let out = if inline_root {
                self.compute_inline_layout(dom_id, pass, None)
            } else {
                compute_block_layout(self, node_id, pass, None)
            };
            let next = out.break_token;
            // What this column holds below the container's content edge. A block pass pays both
            // content insets every time; an inline root pays the top one only when its text
            // starts here and the bottom one only when it ends here.
            let (start_line, end_line, line_count) = if inline_root {
                let line_count = self.nodes[dom_id]
                    .element_data()
                    .and_then(|element| element.inline_layout_data.as_ref())
                    .map_or(0, |text| text.layout.len() as u32);
                let start = token.filter(|token| line_token(*token)).map_or(0, |token| token.line_index);
                let end = next
                    .filter(|token| line_token(*token))
                    .map_or(line_count, |token| token.line_index);
                (start, end, line_count)
            } else {
                (0, 0, 0)
            };
            let top_paid = if inline_root {
                if start_line == 0 { insets.top } else { 0.0 }
            } else {
                insets.top
            };
            let bottom_paid = if inline_root {
                if end_line >= line_count { insets.bottom } else { 0.0 }
            } else {
                insets.bottom
            };
            content_end =
                content_end.max((out.consumed_block_size - top_paid - bottom_paid).max(0.0));
            // The container's own inline content: the atomic boxes laid on the lines this
            // column holds. Their positions are measured from the whole text layout, so the
            // window only keeps the lines between the column's first line and its depth.
            let line_window = if inline_root {
                self.nodes[dom_id]
                    .element_data()
                    .and_then(|element| element.inline_layout_data.as_ref())
                    .map(|text| {
                        let scale = text.layout.scale();
                        let first = text
                            .line_block_starts()
                            .get(start_line as usize)
                            .copied()
                            .unwrap_or(0.0)
                            / scale;
                        let top = insets.top + first;
                        (top, top + depth)
                    })
            } else {
                None
            };
            let slot = index as f32 * stride;
            let offset = taffy::Point { x: slot, y: 0.0 };
            let clip = Rect {
                left: insets.left + slot,
                top: insets.top,
                right: insets.left + slot + columns.width,
                bottom: insets.top + depth,
            };
            layout.placements.push(build_column_placement(
                &*self,
                dom_id,
                page_index,
                offset,
                Size {
                    width: columns.width,
                    height: depth,
                },
                clip,
                token,
                next,
                line_window,
            ));
            token = next;
            if token.is_none() {
                break;
            }
        }
        // The rules are a property of the column box, not of the content that reached it: a
        // declared column with nothing in it still has a gutter to its left.
        if count > 1 && columns.gap > 0.0 {
            for slot in 1..count {
                let right = insets.left + slot as f32 * stride;
                layout.rules.push(Rect {
                    left: right - columns.gap,
                    top: insets.top,
                    right,
                    bottom: insets.top + depth,
                });
            }
        }
        (layout, content_end, token)
    }

    /// Cut the container's flow into the bands one column sequence fills.
    ///
    /// `page_depth`/`page_stride` say how the sequence is laid out: `None` is a continuous
    /// column sequence, `Some` puts `columns.count` bands in each row of that depth and steps
    /// the rows by the stride. A nested container may be cut twice: once continuously to see
    /// whether it fits its parent column, then at the parent's depth.
    #[allow(clippy::too_many_arguments)]
    fn flow_bands(
        &self,
        dom_id: crate::NodeId,
        spanned: bool,
        content_width: f32,
        edges: &[Edge],
        units: &[Unit],
        spans: &[CloneSpan],
        headers: &[HeaderReservation],
        columns: &Columns,
        insets: Rect<f32>,
        definite: Option<f32>,
        flow_height: f32,
        flow_end: f32,
        page_depth: Option<f32>,
        page_stride: Option<f32>,
        vertical: bool,
        vertical_rl: bool,
    ) -> (ThinVec<Band>, f32, usize, Vec<ColumnRule>) {
        if spanned {
            let segments = self.segments(dom_id, content_width);
            let (bands, height, rules, page_rows) = self.spanner_bands(
                &segments,
                edges,
                units,
                spans,
                headers,
                columns,
                insets,
                content_width,
                definite,
                flow_end,
                page_depth,
                page_stride,
            );
            return (bands, height, page_rows, rules);
        }
        let column_limit = definite.or(page_depth);
        let height = match column_limit {
            Some(limit) if columns.sequential => limit,
            Some(limit) => limit.min(balance(
                edges,
                units,
                spans,
                headers,
                flow_end,
                columns.count,
            )),
            None if columns.sequential => flow_height,
            None => balance(edges, units, spans, headers, flow_height, columns.count),
        };
        // A table's wrapper begins at the flow's content edge, not at the
        // multicol box's outer edge. Starting at zero would otherwise take
        // the table's own start edge as a break and print a padding-only
        // fragment before it.
        // `edges_of` reads the Taffy axes, where the block-start inset is always top.
        let flow_start = insets.top;
        let cut = cut_bands_with_headers(
            edges,
            units,
            spans,
            flow_start,
            height,
            columns.width,
            flow_end,
            headers,
        );
        // A paged container with no flow prints no page row at all: its auto block
        // size is empty, not a page area tall (`auto-fill-auto-size-001`).
        let page_rows = if page_depth.is_some() {
            if flow_end > 0.5 {
                cut.len().max(1).div_ceil(columns.count.max(1))
            } else {
                0
            }
        } else {
            1
        };
        let bands: ThinVec<_> = cut
            .into_iter()
            .enumerate()
            .map(|(index, mut band)| {
                let (row, slot) = if page_depth.is_some() {
                    (index / columns.count.max(1), index % columns.count.max(1))
                } else {
                    (0, index)
                };
                band.row = row as u32;
                let row_step = page_stride.unwrap_or(page_depth.unwrap_or(0.0));
                let page_offset = row_step * row as f32;
                band.origin = if vertical {
                    taffy::Point {
                        // Each page row gets a page-width block band; the two columns in
                        // that row advance along the vertical inline axis.
                        x: if vertical_rl {
                            page_rows as f32 * row_step
                                - (row as f32 + 1.0) * row_step
                                + insets.bottom
                        } else {
                            insets.top + page_offset
                        },
                        y: insets.left + slot as f32 * (columns.width + columns.gap),
                    }
                } else {
                    taffy::Point {
                        x: insets.left + slot as f32 * (columns.width + columns.gap),
                        y: insets.top + page_offset,
                    }
                };
                // Chrome measures a column rule by the fragmentainer's own depth: a container
                // that was given a height rules to that height even when balancing made the
                // columns shorter (multicol-rule-nested-balancing-001).
                band.depth = definite.unwrap_or(height);
                band
            })
            .collect();
        // The rules are a property of the column box, not of the content that reached it:
        // a declared column with nothing in it still has a gutter to its left. A balanced
        // container rules to its balanced height, a paged one to its page row.
        let mut rules = Vec::new();
        if columns.count > 1 && columns.gap > 0.0 {
            let stride = columns.width + columns.gap;
            let rule_depth = definite.unwrap_or(height);
            let rows = if page_depth.is_some() { page_rows } else { 1 };
            for row in 0..rows {
                let top = insets.top + row as f32 * page_stride.unwrap_or(0.0);
                for slot in 1..columns.count {
                    let right = insets.left + slot as f32 * stride;
                    rules.push(ColumnRule {
                        row: row as u32,
                        left: right - columns.gap,
                        right,
                        top,
                        depth: rule_depth,
                    });
                }
            }
        }
        (bands, height, page_rows, rules)
    }

    /// The container's flow cut at the boxes that span every column.
    ///
    /// A spanner ends the columns before it and the content after it starts a new set below it
    /// (CSS Multi-column 3 §1.3), so the flow is a sequence of runs: a run of column content,
    /// balanced into the columns asked for, and a spanner, which is one fragmentainer as wide as
    /// the container. The runs stack, and the container is as tall as all of them.
    fn spanner_bands(
        &self,
        segments: &[Segment],
        edges: &[Edge],
        units: &[Unit],
        spans: &[CloneSpan],
        headers: &[HeaderReservation],
        columns: &Columns,
        insets: Rect<f32>,
        content_width: f32,
        definite: Option<f32>,
        flow_end: f32,
        page_depth: Option<f32>,
        page_stride: Option<f32>,
    ) -> (ThinVec<Band>, f32, Vec<ColumnRule>, usize) {
        let stride = columns.width + columns.gap;
        // Whether the runs are placed into page rows. Only a container the page fragments does
        // that; a container inside another column stacks its runs continuously.
        let page_rows_used = page_depth.is_some()
            && page_stride.is_some()
            && definite.is_none()
            && page_depth.is_some_and(|depth| depth > 0.5);
        if page_rows_used {
            return self.paged_spanner_bands(
                segments,
                edges,
                units,
                spans,
                headers,
                columns,
                insets,
                content_width,
                flow_end,
                page_depth.expect("a paged run has a row depth"),
                page_stride.expect("a paged run has a row stride"),
            );
        }
        let mut row: u32 = 0;
        let mut rules: Vec<ColumnRule> = Vec::new();
        // In a paged container an auto-height run fills whole page rows, so the next
        // run starts at the next page's content edge; that is what puts a spanner on
        // its own page (column-balancing-paged-001). The row capacity is the column
        // depth, the distance the next row's content starts at is the paper stride.
        let page_step = |height: f32| match (page_depth, page_stride) {
            (Some(depth), Some(stride)) if definite.is_none() && depth > 0.5 => {
                (height / depth).ceil().max(1.0) * stride
            }
            _ => height,
        };
        let mut runs: Vec<Segment> = segments.to_vec();
        let last = runs.last().map(|run| run.end).unwrap_or(0.0);
        // Content the children do not account for — the container's own lines, a box that
        // overflows its parent — is a run of column content of its own.
        if flow_end > last {
            runs.push(Segment {
                start: last,
                end: flow_end,
                spanned: false,
            });
        }

        let mut bands = ThinVec::new();
        let mut offset = insets.top;
        // How deep the runs already stacked: the container's own height spent so far, counted from
        // the runs themselves rather than from `offset`, which also carries the gaps between them and
        // the container's insets.
        let mut spent = 0.0;
        // Where the previous run left the flow. A spanner's own margins collapse with the boxes
        // around it, and the space they take belongs to neither run — it is the gap between them,
        // and the runs below have to be pushed down by it. The gap in front of the *first* run is
        // measured from where that run starts rather than from zero, because the flow's coordinates
        // already include the container's insets: a child sits at `insets.top` inside the border box
        // it was laid out in. Starting at zero counted the insets twice and put every band of a
        // spanned container below where the unfragmented pass had put its content — 5px in
        // `multicol-span-all-children-height-002`, 64px in `multicol-span-all-rule-001`, whose test
        // and reference both run through this path and so hid the error from each other.
        let mut cursor = runs
            .iter()
            .find(|run| run.end > run.start)
            .map_or(0.0, |run| run.start);
        for run in runs {
            if run.end <= run.start {
                continue;
            }
            offset += (run.start - cursor).max(0.0);
            cursor = run.end;
            if run.spanned {
                let run_depth = run.end - run.start;
                let step = page_step(run_depth);
                bands.push(Band {
                    start: run.start,
                    end: run.end,
                    origin: taffy::Point {
                        x: insets.left,
                        y: offset,
                    },
                    cross: content_width,
                    depth: page_depth.unwrap_or(run_depth),
                    row,
                    content_end: run.end,
                });
                offset += step;
                spent += step;
                if page_rows_used {
                    row += (step / page_stride.unwrap_or(step)).round().max(1.0) as u32;
                }
                continue;
            }
            let run_height = run.end - run.start;
            // What the container's own height has left for this run. The limit is not the whole box:
            // the runs above it and the spanners between them have already spent part of it, which is
            // how `multicol-span-all-children-height-002`'s last run is balanced into columns of
            // 50px rather than the 100px its own flow asks for — its reference writes that run as a
            // box `height: 50px`, the 200px of the article less the 100px of columns and the 50px
            // spanner above it. Where nothing is left the breaking rules still ask for a fragmentainer,
            // and `-003`'s comment names the shape Chrome gives it: a column box one pixel deep.
            let room = definite.map(|limit| (limit - spent).max(1.0));
            let inside: Vec<Edge> = edges
                .iter()
                .filter(|edge| edge.at > run.start && edge.at < run.end)
                .copied()
                .collect();
            let whole: Vec<Unit> = units
                .iter()
                .filter(|unit| unit.end > run.start && unit.start < run.end)
                .copied()
                .collect();
            let clones: Vec<CloneSpan> = spans
                .iter()
                .filter(|span| span.end > run.start && span.start < run.end)
                .copied()
                .collect();
            // A run the page fragments fills the columns of every page row it reaches: the
            // cut is the page's column depth, not the height balancing would give the whole
            // run across its columns at once. A run that fits one row balances as before.
            let paged_depth = page_depth.filter(|_| page_rows_used);
            let height = match definite {
                // Filling in order (`column-fill: auto`) fills each column to the bottom of the box,
                // so a row is as deep as the container however much of it the rows above used:
                // `multicol-gap-decorations-020` measures its rows by the whole content box.
                Some(limit) if columns.sequential => limit,
                // Balancing: what the container has left, as `room` says above.
                Some(_) => room
                    .unwrap_or(definite.unwrap_or(0.0))
                    .min(balance(&inside, &whole, &clones, headers, run_height, columns.count)),
                None if columns.sequential => match paged_depth {
                    Some(depth) => run_height.min(depth),
                    None => run_height,
                },
                None => {
                    let balanced = balance(&inside, &whole, &clones, headers, run_height, columns.count);
                    match paged_depth {
                        Some(depth) => balanced.min(depth),
                        None => balanced,
                    }
                }
            };
            let count = columns.count.max(1);
            let row_step = page_stride.unwrap_or_else(|| page_depth.unwrap_or(0.0));
            let mut run_rows = 1u32;
            for (index, mut band) in cut_bands_with_headers(
                &inside,
                &whole,
                &clones,
                run.start,
                height,
                columns.width,
                run.end,
                headers,
            )
            .into_iter()
            .enumerate()
            {
                // A run longer than one page row fills that row's columns first and continues
                // in the next row; a continuous run stacks all of its columns beside each other.
                let (band_row, slot) = if page_rows_used && index >= count {
                    ((index / count) as u32, index % count)
                } else {
                    (0, index)
                };
                band.origin = taffy::Point {
                    x: insets.left + slot as f32 * stride,
                    y: offset + if page_rows_used { band_row as f32 * row_step } else { 0.0 },
                };
                // The depth a column's rule is drawn to. A run shorter than the container still rules
                // to the container's content edge — the assert of `multicol-span-all-rule-001`, and
                // the reason measuring this by the run instead loses that pair. The clip is a separate
                // number: `BreakPlan::fragment_rect` cuts at `end - start`, so the depth here never
                // decides how much of a run's content shows.
                band.depth = definite.or(page_depth).unwrap_or(height);
                band.row = row + band_row;
                run_rows = run_rows.max(band_row + 1);
                bands.push(band);
            }
            // A run's rule spans the run's own column box, and a declared column with no content
            // still shows the gutter that divides it. A paged run rules every row it fills.
            if columns.count > 1 && columns.gap > 0.0 {
                let rule_depth = if page_rows_used && run_rows > 1 {
                    page_depth.unwrap_or(height)
                } else {
                    height
                };
                for run_row in 0..run_rows {
                    let top = offset
                        + if page_rows_used {
                            run_row as f32 * row_step
                        } else {
                            0.0
                        };
                    for slot in 1..columns.count {
                        let right = insets.left + slot as f32 * stride;
                        rules.push(ColumnRule {
                            row: row + run_row,
                            left: right - columns.gap,
                            right,
                            top,
                            depth: rule_depth,
                        });
                    }
                }
            }
            let step = if page_rows_used {
                run_rows as f32 * row_step
            } else {
                page_step(height)
            };
            offset += step;
            spent += step;
            if page_rows_used {
                row += run_rows;
            }
        }
        let page_rows = if page_rows_used { row as usize } else { 1 };
        (bands, (offset - insets.top).max(0.0), rules, page_rows)
    }

    /// Place a spanned container's runs into page rows, stacking them continuously.
    ///
    /// A run starts where the run before it ended when it fits the space left in the row; one
    /// that does not fit moves to the next row, and one taller than a row is cut there and goes
    /// on in the rows below. A spanner is a run too: in `column-balancing-paged-001` it follows
    /// the balanced columns of the run before it rather than taking a page row of its own, and
    /// the run after it starts the next page only because it does not fit the rest of this one.
    fn paged_spanner_bands(
        &self,
        segments: &[Segment],
        edges: &[Edge],
        units: &[Unit],
        spans: &[CloneSpan],
        headers: &[HeaderReservation],
        columns: &Columns,
        insets: Rect<f32>,
        content_width: f32,
        flow_end: f32,
        row_depth: f32,
        stride: f32,
    ) -> (ThinVec<Band>, f32, Vec<ColumnRule>, usize) {
        let count = columns.count.max(1);
        let column_stride = columns.width + columns.gap;
        let mut runs: Vec<Segment> = segments.to_vec();
        let last = runs.last().map(|run| run.end).unwrap_or(0.0);
        // Content the children do not account for — the container's own lines, a box that
        // overflows its parent — is a run of column content of its own.
        if flow_end > last {
            runs.push(Segment {
                start: last,
                end: flow_end,
                spanned: false,
            });
        }

        let mut bands = ThinVec::new();
        let mut rules = Vec::new();
        let mut row: u32 = 0;
        let mut row_fill: f32 = 0.0;
        let mut any = false;
        let row_top = |row: u32| insets.top + row as f32 * stride;
        let mut cursor = runs
            .iter()
            .find(|run| run.end > run.start)
            .map_or(0.0, |run| run.start);
        for run in runs {
            if run.end <= run.start {
                continue;
            }
            any = true;
            // The margin before a run is room inside the row; at a row boundary it is thrown
            // away, exactly as a margin at a fragmentainer break is.
            let gap = (run.start - cursor).max(0.0);
            cursor = run.end;
            if row_fill > 0.5 && gap > 0.0 {
                if row_fill + gap > row_depth + 0.5 {
                    row += 1;
                    row_fill = 0.0;
                } else {
                    row_fill += gap;
                }
            }

            if run.spanned {
                let depth = run.end - run.start;
                let remaining = (row_depth - row_fill).max(0.0);
                let new_row = row_fill > 0.5 && depth > remaining + 0.5;
                let placement_row = if new_row { row + 1 } else { row };
                let placement_fill = if new_row { 0.0 } else { row_fill };
                let slices = ((depth / row_depth).ceil().max(1.0)) as u32;
                let mut start = run.start;
                let mut fill = 0.0;
                for slice in 0..slices {
                    let end = (start + row_depth).min(run.end);
                    let slice_row = placement_row + slice;
                    let top = if slice == 0 {
                        row_top(placement_row) + placement_fill
                    } else {
                        row_top(slice_row)
                    };
                    bands.push(Band {
                        start,
                        end,
                        origin: taffy::Point {
                            x: insets.left,
                            y: top,
                        },
                        cross: content_width,
                        depth: row_depth,
                        row: slice_row,
                        content_end: end,
                    });
                    fill = end - start;
                    start = end;
                }
                row = placement_row + slices.saturating_sub(1);
                row_fill = if slices == 1 {
                    placement_fill + fill
                } else {
                    fill
                };
                continue;
            }

            let run_height = run.end - run.start;
            let inside: Vec<Edge> = edges
                .iter()
                .filter(|edge| edge.at > run.start && edge.at < run.end)
                .copied()
                .collect();
            let whole: Vec<Unit> = units
                .iter()
                .filter(|unit| unit.end > run.start && unit.start < run.end)
                .copied()
                .collect();
            let clones: Vec<CloneSpan> = spans
                .iter()
                .filter(|span| span.end > run.start && span.start < run.end)
                .copied()
                .collect();
            let balanced = balance(&inside, &whole, &clones, headers, run_height, count);
            let remaining = (row_depth - row_fill).max(0.0);
            let new_row = row_fill > 0.5 && balanced > remaining + 0.5;
            let placement_row = if new_row { row + 1 } else { row };
            let placement_fill = if new_row { 0.0 } else { row_fill };
            // The columns of this row are as deep as the space the row has left; a run that
            // needs more is cut at the row depth and goes on in the next rows.
            let capacity = (row_depth - placement_fill).max(1.0);
            let extent = balanced.min(capacity);
            let cut = cut_bands_with_headers(
                &inside,
                &whole,
                &clones,
                run.start,
                extent,
                columns.width,
                run.end,
                headers,
            );
            let cut_rows = if balanced <= capacity + 0.5 {
                1
            } else {
                cut.len().max(1).div_ceil(count) as u32
            };
            let mut last_row_fill: f32 = 0.0;
            for (index, mut band) in cut.into_iter().enumerate() {
                let (band_row, slot) = if cut_rows == 1 {
                    (0u32, index)
                } else {
                    ((index / count) as u32, index % count)
                };
                let slice_row = placement_row + band_row;
                band.origin = taffy::Point {
                    x: insets.left + slot as f32 * column_stride,
                    y: if cut_rows == 1 {
                        row_top(placement_row) + placement_fill
                    } else {
                        row_top(slice_row)
                    },
                };
                band.depth = if cut_rows == 1 { extent } else { row_depth };
                band.row = slice_row;
                if band_row + 1 == cut_rows {
                    last_row_fill = last_row_fill.max((band.content_end - band.start).max(0.0));
                }
                bands.push(band);
            }
            if columns.count > 1 && columns.gap > 0.0 {
                for band_row in 0..cut_rows {
                    let top = if cut_rows == 1 {
                        row_top(placement_row) + placement_fill
                    } else {
                        row_top(placement_row + band_row)
                    };
                    for slot in 1..columns.count {
                        let right = insets.left + slot as f32 * column_stride;
                        rules.push(ColumnRule {
                            row: placement_row + band_row,
                            left: right - columns.gap,
                            right,
                            top,
                            depth: if cut_rows == 1 { extent } else { row_depth },
                        });
                    }
                }
            }
            row = placement_row + cut_rows.saturating_sub(1);
            row_fill = if cut_rows == 1 {
                placement_fill + extent
            } else {
                last_row_fill
            };
        }
        let page_rows = if any { row as usize + 1 } else { 0 };
        let height = if any {
            row as f32 * stride + row_fill
        } else {
            0.0
        };
        (bands, height, rules, page_rows)
    }

    /// Whether some multi-column container below `id` still builds its fragments from a band
    /// plan: one that holds a spanning child, or whose columns run along a vertical block axis.
    /// Such a container cannot be fragmented column by column by a parent, so the parent keeps
    /// the band path too (see [`Self::compute_multicol_layout`]).
    fn subtree_has_banded_multicol(&self, id: crate::NodeId) -> bool {
        let node = &self.nodes[id];
        if node.is_multicol_box()
            && (self.holds_spanner(id) || node.writing_mode().is_vertical())
        {
            return true;
        }
        let children = node.layout_children.borrow();
        children
            .as_ref()
            .is_some_and(|children| children.iter().any(|&child| self.subtree_has_banded_multicol(child)))
    }

    /// Whether one of the container's own children spans every column.
    fn holds_spanner(&self, container: crate::NodeId) -> bool {
        self.nodes[container]
            .children
            .iter()
            .any(|child| self.spans_flow(*child))
    }

    /// Does this box span every column — itself, or because the only thing inside it does?
    ///
    /// A spanner cannot be lifted out of a wrapper that holds content of its own, but a wrapper
    /// that holds nothing else is the box the columns break around, and it is as wide as the
    /// container because the box inside it is. A wrapper with text or another box beside the
    /// spanner wants the wrapper itself broken at the spanner, which is not done yet.
    fn spans_flow(&self, id: crate::NodeId) -> bool {
        let node = &self.nodes[id];
        if node.spans_columns() {
            return true;
        }
        // Only a box that takes part in its parent's block flow can be carried along: a float, an
        // atomic inline, a box that clips or scrolls its overflow, and a flex, grid, table or
        // multi-column container all start a formatting context of their own, and a spanner
        // inside one of those stays inside it (`multicol-span-all-004`).
        let in_flow = node.is_anonymous()
            || node.primary_styles().is_some_and(|styles| {
                let display = styles.clone_display();
                let overflow = &styles.get_box();
                display.outside() == DisplayOutside::Block
                    && matches!(
                        display.inside(),
                        DisplayInside::Flow | DisplayInside::FlowRoot
                    )
                    && overflow.overflow_x == Overflow::Visible
                    && overflow.overflow_y == Overflow::Visible
                    && styles.clone_float() == Float::None
                    // A transform or a filter makes the box a containing block and a stacking
                    // context of its own, and `contain: paint|layout|content|strict` gives it an
                    // independent formatting context; each of those is a boundary for a spanner
                    // (`multicol-span-all-010`).
                    && styles.get_box().transform.0.is_empty()
                    && styles.get_effects().filter.0.is_empty()
                    && !node
                        .layout_style()
                        .contain()
                        .establishes_independent_formatting_context()
                    && !is_multicol(&styles)
            });
        if !in_flow {
            return false;
        }
        let mut only = None;
        for child in node.children.iter() {
            let child = &self.nodes[*child];
            match &child.data {
                crate::node::NodeData::Text(_) => {
                    if child.text_content().trim().is_empty() {
                        continue;
                    }
                    return false;
                }
                crate::node::NodeData::Element(_) | crate::node::NodeData::AnonymousBlock(_) => {}
                // A comment is not content: it does not stop the box beside it from spanning.
                _ => continue,
            }
            if only.is_some() {
                return false;
            }
            only = Some(child.id);
        }
        only.is_some_and(|child| self.spans_flow(child))
    }

    /// Measure the boxes that span every column at the container's own width.
    ///
    /// The narrow pass gave a spanner a column's width, and a spanner is as wide as the container.
    /// Measuring one box on its own leaves the flow the narrow pass built untouched — the
    /// positions everything else is cut at are still its own — while the spanner gets the width,
    /// and so the height, it is painted with.
    ///
    /// The width has to be asked for in the spanner's own terms, because stretching is what a
    /// *parent* does to a child: a box whose width is `auto` is given the container's content
    /// width less its own margins, while a table chooses its own width from the room it is given
    /// and is only told how much room that is.
    /// `container_height` is the content height of the multi-column container, which is what a
    /// spanner resolves a percentage height against — its containing block is the container, not a
    /// column, and the spanner fills every column.
    fn remeasure_spanners(
        &mut self,
        container: crate::NodeId,
        content_width: f32,
        column_width: f32,
        container_height: Option<f32>,
    ) {
        let ids: Vec<crate::NodeId> = {
            let children = self.nodes[container].layout_children.borrow();
            children
                .as_ref()
                .map(|children| children.to_vec())
                .unwrap_or_default()
        };
        for id in ids {
            if !self.spans_flow(id) {
                continue;
            }
            let location = self.nodes[id].unrounded_layout().location;
            let narrow_width = self.nodes[id].unrounded_layout().size.width;
            // Everything the measure needs is read before it runs: a borrow of the tree cannot
            // outlive a pass that writes into it.
            let width = {
                let style = self.nodes[id].layout_style();
                let margin = style.margin().resolve_or_zero(Some(content_width), resolve_calc_value);
                let padding =
                    style.padding().resolve_or_zero(Some(content_width), resolve_calc_value);
                let border = style.border().resolve_or_zero(Some(content_width), resolve_calc_value);
                let insets = margin.left
                    + margin.right
                    + padding.left
                    + padding.right
                    + border.left
                    + border.right;
                // A box that filled the column filled it because its parent stretched it, and the
                // parent is not here to do it again. A table was never stretched: it chooses its
                // own width from the room it is given.
                let stretched = (narrow_width + insets - column_width).abs() < 0.5
                    && !self.nodes[id].flags.is_table_root();
                let authored = match self.nodes[id].primary_styles().map(|styles| styles.clone_width())
                {
                    Some(style::values::computed::Size::LengthPercentage(value)) => {
                        resolve(&value.0, content_width)
                    }
                    _ => None,
                };
                authored.or(stretched.then_some((content_width - insets).max(0.0)))
            };
            let inputs = LayoutInput {
                run_mode: taffy::RunMode::PerformLayout,
                sizing_mode: taffy::tree::SizingMode::InherentSize,
                axis: taffy::tree::RequestedAxis::Both,
                known_dimensions: Size { width, height: None },
                known_dimensions_are_definite: Size { width: true, height: true },
                parent_size: Size {
                    width: Some(content_width),
                    // The spanner's containing block is the multi-column container, so a height it
                    // gives as a percentage asks for the container's content height — which the
                    // narrow pass had already resolved. Without it the measure comes back as content
                    // height and the re-measure silently shortens the spanner
                    // (`multicol-span-all-children-height-001`, whose 50% of 200px came out 18px).
                    height: container_height,
                },
                available_space: Size {
                    width: AvailableSpace::Definite(content_width),
                    height: AvailableSpace::MaxContent,
                },
                vertical_margins_are_collapsible: taffy::Line::TRUE,
                fragmentainer: None,
                break_token: None,
                page_name: None,
                running_page_name: None,
                page_has_content: false,
                suppress_page_name_breaks: false,
            };
            let out = self.compute_child_layout_in_current_wm(taffy_node_id(id), inputs, None);
            // The measure is the spanner's own, but the box keeps the place the flow gave it:
            // everything after the spanner is cut at the positions the narrow pass produced.
            let layout = self.nodes[id].unrounded_layout_mut();
            layout.size = out.size;
            layout.location = location;
        }
    }

    /// The container's flow cut into runs at its spanning children.
    ///
    /// Positions are the children's outer boxes, so a margin belongs to the run it sits in, and
    /// two adjacent children that neither spans one run: they share the columns they are balanced
    /// into. `basis` is the width a percentage margin of a child resolves against.
    fn segments(&self, container: crate::NodeId, basis: f32) -> Vec<Segment> {
        let ids: Vec<crate::NodeId> = {
            let children = self.nodes[container].layout_children.borrow();
            children.as_ref().map(|children| children.to_vec()).unwrap_or_default()
        };
        let mut runs: Vec<Segment> = Vec::new();
        for id in ids {
            let node = &self.nodes[id];
            if node.is_out_of_flow() || node.taffy_display() == taffy::Display::None {
                continue;
            }
            let layout = node.unrounded_layout();
            let margin = node
                .layout_style()
                .margin()
                .resolve_or_zero(Some(basis), resolve_calc_value);
            // A run reaches from this child's outer top to its outer bottom. Where two children's
            // margins collapse, the second one's outer top is where the first one's outer bottom
            // was, so the runs do not overlap.
            let start = (layout.location.y - margin.top)
                .max(runs.last().map(|run| run.end).unwrap_or(0.0));
            let end = start.max(layout.location.y + layout.size.height + margin.bottom);
            let spanned = self.spans_flow(id);
            match runs.last_mut() {
                Some(run) if !spanned && !run.spanned => run.end = run.end.max(end),
                _ => runs.push(Segment {
                    start,
                    end: end.max(start),
                    spanned,
                }),
            }
        }
        runs
    }
}

/// One run of a flow that holds a spanning box: either content that fills the columns, or one box
/// that spans all of them.
#[derive(Clone, Copy)]
struct Segment {
    start: f32,
    end: f32,
    spanned: bool,
}

/// A logical size the author gave the container, in CSS pixels.
fn style_size(size: &style::values::computed::Size, basis: f32) -> Option<f32> {
    let size = match size {
        style::values::computed::Size::LengthPercentage(value) => resolve(&value.0, basis)?,
        _ => return None,
    };
    (size > 0.0).then_some(size)
}

fn style_inline_size(styles: &ComputedValues, inputs: LayoutInput) -> Option<f32> {
    style_size(
        styles.content_inline_size(),
        inputs.parent_size.width.unwrap_or(0.0),
    )
}

fn style_block_size(styles: &ComputedValues, inputs: LayoutInput) -> Option<f32> {
    style_size(
        styles.content_block_size(),
        inputs.parent_size.height.unwrap_or(0.0),
    )
}

/// The shortest column height, measured at a legal break point, that holds the flow in `count`
/// columns.
///
/// Walking the heights upwards is what makes the columns as even as the boxes allow: the first
/// one that fits is the balanced height. The arithmetic share is a candidate like any other, and
/// it wins when nothing else can fit — a box with no legal break inside it is cut rather than
/// left to overflow. Chrome measures a single 300px block in `columns: 3` as three columns of
/// 100px, and three blocks of 100px as two columns of 200px.
///
/// The share is a floor as well as a starting point: no column is shorter than the tallest thing
/// the flow cannot cut, which is what keeps a single line box from being balanced into slivers.
fn balance(
    edges: &[Edge],
    units: &[Unit],
    spans: &[CloneSpan],
    headers: &[HeaderReservation],
    flow_height: f32,
    count: usize,
) -> f32 {
    let count = count.max(1);
    let tallest = units
        .iter()
        .map(Unit::height)
        .fold(0.0, f32::max)
        .min(flow_height);
    let shortest = (flow_height / count as f32).max(tallest);
    let mut candidates: Vec<f32> = edges.iter().map(|edge| edge.at).collect();
    candidates.push(shortest);
    candidates.sort_by(|a, b| a.total_cmp(b));
    for candidate in candidates {
        if candidate < shortest {
            continue;
        }
        let bands = cut_bands_with_headers(
            edges,
            units,
            spans,
            0.0,
            candidate,
            0.0,
            flow_height,
            headers,
        );
        if bands.len() > count {
            continue;
        }
        // A height is only balanced if the flow could actually have been cut where it lands. A
        // fragment that ends on the column's edge at a point a `widows` or `orphans` count bars means
        // the height forced the very break the counts exist to prevent, so it is not a balanced
        // height and the next one up is (CSS Break 3 §3.3/§3.4 read with CSS Multi-column 1 §3).
        // Only the *count-barred* points are refused: a fragment ending where an unbreakable box
        // bars the cut has nowhere else to go, and round 24's blunter version, which refused both,
        // cost nine `css-multicol` pairs for that. The last band is the end of the flow, not a cut.
        let forced_over_a_count = bands[..bands.len() - 1].iter().any(|band| {
            edges.iter().any(|edge| {
                edge.by_counts
                    && edge.rank == Rank::Forbidden
                    && (edge.at - band.end).abs() < 0.5
            })
        });
        if forced_over_a_count {
            continue;
        }
        return candidate;
    }
    flow_height.max(shortest)
}

#[cfg(test)]
mod tests {
    use super::super::fragmentation::{cut_bands, Edge, Rank, Unit};
    use super::balance;

    fn edge(at: f32, rank: Rank, by_counts: bool) -> Edge {
        Edge {
            at,
            rank,
            by_counts,
        }
    }

    fn line(start: f32, end: f32) -> Unit {
        Unit::whole(start, end)
    }

    /// A 78px flow of three 26px lines, asked to balance into four columns. The only point between
    /// the first and second line is barred by `widows`/`orphans`, so a column of 26px could only be
    /// made by breaking where the counts say no: the balanced height is 52px instead ✓ (`balance`
    /// refuses the shorter candidate). Nothing in the corpus would say which of the two produced a
    /// 52 — this does.
    #[test]
    fn a_height_that_forces_a_count_barred_cut_is_not_balanced() {
        let edges = [
            edge(0.0, Rank::Legal, false),
            edge(26.0, Rank::Forbidden, true),
            edge(52.0, Rank::Legal, false),
        ];
        let units = [line(0.0, 26.0), line(26.0, 52.0), line(52.0, 78.0)];
        assert_eq!(balance(&edges, &units, &[], &[], 78.0, 4), 52.0);
    }

    /// The other half of the distinction, and the half that cost nine `css-multicol` pairs when it
    /// was not made (round 24): a point barred by *content* — an unbreakable box, a `break-inside`
    /// — does not veto the shorter height. The flow has to end somewhere, and refusing here balances
    /// into columns the references do not draw.
    #[test]
    fn a_cut_barred_only_by_the_content_still_balances_short() {
        let edges = [
            edge(0.0, Rank::Legal, false),
            edge(26.0, Rank::Forbidden, false),
            edge(52.0, Rank::Legal, false),
        ];
        let units = [line(0.0, 26.0), line(26.0, 52.0), line(52.0, 78.0)];
        assert_eq!(balance(&edges, &units, &[], &[], 78.0, 4), 26.0);
    }

    /// The candidate that cannot fit the columns at all is not chosen just because it is legal:
    /// four lines asked to balance into two columns give 52, not 26.
    #[test]
    fn a_height_that_overflows_the_columns_is_not_balanced() {
        let edges = [
            edge(0.0, Rank::Legal, false),
            edge(26.0, Rank::Legal, false),
            edge(52.0, Rank::Legal, false),
            edge(78.0, Rank::Legal, false),
        ];
        let units = [
            line(0.0, 26.0),
            line(26.0, 52.0),
            line(52.0, 78.0),
            line(78.0, 104.0),
        ];
        assert_eq!(balance(&edges, &units, &[], &[], 104.0, 2), 52.0);
        // And the cut that the height asks for is really there, at each column's end.
        let bands = cut_bands(&edges, &units, &[], 0.0, 52.0, 0.0, 104.0);
        assert_eq!(bands.len(), 2);
    }
}
