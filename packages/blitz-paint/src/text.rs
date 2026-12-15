use anyrender::PaintScene;
use anyrender::filters::{Filter, FilterEffect};
use blitz_dom::{
    BaseDocument, NodeId,
    node::{
        InlineNoteFragment, InlineNoteSource, MarginNoteGroup, MarginNotePageFragment,
        RubyPlacement, TextBrush, TextLayout, TextOrientation, VerticalTextPaint,
    },
    util::ToColorColor,
};
use icu_properties::{CodePointMapData, props::VerticalOrientation};
use kurbo::{Affine, BezPath, Cap, Circle, Point, Rect, Stroke, Vec2};
use parley::{
    Affinity, Cluster, Cursor, Layout, Line, LineMetrics, PositionedLayoutItem, Selection,
};
use peniko::{Fill, Mix};
use std::collections::HashMap;
use style::properties::generated::longhands::text_decoration_style::computed_value::T as TextDecorationStyle;
use style::values::computed::Display;
use style::values::specified::box_::{DisplayInside, DisplayOutside};
use style::values::computed::{
    Length, LengthPercentage, TextDecorationLength, TextDecorationLine, TextUnderlinePosition,
};
use style::values::generics::text::{GenericTextDecorationInset, GenericTextDecorationLength};

use crate::color::{Color, ToColorColor as _};
use crate::FONT_EMBOLDEN_ENABLED;
use crate::selection::{SelectionEdge, SelectionPaint, SelectionRange};

/// Draw the backgrounds of inline elements (e.g. `<span style="background: ...">`).
///
/// Each glyph run carries the node id of the innermost inline element it belongs to
/// (via its brush). We look up that node's `background-color` and, if non-transparent,
/// fill a rectangle covering the run's advance and its font's ascent/descent so that the
/// background sits behind the text.
///
/// The inline root's own background is painted separately (as a normal block box), so
/// runs belonging to the root are skipped to avoid drawing it twice.
pub(crate) fn draw_inline_backgrounds<'a>(
    scene: &mut impl PaintScene,
    lines: impl Iterator<Item = Line<'a, TextBrush>>,
    doc: &BaseDocument,
    transform: Affine,
    inline_root_id: NodeId,
    vertical: Option<&VerticalTextPaint>,
) {
    // The rectangles are built in Parley's axes, like the glyphs, so a vertical inline root
    // has to map them onto physical space the same way. Without that the box of an inline
    // `background` lands next to the column instead of under its own text - on the sample
    // book page a highlighted character (`<span class="kong">`) had no background under it.
    #[cfg(feature = "writing-mode")]
    let transform = match vertical {
        Some(vertical) => transform * vertical_transform(vertical),
        None => transform,
    };
    #[cfg(not(feature = "writing-mode"))]
    let _ = vertical;

    for line in lines {
        for item in line.items() {
            let PositionedLayoutItem::GlyphRun(glyph_run) = item else {
                continue;
            };

            let node_id = glyph_run.style().brush.id;
            if node_id == inline_root_id {
                continue;
            }

            let Some(styles) = doc.get_node(node_id).and_then(|node| node.primary_styles()) else {
                continue;
            };

            let current_color = styles.clone_color();
            let bg_color = styles
                .get_background()
                .background_color
                .resolve_to_absolute(&current_color)
                .as_srgb_color();
            if bg_color == Color::TRANSPARENT {
                continue;
            }

            let metrics = glyph_run.run().font_metrics();
            let (hang_before, hang_after) = glyph_run.hanging_punctuation_advance();
            let x = f64::from(glyph_run.offset() - hang_before);
            let w = f64::from(glyph_run.advance() + hang_before + hang_after);
            let baseline = glyph_run.baseline() as f64;
            // Upright text is set in a square cell centred on the line's central baseline, so
            // the font's horizontal ascent and descent say nothing about the block axis: the
            // box spans the line box instead, as it does in Chrome.
            let (y0, y1) = if vertical.is_some() {
                (
                    f64::from(line.metrics().block_min_coord),
                    f64::from(line.metrics().block_max_coord),
                )
            } else {
                (
                    baseline - f64::from(metrics.ascent),
                    baseline + f64::from(metrics.descent),
                )
            };
            let rect = Rect::new(x, y0, x + w, y1);

            scene.fill(Fill::NonZero, transform, bg_color, None, &rect);
        }
    }
}

/// Per-font-face cache of the OS/2 `usWinAscent / unitsPerEm` ratio, keyed by the font
/// blob's unique id and face index. `None` is cached for fonts without a usable OS/2 or
/// head table so they aren't re-parsed either.
type WinAscentCache = HashMap<(u64, u32), Option<f32>>;

/// The font's OS/2 `usWinAscent`, in the same (device) pixels as `font_size`.
///
/// This is the ascent browsers use as the top of the "em box" when positioning overlines. It
/// is typically taller than the hhea ascent Parley exposes via [`parley::layout::run::RunMetrics`].
/// Returns `None` when the font has no OS/2 table.
fn win_ascent(cache: &mut WinAscentCache, font: &parley::FontData, font_size: f32) -> Option<f32> {
    let ratio = *cache
        .entry((font.data.id(), font.index))
        .or_insert_with(|| win_ascent_ratio(font));
    Some(ratio? * font_size)
}

/// The unitless `usWinAscent / unitsPerEm` ratio for a font face, or `None` when the font
/// has no usable head/OS/2 table.
fn win_ascent_ratio(font: &parley::FontData) -> Option<f32> {
    use skrifa::raw::{FontRef, TableProvider as _};
    let font_ref = FontRef::from_index(font.data.as_ref(), font.index).ok()?;
    let units_per_em = font_ref.head().ok()?.units_per_em();
    let win_ascent = font_ref.os2().ok()?.us_win_ascent();
    Some(win_ascent as f32 / units_per_em as f32)
}

#[cfg(feature = "writing-mode")]
fn aat_central_baseline_offset(font: &parley::FontData, font_size: f32) -> Option<f32> {
    use skrifa::raw::{FontRef, TableProvider as _};
    use skrifa::Tag;

    let font_ref = FontRef::from_index(font.data.as_ref(), font.index).ok()?;
    let units_per_em = f32::from(font_ref.head().ok()?.units_per_em());
    if units_per_em == 0.0 {
        return None;
    }
    let table = font_ref.data_for_tag(Tag::new(b"bsln"))?;
    let bytes = table.as_bytes();
    let format = u16::from_be_bytes(bytes.get(4..6)?.try_into().ok()?);
    if !matches!(format, 0 | 1) {
        return None;
    }
    // AAT baseline 1 is the central baseline; formats 0 and 1 store its
    // signed design-unit coordinate in the second entry of the 32-value array.
    let coordinate = i16::from_be_bytes(bytes.get(10..12)?.try_into().ok()?);
    Some(f32::from(coordinate) * font_size / units_per_em)
}

#[cfg(feature = "writing-mode")]
fn css_central_baseline_offset(font: &parley::FontData, font_size: f32) -> Option<f32> {
    // The drawn glyphs are the final authority for the cell centre: declared
    // metrics (`BASE`, `OS/2`, `hhea`) can disagree with where the outlines
    // actually sit. Declared data is only a fallback when the font has no
    // usable ideographic samples.
    ink_sample_central_baseline_offset(font, font_size)
        .or_else(|| aat_central_baseline_offset(font, font_size))
}

/// Estimate the central baseline from the union of ordinary ideograph ink.
///
/// Hand-picked simplified, traditional and shared samples avoid letting one
/// shallow glyph or a full-width punctuation mark move the estimate; the
/// result is a single font-wide offset, not per-glyph centring.
#[cfg(feature = "writing-mode")]
fn ink_sample_central_baseline_offset(font: &parley::FontData, font_size: f32) -> Option<f32> {
    use skrifa::MetadataProvider as _;
    use skrifa::raw::{FontRef, TableProvider as _};
    use skrifa::{instance::LocationRef, instance::Size};

    const SIMPLIFIED: &[char] = &[
        '国', '图', '门', '问', '学', '华', '体', '语', '书', '画', '声', '树',
    ];
    const TRADITIONAL: &[char] = &[
        '國', '圖', '門', '問', '學', '華', '體', '語', '書', '畫', '聲', '樹',
    ];
    const COMMON: &[char] = &[
        '中', '目', '田', '回', '自', '永', '高', '重', '水', '青', '日', '同',
    ];

    let font_ref = FontRef::from_index(font.data.as_ref(), font.index).ok()?;
    let units_per_em = f32::from(font_ref.head().ok()?.units_per_em());
    if units_per_em == 0.0 {
        return None;
    }
    let charmap = font_ref.charmap();
    let glyph_metrics = font_ref.glyph_metrics(Size::unscaled(), LocationRef::default());
    let hmtx = font_ref.hmtx().ok();

    let mut top = f32::NEG_INFINITY;
    let mut bottom = f32::INFINITY;
    let mut sampled = 0;
    for ch in SIMPLIFIED.iter().chain(TRADITIONAL).chain(COMMON) {
        let Some(glyph) = charmap.map(*ch) else {
            continue;
        };
        let fullwidth = hmtx
            .as_ref()
            .and_then(|hmtx| hmtx.advance(glyph))
            .is_some_and(|advance| (0.8..=1.3).contains(&(f32::from(advance) / units_per_em)));
        if !fullwidth {
            continue;
        }
        let Some(bounds) = glyph_metrics.bounds(glyph) else {
            continue;
        };
        if bounds.y_max <= bounds.y_min {
            continue;
        }
        top = top.max(bounds.y_max);
        bottom = bottom.min(bounds.y_min);
        sampled += 1;
    }
    if sampled < 4 || !top.is_finite() || !bottom.is_finite() {
        return None;
    }
    Some(((top + bottom) / 2.0) * font_size / units_per_em)
}

/// Mirrors Blink's `SelectBestDashGap`: choose the gap length (as close as possible to
/// `gap_length`) that fits a whole number of `dash_length` dashes across `stroke_length`,
/// so dashes are evenly distributed and a dash lands at each end of the line.
fn select_best_dash_gap(stroke_length: f64, dash_length: f64, gap_length: f64) -> f64 {
    let available_length = stroke_length + gap_length;
    let min_num_dashes = (available_length / (dash_length + gap_length)).floor();
    let max_num_dashes = min_num_dashes + 1.0;
    let min_num_gaps = min_num_dashes - 1.0;
    let max_num_gaps = max_num_dashes - 1.0;
    if min_num_gaps < 1.0 {
        return gap_length;
    }
    let min_gap = (stroke_length - min_num_dashes * dash_length) / min_num_gaps;
    let max_gap = (stroke_length - max_num_dashes * dash_length) / max_num_gaps;
    if max_gap <= 0.0 || (min_gap - gap_length).abs() < (max_gap - gap_length).abs() {
        min_gap
    } else {
        max_gap
    }
}

/// A text decoration resolved from a single "decorating box" (an element that
/// sets `text-decoration-line`), ready to be drawn over a glyph run. Because the
/// `text-decoration-*` properties do not inherit, decorations are propagated from
/// ancestors rather than inherited, so a run may be covered by several of these.
///
/// Only the run-independent (style-derived) values are stored here so an instance
/// can be cached on the ancestor stack and reused across every run within the same
/// decorating box. The `text-decoration-inset` and `text-underline-offset` values
/// depend on the run's advance/font-size and are resolved lazily when drawing.
#[derive(Clone)]
struct ResolvedDecoration {
    line: TextDecorationLine,
    style: TextDecorationStyle,
    color: Color,
    thickness: TextDecorationLength,
    /// `text-underline-offset`; `None` for `auto`. Resolved per run.
    underline_offset: Option<LengthPercentage>,
    /// Whether `text-underline-position: under` is in effect.
    underline_under: bool,
    /// Whether `text-underline-position: right` is in effect. A vertical writing mode puts the
    /// line on a side of the text, and `right` asks for the other one.
    underline_right: bool,
    /// Whether `text-underline-position: from-font` is in effect.
    underline_from_font: bool,
    /// `text-decoration-inset`. Resolved per run.
    inset: GenericTextDecorationInset<LengthPercentage>,
}

/// An element on the current ancestor path (inline root -> run node), caching the
/// values resolved from its computed style so descending into the same node across
/// consecutive runs doesn't re-resolve them.
/// One `text-shadow`: the text drawn again behind itself, offset and tinted.
#[derive(Clone, Copy)]
pub(crate) struct TextShadow {
    dx: f64,
    dy: f64,
    blur: f64,
    color: Color,
}

struct DecorationStackEntry {
    node_id: NodeId,
    /// This node's (inherited) text colour, used for the glyphs of runs whose
    /// innermost node is this one.
    text_color: Color,
    /// The decoration this node introduces as a decorating box, if any.
    decoration: Option<ResolvedDecoration>,
    /// The text shadows this node asks for (`text-shadow` inherits).
    shadows: Vec<TextShadow>,
    /// Where `position: relative` moves this node's painting, in CSS pixels.
    ///
    /// Only an inline box's shift is left for the painter: a block's `top`/`left` is part of
    /// the box position the layout already gave it.
    relative_offset: (f32, f32),
}

/// The offset `position: relative` moves a box by, in CSS pixels.
///
/// A relatively positioned box is laid out where it would have been and painted shifted, so
/// the shift belongs to the paint transform rather than the layout.
fn relative_offset(styles: &style::properties::ComputedValues) -> (f32, f32) {
    use style::properties::longhands::position::computed_value::T as PositionProperty;
    use style::values::generics::position::GenericInset;

    if !matches!(styles.clone_position(), PositionProperty::Relative) {
        return (0.0, 0.0);
    }
    let position = styles.get_position();
    let base = styles.get_font().font_size.computed_size().px();
    let resolve = |value: &GenericInset<_, style::values::computed::LengthPercentage>| match value {
        GenericInset::LengthPercentage(length) => {
            Some(length.resolve(style::values::computed::Length::new(base)).px())
        }
        _ => None,
    };
    let dx = resolve(&position.left)
        .or_else(|| resolve(&position.right).map(|value| -value))
        .unwrap_or(0.0);
    let dy = resolve(&position.top)
        .or_else(|| resolve(&position.bottom).map(|value| -value))
        .unwrap_or(0.0);
    (dx, dy)
}

/// Resolve the cached style values for a single node into a [`DecorationStackEntry`].
fn resolve_decoration_entry(doc: &BaseDocument, node_id: NodeId) -> DecorationStackEntry {
    let Some(styles) = doc.get_node(node_id).and_then(|node| node.primary_styles()) else {
        return DecorationStackEntry {
            node_id,
            text_color: Color::BLACK,
            decoration: None,
            shadows: Vec::new(),
            relative_offset: (0.0, 0.0),
        };
    };

    let itext = styles.get_inherited_text();
    let text = styles.get_text();
    let text_color = itext.color.as_color_color();

    let drawn_lines = TextDecorationLine::UNDERLINE
        | TextDecorationLine::OVERLINE
        | TextDecorationLine::LINE_THROUGH;
    let line = text.text_decoration_line;
    // Decorations propagate through the box tree, and a `display: contents` element
    // generates no box, so its decorations have no effect on descendants.
    let is_contents = styles.clone_display().is_contents();
    let decoration = (!is_contents && line.intersects(drawn_lines)).then(|| {
        // `text-decoration-color: currentColor` (the initial value) resolves against
        // the decorating box's own colour, not the descendant run's.
        let color = text
            .text_decoration_color
            .as_absolute()
            .map(ToColorColor::as_color_color)
            .unwrap_or(text_color);

        ResolvedDecoration {
            line,
            style: text.text_decoration_style,
            color,
            thickness: text.text_decoration_thickness.clone(),
            underline_offset: itext.text_underline_offset.non_auto(),
            underline_under: itext
                .text_underline_position
                .contains(TextUnderlinePosition::UNDER),
            underline_right: itext
                .text_underline_position
                .contains(TextUnderlinePosition::RIGHT),
            underline_from_font: itext
                .text_underline_position
                .contains(TextUnderlinePosition::FROM_FONT),
            inset: text.text_decoration_inset.clone(),
        }
    });

    DecorationStackEntry {
        node_id,
        text_color,
        shadows: resolve_shadows(itext),
        relative_offset: if styles.clone_display().outside() == DisplayOutside::Inline
            && styles.clone_display().inside() == DisplayInside::Flow
        {
            relative_offset(&styles)
        } else {
            (0.0, 0.0)
        },
        decoration,
    }
}

