//! CSS vertical writing modes (`writing-mode` feature).
//!
//! Taffy is a horizontal-tb engine: `width`/x is the inline axis and `height`/+y the block axis.
//! Blitz runs each box's layout algorithm in the axes of the box's own writing mode and translates at
//! the boundary (see [`stylo_taffy::writing_mode`] for the axis mapping):
//!
//! - Style getters: a box's own algorithm reads its style in its own writing mode
//!   (`get_core_container_style`); the algorithm laying it out reads it in *that* algorithm's writing mode
//!   (`get_*_child_style`, `get_oof_item_style`, [`BaseDocument::child_layout_style`]).
//!   [`LayoutPassState::layout_wm`] tracks the writing mode of the running algorithm.
//! - Orthogonal flows ([`compute_child_layout_in_own_wm`]): when a box's writing mode differs from its
//!   parent's, the `LayoutInput` is transposed into the box's axes, its auto inline size is
//!   resolved to fit-content (css-writing-modes-3 §7.3.1), and the `LayoutOutput` is transposed
//!   back. Percentage padding on such a box resolves against the containing block's inline size
//!   ([`LayoutPassState::orthogonal_percent_basis`]).
//! - Geometry: `unrounded_layout` is written by the placing algorithm in *its* writing mode.
//!   [`physicalise_and_round_layout`] converts every layout to physical coordinates (mirroring
//!   the block axis for `*-rl` modes) and rounds it, replacing `taffy::round_layout`.
//!
//! [`compute_child_layout_in_own_wm`]: LayoutPassState::compute_child_layout_in_own_wm
//! [`physicalise_and_round_layout`]: LayoutPassState::physicalise_and_round_layout

use super::{BlockContext, LayoutPassState};
use crate::document::BaseDocument;
use crate::dom_node_id;
use crate::node::Node;
use style::computed_values::box_sizing::T as BoxSizing;
use style::values::computed::length_percentage::Unpacked as UnpackedLengthPercentage;
use style::values::computed::{
    LengthPercentage, MaxSize as StyloMaxSize, Overflow, Size as StyloSize,
};
use stylo_taffy::WritingMode;
use stylo_taffy::WritingModeExt;
use taffy::{
    AvailableSpace, AxisStaticEdge, AxisStaticPosition, Layout, LayoutInput, LayoutOutput, NodeId,
    Point, ResolveOrZero, RoundTree, RunMode, Size, TraversePartialTree,
};

/// The block-axis sizes a box fixes with its own style, in CSS pixels.
#[derive(Clone, Copy, Default)]
struct BlockSizeConstraints {
    /// A fixed block size.
    size: Option<f32>,
    /// A fixed min block size.
    min: Option<f32>,
    /// A fixed max block size.
    max: Option<f32>,
}

impl BlockSizeConstraints {
    /// css-writing-modes-3 §7.3.1, first candidate: the containing block's inner max size (if
    /// fixed) floored by its inner min size (if fixed).
    fn max_floored_by_min(self) -> Option<f32> {
        match (self.max, self.min) {
            (Some(max), min) => Some(min.map_or(max, |min| max.max(min))),
            (None, min) => min,
        }
    }

    /// css-writing-modes-3 §7.3.1, second candidate: the scrollport's inner size if fixed, else
    /// capped by its inner max size if fixed, floored by its inner min size if fixed.
    fn scrollport(self) -> Option<f32> {
        let capped = match (self.size, self.max) {
            (Some(size), Some(max)) => Some(size.min(max)),
            (size, max) => size.or(max),
        };
        capped.map(|size| self.min.map_or(size, |min| size.max(min)))
    }
}

/// A fixed length in CSS pixels. Percentages and `calc()` depend on the size being resolved, so
/// they are not fixed here.
fn fixed_px(value: &LengthPercentage) -> Option<f32> {
    match value.unpack() {
        UnpackedLengthPercentage::Length(len) => Some(len.px()),
        _ => None,
    }
}

fn fixed_size(value: &StyloSize) -> Option<f32> {
    match value {
        StyloSize::LengthPercentage(value) => fixed_px(&value.0),
        _ => None,
    }
}

fn fixed_max_size(value: &StyloMaxSize) -> Option<f32> {
    match value {
        StyloMaxSize::LengthPercentage(value) => fixed_px(&value.0),
        _ => None,
    }
}

