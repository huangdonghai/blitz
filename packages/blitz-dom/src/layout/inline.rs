use blitz_traits::node_id::NodeId;
use parley::layout::{Alignment, BoxBreakData, BreakLines, BreakerState, PositionedLayoutItem};
use parley::{AlignmentOptions, BreakReason, IndentOptions, YieldData};
use style::values::specified::box_::{DisplayInside, DisplayOutside};
use style::values::{
    computed::{BaselineSource, CSSPixelLength, Contain},
    generics::text::GenericTextIndent,
};
use taffy::{
    AvailableSpace, AxisStaticPosition, BlockContainerStyle, BlockContext, BlockFormattingContext,
    BoxSizing, BreakToken, BreakTokenKind, CollapsibleMarginSet, CompactLength, CoreStyle as _,
    Direction, LayoutInput, LayoutOutput, LayoutPartialTree as _, MaybeMath as _, MaybeResolve as _,
    OofCandidate, OofCandidates, OofItemStyle, OofPositioningArea, Overflow, Point, RequestedAxis,
    ResolveOrZero as _, RunMode, Size, SizingMode,
};

#[cfg(feature = "floats")]
use taffy::{BlockItemStyle as _, Clear, Float, prelude::TaffyMaxContent};

use stylo_taffy::StyleFlags;

use super::resolve_calc_value;
use crate::layout::LayoutPassState;
#[cfg(feature = "writing-mode")]
use crate::node::{TextOrientation, VerticalTextPaint};
use crate::node::{
    InlineNoteFragment, InlineNoteSource, InterlineAnchor, InterlineLine, InterlineNoteStream,
    InterlinePart, RubyPair, RubyPlacement, RubySide, TextBrush, TextLayout,
};
use crate::stylo_to_parley;

#[derive(Clone)]
pub(crate) struct InlineFragmentCache {
    inputs: taffy::tree::LayoutInput,
    scale_bits: u32,
    base_final_size: Size<f32>,
    content_box_inset: taffy::Rect<f32>,
    first_baseline: Option<f32>,
    last_baseline: Option<f32>,
    scrollable_overflow_rect: taffy::Rect<f32>,
    oof_position_inset: taffy::Rect<f32>,
    has_styles_preventing_being_collapsed_through: bool,
    measured_height: f32,
}

/// Layout inputs that determine the pre-fragmentation inline layout, without the
/// page-dependent fragmentainer/break-token fields.
fn canonical_inline_inputs(mut inputs: taffy::tree::LayoutInput) -> taffy::tree::LayoutInput {
    inputs.fragmentainer = None;
    inputs.break_token = None;
    inputs.page_name = None;
    inputs.running_page_name = None;
    inputs.page_has_content = false;
    inputs.suppress_page_name_breaks = false;
    inputs
}

#[cfg(feature = "writing-mode")]
fn text_orientation(sideways: bool, upright: bool) -> TextOrientation {
    if sideways {
        TextOrientation::Sideways
    } else if upright {
        TextOrientation::Upright
    } else {
        TextOrientation::Mixed
    }
}

/// Resolve each ruby annotation against the inline box geometry of its base and annotation
/// spans. The returned offsets are relative to the current line, so later line-block shifts
/// and the writing-mode transform apply to base and annotation together.
pub(super) fn resolve_ruby_placements(
    layout: &parley::layout::Layout<TextBrush>,
    pairs: &[RubyPair],
    block_axis_starts_at_right: Option<bool>,
) -> Vec<RubyPlacement> {
    struct AnnotationRun {
        range: std::ops::Range<usize>,
        natural_start: f32,
        width: f32,
    }

    let mut placements = Vec::new();
    for pair in pairs {
        for (line_index, line) in layout.lines().enumerate() {
            let line_range = line.text_range();
            let has_base_on_line = pair.base_ranges.iter().any(|base| {
                base.start < line_range.end && line_range.start < base.end
            });
            let has_annotation_on_line = pair.annotation_range.start < line_range.end
                && line_range.start < pair.annotation_range.end;
            if !has_base_on_line && !has_annotation_on_line {
                continue;
            }
            let mut base_top = f32::INFINITY;
            let mut base_bottom = f32::NEG_INFINITY;
            let mut base_inline_start = f32::INFINITY;
            let mut base_inline_end = f32::NEG_INFINITY;
            let mut annotation_top = f32::INFINITY;
            let mut annotation_bottom = f32::NEG_INFINITY;
            let mut annotation_runs = Vec::new();

            for item in line.items() {
                let parley::PositionedLayoutItem::GlyphRun(glyph_run) = item else {
                    continue;
                };
                let metrics = glyph_run.run().font_metrics();
                // Ruby base and annotation margin boxes enclose their font content areas. The
                // span's positive half-leading belongs to ordinary line construction, not the
                // no-gap stack between ruby containers.
                let (over, under) = (metrics.ascent, metrics.descent);
                let baseline = glyph_run.baseline();
                let mut pen = glyph_run.offset();
                let mut run_start = usize::MAX;
                let mut run_end = 0usize;
                let mut has_annotation = false;

                for cluster in glyph_run.visual_clusters() {
                    let range = cluster.text_range();
                    let is_base = pair
                        .base_ranges
                        .iter()
                        .any(|base| base.start <= range.start && range.start < base.end);
                    let is_annotation = pair.annotation_range.start <= range.start
                        && range.start < pair.annotation_range.end;
                    if is_base {
                        base_top = base_top.min(baseline - over);
                        base_bottom = base_bottom.max(baseline + under);
                        base_inline_start = base_inline_start.min(pen);
                        base_inline_end = base_inline_end.max(pen + cluster.advance());
                    }
                    if is_annotation {
                        has_annotation = true;
                        annotation_top = annotation_top.min(baseline - over);
                        annotation_bottom = annotation_bottom.max(baseline + under);
                        run_start = run_start.min(range.start);
                        run_end = run_end.max(range.end);
                    }
                    pen += cluster.advance();
                }

                if has_annotation && run_start < run_end {
                    let (natural_start, natural_end) = glyph_run.positioned_glyphs().fold(
                        (f32::INFINITY, f32::NEG_INFINITY),
                        |(start, end), glyph| {
                            (start.min(glyph.x), end.max(glyph.x + glyph.advance))
                        },
                    );
                    if natural_start.is_finite() && natural_end.is_finite() {
                        annotation_runs.push(AnnotationRun {
                            range: run_start..run_end,
                            natural_start,
                            width: (natural_end - natural_start).max(0.0),
                        });
                    }
                }
            }

            if !base_top.is_finite()
                || !base_bottom.is_finite()
                || !base_inline_start.is_finite()
                || !base_inline_end.is_finite()
                || !annotation_top.is_finite()
                || !annotation_bottom.is_finite()
                || annotation_runs.is_empty()
            {
                continue;
            }

            let mut side = pair.side;
            if block_axis_starts_at_right == Some(false) {
                side = match side {
                    RubySide::Over => RubySide::Under,
                    RubySide::Under => RubySide::Over,
                };
            }
            let block_offset = match side {
                RubySide::Over => base_top - annotation_bottom,
                RubySide::Under => base_bottom - annotation_top,
            };
            let annotation_width: f32 = annotation_runs.iter().map(|run| run.width).sum();
            let base_center = (base_inline_start + base_inline_end) * 0.5;
            let mut prefix = 0.0;
            for run in annotation_runs {
                let target_start = base_center - annotation_width * 0.5 + prefix;
                placements.push(RubyPlacement {
                    annotation_range: run.range,
                    line_index,
                    inline_offset: target_start - run.natural_start,
                    block_offset,
                });
                prefix += run.width;
            }
        }
    }
    placements
}