/// The run-dependent geometry used to position and size a decoration, captured from a
/// single glyph run. Firefox draws a decoration once for the whole decorating box using
/// the box's own font, so we prefer the values from a run whose innermost node *is* the
/// decorating box (its own text), falling back to the first run it covers.
#[derive(Clone)]
struct DecorationRunGeometry {
    /// The baseline the decoration is positioned from (the run's own, `vertical-align`
    /// shifted, baseline).
    baseline: f32,
    ascent: f32,
    descent: f32,
    /// Distance from the baseline to the bottom of the em box, where
    /// `text-underline-position: under` places a horizontal underline.
    em_descent: f32,
    underline_offset: f32,
    underline_size: f32,
    strikethrough_size: f32,
    font: parley::FontData,
    font_size: f32,
    css_font_size: f64,
}

/// A decoration accumulated across the runs of a single line for one decorating box.
///
/// The `text-decoration-*` properties describe the whole box, so we gather the horizontal
/// extent it covers on the line (`min_x`/`max_x`) and the font geometry to draw with, then
/// paint a single line spanning the box rather than one segment per run.
struct LineDecoration {
    node_id: NodeId,
    deco: ResolvedDecoration,
    min_x: f64,
    max_x: f64,
    /// Inline position of the first glyph this box covers, and the end of the last one. The
    /// decoration runs from glyph to glyph (CSS Text Decoration 3 2), so spaces that only pad
    /// the box's edges are outside it.
    first_ink_x: Option<f64>,
    last_ink_end: Option<f64>,
    /// Geometry from a run whose innermost node is the decorating box itself.
    own: Option<DecorationRunGeometry>,
    /// Geometry from the first run the box covers (fallback when it has no own text on
    /// this line, e.g. it only wraps differently-sized descendants).
    first: Option<DecorationRunGeometry>,
    /// The `text-shadow` layers of the box: a shadow is painted under the decoration too.
    shadows: Vec<TextShadow>,
    /// Where `position: relative` moves the box's painting, in CSS pixels.
    offset: (f32, f32),
}

/// Reusable scratch storage for drawing text across all inline formatting contexts in a
/// document. The vectors are cleared between uses without releasing their allocations.
#[derive(Default)]
pub(crate) struct DrawTextContext {
    stack: Vec<DecorationStackEntry>,
    path_scratch: Vec<NodeId>,
    deco_boxes: Vec<LineDecoration>,
    glyph_batches: Vec<GlyphBatch>,
    shadow_batches: Vec<GlyphBatch>,
    win_ascent_ratios: WinAscentCache,
}

/// Resolve the CSS `text-decoration-thickness` to a device-pixel size.
///
/// - Percentages are resolved against the font size,
/// - `from-font` uses the metrics from Parley,
/// - `auto` uses a thickness of `font-size / 10` (minimum: 1px).
///
/// The result is floored to a whole number of device pixels (minimum 1), matching
/// browsers, which snap decoration thickness to whole pixels.
fn decoration_size(
    thickness: &TextDecorationLength,
    metric_size: f32,
    css_font_size: f64,
    scale: f64,
) -> f32 {
    (match thickness {
        GenericTextDecorationLength::LengthPercentage(lp) => {
            lp.resolve(Length::new(css_font_size as f32)).px() as f64 * scale
        }
        GenericTextDecorationLength::FromFont => metric_size as f64,
        GenericTextDecorationLength::Auto => (css_font_size / 10.0).max(1.0) * scale,
    })
    .floor()
    .max(1.0) as f32
}

/// Draws a single decoration line of the given `text-decoration-style` spanning
/// `[x0, x0 + width]` along Parley's inline axis. `baseline` is the line's baseline and
/// `offset` positions the line along the block axis (`y = baseline - offset + size / 2`,
/// growing away from the text). Geometry is built explicitly (rather than relying on
/// backend dash support) so it renders consistently across renderers.
///
/// The geometry is built in Parley's layout coordinates, so `transform` has to map those
/// onto physical space 閳?see [`vertical_transform`] for the vertical writing modes.
///
/// `block_sign` orients the block axis: `+1` when a larger block coordinate means the
/// same as it does horizontally (below the baseline), `-1` when it points the other way
/// (see the note on the decoration block axis in [`flush_line_decorations`]).
///
/// `double_dir` points away from the text (`+1` = down, `-1` = up) and is used to place the
/// second line of a `double` decoration.
#[allow(clippy::too_many_arguments)]
fn draw_decoration_line(
    scene: &mut impl PaintScene,
    transform: Affine,
    scale: f64,
    x0: f64,
    width: f64,
    baseline: f32,
    offset: f32,
    size: f32,
    brush: &anyrender::Paint,
    block_sign: f64,
    double_dir: f64,
    deco_style: TextDecorationStyle,
    inset_start: f64,
    inset_end: f64,
    mirror: bool,
) {
    // Inset the line from the box's start/end edges (inline-start is the left edge in
    // Parley's horizontal axes). Negative insets extend the line past the text.
    //
    // The ends are snapped to whole device pixels, which is what Chrome draws: a decoration is
    // a rule, not a glyph, and leaving it on a fractional advance paints a half-covered column
    // of pixels that the page that builds the same rule out of boxes does not have.
    let start = (x0 + inset_start).round();
    let end = (x0 + width - inset_end).ceil();
    let x = start;
    let w = end - start;
    if w <= 0.0 {
        return;
    }
    // `offset` is the signed distance from the baseline to the near edge of the line,
    // measured the same way a horizontal underline's is (negative = below the baseline).
    // When the block axis points the other way (see `block_sign`), the line has to be
    // mirrored about the baseline so it still sits on the same physical side.
    let size = size as f64;
    let y = f64::from(baseline) - block_sign * (f64::from(offset) - size / 2.0);
    // The thickness is whole pixels (`decoration_size` floors it), so snapping the near edge
    // makes both of them whole: a rule left on a fractional baseline paints two half-covered
    // rows, which is lighter than the integer-height box a reference page would draw for it.
    let y = (y - size / 2.0).round() + size / 2.0;
    // In a vertical writing mode the line sits on a side of the text; `right` asks for the side
    // the default does not pick, which is the drawn position mirrored about the baseline.
    let y = if mirror {
        2.0 * f64::from(baseline) - y
    } else {
        y
    };
    if std::env::var_os("CUOTUO_DEBUG_DECO").is_some() {
        let p0 = transform * kurbo::Point::new(x, y);
        let p1 = transform * kurbo::Point::new(x + w, y);
        eprintln!("  line x0={x} w={w} baseline={baseline} offset={offset} size={size} block_sign={block_sign} y={y} -> p0={p0:?} p1={p1:?} xform={transform:?}");
    }
    let butt_stroke = Stroke::new(size).with_caps(Cap::Butt);

    match deco_style {
        TextDecorationStyle::MozNone => {
            // no line. Equivalent to `text-decoration-line: none`
        }
        // `solid`
        TextDecorationStyle::Solid => {
            let line = kurbo::Line::new((x, y), (x + w, y));
            scene.stroke(&butt_stroke, transform, brush, None, &line);
        }
        // Two lines, each `size` thick, separated by a 1px (CSS) gap. This
        // matches Chrome, where the second line is offset by `thickness + 1px`
        // and sits further from the text (below for underline, above for
        // overline). `double_dir` is in block-axis terms, so it follows the
        // block axis rather than the physical y axis.
        TextDecorationStyle::Double => {
            let one_css_px = scale;
            for cy in [y, y + block_sign * double_dir * (size + one_css_px)] {
                let line = kurbo::Line::new((x, cy), (x + w, cy));
                scene.stroke(&butt_stroke, transform, brush, None, &line);
            }
        }
        // Round dots (diameter = line thickness) spaced one dot apart.
        TextDecorationStyle::Dotted => {
            let radius = size / 2.0;
            let step = 2.0 * size;
            let mut cx = x + radius;
            while cx <= x + w - radius {
                let dot = Circle::new((cx, y), radius);
                scene.fill(Fill::NonZero, transform, brush, None, &dot);
                cx += step;
            }
        }
        // Dashes as filled rectangles. Dash/gap lengths are relative to the
        // thickness (matching Blink): thinner lines use proportionally longer
        // dashes and gaps so they don't read as dotted or solid.
        TextDecorationStyle::Dashed => {
            let (dash_ratio, gap_ratio) = if size >= 3.0 { (2.0, 1.0) } else { (3.0, 2.0) };
            let dash = size * dash_ratio;
            let nominal_gap = size * gap_ratio;
            // Nudge the gap so a whole number of dashes fits the run evenly.
            let gap = if w > 2.0 * dash {
                select_best_dash_gap(w, dash, nominal_gap)
            } else {
                nominal_gap
            };
            let mut dx = x;
            while dx < x + w {
                let end = (dx + dash).min(x + w);
                let rect = Rect::new(dx, y - size / 2.0, end, y + size / 2.0);
                scene.fill(Fill::NonZero, transform, brush, None, &rect);
                dx += dash + gap;
            }
        }
        // A squiggle built from alternating quadratic Béziers.
        TextDecorationStyle::Wavy => {
            let amplitude = size;
            let half_wave = (2.0 * size).max(1.0);
            let mut path = BezPath::new();
            path.move_to((x, y));
            let mut px = x;
            let mut up = true;
            while px < x + w {
                let nx = (px + half_wave).min(x + w);
                // A quad Bézier reaches half the control-point offset at its
                // midpoint, so use `2 * amplitude` to hit the target peak.
                let ctrl_y = if up {
                    y - 2.0 * amplitude
                } else {
                    y + 2.0 * amplitude
                };
                path.quad_to(((px + nx) / 2.0, ctrl_y), (nx, y));
                px = nx;
                up = !up;
            }
            let stroke = Stroke::new(size).with_caps(Cap::Round);
            scene.stroke(&stroke, transform, brush, None, &path);
        }
    }
}

/// The `text-shadow` list of a box, resolved to offsets and colours.
fn resolve_shadows(itext: &style::properties::style_structs::InheritedText) -> Vec<TextShadow> {
    let current = itext.color;
    itext
        .text_shadow
        .0
        .iter()
        .map(|shadow| TextShadow {
            dx: f64::from(shadow.horizontal.px()),
            dy: f64::from(shadow.vertical.px()),
            blur: f64::from(shadow.blur.px()),
            color: shadow.color.resolve_to_absolute(&current).as_color_color(),
        })
        .collect()
}

/// Glyphs waiting for their line's decorations to be painted.
///
/// A decoration is painted *before* the text it belongs to: a 20 px underline sitting on the
/// baseline is covered by the glyphs, not painted over them, which is what Chrome draws and
/// what a reference page that builds the same picture out of boxes has. The decoration
/// geometry is only complete once every run of the line has been walked, so the drawing calls
/// are queued with what they need and issued after `flush_line_decorations`.
struct GlyphBatch {
    font: parley::FontData,
    /// The colour the glyphs are painted in, kept so a blurred copy can fade it.
    color: Color,
    /// The blur radius to draw this batch through, or 0 for sharp glyphs.
    blur: f64,
    font_size: f32,
    normalized_coords: Vec<i16>,
    embolden: kurbo::Vec2,
    paint: anyrender::Paint,
    transform: Affine,
    glyph_xform: Option<Affine>,
    glyphs: Vec<anyrender::Glyph>,
}

/// A glyph's advance in `unitsPerEm` ratios, read from its font.
fn glyph_advance(font: &parley::FontData, glyph_id: u32) -> f64 {
    use skrifa::raw::{FontRef, TableProvider as _};
    use skrifa::{
        MetadataProvider as _,
        instance::{LocationRef, Size},
    };

    let Ok(font_ref) = FontRef::from_index(font.data.as_ref(), font.index) else {
        return 0.0;
    };
    let units_per_em = font_ref
        .head()
        .map(|head| head.units_per_em() as f32)
        .unwrap_or(1000.0);
    font_ref
        .glyph_metrics(Size::unscaled(), LocationRef::default())
        .advance_width(skrifa::GlyphId::new(glyph_id))
        .map(|advance| f64::from(advance / units_per_em))
        .unwrap_or(0.0)
}

fn ruby_placement_for_range(
    placements: &[RubyPlacement],
    line_index: usize,
    range_start: usize,
) -> Option<&RubyPlacement> {
    placements.iter().find(|placement| {
        placement.line_index == line_index
            && placement.annotation_range.start <= range_start
            && range_start < placement.annotation_range.end
    })
}

/// Collect a run's glyphs in layout coordinates.
///
/// Ruby annotations have zero advance, so their per-line inline and block offsets come from
/// Blitz's resolved ruby layout. Text-emphasis marks still use the base-centering path below.
fn run_glyphs(
    glyph_run: &parley::layout::GlyphRun<'_, TextBrush>,
    annotations: &[std::ops::Range<usize>],
    ruby_placements: &[RubyPlacement],
    emphasis_colors: &[(std::ops::Range<usize>, Color)],
    line_index: usize,
    ascent: f64,
    baseline: f64,
    base_centre: &mut Option<f64>,
) -> Vec<anyrender::Glyph> {
    let plain = || {
        glyph_run
            .positioned_glyphs()
            .map(|glyph| anyrender::Glyph {
                id: glyph.id as _,
                x: glyph.x,
                y: glyph.y,
            })
            .collect::<Vec<_>>()
    };

    let is_annotation = glyph_run
        .visual_clusters()
        .next()
        .map(|cluster| cluster.text_range().start)
        .is_some_and(|start| {
            annotations
                .iter()
                .any(|range| range.start <= start && start < range.end)
        });
    if !is_annotation {
        let mut pen = f64::from(glyph_run.offset());
        let mut last = None;
        for cluster in glyph_run.visual_clusters() {
            let advance = f64::from(cluster.advance());
            last = Some(pen + advance / 2.0);
            pen += advance;
        }
        if let Some(centre) = last {
            *base_centre = Some(centre);
        }
        return plain();
    }

    let annotation_start = glyph_run
        .visual_clusters()
        .next()
        .map(|cluster| cluster.text_range().start);
    if let Some(placement) = annotation_start
        .and_then(|start| ruby_placement_for_range(ruby_placements, line_index, start))
    {
        return glyph_run
            .positioned_glyphs()
            .map(|glyph| anyrender::Glyph {
                id: glyph.id as _,
                x: glyph.x + placement.inline_offset,
                y: glyph.y + placement.block_offset,
            })
            .collect();
    }

    let is_emphasis = annotation_start.is_some_and(|start| {
        emphasis_colors
            .iter()
            .any(|(range, _)| range.start <= start && start < range.end)
    });
    if !is_emphasis {
        return plain();
    }

    let Some(centre) = *base_centre else {
        // Nothing to hang the annotation on: leave it where it is.
        return plain();
    };

    // The shaped advances were cleared, so the annotation's width comes from the font.
    let font = glyph_run.run().font();
    let font_size = f64::from(glyph_run.run().font_size());
    let mut start = f64::INFINITY;
    let mut end = f64::NEG_INFINITY;
    for glyph in glyph_run.positioned_glyphs() {
        let advance = glyph_advance(font, glyph.id) * font_size;
        start = start.min(f64::from(glyph.x));
        end = end.max(f64::from(glyph.x) + advance);
    }
    if !(start.is_finite() && end.is_finite()) {
        return Vec::new();
    }
    let shift = centre - (start + end) / 2.0;
    glyph_run
        .positioned_glyphs()
        .map(|glyph| anyrender::Glyph {
            id: glyph.id as _,
            x: (f64::from(glyph.x) + shift) as f32,
            // Keep the existing half-size text-emphasis placement; Ruby uses layout placements above.
            y: (baseline - ascent - font_size * 0.75) as f32,
        })
        .collect()
}

/// Where a run's glyphs start and end along the inline axis, in device pixels.
///
/// A decoration runs from the box's first glyph to its last (CSS Text Decoration 3 2), so the
/// whitespace that only pads the box's edges is not covered, while a space between two words is
/// inside the run and stays covered. Whether a cluster is a space is a question for its text: a
/// glyph does not carry one, so the cluster's range is looked up in the line's text.
fn ink_extent(
    glyph_run: &parley::layout::GlyphRun<'_, TextBrush>,
    text: &str,
) -> (Option<f64>, Option<f64>) {
    let mut pen = f64::from(glyph_run.offset());
    let mut first = None;
    let mut end = None;
    for cluster in glyph_run.visual_clusters() {
        let width = f64::from(cluster.advance());
        let is_space = text
            .get(cluster.text_range())
            .is_some_and(|slice| slice.chars().all(char::is_whitespace));
        if !is_space {
            first.get_or_insert(pen);
            end = Some(pen + width);
        }
        pen += width;
    }
    (first, end)
}