impl BaseDocument {
    /// The writing mode in which the root element's layout algorithm runs: the HTML special case of
    /// css-writing-modes-3 §8 uses the `writing-mode` of its `<body>` child instead of its own.
    pub(crate) fn root_layout_wm(&self, root_id: crate::NodeId) -> WritingMode {
        let root = &self.nodes[root_id];
        let wm = root.writing_mode();
        if root.has_containment() {
            return wm;
        }
        root.children
            .iter()
            .map(|&child| &self.nodes[child])
            .find(|child| {
                child
                    .data
                    .downcast_element()
                    .is_some_and(|el| *el.name.local == *"body")
            })
            .filter(|body| !body.has_containment())
            .map(|body| body.writing_mode())
            .unwrap_or(wm)
    }
}

impl LayoutPassState<'_> {
    /// The writing mode in which `node_id`'s layout algorithm runs (the root's is resolved once per
    /// pass by [`BaseDocument::root_layout_wm`]).
    ///
    /// A node that inherits its writing mode from its parent (its computed value matches the
    /// parent's) inherits the parent's *used* value. This matters for the root element, whose used
    /// writing mode is the document's principal writing mode (css-writing-modes-3 §8.1): its own
    /// inline content and pseudo-elements follow the principal writing mode rather than the value
    /// the root element itself specifies.
    ///
    /// `horizontal-tb` is the initial value, so a computed value of it may equally well have been
    /// specified by the node itself, in which case it keeps its own writing mode. Only a
    /// non-initial value is treated as inherited (or propagated from an ancestor).
    #[inline]
    pub(crate) fn layout_wm_of(&self, node_id: crate::NodeId) -> WritingMode {
        let mut node_id = node_id;
        loop {
            if Some(node_id) == self.root_id {
                return self.root_wm;
            }
            let computed = self.nodes[node_id].writing_mode();
            if computed == WritingMode::empty() {
                return computed;
            }
            match self.nodes[node_id].parent {
                Some(parent) if self.nodes[parent].writing_mode() == computed => node_id = parent,
                _ => return computed,
            }
        }
    }

    /// The block-axis sizes `node_id` fixes with its own style, as inner sizes: for a `border-box`
    /// box the block-axis padding and border are subtracted.
    fn block_size_constraints(&self, node_id: crate::NodeId) -> BlockSizeConstraints {
        let node = &self.nodes[node_id];
        let Some(styles) = node.primary_styles() else {
            return BlockSizeConstraints::default();
        };
        let vertical = node.writing_mode().is_vertical();
        let (size, min, max) = if vertical {
            (
                styles.clone_width(),
                styles.clone_min_width(),
                styles.clone_max_width(),
            )
        } else {
            (
                styles.clone_height(),
                styles.clone_min_height(),
                styles.clone_max_height(),
            )
        };
        let mut constraints = BlockSizeConstraints {
            size: fixed_size(&size),
            min: fixed_size(&min),
            max: fixed_max_size(&max),
        };
        if styles.clone_box_sizing() == BoxSizing::BorderBox {
            let padding = styles.clone_padding();
            let border = styles.clone_border();
            let px = |value: &LengthPercentage| fixed_px(value).unwrap_or(0.0);
            let inset = if vertical {
                px(&padding.padding_left.0)
                    + px(&padding.padding_right.0)
                    + border.border_left_width.0.to_f32_px()
                    + border.border_right_width.0.to_f32_px()
            } else {
                px(&padding.padding_top.0)
                    + px(&padding.padding_bottom.0)
                    + border.border_top_width.0.to_f32_px()
                    + border.border_bottom_width.0.to_f32_px()
            };
            let inner = |value: Option<f32>| value.map(|value| (value - inset).max(0.0));
            constraints = BlockSizeConstraints {
                size: inner(constraints.size),
                min: inner(constraints.min),
                max: inner(constraints.max),
            };
        }
        constraints
    }

    /// Whether `node_id` establishes a scroll container (`overflow` other than `visible`/`clip`).
    fn is_scroll_container(&self, node_id: crate::NodeId) -> bool {
        let Some(styles) = self.nodes[node_id].primary_styles() else {
            return false;
        };
        let scrolls = |overflow: Overflow| {
            !matches!(overflow, Overflow::Visible | Overflow::Clip)
        };
        scrolls(styles.clone_overflow_x()) || scrolls(styles.clone_overflow_y())
    }

    /// The fallback size used for the auto inline size of an orthogonal flow whose containing
    /// block's block size is not definite (css-writing-modes-3 §7.3.1): the smallest of the
    /// containing block's inner max size (floored by its inner min size), the nearest ancestor
    /// scrollport's inner size (capped by its inner max size, floored by its inner min size) and
    /// the initial containing block.
    fn available_size_fallback(
        &self,
        containing_block: crate::NodeId,
        parent_wm: WritingMode,
    ) -> f32 {
        let viewport = self.stylist.device().au_viewport_size();
        let initial_containing_block = if parent_wm.is_vertical() {
            viewport.width.to_f32_px()
        } else {
            viewport.height.to_f32_px()
        };
        let mut available = initial_containing_block;

        if let Some(size) = self
            .block_size_constraints(containing_block)
            .max_floored_by_min()
        {
            available = available.min(size);
        }

        // Only the nearest scroll container is consulted: if it fixes no size, the initial
        // containing block applies rather than a scroll container further up the tree.
        let mut current = Some(containing_block);
        while let Some(node_id) = current {
            if self.is_scroll_container(node_id) {
                if let Some(size) = self.block_size_constraints(node_id).scrollport() {
                    available = available.min(size);
                }
                break;
            }
            current = self.nodes[node_id].layout_parent.get();
        }

        available
    }

    /// Lay out `node_id`, translating between the parent's writing mode and the node's own at an
    /// orthogonal-flow boundary.
    pub(crate) fn compute_child_layout_in_own_wm(
        &mut self,
        node_id: NodeId,
        inputs: LayoutInput,
        block_ctx: Option<&mut BlockContext<'_>>,
    ) -> LayoutOutput {
        let node_wm = self.layout_wm_of(dom_node_id(node_id));
        let parent_wm = core::mem::replace(&mut self.layout_wm, node_wm);
        // Set by `dispatch_child_layout` when the node turns out to be a column flex container.
        let parent_align_axis_is_inline =
            core::mem::replace(&mut self.current_align_axis_is_inline, false);

        let output = if node_wm.is_vertical() == parent_wm.is_vertical() {
            let mut output = self.compute_child_layout_in_current_wm(node_id, inputs, block_ctx);
            if node_wm.is_vertical() && node_wm.is_vertical_lr() != parent_wm.is_vertical_lr() {
                // Parallel writing modes with opposite block directions (`vertical-lr` in `vertical-rl`
                // or vice versa) share Taffy's axes but run the block axis the other way.
                let extent = output.size.height;
                for candidate in output.oof_candidates.as_mut_slice() {
                    candidate.static_position.y =
                        mirror_static_position(candidate.static_position.y, extent);
                }
            }
            output
        } else {
            self.compute_orthogonal_child_layout(node_id, inputs, parent_wm)
        };

        self.layout_wm = parent_wm;
        self.current_align_axis_is_inline = parent_align_axis_is_inline;
        output
    }

    fn compute_orthogonal_child_layout(
        &mut self,
        node_id: NodeId,
        inputs: LayoutInput,
        parent_wm: WritingMode,
    ) -> LayoutOutput {
        // The containing block's inline size, in the parent's axes. Percentage margins and padding
        // of the orthogonal child resolve against it (css-writing-modes-3 §7.2), and the child's
        // inline-axis margins reduce the space available to its inline size.
        let containing_block_inline_size = inputs.parent_size.width.unwrap_or(0.0);
        let percent_basis = self
            .orthogonal_percent_basis
            .replace((dom_node_id(node_id), containing_block_inline_size));

        let mut inputs = inputs.transpose();
        // An orthogonal box is held whole in the parent flow: its own block axis is not the
        // one the parent fragments along, so the parent's fragmentainer must not cut inside it,
        // and page names inside it belong to its flow, not the parent's page sequence.
        inputs.fragmentainer = None;
        inputs.break_token = None;
        inputs.page_name = None;
        inputs.running_page_name = None;
        inputs.page_has_content = false;
        inputs.suppress_page_name_breaks = true;

        // A block container stretches its in-flow children's inline size and passes it as a known
        // dimension. For an orthogonal child that is its block size, which is content-sized.
        // (An out-of-flow box's known dimensions come from its insets and are kept.)
        let node = &self.nodes[dom_node_id(node_id)];
        let placed_by_block_container = !self.is_out_of_flow(node_id)
            && node
                .layout_parent
                .get()
                .map(|parent| self.nodes[parent].taffy_display() == taffy::Display::Block)
                .unwrap_or(true);
        if placed_by_block_container
            && taffy::CoreStyle::size(&node.layout_style())
                .height
                .is_auto()
        {
            inputs.known_dimensions.height = None;
            inputs.known_dimensions_are_definite.height = false;
        }

        let is_intrinsic_inline_measurement = inputs.axis == taffy::RequestedAxis::Horizontal
            && matches!(
                inputs.available_space.width,
                AvailableSpace::MinContent | AvailableSpace::MaxContent
            );

        if inputs.run_mode != RunMode::PerformHiddenLayout
            && inputs.known_dimensions.width.is_none()
            && !is_intrinsic_inline_measurement
        {
            let inline_size =
                taffy::CoreStyle::size(&self.nodes[dom_node_id(node_id)].layout_style()).width;
            if inline_size.is_auto() {
                // css-writing-modes-3 §7.3.1/§7.3.2: an auto inline size in an orthogonal flow is
                // fit-content against the available space in that axis: the containing block's
                // block size if definite, else the fallback size from `available_size_fallback`.
                // The child's inline-axis margins sit outside its inline size, so they reduce the
                // space available to it. They resolve against the containing block's inline size
                // (§7.2) — note that `inputs.parent_size` has been transposed into the child's
                // axes and therefore cannot be used to resolve them.
                let inline_margins = {
                    let margin = taffy::CoreStyle::margin(
                        &self.nodes[dom_node_id(node_id)].layout_style(),
                    );
                    let resolve = |value: taffy::LengthPercentageAuto| {
                        value.resolve_or_zero(
                            Some(containing_block_inline_size),
                            super::resolve_calc_value,
                        )
                    };
                    resolve(margin.left) + resolve(margin.right)
                };
                let available = match (inputs.available_space.width, inputs.parent_size.width) {
                    // A definite available space has already had the child's margins subtracted.
                    (AvailableSpace::Definite(size), _) => size,
                    (_, Some(size)) => size - inline_margins,
                    _ => {
                        let containing_block =
                            self.nodes[dom_node_id(node_id)].layout_parent.get();
                        let fallback = match containing_block {
                            Some(containing_block) => {
                                self.available_size_fallback(containing_block, parent_wm)
                            }
                            None => {
                                let viewport = self.stylist.device().au_viewport_size();
                                if parent_wm.is_vertical() {
                                    viewport.width.to_f32_px()
                                } else {
                                    viewport.height.to_f32_px()
                                }
                            }
                        };
                        fallback - inline_margins
                    }
                };
                let measure = |doc: &mut Self, available_space: AvailableSpace| {
                    let measure_inputs = LayoutInput {
                        run_mode: RunMode::ComputeSize,
                        axis: taffy::RequestedAxis::Horizontal,
                        known_dimensions: Size {
                            width: None,
                            height: inputs.known_dimensions.height,
                        },
                        available_space: Size {
                            width: available_space,
                            height: inputs.available_space.height,
                        },
                        ..inputs
                    };
                    doc.compute_child_layout_in_current_wm(node_id, measure_inputs, None)
                        .size
                        .width
                };
                let max_content = measure(self, AvailableSpace::MaxContent);
                let min_content = measure(self, AvailableSpace::MinContent);
                inputs.known_dimensions.width = Some(available.min(max_content).max(min_content));
                inputs.known_dimensions_are_definite.width = true;
            } else if let taffy::ExpandedDimension::Percent(percent) = inline_size.expand() {
                // css-writing-modes-3 §7.3.2: a percentage inline size in an orthogonal flow
                // resolves against the containing block's block size. Taffy does that itself when
                // `parent_size` provides the block size, but when the containing block's block
                // size is indefinite the percentage falls back to the §7.3.1 fallback size.
                if inputs.parent_size.width.is_none() {
                    let containing_block = self.nodes[dom_node_id(node_id)].layout_parent.get();
                    let fallback = match containing_block {
                        Some(containing_block) => {
                            self.available_size_fallback(containing_block, parent_wm)
                        }
                        None => {
                            let viewport = self.stylist.device().au_viewport_size();
                            if parent_wm.is_vertical() {
                                viewport.width.to_f32_px()
                            } else {
                                viewport.height.to_f32_px()
                            }
                        }
                    };
                    // The percentage resolves to a content-box size, but `known_dimensions` is a
                    // border-box size, so add the inline-axis padding and border.
                    let style = self.nodes[dom_node_id(node_id)].layout_style();
                    let resolve = |value: taffy::LengthPercentage| {
                        value.resolve_or_zero(
                            Some(containing_block_inline_size),
                            super::resolve_calc_value,
                        )
                    };
                    let padding = taffy::CoreStyle::padding(&style);
                    let border = taffy::CoreStyle::border(&style);
                    let inline_inset = resolve(padding.left)
                        + resolve(padding.right)
                        + resolve(border.left)
                        + resolve(border.right);
                    inputs.known_dimensions.width = Some(percent * fallback + inline_inset);
                    inputs.known_dimensions_are_definite.width = true;
                }
            }
        }

        let mut output = self.compute_child_layout_in_current_wm(node_id, inputs, None);
        self.orthogonal_percent_basis = percent_basis;
        transpose_static_positions(&mut output, self.layout_wm, parent_wm);

        // `LayoutOutput::transpose` drops the baselines, because a baseline is a block-axis
        // quantity in the child's frame and the parent's inline axis cannot carry it. The line
        // that places an atomic inline still needs one: it aligns the box's own baseline — the
        // baseline of its last line box (CSS2 §10.8.1) — to the line's, and a box that has none
        // is put on the line's baseline by its bottom margin edge instead. The two placements
        // differ by the box's half-leading, and for a `text-combine-upright` composition, whose
        // one-em square is laid out as an orthogonal inline-block, that is the difference between
        // its bottom edge and its centre landing on the line's central baseline (§4.2, §4.4).
        let baselines = output.baselines;
        let mut output = output.transpose();
        output.baselines = baselines;
        // The orthogonal island took no part in the parent's page-name sequence and cannot
        // hand the parent a continuation in its own block axis.
        output.break_token = None;
        output.page_name = None;
        output.has_page_content = false;
        output
    }

    /// Convert every `unrounded_layout` (written in the writing mode of the box that placed it) to
    /// physical coordinates and optionally snap it into `final_layout`. When snapping is enabled,
    /// rounding is applied to cumulative physical positions so adjacent boxes never gain gaps or
    /// overlaps.
    pub(crate) fn physicalise_and_round_layout(&mut self, root: NodeId, round: bool) {
        // A paged document's root is laid out against the page area, and a `vertical-rl` page
        // mirrors its flow inside exactly that area; a screen document mirrors inside the
        // viewport.
        let viewport = match self.page_box.as_ref() {
            Some(page) => page.area(),
            None => {
                let viewport = self.stylist.device().au_viewport_size();
                Size {
                    width: viewport.width.to_f32_px(),
                    height: viewport.height.to_f32_px(),
                }
            }
        };
        let root_wm = self.layout_wm_of(dom_node_id(root));
        self.physicalise_and_round_inner(root, root_wm, viewport, Point::ZERO, Point::ZERO, round);
    }

    fn physicalise_and_round_inner(
        &mut self,
        node_id: NodeId,
        placer_wm: WritingMode,
        placer_size: Size<f32>,
        parent_pos: Point<f32>,
        rounded_parent_pos: Point<f32>,
        round: bool,
    ) {
        let unrounded = physical_layout(self.get_unrounded_layout(node_id), placer_wm, placer_size);

        let pos = Point {
            x: parent_pos.x + unrounded.location.x,
            y: parent_pos.y + unrounded.location.y,
        };
        let size = unrounded.size;
        let (layout, child_rounded_pos) = if round {
            // As in `taffy::round_layout`: round cumulative physical edges so adjacent boxes do
            // not gain gaps or overlaps.
            let rounded_pos = Point {
                x: pos.x.round(),
                y: pos.y.round(),
            };
            let rounded_end = Point {
                x: (pos.x + size.width).round(),
                y: (pos.y + size.height).round(),
            };
            let from_left = |v: f32| (pos.x + v).round() - rounded_pos.x;
            let from_top = |v: f32| (pos.y + v).round() - rounded_pos.y;
            let from_right = |v: f32| rounded_end.x - (pos.x + size.width - v).round();
            let from_bottom = |v: f32| rounded_end.y - (pos.y + size.height - v).round();

            let mut layout = unrounded;
            layout.location = Point {
                x: rounded_pos.x - rounded_parent_pos.x,
                y: rounded_pos.y - rounded_parent_pos.y,
            };
            layout.size = Size {
                width: rounded_end.x - rounded_pos.x,
                height: rounded_end.y - rounded_pos.y,
            };
            layout.scrollbar_size = unrounded.scrollbar_size.map(f32::round);
            layout.border = taffy::Rect {
                left: from_left(unrounded.border.left),
                right: from_right(unrounded.border.right),
                top: from_top(unrounded.border.top),
                bottom: from_bottom(unrounded.border.bottom),
            };
            layout.padding = taffy::Rect {
                left: from_left(unrounded.padding.left),
                right: from_right(unrounded.padding.right),
                top: from_top(unrounded.padding.top),
                bottom: from_bottom(unrounded.padding.bottom),
            };
            let overflow = unrounded.scrollable_overflow_rect;
            layout.scrollable_overflow_rect = taffy::Rect {
                left: from_left(overflow.left),
                right: from_left(overflow.right),
                top: from_top(overflow.top),
                bottom: from_top(overflow.bottom),
            };
            (layout, rounded_pos)
        } else {
            // `physical_layout` changes axes and mirrors vertical-rl coordinates, but keeps the
            // original fractional geometry. Pass the unrounded cumulative position to children.
            (unrounded, pos)
        };

        // `unrounded_layout` is left in the placer's writing mode: Taffy's cache may skip re-placing
        // this node on a later layout, and only `final_layout` is read downstream.
        self.set_final_layout(node_id, &layout);

        let dom_id = dom_node_id(node_id);
        let wm = self.layout_wm_of(dom_id);
        self.node_from_id_mut(node_id)
            .layout_data_mut()
            .writing_mode = wm;
        // A table's grid is cached once; later pages rebuild their fragments from the
        // grid's unrounded cell layouts, so physicalising every cell again is wasted work.
        let skip_table_children = self.nodes[dom_id].flags.is_table_root()
            && self.nodes[dom_id].layout_data().table_grid_cache.is_some()
            && !self.physicalised_tables.insert(dom_id);
        if skip_table_children {
            return;
        }
        for index in 0..self.child_count(node_id) {
            let child = self.get_child_id(node_id, index);
            if !self.is_out_of_flow(child) {
                self.physicalise_and_round_inner(child, wm, size, pos, child_rounded_pos, round);
            }
        }
        for index in 0..self.hoisted_child_count(node_id) {
            let child = self.get_hoisted_child_id(node_id, index);
            self.physicalise_and_round_inner(child, wm, size, pos, child_rounded_pos, round);
        }
    }
}

