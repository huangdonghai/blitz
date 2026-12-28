use std::cell::RefCell;
use std::collections::HashMap;

use anyrender::PaintScene;
use blitz_dom::{BaseDocument, NodeId, node::VerticalTextPaint};
use kurbo::{Affine, Point, Rect, Vec2};
use peniko::Fill;

use crate::SELECTION_COLOR;

/// The position and outward direction of a selection handle in surface pixels.
#[derive(Clone, Copy, Debug)]
pub struct SelectionEndpoint {
    pub point: Point,
    pub outward: Vec2,
}

/// The visible highlights and their logical endpoints for one painted region.
#[derive(Debug, Default)]
pub struct SelectionGeometry {
    pub rects: Vec<Rect>,
    pub start: Option<SelectionEndpoint>,
    pub end: Option<SelectionEndpoint>,
}

#[derive(Clone, Copy)]
pub(crate) struct SelectionRange {
    pub start: usize,
    pub end: usize,
    pub first: bool,
    pub last: bool,
}

/// A position on the inline axis, with the side the handle extends toward.
#[derive(Clone, Copy)]
pub(crate) struct SelectionEdge {
    pub inline: f64,
    pub toward_high: bool,
}

pub(crate) struct SelectionPaint {
    ranges: HashMap<NodeId, Vec<SelectionRange>>,
    geometry: Option<RefCell<SelectionGeometry>>,
    viewport: Rect,
}

impl SelectionPaint {
    pub fn new(doc: &BaseDocument, viewport: Rect, capture: bool) -> Self {
        let ordered = doc.get_text_selection_ranges();
        let count = ordered.len();
        let mut ranges = HashMap::<_, Vec<_>>::new();
        for (index, (node, start, end)) in ordered.into_iter().enumerate() {
            ranges.entry(node).or_default().push(SelectionRange {
                start,
                end,
                first: capture && index == 0,
                last: capture && index + 1 == count,
            });
        }
        Self {
            ranges,
            geometry: capture.then(RefCell::default),
            viewport,
        }
    }

    /// Builds a paint pass for arbitrary ranges without changing the
    /// document's interactive text selection. Used for persisted annotations,
    /// whose geometry is needed while a live selection may also exist.
    pub(crate) fn from_ranges(
        ranges: &[(NodeId, usize, usize)],
        viewport: Rect,
        capture: bool,
    ) -> Self {
        let count = ranges.len();
        let mut by_node = HashMap::<_, Vec<_>>::new();
        for (index, &(node, start, end)) in ranges.iter().enumerate() {
            by_node.entry(node).or_default().push(SelectionRange {
                start,
                end,
                first: capture && index == 0,
                last: capture && index + 1 == count,
            });
        }
        Self {
            ranges: by_node,
            geometry: capture.then(RefCell::default),
            viewport,
        }
    }

    pub fn ranges(&self, node: NodeId) -> &[SelectionRange] {
        self.ranges.get(&node).map_or(&[], Vec::as_slice)
    }

    pub fn into_geometry(self) -> SelectionGeometry {
        self.geometry.map_or_else(SelectionGeometry::default, RefCell::into_inner)
    }

    /// Paint in the layout's own axes and capture the tagged boundary on this
    /// band with the same transform. The inline-note rows supply their reshaped
    /// geometry here just like ordinary lines and the other note layouts.
    pub fn fill(
        &self,
        scene: &mut impl PaintScene,
        transform: Affine,
        band: Rect,
        vertical: Option<&VerticalTextPaint>,
        edges: [Option<SelectionEdge>; 2],
    ) {
        let physical = vertical.map_or(Affine::IDENTITY, |vertical| {
            let (block_sign, x) = if vertical.block_axis_starts_at_right {
                (-1.0, f64::from(vertical.block_extent))
            } else {
                (1.0, 0.0)
            };
            let (inline_sign, y) = if vertical.inline_axis_needs_mirror {
                (-1.0, f64::from(vertical.inline_extent))
            } else {
                (1.0, 0.0)
            };
            Affine::new([0.0, inline_sign, block_sign, 0.0, x, y])
        });
        let rect = physical.transform_rect_bbox(band);
        scene.fill(Fill::NonZero, transform, SELECTION_COLOR, None, &rect);

        let Some(geometry) = &self.geometry else {
            return;
        };
        let clipped = transform.transform_rect_bbox(rect).intersect(self.viewport);
        if clipped.width() <= 0.0 || clipped.height() <= 0.0 {
            return;
        }
        let mut geometry = geometry.borrow_mut();
        geometry.rects.push(clipped);
        let to_surface = transform * physical;
        let endpoint = |edge: SelectionEdge, block: f64| {
            let point = to_surface * Point::new(edge.inline, block);
            let step = if edge.toward_high { 1.0 } else { -1.0 };
            let outward = to_surface * Point::new(edge.inline + step, block) - point;
            // A neighbouring fragment can paint the same inline root under its
            // own clip. Only use the occurrence that lands on this surface.
            let slop = 0.01;
            (point.x >= clipped.x0 - slop
                && point.x <= clipped.x1 + slop
                && point.y >= clipped.y0 - slop
                && point.y <= clipped.y1 + slop)
                .then_some(SelectionEndpoint { point, outward })
        };
        if let Some(start) = edges[0].and_then(|edge| endpoint(edge, band.y0)) {
            geometry.start = Some(start);
        }
        if let Some(end) = edges[1].and_then(|edge| endpoint(edge, band.y1)) {
            geometry.end = Some(end);
        }
    }
}