/// How far past its line box the ink of a decorated line can reach, in device pixels.
///
/// The thickest decoration in the inline root's subtree, plus the largest underline offset and
/// a line's worth for the lines on the other side of the baseline. `text-decoration-*` do not
/// inherit, so the subtree is walked rather than the root's own style consulted.
fn decoration_reach(doc: &BaseDocument, inline_root_id: NodeId, scale: f64) -> f64 {
    let drawn = TextDecorationLine::UNDERLINE
        | TextDecorationLine::OVERLINE
        | TextDecorationLine::LINE_THROUGH;
    let mut reach: f64 = 0.0;
    let mut pending = vec![inline_root_id];
    while let Some(node_id) = pending.pop() {
        let Some(node) = doc.get_node(node_id) else { continue };
        pending.extend(node.children.iter().copied());

        let Some(styles) = node.primary_styles() else { continue };
        let text = styles.get_text();
        if !text.text_decoration_line.intersects(drawn) || styles.clone_display().is_contents() {
            continue;
        }
        let css_font_size = styles.get_font().font_size.computed_size().px() as f64;
        let thickness =
            f64::from(decoration_size(
                &text.text_decoration_thickness,
                (css_font_size / 10.0) as f32,
                css_font_size,
                scale,
            ));
        let offset = styles
            .get_inherited_text()
            .text_underline_offset
            .non_auto()
            .map(|lp| f64::from(lp.resolve(Length::new(css_font_size as f32)).px()) * scale)
            .unwrap_or(0.0);
        reach = reach.max(thickness + offset.abs() + css_font_size * scale);
    }
    reach
}

/// Draw a queue of glyph batches.
///
/// A batch with a blur radius is drawn through a filter layer: `text-shadow`'s radius is the
/// diameter of the blur, while the filter takes the standard deviation, half of it.
fn draw_glyph_batches(scene: &mut impl PaintScene, batches: impl Iterator<Item = GlyphBatch>) {
    for batch in batches {
        let layer = (batch.blur > 0.0).then(|| {
            // A layer's bounds have to cover the blurred result, which reaches a radius past
            // the glyphs themselves.
            let size = f64::from(batch.font_size);
            let reach = size + batch.blur;
            let mut min_x = f64::MAX;
            let mut min_y = f64::MAX;
            let mut max_x = f64::MIN;
            let mut max_y = f64::MIN;
            for glyph in &batch.glyphs {
                let x = f64::from(glyph.x);
                let y = f64::from(glyph.y);
                min_x = min_x.min(x);
                max_x = max_x.max(x + size);
                min_y = min_y.min(y);
                max_y = max_y.max(y + size);
            }
            let bounds = kurbo::Rect::new(
                min_x - reach,
                min_y - reach,
                max_x + reach,
                max_y + reach,
            );
            let filter =
                Filter::linear_list(std::iter::once(FilterEffect::blur((batch.blur / 2.0) as f32)));
            scene.push_layer(
                Fill::NonZero,
                Mix::Normal,
                1.0,
                batch.transform,
                &bounds,
                Some(std::sync::Arc::new(filter)),
                None,
            );
        });

        // The rasterizer cannot blur a layer yet (its `filters` feature panics on the
        // primitives it has not implemented), so a shadow with a radius is drawn as a small
        // grid of offset copies: nine of them at a ninth of the alpha read as a blur at the
        // sizes text shadows use.
        let copies: &[(f64, f64, f32)] = if batch.blur > 0.0 {
            &[
                (-1.0, -1.0, 1.0 / 9.0),
                (0.0, -1.0, 1.0 / 9.0),
                (1.0, -1.0, 1.0 / 9.0),
                (-1.0, 0.0, 1.0 / 9.0),
                (0.0, 0.0, 1.0 / 9.0),
                (1.0, 0.0, 1.0 / 9.0),
                (-1.0, 1.0, 1.0 / 9.0),
                (0.0, 1.0, 1.0 / 9.0),
                (1.0, 1.0, 1.0 / 9.0),
            ]
        } else {
            &[(0.0, 0.0, 1.0)]
        };
        for (dx, dy, alpha) in copies {
            let transform = if *dx == 0.0 && *dy == 0.0 {
                batch.transform
            } else {
                batch.transform
                    * Affine::translate((dx * batch.blur / 2.0, dy * batch.blur / 2.0))
            };
            let paint = if *alpha == 1.0 {
                batch.paint.clone()
            } else {
                anyrender::Paint::from(batch.color.with_alpha(*alpha))
            };
            scene.draw_glyphs(
                &batch.font,
                batch.font_size,
                !FONT_EMBOLDEN_ENABLED, // hint
                &batch.normalized_coords,
                batch.embolden,
                Fill::NonZero,
                &paint,
                1.0, // alpha
                transform,
                batch.glyph_xform,
                batch.glyphs.iter().copied(),
            );
        }

        if layer.is_some() {
            scene.pop_layer();
        }
    }
}

/// Paint the decorations accumulated for one line, one line per decorating box.
#[allow(clippy::too_many_arguments)]
fn flush_line_decorations(
    scene: &mut impl PaintScene,
    transform: Affine,
    scale: f64,
    deco_boxes: &[LineDecoration],
    win_ascent_ratios: &mut WinAscentCache,
    metrics: &LineMetrics,
    vertical: Option<&VerticalTextPaint>,
    line_index: usize,
    fragments: &HashMap<NodeId, Vec<(usize, f64, f64)>>,
) {
    let line_baseline = metrics.baseline;
    // Decorations are positioned in Parley's layout axes, like the glyphs, so a
    // vertical inline root has to map them onto physical space the same way.
    //
    // Parley's block axis runs from the writing mode's block-start, but "under" is
    // always the physical left in a vertical writing mode (CSS Writing Modes 3,
    // Abstract-to-Physical Mappings), which is the *end* of a `vertical-lr` block
    // axis. Decorating offsets are therefore measured backwards along a block axis
    // that does not start at the right edge.
    #[cfg(feature = "writing-mode")]
    let (transform, block_sign) = match vertical {
        Some(vertical) => (
            transform * vertical_transform(vertical),
            if vertical.block_axis_starts_at_right { 1.0 } else { -1.0 },
        ),
        None => (transform, 1.0),
    };
    #[cfg(not(feature = "writing-mode"))]
    let (transform, block_sign) = {
        let _ = vertical;
        (transform, 1.0)
    };

    // In a vertical writing mode the glyphs of a line are centred on the line's block
    // centre, not on the run's alphabetic baseline (see the vertical branch of
    // `stroke_text`): every glyph is placed at `baseline + (block_centre - line
    // baseline)`. A decoration measured from the alphabetic baseline alone would sit
    // that far off its characters, which on the sample book page put every underline
    // a couple of pixels through the glyphs.
    #[cfg(feature = "writing-mode")]
    let baseline_shift = if vertical.is_some() {
        (metrics.block_min_coord + metrics.block_max_coord) / 2.0 - metrics.baseline
    } else {
        0.0
    };
    #[cfg(not(feature = "writing-mode"))]
    let baseline_shift = 0.0f32;

    // CSS Writing Modes 3 5.1.1 sets an upright glyph in a square cell centred on the
    // line's central baseline, so along the block axis that cell reaches half an em either
    // side of the baseline. The font's horizontal ascent/descent/underline metrics say
    // nothing about that, and using them drops the line inside the glyphs: Chrome puts
    // `auto` and `under` alike just outside the cell (compared against Chrome 141).
    let upright_cell = vertical.is_some_and(|v| v.text_orientation != TextOrientation::Sideways);

    // Draw innermost boxes first so ancestors' decorations paint on top, matching the
    // per-run drawing order this replaced (`stack.iter().rev()`).
    for acc in deco_boxes.iter().rev() {
        let deco = &acc.deco;
        // Prefer the decorating box's own font; fall back to the first run it covers.
        let geom = match (&acc.own, &acc.first) {
            (Some(own), _) => own.clone(),
            (None, Some(first)) => {
                // The box's decoration is positioned from the baseline of its own text. Taking
                // the line box's baseline instead put a block's underline a pixel off the same
                // text inside a span (the strut and the run round their ascent differently),
                // and two pages that put the decoration on different boxes have to agree.
                first.clone()
            }
            (None, None) => continue,
        };
        let geom = &geom;
        // Half the square cell an upright glyph is set in (see `upright_cell`).
        let half_cell = geom.font_size / 2.0;
        if std::env::var_os("CUOTUO_DEBUG_DECO").is_some() {
            eprintln!(
                "deco node={:?} vert={:?} line_baseline={line_baseline} run_baseline={} under_off={} min_x={} max_x={}",
                acc.node_id,
                vertical.map(|v| (
                    v.block_extent,
                    v.block_axis_starts_at_right,
                    v.inline_extent,
                    v.inline_axis_needs_mirror
                )),
                geom.baseline,
                geom.underline_offset,
                acc.min_x,
                acc.max_x
            );
        }
        let min_x = acc.first_ink_x.unwrap_or(acc.min_x);
        let max_x = acc.last_ink_end.unwrap_or(acc.max_x);
        let width = max_x - min_x;
        if width <= 0.0 {
            continue;
        }
        let transform = if acc.offset == (0.0, 0.0) {
            transform
        } else {
            transform
                * Affine::translate((
                    f64::from(acc.offset.0) * scale,
                    f64::from(acc.offset.1) * scale,
                ))
        };

        // `text-decoration-inset` shortens (or, when negative, extends) the line from the
        // inline-start/end edges. A percentage resolves against the whole decoration — every
        // fragment the box covers — not against the one line being drawn; `auto` is no inset.
        let fragments = fragments.get(&acc.node_id);
        let total: f64 = fragments
            .map(|fragments| fragments.iter().map(|(_, start, end)| end - start).sum())
            .unwrap_or(width);
        let (mut inset_start, mut inset_end) = match &deco.inset {
            GenericTextDecorationInset::LengthPercentage { start, end } => {
                // The extent is in device pixels; convert to CSS pixels so the resolved
                // result can be scaled back.
                let line_length = Length::new((total.max(width) / scale) as f32);
                (
                    start.resolve(line_length).px() as f64 * scale,
                    end.resolve(line_length).px() as f64 * scale,
                )
            }
            GenericTextDecorationInset::Auto => (0.0, 0.0),
        };
        // The inset applies at the box's inline start and end, not at every line break: a
        // decoration that wraps keeps its ends only on the first and last fragment.
        // The inset is one offset from the start of the whole decoration and one from its end,
        // measured along the fragments in order (CSS Text Decoration 4 2.3): an inset longer
        // than a fragment carries into the next, which is how a percentage can consume the
        // first line and bite into the second. A box the map does not know keeps both ends,
        // which is what a single-fragment decoration wants.
        if let Some(fragments) = fragments {
            let mut along = 0.0;
            for (line, start, end) in fragments {
                let width = end - start;
                if *line == line_index {
                    // A negative inset extends the decoration past its end, but only at the
                    // decoration's own ends: an inner fragment stays where it is.
                    let keep_from = inset_start;
                    let keep_to = total - inset_end;
                    let local_start = keep_from - along;
                    let local_end = keep_to - along;
                    inset_start = if along == 0.0 {
                        local_start
                    } else {
                        local_start.max(0.0)
                    };
                    inset_end = if along + width >= total {
                        width - local_end
                    } else {
                        width - local_end.min(width)
                    };
                    break;
                }
                along += width;
            }
        }

        // A `text-shadow` is painted under the decoration as well as under the text
        // (the WPT page says so in a comment): each shadow layer draws the same lines,
        // offset and tinted, and the box's own colour comes last.
        let mut passes: Vec<Option<TextShadow>> =
            acc.shadows.iter().rev().copied().map(Some).collect();
        passes.push(None);
        for shadow in passes {
            let brush = anyrender::Paint::from(shadow.map_or(deco.color, |shadow| shadow.color));
            let transform = match shadow {
                Some(shadow) => {
                    transform * Affine::translate((shadow.dx * scale, shadow.dy * scale))
                }
                None => transform,
            };
        if deco.line.contains(TextDecorationLine::UNDERLINE) {
            let size = decoration_size(
                &deco.thickness,
                geom.underline_size,
                geom.css_font_size,
                scale,
            );

            // `text-underline-offset` moves the underline away from the text. `auto` keeps
            // the font's suggested position; otherwise it resolves against the font size
            // (percentages relative to 1em).
            let extra_underline_offset = deco
                .underline_offset
                .as_ref()
                .map(|lp| lp.resolve(Length::new(geom.css_font_size as f32)).px() as f64 * scale)
                .unwrap_or(0.0);

            // `text-underline-position: under` places the underline below the glyph box
            // (below descenders) rather than at the font's suggested position near the
            // alphabetic baseline. We anchor the top of the line at the descent so it clears
            // descending glyphs like "gqy".
            // An explicit offset under `auto` is taken from the alphabetic
            // baseline, as CSS and Chrome have it, not from the auto gap.
            let base_offset = if upright_cell {
                -half_cell
            } else if deco.underline_under {
                // Chromium puts `under` at the em-height descent in horizontal
                // text; vertical text keeps the font's descent beside the cell.
                if vertical.is_some() {
                    -geom.descent
                } else {
                    -geom.em_descent
                }
            } else if deco.underline_offset.is_some() && !deco.underline_from_font {
                0.0
            } else {
                geom.underline_offset
            };
            // In a sideways writing mode the block axis points the other way, so an explicit
            // offset that moves the line away from the text has to be applied with the sign
            // the mirrored axis expects.
            let sideways = vertical.is_some_and(|v| v.text_orientation == TextOrientation::Sideways);
            let offset = if sideways {
                base_offset + extra_underline_offset as f32
            } else {
                base_offset - extra_underline_offset as f32
            };

            // A `double` underline extends downward, away from the text.
            draw_decoration_line(
                scene,
                transform,
                scale,
                min_x,
                width,
                geom.baseline + baseline_shift,
                offset,
                size,
                &brush,
                block_sign,
                1.0,
                deco.style,
                inset_start,
                inset_end,
                vertical.is_some_and(|v| {
            v.text_orientation != TextOrientation::Sideways && deco.underline_right
        }),
            );
        }
        if deco.line.contains(TextDecorationLine::OVERLINE) {
            // Fonts don't provide a dedicated overline metric, so reuse the underline
            // thickness. The line sits at the top of the "em box": its lower edge rests on
            // the ascent so it clears the glyphs, and it extends upward from there.
            //
            // Browsers use the OS/2 `usWinAscent` for this edge, which is taller than the
            // hhea-based ascent Parley reports; using the smaller value would draw the
            // overline too low. Fall back to Parley's ascent for fonts without a usable
            // OS/2 table.
            let size = decoration_size(
                &deco.thickness,
                geom.underline_size,
                geom.css_font_size,
                scale,
            );
            let offset = if upright_cell {
                half_cell + size
            } else {
                let ascent =
                    win_ascent(win_ascent_ratios, &geom.font, geom.font_size).unwrap_or(geom.ascent);
                ascent + size
            };

            // A `double` overline extends upward, away from the text.
            draw_decoration_line(
                scene,
                transform,
                scale,
                min_x,
                width,
                geom.baseline + baseline_shift,
                offset,
                size,
                &brush,
                block_sign,
                -1.0,
                deco.style,
                inset_start,
                inset_end,
                vertical.is_some_and(|v| {
            v.text_orientation != TextOrientation::Sideways && deco.underline_right
        }),
            );
        }
        if deco.line.contains(TextDecorationLine::LINE_THROUGH) {
            let size = decoration_size(
                &deco.thickness,
                geom.strikethrough_size,
                geom.css_font_size,
                scale,
            );

            // Centre the line-through a third of the ascent above the baseline, matching
            // Chrome (which places it `2/3 * ascent` below the text-top). Parley's
            // `strikethrough_offset` (the font's `yStrikeoutPosition`) sits lower and would
            // draw the line too close to the baseline.
            let offset = if upright_cell {
                // Through the middle of the cell, which is where the line box's axis runs.
                size / 2.0
            } else {
                let ascent =
                    win_ascent(win_ascent_ratios, &geom.font, geom.font_size).unwrap_or(geom.ascent);
                ascent / 3.0 + size / 2.0
            };

            draw_decoration_line(
                scene,
                transform,
                scale,
                min_x,
                width,
                geom.baseline + baseline_shift,
                offset,
                size,
                &brush,
                block_sign,
                1.0,
                deco.style,
                inset_start,
                inset_end,
                vertical.is_some_and(|v| {
            v.text_orientation != TextOrientation::Sideways && deco.underline_right
        }),
            );
        }
        }
    }
}