/// Map the static positions of `output`'s out-of-flow candidates (relative to the border box of a
/// node laid out in `child_wm`) into `parent_wm`, ahead of [`LayoutOutput::transpose`],
/// which leaves them untouched. The block axis of `vertical-rl` runs against Taffy's
/// coordinate, so that coordinate is mirrored within the node's size.
fn transpose_static_positions(
    output: &mut LayoutOutput,
    child_wm: WritingMode,
    parent_wm: WritingMode,
) {
    if output.oof_candidates.is_empty() {
        return;
    }
    let vertical_wm = if child_wm.is_vertical() {
        child_wm
    } else {
        parent_wm
    };
    let mirror_block = !vertical_wm.is_vertical_lr();
    let size = output.size;
    for candidate in output.oof_candidates.as_mut_slice() {
        let Point { mut x, mut y } = candidate.static_position;
        if mirror_block {
            if child_wm.is_vertical() {
                y = mirror_static_position(y, size.height);
            } else {
                x = mirror_static_position(x, size.width);
            }
        }
        candidate.static_position = Point { x: y, y: x };
    }
}

fn mirror_static_position(position: AxisStaticPosition, extent: f32) -> AxisStaticPosition {
    let flip = |edge: AxisStaticEdge| match edge {
        AxisStaticEdge::Start => AxisStaticEdge::End,
        AxisStaticEdge::End => AxisStaticEdge::Start,
        AxisStaticEdge::Center => AxisStaticEdge::Center,
    };
    AxisStaticPosition {
        area: taffy::Line {
            start: extent - position.area.end,
            end: extent - position.area.start,
        },
        align: taffy::AxisStaticAlign {
            keyword: flip(position.align.keyword),
            fallback: flip(position.align.fallback),
            ..position.align
        },
    }
}