fn interline_slot_geometry(
    body_lines: &[parley::Line<'_, TextBrush>],
    full_width: f32,
    slot: usize,
    rtl: bool,
) -> (f32, f32) {
    let (mut min, mut max) = body_lines.get(slot).map_or((0.0, full_width), |line| {
        let metrics = line.metrics();
        (metrics.inline_min_coord, metrics.inline_max_coord)
    });
    if slot == 0
        && let Some(line) = body_lines.first()
    {
        let indent = line.metrics().indent;
        if rtl {
            max = max.min(full_width - indent);
        } else {
            min = min.max(indent);
        }
    }
    if rtl { (-max, -min) } else { (min, max) }
}

const INTERLINE_FIT_EPSILON: f32 = 0.01;
type InterlineRange = (f32, f32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct InterlineSlot {
    body_line: usize,
    // A segment's extra slots follow its last body line, before the next segment.
    continuation: usize,
}

impl InterlineSlot {
    fn body(body_line: usize) -> Self {
        Self {
            body_line,
            continuation: 0,
        }
    }
}

/// Positions are measured along the logical inline axis, increasing in reading order.
struct InterlineSlots {
    bounds: Vec<InterlineRange>,
    segment_ends: Vec<usize>,
    continuation: InterlineRange,
    occupied: std::collections::HashMap<InterlineSlot, Vec<InterlineRange>>,
    rtl: bool,
}

impl InterlineSlots {
    fn segment_start(&self, slot: InterlineSlot) -> usize {
        self.segment_ends
            .partition_point(|&end| end < slot.body_line)
            .checked_sub(1)
            .map_or(0, |index| self.segment_ends[index] + 1)
    }

    fn next(&self, slot: InterlineSlot) -> InterlineSlot {
        if slot.continuation > 0 || self.segment_ends.binary_search(&slot.body_line).is_ok() {
            InterlineSlot {
                continuation: slot.continuation + 1,
                ..slot
            }
        } else {
            InterlineSlot::body(slot.body_line + 1)
        }
    }

    fn bounds(&self, slot: InterlineSlot) -> InterlineRange {
        if slot.continuation == 0 {
            self.bounds[slot.body_line]
        } else {
            self.continuation
        }
    }

    fn occupy(&mut self, slot: InterlineSlot, span: InterlineRange) {
        if span.0 < span.1 {
            self.occupied.entry(slot).or_default().push(span);
        }
    }

    fn free_ranges(&self, slot: InterlineSlot) -> Vec<InterlineRange> {
        let (start, end) = self.bounds(slot);
        let mut occupied = self.occupied.get(&slot).cloned().unwrap_or_default();
        occupied.sort_by(|left, right| left.0.total_cmp(&right.0));
        let mut gaps = Vec::new();
        let mut cursor = start;
        for (left, right) in occupied {
            let gap_end = left.min(end);
            if gap_end > cursor {
                gaps.push((cursor, gap_end));
            }
            cursor = cursor.max(right);
        }
        if end > cursor {
            gaps.push((cursor, end));
        }
        gaps
    }

    /// The space left after a slot's existing content, ending at the row end.
    /// An interior gap between earlier notes is not this note's to take.
    fn tail_range(&self, slot: InterlineSlot) -> Option<InterlineRange> {
        let (_, end) = self.bounds(slot);
        self.free_ranges(slot)
            .into_iter()
            .last()
            .filter(|gap| gap.1 >= end - INTERLINE_FIT_EPSILON)
    }

    /// The ordinary stream resumes at its cursor, after any fragments already in this slot.
    fn forward_range(&self, slot: &mut InterlineSlot) -> (InterlineRange, bool) {
        loop {
            let (start, end) = self.bounds(*slot);
            let Some(occupied) = self.occupied.get(slot) else {
                return ((start, end), false);
            };
            let cursor = occupied
                .iter()
                .fold(start, |cursor, &(_, end)| cursor.max(end));
            if end - cursor > INTERLINE_FIT_EPSILON {
                return ((cursor, end), true);
            }
            *slot = self.next(*slot);
        }
    }

    fn set_breaker_range(&self, breaker: &mut BreakLines<'_, TextBrush>, range: InterlineRange) {
        let state = breaker.state_mut();
        state.set_line_x(if self.rtl { -range.1 } else { range.0 });
        state.set_line_max_advance((range.1 - range.0).max(0.0));
    }
}

struct InterlineExtent {
    advance: f32,
    width: f32,
    before: f32,
    after: f32,
    can_justify: bool,
}

/// Use positioned items to include contextual spacing, inline edges and atomic children.
/// The breaker's advance can differ from this advance after punctuation or autospace resolves.
fn interline_extent(line: parley::Line<'_, TextBrush>, rtl: bool) -> InterlineExtent {
    let metrics = line.metrics();
    let origin = metrics.inline_min_coord;
    let mut min = origin;
    let mut max = origin;
    let mut advance = 0.0;
    for item in line.items() {
        let (x, width, before, after) = match item {
            PositionedLayoutItem::GlyphRun(run) => {
                let (before, after) = run.hanging_punctuation_advance();
                let width = run.advance();
                advance += width + if rtl { 0.0 } else { after };
                (run.offset(), width, if rtl { 0.0 } else { before }, after)
            }
            PositionedLayoutItem::InlineBox(inline_box)
                if matches!(
                    inline_box.kind,
                    parley::InlineBoxKind::InFlow
                        | parley::InlineBoxKind::InlineEdge
                        | parley::InlineBoxKind::CustomInFlow
                        | parley::InlineBoxKind::CustomInFlowCentered
                ) =>
            {
                advance += inline_box.width;
                (inline_box.x, inline_box.width, 0.0, 0.0)
            }
            _ => continue,
        };
        min = min.min(x - before);
        max = max.max(x + width + after);
    }
    let width = (advance - metrics.hanging_advance).max(0.0);
    let (before, after) = if rtl {
        (
            max - origin - advance,
            origin + metrics.hanging_advance - min,
        )
    } else {
        (origin - min, max - origin - width)
    };
    InterlineExtent {
        advance,
        width,
        before: before.max(0.0),
        after: after.max(0.0),
        can_justify: line.can_justify_interior(),
    }
}

struct EndNoteTrialLine {
    slot: InterlineSlot,
    range: InterlineRange,
    extent: InterlineExtent,
    reason: BreakReason,
}

struct EndNoteTrial {
    lines: Vec<EndNoteTrialLine>,
}

/// Break one note through a sequence of row ranges with the ordinary line
/// breaker. A row that already holds notes is a hard limit; an empty row may
/// keep a single indivisible item that overflows it.
fn trial_end_anchored_note(
    breaker: &mut BreakLines<'_, TextBrush>,
    checkpoint: &BreakerState,
    marker: &BoxBreakData,
    slots: &InterlineSlots,
    ranges: &[(InterlineSlot, InterlineRange)],
    marker_count: usize,
    allow_overflow: bool,
) -> Option<EndNoteTrial> {
    breaker.revert_to(checkpoint.clone());
    resolve_interline_marker(breaker, marker, 0.0, parley::InlineBoxKind::CustomInFlow);
    let mut lines = Vec::new();
    for &(slot, range) in ranges {
        slots.set_breaker_range(breaker, range);
        // A line that stops before the slot's inline end is not a line end for
        // the note: a mid-row anchor must not leave its punctuation hanging in
        // space that belongs to whatever follows the anchor.
        let row_end = slots.bounds(slot).1;
        breaker.set_line_end_hanging(range.1 >= row_end - INTERLINE_FIT_EPSILON);
        let (reason, finished) = loop {
            match breaker.break_next()? {
                YieldData::LineBreak(line) => {
                    break (line.reason, line.reason == BreakReason::None);
                }
                YieldData::InlineBoxBreak(next)
                    if interline_marker_index(next.inline_box_id, marker_count).is_some() =>
                {
                    // Leave the next marker unconsumed so it yields on the next fragment.
                    breaker.break_current_line();
                    break (BreakReason::None, true);
                }
                YieldData::InlineBoxBreak(next) => {
                    resolve_interline_marker(breaker, &next, 0.0, parley::InlineBoxKind::OutOfFlow);
                }
                YieldData::MaxHeightExceeded(_) => {
                    unreachable!("interline slots have no height limit")
                }
            }
        };
        let extent = breaker.with_last_line(|line| interline_extent(line, slots.rtl))?;
        let overflow_allowed = allow_overflow && !slots.occupied.contains_key(&slot);
        if !overflow_allowed && extent.width > range.1 - range.0 + INTERLINE_FIT_EPSILON {
            return None;
        }
        lines.push(EndNoteTrialLine {
            slot,
            range,
            extent,
            reason,
        });
        if finished {
            return Some(EndNoteTrial { lines });
        }
    }
    None
}

struct PositionedEndNoteLine {
    slot: InterlineSlot,
    range: InterlineRange,
    occupied: InterlineRange,
    advance: f32,
    justify: bool,
}

impl EndNoteTrial {
    fn position(
        self,
        slots: &InterlineSlots,
        anchor: Option<InterlineSlot>,
        alignment: Alignment,
        justify_body: bool,
        min_width: f32,
        first_tail: bool,
    ) -> Option<Vec<PositionedEndNoteLine>> {
        let last = self.lines.last()?;
        if anchor.is_some_and(|slot| last.slot != slot || last.extent.width <= 0.0) {
            return None;
        }
        // Splitting off a sliver of a note reads worse than letting it end early.
        if self.lines.len() > 1
            && self
                .lines
                .iter()
                .take(self.lines.len() - 1)
                .any(|line| line.extent.width < min_width * 2.5)
            && (anchor.is_some() || self.lines.len() > 1)
        {
            return None;
        }
        let last_index = self.lines.len() - 1;
        let single = self.lines.len() == 1;
        let lines = self
            .lines
            .into_iter()
            .enumerate()
            .map(|(index, line)| {
                let (start, end) = line.range;
                let extent = line.extent;
                let last = index == last_index;
                let free = (end - start - extent.width).max(0.0);
                // Only a fragment that fills its line is stretched. A partial last
                // line keeps its natural spacing and starts at the line's start edge
                // (`justify`/`left`); the rest of the line stays empty, so its text
                // may end short of `P`.
                let last_cut_at_start = last
                    && anchor.is_some()
                    && index != 0
                    && matches!(alignment, Alignment::Justify | Alignment::Left);
                let justify = !last
                    && extent.can_justify
                    && free <= extent.width
                    && justify_body
                    && line.reason == BreakReason::Regular;
                let offset = if anchor.is_none() {
                    if single {
                        start
                    } else if index == 0 && first_tail && !justify {
                        end - extent.width
                    } else {
                        start
                    }
                } else if last_cut_at_start {
                    start
                } else if justify {
                    start
                } else if last {
                    end - extent.width
                } else if index == 0 {
                    match (alignment, slots.rtl) {
                        (Alignment::Justify | Alignment::End, _)
                        | (Alignment::Right, false)
                        | (Alignment::Left, true) => end - extent.width,
                        (Alignment::Center, _) => (start + end - extent.width) * 0.5,
                        _ => start,
                    }
                } else {
                    start
                };
                let limit = if justify {
                    end.max(offset + extent.width)
                } else {
                    offset + extent.width
                };
                let occupied = (offset - extent.before, limit + extent.after);
                // Hanging punctuation can reach into free space, but never another note.
                if slots.occupied.get(&line.slot).is_some_and(|spans| {
                    spans.iter().any(|&(min, max)| {
                        occupied.0.max(min) + INTERLINE_FIT_EPSILON < occupied.1.min(max)
                    })
                }) {
                    return None;
                }
                Some(PositionedEndNoteLine {
                    slot: line.slot,
                    range: (offset, limit),
                    occupied,
                    advance: extent.advance,
                    justify,
                })
            })
            .collect::<Option<Vec<_>>>()?;
        Some(lines)
    }
}

fn place_end_note_plan(
    breaker: &mut BreakLines<'_, TextBrush>,
    checkpoint: &BreakerState,
    marker: &BoxBreakData,
    slots: &InterlineSlots,
    ranges: &[(InterlineSlot, InterlineRange)],
    marker_count: usize,
    anchor_slot: InterlineSlot,
    alignment: Alignment,
    justify_body: bool,
    min_width: f32,
) -> Option<Vec<PositionedEndNoteLine>> {
    trial_end_anchored_note(breaker, checkpoint, marker, slots, ranges, marker_count, false)
        .and_then(|trial| {
            trial.position(slots, Some(anchor_slot), alignment, justify_body, min_width, false)
        })
}

fn place_end_anchored_note(
    breaker: &mut BreakLines<'_, TextBrush>,
    marker: &BoxBreakData,
    slots: &InterlineSlots,
    anchor_slot: InterlineSlot,
    anchor: f32,
    alignment: Alignment,
    justify_body: bool,
    marker_count: usize,
    min_width: f32,
) -> Vec<PositionedEndNoteLine> {
    let checkpoint = breaker.state().clone();
    let segment_start = slots.segment_start(anchor_slot);

    // A note continues on whole rows. Before the anchor it may use empty rows,
    // and the nearest occupied row supplies one tail for its first line.
    let mut back: Vec<(InterlineSlot, InterlineRange)> = Vec::new();
    let mut line = anchor_slot.body_line;
    while line > segment_start {
        line -= 1;
        let slot = InterlineSlot::body(line);
        if !slots.occupied.contains_key(&slot) {
            back.push((slot, slots.bounds(slot)));
        } else {
            if let Some(tail) = slots.tail_range(slot)
                && tail.1 - tail.0 >= min_width * 2.5
            {
                back.push((slot, tail));
            }
            break;
        }
    }
    back.reverse();
    if let Some((start, _)) = slots
        .free_ranges(anchor_slot)
        .into_iter()
        .find(|&(start, end)| start < anchor && anchor <= end)
    {
        let last_range = (anchor_slot, (start, anchor));
        // Keep a one-line note on the anchor row whenever it fits there.
        if let Some(trial) = trial_end_anchored_note(
            breaker,
            &checkpoint,
            marker,
            slots,
            &[last_range],
            marker_count,
            false,
        ) && let Some(lines) = trial.position(
            slots,
            Some(anchor_slot),
            alignment,
            justify_body,
            min_width,
            false,
        ) {
            return lines;
        }
        if std::env::var_os("CUOTUO_INTERLINE_DEBUG").is_some() {
            eprintln!(
                "place P={anchor:.2} anchor={anchor_slot:?} free={:?} back={back:?}",
                slots.free_ranges(anchor_slot),
            );
        }
        // Prefer the shortest block, nearest the anchor, and grow it earlier only
        // when the note needs more room.
        for start in (0..back.len()).rev() {
            let mut ranges = back[start..].to_vec();
            ranges.push(last_range);
            // A forced break before the end fixes the last line's content;
            // fill the earlier rows greedily instead of narrowing them.
            if let Some(trial) = trial_end_anchored_note(
                breaker,
                &checkpoint,
                marker,
                slots,
                &ranges,
                marker_count,
                false,
            ) && trial.lines.len() >= 2
                && (trial.lines[trial.lines.len() - 2].reason == BreakReason::Explicit
                    || trial.lines[trial.lines.len() - 1].reason == BreakReason::Explicit)
                && let Some(lines) =
                    trial.position(slots, Some(anchor_slot), alignment, justify_body, min_width, false)
            {
                return lines;
            }
            // A full first line can swallow the whole note before the anchor. Try
            // narrow to wide so the anchor line keeps as much text as possible;
            // every candidate is measured with the real breaker.
            let (_, (first_start, first_end)) = ranges[0];
            let first_width = first_end - first_start;
            for step in 1..=64 {
                let width = first_width * step as f32 / 65.0;
                let mut trial_ranges = ranges.clone();
                trial_ranges[0].1 = (first_end - width, first_end);
                if let Some(lines) = place_end_note_plan(
                    breaker,
                    &checkpoint,
                    marker,
                    slots,
                    &trial_ranges,
                    marker_count,
                    anchor_slot,
                    alignment,
                    justify_body,
                    min_width,
                ) {
                    // Flush the measured line to the row's end so the note reads
                    // from the end of one row into the next row's start. A plan
                    // that cannot be flushed is not accepted.
                    if let Some(first_line) = lines.first() {
                        let painted = first_line.advance.min(width).max(0.0);
                        trial_ranges[0].1 = (first_end - painted, first_end);
                        if let Some(tight) = place_end_note_plan(
                            breaker,
                            &checkpoint,
                            marker,
                            slots,
                            &trial_ranges,
                            marker_count,
                            anchor_slot,
                            alignment,
                            justify_body,
                            min_width,
                        ) {
                            return tight;
                        }
                    }
                }
            }
        }
    }

    // No backfill can end at `P`: keep the note on one line starting from the
    // anchor row's usable space, letting its end pass `P` if need be.
    if let Some((gap_start, gap_end)) = slots
        .free_ranges(anchor_slot)
        .into_iter()
        .find(|&(start, end)| start < anchor && anchor <= end)
        && gap_end > anchor - min_width * 2.0
    {
        let wide = [(anchor_slot, (gap_start, gap_end))];
        if let Some(trial) =
            trial_end_anchored_note(breaker, &checkpoint, marker, slots, &wide, marker_count, false)
            && trial.lines.len() == 1
            && trial.lines[0].slot == anchor_slot
            && trial.lines[0].range.0 + trial.lines[0].extent.width - anchor <= min_width * 2.0
            && trial.lines[0].extent.width <= gap_end - gap_start + INTERLINE_FIT_EPSILON
            && let Some(lines) =
                trial.position(slots, None, alignment, justify_body, min_width, false)
        {
            return lines;
        }
    }
    let anchor_occupied = slots.occupied.contains_key(&anchor_slot);
    let anchor_range = if anchor_occupied {
        slots.tail_range(anchor_slot)
    } else {
        Some(slots.bounds(anchor_slot))
    };
    if let Some(range) = anchor_range
        && let Some(trial) = trial_end_anchored_note(
            breaker,
            &checkpoint,
            marker,
            slots,
            &[(anchor_slot, range)],
            marker_count,
            false,
        )
        && trial.lines.len() == 1
        && let Some(lines) =
            trial.position(slots, None, alignment, justify_body, min_width, false)
    {
        return lines;
    }

    // Clamp: start at the earliest usable row and fill whole rows from there.
    let mut first = back.first().map_or(anchor_slot, |&(slot, _)| slot);
    loop {
        let mut ranges = Vec::new();
        let mut slot = first;
        loop {
            if slots.occupied.contains_key(&slot) {
                if ranges.is_empty()
                    && let Some(tail) = slots.tail_range(slot)
                    && tail.1 - tail.0 >= min_width * 2.5
                {
                    ranges.push((slot, tail));
                    slot = slots.next(slot);
                    continue;
                }
                break;
            }
            ranges.push((slot, slots.bounds(slot)));
            slot = slots.next(slot);
            if ranges.len() >= 256 {
                break;
            }
        }
        if let Some(trial) = trial_end_anchored_note(
            breaker,
            &checkpoint,
            marker,
            slots,
            &ranges,
            marker_count,
            true,
        ) && trial
            .lines
            .last()
            .is_some_and(|line| line.slot >= anchor_slot)
        {
            let first_tail = slots.occupied.contains_key(&first);
            if let Some(lines) =
                trial.position(slots, None, alignment, justify_body, min_width, first_tail)
            {
                return lines;
            }
        }
        first = slots.next(first);
    }
}

fn resolve_interline_marker(
    breaker: &mut BreakLines<'_, TextBrush>,
    marker: &BoxBreakData,
    gap: f32,
    kind: parley::InlineBoxKind,
) {
    breaker.resolve_custom_inline_box(marker.inline_box_index, gap, 0.0, 0.0, 0.0, 0.0, kind);
}

fn interline_marker_index(id: u64, count: usize) -> Option<usize> {
    let index = u64::MAX.checked_sub(id)? as usize;
    (index <= count).then_some(index)
}

fn is_margin_note_node(nodes: &crate::NodeTree, id: u64) -> bool {
    nodes
        .get(NodeId::from_u64(id))
        .and_then(|note| note.primary_styles())
        .is_some_and(|style| {
            style.clone__hutu_note_placement()
                == stylo_to_parley::stylo::HutuNotePlacement::Margin
        })
}

fn interline_line_parts(
    stream: &InterlineNoteStream,
    line: parley::Line<'_, crate::node::TextBrush>,
    scale: f32,
) -> Vec<InterlinePart> {
    let line_range = line.text_range();
    let relative_origin = line.metrics().inline_min_coord + line.metrics().offset;
    let mut parts = Vec::new();
    let first_source = stream
        .sources
        .partition_point(|source| source.text_range.end <= line_range.start);
    for (source_index, source) in stream.sources.iter().enumerate().skip(first_source) {
        if source.text_range.start >= line_range.end {
            break;
        }
        if !source.active {
            continue;
        }
        let start = line_range.start.max(source.text_range.start);
        let end = line_range.end.min(source.text_range.end);
        if start >= end {
            continue;
        }
        let mut inline_offset = None;
        let mut advance = 0.0;
        for item in line.items() {
            match item {
                parley::PositionedLayoutItem::GlyphRun(glyph_run) => {
                    let mut cluster_pen = glyph_run.offset();
                    for cluster in glyph_run.visual_clusters() {
                        let cluster_range = cluster.text_range();
                        let cluster_advance = cluster.advance();
                        if start <= cluster_range.start && cluster_range.end <= end {
                            inline_offset.get_or_insert(cluster_pen - relative_origin);
                            advance += cluster_advance;
                        }
                        cluster_pen += cluster_advance;
                    }
                }
                parley::PositionedLayoutItem::InlineBox(_) => {}
            }
        }
        parts.push(InterlinePart {
            source_index,
            text_range: start..end,
            inline_offset: inline_offset.unwrap_or(0.0) / scale,
            advance: advance / scale,
        });
    }
    parts
}

#[derive(Clone, Copy, Default)]
struct InlineNoteCursor {
    segment: usize,
    unit: usize,
}

struct InlineNotePlan {
    next: InlineNoteCursor,
    segment: usize,
    first_range: std::ops::Range<usize>,
    second_range: std::ops::Range<usize>,
    first_unit_range: std::ops::Range<usize>,
    second_unit_range: std::ops::Range<usize>,
    first_shaped_clusters: std::ops::Range<u32>,
    second_shaped_clusters: std::ops::Range<u32>,
    first_line: bool,
    first_fragment: bool,
    last_fragment: bool,
    outer_line_end: bool,
    edges: NoteFragmentEdges,
    first_hanging_start: bool,
    first_hanging_end: bool,
    second_hanging_end: bool,
    first_advance: f32,
    second_advance: f32,
    first_hanging_advance: f32,
    second_hanging_advance: f32,
    first_justification_opportunities: u32,
    second_justification_opportunities: u32,
    first_line_height: f32,
    second_line_height: f32,
    continues: bool,
}

#[derive(Clone, Copy, Default)]
struct NoteHanging {
    start: bool,
    force: bool,
    allow: bool,
    last: bool,
}

#[derive(Clone, Copy, Default)]
struct NoteFragmentEdges {
    inline_start_margin: f32,
    inline_start_padding_border: f32,
    inline_end_margin: f32,
    inline_end_padding_border: f32,
    block_start_margin: f32,
    block_start_padding_border: f32,
    block_end_margin: f32,
    block_end_padding_border: f32,
}

impl NoteFragmentEdges {
    fn inline_start(self) -> f32 {
        self.inline_start_margin + self.inline_start_padding_border
    }

    fn inline_end(self) -> f32 {
        self.inline_end_margin + self.inline_end_padding_border
    }

    fn block_start(self) -> f32 {
        self.block_start_margin + self.block_start_padding_border
    }

    fn block_end(self) -> f32 {
        self.block_end_margin + self.block_end_padding_border
    }
}

fn note_fragment_edges(
    source: &InlineNoteSource,
    first_fragment: bool,
    last_fragment: bool,
) -> NoteFragmentEdges {
    let edges = source.box_edges;
    let include_start = edges.clone_decoration || first_fragment;
    let include_end = edges.clone_decoration || last_fragment;
    let (margin_start, margin_end, padding_border_start, padding_border_end) =
        if source.layout.is_rtl() {
            (
                edges.margin.right,
                edges.margin.left,
                edges.padding.right + edges.border.right,
                edges.padding.left + edges.border.left,
            )
        } else {
            (
                edges.margin.left,
                edges.margin.right,
                edges.padding.left + edges.border.left,
                edges.padding.right + edges.border.right,
            )
        };
    NoteFragmentEdges {
        inline_start_margin: if include_start { margin_start } else { 0.0 },
        inline_start_padding_border: if include_start { padding_border_start } else { 0.0 },
        inline_end_margin: if include_end { margin_end } else { 0.0 },
        inline_end_padding_border: if include_end { padding_border_end } else { 0.0 },
        block_start_margin: edges.margin.top,
        block_start_padding_border: edges.padding.top + edges.border.top,
        block_end_margin: edges.margin.bottom,
        block_end_padding_border: edges.padding.bottom + edges.border.bottom,
    }
}

fn inline_note_range_advance(
    segment: &crate::node::InlineNoteSegment,
    start: usize,
    end: usize,
    first_line: bool,
    hanging: NoteHanging,
) -> f32 {
    if start >= end {
        return 0.0;
    }
    let mut advance = segment.prefix_advances[end] - segment.prefix_advances[start];
    let first_text = (start..end).find(|index| segment.units[*index].inline_box_index.is_none());
    let last_text = (start..end)
        .rev()
        .find(|index| segment.units[*index].inline_box_index.is_none());
    let (Some(first_text), Some(last_text)) = (first_text, last_text) else {
        return advance;
    };
    let first = &segment.units[first_text];
    let last = &segment.units[last_text];
    if end - start == 1 {
        return note_unit_edge_advance(first, first_line, hanging);
    }
    if first_text == start {
        let start_advance = if hanging.start && first.starts_with_hanging_opening {
            if first_line {
                first.first_line_start_hanging_advance
            } else {
                first.line_start_hanging_advance
            }
        } else if first_line {
            first.first_line_start_advance
        } else {
            first.line_start_advance
        };
        advance += start_advance - first.advance;
    }
    if last_text == end - 1 {
        advance += note_unit_end_advance(last, hanging) - last.advance;
    }
    advance
}

fn inline_note_range_advance_with_allow(
    segment: &crate::node::InlineNoteSegment,
    start: usize,
    end: usize,
    first_line: bool,
    hanging: NoteHanging,
    available: f32,
) -> (f32, bool) {
    let advance = inline_note_range_advance(segment, start, end, first_line, hanging);
    if !hanging.force || advance <= available {
        return (advance, false);
    }

    let allow = inline_note_range_advance(
        segment,
        start,
        end,
        first_line,
        NoteHanging {
            start: hanging.start,
            allow: true,
            last: hanging.last,
            ..NoteHanging::default()
        },
    );
    if allow < advance && allow <= available {
        (allow, true)
    } else {
        (advance, false)
    }
}

fn inline_note_text_range(
    segment: &crate::node::InlineNoteSegment,
    start: usize,
    end: usize,
) -> std::ops::Range<usize> {
    let selected = &segment.units[start..end];
    let first = selected.iter().find(|unit| unit.inline_box_index.is_none());
    let last = selected.iter().rev().find(|unit| unit.inline_box_index.is_none());
    match (first, last) {
        (Some(first), Some(last)) => first.text_range.start..last.text_range.end,
        _ => {
            let anchor = selected
                .first()
                .map(|unit| unit.text_range.start)
                .unwrap_or(segment.text_range.start);
            anchor..anchor
        }
    }
}

fn inline_note_shaped_range(
    segment: &crate::node::InlineNoteSegment,
    start: usize,
    end: usize,
) -> std::ops::Range<u32> {
    let selected = &segment.units[start..end];
    let first = selected.iter().find(|unit| unit.inline_box_index.is_none());
    let last = selected.iter().rev().find(|unit| unit.inline_box_index.is_none());
    match (first, last) {
        (Some(first), Some(last)) => {
            first.shaped_clusters.start..last.shaped_clusters.end
        }
        _ => 0..0,
    }
}

fn note_unit_edge_advance(
    unit: &crate::node::InlineNoteUnit,
    first_line: bool,
    hanging: NoteHanging,
) -> f32 {
    let normal = if first_line {
        unit.first_line_edges_advance
    } else {
        unit.line_edges_advance
    };
    let end_hanging = if hanging.force && unit.force_hanging_at_end {
        if first_line {
            unit.first_line_edges_hanging_advance
        } else {
            unit.line_edges_hanging_advance
        }
    } else if hanging.allow && unit.allow_hanging_at_end {
        if first_line {
            unit.first_line_edges_allow_hanging_advance
        } else {
            unit.line_edges_allow_hanging_advance
        }
    } else if hanging.last && unit.last_hanging_at_end {
        if first_line {
            unit.first_line_edges_last_hanging_advance
        } else {
            unit.line_edges_last_hanging_advance
        }
    } else {
        normal
    };
    if hanging.start && unit.starts_with_hanging_opening {
        let start_hanging = if first_line {
            unit.first_line_edges_start_hanging_advance
        } else {
            unit.line_edges_start_hanging_advance
        };
        end_hanging + start_hanging - normal
    } else {
        end_hanging
    }
}

fn note_unit_end_advance(unit: &crate::node::InlineNoteUnit, hanging: NoteHanging) -> f32 {
    if hanging.force && unit.force_hanging_at_end {
        unit.line_end_hanging_advance
    } else if hanging.allow && unit.allow_hanging_at_end {
        unit.line_end_allow_hanging_advance
    } else if hanging.last && unit.last_hanging_at_end {
        unit.line_end_last_hanging_advance
    } else {
        unit.line_end_advance
    }
}

#[allow(clippy::too_many_arguments)]
fn inline_note_atomic_positions(
    source: &InlineNoteSource,
    segment: &crate::node::InlineNoteSegment,
    note_box: &parley::layout::PositionedInlineBox,
    fragment: &InlineNoteFragment,
    unit_range: &std::ops::Range<usize>,
    row_advance: f32,
    row_justification_opportunities: u32,
    row_fill_amount: f32,
    justification_amount: f32,
    row_block_offset: f32,
    first_line: bool,
    hanging_start: bool,
    hanging_end: bool,
    hanging_advance: f32,
) -> Vec<(u64, f32, f32, f32, f32)> {
    if unit_range.is_empty() {
        return Vec::new();
    }

    let units = &segment.units;
    let first_text = unit_range
        .clone()
        .find(|index| units[*index].inline_box_index.is_none());
    let last_text = unit_range
        .clone()
        .rev()
        .find(|index| units[*index].inline_box_index.is_none());
    let mut advances = units[unit_range.clone()]
        .iter()
        .map(|unit| unit.advance)
        .collect::<Vec<_>>();

    if first_text == Some(unit_range.start) {
        let unit = &units[unit_range.start];
        let start_advance = if hanging_start && unit.starts_with_hanging_opening {
            if first_line {
                unit.first_line_start_hanging_advance
            } else {
                unit.line_start_hanging_advance
            }
        } else if first_line {
            unit.first_line_start_advance
        } else {
            unit.line_start_advance
        };
        advances[0] += start_advance - unit.advance;
    }

    // Match the fragment width selected by the line breaker, including hanging at the end.
    if last_text == unit_range.end.checked_sub(1) {
        let natural_advance = advances.iter().sum::<f32>();
        advances[unit_range.end - unit_range.start - 1] += row_advance - natural_advance;
    }

    let content_width = (note_box.width - fragment.inline_start_edge - fragment.inline_end_edge)
        .max(0.0);
    let effective_advance = row_advance
        + row_justification_opportunities as f32 * (justification_amount + row_fill_amount);
    let inline_origin = if source.layout.is_rtl() {
        note_box.x
            + fragment.inline_end_edge
            + (content_width - effective_advance).max(0.0)
            - hanging_advance
    } else {
        note_box.x + fragment.inline_start_edge
    };
    let block_origin = note_box.y + row_block_offset + fragment.block_start_inset;
    let mut visual_units = unit_range.clone().collect::<Vec<_>>();
    visual_units.sort_unstable_by_key(|index| units[*index].visual_order_index);

    let row_justification_amount = justification_amount + row_fill_amount;
    let mut positions = Vec::new();
    let mut inline_pen = 0.0;
    for unit_index in visual_units {
        let unit = &units[unit_index];
        if let Some(atomic_node_id) = unit.atomic_node_id {
            positions.push((
                atomic_node_id,
                inline_origin + inline_pen,
                block_origin + unit.inline_box_block_offset,
                unit.advance,
                unit.line_height,
            ));
        }

        let is_row_start_hanging = unit_index == unit_range.start
            && hanging_start
            && unit.starts_with_hanging_opening;
        let is_row_end = unit_index + 1 == unit_range.end;
        let is_row_end_hanging = is_row_end
            && hanging_end
            && (unit.force_hanging_at_end
                || unit.allow_hanging_at_end
                || unit.last_hanging_at_end);
        let extra_justification = if justification_amount > 0.0
            && unit.is_justification_opportunity
            && !is_row_start_hanging
            && !is_row_end_hanging
            && !(is_row_end && unit.is_word_separator)
        {
            row_justification_amount
        } else {
            0.0
        };
        inline_pen += advances[unit_index - unit_range.start] + extra_justification;
    }

    positions
}

fn inline_note_range_height(
    source: &InlineNoteSource,
    segment: &crate::node::InlineNoteSegment,
    start: usize,
    end: usize,
) -> f32 {
    note_unit_range_height(
        source.layout.is_vertical(),
        source.strut_line_height,
        source.strut_over,
        source.strut_under,
        &segment.units,
        start,
        end,
    )
}

/// The block-axis advance of 「水」 at `font_size`: the font's ideographic cell
/// height (`ih`), which the interline notes use to measure the blank between
/// two body lines.
fn ideograph_height(font: &parley::FontData, font_size: f32) -> f32 {
    use skrifa::MetadataProvider as _;
    use skrifa::raw::TableProvider as _;

    let Ok(font_ref) = skrifa::FontRef::from_index(font.data.as_ref(), font.index) else {
        return font_size;
    };
    let Some(glyph_id) = font_ref.charmap().map('水') else {
        return font_size;
    };
    let Some(units_per_em) = font_ref
        .head()
        .ok()
        .map(|head| head.units_per_em() as f32)
    else {
        return font_size;
    };
    let Some(advance) = font_ref
        .vmtx()
        .ok()
        .and_then(|vmtx| vmtx.advance(glyph_id))
    else {
        return font_size;
    };
    advance as f32 / units_per_em * font_size
}

fn note_unit_range_height(
    vertical: bool,
    strut_line_height: f32,
    strut_over: f32,
    strut_under: f32,
    units: &[crate::node::InlineNoteUnit],
    start: usize,
    end: usize,
) -> f32 {
    if start >= end {
        return strut_line_height;
    }
    let units = &units[start..end];
    // An atomic inline is a line of its own content: its margin box supplies the
    // subline's block extent, and the note's strut must not be added on top. Text
    // units already carry the line height of their own runs.
    let has_atomic = units.iter().any(|unit| unit.atomic_node_id.is_some());
    if vertical {
        units.iter().fold(
            if has_atomic {
                0.0
            } else {
                strut_line_height
            },
            |height, unit| height.max(unit.line_height),
        )
    } else {
        let (over, under) = units.iter().fold(
            if has_atomic {
                (0.0, 0.0)
            } else {
                (strut_over, strut_under)
            },
            |(over, under), unit| (over.max(unit.line_over), under.max(unit.line_under)),
        );
        over + under
    }
}

fn inline_note_justification_opportunities(
    segment: &crate::node::InlineNoteSegment,
    start: usize,
    end: usize,
    hanging_start: bool,
    hanging_end: bool,
) -> u32 {
    if start >= end {
        return 0;
    }
    let count = segment.units[start..end]
        .iter()
        .filter(|unit| unit.is_justification_opportunity)
        .count() as u32;
    let start_hang = hanging_start
        && segment.units[start].starts_with_hanging_opening
        && segment.units[start].is_justification_opportunity;
    let last = &segment.units[end - 1];
    let end_hang = hanging_end
        && (last.force_hanging_at_end || last.allow_hanging_at_end || last.last_hanging_at_end)
        && last.is_justification_opportunity;
    let end_excluded = end_hang || segment.units[end - 1].is_word_separator;
    count
        .saturating_sub(u32::from(start_hang))
        .saturating_sub(u32::from(end_excluded))
}

fn inline_note_row_prefix_advance(
    segment: &crate::node::InlineNoteSegment,
    start: usize,
    end: usize,
    first_line: bool,
) -> f32 {
    if start >= end {
        return 0.0;
    }
    let first = &segment.units[start];
    let mut advance = segment.prefix_advances[end] - segment.prefix_advances[start];
    let start_advance = if first_line {
        first.first_line_start_advance
    } else {
        first.line_start_advance
    };
    advance += start_advance - first.advance;
    advance
}

fn inline_note_balanced_split(
    segment: &crate::node::InlineNoteSegment,
    start: usize,
    end: usize,
    first_line: bool,
    first_hanging: NoteHanging,
    second_hanging: NoteHanging,
    available: f32,
) -> Option<usize> {
    if end == start + 1 {
        return Some(end);
    }

    let first_legal = segment
        .legal_split_boundaries
        .partition_point(|boundary| *boundary <= start);
    let last_legal = segment
        .legal_split_boundaries
        .partition_point(|boundary| *boundary < end);
    let legal = &segment.legal_split_boundaries[first_legal..last_legal];
    if legal.is_empty() {
        // Keep an unbreakable punctuation group together in the first row. There
        // is no legal two-row split for this prefix, but the empty second row is
        // still a valid composition and lets outer-line breaking make progress.
        return Some(end);
    }

    let first_hanging_for_split = |split: usize| NoteHanging {
        last: second_hanging.last && split == end,
        ..first_hanging
    };
    let second_hanging_for_split = |split: usize| NoteHanging {
        last: second_hanging.last && split < end,
        ..second_hanging
    };
    let first_width = |split: usize| {
        inline_note_range_advance_with_allow(
            segment,
            start,
            split,
            first_line,
            first_hanging_for_split(split),
            available,
        )
        .0
    };
    let second_width = |split: usize| {
        inline_note_range_advance_with_allow(
            segment,
            split,
            end,
            false,
            second_hanging_for_split(split),
            available,
        )
        .0
    };
    let score = |split: usize| first_width(split).max(second_width(split));
    let mut best = None;
    let mut consider = |split| {
        if first_width(split) < second_width(split) {
            return;
        }
        let replace = best.is_none_or(|old| {
            score(split).total_cmp(&score(old)).is_lt()
                || (score(split) == score(old) && split > old)
        });
        if replace {
            best = Some(split);
        }
    };

    if segment.nonnegative_advances {
        let balance = legal.partition_point(|split| first_width(*split) < second_width(*split));
        if balance == legal.len() {
            return Some(end);
        }
        for split in legal.iter().copied().skip(balance).take(3) {
            consider(split);
        }
    } else {
        for split in legal.iter().copied() {
            consider(split);
        }
    }
    best.or(Some(end))
}

fn plan_inline_note_fragment(
    source: &InlineNoteSource,
    cursor: InlineNoteCursor,
    available: f32,
    allow_overflow: bool,
    allow_hanging_start: bool,
    force_final_line_end: bool,
) -> Option<InlineNotePlan> {
    let mut segment_index = cursor.segment;
    let mut start_unit = cursor.unit;
    while segment_index < source.segments.len()
        && start_unit >= source.segments[segment_index].units.len()
        && !source.segments[segment_index].units.is_empty()
    {
        segment_index += 1;
        start_unit = 0;
    }
    let segment = source.segments.get(segment_index)?;
    if segment.units.is_empty() {
        let next = InlineNoteCursor {
            segment: segment_index + 1,
            unit: 0,
        };
        let first_fragment = segment_index == 0 && start_unit == 0;
        let last_fragment = next.segment >= source.segments.len();
        let outer_line_end = next.segment < source.segments.len() || !source.has_following_content;
        return Some(InlineNotePlan {
            next,
            segment: segment_index,
            first_range: segment.text_range.start..segment.text_range.start,
            second_range: segment.text_range.end..segment.text_range.end,
            first_unit_range: 0..0,
            second_unit_range: 0..0,
            first_shaped_clusters: 0..0,
            second_shaped_clusters: 0..0,
            first_line: false,
            first_fragment,
            last_fragment,
            outer_line_end,
            edges: note_fragment_edges(source, first_fragment, last_fragment),
            first_hanging_start: false,
            first_hanging_end: false,
            second_hanging_end: false,
            first_advance: 0.0,
            second_advance: 0.0,
            first_hanging_advance: 0.0,
            second_hanging_advance: 0.0,
            first_justification_opportunities: 0,
            second_justification_opportunities: 0,
            first_line_height: source.strut_line_height.max(segment.line_height),
            second_line_height: source.strut_line_height.max(segment.line_height),
            continues: next.segment < source.segments.len(),
        });
    }

    if start_unit >= segment.units.len() {
        return None;
    }

    let first_line = segment_index == 0 && start_unit == 0;
    let first_hanging_start = allow_hanging_start
        && first_line
        && segment.units[start_unit].inline_box_index.is_none()
        && segment.units[start_unit].starts_with_hanging_opening;
    let mut best = None;
    for end_unit in start_unit + 1..=segment.units.len() {
        if end_unit != segment.units.len() && !segment.units[end_unit - 1].can_split_after {
            continue;
        }
        let candidate_continues = end_unit < segment.units.len()
            || segment_index + 1 < source.segments.len();
        let first_fragment = segment_index == 0 && start_unit == 0;
        let last_fragment = !candidate_continues;
        let edges = note_fragment_edges(source, first_fragment, last_fragment);
        let final_outer_line = !candidate_continues
            && (!source.has_following_content || force_final_line_end);
        let outer_line_end = candidate_continues || final_outer_line;
        let first_split_hanging = NoteHanging {
            start: first_hanging_start,
            force: outer_line_end,
            ..NoteHanging::default()
        };
        let second_split_hanging = NoteHanging {
            force: outer_line_end,
            last: final_outer_line,
            ..NoteHanging::default()
        };
        let Some(split) = inline_note_balanced_split(
            segment,
            start_unit,
            end_unit,
            first_line,
            first_split_hanging,
            second_split_hanging,
            available,
        ) else {
            continue;
        };

        let first_hanging = NoteHanging {
            start: first_hanging_start,
            force: outer_line_end,
            last: final_outer_line && split == end_unit,
            ..NoteHanging::default()
        };
        let second_hanging = NoteHanging {
            force: outer_line_end,
            last: final_outer_line && split < end_unit,
            ..NoteHanging::default()
        };

        let first_force_advance =
            inline_note_range_advance(segment, start_unit, split, first_line, first_hanging);
        let second_force_advance =
            inline_note_range_advance(segment, split, end_unit, false, second_hanging);
        let first_normal_advance =
            inline_note_range_advance(
                segment,
                start_unit,
                split,
                first_line,
                NoteHanging {
                    start: first_hanging_start,
                    ..NoteHanging::default()
                },
            );
        let second_normal_advance =
            inline_note_range_advance(
                segment,
                split,
                end_unit,
                false,
                NoteHanging::default(),
            );
        let (first_advance, first_allow_hanging) = inline_note_range_advance_with_allow(
            segment,
            start_unit,
            split,
            first_line,
            first_hanging,
            available,
        );
        let (second_advance, second_allow_hanging) = inline_note_range_advance_with_allow(
            segment,
            split,
            end_unit,
            false,
            second_hanging,
            available,
        );
        let first_hanging_end = outer_line_end
            && (first_force_advance < first_normal_advance || first_allow_hanging);
        let second_hanging_end = outer_line_end
            && (second_force_advance < second_normal_advance || second_allow_hanging);
        if first_advance < second_advance {
            continue;
        }
        let first_hanging_advance = (first_normal_advance - first_advance).max(0.0);
        let second_hanging_advance = (second_normal_advance - second_advance).max(0.0);
        let width = first_advance.max(second_advance) + edges.inline_start() + edges.inline_end();
        if width <= available || (allow_overflow && split == end_unit) {
            best = Some((
                end_unit,
                split,
                first_advance,
                second_advance,
                first_hanging_advance,
                second_hanging_advance,
                first_fragment,
                last_fragment,
                outer_line_end,
                edges,
                first_hanging_end,
                second_hanging_end,
            ));
        } else if segment.nonnegative_advances {
            break;
        }
    }

    let (
        end_unit,
        split,
        first_advance,
        second_advance,
        first_hanging_advance,
        second_hanging_advance,
        first_fragment,
        last_fragment,
        outer_line_end,
        edges,
        first_hanging_end,
        second_hanging_end,
    ) = best?;
    let first_range = inline_note_text_range(segment, start_unit, split);
    let second_range = inline_note_text_range(segment, split, end_unit);
    let first_unit_range = start_unit..split;
    let second_unit_range = split..end_unit;
    let first_shaped_clusters = inline_note_shaped_range(segment, start_unit, split);
    let second_shaped_clusters = inline_note_shaped_range(segment, split, end_unit);
    let next = if end_unit == segment.units.len() {
        InlineNoteCursor {
            segment: segment_index + 1,
            unit: 0,
        }
    } else {
        InlineNoteCursor {
            segment: segment_index,
            unit: end_unit,
        }
    };

    Some(InlineNotePlan {
        next,
        segment: segment_index,
        first_range,
        second_range,
        first_unit_range,
        second_unit_range,
        first_shaped_clusters,
        second_shaped_clusters,
        first_line,
        first_fragment,
        last_fragment,
        outer_line_end,
        edges,
        first_hanging_start,
        first_hanging_end,
        second_hanging_end,
        first_justification_opportunities: inline_note_justification_opportunities(
            segment,
            start_unit,
            split,
            first_hanging_start,
            first_hanging_end,
        ),
        second_justification_opportunities: inline_note_justification_opportunities(
            segment,
            split,
            end_unit,
            false,
            second_hanging_end,
        ),
        first_advance,
        second_advance,
        first_hanging_advance,
        second_hanging_advance,
        first_line_height: inline_note_range_height(source, segment, start_unit, split),
        second_line_height: if split < end_unit {
            inline_note_range_height(source, segment, split, end_unit)
        } else {
            source.strut_line_height
        },
        continues: next.segment < source.segments.len()
            || next.unit < source.segments.get(next.segment).map_or(0, |next| next.units.len()),
    })
}

#[derive(Clone, Copy)]
struct InlineNoteParentStrut {
    font_size: f32,
    line_height: f32,
    /// The block-axis center of the root strut relative to its baseline.
    center_offset: f32,
}

fn inline_note_parent_strut(
    layout: &parley::layout::Layout<crate::node::TextBrush>,
) -> Option<InlineNoteParentStrut> {
    let (font_size, line_height) = layout.root_span_size_and_line_height()?;
    let center_offset = if layout.is_vertical() {
        0.0
    } else {
        layout
            .root_span_line_box_extents()
            .map(|(over, under)| (under - over) * 0.5)
            .unwrap_or(0.0)
    };
    Some(InlineNoteParentStrut {
        font_size,
        line_height,
        center_offset,
    })
}

fn resolve_inline_note_break(
    breaker: &mut parley::layout::BreakLines<'_, crate::node::TextBrush>,
    box_break: &parley::layout::BoxBreakData,
    sources: &[InlineNoteSource],
    source_indices: &std::collections::HashMap<u64, usize>,
    cursors: &mut [InlineNoteCursor],
    fragments: &mut [Option<InlineNoteFragment>],
    parent_strut: Option<InlineNoteParentStrut>,
    inline_wraps: bool,
) -> Option<bool> {
    let source_index = *source_indices.get(&box_break.inline_box_id)?;
    let source = &sources[source_index];
    let cursor = &mut cursors[source_index];
    let inline_box_index = box_break.inline_box_index;

    if cursor.segment >= source.segments.len() {
        breaker.resolve_custom_inline_box(
            inline_box_index,
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
            parley::InlineBoxKind::OutOfFlow,
        );
        return Some(false);
    }

    let available = if inline_wraps {
        breaker.state().line_max_advance()
            - breaker.current_line_indent()
            - box_break.advance
    } else {
        f32::MAX
    };
    let allow_overflow = box_break.advance <= 0.0;
    let mut plan = plan_inline_note_fragment(
        source,
        *cursor,
        available,
        allow_overflow,
        box_break.advance <= 0.0,
        false,
    );
    let force_final_line_end = plan.as_ref().is_some_and(|plan| {
        !plan.continues
            && source.has_following_content
            && !breaker.following_content_fits_after_custom_box(
                inline_box_index,
                plan.first_advance.max(plan.second_advance)
                    + plan.edges.inline_start()
                    + plan.edges.inline_end(),
                inline_wraps,
            )
    });
    if force_final_line_end {
        plan = plan_inline_note_fragment(
            source,
            *cursor,
            available,
            allow_overflow,
            box_break.advance <= 0.0,
            true,
        );
    }
    let Some(plan) = plan else {
        if box_break.advance > 0.0 {
            breaker.break_current_line();
            return Some(true);
        }
        breaker.resolve_custom_inline_box(
            inline_box_index,
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
            parley::InlineBoxKind::OutOfFlow,
        );
        return Some(false);
    };

    let content_height = plan.first_line_height + plan.second_line_height;
    let box_height = content_height + plan.edges.block_start() + plan.edges.block_end();
    let parent_strut = parent_strut.unwrap_or(InlineNoteParentStrut {
        font_size: box_height.max(1.0),
        line_height: box_height,
        center_offset: 0.0,
    });
    let body_gap = ((parent_strut.line_height - parent_strut.font_size) * 0.5).max(0.0);
    let extent = if box_height > parent_strut.line_height {
        box_height + 2.0 * body_gap
    } else {
        box_height
    };
    // `CustomInFlowCentered` is centered on the line box, not the baseline. If
    // the note grows the line, keep the root strut's center offset from baseline
    // so that the annotation remains centered on the body text.
    let (ascent, descent) = if box_height > parent_strut.line_height {
        (
            extent * 0.5 - parent_strut.center_offset,
            extent * 0.5 + parent_strut.center_offset,
        )
    } else {
        (box_height * 0.5, box_height * 0.5)
    };

    fragments[inline_box_index] = Some(InlineNoteFragment {
        source_index,
        segment_index: plan.segment,
        first_range: plan.first_range,
        second_range: plan.second_range,
        first_unit_range: plan.first_unit_range,
        second_unit_range: plan.second_unit_range,
        first_shaped_clusters: plan.first_shaped_clusters,
        second_shaped_clusters: plan.second_shaped_clusters,
        first_line: plan.first_line,
        first_fragment: plan.first_fragment,
        last_fragment: plan.last_fragment,
        outer_line_end: plan.outer_line_end,
        first_hanging_start: plan.first_hanging_start,
        first_hanging_end: plan.first_hanging_end,
        second_hanging_end: plan.second_hanging_end,
        first_advance: plan.first_advance,
        second_advance: plan.second_advance,
        first_hanging_advance: plan.first_hanging_advance,
        second_hanging_advance: plan.second_hanging_advance,
        first_justification_opportunities: plan.first_justification_opportunities,
        second_justification_opportunities: plan.second_justification_opportunities,
        first_line_height: plan.first_line_height,
        second_line_height: plan.second_line_height,
        inline_start_edge: plan.edges.inline_start(),
        inline_end_edge: plan.edges.inline_end(),
        block_start_inset: plan.edges.block_start(),
        block_end_inset: plan.edges.block_end(),
    });
    *cursor = plan.next;
    breaker.resolve_custom_inline_box(
        inline_box_index,
        plan.first_advance.max(plan.second_advance) + plan.edges.inline_start() + plan.edges.inline_end(),
        box_height,
        box_height * 0.5,
        ascent,
        descent,
        parley::InlineBoxKind::CustomInFlowCentered,
    );
    breaker.set_custom_inline_box_justification_profile(
        inline_box_index,
        plan.first_advance,
        plan.first_justification_opportunities,
        plan.second_advance,
        plan.second_justification_opportunities,
    );

    if plan.continues {
        breaker.break_current_line();
        Some(true)
    } else {
        Some(false)
    }
}

/// Subtract a child's margins from the definite axes of the available space it is laid out in.
/// Taffy's convention is that the parent subtracts a child's margins from the available space
/// before passing it to the child, and that the child does not subtract them again.
fn subtract_margins(mut child_inputs: LayoutInput, margin: taffy::Rect<f32>) -> LayoutInput {
    child_inputs.available_space = child_inputs
        .available_space
        .maybe_sub(margin.sum_axes())
        .maybe_max(Size::ZERO);
    child_inputs
}

/// The line breaker compares accumulated advances with a max-content limit directly;
/// a small cushion keeps exact float equality from producing a spurious soft wrap.
const INLINE_BOX_MAX_CONTENT_CUSHION: f32 = 0.01;

/// Slack for comparing a float's outer width with the room left on a line, so an exact
/// fit is not lost to accumulated floating-point error.
const FLOAT_LINE_FIT_CUSHION: f32 = 0.01;

/// The longest block `text-wrap: balance` will balance. Browsers cap this (Chromium 6 lines,
/// Firefox 10); CSS Text 4 §5.4 lets a UA treat the value as `auto` past its own limit and
/// only requires keeping the line count for blocks of five lines or fewer.
const BALANCE_MAX_LINES: usize = 6;

/// How close the balanced-width search has to get before it stops, in layout units.
const BALANCE_SEARCH_EPSILON: f32 = 0.5;

/// Cap on the balanced-width search's line passes, keeping it bounded for wide blocks.
const BALANCE_SEARCH_STEPS: usize = 12;

/// Layout inputs for an atomic inline box, with any sizing keyword on its `width` style
/// (`min-content`, `max-content`, `fit-content`, `fit-content(...)`, `stretch`) resolved
/// into the available space or known width the box is measured with.
fn inline_box_inputs(
    width_style: taffy::Dimension,
    margin: taffy::Rect<f32>,
    child_inputs: LayoutInput,
) -> LayoutInput {
    let mut inputs = subtract_margins(child_inputs, margin);
    let stretch_width = inputs.available_space.width.into_option();
    let percent_basis = child_inputs.parent_size.width;

    match width_style.tag() {
        CompactLength::MIN_CONTENT_TAG => inputs.available_space.width = AvailableSpace::MinContent,
        CompactLength::MAX_CONTENT_TAG => inputs.available_space.width = AvailableSpace::MaxContent,
        CompactLength::FIT_CONTENT_PX_TAG => {
            inputs.available_space.width = AvailableSpace::Definite(width_style.value())
        }
        CompactLength::FIT_CONTENT_PERCENT_TAG => {
            if let Some(basis) = percent_basis {
                inputs.available_space.width =
                    AvailableSpace::Definite(basis * width_style.value());
            }
        }
        CompactLength::FIT_CONTENT_KEYWORD_TAG => {
            if let Some(width) = stretch_width {
                inputs.available_space.width = AvailableSpace::Definite(width);
            }
        }
        _ if width_style.is_fit_content_calc() => {
            if let Some(basis) = percent_basis {
                inputs.available_space.width =
                    AvailableSpace::Definite(resolve_calc_value(width_style.calc_value(), basis));
            }
        }
        CompactLength::STRETCH_TAG => {
            if let Some(width) = stretch_width {
                inputs.known_dimensions.width = Some(width);
                inputs.available_space.width = AvailableSpace::Definite(width);
            }
        }
        _ => {}
    }
    inputs
}

impl LayoutPassState<'_> {
    fn inline_box_inputs_for_child(
        &self,
        child_node_id: NodeId,
        scale: f32,
        width_style: taffy::Dimension,
        margin: taffy::Rect<f32>,
        padding: taffy::Rect<f32>,
        border: taffy::Rect<f32>,
        child_inputs: LayoutInput,
    ) -> LayoutInput {
        let mut inputs = inline_box_inputs(width_style, margin, child_inputs);
        if !width_style.is_auto() {
            return inputs;
        }
        let Some(max_content_inline_size) = self.nodes[child_node_id]
            .element_data()
            .and_then(|element| element.inline_layout_data.as_ref())
            .map(|layout| layout.layout.calculate_content_widths().max / scale)
        else {
            return inputs;
        };
        let natural = max_content_inline_size
            + padding.horizontal_axis_sum()
            + border.horizontal_axis_sum();
        let fits = match inputs.available_space.width {
            taffy::AvailableSpace::MinContent => false,
            taffy::AvailableSpace::MaxContent => true,
            taffy::AvailableSpace::Definite(limit) => natural <= limit,
        };
        if fits {
            inputs.known_dimensions.width = Some(natural + INLINE_BOX_MAX_CONTENT_CUSHION);
        }
        inputs
    }

    pub(crate) fn measure_inline_boxes_in_layout(
        &mut self,
        layout: &mut parley::layout::Layout<crate::node::TextBrush>,
        inputs: LayoutInput,
        child_inputs: LayoutInput,
        scale: f32,
        parent_vertical: bool,
    ) {
        for ibox in layout.inline_boxes_mut() {
            if matches!(
                ibox.kind,
                parley::InlineBoxKind::HangBoundary
                    | parley::InlineBoxKind::InlineEdge
                    | parley::InlineBoxKind::Anchor
                    | parley::InlineBoxKind::OutOfFlow
                    | parley::InlineBoxKind::CustomOutOfFlow
                    | parley::InlineBoxKind::CustomInFlow
            ) {
                continue;
            }
            let style = self.child_layout_style(&self.nodes[NodeId::from_u64(ibox.id)]);
            let margin = style
                .margin()
                .resolve_or_zero(inputs.parent_size, resolve_calc_value);
            let padding = style
                .padding()
                .resolve_or_zero(inputs.parent_size, resolve_calc_value);
            let border = style
                .border()
                .resolve_or_zero(inputs.parent_size, resolve_calc_value);

            #[cfg(feature = "floats")]
            let is_floated = style.float().is_floated();
            #[cfg(not(feature = "floats"))]
            let is_floated = false;

            let is_out_of_flow = style.position().is_out_of_flow();
            let overflow = style.overflow();
            let box_style = style.style.get_box();
            let is_flow = matches!(
                style.effective_display().inside(),
                DisplayInside::Flow | DisplayInside::FlowRoot
            );
            let baseline_source = box_style.clone_baseline_source();
            let uses_last_baseline = match baseline_source {
                BaselineSource::Auto => is_flow,
                BaselineSource::First => false,
                BaselineSource::Last => true,
            };
            let is_scroll_container = !matches!(overflow.y, Overflow::Visible | Overflow::Clip);
            let is_block_axis_scroll_container = is_flow
                && is_scroll_container
                && !style
                    .flags
                    .intersects(StyleFlags::IS_BUTTON | StyleFlags::IS_BUTTON_INPUT);
            let contain_layout = box_style.clone_contain().contains(Contain::LAYOUT);
            let exports_baseline = !(baseline_source == BaselineSource::Auto
                && is_block_axis_scroll_container)
                && !contain_layout;
            let auto_inline_size = style.size().width.is_auto();
            let inline_insets = padding.horizontal_axis_sum() + border.horizontal_axis_sum();
            let box_inputs = self.inline_box_inputs_for_child(
                NodeId::from_u64(ibox.id),
                scale,
                style.size().width,
                margin,
                padding,
                border,
                child_inputs,
            );
            drop(style);

            if is_out_of_flow || is_floated {
                ibox.width = 0.0;
                ibox.height = 0.0;
                ibox.baseline = None;
                continue;
            }

            let mut box_inputs = box_inputs;
            let mut output = self.compute_child_layout(taffy::NodeId::from(ibox.id), box_inputs);
            if auto_inline_size {
                let refreshed = self.nodes[NodeId::from_u64(ibox.id)]
                    .element_data()
                    .and_then(|element| element.inline_layout_data.as_ref())
                    .map(|layout| layout.layout.calculate_content_widths().max / scale);
                if let Some(max_content_inline_size) = refreshed {
                    let natural = max_content_inline_size + inline_insets;
                    let fits = match box_inputs.available_space.width {
                        taffy::AvailableSpace::MinContent => false,
                        taffy::AvailableSpace::MaxContent => true,
                        taffy::AvailableSpace::Definite(limit) => natural <= limit,
                    };
                    if fits && natural > output.size.width {
                        box_inputs.known_dimensions.width =
                            Some(natural + INLINE_BOX_MAX_CONTENT_CUSHION);
                        output = self.compute_child_layout(taffy::NodeId::from(ibox.id), box_inputs);
                    }
                }
            }
            ibox.baseline = if exports_baseline {
                let baseline = if uses_last_baseline {
                    output.baselines.last.or(output.baselines.first)
                } else {
                    output.baselines.first.or(output.baselines.last)
                };
                baseline.map(|baseline| {
                    let baseline = if is_scroll_container {
                        baseline.clamp(0.0, output.size.height)
                    } else {
                        baseline
                    };
                    (margin.top + baseline) * scale
                })
            } else {
                None
            };
            let advance = (margin.left + margin.right + output.size.width) * scale;
            ibox.width = if parent_vertical
                && ibox.kind == parley::InlineBoxKind::InFlow
                && ibox.baseline.is_some()
            {
                advance.ceil() + 1.0
            } else {
                advance
            };
            let margin_box_height = margin.top + margin.bottom + output.size.height;
            ibox.height = if ibox.baseline.is_some() {
                (margin_box_height * scale).min(f32::MAX)
            } else {
                (margin_box_height.max(0.0) * scale).min(f32::MAX)
            };

            let child_layout = self.nodes[NodeId::from_u64(ibox.id)].unrounded_layout_mut();
            child_layout.size = output.size;
            child_layout.padding = padding;
            child_layout.border = border;
            child_layout.margin = margin;
        }
    }

    pub(crate) fn measure_margin_note_layout(
        &mut self,
        layout: &mut parley::layout::Layout<crate::node::TextBrush>,
        inline_extent: f32,
        scale: f32,
        vertical: bool,
    ) {
        let extent = (inline_extent * scale).max(0.0);
        let available_space = Size {
            width: AvailableSpace::Definite(extent),
            height: AvailableSpace::MaxContent,
        };
        let inputs = LayoutInput {
            run_mode: RunMode::PerformLayout,
            sizing_mode: SizingMode::InherentSize,
            axis: RequestedAxis::Horizontal,
            known_dimensions: Size::NONE,
            known_dimensions_are_definite: Size {
                width: false,
                height: false,
            },
            parent_size: Size {
                width: Some(extent),
                height: None,
            },
            available_space,
            vertical_margins_are_collapsible: taffy::Line::FALSE,
            fragmentainer: None,
            break_token: None,
            page_name: None,
            running_page_name: None,
            page_has_content: false,
            suppress_page_name_breaks: false,
        };
        self.measure_inline_boxes_in_layout(layout, inputs, inputs, scale, vertical);
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn place_inline_boxes_in_layout(
        &mut self,
        layout: &parley::layout::Layout<crate::node::TextBrush>,
        parent_size: Size<Option<f32>>,
        container_size: Size<f32>,
        container_pb: taffy::Rect<f32>,
        line_box_top: f32,
        container_direction: Direction,
        scale: f32,
        vertical: bool,
    ) {
        for line in layout.lines() {
            for item in line.items() {
                let parley::PositionedLayoutItem::InlineBox(ibox) = item else {
                    continue;
                };
                if ibox.kind != parley::InlineBoxKind::InFlow {
                    continue;
                }
                let child_id = NodeId::from_u64(ibox.id);
                let style = self.child_layout_style(&self.nodes[child_id]);
                let margin = style
                    .margin()
                    .resolve_or_zero(parent_size, resolve_calc_value);
                let padding = style
                    .padding()
                    .resolve_or_zero(parent_size, resolve_calc_value);
                let border = style
                    .border()
                    .resolve_or_zero(parent_size, resolve_calc_value);
                let inset_offset = if style.position() == taffy::Position::Relative {
                    let inset_style = style.inset();
                    let inset = taffy::Rect {
                        left: inset_style
                            .left
                            .maybe_resolve(container_size.width, resolve_calc_value),
                        right: inset_style
                            .right
                            .maybe_resolve(container_size.width, resolve_calc_value),
                        top: inset_style
                            .top
                            .maybe_resolve(container_size.height, resolve_calc_value),
                        bottom: inset_style
                            .bottom
                            .maybe_resolve(container_size.height, resolve_calc_value),
                    };
                    taffy::Point {
                        x: if container_direction == Direction::Rtl {
                            inset.right.map(|x| -x).or(inset.left).unwrap_or(0.0)
                        } else {
                            inset.left.or(inset.right.map(|x| -x)).unwrap_or(0.0)
                        },
                        y: inset.top.or(inset.bottom.map(|x| -x)).unwrap_or(0.0),
                    }
                } else {
                    taffy::Point::ZERO
                };
                drop(style);
                let margin_box_block_offset = if vertical && ibox.baseline.is_some() {
                    let line_start = line.metrics().block_min_coord / scale;
                    let line_box_height = (line.metrics().block_max_coord
                        - line.metrics().block_min_coord)
                        / scale;
                    let child_height = self.nodes[child_id].unrounded_layout().size.height;
                    let margin_box_height = margin.top + child_height + margin.bottom;
                    line_start + (line_box_height - margin_box_height) * 0.5
                } else {
                    ibox.y / scale
                };

                let child_layout = self.nodes[child_id].unrounded_layout_mut();
                child_layout.location.x =
                    ibox.x / scale + margin.left + container_pb.left + inset_offset.x;
                child_layout.location.y =
                    margin_box_block_offset + margin.top + line_box_top + inset_offset.y;
                child_layout.padding = padding;
                child_layout.border = border;
                child_layout.margin = margin;
            }
        }
    }

    pub(crate) fn compute_inline_layout(
        &mut self,
        node_id: NodeId,
        inputs: taffy::tree::LayoutInput,
        block_ctx: Option<&mut BlockContext<'_>>,
    ) -> taffy::LayoutOutput {
        let LayoutInput {
            known_dimensions,
            parent_size,
            run_mode,
            ..
        } = inputs;
        let style = self.layout_style_of(node_id);

        // Pull these out earlier to avoid borrowing issues
        let is_scroll_container =
            style.overflow().x.is_scroll_container() || style.overflow().y.is_scroll_container();
        let padding = style
            .padding()
            .resolve_or_zero(parent_size.width, resolve_calc_value);
        let border = style
            .border()
            .resolve_or_zero(parent_size.width, resolve_calc_value);
        let padding_border_size = (padding + border).sum_axes();
        let box_sizing_adjustment = if style.box_sizing() == BoxSizing::ContentBox {
            padding_border_size
        } else {
            Size::ZERO
        };

        // Resolve node's preferred/min/max sizes (width/heights) against the available space (percentages resolve to pixel values)
        // For ContentSize mode, we pretend that the node has no size styles as these should be ignored.
        let (clamped_style_size, min_size, max_size, _aspect_ratio) = match inputs.sizing_mode {
            SizingMode::ContentSize => {
                let node_size = known_dimensions;
                let node_min_size = Size::NONE;
                let node_max_size = Size::NONE;
                (node_size, node_min_size, node_max_size, None)
            }
            SizingMode::InherentSize => {
                let aspect_ratio = style.aspect_ratio();
                let style_size = style
                    .size()
                    .maybe_resolve(parent_size, resolve_calc_value)
                    .maybe_apply_aspect_ratio(aspect_ratio)
                    .maybe_add(box_sizing_adjustment);
                let style_min_size = style
                    .min_size()
                    .maybe_resolve(parent_size, resolve_calc_value)
                    .maybe_apply_aspect_ratio(aspect_ratio)
                    .maybe_add(box_sizing_adjustment);
                let style_max_size = style
                    .max_size()
                    .maybe_resolve(parent_size, resolve_calc_value)
                    .maybe_add(box_sizing_adjustment);

                let node_size =
                    known_dimensions.or(style_size.maybe_clamp(style_min_size, style_max_size));
                (node_size, style_min_size, style_max_size, aspect_ratio)
            }
        };

        // If both min and max in a given axis are set and max <= min then this determines the size in that axis
        let min_max_definite_size = min_size.zip_map(max_size, |min, max| match (min, max) {
            (Some(min), Some(max)) if max <= min => Some(min),
            _ => None,
        });

        let styled_based_known_dimensions = known_dimensions
            .or(min_max_definite_size)
            .or(clamped_style_size)
            .maybe_max(padding_border_size);

        // Short-circuit layout if the container's size is fully determined by the container's size and the run mode
        // is ComputeSize (and thus the container's size is all that we're interested in)
        if run_mode == RunMode::ComputeSize {
            if let Size {
                width: Some(width),
                height: Some(height),
            } = styled_based_known_dimensions
            {
                return LayoutOutput::from_outer_size(Size { width, height });
            }
        }

        drop(style);

        // Unwrap the block formatting context if one was passed, or else create a new one
        match block_ctx {
            Some(inherited_bfc) if !is_scroll_container => self.compute_inline_layout_inner(
                node_id,
                LayoutInput {
                    known_dimensions: styled_based_known_dimensions,
                    ..inputs
                },
                inherited_bfc,
            ),
            _ => {
                let mut root_bfc = BlockFormattingContext::new();
                let mut root_ctx = root_bfc.root_block_context();
                self.compute_inline_layout_inner(
                    node_id,
                    LayoutInput {
                        known_dimensions: styled_based_known_dimensions,
                        ..inputs
                    },
                    &mut root_ctx,
                )
            }
        }
    }

    /// The out-of-flow positions for which an inline span between the inline box `box_id` and its
    /// inline root `root_id` is a containing block (as `SPAN_*_CB` flags)
    fn inline_span_cb_flags(&self, root_id: NodeId, box_id: NodeId) -> StyleFlags {
        let root = &self.nodes[root_id];
        // The spans of an anonymous inline root are descendants of its parent
        let root_parent = root.is_anonymous().then_some(root.parent).flatten();

        let mut flags = StyleFlags::empty();
        let mut current = self.nodes[box_id].parent;
        while let Some(id) = current {
            if id == root_id || Some(id) == root_parent {
                return flags;
            }
            let ancestor = &self.nodes[id];
            if let Some(style) = ancestor.primary_styles() {
                let display = style.clone_display();
                if display.outside() == DisplayOutside::Inline
                    && display.inside() == DisplayInside::Flow
                {
                    let claims = stylo_taffy::convert::inline_containing_block_claims(&style);
                    if claims.absolute {
                        flags |= StyleFlags::SPAN_ABSOLUTE_CB;
                    }
                    if claims.fixed {
                        flags |= StyleFlags::SPAN_FIXED_CB;
                    }
                }
            }
            current = ancestor.parent;
        }
        StyleFlags::empty()
    }

    /// Cut an inline root's broken lines into one fragmentainer, mutating its
    /// border-box height and returning the token for the next fragment.
    #[allow(clippy::too_many_arguments)]
    fn fragment_inline_lines(
        &self,
        node_id: NodeId,
        inline_layout: &TextLayout,
        final_size: &mut Size<f32>,
        fragmentainer: taffy::Fragmentainer,
        incoming_token: Option<BreakToken>,
        content_box_inset: taffy::Rect<f32>,
        page_name: Option<u64>,
    ) -> Option<BreakToken> {
        let start_line = match incoming_token {
            Some(token)
                if token.kind == BreakTokenKind::Inline
                    && token.node == crate::taffy_node_id(node_id) =>
            {
                token.line_index as usize
            }
            _ => 0,
        };
        let raw_line_count = inline_layout.layout.len();
        if start_line >= raw_line_count {
            return None;
        }
        // A forced break at the end of the inline content does not start a new line box.
        // Parley still emits an empty trailing line for editors; it is excluded from the
        // box's measured height, so it must not count as content when cutting fragments
        // either (otherwise a box that fits can look like it needs a split or a carry).
        let line_count = if raw_line_count >= 2
            && let (Some(prev_line), Some(last_line)) = (
                inline_layout.layout.get(raw_line_count - 2),
                inline_layout.layout.get(raw_line_count - 1),
            )
            && prev_line.break_reason() == BreakReason::Explicit
            && last_line.text_range().is_empty()
            && last_line.items().next().is_none()
        {
            raw_line_count - 1
        } else {
            raw_line_count
        };
        if start_line >= line_count {
            return None;
        }
        let scale = self.viewport.scale() as f32;
        // A line's fragment starts at the interlinear slot that belongs to
        // it, not at the line box itself: an interline note painted in that
        // slot must move to the next page with the line it annotates.
        let line_starts = inline_layout.line_block_starts();
        // The first fragment pays the box's top decoration; every later one
        // begins where the previous one cut and pays none. The bottom edge is
        // paid only by the fragment that holds the last line.
        let top_inset = if start_line == 0 { content_box_inset.top } else { 0.0 };
        let available =
            (fragmentainer.block_size - top_inset - content_box_inset.bottom).max(0.0);
        let mut first_top = None;
        let mut last_bottom = 0.0;
        let mut end_line = start_line;
        for (index, line) in inline_layout
            .layout
            .lines()
            .enumerate()
            .skip(start_line)
            .take(line_count - start_line)
        {
            let metrics = line.metrics();
            let top = line_starts
                .get(index)
                .copied()
                .unwrap_or(metrics.block_min_coord)
                / scale;
            let bottom = metrics.block_max_coord / scale;
            let first = *first_top.get_or_insert(top);
            let height = bottom - first;
            if height > available + 0.5 {
                if index > start_line {
                    break;
                }
                // When the room left on a page cannot hold even the first
                // line, carry the whole box to the next page instead of
                // letting the line cross the page edge. On an empty page
                // (or for a continuation) a single line taller than the
                // fragmentainer is placed and overflows rather than cut.
                if start_line == 0 && !fragmentainer.is_first {
                    break;
                }
            }
            end_line = index + 1;
            last_bottom = bottom;
        }
        // `widows`/`orphans` move the cut earlier: the fragment left behind
        // keeps at least `orphans` lines and the next one receives at least
        // `widows`. If no cut satisfies both, the fitting cut is used rather
        // than leaving the paragraph with no lines on this page.
        let mut adjusted = None;
        if end_line < line_count && end_line > start_line {
            let styles = self.nodes[node_id].primary_styles();
            let widows = styles
                .as_ref()
                .map_or(1, |styles| styles.clone_widows().max(1) as usize);
            let orphans = styles
                .as_ref()
                .map_or(1, |styles| styles.clone_orphans().max(1) as usize);
            adjusted = (start_line + 1..=end_line)
                .rev()
                .find(|&end| end - start_line >= orphans && line_count - end >= widows);
            if let Some(end) = adjusted {
                end_line = end;
                if let Some(line) = inline_layout.layout.get(end - 1) {
                    last_bottom = line.metrics().block_max_coord / scale;
                }
            }
        }

        // When even the first line would violate `orphans` and the whole
        // paragraph fits one page, leave the paragraph for the next page
        // rather than printing one or two lines and carrying the rest. The
        // empty fragment is a carry request: the block parent moves the box
        // whole (an empty page cannot make progress).
        let mut move_whole = false;
        if start_line == 0 && !fragmentainer.is_first && end_line == start_line {
            move_whole = true;
        } else if adjusted.is_none()
            && end_line < line_count
            && start_line == 0
            && !fragmentainer.is_first
        {
            let first = line_starts.first().copied().unwrap_or(0.0) / scale;
            let last = inline_layout
                .layout
                .get(line_count - 1)
                .map_or(0.0, |line| line.metrics().block_max_coord / scale);
            let full = top_inset
                + (last - first).max(0.0)
                + content_box_inset.bottom;
            move_whole = full <= fragmentainer.full_block_size + 0.5;
        }

        if move_whole {
            final_size.height = 0.0;
            Some(BreakToken {
                kind: BreakTokenKind::Inline,
                node: crate::taffy_node_id(node_id),
                child_index: 0,
                line_index: 0,
                text_offset: 0,
                consumed_block_size: 0.0,
                forced_break: taffy::BreakBetween::Auto,
                page_name,
            })
        } else {
            let content_height: f32 = (last_bottom - first_top.unwrap_or(0.0)).max(0.0);
            if end_line < line_count {
                final_size.height = top_inset + content_height;
                Some(BreakToken {
                    kind: BreakTokenKind::Inline,
                    node: crate::taffy_node_id(node_id),
                    child_index: 0,
                    line_index: end_line as u32,
                    text_offset: 0,
                    consumed_block_size: content_height,
                    forced_break: taffy::BreakBetween::Auto,
                    page_name,
                })
            } else {
                if start_line > 0 {
                    final_size.height =
                        top_inset + content_height + content_box_inset.bottom;
                }
                None
            }
        }
    }

    /// Reuse an inline root's pre-fragmentation layout on a continuation page,
    /// running only the fragmentainer cut and rebuilding the layout output.
    fn finish_cached_inline_layout(
        &mut self,
        node_id: NodeId,
        inputs: taffy::tree::LayoutInput,
        mut inline_layout: Box<TextLayout>,
        cache: InlineFragmentCache,
        page_name: Option<u64>,
    ) -> LayoutOutput {
        let mut final_size = cache.base_final_size;
        let break_token = match inputs.fragmentainer {
            Some(fragmentainer) => self.fragment_inline_lines(
                node_id,
                &inline_layout,
                &mut final_size,
                fragmentainer,
                inputs.break_token,
                cache.content_box_inset,
                page_name,
            ),
            None => None,
        };

        inline_layout.margin_note_groups.clear();
        #[cfg(feature = "writing-mode")]
        {
            let wm = self.layout_wm_of(node_id);
            inline_layout.vertical_text = if wm.is_vertical() {
                Some(VerticalTextPaint {
                    block_extent: final_size.height
                        - cache.content_box_inset.vertical_axis_sum(),
                    block_axis_starts_at_right: !wm.is_vertical_lr(),
                    inline_extent: final_size.width
                        - cache.content_box_inset.horizontal_axis_sum(),
                    inline_axis_needs_mirror: wm.is_inline_tb() != wm.is_bidi_ltr(),
                    text_orientation: text_orientation(wm.is_sideways(), wm.is_upright()),
                })
            } else {
                None
            };
        }

        let has_page_content = inline_layout.layout.len() > 0;
        let output_page_name = if has_page_content { page_name } else { None };
        self.nodes[node_id]
            .data
            .downcast_element_mut()
            .unwrap()
            .inline_layout_data = Some(inline_layout);

        let oof_position_inset = cache.oof_position_inset;
        LayoutOutput {
            size: final_size,
            scrollable_overflow_rect: cache.scrollable_overflow_rect,
            baselines: taffy::Baselines {
                first: cache.first_baseline,
                last: cache.last_baseline,
            },
            top_margin: CollapsibleMarginSet::ZERO,
            bottom_margin: CollapsibleMarginSet::ZERO,
            margins_can_collapse_through: !cache
                .has_styles_preventing_being_collapsed_through
                && final_size.height == 0.0
                && cache.measured_height == 0.0,
            oof_candidates: taffy::OofCandidates::new(),
            oof_positioning_area: Some(OofPositioningArea {
                size: final_size - oof_position_inset.sum_axes(),
                offset: Point {
                    x: oof_position_inset.left,
                    y: oof_position_inset.top,
                },
            }),
            break_token,
            consumed_block_size: if inputs.fragmentainer.is_some() {
                final_size.height
            } else {
                0.0
            },
            page_name: output_page_name,
            has_page_content,
        }
    }

    fn compute_inline_layout_inner(
        &mut self,
        node_id: NodeId,
        inputs: taffy::tree::LayoutInput,
        block_ctx: &mut BlockContext<'_>,
    ) -> taffy::LayoutOutput {
        let scale = self.viewport.scale();
        // An atomic inline box that continues into the next fragmentainer (an inline-table
        // carrying its avoid) moves the inline root's continuation with it.
        let mut atomic_break_token: Option<taffy::BreakToken> = None;
        let LayoutInput {
            known_dimensions,
            parent_size,
            available_space,
            sizing_mode,
            ..
        } = inputs;

        // The page name the content of this inline root is printed under: its own `page` value
        // or the name inherited from the flow.
        let page_name = BlockContainerStyle::page_name(&self.nodes[node_id].layout_style())
            .or(inputs.page_name);

        // Take inline layout to satisfy borrow checker
        let mut inline_layout = self.nodes[node_id]
            .data
            .downcast_element_mut()
            .unwrap()
            .take_inline_layout()
            .unwrap();

        #[cfg(feature = "floats")]
        let context_has_floats = block_ctx.has_floats();
        #[cfg(not(feature = "floats"))]
        let context_has_floats = false;
        if inputs.run_mode == RunMode::PerformLayout
            && inputs.fragmentainer.is_some()
            && inputs.known_dimensions.height.is_none()
            && !context_has_floats
            && let Some(token) = inputs.break_token
            && token.kind == BreakTokenKind::Inline
            && token.node == crate::taffy_node_id(node_id)
            && token.line_index > 0
        {
            let key = canonical_inline_inputs(inputs);
            let cached = {
                let cache = self.inline_fragment_cache.borrow();
                cache
                    .get(&node_id)
                    .filter(|entry| {
                        entry.inputs == key && entry.scale_bits == scale.to_bits()
                    })
                    .cloned()
            };
            if let Some(cached) = cached {
                return self.finish_cached_inline_layout(
                    node_id,
                    inputs,
                    inline_layout,
                    cached,
                    page_name,
                );
            }
        }

        let note_ids: std::collections::HashSet<_> = inline_layout
            .inline_notes
            .iter()
            .map(|note| note.node_id.as_u64())
            .collect();
        let note_box_indices: Vec<_> = inline_layout
            .layout
            .inline_boxes()
            .enumerate()
            .filter_map(|(index, inline_box)| {
                note_ids.contains(&inline_box.id).then_some(index)
            })
            .collect();
        for index in note_box_indices {
            inline_layout.layout.reset_custom_inline_box(index);
        }
        inline_layout.inline_note_fragments.fill(None);

        use style::properties::generated::longhands::box_decoration_break::computed_value::T as BoxDecorationBreak;
        for note in &mut inline_layout.inline_notes {
            let style = self.child_layout_style(&self.nodes[note.node_id]);
            let margin = style
                .margin()
                .resolve_or_zero(parent_size, resolve_calc_value);
            let padding = style
                .padding()
                .resolve_or_zero(parent_size, resolve_calc_value);
            let border = style
                .border()
                .resolve_or_zero(parent_size, resolve_calc_value);
            let clone_decoration = self.nodes[note.node_id]
                .primary_styles()
                .is_some_and(|styles| {
                    matches!(
                        styles.get_border().box_decoration_break,
                        BoxDecorationBreak::Clone
                    )
                });
            note.box_edges = crate::node::InlineNoteBoxEdges {
                margin: taffy::Rect {
                    left: margin.left * scale,
                    right: margin.right * scale,
                    top: margin.top * scale,
                    bottom: margin.bottom * scale,
                },
                padding: taffy::Rect {
                    left: padding.left * scale,
                    right: padding.right * scale,
                    top: padding.top * scale,
                    bottom: padding.bottom * scale,
                },
                border: taffy::Rect {
                    left: border.left * scale,
                    right: border.right * scale,
                    top: border.top * scale,
                    bottom: border.bottom * scale,
                },
                clone_decoration,
            };
        }
        let style = self.layout_style_of(node_id);

        // Note: both horizontal and vertical percentage padding/borders are resolved against the container's inline size (i.e. width).
        // This is not a bug, but is how CSS is specified (see: https://developer.mozilla.org/en-US/docs/Web/CSS/padding#values)
        let padding = style
            .padding()
            .resolve_or_zero(parent_size.width, resolve_calc_value);
        let border = style
            .border()
            .resolve_or_zero(parent_size.width, resolve_calc_value);
        let container_pb = padding + border;
        let pb_sum = container_pb.sum_axes();
        let box_sizing_adjustment = if style.box_sizing() == BoxSizing::ContentBox {
            pb_sum
        } else {
            Size::ZERO
        };

        // Scrollbar gutters are reserved when the `overflow` property is set to `Overflow::Scroll`.
        // However, the axis are switched (transposed) because a node that scrolls vertically needs
        // *horizontal* space to be reserved for a scrollbar
        let scrollbar_gutter = style.overflow().transpose().map(|overflow| match overflow {
            Overflow::Scroll => style.scrollbar_width(),
            _ => 0.0,
        });
        // TODO: make side configurable based on the `direction` property
        let mut content_box_inset = container_pb;
        content_box_inset.right += scrollbar_gutter.x;
        content_box_inset.bottom += scrollbar_gutter.y;

        let has_styles_preventing_being_collapsed_through = !style.is_block()
            || style.overflow().x.is_scroll_container()
            || style.overflow().y.is_scroll_container()
            || style.position().is_out_of_flow()
            || padding.top > 0.0
            || padding.bottom > 0.0
            || border.top > 0.0
            || border.bottom > 0.0;
        // || matches!(node_size.height, Some(h) if h > 0.0)
        // || matches!(node_min_size.height, Some(h) if h > 0.0)
        // || !inline_layout.text.is_empty();
        // || inline_layout.layout.inline_boxes().len() > 0;

        // Resolve node's preferred/min/max sizes (width/heights) against the available space (percentages resolve to pixel values)
        // For ContentSize mode, we pretend that the node has no size styles as these should be ignored.
        let (node_size, node_min_size, node_max_size, aspect_ratio) = match sizing_mode {
            SizingMode::ContentSize => {
                let node_size = known_dimensions;
                let node_min_size = Size::NONE;
                let node_max_size = Size::NONE;
                (node_size, node_min_size, node_max_size, None)
            }
            SizingMode::InherentSize => {
                let aspect_ratio = style.aspect_ratio();
                let style_size = style
                    .size()
                    .maybe_resolve(parent_size, resolve_calc_value)
                    .maybe_apply_aspect_ratio(aspect_ratio)
                    .maybe_add(box_sizing_adjustment);
                let style_min_size = style
                    .min_size()
                    .maybe_resolve(parent_size, resolve_calc_value)
                    .maybe_apply_aspect_ratio(aspect_ratio)
                    .maybe_add(box_sizing_adjustment);
                let style_max_size = style
                    .max_size()
                    .maybe_resolve(parent_size, resolve_calc_value)
                    .maybe_add(box_sizing_adjustment);

                let node_size =
                    known_dimensions.or(style_size.maybe_clamp(style_min_size, style_max_size));
                (node_size, style_min_size, style_max_size, aspect_ratio)
            }
        };

        let suppresses_baseline = style.contain().suppresses_baseline();
        drop(style);

        // Short circuit if inline context contains no text or inline boxes
        if !has_styles_preventing_being_collapsed_through
            && inline_layout.text.is_empty()
            && inline_layout.layout.inline_boxes().len() == 0
        {
            // Put layout back
            self.nodes[node_id]
                .data
                .downcast_element_mut()
                .unwrap()
                .inline_layout_data = Some(inline_layout);
            return LayoutOutput::from_outer_size(
                Size::ZERO.maybe_max(container_pb.sum_axes().map(Some)),
            );
        }

        // Compute available space
        let available_space = Size {
            width: known_dimensions
                .width
                .map(AvailableSpace::from)
                .unwrap_or(available_space.width)
                .maybe_set(known_dimensions.width)
                .maybe_set(node_size.width)
                .map_definite_value(|size| {
                    (size.maybe_clamp(node_min_size.width, node_max_size.width)
                        - content_box_inset.horizontal_axis_sum())
                    .max(0.0)
                }),
            height: known_dimensions
                .height
                .map(AvailableSpace::from)
                .unwrap_or(available_space.height)
                .maybe_set(known_dimensions.height)
                .maybe_set(node_size.height)
                .map_definite_value(|size| {
                    (size.maybe_clamp(node_min_size.height, node_max_size.height)
                        - content_box_inset.vertical_axis_sum())
                    .max(0.0)
                }),
        };

        // Compute size of inline boxes
        let child_inputs = taffy::tree::LayoutInput {
            known_dimensions: Size::NONE,
            available_space,
            sizing_mode: SizingMode::InherentSize,
            parent_size: Size {
                width: available_space.width.into_option(),
                // Anonymous blocks do not establish the containing block for percentages.
                height: if self.nodes[node_id].is_anonymous() {
                    parent_size.height
                } else {
                    available_space.height.into_option()
                },
            },
            // Atomic inlines (e.g. inline-block) establish independent formatting
            // contexts: their margins never collapse with their children's margins.
            vertical_margins_are_collapsible: taffy::Line::FALSE,
            ..inputs
        };
        #[cfg(feature = "floats")]
        let float_child_inputs = taffy::tree::LayoutInput {
            available_space: Size::MAX_CONTENT,
            ..child_inputs
        };

        // Atomic inline descendants of an inline note are measured through the
        // same Taffy child-layout path as ordinary inline boxes. Their final
        // advances then feed the note's grapheme/box-unit prefix profile.
        for note in &mut inline_layout.inline_notes {
            for inline_box in note.layout.inline_boxes_mut() {
                if inline_box.kind != parley::InlineBoxKind::InFlow {
                    continue;
                }
                let child_node_id = NodeId::from_u64(inline_box.id);
                let style = self.child_layout_style(&self.nodes[child_node_id]);
                let margin = style
                    .margin()
                    .resolve_or_zero(inputs.parent_size, resolve_calc_value);
                let padding = style
                    .padding()
                    .resolve_or_zero(inputs.parent_size, resolve_calc_value);
                let border = style
                    .border()
                    .resolve_or_zero(inputs.parent_size, resolve_calc_value);
                let is_flow = matches!(
                    style.effective_display().inside(),
                    DisplayInside::Flow | DisplayInside::FlowRoot
                );
                let baseline_source = style.style.get_box().clone_baseline_source();
                let uses_last_baseline = match baseline_source {
                    BaselineSource::Auto => is_flow,
                    BaselineSource::First => false,
                    BaselineSource::Last => true,
                };
                let overflow = style.overflow();
                let is_scroll_container = !matches!(overflow.y, Overflow::Visible | Overflow::Clip);
                let is_block_axis_scroll_container = is_flow
                    && is_scroll_container
                    && !style
                        .flags
                        .intersects(StyleFlags::IS_BUTTON | StyleFlags::IS_BUTTON_INPUT);
                let contain_layout = style.style.get_box().clone_contain().contains(Contain::LAYOUT);
                let exports_baseline = !(baseline_source == BaselineSource::Auto
                    && is_block_axis_scroll_container)
                    && !contain_layout;
                let auto_inline_size = style.size().width.is_auto();
                let inline_insets = padding.horizontal_axis_sum() + border.horizontal_axis_sum();
                let cached_max_content_inline_size = auto_inline_size
                    .then(|| {
                        self.nodes[child_node_id]
                            .element_data()
                            .and_then(|element| element.inline_layout_data.as_ref())
                            .filter(|layout| layout.layout.lines().count() == 1)
                            .map(|layout| layout.layout.calculate_content_widths().max / scale)
                    })
                    .flatten();
                // A note subline treats an inline-block as one atomic item. Its auto inline
                // size must therefore see its max-content line, so the note's outer two-row
                // split cannot introduce extra rows inside the atom. Explicit width sizing
                // keywords are still resolved by `inline_box_inputs` below.
                let mut note_child_inputs = child_inputs;
                note_child_inputs.available_space = Size::MAX_CONTENT;
                let mut child_inputs =
                    inline_box_inputs(style.size().width, margin, note_child_inputs);
                if let Some(max_content_inline_size) = cached_max_content_inline_size {
                    child_inputs.known_dimensions.width =
                        Some(max_content_inline_size + inline_insets);
                }
                drop(style);

                let mut output = self.compute_child_layout(
                    crate::taffy_node_id(child_node_id),
                    child_inputs,
                );
                if auto_inline_size {
                    let max_content_inline_size = self.nodes[child_node_id]
                        .element_data()
                        .and_then(|element| element.inline_layout_data.as_ref())
                        .map(|layout| layout.layout.calculate_content_widths().max / scale);
                    if let Some(max_content_inline_size) = max_content_inline_size {
                        let current_content_size =
                            (output.size.width - inline_insets).max(0.0);
                        let max_content_border_box = output.size.width
                            + (max_content_inline_size - current_content_size).max(0.0);
                        // The atom's inner line breaker compares accumulated advances
                        // with the content width. At some DPI/zoom products a width
                        // exactly equal to the max-content advance still breaks the
                        // atom, so only re-measure when the atom actually split. This
                        // keeps single-line atoms (the common case) on one layout pass.
                        let split = self.nodes[child_node_id]
                            .element_data()
                            .and_then(|element| element.inline_layout_data.as_ref())
                            .is_some_and(|layout| layout.layout.lines().count() > 1);
                        if split && max_content_border_box >= output.size.width {
                            // Give the refreshed max-content width a subpixel cushion
                            // so the line breaker no longer sees an exact fit.
                            child_inputs.known_dimensions.width = Some(
                                max_content_border_box + INLINE_BOX_MAX_CONTENT_CUSHION,
                            );
                            output = self.compute_child_layout(
                                crate::taffy_node_id(child_node_id),
                                child_inputs,
                            );
                        }
                    }
                }
                inline_box.width = (margin.left + margin.right + output.size.width) * scale;
                inline_box.baseline = if exports_baseline {
                    let baseline = if uses_last_baseline {
                        output.baselines.last.or(output.baselines.first)
                    } else {
                        output.baselines.first.or(output.baselines.last)
                    };
                    baseline.map(|baseline| {
                        let baseline = if is_scroll_container {
                            baseline.clamp(0.0, output.size.height)
                        } else {
                            baseline
                        };
                        (margin.top + baseline) * scale
                    })
                } else {
                    None
                };
                let margin_box_height = margin.top + margin.bottom + output.size.height;
                inline_box.height = if inline_box.baseline.is_some() {
                    (margin_box_height * scale).min(f32::MAX)
                } else {
                    (margin_box_height.max(0.0) * scale).min(f32::MAX)
                };

                let child_layout = self.nodes[child_node_id].unrounded_layout_mut();
                child_layout.size = output.size;
                child_layout.scrollable_overflow_rect = output.scrollable_overflow_rect;
                child_layout.padding = padding;
                child_layout.border = border;
                child_layout.margin = margin;
            }

            note.layout.break_all_lines(None);
            note.segments = super::construct::inline_note_segments(
                &note.layout,
                &note.text,
                &note.ruby_ranges,
            );
            note.min_content_advance = note
                .segments
                .iter()
                .map(|segment| segment.min_content_advance)
                .fold(0.0, f32::max);
            note.max_content_advance = note
                .segments
                .iter()
                .map(|segment| segment.max_content_advance)
                .fold(0.0, f32::max)
                .max(note.min_content_advance);
        }
        let note_intrinsic_by_id: std::collections::HashMap<_, _> = inline_layout
            .inline_notes
            .iter()
            .map(|note| {
                (
                    note.node_id.as_u64(),
                    (
                        note.min_content_advance,
                        note.max_content_advance,
                        note.box_edges,
                        note.layout.is_rtl(),
                    ),
                )
            })
            .collect();
        let mut assigned_note_ids = std::collections::HashSet::new();
        let intrinsic_note_widths: Vec<_> = inline_layout
            .layout
            .inline_boxes()
            .enumerate()
            .filter_map(|(index, inline_box)| {
                if inline_box.kind != parley::InlineBoxKind::CustomInFlow
                    || !assigned_note_ids.insert(inline_box.id)
                {
                    return None;
                }
                let (min_content, max_content, edges, is_rtl) =
                    *note_intrinsic_by_id.get(&inline_box.id)?;
                let (start, end) = if is_rtl {
                    (
                        edges.margin.right + edges.padding.right + edges.border.right,
                        edges.margin.left + edges.padding.left + edges.border.left,
                    )
                } else {
                    (
                        edges.margin.left + edges.padding.left + edges.border.left,
                        edges.margin.right + edges.padding.right + edges.border.right,
                    )
                };
                let min_extra = if edges.clone_decoration {
                    start + end
                } else {
                    start.max(end)
                };
                Some((index, min_content + min_extra, max_content + start + end))
            })
            .collect();
        for (index, min, max) in intrinsic_note_widths {
            inline_layout
                .layout
                .set_inline_box_intrinsic_widths(index, min, max);
        }

        // Update inline boxes
        #[cfg(feature = "writing-mode")]
        let parent_vertical = self.layout_wm_of(node_id).is_vertical();
        #[cfg(not(feature = "writing-mode"))]
        let parent_vertical = false;
        for ibox in inline_layout.layout.inline_boxes_mut() {
            if matches!(
                ibox.kind,
                parley::InlineBoxKind::HangBoundary
                    | parley::InlineBoxKind::InlineEdge
                    | parley::InlineBoxKind::Anchor
                    | parley::InlineBoxKind::OutOfFlow
                    | parley::InlineBoxKind::CustomOutOfFlow
                    | parley::InlineBoxKind::CustomInFlow
            ) {
                continue;
            }
            let style = self.child_layout_style(&self.nodes[NodeId::from_u64(ibox.id)]);
            let margin = style
                .margin()
                .resolve_or_zero(inputs.parent_size, resolve_calc_value);
            let padding = style
                .padding()
                .resolve_or_zero(inputs.parent_size, resolve_calc_value);
            let border = style
                .border()
                .resolve_or_zero(inputs.parent_size, resolve_calc_value);

            #[cfg(feature = "floats")]
            let is_floated = style.float().is_floated();
            #[cfg(not(feature = "floats"))]
            let is_floated = false;

            let is_out_of_flow = style.position().is_out_of_flow();
            // `baseline-source: auto` selects the last baseline for inline-blocks and the first
            // for other atomic inlines. A block-axis scroll-container inline-block (except buttons)
            // instead uses its bottom margin edge, but only with `auto` (css-align-3 §9.1).
            // `overflow: clip` is not a scroll container. Exported scroll-container baselines
            // are clamped to the border box.
            // A layout-contained box is treated as having no baseline (css-contain-1 §3.3).
            let overflow = style.overflow();
            let box_style = style.style.get_box();
            let is_flow = matches!(
                style.effective_display().inside(),
                DisplayInside::Flow | DisplayInside::FlowRoot
            );
            let baseline_source = box_style.clone_baseline_source();
            let uses_last_baseline = match baseline_source {
                BaselineSource::Auto => is_flow,
                BaselineSource::First => false,
                BaselineSource::Last => true,
            };
            let is_scroll_container = !matches!(overflow.y, Overflow::Visible | Overflow::Clip);
            let is_block_axis_scroll_container = is_flow
                && is_scroll_container
                && !style
                    .flags
                    .intersects(StyleFlags::IS_BUTTON | StyleFlags::IS_BUTTON_INPUT);
            let contain_layout = box_style.clone_contain().contains(Contain::LAYOUT);
            let exports_baseline = !(baseline_source == BaselineSource::Auto
                && is_block_axis_scroll_container)
                && !contain_layout;
            let auto_inline_size = style.size().width.is_auto();
            let inline_insets = padding.horizontal_axis_sum() + border.horizontal_axis_sum();
            let box_inputs = self.inline_box_inputs_for_child(
                NodeId::from_u64(ibox.id),
                scale,
                style.size().width,
                margin,
                padding,
                border,
                child_inputs,
            );
            drop(style);

            if is_out_of_flow || is_floated {
                ibox.width = 0.0;
                ibox.height = 0.0;
                ibox.baseline = None;
            } else {
                let mut box_inputs = box_inputs;
                let mut output =
                    self.compute_child_layout(taffy::NodeId::from(ibox.id), box_inputs);
                if let Some(token) = output.break_token {
                    // Only a box that genuinely continues into the next fragmentainer moves
                    // the inline root's continuation: a table token, or an inline token that
                    // consumed some of the box. A line-level token left at line 0 with
                    // nothing consumed is the ordinary "move whole" signal and keeps the
                    // inline root's own line logic.
                    if token.kind == BreakTokenKind::Table
                        || (token.kind == BreakTokenKind::Inline
                            && token.consumed_block_size > 0.5)
                    {
                        atomic_break_token.get_or_insert(token);
                    }
                }
                if auto_inline_size {
                    let refreshed = self.nodes[NodeId::from_u64(ibox.id)]
                        .element_data()
                        .and_then(|element| element.inline_layout_data.as_ref())
                        .map(|layout| layout.layout.calculate_content_widths().max / scale);
                    if let Some(max_content_inline_size) = refreshed {
                        let natural = max_content_inline_size + inline_insets;
                        let fits = match box_inputs.available_space.width {
                            taffy::AvailableSpace::MinContent => false,
                            taffy::AvailableSpace::MaxContent => true,
                            taffy::AvailableSpace::Definite(limit) => natural <= limit,
                        };
                        if fits && natural > output.size.width {
                            box_inputs.known_dimensions.width =
                                Some(natural + INLINE_BOX_MAX_CONTENT_CUSHION);
                            output =
                                self.compute_child_layout(taffy::NodeId::from(ibox.id), box_inputs);
                        }
                    }
                }
                ibox.baseline = if exports_baseline {
                    let baseline = if uses_last_baseline {
                        output.baselines.last.or(output.baselines.first)
                    } else {
                        output.baselines.first.or(output.baselines.last)
                    };
                    baseline.map(|baseline| {
                        let baseline = if is_scroll_container {
                            baseline.clamp(0.0, output.size.height)
                        } else {
                            baseline
                        };
                        (margin.top + baseline) * scale
                    })
                } else {
                    None
                };
                let advance = (margin.left + margin.right + output.size.width) * scale;
                ibox.width = if parent_vertical
                    && ibox.kind == parley::InlineBoxKind::InFlow
                    && ibox.baseline.is_some()
                {
                    // The child's border box is rounded independently when it is
                    // finalized. Keep one whole physical pixel beyond the rounded
                    // inline extent so the following glyph cannot sit under it.
                    advance.ceil() + 1.0
                } else {
                    advance
                };
                // Vertical margins adjust the space the box reserves in the line. A box with a
                // baseline splits that space into ascent (`margin.top + baseline`) and descent
                // (`margin.bottom + height - baseline`), either of which may be negative. A box
                // without a baseline sits on the baseline and cannot reserve negative space.
                // Kept finite: huge author lengths can sum to infinity, which is taller than
                // the line breaker's `f32::MAX` height limit, and it then yields
                // `MaxHeightExceeded` for this box forever without advancing.
                let margin_box_height = margin.top + margin.bottom + output.size.height;
                ibox.height = if ibox.baseline.is_some() {
                    (margin_box_height * scale).min(f32::MAX)
                } else {
                    (margin_box_height.max(0.0) * scale).min(f32::MAX)
                };
            }
        }

        let inline_boxes: Vec<_> = inline_layout.layout.inline_boxes().collect();
        let mut visible_box_suffix = vec![false; inline_boxes.len() + 1];
        for index in (0..inline_boxes.len()).rev() {
            let inline_box = inline_boxes[index];
            let visible = match inline_box.kind {
                parley::InlineBoxKind::InFlow => inline_box.width > 0.0 || inline_box.height > 0.0,
                parley::InlineBoxKind::CustomInFlow
                | parley::InlineBoxKind::CustomInFlowCentered => true,
                parley::InlineBoxKind::InlineEdge => inline_box.width != 0.0,
                parley::InlineBoxKind::OutOfFlow
                | parley::InlineBoxKind::CustomOutOfFlow
                | parley::InlineBoxKind::HangBoundary
                | parley::InlineBoxKind::Anchor => false,
            };
            visible_box_suffix[index] = visible || visible_box_suffix[index + 1];
        }
        let mut visible_text_suffix = vec![false; inline_layout.text.len() + 1];
        let mut text_has_visible = false;
        for (index, character) in inline_layout.text.char_indices().rev() {
            text_has_visible |= !character.is_whitespace();
            visible_text_suffix[index] = text_has_visible;
        }
        let following_content: Vec<_> = inline_layout
            .inline_notes
            .iter()
            .map(|note| {
                let marker = inline_boxes.iter().enumerate().find(|(_, inline_box)| {
                    inline_box.kind == parley::InlineBoxKind::CustomInFlow
                        && inline_box.id == note.node_id.as_u64()
                });
                let Some((first_index, marker)) = marker else {
                    return false;
                };
                let has_text = visible_text_suffix
                    .get(marker.index)
                    .copied()
                    .unwrap_or(false);
                let next_box = first_index.saturating_add(note.slot_count).min(inline_boxes.len());
                has_text || visible_box_suffix[next_box]
            })
            .collect();
        for (note, has_following_content) in
            inline_layout.inline_notes.iter_mut().zip(following_content)
        {
            note.has_following_content = has_following_content;
        }

        let text_indent = self.nodes[node_id]
            .primary_styles()
            .map(|s| s.clone_text_indent())
            .unwrap_or_else(GenericTextIndent::zero);
        let indent_options = IndentOptions {
            each_line: text_indent.each_line,
            hanging: text_indent.hanging,
        };
        // Percentage indents do not contribute to intrinsic widths.
        inline_layout.layout.set_text_indent(
            text_indent.length.resolve(CSSPixelLength::new(0.0)).px() * scale,
            indent_options,
        );

        let pbw = container_pb.horizontal_components().sum() * scale;
        let width = known_dimensions
            .width
            .map(|w| (w * scale) - pbw)
            .unwrap_or_else(|| {
                // TODO: Cache content widths.
                //
                // This is a little tricky as the size of the inline boxes may depend on whether we are sizing under
                // and a min-content or max-content constraint. So if we want to compute both widths in one pass then
                // we need to store both a min-content and max-content size on each box.
                let content_sizes = inline_layout.layout.calculate_content_widths();
                let min_content_width = content_sizes.min;
                let max_content_width = content_sizes.max;

                #[cfg(feature = "floats")]
                let float_width = match available_space.width {
                    AvailableSpace::Definite(_) => 0.0,
                    AvailableSpace::MinContent => {
                        let mut width: f32 = 0.0;
                        for ibox in inline_layout.layout.inline_boxes_mut() {
                            if matches!(
                                ibox.kind,
                                parley::InlineBoxKind::HangBoundary
                                    | parley::InlineBoxKind::InlineEdge
                                    | parley::InlineBoxKind::Anchor
                            ) {
                                continue;
                            }
                            let (is_floated, margin) = {
                                let style =
                                    self.child_layout_style(&self.nodes[NodeId::from_u64(ibox.id)]);
                                (
                                    style.float().is_floated(),
                                    style
                                        .margin()
                                        .resolve_or_zero(inputs.parent_size, resolve_calc_value),
                                )
                            };

                            if is_floated {
                                let output = self.compute_child_layout(
                                    taffy::NodeId::from(ibox.id),
                                    subtract_margins(child_inputs, margin),
                                );
                                width = width.max(output.size.width + margin.left + margin.right);
                            }
                        }

                        width * scale
                    }
                    AvailableSpace::MaxContent => {
                        // When computing a max-content size the available width is effectively
                        // infinite, so floats never wrap onto a new "band" due to a lack of
                        // horizontal space. They only move below preceding floats when the `clear`
                        // property forces them to.
                        //
                        // Floats that share a band sit side-by-side and so their widths sum, whereas
                        // floats pushed onto a new band (via `clear`) stack vertically and so we
                        // take the maximum extent across bands rather than summing.
                        let mut left_band: f32 = 0.0;
                        let mut right_band: f32 = 0.0;
                        let mut width: f32 = 0.0;
                        for ibox in inline_layout.layout.inline_boxes_mut() {
                            if matches!(
                                ibox.kind,
                                parley::InlineBoxKind::HangBoundary
                                    | parley::InlineBoxKind::InlineEdge
                                    | parley::InlineBoxKind::Anchor
                            ) {
                                continue;
                            }
                            let (float, clear, margin) = {
                                let style =
                                    self.child_layout_style(&self.nodes[NodeId::from_u64(ibox.id)]);
                                (
                                    style.float(),
                                    style.clear(),
                                    style
                                        .margin()
                                        .resolve_or_zero(inputs.parent_size, resolve_calc_value),
                                )
                            };

                            if float.is_floated() {
                                if matches!(clear, Clear::Left | Clear::Both) {
                                    left_band = 0.0;
                                }
                                if matches!(clear, Clear::Right | Clear::Both) {
                                    right_band = 0.0;
                                }

                                let output = self.compute_child_layout(
                                    taffy::NodeId::from(ibox.id),
                                    subtract_margins(child_inputs, margin),
                                );
                                let box_width = output.size.width + margin.left + margin.right;

                                match float {
                                    Float::Left => left_band += box_width,
                                    Float::Right => right_band += box_width,
                                    Float::None => {}
                                }
                                width = width.max(left_band + right_band);
                            }
                        }

                        width * scale
                    }
                };

                #[cfg(not(feature = "floats"))]
                let float_width = 0.0;

                let computed_width = match available_space.width {
                    AvailableSpace::MinContent => min_content_width.max(float_width),
                    AvailableSpace::MaxContent => max_content_width + float_width,
                    AvailableSpace::Definite(limit) => (limit * scale)
                        .min(max_content_width + float_width)
                        .max(min_content_width),
                }
                .ceil();

                let style_width = node_size.width.map(|w| w * scale);
                let min_width = node_min_size.width.map(|w| w * scale);
                let max_width = node_max_size.width.map(|w| w * scale);

                (style_width)
                    .unwrap_or(computed_width + pbw)
                    .max(computed_width)
                    .maybe_clamp(min_width, max_width)
                    - pbw
            });

        #[cfg(not(feature = "floats"))]
        let _ = block_ctx; // Suppress unused variable warning

        // Set block context width if this is a block context root
        #[cfg(feature = "floats")]
        let is_bfc_root = block_ctx.is_bfc_root();
        #[cfg(feature = "floats")]
        if is_bfc_root {
            block_ctx.set_width((width + pbw) / scale);
        }

        // Create sub-context to account for the inline layout's padding/border
        #[cfg(feature = "floats")]
        let outer_block_ctx = block_ctx;
        #[cfg(feature = "floats")]
        let mut block_ctx =
            outer_block_ctx.sub_context(container_pb.top, [container_pb.left, container_pb.right]);
        // block_ctx.apply_content_box_inset([container_pb.left, container_pb.right]);

        if inputs.run_mode == taffy::RunMode::ComputeSize
            && inputs.axis == RequestedAxis::Horizontal
        {
            // Put layout back
            self.nodes[node_id]
                .data
                .downcast_element_mut()
                .unwrap()
                .inline_layout_data = Some(inline_layout);

            let measured_size = inputs.known_dimensions.unwrap_or(taffy::Size {
                width: width.ceil() / scale,
                // Height is ignored if RequestedAxis if Horizontal
                height: 0.0,
            });

            let clamped_size = inputs
                .known_dimensions
                .or(node_size)
                .unwrap_or(measured_size + content_box_inset.sum_axes())
                .maybe_clamp(node_min_size, node_max_size)
                .maybe_max(container_pb.sum_axes().map(Some));

            return LayoutOutput::from_outer_size(clamped_size);
        }

        let resolved_text_indent = text_indent
            .length
            .resolve(CSSPixelLength::new((width / scale).max(0.0)))
            .px();
        inline_layout
            .layout
            .set_text_indent(resolved_text_indent * scale, indent_options);

        let inline_wraps = self.nodes[node_id]
            .primary_styles()
            .or_else(|| {
                self.nodes[node_id]
                    .parent
                    .and_then(|parent| self.nodes[parent].primary_styles())
            })
            .is_none_or(|styles| {
                stylo_to_parley::text_wrap_mode(styles.clone_text_wrap_mode())
                    == parley::TextWrapMode::Wrap
            });

        // A ruby annotation is drawn but takes no room in the line (CSS Ruby 1: the annotation
        // is laid out over its base), so its advances are cleared before the lines are broken.
        inline_layout
            .layout
            .clear_advances(&inline_layout.text, &inline_layout.ruby_ranges);

        // In vertical writing modes Taffy's block axis is physical x, so a line box must be as
        // tall as its tallest box rather than `max(ascent) + max(descent)` (CSS Writing Modes 3
        // §7.1: the font's ascent and descent belong to the inline axis).
        #[cfg(feature = "writing-mode")]
        {
            let wm = self.layout_wm_of(node_id);
            inline_layout.layout.set_vertical(wm.is_vertical());
            if wm.is_vertical() {
                inline_layout.layout.apply_vertical_shaping_compatibility(
                    &inline_layout.text,
                    text_orientation(wm.is_sideways(), wm.is_upright()),
                );
            }
        }

        #[cfg(not(feature = "floats"))]
        {
            if inline_layout.inline_notes.is_empty() {
                inline_layout.layout.break_all_lines(Some(width));
            } else {
                let parent_strut = inline_note_parent_strut(&inline_layout.layout);
                let notes = &inline_layout.inline_notes;
                let source_indices: std::collections::HashMap<_, _> = notes
                    .iter()
                    .enumerate()
                    .map(|(index, note)| (note.node_id.as_u64(), index))
                    .collect();
                let mut cursors = vec![InlineNoteCursor::default(); notes.len()];
                let fragments = &mut inline_layout.inline_note_fragments;
                fragments.fill(None);
                let mut breaker = inline_layout.layout.break_lines();
                {
                    let state = breaker.state_mut();
                    state.set_layout_max_advance(width);
                    state.set_line_max_advance(width);
                }

                while let Some(yield_data) = breaker.break_next() {
                    match yield_data {
                        YieldData::InlineBoxBreak(box_break) => {
                            if resolve_inline_note_break(
                                &mut breaker,
                                &box_break,
                                notes,
                                &source_indices,
                                &mut cursors,
                                fragments,
                                parent_strut,
                                inline_wraps,
                            )
                            .is_none()
                            {
                                breaker.resolve_custom_inline_box(
                                    box_break.inline_box_index,
                                    0.0,
                                    0.0,
                                    0.0,
                                    0.0,
                                    0.0,
                                    parley::InlineBoxKind::OutOfFlow,
                                );
                            }
                        }
                        YieldData::LineBreak(_) | YieldData::MaxHeightExceeded(_) => {}
                    }
                }
                breaker.finish();
            }
        }

        // Out-of-flow candidates bubbled up from this container and its in-flow subtree.
        // These are laid out by the out-of-flow positioning pass (`compute_oof_layout`).
        let mut oof_candidates = OofCandidates::new();

        // Perform inline layout
        #[cfg(feature = "floats")]
        {
            // `perform_layout` breaks lines independently of `compute_size`, so the cleared
            // annotation advances and the writing mode have to be re-applied here.
            inline_layout
                .layout
                .clear_advances(&inline_layout.text, &inline_layout.ruby_ranges);
            #[cfg(feature = "writing-mode")]
            {
                let wm = self.layout_wm_of(node_id);
                inline_layout.layout.set_vertical(wm.is_vertical());
                if wm.is_vertical() {
                    inline_layout.layout.apply_vertical_shaping_compatibility(
                        &inline_layout.text,
                        text_orientation(wm.is_sideways(), wm.is_upright()),
                    );
                }
            }
            let parent_strut = inline_note_parent_strut(&inline_layout.layout);
            let source_indices: std::collections::HashMap<_, _> = inline_layout
                .inline_notes
                .iter()
                .enumerate()
                .map(|(index, note)| (note.node_id.as_u64(), index))
                .collect();

            // `text-wrap: balance` re-breaks the paragraph at the narrowest width that keeps
            // the same number of lines (CSS Text 4 §5.4). Browsers cap the work by limiting
            // balancing to a short block (Chromium: 6 lines); each candidate is one more line
            // pass, so the search is bounded by O(log(width)) passes.
            let text_wrap_style = self.nodes[node_id]
                .primary_styles()
                .or_else(|| {
                    self.nodes[node_id]
                        .parent
                        .and_then(|parent| self.nodes[parent].primary_styles())
                })
                .map(|styles| styles.clone_text_wrap_style());
            let balance = inline_wraps
                && width > 0.0
                && matches!(
                    text_wrap_style,
                    Some(style::computed_values::text_wrap_style::T::Balance)
                );
            // Without floats every committed line box spans the block, which is the width
            // alignment and justification must use once the lines break at a narrower balanced
            // width. With floats a line's box is its band, so it keeps the width it broke in.
            let float_free = !block_ctx.has_floats()
                && !inline_layout
                    .layout
                    .inline_boxes()
                    .any(|inline_box| inline_box.kind == parley::InlineBoxKind::CustomOutOfFlow);

            let float_state = block_ctx.save_float_state();
            let mut run_lines =
                |balance_width: Option<f32>, line_box_width: Option<f32>| -> (usize, f32, usize) {
                    // A retry starts from the floats the block began with; only the pass that
                    // ends up being the layout leaves its floats in the context.
                    block_ctx.restore_float_state(float_state.clone());
                    inline_layout.inline_note_fragments.fill(None);
                    let notes = &inline_layout.inline_notes;
                    let mut note_cursors = vec![InlineNoteCursor::default(); notes.len()];
                    let note_fragments = &mut inline_layout.inline_note_fragments;
                    let mut breaker = inline_layout.layout.break_lines();
                    breaker.set_line_box_advance(line_box_width);
                    // Every line fills the same proportion of its band, so a line narrowed by
                    // a float keeps as much of it free as a line broken at the block's width.
                    let target = |band: f32| {
                        balance_width.map_or(band, |width_target| {
                            (band * (width_target / width)).min(band)
                        })
                    };
                    let initial_slot = block_ctx.find_content_slot(0.0, Clear::None, None);
                    let mut has_active_floats = initial_slot.segment_id.is_some();
                    let initial_band = initial_slot.width * scale;
                    let state = breaker.state_mut();
                    state.set_layout_max_advance(width);
                    state.set_line_max_advance(target(initial_band));
                    state.set_line_x(initial_slot.x * scale);
                    state.set_line_y((initial_slot.y * scale) as f64);

                    // TODO: revert state and retry layout if a line doesn't fit
                    //
                    // Save initial state. Saved state is used to revert the layout to a previous state if needed
                    // (e.g. to revert a line that doesn't fit in the space it was laid out into)
                    //
                    // let mut saved_state = breaker.state().clone();

                    while let Some(yield_data) = breaker.break_next() {
                        match yield_data {
                            YieldData::LineBreak(_line_break_data) => {
                                let state = breaker.state_mut();

                                if has_active_floats {
                                    // TODO: revert state and retry layout if a line doesn't fit
                                    // saved_state = state.clone();

                                    let min_y = state.line_y() / scale as f64;
                                    let next_slot =
                                        block_ctx.find_content_slot(min_y as f32, Clear::None, None);
                                    has_active_floats = next_slot.segment_id.is_some();

                                    let band = next_slot.width * scale;
                                    state.set_line_max_advance(target(band));
                                    state.set_line_x(next_slot.x * scale);
                                    state.set_line_y((next_slot.y * scale) as f64);
                                } else {
                                    state.set_line_x(0.0);
                                    state.set_line_max_advance(target(width));
                                }

                                continue;
                            }
                            YieldData::MaxHeightExceeded(_data) => {
                                // TODO
                                continue;
                            }
                            YieldData::InlineBoxBreak(box_break_data) => {
                                if let Some(line_broken) = resolve_inline_note_break(
                                    &mut breaker,
                                    &box_break_data,
                                    notes,
                                    &source_indices,
                                    &mut note_cursors,
                                    note_fragments,
                                    parent_strut,
                                    inline_wraps,
                                ) {
                                    if line_broken {
                                        let state = breaker.state_mut();
                                        let min_y = (state.line_y() / scale as f64) as f32;
                                        let next_slot =
                                            block_ctx.find_content_slot(min_y, Clear::None, None);
                                        has_active_floats = next_slot.segment_id.is_some();
                                        let band = next_slot.width * scale;
                                        state.set_line_max_advance(target(band));
                                        state.set_line_x(next_slot.x * scale);
                                        state.set_line_y((next_slot.y * scale) as f64);
                                    }
                                    continue;
                                }

                                let node_id = NodeId::from_u64(box_break_data.inline_box_id);

                                let (direction, clear, margin) = {
                                    let style = self.child_layout_style(&self.nodes[node_id]);
                                    // We can assume that the box is a float because we only set `break_on_box: true` for floats
                                    let direction = match style.float() {
                                        Float::Left => taffy::FloatDirection::Left,
                                        Float::Right => taffy::FloatDirection::Right,
                                        Float::None => unreachable!(),
                                    };
                                    (
                                        direction,
                                        style.clear(),
                                        style
                                            .margin()
                                            .resolve_or_zero(inputs.parent_size, resolve_calc_value),
                                    )
                                };

                                let margin_sum = margin.sum_axes();

                                let mut output = self.compute_child_layout(
                                    crate::taffy_node_id(node_id),
                                    float_child_inputs,
                                );

                                // A float that has no room left beside the line it appears on starts a
                                // new line instead of overlapping that line's text: line boxes are
                                // shortened by floats, and content already broken into a line is never
                                // re-broken to make room for one. Breaking only helps when the float
                                // would otherwise land at the top of the current line: a float that
                                // overflows the line's band, or that is pushed below an earlier float,
                                // is placed outside the line anyway. A float that starts a line is
                                // never moved down for want of room (CSS 2.1 §9.5 places it as high
                                // as possible).
                                let float_width = (output.size.width + margin.left + margin.right) * scale;
                                let (line_band, line_advance, line_indent) = {
                                    let state = breaker.state();
                                    (
                                        state.line_max_advance(),
                                        state.current_line_advance(),
                                        breaker.current_line_indent(),
                                    )
                                };
                                let breaks_line = line_advance > 0.0
                                    && line_indent + line_advance + float_width
                                        > line_band + FLOAT_LINE_FIT_CUSHION
                                    && (!has_active_floats
                                        || float_width <= line_band + FLOAT_LINE_FIT_CUSHION);
                                if breaks_line {
                                    let _ = breaker.break_current_line();
                                    let state = breaker.state_mut();
                                    let min_y = (state.line_y() / scale as f64) as f32;
                                    let next_slot = block_ctx.find_content_slot(min_y, Clear::None, None);
                                    has_active_floats = next_slot.segment_id.is_some();
                                    let band = next_slot.width * scale;
                                    state.set_line_max_advance(target(band));
                                    state.set_line_x(next_slot.x * scale);
                                    state.set_line_y((next_slot.y * scale) as f64);
                                }

                                let state = breaker.state_mut();
                                let min_y = state.line_y() as f32 / scale;

                                // Note: `pos` is content-box relative
                                let pos = block_ctx.place_floated_box(
                                    crate::taffy_node_id(node_id).into(),
                                    output.size + margin_sum,
                                    min_y,
                                    direction,
                                    clear,
                                    false,
                                );

                                let min_y = state.line_y() / scale as f64; //.max(pos.y as f64);
                                let next_slot =
                                    block_ctx.find_content_slot(min_y as f32, Clear::None, None);
                                has_active_floats = next_slot.segment_id.is_some();

                                let band = next_slot.width * scale;
                                state.set_line_max_advance(target(band));
                                state.set_line_x(next_slot.x * scale);
                                state.set_line_y((next_slot.y * scale) as f64);

                                let location = taffy::Point {
                                    x: pos.x + margin.left + container_pb.left,
                                    y: pos.y + margin.top + container_pb.top,
                                };
                                let layout = self.nodes[node_id].unrounded_layout_mut();
                                layout.size = output.size;
                                layout.location = location;
                                layout.margin = margin;

                                // Translate anchors from item-relative to container-relative
                                // coordinates and collect candidates bubbled from the float's subtree
                                if !output.oof_candidates.is_empty() {
                                    output.oof_candidates.translate(location);
                                    oof_candidates.append(&mut output.oof_candidates);
                                }

                                // dbg!(&layout.size);
                                // dbg!(&layout.location);

                                // Floats are out-of-flow and must not contribute to the line's height.
                                // After starting a new line the float sits on that empty line, so the
                                // line's advance restarts at zero rather than keeping the old line's.
                                state.append_inline_box_to_line(
                                    if breaks_line { 0.0 } else { box_break_data.advance },
                                    f32::NEG_INFINITY,
                                    f32::NEG_INFINITY,
                                );

                                // if float.is_floated() {
                                //     println!("INLINE FLOATED BOX ({}) {:?}", ibox.id, float);
                                //     println!(
                                //         "w:{} h:{} x:{}, y:{}",
                                //         layout.size.width, layout.size.height, 0, 0
                                //     );
                                // }
                            }
                        }
                    }
                    breaker.finish();
                    let mut content_advance = 0.0f32;
                    let mut emergency_breaks = 0usize;
                    for line in inline_layout.layout.lines() {
                        content_advance += line.metrics().advance;
                        if line.break_reason() == BreakReason::Emergency {
                            emergency_breaks += 1;
                        }
                    }
                    (inline_layout.layout.len(), content_advance, emergency_breaks)
            };

            let (line_count, content_advance, natural_emergency_breaks) = run_lines(None, None);
            if balance && (2..=BALANCE_MAX_LINES).contains(&line_count) {
                // No line can be wider than the space the lines broke in, so the content's
                // total advance divided by the line count is the narrowest width that could
                // possibly still hold it in that many lines. Starting there keeps the search
                // away from widths that can only produce more lines.
                let mut narrow = (content_advance / line_count as f32).min(width).max(0.0);
                // The line count falls monotonically as the available width grows: find the
                // narrowest width that still breaks into `line_count` lines. That width is the
                // most even split the breaker can produce, and the final pass keeps the count.
                let mut wide = width;
                for _ in 0..BALANCE_SEARCH_STEPS {
                    if wide - narrow <= BALANCE_SEARCH_EPSILON {
                        break;
                    }
                    let mid = (wide + narrow) * 0.5;
                    let (count, _, emergency_breaks) = run_lines(Some(mid), None);
                    // A narrower width that breaks a word the greedy layout keeps whole is not
                    // a better balance, and it must not change how many lines the block has.
                    if count == line_count && emergency_breaks <= natural_emergency_breaks {
                        wide = mid;
                    } else {
                        narrow = mid;
                    }
                }
                // Leave the layout of the last (widest accepted) pass in place. Its line
                // boxes report the block's width so alignment and justification fill the
                // block; a block with floats keeps the band widths instead.
                run_lines(Some(wide), float_free.then_some(width));
            }
        }

        // Propagate the height consumed by floats placed within this container to the
        // enclosing block context (so that the BFC root can contain them)
        #[cfg(feature = "floats")]
        let float_height_contribution = block_ctx.floated_content_height_contribution();
        #[cfg(feature = "floats")]
        outer_block_ctx.add_child_floated_content_height_contribution(
            container_pb.top + float_height_contribution,
        );

        let (alignment, last_line_alignment) = self.nodes[node_id]
            .primary_styles()
            .map(|s| {
                (
                    stylo_to_parley::text_align(s.clone_text_align()),
                    stylo_to_parley::text_align_last(s.clone_text_align_last()),
                )
            })
            .unwrap_or((parley::layout::Alignment::Start, None));

        inline_layout.layout.align(
            alignment,
            AlignmentOptions {
                align_when_overflowing: false,
                last_line_alignment,
            },
        );

        // Parley lays out empty text as a single strut-height line (text-editor semantics),
        // but a line box containing no text, inline boxes or other in-flow content is a
        // zero-height line box in CSS (CSS2 §9.4.2).
        let has_inline_content =
            !inline_layout.text.is_empty() || inline_layout.layout.inline_boxes().len() > 0;

        let mut height = if has_inline_content {
            inline_layout.layout.height()
        } else {
            0.0
        };

        // A forced line break (e.g. `<br>` or a preserved newline) at the end of the inline
        // content ends the final line box without starting a new one. Parley still emits an
        // empty line after it (so that editors have a line to place the cursor on), so that
        // line is excluded from the measured height (and from the last baseline).
        let line_count = inline_layout.layout.len();
        let mut trailing_empty_line = None;
        if line_count >= 2
            && let (Some(prev_line), Some(last_line)) = (
                inline_layout.layout.get(line_count - 2),
                inline_layout.layout.get(line_count - 1),
            )
            && prev_line.break_reason() == BreakReason::Explicit
            && last_line.text_range().is_empty()
            && last_line.items().next().is_none()
        {
            height -= last_line.metrics().line_height;
            trailing_empty_line = Some(line_count - 1);
        }

        #[cfg(feature = "floats")]
        {
            if is_bfc_root {
                height = height.max(float_height_contribution * scale)
            };
        }

        let mut margin_anchors = Vec::new();
        let mut margin_anchor_order = 0u32;
        let mut margin_anchor_seen = std::collections::HashSet::new();
        {
            let body_lines = inline_layout.layout.lines().collect::<Vec<_>>();
            for (line_index, line) in body_lines.iter().enumerate() {
                for item in line.items() {
                    let parley::PositionedLayoutItem::InlineBox(inline_box) = item else {
                        continue;
                    };
                    if inline_box.kind == parley::InlineBoxKind::Anchor
                        && is_margin_note_node(&self.nodes, inline_box.id)
                    {
                        let node_id = NodeId::from_u64(inline_box.id);
                        if margin_anchor_seen.insert(node_id) {
                            margin_anchors.push(crate::node::MarginNoteAnchor {
                                node_id,
                                line_index,
                                order: margin_anchor_order,
                            });
                            margin_anchor_order += 1;
                        }
                        continue;
                    }
                    if inline_box.kind != parley::InlineBoxKind::CustomInFlowCentered {
                        continue;
                    }
                    let Some(Some(fragment)) =
                        inline_layout.inline_note_fragments.get(inline_box.index)
                    else {
                        continue;
                    };
                    let Some(source) = inline_layout.inline_notes.get(fragment.source_index) else {
                        continue;
                    };
                    let Some(segment) = source.segments.get(fragment.segment_index) else {
                        continue;
                    };
                    let box_ids = source
                        .layout
                        .inline_boxes()
                        .map(|inline_box| inline_box.id)
                        .collect::<Vec<_>>();
                    for unit_range in [&fragment.first_unit_range, &fragment.second_unit_range] {
                        for unit_index in unit_range.clone() {
                            let Some(box_index) = segment.units[unit_index].inline_box_index else {
                                continue;
                            };
                            let Some(&box_id) = box_ids.get(box_index) else {
                                continue;
                            };
                            if !is_margin_note_node(&self.nodes, box_id) {
                                continue;
                            }
                            let node_id = NodeId::from_u64(box_id);
                            if margin_anchor_seen.insert(node_id) {
                                margin_anchors.push(crate::node::MarginNoteAnchor {
                                    node_id,
                                    line_index,
                                    order: margin_anchor_order,
                                });
                                margin_anchor_order += 1;
                            }
                        }
                    }
                }
            }
        }

        if let Some(mut stream) = inline_layout.interline.take() {
            self.measure_inline_boxes_in_layout(
                &mut stream.layout,
                inputs,
                child_inputs,
                scale,
                parent_vertical,
            );
            let body_lines = inline_layout.layout.lines().collect::<Vec<_>>();
            let parent_strut = inline_note_parent_strut(&inline_layout.layout);
            let body_font_size = parent_strut.map(|strut| strut.font_size).unwrap_or(0.0);
            let body_strut_line_height = parent_strut
                .map(|strut| strut.line_height)
                .filter(|line_height| *line_height > 0.0)
                .unwrap_or_else(|| {
                    body_lines
                        .last()
                        .map(|line| line.metrics().line_height)
                        .unwrap_or(0.0)
                });
            let body_gap = ((body_strut_line_height - body_font_size) * 0.5).max(0.0);

            let source_indices: std::collections::HashMap<_, _> = stream
                .sources
                .iter()
                .enumerate()
                .map(|(index, source)| (source.node_id.as_u64(), index))
                .collect();
            let mut anchors = Vec::new();
            let mut exact_anchor_sources = std::collections::HashSet::new();
            let mut inline_boundaries = vec![Vec::new(); body_lines.len()];
            for (line_index, line) in body_lines.iter().enumerate() {
                for item in line.items() {
                    let parley::PositionedLayoutItem::InlineBox(inline_box) = item else {
                        continue;
                    };
                    if inline_box.kind == parley::InlineBoxKind::Anchor {
                        let Some(&source_index) = source_indices.get(&inline_box.id) else {
                            continue;
                        };
                        if !stream.sources[source_index].active {
                            continue;
                        }
                        if exact_anchor_sources.contains(&source_index) {
                            continue;
                        }
                        anchors.push(InterlineAnchor {
                            source_index,
                            slot: line_index,
                            position: inline_box.x / scale,
                        });
                        continue;
                    }
                    if inline_box.kind != parley::InlineBoxKind::CustomInFlowCentered {
                        continue;
                    }
                    let Some(Some(fragment)) =
                        inline_layout.inline_note_fragments.get(inline_box.index)
                    else {
                        continue;
                    };
                    let Some(source) = inline_layout.inline_notes.get(fragment.source_index) else {
                        continue;
                    };
                    let Some(segment) = source.segments.get(fragment.segment_index) else {
                        continue;
                    };
                    let first_font_size = source
                        .layout
                        .root_span_size_and_line_height()
                        .map(|(font_size, _)| font_size)
                        .unwrap_or(fragment.first_line_height);
                    let first_gap =
                        ((fragment.first_line_height - first_font_size) * 0.5).max(0.0);
                    let centering =
                        (line.metrics().line_height - inline_box.height) * 0.5;
                    let first_boundary = centering + fragment.block_start_inset;
                    let second_boundary = centering + fragment.block_end_inset;
                    inline_boundaries[line_index].push((first_boundary, first_gap, second_boundary));

                    if !source.layout.is_rtl() {
                        let box_ids = source
                            .layout
                            .inline_boxes()
                            .map(|inline_box| inline_box.id)
                            .collect::<Vec<_>>();
                        for (unit_range, first_line) in [
                            (&fragment.first_unit_range, true),
                            (&fragment.second_unit_range, false),
                        ] {
                            for unit_index in unit_range.clone() {
                                let Some(box_index) = segment.units[unit_index].inline_box_index
                                else {
                                    continue;
                                };
                                let Some(box_id) = box_ids.get(box_index) else {
                                    continue;
                                };
                                let Some(&nested_source) = source_indices.get(box_id) else {
                                    continue;
                                };
                                if !stream.sources[nested_source].active
                                    || !exact_anchor_sources.insert(nested_source)
                                {
                                    continue;
                                }
                                let prefix = inline_note_row_prefix_advance(
                                    segment,
                                    unit_range.start,
                                    unit_index,
                                    first_line,
                                );
                                anchors.push(InterlineAnchor {
                                    source_index: nested_source,
                                    slot: line_index,
                                    position: (inline_box.x
                                        + fragment.inline_start_edge
                                        + prefix)
                                        / scale,
                                });
                            }
                        }
                    }
                }
            }

            if anchors.is_empty() {
                inline_layout.interline = None;
            } else {
                let body_line_heights = body_lines
                    .iter()
                    .map(|line| line.metrics().line_height)
                    .collect::<Vec<_>>();
                let body_line_tops = body_lines
                    .iter()
                    .map(|line| line.metrics().block_min_coord)
                    .collect::<Vec<_>>();
                let body_original_height = height;
                let body_ihs = body_lines
                    .iter()
                    .map(|line| {
                        line.items()
                            .find_map(|item| match item {
                                parley::PositionedLayoutItem::GlyphRun(run) => {
                                    Some(ideograph_height(run.run().font(), run.run().font_size()))
                                }
                                _ => None,
                            })
                            .unwrap_or(body_font_size)
                    })
                    .collect::<Vec<_>>();
                // The blank above a body line starts at its effective top boundary:
                // the first subline of an inline note when it has one, otherwise the
                // character cell's top, which is `ih` inside the line box.
                let mut top_insets = vec![0.0; body_lines.len()];
                let mut bottom_insets = vec![0.0; body_lines.len()];
                for line in 0..body_lines.len() {
                    let (mut top, mut bottom) = (f32::INFINITY, f32::INFINITY);
                    for &(fragment_top, _, fragment_bottom) in &inline_boundaries[line] {
                        top = top.min(fragment_top);
                        bottom = bottom.min(fragment_bottom);
                    }
                    if top.is_finite() {
                        top_insets[line] = top;
                        bottom_insets[line] = bottom;
                    } else {
                        let half = ((body_line_heights[line] - body_ihs[line]) * 0.5).max(0.0);
                        top_insets[line] = half;
                        bottom_insets[line] = half;
                    }
                }
                let first_slot = InterlineSlot::body(anchors[0].slot);
                let mut anchor_by_source = vec![None; stream.sources.len()];
                for anchor in &anchors {
                    anchor_by_source[anchor.source_index] = Some(*anchor);
                }

                let rtl = stream.layout.is_rtl();
                let mut slots = InterlineSlots {
                    bounds: (0..body_lines.len())
                        .map(|slot| interline_slot_geometry(&body_lines, width, slot, rtl))
                        .collect(),
                    segment_ends: body_lines
                        .iter()
                        .enumerate()
                        .filter_map(|(index, line)| {
                            (line.break_reason() == BreakReason::Explicit
                                || index + 1 == body_lines.len())
                            .then_some(index)
                        })
                        .collect(),
                    continuation: interline_slot_geometry(&[], width, 0, rtl),
                    occupied: Default::default(),
                    rtl,
                };
                let justify_body = alignment == Alignment::Justify;
                let marker_count = stream.sources.len();
                let mut slot_of_line = Vec::new();
                let mut anchored_lines = Vec::new();
                let mut no_justify_lines = Vec::new();
                let mut current_slot = first_slot;
                let mut current_line_content_start = None;
                let mut breaker = stream.layout.break_lines();
                breaker.state_mut().set_layout_max_advance(width);
                let (mut range, mut constrained) = slots.forward_range(&mut current_slot);
                slots.set_breaker_range(&mut breaker, range);
                let mut forward_checkpoint = constrained.then(|| breaker.state().clone());

                while let Some(yield_data) = breaker.break_next() {
                    let line_limit = range.1 - range.0;
                    // An unbreakable item can overflow a normal line. When we only have the
                    // remainder of a shared slot, retry it in the next slot instead.
                    if let Some(checkpoint) = forward_checkpoint.as_ref() {
                        let advance = match &yield_data {
                            YieldData::LineBreak(data) => {
                                data.metrics.advance - data.metrics.hanging_advance
                            }
                            YieldData::InlineBoxBreak(marker) => marker.advance,
                            YieldData::MaxHeightExceeded(_) => 0.0,
                        };
                        if advance > line_limit + INTERLINE_FIT_EPSILON {
                            breaker.revert_to(checkpoint.clone());
                            current_line_content_start = None;
                            current_slot = slots.next(current_slot);
                            (range, constrained) = slots.forward_range(&mut current_slot);
                            slots.set_breaker_range(&mut breaker, range);
                            forward_checkpoint = constrained.then(|| breaker.state().clone());
                            continue;
                        }
                    }
                    match yield_data {
                        YieldData::LineBreak(data) => {
                            let extent = breaker
                                .with_last_line(|line| interline_extent(line, rtl))
                                .unwrap();
                            let justified = justify_body
                                && matches!(
                                    data.reason,
                                    BreakReason::Regular | BreakReason::Emergency
                                );
                            let start = if justified {
                                range.0
                            } else {
                                current_line_content_start.unwrap_or(range.0)
                            };
                            let end = if justified {
                                range.1.max(range.0 + extent.width)
                            } else {
                                range.0 + extent.width
                            };
                            slots.occupy(current_slot, (start - extent.before, end + extent.after));
                            slot_of_line.push(current_slot);
                            current_line_content_start = None;
                            current_slot = slots.next(current_slot);
                        }
                        YieldData::InlineBoxBreak(marker) => {
                            let Some(source_index) =
                                interline_marker_index(marker.inline_box_id, marker_count)
                                    .filter(|&index| index < marker_count)
                            else {
                                resolve_interline_marker(
                                    &mut breaker,
                                    &marker,
                                    0.0,
                                    parley::InlineBoxKind::OutOfFlow,
                                );
                                continue;
                            };
                            let source = &stream.sources[source_index];
                            let Some(anchor) =
                                anchor_by_source[source_index].filter(|_| source.active)
                            else {
                                resolve_interline_marker(
                                    &mut breaker,
                                    &marker,
                                    0.0,
                                    parley::InlineBoxKind::CustomInFlow,
                                );
                                continue;
                            };

                            let anchor_slot = InterlineSlot::body(anchor.slot);
                            if source.end_anchored || anchor_slot > current_slot {
                                // Freeze the preceding forward fragment before looking for room
                                // for an end anchor, including free space earlier on this slot.
                                if marker.advance != 0.0 || current_line_content_start.is_some() {
                                    breaker.break_current_line();
                                    let extent = breaker
                                        .with_last_line(|line| interline_extent(line, rtl))
                                        .unwrap();
                                    let start =
                                        current_line_content_start.take().unwrap_or(range.0);
                                    slots.occupy(
                                        current_slot,
                                        (
                                            start - extent.before,
                                            range.0 + extent.width + extent.after,
                                        ),
                                    );
                                    no_justify_lines.push(slot_of_line.len());
                                    slot_of_line.push(current_slot);
                                }
                                current_slot = current_slot.max(anchor_slot);
                                let anchor_position =
                                    anchor.position * scale * if rtl { -1.0 } else { 1.0 };
                                if source.end_anchored {
                                    let note_alignment = self.nodes[source.node_id]
                                        .primary_styles()
                                        .map(|style| {
                                            stylo_to_parley::text_align(style.clone_text_align())
                                        })
                                        .unwrap_or(alignment);
                                    if std::env::var_os("CUOTUO_INTERLINE_DEBUG").is_some() {
                                        let head: String = stream.text[source.text_range.clone()]
                                            .chars()
                                            .take(12)
                                            .collect();
                                        eprintln!(
                                            "placing {head:?} anchor {anchor_slot:?} P={anchor_position:.2}"
                                        );
                                    }
                                    let lines = place_end_anchored_note(
                                        &mut breaker,
                                        &marker,
                                        &slots,
                                        anchor_slot,
                                        anchor_position,
                                        note_alignment,
                                        justify_body,
                                        marker_count,
                                        source.font_size,
                                    );
                                    for line in lines {
                                        current_slot = current_slot.max(line.slot);
                                        slots.occupy(line.slot, line.occupied);
                                        let index = slot_of_line.len();
                                        slot_of_line.push(line.slot);
                                        anchored_lines.push((index, line));
                                    }
                                    (range, constrained) = slots.forward_range(&mut current_slot);
                                    slots.set_breaker_range(&mut breaker, range);
                                    // The forward stream resumes on lines that run
                                    // to the row end, where hanging is allowed.
                                    breaker.set_line_end_hanging(true);
                                    forward_checkpoint =
                                        constrained.then(|| breaker.state().clone());
                                    continue;
                                }
                                (range, constrained) = slots.forward_range(&mut current_slot);
                                slots.set_breaker_range(&mut breaker, range);
                                breaker.set_line_end_hanging(true);
                                forward_checkpoint = constrained.then(|| breaker.state().clone());
                            }

                            let advance = breaker.state().current_line_advance();
                            let mut gap = 0.0;
                            if anchor_slot == current_slot {
                                let target = anchor.position * scale * if rtl { -1.0 } else { 1.0 };
                                let remaining =
                                    (range.1 - range.0 - advance - source.font_size).max(0.0);
                                gap = (target - range.0 - advance).clamp(0.0, remaining);
                            }
                            current_line_content_start.get_or_insert(range.0 + advance + gap);
                            resolve_interline_marker(
                                &mut breaker,
                                &marker,
                                gap,
                                parley::InlineBoxKind::CustomInFlow,
                            );
                            continue;
                        }
                        YieldData::MaxHeightExceeded(_) => {
                            unreachable!("interline slots have no height limit")
                        }
                    }
                    (range, constrained) = slots.forward_range(&mut current_slot);
                    slots.set_breaker_range(&mut breaker, range);
                    forward_checkpoint = constrained.then(|| breaker.state().clone());
                }
                breaker.finish();
                for line_index in no_justify_lines {
                    stream.layout.suppress_line_justification(line_index);
                }
                for (index, line) in anchored_lines {
                    let (mut min, mut max) = line.range;
                    if rtl {
                        (min, max) = (-max, -min);
                    }
                    stream
                        .layout
                        .set_line_inline_geometry(index, min, max, line.advance);
                    if line.justify {
                        stream.layout.set_line_justify(index, true);
                    } else {
                        stream.layout.suppress_line_justification(index);
                    }
                }

                debug_assert_eq!(slot_of_line.len(), stream.layout.len());
                for (line_index, line) in stream.layout.lines().enumerate() {
                    for item in line.items() {
                        let parley::PositionedLayoutItem::InlineBox(inline_box) = item else {
                            continue;
                        };
                        if inline_box.kind != parley::InlineBoxKind::Anchor
                            || !is_margin_note_node(&self.nodes, inline_box.id)
                        {
                            continue;
                        }
                        let node_id = NodeId::from_u64(inline_box.id);
                        if margin_anchor_seen.insert(node_id) {
                            margin_anchors.push(crate::node::MarginNoteAnchor {
                                node_id,
                                line_index: slot_of_line[line_index].body_line,
                                order: margin_anchor_order,
                            });
                            margin_anchor_order += 1;
                        }
                    }
                }

                let note_alignment = if alignment == parley::layout::Alignment::Justify {
                    parley::layout::Alignment::Justify
                } else {
                    parley::layout::Alignment::Start
                };
                stream.layout.align(
                    note_alignment,
                    AlignmentOptions {
                        align_when_overflowing: false,
                        last_line_alignment: None,
                    },
                );

                let vertical = self.layout_wm_of(node_id).is_vertical();
                let has_content = |line: &parley::Line<'_, TextBrush>| {
                    let metrics = line.metrics();
                    metrics.line_height > 0.0
                        || metrics.content_block_min_coord < metrics.content_block_max_coord
                };
                let mut continuation_counts = vec![0; body_lines.len()];
                for (line, slot) in stream.layout.lines().zip(&slot_of_line) {
                    if slot.continuation > 0 && has_content(&line) {
                        let count = &mut continuation_counts[slot.body_line];
                        *count = (*count).max(slot.continuation);
                    }
                }
                let mut body_slots = Vec::with_capacity(body_lines.len());
                let mut slot_tops = Vec::new();
                let mut inserted = 0;
                for (line, count) in continuation_counts.into_iter().enumerate() {
                    body_slots.push(slot_tops.len());
                    slot_tops.push((
                        body_line_tops[line] + inserted as f32 * body_strut_line_height,
                        Some(line),
                    ));
                    let next_body_top = body_line_tops
                        .get(line + 1)
                        .copied()
                        .unwrap_or(body_original_height);
                    for _ in 0..count {
                        slot_tops.push((
                            next_body_top + inserted as f32 * body_strut_line_height,
                            None,
                        ));
                        inserted += 1;
                    }
                }

                let mut line_by_slot: Vec<Vec<usize>> = vec![Vec::new(); slot_tops.len()];
                let mut line_slots = vec![0usize; stream.layout.len()];
                let mut line_heights = vec![0.0; stream.layout.len()];
                let mut line_ihs = vec![0.0; stream.layout.len()];
                let mut line_font_sizes = vec![0.0; stream.layout.len()];
                let mut line_extents = vec![(0.0, 0.0); stream.layout.len()];
                let mut line_advances = vec![0.0; stream.layout.len()];
                let mut line_half_leadings = vec![0.0; stream.layout.len()];
                let mut line_parts = vec![Vec::new(); stream.layout.len()];
                for (line_index, line) in stream.layout.lines().enumerate() {
                    let slot = slot_of_line[line_index];
                    let index = body_slots[slot.body_line] + slot.continuation;
                    line_slots[line_index] = index;
                    let metrics = line.metrics();
                    if has_content(&line) {
                        line_by_slot[index].push(line_index);
                    }
                    let baseline = if vertical {
                        (metrics.block_min_coord + metrics.block_max_coord) * 0.5
                    } else {
                        metrics.baseline
                    };
                    let before_baseline = baseline - metrics.block_min_coord;
                    line_extents[line_index] =
                        (before_baseline, metrics.line_height - before_baseline);
                    line_heights[line_index] = metrics.line_height;
                    line_ihs[line_index] = line
                        .items()
                        .find_map(|item| match item {
                            parley::PositionedLayoutItem::GlyphRun(run) => {
                                Some(ideograph_height(run.run().font(), run.run().font_size()))
                            }
                            _ => None,
                        })
                        .unwrap_or(metrics.line_height);
                    line_font_sizes[line_index] = line
                        .items()
                        .filter_map(|item| match item {
                            parley::PositionedLayoutItem::GlyphRun(run) => {
                                Some(run.run().font_size())
                            }
                            _ => None,
                        })
                        .fold(0.0, f32::max);
                    line_advances[line_index] = metrics.advance;
                    let parts = interline_line_parts(&stream, line, scale);
                    if let Some(part) = parts.first() {
                        let source = &stream.sources[part.source_index];
                        line_half_leadings[line_index] =
                            ((line.metrics().line_height - source.font_size) * 0.5).max(0.0);
                    }
                    line_parts[line_index] = parts;
                }
                let mut body_offsets = vec![0.0; body_lines.len()];
                let mut note_deltas = vec![0.0; stream.layout.len()];
                let mut note_tops = vec![0.0; stream.layout.len()];
                let mut cumulative = 0.0;
                for ((top, body_line), note_lines) in slot_tops.into_iter().zip(&line_by_slot) {
                    let (note_over, note_under) =
                        note_lines
                            .iter()
                            .fold((0.0f32, 0.0f32), |(over, under), &line| {
                                (
                                    over.max(line_extents[line].0),
                                    under.max(line_extents[line].1),
                                )
                            });
                    let note_height = note_over + note_under;
                    // Keep one tenth of the note's own em between the note's
                    // ideographic cell and the body line it annotates.
                    let note_clearance = note_lines
                        .iter()
                        .map(|&line| line_font_sizes[line])
                        .fold(0.0, f32::max)
                        * 0.1;
                    let note_gap = note_lines
                        .iter()
                        .map(|&line| line_half_leadings[line] + note_under - line_extents[line].1)
                        .min_by(f32::total_cmp)
                        .unwrap_or(0.0);
                    let body_gap_for_line = body_line.map_or(body_gap, |line| {
                        ((body_line_heights[line] - body_font_size) * 0.5).max(0.0)
                    });
                    let adjustment = if note_lines.is_empty() {
                        0.0
                    } else if let Some(line) = body_line
                        && !inline_boundaries[line].is_empty()
                    {
                        inline_boundaries[line]
                            .iter()
                            .map(|(boundary, inline_gap, _)| {
                                boundary + note_gap.min(*inline_gap)
                            })
                            .fold(f32::INFINITY, f32::min)
                    } else {
                        note_gap.min(body_gap_for_line)
                    };
                    let simple_previous = body_line.is_some_and(|line| {
                        line == 0 || body_slots[line] == body_slots[line - 1] + 1
                    });
                    let extra = if let Some(line) = body_line {
                        if simple_previous {
                            let prev_bottom =
                                if line == 0 { 0.0 } else { bottom_insets[line - 1] };
                            (note_height + note_clearance
                                - (prev_bottom + top_insets[line]))
                                .max(0.0)
                        } else {
                            note_height + note_clearance - adjustment
                        }
                    } else {
                        note_height - adjustment
                    };
                    if let Some(line) = body_line {
                        body_offsets[line] = top - body_line_tops[line] + cumulative + extra;
                    }
                    if !note_lines.is_empty() {
                        // A note hugs its own body line: its box bottom sits on the
                        // line's effective top boundary, spare blank stays above.
                        let baseline = if let Some(line) = body_line.filter(|_| simple_previous) {
                            // The note's ideographic cell sits centred in its line
                            // box; hugging means the cell's bottom edge reaches the
                            // line's boundary, so the box moves down by half the
                            // difference. Otherwise the ink would look closer to
                            // the line above.
                            let note_ih = note_lines
                                .iter()
                                .map(|&line| line_ihs[line])
                                .fold(0.0, f32::max);
                            top + cumulative
                                + extra
                                + top_insets[line]
                                + (note_height - note_ih) * 0.5
                                - note_under
                                - note_clearance
                        } else {
                            top + cumulative + note_over
                        };
                        for &line_index in note_lines {
                            let original_note_top = stream
                                .layout
                                .get(line_index)
                                .unwrap()
                                .metrics()
                                .block_min_coord;
                            let top = baseline - line_extents[line_index].0;
                            note_deltas[line_index] = top - original_note_top;
                            note_tops[line_index] = top;
                        }
                    }
                    cumulative += extra;
                }

                let new_height =
                    body_original_height + inserted as f32 * body_strut_line_height + cumulative;
                inline_layout.layout.shift_line_block_offsets(&body_offsets);
                inline_layout.layout.set_block_size(new_height);
                stream.layout.shift_line_block_offsets(&note_deltas);
                inline_layout.line_block_offsets =
                    body_offsets.iter().map(|offset| offset / scale).collect();
                for anchor in &mut anchors {
                    anchor.slot = body_slots[anchor.slot];
                }
                inline_layout.interline_anchors = anchors;
                inline_layout.interline_body_slots = body_slots;
                inline_layout.interline_lines = (0..stream.layout.len())
                    .map(|line_index| InterlineLine {
                        slot_index: line_slots[line_index],
                        block_offset: note_tops[line_index] / scale,
                        height: line_heights[line_index] / scale,
                        advance: line_advances[line_index] / scale,
                        half_leading: line_half_leadings[line_index] / scale,
                        parts: std::mem::take(&mut line_parts[line_index]),
                    })
                    .collect();
                let wm = self.layout_wm_of(node_id);
                stream.ruby_placements = resolve_ruby_placements(
                    &stream.layout,
                    &stream.ruby_pairs,
                    wm.is_vertical().then_some(!wm.is_vertical_lr()),
                );
                inline_layout.interline = Some(stream);
                height = new_height;
            }
        }

        inline_layout.margin_anchors = margin_anchors;
        inline_layout.margin_note_groups.clear();

        // Note: `width` and `height` are content-box measurements of the inline content.
        // `known_dimensions` must not be substituted in here: those are border-box sizes, and
        // using them for the scrollable overflow rect (which adds padding below) would
        // double-count padding, incorrectly making the container's content overflow it.
        let measured_size = taffy::Size {
            width: width / scale,
            height: height / scale,
        };

        // Unbreakable content (e.g. `white-space: pre` text) may overflow the max advance the
        // lines were broken at. `width` is the advance the lines were broken at, so the actual
        // extent of the line boxes must be taken from the laid-out lines for `content_size`.
        let content_width = f32_max(width, inline_layout.layout.width()) / scale;

        let clamped_size = inputs
            .known_dimensions
            .or(node_size)
            .unwrap_or(measured_size + content_box_inset.sum_axes())
            .maybe_clamp(node_min_size, node_max_size);
        let mut final_size = Size {
            width: clamped_size.width,
            height: f32_max(
                clamped_size.height,
                aspect_ratio
                    .map(|ratio| clamped_size.width / ratio)
                    .unwrap_or(0.0),
            ),
        }
        .maybe_max(container_pb.sum_axes().map(Some));

        let container_direction = self.nodes[node_id].layout_style().direction();

        // `align-content` aligns the line boxes (as a single unit) within the content box in
        // the block axis. Floats are positioned relative to the formatting context and are not
        // moved. The offset is stored on the text layout for painting and hit-testing.
        let align_content = BlockContainerStyle::align_content(&self.nodes[node_id].layout_style());
        let block_offset = if align_content.keyword() == taffy::AlignContentKeyword::Normal {
            0.0
        } else {
            let free_space =
                final_size.height - content_box_inset.vertical_axis_sum() - measured_size.height;
            taffy::compute_block_align_content_offset(align_content, free_space)
        };
        inline_layout.block_offset = block_offset;
        let line_box_top = container_pb.top + block_offset;

        // Fragmentation: this inline root holds the lines that fit its fragmentainer, and the
        // token names the first line the next fragmentainer continues at. A line box is atomic;
        // the cut never falls inside one, so a line belongs to exactly one fragment.
        let base_final_size = final_size;
        let mut break_token = atomic_break_token;
        if inputs.run_mode == RunMode::PerformLayout
            && inputs.known_dimensions.height.is_none()
            && let Some(fragmentainer) = inputs.fragmentainer
            && let Some(token) = self.fragment_inline_lines(
                node_id,
                &inline_layout,
                &mut final_size,
                fragmentainer,
                inputs.break_token,
                content_box_inset,
                page_name,
            )
        {
            break_token = Some(token);
        }
        if let Some(stream) = inline_layout.interline.as_ref() {
            let container_size = final_size - content_box_inset.sum_axes();
            self.place_inline_boxes_in_layout(
                &stream.layout,
                parent_size,
                container_size,
                container_pb,
                line_box_top,
                container_direction,
                scale,
                parent_vertical,
            );
        }

        // Store sizes and positions of inline boxes
        let mut ibox_order: u32 = 0;
        let mut span_cb_flags = StyleFlags::empty();
        for line in inline_layout.layout.lines() {
            for item in line.items() {
                let parley::layout::PositionedLayoutItem::InlineBox(ibox) = item else {
                    continue;
                };
                if ibox.kind == parley::InlineBoxKind::CustomInFlowCentered {
                    if inputs.run_mode == RunMode::PerformLayout {
                        let Some(Some(fragment)) =
                            inline_layout.inline_note_fragments.get(ibox.index)
                        else {
                            continue;
                        };
                        let Some(source) = inline_layout.inline_notes.get(fragment.source_index)
                        else {
                            continue;
                        };
                        let Some(segment) = source.segments.get(fragment.segment_index) else {
                            continue;
                        };
                        let justification_amount = line.justification_amount_per_opportunity();
                        let (first_row_fill, second_row_fill) =
                            fragment.justification_fill_amounts(justification_amount);
                        let rows = [
                            (
                                &fragment.first_unit_range,
                                fragment.first_advance,
                                fragment.first_justification_opportunities,
                                first_row_fill,
                                0.0,
                                fragment.first_line,
                                fragment.first_hanging_start,
                                fragment.first_hanging_end,
                                fragment.first_hanging_advance,
                            ),
                            (
                                &fragment.second_unit_range,
                                fragment.second_advance,
                                fragment.second_justification_opportunities,
                                second_row_fill,
                                fragment.first_line_height,
                                false,
                                false,
                                fragment.second_hanging_end,
                                fragment.second_hanging_advance,
                            ),
                        ];
                        for (
                            unit_range,
                            row_advance,
                            row_justification_opportunities,
                            row_fill,
                            row_block_offset,
                            first_line,
                            hanging_start,
                            hanging_end,
                            hanging_advance,
                        ) in rows
                        {
                            if !segment.units[unit_range.clone()]
                                .iter()
                                .any(|unit| unit.atomic_node_id.is_some())
                            {
                                continue;
                            }
                            for (
                                atomic_node_id,
                                inline_position,
                                block_position,
                                margin_box_inline_size,
                                margin_box_block_size,
                            ) in
                                inline_note_atomic_positions(
                                    source,
                                    segment,
                                    &ibox,
                                    fragment,
                                    unit_range,
                                    row_advance,
                                    row_justification_opportunities,
                                    row_fill,
                                    justification_amount,
                                    row_block_offset,
                                    first_line,
                                    hanging_start,
                                    hanging_end,
                                    hanging_advance,
                                )
                            {
                                let child = NodeId::from_u64(atomic_node_id);
                                let (margin, inset_offset) = {
                                    let style = self.child_layout_style(&self.nodes[child]);
                                    let margin = style
                                        .margin()
                                        .resolve_or_zero(inputs.parent_size, resolve_calc_value);
                                    let inset_offset = if style.position() == taffy::Position::Relative
                                    {
                                        let inset_style = style.inset();
                                        let content_width = final_size.width
                                            - content_box_inset.horizontal_axis_sum();
                                        let content_height = final_size.height
                                            - content_box_inset.vertical_axis_sum();
                                        let inset = taffy::Rect {
                                            left: inset_style
                                                .left
                                                .maybe_resolve(content_width, resolve_calc_value),
                                            right: inset_style
                                                .right
                                                .maybe_resolve(content_width, resolve_calc_value),
                                            top: inset_style
                                                .top
                                                .maybe_resolve(content_height, resolve_calc_value),
                                            bottom: inset_style
                                                .bottom
                                                .maybe_resolve(content_height, resolve_calc_value),
                                        };
                                        let direction = style.direction();
                                        Point {
                                            x: if direction == Direction::Rtl {
                                                inset.right
                                                    .map(|value| -value)
                                                    .or(inset.left)
                                                    .unwrap_or(0.0)
                                            } else {
                                                inset.left
                                                    .or(inset.right.map(|value| -value))
                                                    .unwrap_or(0.0)
                                            },
                                            y: inset
                                                .top
                                                .or(inset.bottom.map(|value| -value))
                                                .unwrap_or(0.0),
                                        }
                                    } else {
                                        Point::ZERO
                                    };
                                    (margin, inset_offset)
                                };
                                let child_layout = self.nodes[child].unrounded_layout_mut();
                                child_layout.size = Size {
                                    width: (margin_box_inline_size / scale
                                        - margin.left
                                        - margin.right)
                                        .max(0.0),
                                    height: (margin_box_block_size / scale
                                        - margin.top
                                        - margin.bottom)
                                        .max(0.0),
                                };
                                child_layout.location = Point {
                                    x: inline_position / scale
                                        + margin.left
                                        + container_pb.left
                                        + inset_offset.x,
                                    y: block_position / scale
                                        + margin.top
                                        + line_box_top
                                        + inset_offset.y,
                                };
                            }
                        }
                    }
                    continue;
                }
                if matches!(
                    ibox.kind,
                    parley::InlineBoxKind::HangBoundary
                        | parley::InlineBoxKind::InlineEdge
                        | parley::InlineBoxKind::Anchor
                ) {
                    continue;
                }
                    let order = ibox_order;
                    ibox_order += 1;
                    if inputs.run_mode == RunMode::PerformLayout {
                        span_cb_flags |=
                            self.inline_span_cb_flags(node_id, NodeId::from_u64(ibox.id));
                    }
                    let node = &self.nodes[NodeId::from_u64(ibox.id)];
                    let style = self.child_layout_style(node);
                    let padding = style
                        .padding()
                        .resolve_or_zero(child_inputs.parent_size, resolve_calc_value);
                    let border = style
                        .border()
                        .resolve_or_zero(child_inputs.parent_size, resolve_calc_value);
                    let margin = style
                        .margin()
                        .resolve_or_zero(child_inputs.parent_size, resolve_calc_value);

                    #[cfg(feature = "floats")]
                    let is_floated = style.float() != Float::None;
                    #[cfg(not(feature = "floats"))]
                    let is_floated = false;

                    let position = style.position();
                    let is_absolute = position.is_out_of_flow();
                    let item_direction = style.direction();
                    // Inline formatting contexts have no `justify-items`/`align-items` for an
                    // `auto` self-alignment to defer to, so it behaves as `normal`.
                    let justify_self =
                        OofItemStyle::justify_self(&style).unwrap_or(taffy::AlignItems::NORMAL);
                    let align_self =
                        OofItemStyle::align_self(&style).unwrap_or(taffy::AlignItems::NORMAL);

                    // The static position of an absolutely positioned box depends on the
                    // display its hypothetical box would have had (the display specified
                    // before position:absolute blockified it): inline-level boxes sit at
                    // their position within the line, while block-level boxes start at the
                    // content-box left edge of their containing block.
                    let is_inline_level =
                        style.style.get_box().original_display.outside() == DisplayOutside::Inline;

                    // Resolve relative inset offsets against the containing block
                    // (the content box of the inline container).
                    let container_content_size = final_size - content_box_inset.sum_axes();
                    let inset_style = style.inset();
                    let inset = taffy::Rect {
                        left: inset_style
                            .left
                            .maybe_resolve(container_content_size.width, resolve_calc_value),
                        right: inset_style
                            .right
                            .maybe_resolve(container_content_size.width, resolve_calc_value),
                        top: inset_style
                            .top
                            .maybe_resolve(container_content_size.height, resolve_calc_value),
                        bottom: inset_style
                            .bottom
                            .maybe_resolve(container_content_size.height, resolve_calc_value),
                    };
                    let box_inputs = self.inline_box_inputs_for_child(
                        NodeId::from_u64(ibox.id),
                        scale,
                        style.size().width,
                        margin,
                        padding,
                        border,
                        child_inputs,
                    );
                    drop(style);

                    if is_absolute {
                        // The static-position rectangle
                        // (https://www.w3.org/TR/css-position-3/#staticpos-rect):
                        // - An inline-level box's rectangle is zero-width at its position
                        //   within the line (`ibox.y` is the baseline as out-of-flow boxes are
                        //   zero-sized) and spans the line box in the block axis.
                        // - A block-level box's rectangle spans the containing block's content
                        //   box in the inline axis and is zero-height below the line box.
                        let line_metrics = line.metrics();
                        let line_top = (line_metrics.block_min_coord / scale) + line_box_top;
                        let line_bottom = (line_metrics.block_max_coord / scale) + line_box_top;
                        let (inline_area, block_area) = if is_inline_level {
                            let x = (ibox.x / scale) + container_pb.left;
                            (
                                taffy::Line { start: x, end: x },
                                taffy::Line {
                                    start: line_top,
                                    end: line_bottom,
                                },
                            )
                        } else {
                            (
                                taffy::Line {
                                    start: container_pb.left,
                                    end: final_size.width - container_pb.right,
                                },
                                taffy::Line {
                                    start: line_bottom,
                                    end: line_bottom,
                                },
                            )
                        };

                        oof_candidates.push(OofCandidate {
                            node: taffy::NodeId::from(ibox.id),
                            order,
                            position,
                            static_position: taffy::Point {
                                x: AxisStaticPosition::from_alignment(
                                    justify_self.resolve_self_relative(
                                        item_direction,
                                        container_direction,
                                        true,
                                    ),
                                    inline_area,
                                    container_direction.is_rtl(),
                                ),
                                y: AxisStaticPosition::from_alignment(
                                    align_self.resolve_self_relative(
                                        item_direction,
                                        container_direction,
                                        false,
                                    ),
                                    block_area,
                                    false,
                                ),
                            },
                        });
                    } else if is_floated {
                        let layout = self.nodes[NodeId::from_u64(ibox.id)].unrounded_layout_mut();
                        layout.padding = padding; //.map(|p| p / scale);
                        layout.border = border; //.map(|p| p / scale);
                        layout.margin = margin;
                    } else {
                        // Re-measure the box to get its border-box size (this hits the layout
                        // cache). The size cannot be recovered from `ibox` dimensions as the
                        // space reserved in the line is clamped to be non-negative.
                        let mut output =
                            self.compute_child_layout(taffy::NodeId::from(ibox.id), box_inputs);
                        let size = output.size;
                        #[cfg(feature = "writing-mode")]
                        let vertical = self.layout_wm_of(node_id).is_vertical();
                        let node = &mut self.nodes[NodeId::from_u64(ibox.id)];

                        let is_relative = position == taffy::Position::Relative;
                        let inset_offset = if is_relative {
                            taffy::Point {
                                x: if container_direction == Direction::Rtl {
                                    inset.right.map(|x| -x).or(inset.left).unwrap_or(0.0)
                                } else {
                                    inset.left.or(inset.right.map(|x| -x)).unwrap_or(0.0)
                                },
                                y: inset.top.or(inset.bottom.map(|x| -x)).unwrap_or(0.0),
                            }
                        } else {
                            taffy::Point::ZERO
                        };

                        let layout = node.unrounded_layout_mut();
                        layout.size = size;
                        layout.scrollable_overflow_rect = output.scrollable_overflow_rect;
                        layout.location.x =
                            (ibox.x / scale) + margin.left + container_pb.left + inset_offset.x;
                        // Parley positions the margin box; offset to the border box even
                        // when a negative top margin makes it extend above the margin box.
                        #[cfg(feature = "writing-mode")]
                        let margin_box_block_offset =
                            // A vertical line's block axis is its column axis. Atomic
                            // inline baselines are horizontal metrics, so center the
                            // margin box in that line instead of using the baseline as
                            // a block-axis offset.
                            if vertical
                                && ibox.kind == parley::InlineBoxKind::InFlow
                                && ibox.baseline.is_some()
                            {
                                let line_start = line.metrics().block_min_coord / scale;
                                let line_box_height = (line.metrics().block_max_coord
                                    - line.metrics().block_min_coord)
                                    / scale;
                                let margin_box_height =
                                    margin.top + layout.size.height + margin.bottom;
                                line_start + (line_box_height - margin_box_height) * 0.5
                            } else {
                                ibox.y / scale
                            };
                        #[cfg(not(feature = "writing-mode"))]
                        let margin_box_block_offset = ibox.y / scale;
                        layout.location.y =
                            margin_box_block_offset + margin.top + line_box_top + inset_offset.y;
                        layout.padding = padding; //.map(|p| p / scale);
                        layout.border = border; //.map(|p| p / scale);
                        layout.margin = margin;

                        // Translate anchors from item-relative to container-relative
                        // coordinates and collect candidates bubbled from the box's subtree
                        if !output.oof_candidates.is_empty() {
                            let location = layout.location;
                            output.oof_candidates.translate(location);
                            oof_candidates.append(&mut output.oof_candidates);
                        }
                    }
            }
        }

        // println!("INLINE LAYOUT FOR {:?}. max_advance: {:?}", node_id, max_advance);
        // dbg!(&inline_layout.text);
        // println!("Computed: w: {} h: {}", inline_layout.layout.width(), inline_layout.layout.height());
        // println!("known_dimensions: w: {:?} h: {:?}", inputs.known_dimensions.width, inputs.known_dimensions.height);
        // println!("\n");

        let line_baseline =
            |line: parley::Line<'_, _>| (line.metrics().baseline / scale) + line_box_top;
        let exports_baseline = has_inline_content && !suppresses_baseline;
        let first_baseline = exports_baseline
            .then(|| inline_layout.layout.lines().next().map(line_baseline))
            .flatten();
        let last_line_index = trailing_empty_line.unwrap_or(line_count).checked_sub(1);
        let last_baseline = exports_baseline
            .then(|| last_line_index.and_then(|i| inline_layout.layout.get(i)))
            .flatten()
            .map(line_baseline);

        if inputs.run_mode == RunMode::PerformLayout {
            inline_layout.span_cb_flags = span_cb_flags;

            // Record the physical geometry needed to paint a vertical inline root.
            // Parley works in the axes of the container's own writing mode, so the
            // painter needs the physical block extent to map (and, for
            // `vertical-rl`, mirror) line box positions onto physical x.
            #[cfg(feature = "writing-mode")]
            {
                let wm = self.layout_wm_of(node_id);
                inline_layout.vertical_text = if wm.is_vertical() {
                    Some(VerticalTextPaint {
                        // In a vertical writing mode, Taffy's block axis — which
                        // `final_size.height` measures — is physical x.
                        block_extent: final_size.height - content_box_inset.vertical_axis_sum(),
                        block_axis_starts_at_right: !wm.is_vertical_lr(),
                        // Taffy's inline axis — which `final_size.width` measures
                        // — is physical y.
                        inline_extent: final_size.width - content_box_inset.horizontal_axis_sum(),
                        // Mirror only when Parley's idea of the line's start edge (the top,
                        // or the bottom for a right-to-left paragraph) differs from the
                        // writing mode's inline start.
                        inline_axis_needs_mirror: wm.is_inline_tb() != wm.is_bidi_ltr(),
                        // `TEXT_SIDEWAYS` comes from `text-orientation: sideways`;
                        // `VERTICAL_SIDEWAYS` from `writing-mode: sideways-*`, which
                        // rotates everything too. `UPRIGHT` only exists for
                        // `text-orientation: upright`, so its absence means `mixed`.
                        text_orientation: text_orientation(wm.is_sideways(), wm.is_upright()),
                    })
                } else {
                    None
                };
            }
        }
        inline_layout.ruby_placements = resolve_ruby_placements(
            &inline_layout.layout,
            &inline_layout.ruby_pairs,
            inline_layout
                .vertical_text
                .map(|vertical| vertical.block_axis_starts_at_right),
        );

        let has_page_content = inline_layout.layout.len() > 0;
        let output_page_name = if has_page_content { page_name } else { None };

        let scrollable_overflow_rect = {
            let content_extent = taffy::Size {
                width: content_width,
                height: measured_size.height,
            } + padding.sum_axes();
            taffy::Rect {
                left: 0.0,
                right: content_extent.width,
                top: 0.0,
                bottom: content_extent.height + block_offset.max(0.0),
            }
        };
        let oof_position_inset = taffy::Rect {
            left: border.left,
            right: border.right + scrollbar_gutter.x,
            top: border.top,
            bottom: border.bottom + scrollbar_gutter.y,
        };

        let first_fragment = match inputs.break_token {
            Some(token)
                if token.kind == BreakTokenKind::Inline
                    && token.node == crate::taffy_node_id(node_id) =>
            {
                token.line_index == 0
            }
            None => true,
            _ => false,
        };
        let plain_inline_boxes = inline_layout
            .layout
            .inline_boxes()
            .all(|inline_box| {
                matches!(
                    inline_box.kind,
                    parley::InlineBoxKind::InFlow
                        | parley::InlineBoxKind::CustomInFlow
                        | parley::InlineBoxKind::CustomInFlowCentered
                        | parley::InlineBoxKind::OutOfFlow
                        | parley::InlineBoxKind::HangBoundary
                        | parley::InlineBoxKind::InlineEdge
                        | parley::InlineBoxKind::Anchor
                )
            });
        let can_cache = inputs.run_mode == RunMode::PerformLayout
            && inputs.fragmentainer.is_some()
            && inputs.known_dimensions.height.is_none()
            && first_fragment
            && !context_has_floats
            && atomic_break_token.is_none()
            && oof_candidates.is_empty()
            && plain_inline_boxes;
        if can_cache {
            self.inline_fragment_cache.borrow_mut().insert(
                node_id,
                InlineFragmentCache {
                    inputs: canonical_inline_inputs(inputs),
                    scale_bits: scale.to_bits(),
                    base_final_size,
                    content_box_inset,
                    first_baseline,
                    last_baseline,
                    scrollable_overflow_rect,
                    oof_position_inset,
                    has_styles_preventing_being_collapsed_through,
                    measured_height: measured_size.height,
                },
            );
        }

        // Put layout back
        self.nodes[node_id]
            .data
            .downcast_element_mut()
            .unwrap()
            .inline_layout_data = Some(inline_layout);

        LayoutOutput {
            size: final_size,
            scrollable_overflow_rect,
            baselines: taffy::Baselines {
                first: first_baseline,
                last: last_baseline,
            },
            top_margin: CollapsibleMarginSet::ZERO,
            bottom_margin: CollapsibleMarginSet::ZERO,
            margins_can_collapse_through: !has_styles_preventing_being_collapsed_through
                && final_size.height == 0.0
                && measured_size.height == 0.0,
            oof_candidates,
            oof_positioning_area: Some(OofPositioningArea {
                size: final_size - oof_position_inset.sum_axes(),
                offset: Point {
                    x: oof_position_inset.left,
                    y: oof_position_inset.top,
                },
            }),
            break_token,
            consumed_block_size: if inputs.fragmentainer.is_some() { final_size.height } else { 0.0 },
            page_name: output_page_name,
            has_page_content,
        }
    }
}

#[inline(always)]
fn f32_max(a: f32, b: f32) -> f32 {
    a.max(b)
}