/// Block- and inline-axis geometry of an inline root laid out in a vertical
/// writing mode, with extents converted to device px.
///
/// `None` when the inline root is horizontal (or its layout has not been
/// performed yet), in which case Parley's coordinates are already physical.
#[cfg(feature = "writing-mode")]
pub(crate) fn vertical_text(
    doc: &BaseDocument,
    inline_root_id: NodeId,
    scale: f64,
) -> Option<VerticalTextPaint> {
    let vertical = doc
        .get_node(inline_root_id)?
        .element_data()?
        .inline_layout_data
        .as_ref()?
        .vertical_text?;
    Some(VerticalTextPaint {
        block_extent: vertical.block_extent * scale as f32,
        block_axis_starts_at_right: vertical.block_axis_starts_at_right,
        inline_extent: vertical.inline_extent * scale as f32,
        inline_axis_needs_mirror: vertical.inline_axis_needs_mirror,
        text_orientation: vertical.text_orientation,
    })
}

/// Maps Parley's layout coordinates (x = inline axis, y = block axis) onto the
/// physical space a vertical inline root paints its glyphs in.
///
/// Decorations are positioned from a run's baseline along the block axis, which is
/// Parley's `y` 閳?so for a vertical root a "horizontal" decoration line is really a
/// line running down the column, and the block axis it is offset along is physical
/// `x`. Both axes can start at the far edge (see [`vertical_text`]), hence the
/// mirroring.
#[cfg(feature = "writing-mode")]
fn vertical_transform(vertical: &VerticalTextPaint) -> Affine {
    let (x_from_block, x_offset) = if vertical.block_axis_starts_at_right {
        (-1.0, f64::from(vertical.block_extent))
    } else {
        (1.0, 0.0)
    };
    let (y_from_inline, y_offset) = if vertical.inline_axis_needs_mirror {
        (-1.0, f64::from(vertical.inline_extent))
    } else {
        (1.0, 0.0)
    };
    Affine::new([
        // Physical x = block axis (mirrored for `vertical-rl`),
        // physical y = inline axis (mirrored when it does not start at the top).
        0.0,
        y_from_inline,
        x_from_block,
        0.0,
        x_offset,
        y_offset,
    ])
}

/// The parent transform [`render_element`] needs to paint an atomic child laid out inside
/// an inline root at its own position in the current fragment.
///
/// The child's `unrounded_layout` is the position Taffy stored in the inline root's logical
/// axes, including its margins and the root's padding. `render_element` expects a transform
/// at the parent's border box and then adds `final_layout.location`, which belongs to the
/// last layout pass (and to a whole box, not a page slice). Build the position from the
/// unrounded child and the current fragment's Parley slice transform instead, and cancel
/// the `final_layout.location` translation so `render_element` starts at the atom's border
/// box.
pub(crate) fn inline_atomic_parent_transform(
    doc: &BaseDocument,
    inline_root_id: NodeId,
    atom_id: NodeId,
    transform: Affine,
    vertical: Option<&VerticalTextPaint>,
    scale: f64,
    block_offset: f64,
) -> Option<Affine> {
    let root = doc.get_node(inline_root_id)?.unrounded_layout();
    let atom_node = doc.get_node(atom_id)?;
    let atom = atom_node.unrounded_layout();
    let container_left = f64::from(root.border.left + root.padding.left);
    let container_top = f64::from(root.border.top + root.padding.top);
    let inline_start = (f64::from(atom.location.x) - container_left) * scale;
    let inline_end = inline_start + f64::from(atom.size.width) * scale;
    let block_start = (f64::from(atom.location.y) - container_top - block_offset) * scale;
    let block_end = block_start + f64::from(atom.size.height) * scale;
    let (inline_coord, block_coord) = match vertical {
        Some(vertical) => (
            if vertical.inline_axis_needs_mirror {
                inline_end
            } else {
                inline_start
            },
            if vertical.block_axis_starts_at_right {
                block_end
            } else {
                block_start
            },
        ),
        None => (inline_start, block_start),
    };
    let parley = match vertical {
        Some(vertical) => transform * vertical_transform(vertical),
        None => transform,
    };
    let page_origin = parley * Point::new(inline_coord, block_coord);
    let [m11, m12, m21, m22, _, _] = transform.as_coeffs();
    let parent = Affine::new([m11, m12, m21, m22, page_origin.x, page_origin.y]);
    let final_loc = atom_node.final_layout().location;
    Some(
        parent
            * Affine::translate((
                -f64::from(final_loc.x) * scale,
                -f64::from(final_loc.y) * scale,
            )),
    )
}

/// The extent of a line in the coordinates the painter draws its glyphs in, so
/// it can be culled against the visible region.
///
/// Parley reports the line in its own axes, so a vertical inline root needs the
/// same block/inline transposition 閳?and the same mirroring 閳?that the glyphs
/// get in [`stroke_text`].
fn line_extent(line: &Line<'_, TextBrush>, vertical: Option<&VerticalTextPaint>) -> Rect {
    let metrics = line.metrics();
    let inline = (metrics.offset, metrics.offset + metrics.advance);
    let block = (metrics.block_min_coord, metrics.block_max_coord);
    let Some(vertical) = vertical else {
        return Rect::new(
            f64::from(inline.0),
            f64::from(block.0),
            f64::from(inline.1),
            f64::from(block.1),
        );
    };
    let x = |block: f32| {
        if vertical.block_axis_starts_at_right {
            vertical.block_extent - block
        } else {
            block
        }
    };
    let y = |inline: f32| {
        if vertical.inline_axis_needs_mirror {
            vertical.inline_extent - inline
        } else {
            inline
        }
    };
    let (x0, x1) = (x(block.0), x(block.1));
    let (y0, y1) = (y(inline.0), y(inline.1));
    Rect::new(
        f64::from(x0.min(x1)),
        f64::from(y0.min(y1)),
        f64::from(x0.max(x1)),
        f64::from(y0.max(y1)),
    )
}