/// `logical`, written by a placing algorithm running in `placer_wm` within a box of physical size
/// `placer_size`, in physical coordinates.
fn physical_layout(logical: Layout, placer_wm: WritingMode, placer_size: Size<f32>) -> Layout {
    if !placer_wm.is_vertical() {
        return logical;
    }
    Layout {
        location: Point {
            x: if placer_wm.is_vertical_lr() {
                logical.location.y
            } else {
                placer_size.width - logical.location.y - logical.size.height
            },
            y: logical.location.x,
        },
        size: logical.size.transpose(),
        scrollbar_size: logical.scrollbar_size.transpose(),
        scrollable_overflow_rect: logical.scrollable_overflow_rect.transpose(),
        border: placer_wm.physical_rect(logical.border),
        padding: placer_wm.physical_rect(logical.padding),
        margin: placer_wm.physical_rect(logical.margin),
        ..logical
    }
}

impl BaseDocument {
    /// `node_id`'s document-relative position and unrounded layout in physical coordinates, for
    /// CSSOM geometry. `unrounded_layout` itself is left in the placing algorithm's writing mode (see
    /// [`LayoutPassState::physicalise_and_round_layout`]), so the containing-block chain is
    /// physicalised root-down in a single descent, each box in its placer's writing mode and size.
    pub(crate) fn physical_unrounded_geometry(
        &self,
        node_id: crate::NodeId,
    ) -> (crate::util::Point<f32>, Layout) {
        // Without a vertical box on the containing-block chain there is nothing to physicalise.
        let mut pos = crate::util::Point { x: 0.0, y: 0.0 };
        let mut has_vertical = false;
        // A screen fragment walk lends every node its rounded physical layout in place of the
        // logical `unrounded_layout` (see `resolve_screen_fragmentation_v2`). When the whole
        // chain already holds physical layouts, physicalising it again would transpose a
        // vertical subtree twice; the accumulated positions are the physical answer.
        let mut physical = true;
        let mut current = Some(node_id);
        while let Some(id) = current {
            let node = &self.nodes[id];
            pos.x += node.unrounded_layout().location.x - node.scroll_offset().x as f32;
            pos.y += node.unrounded_layout().location.y - node.scroll_offset().y as f32;
            has_vertical |= node.layout_data().writing_mode.is_vertical();
            physical &= *node.unrounded_layout() == *node.final_layout();
            current = node.containing_block();
        }
        if !has_vertical || physical {
            return (pos, *self.nodes[node_id].unrounded_layout());
        }

        let root_id = self.try_root_element().map(|root| root.id);
        let node = &self.nodes[node_id];
        let (mut pos, placer_wm, placer_size) = self.placer_geometry(node, node_id, root_id);
        let layout = physical_layout(*node.unrounded_layout(), placer_wm, placer_size);
        pos.x += layout.location.x - node.scroll_offset().x as f32;
        pos.y += layout.location.y - node.scroll_offset().y as f32;
        (pos, layout)
    }