pub(crate) fn stroke_text<'a>(
    scene: &mut impl PaintScene,
    lines: impl Iterator<Item = Line<'a, TextBrush>>,
    doc: &BaseDocument,
    transform: Affine,
    scale: f64,
    inline_root_id: NodeId,
    cull_rect: Rect,
    context: &mut DrawTextContext,
) {
    let text = doc
        .get_node(inline_root_id)
        .and_then(|node| node.element_data())
        .and_then(|data| data.inline_layout_data.as_ref())
        .map(|layout| layout.text.as_str())
        .unwrap_or_default();
    let annotations = doc
        .get_node(inline_root_id)
        .and_then(|node| node.element_data())
        .and_then(|element| element.inline_layout_data.as_ref())
        .map(|data| data.ruby_ranges.as_slice())
        .unwrap_or_default();
    let ruby_placements = doc
        .get_node(inline_root_id)
        .and_then(|node| node.element_data())
        .and_then(|element| element.inline_layout_data.as_ref())
        .map(|data| data.ruby_placements.as_slice())
        .unwrap_or_default();
    let emphasis_colors = doc
        .get_node(inline_root_id)
        .and_then(|node| node.element_data())
        .and_then(|element| element.inline_layout_data.as_ref())
        .map(|data| data.emphasis_ranges.as_slice())
        .unwrap_or_default();
    stroke_text_with_data(
        scene,
        lines,
        doc,
        transform,
        scale,
        inline_root_id,
        cull_rect,
        text,
        annotations,
        ruby_placements,
        0,
        emphasis_colors,
        context,
    );
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn stroke_text_with_data<'a>(
    scene: &mut impl PaintScene,
    lines: impl Iterator<Item = Line<'a, TextBrush>>,
    doc: &BaseDocument,
    transform: Affine,
    scale: f64,
    inline_root_id: NodeId,
    cull_rect: Rect,
    text: &str,
    annotations: &[std::ops::Range<usize>],
    ruby_placements: &[RubyPlacement],
    ruby_line_index_offset: usize,
    emphasis_colors: &[(std::ops::Range<usize>, Color)],
    context: &mut DrawTextContext,
) {
    let DrawTextContext {
        stack,
        path_scratch,
        deco_boxes,
        glyph_batches,
        shadow_batches,
        win_ascent_ratios,
    } = context;
    // Which lines each decorating box's decoration covers. `text-decoration-inset` only applies
    // at the box's first and last fragment (CSS Text Decoration 4 2.3), so a decoration that
    // wraps has to know whether this line is one of them before it is drawn.
    let lines: Vec<Line<'a, TextBrush>> = lines.collect();
    // Each decorating box's fragments, in order: `(line index, inline start, inline end)`.
    // `text-decoration-inset` is measured along the whole decoration, so a fragment has to
    // know how far along it sits.
    let mut fragments: HashMap<NodeId, Vec<(usize, f64, f64)>> = HashMap::new();
    // The painter measures a box from its first glyph to its last, so the pre-pass does the
    // same: a trailing space is outside the decoration and must not count towards its length.
    for (index, line) in lines.iter().enumerate() {
        for item in line.items() {
            let PositionedLayoutItem::GlyphRun(glyph_run) = item else {
                continue;
            };
            let mut walk = doc.get_node(glyph_run.style().brush.id);
            while let Some(node) = walk {
                if let Some(styles) = node.primary_styles()
                    && !styles.get_text().text_decoration_line.is_empty()
                {
                    let (ink_start, ink_end) = ink_extent(&glyph_run, text);
                    let start = ink_start.unwrap_or_else(|| f64::from(glyph_run.offset()));
                    let end = ink_end
                        .unwrap_or_else(|| f64::from(glyph_run.offset() + glyph_run.advance()));
                    let list = fragments.entry(node.id).or_default();
                    match list.last_mut() {
                        Some((line, _, last_end)) if *line == index => {
                            *last_end = last_end.max(end);
                        }
                        _ => list.push((index, start, end)),
                    }
                }
                walk = node.parent.and_then(|parent| doc.get_node(parent));
            }
        }
    }

    stack.clear();
    path_scratch.clear();
    deco_boxes.clear();

    // Vertical writing modes: Parley positions glyphs in the inline root's own
    // axes (x = inline advance, y = block axis / baseline), which coincide with
    // physical space only for `horizontal-tb`. Map them in `draw_glyphs` below.
    #[cfg(feature = "writing-mode")]
    let vertical = vertical_text(doc, inline_root_id, scale);
    // Without the feature every inline root is horizontal, which `line_extent`
    // takes as its `None`.
    #[cfg(not(feature = "writing-mode"))]
    let vertical: Option<VerticalTextPaint> = None;
    // The laid-out text, so `text-orientation: mixed` can be decided per
    // character: glyphs carry only their glyph id, not their source character.
    #[cfg(feature = "writing-mode")]
    let layout_text = text;
    #[cfg(feature = "writing-mode")]
    let vo_map = CodePointMapData::<VerticalOrientation>::new();

    // Persistent stack mirroring the ancestor path (document root -> current run's
    // node) as we walk the runs. The `text-decoration-*` properties are *not*
    // inherited; instead a decoration set on an ancestor is propagated to the
    // descendant text it wraps. Rather than re-resolving styles for the whole
    // ancestor chain on every run, we cache each node's resolved values here and,
    // for each run, only resolve styles for the nodes newly descended into (popping
    // as we ascend). `path_scratch` is a reusable buffer for the run's node path.
    for (line_index, line) in lines.iter().enumerate() {
        let ruby_line_index = line_index + ruby_line_index_offset;
        // A line is a row of text in a horizontal writing mode and a whole
        // column of it in a vertical one, so a paragraph that is only partly on
        // screen otherwise hands the rasterizer every line it has 閳?and a long
        // vertical document, which is mostly off screen, is nearly all of them.
        // Glyphs can overhang their line box (italics, accents, a vertical
        // origin outside the em box), so cull with a line's worth of slack.
        let extent = line_extent(&line, vertical.as_ref());
        let slack = f64::from(line.metrics().line_height).max(1.0);
        // A decoration is as thick as `text-decoration-thickness` says and can be pushed away
        // from the baseline, so the ink of a line reaches past the line box: a 4em underline in
        // a 1em `overflow: hidden` box paints inside the box although the line itself sits
        // above it. Culling on the line box alone dropped those pixels entirely.
        let reach = slack + decoration_reach(doc, inline_root_id, scale);
        let extent = extent.inflate(reach, reach);
        if extent.x1 < cull_rect.x0
            || extent.x0 > cull_rect.x1
            || extent.y1 < cull_rect.y0
            || extent.y0 > cull_rect.y1
        {
            continue;
        }

        // Decorations accumulated for this line, keyed by decorating box, so each box is
        // painted once (spanning all its runs) using its own font 閳?matching Firefox, which
        // draws one decoration per box rather than one stepped segment per differently-sized
        // run. Clearing preserves the allocation for the next line and inline context.
        deco_boxes.clear();

        // Glyphs of this line, drawn once its decorations are in the scene.
        glyph_batches.clear();
        shadow_batches.clear();

        // Where the last ordinary character of this line sits along the inline axis: a ruby
        // annotation is drawn over it.
        let mut base_centre: Option<f64> = None;
        // An annotation is text the layout recorded as taking no room in the line: a `<rt>` element
    // or an emphasis mark, both of which are drawn over the character they belong to.
        let annotations = annotations;
    // `text-emphasis-color` paints the marks, which are shaped as annotation text and would
    // otherwise take the text's own colour.
        let emphasis_colors = emphasis_colors;

    for item in line.items() {
            if let PositionedLayoutItem::GlyphRun(glyph_run) = item {
                let run = glyph_run.run();
                let font = run.font();
                let font_size = run.font_size();
                let metrics = run.font_metrics();
                let style = glyph_run.style();
                let synthesis = run.synthesis();
                let glyph_xform = synthesis
                    .skew()
                    .map(|angle| Affine::skew(angle.to_radians().tan() as f64, 0.0));

                let css_font_size = font_size as f64 / scale;

                // Reconcile the stack with this run's ancestor path. Build the path
                // (inline root -> run node), keep the shared prefix already on the stack,
                // pop the rest, and resolve styles only for the newly-descended nodes.
                path_scratch.clear();
                let mut walk_id = Some(style.brush.id);
                while let Some(node_id) = walk_id {
                    path_scratch.push(node_id);
                    // Past the inline root as well: `text-decoration` propagates from every
                    // ancestor box to the text inside it, and a block nested in a decorated
                    // block is a line of its own (the corpus's propagation cases are exactly
                    // that). An inline root only says where the line's layout data lives.
                    walk_id = doc.get_node(node_id).and_then(|node| node.parent);
                }
                path_scratch.reverse();

                // A decoration does not reach into an atomic inline: `inline-block`,
                // `inline-flex` and their kin are laid out as boxes of their own, so only the
                // decorations from that box downwards apply to the text inside it.
                let boundary = path_scratch
                    .iter()
                    .rposition(|&node_id| {
                        doc.get_node(node_id)
                            .and_then(|node| node.primary_styles())
                            .is_some_and(|styles| {
                                let display = styles.clone_display();
                                display == Display::InlineBlock
                                    || display == Display::InlineFlex
                                    || display == Display::InlineGrid
                                    || display == Display::InlineTable
                            })
                    })
                    .unwrap_or(0);
                path_scratch.drain(..boundary);

                let shared = stack
                    .iter()
                    .zip(path_scratch.iter())
                    .take_while(|(entry, node_id)| entry.node_id == **node_id)
                    .count();
                stack.truncate(shared);
                for &node_id in &path_scratch[shared..] {
                    stack.push(resolve_decoration_entry(doc, node_id));
                }

                // The glyph colour comes from the run's own node (the stack top): `color`
                // inherits, so the innermost inline element already carries the right value.
                let mut text_color = glyph_run.style().brush.color.unwrap_or_else(|| {
                    stack.last().map(|e| e.text_color).unwrap_or(Color::BLACK)
                });
                if let Some(start) = glyph_run
                    .visual_clusters()
                    .next()
                    .map(|cluster| cluster.text_range().start)
                    && let Some((_, color)) = emphasis_colors
                        .iter()
                        .find(|(range, _)| range.start <= start && start < range.end)
                {
                    text_color = *color;
                }

                // `position: relative` shifts a box's painting without moving its layout, and
                // the shifts of nested boxes add up.
                let (rel_dx, rel_dy) = stack.iter().fold((0.0f64, 0.0f64), |(dx, dy), entry| {
                    (
                        dx + f64::from(entry.relative_offset.0),
                        dy + f64::from(entry.relative_offset.1),
                    )
                });
                let run_transform = if rel_dx == 0.0 && rel_dy == 0.0 {
                    transform
                } else {
                    transform * Affine::translate((rel_dx * scale, rel_dy * scale))
                };

                // The rotated run's central baseline comes from the font's
                // horizontal midpoint, matching Blink's `kCentral`; the
                // ideographic em box (`BASE.ideo`/`idtp`) describes upright
                // cells, not a horizontally shaped run.
                let central_baseline_offset = css_central_baseline_offset(font, font_size)
                    .unwrap_or((metrics.ascent - metrics.descent) / 2.0);

                let embolden = if FONT_EMBOLDEN_ENABLED {
                    let fs = font_size as f64 / scale;
                    kurbo::Vec2::new((0.015125 * fs).min(0.3), (0.0121 * fs).min(0.3))
                } else {
                    kurbo::Vec2::default()
                };

                // The inline extent this run covers, in Parley's layout coordinates.
                // Parley has already resolved vertical advances and spacing gaps, so the
                // vertical painter can use the same extent as the horizontal painter.
                let ruby_placement = glyph_run
                    .visual_clusters()
                    .next()
                    .and_then(|cluster| {
                        ruby_placement_for_range(
                            ruby_placements,
                            ruby_line_index,
                            cluster.text_range().start,
                        )
                    });
                let ruby_inline_offset = ruby_placement.map_or(0.0, |placement| placement.inline_offset);
                let ruby_block_offset = ruby_placement.map_or(0.0, |placement| placement.block_offset);
                let run_x0 = glyph_run.offset() as f64;
                let run_x1 = run_x0 + glyph_run.advance() as f64;

                // Map glyph positions from the inline root's axes onto physical
                // space for vertical writing modes (see the note at the top).
                #[cfg(feature = "writing-mode")]
                if let Some(vertical) = vertical {
                    // Upright glyphs are set on the line's central baseline (鎼?.2);
                    // sideways ones are rotated 90鎺?clockwise and keep the same
                    // axis. See the note on `vertical_text`.
                    let line_metrics = *line.metrics();
                    let line_centre =
                        (line_metrics.block_min_coord + line_metrics.block_max_coord) / 2.0;
                    let baseline = glyph_run.baseline();
                    let mut pen = glyph_run.offset();
                    let mut upright = Vec::new();
                    let mut rotated = Vec::new();

                    // Walk clusters rather than `positioned_glyphs`, because the
                    // orientation is decided per character and glyphs do not carry
                    // their source character. The clusters must be the *glyph
                    // run's* own: a line item is split into one glyph run per
                    // style, and `run` spans the whole item. Iterating the item's
                    // clusters here paints every character once per glyph run, and the
                    // pen advances for each of them, so the whole line's text repeats
                    // down the column (a page with nested inline spans and
                    // punctuation trimming produces several runs per item).
                    for cluster in glyph_run.visual_clusters() {
                        let cluster_char = layout_text
                            .get(cluster.text_range())
                            .and_then(|text| text.chars().next());
                        let sideways = match vertical.text_orientation {
                            TextOrientation::Upright => false,
                            TextOrientation::Sideways => true,
                            TextOrientation::Mixed => cluster_char.is_some_and(|c| {
                                vo_map.get(c) == VerticalOrientation::Rotated
                            }),
                        };
                        // Parley owns the spacing model. Keep glyph placement and
                        // the pen advancement on the same before/after contract
                        // as the horizontal painter instead of collapsing the
                        // two gaps into a trailing correction.
                        // A hanging punctuation cluster has a net advance of zero -
                        // its trimmed character advance became a negative margin -
                        // but the glyph itself is still shaped and its trim shift
                        // belongs in the painted position. Check the shaped advance,
                        // which is zero only for text whose advances were cleared
                        // (ruby annotations).
                        let cluster_has_spacing = cluster.shaped_advance() > 0.0;
                        let spacing_before = if cluster_has_spacing {
                            cluster.spacing_before()
                        } else {
                            0.0
                        };
                        let spacing_after = if cluster_has_spacing {
                            cluster.spacing_after()
                        } else {
                            0.0
                        };
                        pen += spacing_before;
                        for glyph in cluster.glyphs() {
                            let advance = glyph.advance;
                            // Parley resolves these from VORG/vmtx while preparing the
                            // vertical layout. The painter must not re-read the font
                            // tables: that is how the painted pen drifts from the
                            // advances used for line breaking and hit testing.
                            let (origin, step) = if sideways {
                                (0.0, advance)
                            } else {
                                (glyph.vertical_origin, glyph.vertical_advance)
                            };

                            let inline_pos = pen + ruby_inline_offset;
                            // Upright glyphs advance by their vertical advance
                            // (CSS Writing Modes 3 5.1.1) 閳?a Latin letter is
                            // about an em tall but only half an em wide, so
                            // advancing by its width would overlap the next one.
                            // A rotated glyph advances by its width, which the
                            // rotation turns into the step down the column.
                            pen += if sideways { advance } else { step };

                            // The axis is the line box's centre, not the run's own
                            // metrics: 鎼?.4 aligns every inline box in the line to
                            // the dominant (central) baseline. The run baseline
                            // already contains any `vertical-align` shift.
                            // Upright offsets remain in the font's physical axes;
                            // sideways offsets rotate with the horizontal run.
                            let centre = baseline
                                + if sideways { glyph.y } else { 0.0 }
                                + (line_centre - line_metrics.baseline)
                                + ruby_block_offset;
                            let block_pos = if vertical.block_axis_starts_at_right {
                                vertical.block_extent - centre
                            } else {
                                centre
                            };

                            let (x, y) = if sideways {
                                // Rotated 90鎺?clockwise, so the glyph's ascent points
                                // right and its descent left, and its baseline runs
                                // down the column at `x`.
                                //
                                // Which baseline the line aligns on is what 鎼?.2
                                // decides from `text-orientation`: the central
                                // baseline for `mixed` 閳?which rotates the
                                // horizontal-only scripts too 閳?and `upright`, and
                                // the alphabetic baseline for `sideways`, where the
                                // whole line is one rotated horizontal line and every
                                // glyph therefore shares one baseline whatever its
                                // size. `line_centre` and `line_metrics.baseline` are
                                // those two baselines of the line.
                                let x = match vertical.text_orientation {
                                    TextOrientation::Sideways => {
                                        block_pos - (line_metrics.baseline - line_centre)
                                    }
                                    TextOrientation::Mixed => {
                                        block_pos - central_baseline_offset
                                    }
                                    TextOrientation::Upright => block_pos,
                                };
                                let y = if vertical.inline_axis_needs_mirror {
                                    vertical.inline_extent - inline_pos - advance - glyph.x
                                } else {
                                    inline_pos + glyph.x
                                };
                                (x, y)
                            } else {
                                let x = block_pos - advance / 2.0 + glyph.x;
                                let y = if vertical.inline_axis_needs_mirror {
                                    vertical.inline_extent - inline_pos - step + origin
                                } else {
                                    inline_pos + origin
                                };
                                (x, y + glyph.y)
                            };

                            let target = if sideways { &mut rotated } else { &mut upright };
                            target.push(anyrender::Glyph {
                                id: glyph.id as _,
                                x,
                                y,
                            });
                        }
                        pen += spacing_after;
                    }

                    let normalized_coords: &[i16] = bytemuck::cast_slice(run.normalized_coords());
                    // Transparent text paints nothing: a colour glyph (an emoji) would
                    // otherwise draw itself whatever colour the page asked for.
                    if text_color.components[3] > 0.0 {
                        glyph_batches.push(GlyphBatch {
                            blur: 0.0,
                            font: font.clone(),
                            font_size,
                            normalized_coords: normalized_coords.to_vec(),
                            embolden,
                            color: text_color,
                            paint: anyrender::Paint::from(text_color),
                            transform: run_transform,
                            glyph_xform,
                            glyphs: upright,
                        });
                    }
                    if !rotated.is_empty() {
                        // `Affine * Affine` applies the right operand first, so the
                        // synthesis skew still acts in glyph space.
                        let turned = Affine::rotate(std::f64::consts::FRAC_PI_2)
                            * glyph_xform.unwrap_or(Affine::IDENTITY);
                        // Transparent text paints nothing: a colour glyph (an emoji) would
                        // otherwise draw itself whatever colour the page asked for.
                        if text_color.components[3] > 0.0 {
                            glyph_batches.push(GlyphBatch {
                                blur: 0.0,
                                font: font.clone(),
                                font_size,
                                normalized_coords: normalized_coords.to_vec(),
                                embolden,
                                color: text_color,
                            paint: anyrender::Paint::from(text_color),
                                transform,
                                glyph_xform: Some(turned),
                                glyphs: rotated,
                            });
                        }
                    }
                } else {
                    let glyphs = run_glyphs(
                        &glyph_run,
                        &annotations,
                        ruby_placements,
                        emphasis_colors,
                        ruby_line_index,
                        f64::from(metrics.ascent),
                        f64::from(glyph_run.baseline()),
                        &mut base_centre,
                    );
                    let normalized_coords: &[i16] = bytemuck::cast_slice(run.normalized_coords());

                    // `text-shadow`: the same glyphs drawn behind the text, offset and tinted.
                    // The first shadow of a list is painted last so that it ends up on top.
                    let shadows = stack
                        .last()
                        .map(|entry| entry.shadows.clone())
                        .unwrap_or_default();
                    for shadow in shadows.iter().rev() {
                        let offset = Affine::translate((shadow.dx * scale, shadow.dy * scale));
                        shadow_batches.push(GlyphBatch {
                            blur: shadow.blur * scale,
                            font: font.clone(),
                            font_size,
                            normalized_coords: normalized_coords.to_vec(),
                            embolden,
                            color: shadow.color,
                            paint: anyrender::Paint::from(shadow.color),
                            transform: run_transform * offset,
                            glyph_xform,
                            glyphs: glyphs.clone(),
                        });
                    }

                    // Transparent text paints nothing: a colour glyph (an emoji) would
                    // otherwise draw itself whatever colour the page asked for.
                    if text_color.components[3] > 0.0 {
                        glyph_batches.push(GlyphBatch {
                            blur: 0.0,
                            font: font.clone(),
                            font_size,
                            normalized_coords: normalized_coords.to_vec(),
                            embolden,
                            color: text_color,
                            paint: anyrender::Paint::from(text_color),
                            transform: run_transform,
                            glyph_xform,
                            glyphs,
                        });
                    }
                }
                #[cfg(not(feature = "writing-mode"))]
                {
                    let glyphs = run_glyphs(
                        &glyph_run,
                        &annotations,
                        ruby_placements,
                        emphasis_colors,
                        ruby_line_index,
                        f64::from(metrics.ascent),
                        f64::from(glyph_run.baseline()),
                        &mut base_centre,
                    );

                    let normalized_coords: &[i16] = bytemuck::cast_slice(run.normalized_coords());
                    // Transparent text paints nothing: a colour glyph (an emoji) would
                    // otherwise draw itself whatever colour the page asked for.
                    if text_color.components[3] > 0.0 {
                        glyph_batches.push(GlyphBatch {
                            blur: 0.0,
                            font: font.clone(),
                            font_size,
                            normalized_coords: normalized_coords.to_vec(),
                            embolden,
                            color: text_color,
                            paint: anyrender::Paint::from(text_color),
                            transform: run_transform,
                            glyph_xform,
                            glyphs: glyphs.collect(),
                        });
                    }
                }

                // Accumulate this run's contribution to each decorating box on its ancestor
                // path. The decoration is drawn once per box after the whole line has been
                // walked (see `flush_line_decorations`), so mixed font sizes within a box
                // produce a single straight line rather than one stepped segment per run.
                let geometry = DecorationRunGeometry {
                    baseline: glyph_run.baseline(),
                    ascent: metrics.ascent,
                    descent: metrics.descent,
                    em_descent: metrics.em_descent,
                    underline_offset: metrics.underline_offset,
                    underline_size: metrics.underline_size,
                    strikethrough_size: metrics.strikethrough_size,
                    font: font.clone(),
                    font_size,
                    css_font_size,
                };
                let run_node_id = style.brush.id;

                // A decoration runs from the box's first glyph to its last (CSS Text
                // Decoration 3 2), so spaces that only pad the box's edges are outside it while
                // the spaces between two words stay covered. L4 spells the trimmed set out as
                // `text-decoration-skip-spaces`, whose L3 default is this.
                let (ink_start, ink_end) = ink_extent(&glyph_run, layout_text);



                for entry in stack.iter() {
                    if entry.decoration.is_none() {
                        continue;
                    }
                    let idx = match deco_boxes.iter().position(|d| d.node_id == entry.node_id) {
                        Some(idx) => idx,
                        None => {
                            deco_boxes.push(LineDecoration {
                                node_id: entry.node_id,
                                deco: entry.decoration.clone().unwrap(),
                                min_x: f64::INFINITY,
                                max_x: f64::NEG_INFINITY,
                                first_ink_x: None,
                                last_ink_end: None,
                                own: None,
                                first: None,
                                offset: (
                                    stack.iter().map(|e| e.relative_offset.0).sum(),
                                    stack.iter().map(|e| e.relative_offset.1).sum(),
                                ),
                                shadows: stack
                                    .iter()
                                    .flat_map(|entry| entry.shadows.iter().copied())
                                    .collect(),
                            });
                            deco_boxes.len() - 1
                        }
                    };
                    let acc = &mut deco_boxes[idx];
                    acc.min_x = acc.min_x.min(run_x0);
                    acc.max_x = acc.max_x.max(run_x1);
                    if acc.first_ink_x.is_none()
                        && let Some(start) = ink_start
                    {
                        acc.first_ink_x = Some(start);
                    }
                    if let Some(end) = ink_end {
                        acc.last_ink_end = Some(end);
                    }
                    if acc.first.is_none() {
                        acc.first = Some(geometry.clone());
                    }
                    // A run whose innermost node is the box itself is the box's own text, so
                    // its font is the one Firefox positions and sizes the decoration with.
                    if entry.node_id == run_node_id {
                        acc.own = Some(geometry.clone());
                    }
                }
            }
        }

        // `text-shadow` sits under the decorations, which sit under the text.
        draw_glyph_batches(scene, shadow_batches.drain(..));

        flush_line_decorations(
            scene,
            transform,
            scale,
            deco_boxes,
            win_ascent_ratios,
            line.metrics(),
            vertical.as_ref(),
            line_index,
            &fragments,
        );

        // The line's text, over its decorations.
        draw_glyph_batches(scene, glyph_batches.drain(..));
    }
}

/// Paint the two pre-shaped rows selected for each inline-note fragment.
///
/// Note shaping is shared across every fragment. This only walks the selected clusters and
/// reuses their glyphs, applying Parley's normal spacing rules at each new row edge.
pub(crate) fn stroke_inline_notes(
    scene: &mut impl PaintScene,
    text_layout: &TextLayout,
    doc: &BaseDocument,
    transform: Affine,
    scale: f64,
    inline_root_id: NodeId,
    cull_rect: Rect,
    selection: &SelectionPaint,
    context: &mut DrawTextContext,
    lines: std::ops::Range<usize>,
) {
    #[cfg(feature = "writing-mode")]
    let vertical = vertical_text(doc, inline_root_id, scale);
    #[cfg(not(feature = "writing-mode"))]
    let vertical: Option<VerticalTextPaint> = None;

    if text_layout.inline_notes.is_empty() {
        return;
    }

    // A note belongs to the line its inline box sits in: a fragment that does not hold
    // that line must not paint the note into its own page.
    for line in text_layout
        .layout
        .lines()
        .skip(lines.start)
        .take(lines.end.saturating_sub(lines.start))
    {
        let justification_amount = line.justification_amount_per_opportunity();
        for item in line.items() {
            let PositionedLayoutItem::InlineBox(inline_box) = item else {
                continue;
            };
            if inline_box.kind != parley::InlineBoxKind::CustomInFlowCentered {
                continue;
            }
            let Some(Some(fragment)) = text_layout.inline_note_fragments.get(inline_box.index)
            else {
                continue;
            };
            let Some(source) = text_layout.inline_notes.get(fragment.source_index) else {
                continue;
            };
            let Some(segment) = source.segments.get(fragment.segment_index) else {
                continue;
            };
            let Some(source_line) = source.layout.get(segment.line_index) else {
                continue;
            };
            let mut note_vertical = vertical;
            if let (Some(vertical), Some(orientation)) =
                (note_vertical.as_mut(), source.vertical_text_orientation)
            {
                vertical.text_orientation = orientation;
            }
            let bounds = inline_note_box_extent(&inline_box, note_vertical.as_ref())
                .inflate(f64::from(segment.line_height), f64::from(segment.line_height));
            if bounds.x1 < cull_rect.x0
                || bounds.x0 > cull_rect.x1
                || bounds.y1 < cull_rect.y0
                || bounds.y0 > cull_rect.y1
            {
                continue;
            }

            let (first_row_fill, second_row_fill) =
                fragment.justification_fill_amounts(justification_amount);

            draw_inline_note_box_background(
                scene,
                source,
                fragment,
                &inline_box,
                doc,
                transform,
                vertical.as_ref(),
            );

            let rows = [
                (
                    &fragment.first_range,
                    &fragment.first_unit_range,
                    &fragment.first_shaped_clusters,
                    fragment.first_advance,
                    fragment.first_justification_opportunities,
                    first_row_fill,
                    0.0,
                    fragment.first_line,
                    fragment.first_line_height,
                    fragment.first_hanging_start,
                    fragment.first_hanging_end,
                    fragment.first_hanging_advance,
                    fragment.inline_start_edge,
                    fragment.inline_end_edge,
                    fragment.block_start_inset,
                ),
                (
                    &fragment.second_range,
                    &fragment.second_unit_range,
                    &fragment.second_shaped_clusters,
                    fragment.second_advance,
                    fragment.second_justification_opportunities,
                    second_row_fill,
                    fragment.first_line_height,
                    false,
                    fragment.second_line_height,
                    false,
                    fragment.second_hanging_end,
                    fragment.second_hanging_advance,
                    fragment.inline_start_edge,
                    fragment.inline_end_edge,
                    fragment.block_start_inset,
                ),
            ];
            for (
                range,
                unit_range,
                shaped_clusters,
                row_advance,
                row_justification_opportunities,
                row_fill_amount,
                block_offset,
                first_line,
                row_height,
                hanging_start,
                hanging_end,
                hanging_advance,
                inline_start_edge,
                inline_end_edge,
                block_start_inset,
            ) in rows
            {
                if range.is_empty() {
                    continue;
                }
                paint_inline_note_row(
                    scene,
                    source,
                    segment,
                    &source_line,
                    &segment.run_spans,
                    range,
                    unit_range,
                    shaped_clusters,
                    first_line,
                    &inline_box,
                    row_advance,
                    row_justification_opportunities,
                    row_fill_amount,
                    justification_amount,
                    block_offset,
                    row_height,
                    hanging_start,
                    hanging_end,
                    hanging_advance,
                    inline_start_edge,
                    inline_end_edge,
                    block_start_inset,
                    doc,
                    transform,
                    scale,
                    note_vertical.as_ref(),
                    selection,
                    context,
                );
            }
        }
    }
}

/// Paint the shared interline-note stream.
///
/// The notes are ordinary Parley lines whose block positions were shifted into
/// the body's interlinear slots. Painting therefore goes through the same text
/// path as body text: the same shaping, spacing, bidi, justification and
/// `hanging-punctuation` state are used without a second line-breaking model.
pub(crate) fn stroke_interline_notes(
    scene: &mut impl PaintScene,
    text_layout: &TextLayout,
    doc: &BaseDocument,
    transform: Affine,
    scale: f64,
    inline_root_id: NodeId,
    cull_rect: Rect,
    selection: &SelectionPaint,
    context: &mut DrawTextContext,
) {
    let Some(stream) = text_layout.interline.as_ref() else {
        return;
    };

    #[cfg(feature = "writing-mode")]
    let vertical = vertical_text(doc, inline_root_id, scale);
    #[cfg(not(feature = "writing-mode"))]
    let vertical: Option<VerticalTextPaint> = None;

    draw_inline_backgrounds(
        scene,
        stream.layout.lines(),
        doc,
        transform,
        inline_root_id,
        vertical.as_ref(),
    );
    for source in &stream.sources {
        if !source.active {
            continue;
        }
        for &range in selection.ranges(source.node_id) {
            let start = source.text_range.start + range.start;
            let end = source.text_range.start + range.end;
            if start < end && end <= source.text_range.end && end <= stream.text.len() {
                draw_text_selection(
                    scene,
                    selection,
                    &stream.layout,
                    transform,
                    SelectionRange { start, end, ..range },
                    vertical.as_ref(),
                    0..stream.layout.len(),
                );
            }
        }
    }
    stroke_text_with_data(
        scene,
        stream.layout.lines(),
        doc,
        transform,
        scale,
        inline_root_id,
        cull_rect,
        &stream.text,
        &stream.ruby_ranges,
        &stream.ruby_placements,
        0,
        &stream.emphasis_ranges,
        context,
    );
}

/// The translation from a margin note's continuous coordinates to one page
/// fragment, in device pixels along the page's block axis.
#[allow(clippy::too_many_arguments)]
pub(crate) fn margin_note_fragment_shift(
    group: &MarginNoteGroup,
    fragment: &MarginNotePageFragment,
    doc: &BaseDocument,
    note_transform: Affine,
    box_transform: Affine,
    scale: f64,
    inline_root_id: NodeId,
) -> Vec2 {
    #[cfg(feature = "writing-mode")]
    let vertical = vertical_text(doc, inline_root_id, scale);
    #[cfg(not(feature = "writing-mode"))]
    let vertical: Option<VerticalTextPaint> = None;
    let Some(first_line) = group.layout.get(fragment.line_start) else {
        return Vec2::ZERO;
    };
    let content_box = fragment.content_box;
    let expected = box_transform.transform_rect_bbox(Rect::new(
        f64::from(content_box.left),
        f64::from(content_box.top),
        f64::from(content_box.right),
        f64::from(content_box.bottom),
    ));
    let block_start = f64::from(first_line.metrics().block_min_coord);
    match vertical.as_ref() {
        Some(vertical) if vertical.block_axis_starts_at_right => {
            let current = (note_transform
                * Point::new(f64::from(vertical.block_extent) - block_start, 0.0))
            .x;
            Vec2::new(expected.x1 - current, 0.0)
        }
        Some(_) => {
            let current = (note_transform * Point::new(block_start, 0.0)).x;
            Vec2::new(expected.x0 - current, 0.0)
        }
        None => {
            let current = (note_transform * Point::new(0.0, block_start)).y;
            Vec2::new(0.0, expected.y0 - current)
        }
    }
}

pub(crate) fn stroke_margin_note_group(
    scene: &mut impl PaintScene,
    group: &blitz_dom::node::MarginNoteGroup,
    fragment: Option<&MarginNotePageFragment>,
    doc: &BaseDocument,
    transform: Affine,
    box_transform: Affine,
    scale: f64,
    inline_root_id: NodeId,
    screen_cull_rect: Rect,
    selection: &SelectionPaint,
    context: &mut DrawTextContext,
) {
    let Some(styles) = doc
        .get_node(group.node_id)
        .and_then(|node| node.primary_styles())
    else {
        return;
    };
    let current_color = styles.clone_color();
    let background = styles
        .get_background()
        .background_color
        .resolve_to_absolute(&current_color)
        .as_srgb_color();
    let border = styles.get_border();
    let padding_box = fragment.map_or(group.padding_box, |fragment| fragment.padding_box);
    let border_box = fragment.map_or(group.border_box, |fragment| fragment.border_box);
    let line_start = fragment.map_or(0, |fragment| fragment.line_start);
    let line_end = fragment.map_or(group.layout.len(), |fragment| fragment.line_end);
    let local_border = Rect::new(
        f64::from(border_box.left),
        f64::from(border_box.top),
        f64::from(border_box.right),
        f64::from(border_box.bottom),
    );
    if background.components[3] > 0.0 {
        scene.fill(
            Fill::NonZero,
            box_transform,
            background,
            None,
            &local_border,
        );
    }

    let widths = [
        (border_box.top - padding_box.top).max(0.0),
        (border_box.right - padding_box.right).max(0.0),
        (border_box.bottom - padding_box.bottom).max(0.0),
        (border_box.left - padding_box.left).max(0.0),
    ];
    let resolve = |color: &style::values::computed::Color| {
        color.resolve_to_absolute(&current_color).as_srgb_color()
    };
    draw_inline_note_border_side(
        scene,
        box_transform,
        border.border_top_style,
        resolve(&border.border_top_color),
        NoteBorderSide::Top,
        widths[0],
        Rect::new(
            local_border.x0,
            local_border.y0,
            local_border.x1,
            local_border.y0 + f64::from(widths[0]),
        ),
    );
    draw_inline_note_border_side(
        scene,
        box_transform,
        border.border_right_style,
        resolve(&border.border_right_color),
        NoteBorderSide::Right,
        widths[1],
        Rect::new(
            local_border.x1 - f64::from(widths[1]),
            local_border.y0,
            local_border.x1,
            local_border.y1,
        ),
    );
    draw_inline_note_border_side(
        scene,
        box_transform,
        border.border_bottom_style,
        resolve(&border.border_bottom_color),
        NoteBorderSide::Bottom,
        widths[2],
        Rect::new(
            local_border.x0,
            local_border.y1 - f64::from(widths[2]),
            local_border.x1,
            local_border.y1,
        ),
    );
    draw_inline_note_border_side(
        scene,
        box_transform,
        border.border_left_style,
        resolve(&border.border_left_color),
        NoteBorderSide::Left,
        widths[3],
        Rect::new(
            local_border.x0,
            local_border.y0,
            local_border.x0 + f64::from(widths[3]),
            local_border.y1,
        ),
    );

    #[cfg(feature = "writing-mode")]
    let vertical = vertical_text(doc, inline_root_id, scale);
    #[cfg(not(feature = "writing-mode"))]
    let vertical: Option<VerticalTextPaint> = None;

    let mut text_transform = transform;
    if let Some(fragment) = fragment {
        let shift = margin_note_fragment_shift(
            group,
            fragment,
            doc,
            transform,
            box_transform,
            scale,
            inline_root_id,
        );
        text_transform = Affine::translate(shift) * text_transform;
    }

    draw_inline_backgrounds(
        scene,
        group
            .layout
            .lines()
            .skip(line_start)
            .take(line_end.saturating_sub(line_start)),
        doc,
        text_transform,
        inline_root_id,
        vertical.as_ref(),
    );
    // `line_extent` and the glyph batches both work in the physical axes
    // `vertical_transform` has already mapped the line onto, so the screen clip
    // maps back through the note transform alone.
    let cull_rect = if transform.determinant().abs() < f64::EPSILON {
        Rect::new(
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
            f64::INFINITY,
            f64::INFINITY,
        )
    } else {
        text_transform
            .inverse()
            .transform_rect_bbox(screen_cull_rect)
    };
    for &range in selection.ranges(group.node_id) {
        if range.start < range.end && range.end <= group.text.len() {
            draw_text_selection(
                scene,
                selection,
                &group.layout,
                text_transform,
                range,
                vertical.as_ref(),
                line_start..line_end,
            );
        }
    }
    stroke_text_with_data(
        scene,
        group
            .layout
            .lines()
            .skip(line_start)
            .take(line_end.saturating_sub(line_start)),
        doc,
        text_transform,
        scale,
        inline_root_id,
        cull_rect,
        &group.text,
        &group.ruby_ranges,
        &group.ruby_placements,
        line_start,
        &group.emphasis_ranges,
        context,
    );
}

fn draw_inline_note_box_background(
    scene: &mut impl PaintScene,
    source: &InlineNoteSource,
    fragment: &InlineNoteFragment,
    inline_box: &parley::layout::PositionedInlineBox,
    doc: &BaseDocument,
    transform: Affine,
    vertical: Option<&VerticalTextPaint>,
) {
    let Some(styles) = doc
        .get_node(source.node_id)
        .and_then(|node| node.primary_styles())
    else {
        return;
    };
    let current_color = styles.clone_color();
    let background_color = styles
        .get_background()
        .background_color
        .resolve_to_absolute(&current_color)
        .as_srgb_color();
    let edges = source.box_edges;
    let include_start = edges.clone_decoration || fragment.first_fragment;
    let include_end = edges.clone_decoration || fragment.last_fragment;
    let margin_left = if include_start && !source.layout.is_rtl() {
        edges.margin.left
    } else if include_end && source.layout.is_rtl() {
        edges.margin.left
    } else {
        0.0
    };
    let margin_right = if include_end && !source.layout.is_rtl() {
        edges.margin.right
    } else if include_start && source.layout.is_rtl() {
        edges.margin.right
    } else {
        0.0
    };
    let block_start_margin = edges.margin.top;
    let block_end_margin = edges.margin.bottom;
    let inline_start = inline_box.x + margin_left;
    let inline_end = inline_box.x + inline_box.width - margin_right;
    let block_start = inline_box.y + block_start_margin;
    let block_end = inline_box.y + inline_box.height - block_end_margin;
    let rect = Rect::new(
        f64::from(inline_start.min(inline_end)),
        f64::from(block_start),
        f64::from(inline_start.max(inline_end)),
        f64::from(block_end),
    );
    #[cfg(feature = "writing-mode")]
    let background_transform = vertical
        .map(|vertical| transform * vertical_transform(vertical))
        .unwrap_or(transform);
    #[cfg(not(feature = "writing-mode"))]
    let background_transform = transform;
    if background_color != Color::TRANSPARENT {
        scene.fill(
            Fill::NonZero,
            background_transform,
            background_color,
            None,
            &rect,
        );
    }

    let border = styles.get_border();
    let (left_style, left_color, right_style, right_color, top_style, top_color, bottom_style, bottom_color) =
        if let Some(vertical) = vertical {
            let (block_start_style, block_start_color, block_end_style, block_end_color) =
                if vertical.block_axis_starts_at_right {
                    (
                        border.border_right_style,
                        &border.border_right_color,
                        border.border_left_style,
                        &border.border_left_color,
                    )
                } else {
                    (
                        border.border_left_style,
                        &border.border_left_color,
                        border.border_right_style,
                        &border.border_right_color,
                    )
                };
            (
                border.border_top_style,
                &border.border_top_color,
                border.border_bottom_style,
                &border.border_bottom_color,
                block_start_style,
                block_start_color,
                block_end_style,
                block_end_color,
            )
        } else {
            (
                border.border_left_style,
                &border.border_left_color,
                border.border_right_style,
                &border.border_right_color,
                border.border_top_style,
                &border.border_top_color,
                border.border_bottom_style,
                &border.border_bottom_color,
            )
        };
    let x0 = rect.x0 as f32;
    let x1 = rect.x1 as f32;
    let y0 = rect.y0 as f32;
    let y1 = rect.y1 as f32;
    let edges = source.box_edges;
    let include_start = edges.clone_decoration || fragment.first_fragment;
    let include_end = edges.clone_decoration || fragment.last_fragment;
    let left_width = if source.layout.is_rtl() {
        if include_end { edges.border.left } else { 0.0 }
    } else if include_start {
        edges.border.left
    } else {
        0.0
    };
    let right_width = if source.layout.is_rtl() {
        if include_start { edges.border.right } else { 0.0 }
    } else if include_end {
        edges.border.right
    } else {
        0.0
    };
    let resolve_color = |color: &style::values::computed::Color| {
        color.resolve_to_absolute(&current_color).as_srgb_color()
    };
    draw_inline_note_border_side(
        scene,
        background_transform,
        left_style,
        resolve_color(left_color),
        NoteBorderSide::Left,
        left_width,
        Rect::new(f64::from(x0), f64::from(y0), f64::from(x0 + left_width), f64::from(y1)),
    );
    draw_inline_note_border_side(
        scene,
        background_transform,
        right_style,
        resolve_color(right_color),
        NoteBorderSide::Right,
        right_width,
        Rect::new(f64::from(x1 - right_width), f64::from(y0), f64::from(x1), f64::from(y1)),
    );
    draw_inline_note_border_side(
        scene,
        background_transform,
        top_style,
        resolve_color(top_color),
        NoteBorderSide::Top,
        edges.border.top,
        Rect::new(
            f64::from(x0),
            f64::from(y0),
            f64::from(x1),
            f64::from(y0 + edges.border.top),
        ),
    );
    draw_inline_note_border_side(
        scene,
        background_transform,
        bottom_style,
        resolve_color(bottom_color),
        NoteBorderSide::Bottom,
        edges.border.bottom,
        Rect::new(
            f64::from(x0),
            f64::from(y1 - edges.border.bottom),
            f64::from(x1),
            f64::from(y1),
        ),
    );
}

#[derive(Clone, Copy)]
enum NoteBorderSide {
    Left,
    Right,
    Top,
    Bottom,
}