    /// Document-relative position, writing mode and physical size of the box that places `node`.
    fn placer_geometry(
        &self,
        node: &Node,
        node_id: crate::NodeId,
        root_id: Option<crate::NodeId>,
    ) -> (crate::util::Point<f32>, WritingMode, Size<f32>) {
        let Some(placer_id) = node.containing_block().filter(|_| Some(node_id) != root_id) else {
            // The root's containing block is the page area in print and the viewport on screen.
            let viewport = match self.page_box.as_ref() {
                Some(page) => page.area(),
                None => {
                    let viewport = self.stylist.device().au_viewport_size();
                    Size {
                        width: viewport.width.to_f32_px(),
                        height: viewport.height.to_f32_px(),
                    }
                }
            };
            let wm = root_id.map_or(WritingMode::empty(), |root| {
                self.nodes[root].layout_data().writing_mode
            });
            return (crate::util::Point { x: 0.0, y: 0.0 }, wm, viewport);
        };

        let placer = &self.nodes[placer_id];
        let (mut pos, grand_wm, grand_size) = self.placer_geometry(placer, placer_id, root_id);
        let logical = placer.unrounded_layout();
        let (location, size) = if grand_wm.is_vertical() {
            let physical = physical_layout(*logical, grand_wm, grand_size);
            (physical.location, physical.size)
        } else {
            (logical.location, logical.size)
        };
        pos.x += location.x - placer.scroll_offset().x as f32;
        pos.y += location.y - placer.scroll_offset().y as f32;
        (pos, placer.layout_data().writing_mode, size)
    }
}