fn draw_inline_note_border_side(
    scene: &mut impl PaintScene,
    transform: Affine,
    style: style::values::computed::BorderStyle,
    color: Color,
    side: NoteBorderSide,
    width: f32,
    rect: Rect,
) {
    use style::values::computed::BorderStyle;
    use crate::kurbo_css::Edge;

    if width <= 0.0 || color.components[3] == 0.0 {
        return;
    }
    if matches!(style, BorderStyle::None | BorderStyle::Hidden) {
        return;
    }
    let edge = match side {
        NoteBorderSide::Top => Edge::Top,
        NoteBorderSide::Right => Edge::Right,
        NoteBorderSide::Bottom => Edge::Bottom,
        NoteBorderSide::Left => Edge::Left,
    };
    if matches!(style, BorderStyle::Inset | BorderStyle::Outset) {
        let color = crate::render::border::beveled_edge_color(
            color,
            edge,
            style == BorderStyle::Inset,
        );
        scene.fill(Fill::NonZero, transform, color, None, &rect);
        return;
    }
    if matches!(style, BorderStyle::Groove | BorderStyle::Ridge) {
        let (outer, inner) = crate::render::border::grooved_edge_colors(
            color,
            edge,
            style == BorderStyle::Ridge,
        );
        match side {
            NoteBorderSide::Top => {
                let mid = (rect.y0 + rect.y1) * 0.5;
                let outer_rect = Rect::new(rect.x0, rect.y0, rect.x1, mid);
                let inner_rect = Rect::new(rect.x0, mid, rect.x1, rect.y1);
                scene.fill(Fill::NonZero, transform, outer, None, &outer_rect);
                scene.fill(Fill::NonZero, transform, inner, None, &inner_rect);
            }
            NoteBorderSide::Right => {
                let mid = (rect.x0 + rect.x1) * 0.5;
                let inner_rect = Rect::new(rect.x0, rect.y0, mid, rect.y1);
                let outer_rect = Rect::new(mid, rect.y0, rect.x1, rect.y1);
                scene.fill(Fill::NonZero, transform, outer, None, &outer_rect);
                scene.fill(Fill::NonZero, transform, inner, None, &inner_rect);
            }
            NoteBorderSide::Bottom => {
                let mid = (rect.y0 + rect.y1) * 0.5;
                let inner_rect = Rect::new(rect.x0, rect.y0, rect.x1, mid);
                let outer_rect = Rect::new(rect.x0, mid, rect.x1, rect.y1);
                scene.fill(Fill::NonZero, transform, outer, None, &outer_rect);
                scene.fill(Fill::NonZero, transform, inner, None, &inner_rect);
            }
            NoteBorderSide::Left => {
                let mid = (rect.x0 + rect.x1) * 0.5;
                let outer_rect = Rect::new(rect.x0, rect.y0, mid, rect.y1);
                let inner_rect = Rect::new(mid, rect.y0, rect.x1, rect.y1);
                scene.fill(Fill::NonZero, transform, outer, None, &outer_rect);
                scene.fill(Fill::NonZero, transform, inner, None, &inner_rect);
            }
        }
        return;
    }
    if !matches!(style, BorderStyle::Dotted | BorderStyle::Dashed | BorderStyle::Double) {
        scene.fill(Fill::NonZero, transform, color, None, &rect);
        return;
    }

    let (start, end, horizontal) = match side {
        NoteBorderSide::Top => (
            kurbo::Point::new(rect.x0, (rect.y0 + rect.y1) * 0.5),
            kurbo::Point::new(rect.x1, (rect.y0 + rect.y1) * 0.5),
            true,
        ),
        NoteBorderSide::Right => (
            kurbo::Point::new((rect.x0 + rect.x1) * 0.5, rect.y0),
            kurbo::Point::new((rect.x0 + rect.x1) * 0.5, rect.y1),
            false,
        ),
        NoteBorderSide::Bottom => (
            kurbo::Point::new(rect.x0, (rect.y0 + rect.y1) * 0.5),
            kurbo::Point::new(rect.x1, (rect.y0 + rect.y1) * 0.5),
            true,
        ),
        NoteBorderSide::Left => (
            kurbo::Point::new((rect.x0 + rect.x1) * 0.5, rect.y0),
            kurbo::Point::new((rect.x0 + rect.x1) * 0.5, rect.y1),
            false,
        ),
    };
    let length = if horizontal {
        rect.width()
    } else {
        rect.height()
    };
    if length <= 0.0 {
        return;
    }

    match style {
        BorderStyle::Double if width >= 3.0 => {
            let stroke_width = f64::from(width / 3.0);
            let shift = f64::from(width / 3.0);
            for sign in [-1.0, 1.0] {
                let offset = sign * shift;
                let (p0, p1) = if horizontal {
                    (
                        kurbo::Point::new(start.x, start.y + offset),
                        kurbo::Point::new(end.x, end.y + offset),
                    )
                } else {
                    (
                        kurbo::Point::new(start.x + offset, start.y),
                        kurbo::Point::new(end.x + offset, end.y),
                    )
                };
                let stroke = Stroke::new(stroke_width).with_caps(Cap::Butt);
                scene.stroke(&stroke, transform, color, None, &kurbo::Line::new(p0, p1));
            }
        }
        BorderStyle::Double => {
            scene.fill(Fill::NonZero, transform, color, None, &rect);
        }
        BorderStyle::Dashed => {
            let dash_ratio = if width >= 3.0 { 2.0 } else { 3.0 };
            let gap_ratio = if width >= 3.0 { 1.0 } else { 2.0 };
            let dash0 = f64::from(width) * dash_ratio;
            let gap0 = f64::from(width) * gap_ratio;
            let count = ((length + gap0) / (dash0 + gap0)).round().max(1.0);
            let ratio = dash_ratio / gap_ratio;
            let gap = length / (count * ratio + count - 1.0);
            let dash = ratio * gap;
            let stroke = Stroke::new(f64::from(width))
                .with_caps(Cap::Butt)
                .with_dashes(0.0, [dash, gap]);
            scene.stroke(&stroke, transform, color, None, &kurbo::Line::new(start, end));
        }
        BorderStyle::Dotted => {
            let radius = f64::from(width) * 0.5;
            let step = f64::from(width) * 2.0;
            let mut position = radius;
            while position <= length - radius {
                let point = if horizontal {
                    kurbo::Point::new(start.x + position, start.y)
                } else {
                    kurbo::Point::new(start.x, start.y + position)
                };
                let circle = Circle::new(point, radius);
                scene.fill(Fill::NonZero, transform, color, None, &circle);
                position += step;
            }
        }
        _ => scene.fill(Fill::NonZero, transform, color, None, &rect),
    }
}

fn inline_note_box_extent(
    inline_box: &parley::layout::PositionedInlineBox,
    vertical: Option<&VerticalTextPaint>,
) -> Rect {
    let (inline_start, inline_end) = (inline_box.x, inline_box.x + inline_box.width);
    let (block_start, block_end) = (inline_box.y, inline_box.y + inline_box.height);
    let Some(vertical) = vertical else {
        return Rect::new(
            f64::from(inline_start),
            f64::from(block_start),
            f64::from(inline_end),
            f64::from(block_end),
        );
    };

    let block_x = |block: f32| {
        if vertical.block_axis_starts_at_right {
            vertical.block_extent - block
        } else {
            block
        }
    };
    let inline_y = |inline: f32| {
        if vertical.inline_axis_needs_mirror {
            vertical.inline_extent - inline
        } else {
            inline
        }
    };
    let x0 = block_x(block_start);
    let x1 = block_x(block_end);
    let y0 = inline_y(inline_start);
    let y1 = inline_y(inline_end);
    Rect::new(
        f64::from(x0.min(x1)),
        f64::from(y0.min(y1)),
        f64::from(x0.max(x1)),
        f64::from(y0.max(y1)),
    )
}

#[allow(clippy::too_many_arguments)]
fn paint_inline_note_row(
    scene: &mut impl PaintScene,
    source: &InlineNoteSource,
    segment: &blitz_dom::node::InlineNoteSegment,
    source_line: &Line<'_, TextBrush>,
    run_spans: &[blitz_dom::node::InlineNoteRunSpan],
    text_range: &std::ops::Range<usize>,
    unit_range: &std::ops::Range<usize>,
    shaped_range: &std::ops::Range<u32>,
    first_line: bool,
    inline_box: &parley::layout::PositionedInlineBox,
    row_advance: f32,
    row_justification_opportunities: u32,
    row_fill_amount: f32,
    justification_amount: f32,
    row_block_offset: f32,
    row_height: f32,
    hanging_start: bool,
    hanging_end: bool,
    hanging_advance: f32,
    inline_start_edge: f32,
    inline_end_edge: f32,
    block_start_inset: f32,
    doc: &BaseDocument,
    transform: Affine,
    scale: f64,
    vertical: Option<&VerticalTextPaint>,
    selection: &SelectionPaint,
    context: &mut DrawTextContext,
) {
    context.glyph_batches.clear();
    context.shadow_batches.clear();
    context.deco_boxes.clear();
    context.stack.clear();
    context.path_scratch.clear();
    let mut selection_rects = Vec::new();
    let ranges = selection.ranges(source.node_id);

    let row_justification_amount = justification_amount + row_fill_amount;
    let row_advance =
        row_advance + row_justification_opportunities as f32 * row_justification_amount;

    let content_width = (inline_box.width - inline_start_edge - inline_end_edge).max(0.0);
    let inline_origin = if source.layout.is_rtl() {
        inline_box.x + inline_end_edge + (content_width - row_advance).max(0.0)
            - hanging_advance
    } else {
        inline_box.x + inline_start_edge
    };
    let block_origin = inline_box.y
        + row_block_offset
        + block_start_inset
        - source_line.metrics().block_min_coord;
    let metrics = *source_line.metrics();
    let relative_line_centre =
        (metrics.block_min_coord + metrics.block_max_coord) * 0.5 - metrics.block_min_coord;
    let relative_baseline = metrics.baseline - metrics.block_min_coord;
    let mut row_pen = 0.0f32;
    let mut base_centre = None;
    #[cfg(feature = "writing-mode")]
    let vo_map = CodePointMapData::<VerticalOrientation>::new();

    let first_run = run_spans.partition_point(|span| span.text_range.end <= text_range.start);
    let mut selected_run_indices: Vec<_> = run_spans[first_run..]
        .iter()
        .take_while(|span| span.text_range.start < text_range.end)
        .map(|span| span.item_index)
        .collect();
    selected_run_indices.sort_unstable();
    selected_run_indices.dedup();
    let mut inline_box_units = Vec::new();
    if segment.units[unit_range.clone()]
        .iter()
        .any(|unit| unit.inline_box_index.is_some())
    {
        inline_box_units.extend(
            unit_range
                .clone()
                .filter(|index| segment.units[*index].inline_box_index.is_some()),
        );
        inline_box_units.sort_unstable_by_key(|index| segment.units[*index].visual_order_index);
    }
    let mut inline_box_cursor = 0;
    for item_index in selected_run_indices {
        while inline_box_cursor < inline_box_units.len()
            && segment.units[inline_box_units[inline_box_cursor]].line_item_index < item_index
        {
            row_pen += segment.units[inline_box_units[inline_box_cursor]].advance;
            inline_box_cursor += 1;
        }
        for item in source_line.items_for_text_item(item_index, shaped_range.clone()) {
            let PositionedLayoutItem::GlyphRun(glyph_run) = item else {
                continue;
            };
        let run = glyph_run.run();
        let font = run.font();
        let font_size = run.font_size();
        let run_metrics = run.font_metrics();
        let node_id = glyph_run.style().brush.id;
        let glyph_xform = run
            .synthesis()
            .skew()
            .map(|angle| Affine::skew(angle.to_radians().tan() as f64, 0.0));
        let mut upright = Vec::new();
        let mut rotated = Vec::new();
        let central_baseline_offset = css_central_baseline_offset(font, font_size)
            .unwrap_or((run_metrics.ascent - run_metrics.descent) / 2.0);
        let mut selected_start = usize::MAX;
        let mut selected_end = 0usize;
        let mut run_ink_start = None;
        let mut run_ink_end = None;
        let mut run_hanging_extra = 0.0f32;
        let mut run_hanging_start_extra = 0.0f32;
        let run_inline_start = row_pen;

        for cluster in glyph_run.visual_clusters() {
            let cluster_range = cluster.text_range();
            let shaped_range_for_cluster = cluster.shaped_clusters_range();
            if cluster_range.start < text_range.start
                || cluster_range.end > text_range.end
                || !shaped_range.contains(&shaped_range_for_cluster.start)
            {
                continue;
            }
            selected_start = selected_start.min(cluster_range.start);
            selected_end = selected_end.max(cluster_range.end);

            let has_shape = cluster.shaped_advance() > 0.0;
            let old_before = if has_shape { cluster.spacing_before() } else { 0.0 };
            let cluster_hanging_start = hanging_start
                && cluster_range.start == text_range.start
                && cluster.first_hanging_at_line_start();
            let cluster_hanging_end = hanging_end
                && cluster_range.end == text_range.end
                && (cluster.force_hanging_at_line_end()
                    || cluster.allow_hanging_at_line_end()
                    || cluster.last_hanging_at_line_end());
            let hanging_for_paint = source.layout.is_rtl();
            let (new_before, _) = if has_shape {
                cluster.spacing_gaps_with_note_line_range_and_hanging(
                    shaped_range.start,
                    shaped_range.end,
                    first_line,
                    true,
                    true,
                    cluster_hanging_start,
                    cluster_hanging_end,
                    hanging_for_paint,
                )
            } else {
                (0.0, 0.0)
            };
            let base_advance = cluster.advance_with_note_line_range_and_hanging(
                shaped_range.start,
                shaped_range.end,
                first_line,
                true,
                true,
                cluster_hanging_start,
                cluster_hanging_end,
                hanging_for_paint,
            );
            let cluster_justification = if justification_amount > 0.0
                && (cluster_range.end < text_range.end || !cluster.is_word_separator())
                && !cluster_hanging_start
                && !cluster_hanging_end
                && cluster.is_justification_opportunity()
            {
                row_justification_amount
            } else {
                0.0
            };
            let advance = base_advance + cluster_justification;
            let un_hung_advance = if cluster_hanging_start || cluster_hanging_end {
                cluster.advance_with_note_line_range(
                    shaped_range.start,
                    shaped_range.end,
                    first_line,
                    true,
                    true,
                ) + cluster_justification
            } else {
                advance
            };
            let hanging_extra = (un_hung_advance - advance).max(0.0);
            if cluster_hanging_start {
                run_hanging_start_extra += hanging_extra;
            }
            if cluster_hanging_end {
                run_hanging_extra += hanging_extra;
            }
            let cluster_origin = row_pen;
            let mut selected = ranges
                .iter()
                .filter(|range| {
                    cluster_range.start < range.end && range.start < cluster_range.end
                })
                .peekable();
            if selected.peek().is_some() {
                let inline_start = inline_origin + cluster_origin + new_before - old_before;
                let inline_end = inline_start + un_hung_advance;
                let block_start = inline_box.y + row_block_offset + block_start_inset;
                let block_end = block_start + row_height;
                let band = Rect::new(
                    f64::from(inline_start),
                    f64::from(block_start),
                    f64::from(inline_end),
                    f64::from(block_end),
                );
                let edge = |toward_high| SelectionEdge {
                    inline: if toward_high { band.x1 } else { band.x0 },
                    toward_high,
                };
                let rtl = cluster.is_rtl();
                let mut edges = [None, None];
                for range in selected {
                    if range.first && cluster_range.contains(&range.start) {
                        edges[0] = Some(edge(rtl));
                    }
                    if range.last && cluster_range.contains(&(range.end - 1)) {
                        edges[1] = Some(edge(!rtl));
                    }
                }
                selection_rects.push((band, edges));
            }
            let is_annotation = source.ruby_ranges.iter().any(|annotation| {
                annotation.start <= cluster_range.start && cluster_range.end <= annotation.end
            });
            let is_ruby = source.ruby_pairs.iter().any(|pair| {
                pair.annotation_range.start <= cluster_range.start
                    && cluster_range.start < pair.annotation_range.end
            });
            let ruby_placement = ruby_placement_for_range(
                &source.ruby_placements,
                segment.line_index,
                cluster_range.start,
            );

            if let Some(vertical) = vertical {
                let cluster_char = source
                    .text
                    .get(cluster_range.clone())
                    .and_then(|text| text.chars().next());
                let sideways = match vertical.text_orientation {
                    TextOrientation::Upright => false,
                    TextOrientation::Sideways => true,
                    TextOrientation::Mixed => cluster_char.is_some_and(|character| {
                        vo_map.get(character) == VerticalOrientation::Rotated
                    }),
                };
                let mut glyph_pen = cluster_origin + new_before;
                for glyph in cluster.glyphs() {
                    let glyph_advance = glyph.advance;
                    let (origin, step) = if sideways {
                        (0.0, glyph_advance)
                    } else {
                        (glyph.vertical_origin, glyph.vertical_advance)
                    };
                    let inline_pos = inline_origin
                        + glyph_pen
                        + ruby_placement.map_or(0.0, |placement| placement.inline_offset);
                    glyph_pen += if sideways { glyph_advance } else { step };

                    let centre = block_origin
                        + relative_baseline
                        + if sideways { glyph.y } else { 0.0 }
                        + (relative_line_centre - relative_baseline)
                        + ruby_placement.map_or(0.0, |placement| placement.block_offset);
                    let block_pos = if vertical.block_axis_starts_at_right {
                        vertical.block_extent - centre
                    } else {
                        centre
                    };
                    let (x, y) = if sideways {
                        let x = match vertical.text_orientation {
                            TextOrientation::Sideways => {
                                block_pos - (relative_baseline - relative_line_centre)
                            }
                            TextOrientation::Mixed => {
                                block_pos - central_baseline_offset
                            }
                            TextOrientation::Upright => block_pos,
                        };
                        let y = if vertical.inline_axis_needs_mirror {
                            vertical.inline_extent - inline_pos - glyph_advance - glyph.x
                        } else {
                            inline_pos + glyph.x
                        };
                        (x, y)
                    } else {
                        let x = block_pos - glyph_advance / 2.0 + glyph.x;
                        let y = if vertical.inline_axis_needs_mirror {
                            vertical.inline_extent - inline_pos - step + origin
                        } else {
                            inline_pos + origin
                        };
                        (x, y + glyph.y)
                    };
                    let target = if sideways { &mut rotated } else { &mut upright };
                    target.push(anyrender::Glyph {
                        id: glyph.id as _,
                        x,
                        y,
                    });
                }
            } else if is_annotation {
                if let Some(placement) = ruby_placement {
                    for glyph in cluster.glyphs() {
                        upright.push(anyrender::Glyph {
                            id: glyph.id as _,
                            x: inline_origin
                                + cluster_origin
                                + new_before
                                - old_before
                                + glyph.x
                                + placement.inline_offset,
                            y: block_origin + relative_baseline + glyph.y + placement.block_offset,
                        });
                    }
                } else if !is_ruby && let Some(centre) = base_centre {
                    let annotation_glyphs: Vec<_> = cluster.glyphs().collect();
                    let mut start = f64::INFINITY;
                    let mut end = f64::NEG_INFINITY;
                    for glyph in &annotation_glyphs {
                        let advance = glyph_advance(font, glyph.id) * f64::from(font_size);
                        start = start.min(f64::from(glyph.x));
                        end = end.max(f64::from(glyph.x) + advance);
                    }
                    if start.is_finite() && end.is_finite() {
                        let shift = f64::from(centre)
                            - f64::from(inline_origin + cluster_origin)
                            - (start + end) * 0.5;
                        for glyph in annotation_glyphs {
                            upright.push(anyrender::Glyph {
                                id: glyph.id as _,
                                x: (f64::from(inline_origin + cluster_origin + glyph.x) + shift)
                                    as f32,
                                y: block_origin + relative_baseline - run_metrics.ascent
                                    - font_size * 0.75,
                            });
                        }
                    }
                }
            } else {
                base_centre = Some(inline_origin + cluster_origin + advance * 0.5);
                for glyph in cluster.glyphs() {
                    upright.push(anyrender::Glyph {
                        id: glyph.id as _,
                        x: inline_origin + cluster_origin + new_before - old_before + glyph.x,
                        y: block_origin + relative_baseline + glyph.y,
                    });
                }
            }
            let is_space = source
                .text
                .get(cluster_range.clone())
                .is_some_and(|text| text.chars().all(char::is_whitespace));
            if !is_space {
                let ink_start = f64::from(
                    inline_origin + cluster_origin + new_before - old_before,
                );
                run_ink_start.get_or_insert(ink_start);
                run_ink_end = Some(ink_start + f64::from(un_hung_advance));
            }
            row_pen += advance;
        }

        let run_inline_end = row_pen;
        if upright.is_empty() && rotated.is_empty() {
            if selected_start == usize::MAX {
                continue;
            }
        }

        context.stack.clear();
        context.path_scratch.clear();
        let mut walk = Some(node_id);
        while let Some(id) = walk {
            context.path_scratch.push(id);
            walk = doc.get_node(id).and_then(|node| node.parent);
        }
        context.path_scratch.reverse();
        for &id in &context.path_scratch {
            context.stack.push(resolve_decoration_entry(doc, id));
        }

        let geometry = DecorationRunGeometry {
            baseline: block_origin + relative_baseline,
            ascent: run_metrics.ascent,
            descent: run_metrics.descent,
            em_descent: run_metrics.em_descent,
            underline_offset: run_metrics.underline_offset,
            underline_size: run_metrics.underline_size,
            strikethrough_size: run_metrics.strikethrough_size,
            font: font.clone(),
            font_size,
            css_font_size: font_size as f64 / scale,
        };
        let run_node_id = node_id;
        let run_x0 = f64::from(inline_origin + run_inline_start - run_hanging_start_extra);
        let run_x1 = f64::from(inline_origin + run_inline_end + run_hanging_extra);
        let (ink_start, ink_end) = (run_ink_start, run_ink_end);
        for entry in &context.stack {
            let Some(decoration) = entry.decoration.as_ref() else {
                continue;
            };
            let index = context
                .deco_boxes
                .iter()
                .position(|decoration| decoration.node_id == entry.node_id)
                .unwrap_or_else(|| {
                    let relative_offset = context.stack.iter().fold(
                        (0.0f32, 0.0f32),
                        |(x, y), entry| {
                            (
                                x + entry.relative_offset.0,
                                y + entry.relative_offset.1,
                            )
                        },
                    );
                    context.deco_boxes.push(LineDecoration {
                        node_id: entry.node_id,
                        deco: decoration.clone(),
                        min_x: f64::INFINITY,
                        max_x: f64::NEG_INFINITY,
                        first_ink_x: None,
                        last_ink_end: None,
                        own: None,
                        first: None,
                        offset: relative_offset,
                        shadows: context
                            .stack
                            .iter()
                            .flat_map(|entry| entry.shadows.iter().copied())
                            .collect(),
                    });
                    context.deco_boxes.len() - 1
                });
            let accumulated = &mut context.deco_boxes[index];
            accumulated.min_x = accumulated.min_x.min(run_x0);
            accumulated.max_x = accumulated.max_x.max(run_x1);
            if accumulated.first_ink_x.is_none()
                && let Some(start) = ink_start
            {
                accumulated.first_ink_x = Some(start);
            }
            if let Some(end) = ink_end {
                accumulated.last_ink_end = Some(end);
            }
            if accumulated.first.is_none() {
                accumulated.first = Some(geometry.clone());
            }
            if entry.node_id == run_node_id {
                accumulated.own = Some(geometry.clone());
            }
        }

        let Some(styles) = doc.get_node(node_id).and_then(|node| node.primary_styles()) else {
            continue;
        };
        let current_color = styles.clone_color();
        let background_color = styles
            .get_background()
            .background_color
            .resolve_to_absolute(&current_color)
            .as_srgb_color();
        if background_color != Color::TRANSPARENT && node_id != source.node_id {
            let inline_start = inline_origin + run_inline_start - run_hanging_start_extra;
            let inline_end = inline_origin + row_pen + run_hanging_extra;
            let block_start = inline_box.y + row_block_offset + block_start_inset;
            let block_end = block_start + (metrics.block_max_coord - metrics.block_min_coord);
            let rect = Rect::new(
                f64::from(inline_start.min(inline_end)),
                f64::from(block_start),
                f64::from(inline_start.max(inline_end)),
                f64::from(block_end),
            );
            #[cfg(feature = "writing-mode")]
            let background_transform = vertical
                .map(|vertical| transform * vertical_transform(vertical))
                .unwrap_or(transform);
            #[cfg(not(feature = "writing-mode"))]
            let background_transform = transform;
            scene.fill(
                Fill::NonZero,
                background_transform,
                background_color,
                None,
                &rect,
            );
        }
        let mut color = styles.get_inherited_text().color.as_color_color();
        if let Some((_, emphasis_color)) = source.emphasis_ranges.iter().find(|(range, _)| {
            range.start < selected_end && selected_start < range.end
        }) {
            color = *emphasis_color;
        }
        if color.components[3] == 0.0 || (upright.is_empty() && rotated.is_empty()) {
            continue;
        }
        let normalized_coords: &[i16] = bytemuck::cast_slice(run.normalized_coords());
        let embolden = if FONT_EMBOLDEN_ENABLED {
            let css_size = font_size as f64 / scale;
            kurbo::Vec2::new((0.015125 * css_size).min(0.3), (0.0121 * css_size).min(0.3))
        } else {
            kurbo::Vec2::default()
        };
        let transform = inline_run_transform(doc, node_id, transform, scale);
        let shadows = resolve_shadows(styles.get_inherited_text());
        for shadow in shadows.iter().rev() {
            let offset = Affine::translate((shadow.dx * scale, shadow.dy * scale));
            let glyphs = upright.iter().chain(rotated.iter()).copied().collect();
            context.shadow_batches.push(GlyphBatch {
                blur: shadow.blur * scale,
                font: font.clone(),
                font_size,
                normalized_coords: normalized_coords.to_vec(),
                embolden,
                color: shadow.color,
                paint: anyrender::Paint::from(shadow.color),
                transform: transform * offset,
                glyph_xform,
                glyphs,
            });
        }
        if !upright.is_empty() {
            context.glyph_batches.push(GlyphBatch {
                blur: 0.0,
                font: font.clone(),
                font_size,
                normalized_coords: normalized_coords.to_vec(),
                embolden,
                color,
                paint: anyrender::Paint::from(color),
                transform,
                glyph_xform,
                glyphs: upright,
            });
        }
        if !rotated.is_empty() {
            let turned = Affine::rotate(std::f64::consts::FRAC_PI_2)
                * glyph_xform.unwrap_or(Affine::IDENTITY);
            context.glyph_batches.push(GlyphBatch {
                blur: 0.0,
                font: font.clone(),
                font_size,
                normalized_coords: normalized_coords.to_vec(),
                embolden,
                color,
                paint: anyrender::Paint::from(color),
                transform,
                glyph_xform: Some(turned),
                glyphs: rotated,
            });
        }
        }
    }

    if !selection_rects.is_empty() {
        let selection_transform = inline_run_transform(doc, source.node_id, transform, scale);
        for (band, edges) in selection_rects {
            selection.fill(scene, selection_transform, band, vertical, edges);
        }
    }

    if !context.deco_boxes.is_empty() {
        let fragments: HashMap<_, _> = context
            .deco_boxes
            .iter()
            .map(|decoration| {
                let start = decoration.first_ink_x.unwrap_or(decoration.min_x);
                let end = decoration.last_ink_end.unwrap_or(decoration.max_x);
                (decoration.node_id, vec![(0, start, end)])
            })
            .collect();
        let mut row_metrics = *source_line.metrics();
        row_metrics.baseline = block_origin + relative_baseline;
        row_metrics.block_min_coord = inline_box.y + row_block_offset;
        row_metrics.block_max_coord = row_metrics.block_min_coord + row_height;
        let DrawTextContext {
            deco_boxes,
            win_ascent_ratios,
            ..
        } = context;
        flush_line_decorations(
            scene,
            transform,
            scale,
            deco_boxes,
            win_ascent_ratios,
            &row_metrics,
            vertical,
            0,
            &fragments,
        );
    }

    draw_glyph_batches(scene, context.shadow_batches.drain(..));
    draw_glyph_batches(scene, context.glyph_batches.drain(..));
}

fn inline_run_transform(
    doc: &BaseDocument,
    node_id: NodeId,
    transform: Affine,
    scale: f64,
) -> Affine {
    let mut offset = (0.0f64, 0.0f64);
    let mut current = Some(node_id);
    while let Some(id) = current {
        let Some(node) = doc.get_node(id) else {
            break;
        };
        if let Some(styles) = node.primary_styles() {
            let display = styles.clone_display();
            if display.outside() == DisplayOutside::Inline
                && display.inside() == DisplayInside::Flow
            {
                let relative = relative_offset(&styles);
                offset.0 += f64::from(relative.0);
                offset.1 += f64::from(relative.1);
            }
        }
        current = node.parent;
    }
    if offset == (0.0, 0.0) {
        transform
    } else {
        transform * Affine::translate((offset.0 * scale, offset.1 * scale))
    }
}

/// The block-axis extent the selected text itself occupies on one line.
///
/// Parley's selection rect spans the line box unioned with the line's content
/// box. Both grow when an inline note is taller than the body line, so the
/// body text on a note line would highlight at the note's width. Take the
/// selected clusters' own line-box extents around the line baseline instead:
/// the band then follows the text, not everything painted on the line.
fn selected_text_block_extent(
    layout: &Layout<TextBrush>,
    line_ix: usize,
    text_range: &std::ops::Range<usize>,
    vertical: bool,
) -> Option<(f32, f32)> {
    let line = layout.get(line_ix)?;
    let metrics = line.metrics();
    let mut over = 0.0f32;
    let mut under = 0.0f32;
    let mut found = false;
    for item in line.items() {
        let PositionedLayoutItem::GlyphRun(run) = item else {
            continue;
        };
        for cluster in run.clusters() {
            if !text_range.contains(&cluster.text_range().start) {
                continue;
            }
            let (cluster_over, cluster_under) = cluster.line_box_over_under();
            over = over.max(cluster_over);
            under = under.max(cluster_under);
            found = true;
        }
    }
    if !found {
        return None;
    }
    if vertical {
        // Upright glyphs sit on the line's central baseline (CSS Writing Modes
        // 3 §5.1.1), which the painter takes from the line box's block centre,
        // not from the run's alphabetic baseline. Centre the band there or it
        // drifts to one side of the glyphs whenever the two differ.
        let centre = (metrics.block_min_coord + metrics.block_max_coord) * 0.5;
        let size = over + under;
        Some((centre - size * 0.5, centre + size * 0.5))
    } else {
        Some((metrics.baseline - over, metrics.baseline + under))
    }
}

/// Identify the endpoint by the selected cluster on its line. Using the
/// preceding byte for the end keeps a selection ending at a wrap on the
/// selected line, even when the caret at that offset has downstream affinity.
fn text_selection_edge(
    layout: &Layout<TextBrush>,
    index: usize,
    at_end: bool,
) -> Option<(usize, f64, SelectionEdge)> {
    let cluster = Cluster::from_byte_index(layout, index)?;
    let metrics = *cluster.line().metrics();
    let offset = f64::from(cluster.visual_offset()? + metrics.inline_min_coord);
    let advance = f64::from(cluster.advance());
    let toward_high = at_end != cluster.is_rtl();
    let centre = offset + advance / 2.0;
    let inline = if toward_high { offset + advance } else { offset };
    Some((
        cluster.path().line_index(),
        centre,
        SelectionEdge { inline, toward_high },
    ))
}

/// Paint a range using Parley's geometry and its actual text line's block
/// extent. The endpoint tags identify the logical first and last ranges even
/// when body text and notes are painted in separate passes.
pub(crate) fn draw_text_selection(
    scene: &mut impl PaintScene,
    paint: &SelectionPaint,
    layout: &Layout<TextBrush>,
    transform: Affine,
    range: SelectionRange,
    vertical: Option<&VerticalTextPaint>,
    lines: std::ops::Range<usize>,
) {
    let anchor = Cursor::from_byte_index(layout, range.start, Affinity::Downstream);
    let focus = Cursor::from_byte_index(layout, range.end, Affinity::Downstream);
    let selection = Selection::new(anchor, focus);
    let text_range = range.start..range.end;
    let start = range.first
        .then(|| text_selection_edge(layout, range.start, false))
        .flatten();
    let end = range.last
        .then(|| text_selection_edge(layout, range.end - 1, true))
        .flatten();

    selection.geometry_with(layout, |rect, line_ix| {
        if !lines.contains(&line_ix) {
            return;
        }
        let (block0, block1) =
            selected_text_block_extent(layout, line_ix, &text_range, vertical.is_some())
                .map_or((rect.y0, rect.y1), |(block0, block1)| {
                    (f64::from(block0), f64::from(block1))
                });
        let band = Rect::new(rect.x0, block0, rect.x1, block1);
        let edges = [start, end].map(|endpoint| {
            let (line, centre, mut edge) = endpoint?;
            if line != line_ix || centre < band.x0 - 0.01 || centre > band.x1 + 0.01 {
                return None;
            }
            // Use the band's edge when it reaches the endpoint. A contiguous
            // highlight can also wrap around a bidi boundary inside the band.
            let boundary = if edge.toward_high { band.x1 } else { band.x0 };
            if (boundary - edge.inline).abs() < 0.01 {
                edge.inline = boundary;
            }
            Some(edge)
        });
        paint.fill(scene, transform, band, vertical, edges);
    });
}
