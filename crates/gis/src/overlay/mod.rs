// Copyright (c) 2017, 2026, Oracle and/or its affiliates.
// What MySQL 9.7.4 calls of Boost.Geometry 1.87: algorithms/detail/overlay/, algorithms/detail/get_turns/.

//! What two geometries in the plane have in common, and what one has beyond the other.
//!
//! The order of the points and parts of a result is seen, so this follows Boost step by step: every place where the two meet becomes a
//! turn ([`turns`]), which says what each line does there; the turns of a ring are put in order ([`enrich`]), and the rings of the
//! result are walked from turn to turn ([`traverse`]). Rings that meet nothing are chosen as a whole ([`rings`]). Lines are followed
//! along their turns ([`linear`]). The turns alone tell how the two lie to each other ([`areal`], [`lineal`]). What lies
//! within a distance of a geometry is a union ([`buffer`]).

pub(crate) mod areal;
pub(crate) mod buffer;
mod enrich;
pub(crate) mod lineal;
pub(crate) mod linear;
mod rings;
mod segments;
mod sort;
mod traverse;
mod turns;

use crate::interrupt::is_stopped;
use crate::{Geometry, Mbr, Point, Ring};
use segments::Ratio;
use sort::sort;
use std::collections::{BTreeMap, BTreeSet};

/// `overlay_type`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OverlayType {
    Union,
    Intersection,
    Difference,
    /// Of the pieces of a buffer with each other
    Buffer,
}

impl OverlayType {
    /// `operation_from_overlay`
    fn target(self) -> Operation {
        match self {
            OverlayType::Union | OverlayType::Buffer => Operation::Union,
            _ => Operation::Intersection,
        }
    }
}

/// `operation_type`: what a line does after a turn.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Operation {
    #[default]
    None,
    Union,
    Intersection,
    Blocked,
    Continue,
}

/// `method_type`: how two segments meet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Method {
    #[default]
    None,
    Crosses,
    Touch,
    TouchInterior,
    Collinear,
    Equal,
    Start,
    Error,
}

/// `turn_position`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Position {
    #[default]
    Middle,
    Front,
    Back,
}

/// `ring_identifier`: of which geometry, which of its parts (-1: it has none) and which ring (-1: the outer one). Source 2 is the result.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
struct RingId {
    source: isize,
    multi: isize,
    ring: isize,
}

/// `segment_identifier`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
struct SegmentId {
    ring: RingId,
    /// Of a buffer: the number of the piece, from 1
    piece: usize,
    segment: isize,
}

/// `visit_info`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Visit {
    #[default]
    None,
    Started,
    Visited,
    Finished,
    Rejected,
}

/// `turn_operation`, with what `turn_operation_linear`, `enrichment_info` and `visit_info` add.
#[derive(Clone, Copy, Debug)]
struct TurnOperation {
    operation: Operation,
    seg_id: SegmentId,
    fraction: Ratio,
    remaining_distance: f64,
    position: Position,
    is_collinear: bool,
    travels_to_vertex: isize,
    travels_to_turn: Option<usize>,
    next_turn: Option<usize>,
    startable: bool,
    count_left: usize,
    count_right: usize,
    rank: isize,
    zone: isize,
    region: isize,
    isolated: bool,
    visit: Visit,
    is_rejected: bool,
    is_final: bool,
}

impl Default for TurnOperation {
    fn default() -> TurnOperation {
        TurnOperation {
            operation: Operation::None,
            seg_id: SegmentId::default(),
            fraction: Ratio::ZERO,
            remaining_distance: 0.0,
            position: Position::Middle,
            is_collinear: false,
            travels_to_vertex: -1,
            travels_to_turn: None,
            next_turn: None,
            startable: true,
            count_left: 0,
            count_right: 0,
            rank: -1,
            zone: -1,
            region: -1,
            isolated: false,
            visit: Visit::None,
            is_rejected: false,
            is_final: false,
        }
    }
}

impl TurnOperation {
    /// `get_next_turn_index`
    fn following_turn(&self) -> Option<usize> {
        self.next_turn.or(self.travels_to_turn)
    }

    fn is_open(&self) -> bool {
        !matches!(self.visit, Visit::Finished | Visit::Visited)
    }
}

/// `turn_info`
#[derive(Clone, Copy, Debug, Default)]
struct Turn {
    point: Point,
    method: Method,
    touch_only: bool,
    /// 0: in none.
    cluster: usize,
    discarded: bool,
    has_colocated_both: bool,
    ops: [TurnOperation; 2],
}

impl Turn {
    fn both(&self, operation: Operation) -> bool {
        self.ops.iter().all(|op| op.operation == operation)
    }

    fn has(&self, operation: Operation) -> bool {
        self.ops.iter().any(|op| op.operation == operation)
    }

    fn combination(&self, a: Operation, b: Operation) -> bool {
        let ops = [self.ops[0].operation, self.ops[1].operation];
        ops == [a, b] || ops == [b, a]
    }

    fn is_clustered(&self) -> bool {
        self.cluster > 0
    }

    /// Of a geometry with itself.
    fn is_self(&self) -> bool {
        self.ops[0].seg_id.ring.source == self.ops[1].seg_id.ring.source
    }
}

/// `cluster_info`: turns at one place.
#[derive(Clone, Debug, Default)]
struct Cluster {
    turns: BTreeSet<usize>,
    open_count: usize,
    spike_count: usize,
}

/// By number, from 1
type Clusters = BTreeMap<usize, Cluster>;

/// `ring_turn_info`
#[derive(Clone, Copy, Debug, Default)]
struct RingTurnInfo {
    has_traversed_turn: bool,
    has_blocked_turn: bool,
}

/// One or several lines, or the rings of one or several polygons.
#[derive(Clone, Debug)]
pub(crate) struct Shape<'a> {
    is_multi: bool,
    parts: Vec<&'a [Ring]>,
    is_areal: bool,
}

impl<'a> Shape<'a> {
    pub(crate) fn polygon(rings: &'a [Ring]) -> Shape<'a> {
        Shape {
            is_multi: false,
            parts: vec![rings],
            is_areal: true,
        }
    }

    pub(crate) fn polygons(polygons: &'a [Vec<Ring>]) -> Shape<'a> {
        Shape {
            is_multi: true,
            parts: polygons.iter().map(|p| &p[..]).collect(),
            is_areal: true,
        }
    }

    pub(crate) fn line(line: &'a Ring) -> Shape<'a> {
        Shape {
            is_multi: false,
            parts: vec![std::slice::from_ref(line)],
            is_areal: false,
        }
    }

    pub(crate) fn of(geometry: &'a Geometry) -> Option<Shape<'a>> {
        match geometry {
            Geometry::Linestring(line) => Some(Shape::line(line)),
            Geometry::Multilinestring(lines) => Some(Shape::lines(lines)),
            Geometry::Polygon(rings) => Some(Shape::polygon(rings)),
            Geometry::Multipolygon(polygons) => Some(Shape::polygons(polygons)),
            _ => None,
        }
    }

    pub(crate) fn lines(lines: &'a [Ring]) -> Shape<'a> {
        Shape {
            is_multi: true,
            parts: lines.iter().map(std::slice::from_ref).collect(),
            is_areal: false,
        }
    }

    /// `boundary_view`: the rings as lines.
    pub(crate) fn boundary(&self) -> Shape<'a> {
        Shape {
            is_multi: true,
            parts: self
                .parts
                .iter()
                .flat_map(|p| p.iter())
                .map(std::slice::from_ref)
                .collect(),
            is_areal: false,
        }
    }

    pub(crate) fn is_areal(&self) -> bool {
        self.is_areal
    }

    pub(crate) fn each_line(&self) -> impl Iterator<Item = &'a Ring> + '_ {
        self.parts.iter().map(|part| &part[0])
    }

    fn is_empty(&self) -> bool {
        self.parts.iter().all(|rings| rings.iter().all(Vec::is_empty))
    }

    /// Each ring with its number, in order
    fn rings(&self, source: isize) -> impl Iterator<Item = (RingId, &'a Ring)> + '_ {
        let multi = move |i: usize| if self.is_multi { i as isize } else { -1 };
        self.parts.iter().enumerate().flat_map(move |(i, rings)| {
            let id = move |k: usize| RingId {
                source,
                multi: multi(i),
                ring: k as isize - 1,
            };
            rings.iter().enumerate().map(move |(k, ring)| (id(k), ring))
        })
    }

    fn ring(&self, id: RingId) -> &'a Ring {
        &self.parts[id.multi.max(0) as usize][(id.ring + 1) as usize]
    }

    /// `point_in_geometry`: 1 within, 0 on the boundary, -1 outside.
    pub(crate) fn locate(&self, p: Point) -> i32 {
        if !self.is_areal {
            return linear::locate_on_lines(p, self.parts.iter().map(|l| &l[0][..]));
        }
        let places = self.parts.iter().map(|rings| in_polygon(p, rings));
        places.into_iter().find(|&place| place >= 0).unwrap_or(-1)
    }

    fn points(&self) -> impl Iterator<Item = Point> + '_ {
        self.parts.iter().flat_map(|rings| rings.iter().flatten().copied())
    }
}

/// The rings of a geometry as the turns count them: with the clock unless `is_reversed` is false (`closed_clockwise_view`).
struct View {
    is_multi: bool,
    is_areal: bool,
    parts: Vec<Vec<Ring>>,
}

impl View {
    fn of(shape: &Shape, is_reversed: bool) -> View {
        let turned = |ring: &Ring| {
            if is_reversed {
                ring.iter().rev().copied().collect()
            } else {
                ring.clone()
            }
        };
        View {
            is_multi: shape.is_multi,
            is_areal: shape.is_areal,
            parts: (shape.parts.iter())
                .map(|rings| rings.iter().map(turned).collect())
                .collect(),
        }
    }

    fn ring(&self, id: RingId) -> &[Point] {
        &self.parts[id.multi.max(0) as usize][(id.ring + 1) as usize]
    }
}

/// `copy_segment_point`: the begin of a segment, or of another one so many further on its ring.
fn segment_point(views: &[View; 2], seg_id: SegmentId, offset: isize) -> Point {
    let ring = views[seg_id.ring.source as usize].ring(seg_id.ring);
    ring[(seg_id.segment + offset).rem_euclid(ring.len() as isize - 1) as usize]
}

/// `segment_distance`: how many segments the second lies behind the first on their ring.
fn segment_distance(views: &[View; 2], first: SegmentId, second: SegmentId) -> isize {
    let apart = second.segment - first.segment;
    if apart >= 0 {
        return apart;
    }
    views[first.ring.source as usize].ring(first.ring).len() as isize - 1 + apart
}

/// `range_in_geometry`: where the first point lies that is not on the boundary of the other.
fn range_in_geometry(points: impl Iterator<Item = Point>, geometry: &Shape) -> i32 {
    points
        .map(|p| geometry.locate(p))
        .find(|&place| place != 0)
        .unwrap_or(0)
}

/// `math::equals`
pub(crate) fn equals(a: f64, b: f64) -> bool {
    equals_by(a, b, a.abs().max(b.abs()).max(1.0))
}

/// `equals_by_policy`
fn equals_by(a: f64, b: f64, factor: f64) -> bool {
    a == b || a.is_finite() && b.is_finite() && (a - b).abs() <= f64::EPSILON * factor
}

/// `equals_point_point`
pub(crate) fn same_point(p: Point, q: Point) -> bool {
    equals(p.x, q.x) && equals(p.y, q.y)
}

/// `geometry::less`
fn less_point(p: Point, q: Point) -> bool {
    if equals(p.x, q.x) {
        !equals(p.y, q.y) && p.y < q.y
    } else {
        p.x < q.x
    }
}

/// `side_by_triangle`: 1 if `p` lies left of the line from `a` to `b`, -1 right of it, 0 on it or nearly.
pub(crate) fn side(a: Point, b: Point, p: Point) -> i32 {
    if same_point(a, b) || same_point(a, p) || same_point(b, p) {
        return 0;
    }
    // The same triangle gives the same number, wherever it begins.
    let (a, b, p) = match () {
        () if less_point(p, a) && less_point(p, b) => (p, a, b),
        () if !less_point(p, a) && less_point(a, b) => (a, b, p),
        () => (b, p, a),
    };
    let (dx, dy, px, py) = (b.x - a.x, b.y - a.y, p.x - a.x, p.y - a.y);
    let value = dx * py - dy * px;
    if equals_by(value, 0.0, dx.abs().max(dy.abs()).max(px.abs()).max(py.abs()).max(1.0)) {
        0
    } else if value > 0.0 {
        1
    } else {
        -1
    }
}

/// `expand_by_epsilon`, in x by so many of them
fn widened(b: &Mbr, by_x: f64) -> Mbr {
    let widen = |v: f64, by: f64| v + by * f64::EPSILON * v.abs().max(1.0);
    Mbr {
        xmin: widen(b.xmin, -by_x),
        ymin: widen(b.ymin, -1.0),
        xmax: widen(b.xmax, by_x),
        ymax: widen(b.ymax, 1.0),
    }
}

/// `side_value` of the line from `a` to `b`: how far to its left a point lies, times its length.
fn side_value(a: Point, b: Point, p: Point) -> f64 {
    let (la, lb) = (a.y - b.y, b.x - a.x);
    la * p.x + lb * p.y + (-la * a.x - lb * a.y)
}

/// `side_value` of `make_perpendicular_line`: how far `p` lies beyond `origin` in the direction from `a` to `b`, times the length of that.
fn along(a: Point, b: Point, origin: Point, p: Point) -> f64 {
    let (la, lb) = (b.x - a.x, -(a.y - b.y));
    la * p.x + lb * p.y + (-la * origin.x - lb * origin.y)
}

/// `direction_code`: 1 if `p` lies beyond `b` as seen from `a`, -1 if it lies back.
fn direction_code(a: Point, b: Point, p: Point) -> i32 {
    if equals(b.x - a.x, 0.0) && equals(b.y - a.y, 0.0) {
        return 0;
    }
    let value = along(a, b, b, p);
    (value > 0.0) as i32 - (value < 0.0) as i32
}

/// `cartesian_winding`: 1 within a ring, 0 on it, -1 outside.
pub(crate) fn in_ring(p: Point, ring: &[Point]) -> i32 {
    if ring.len() < 4 {
        return -1;
    }
    winding(p, ring.iter().rev().copied().zip(ring.iter().rev().copied().skip(1)))
}

pub(crate) fn segments_meet(a: Point, b: Point, c: Point, d: Point) -> bool {
    segments::meet(a, b, c, d).how != b'd'
}

/// `point_in_segment`; the ends belong to it.
pub(crate) fn on_segment(p: Point, a: Point, b: Point) -> bool {
    winding(p, std::iter::once((a, b))) == 0
}

/// 0: on one of the segments. 1, -1: the sum of how they go round the point is not 0, or is.
fn winding(p: Point, mut segments: impl Iterator<Item = (Point, Point)>) -> i32 {
    let mut state = WindingState::default();
    segments.try_for_each(|(a, b)| state.step(p, a, b));
    state.result()
}

/// `cartesian_winding`, segment by segment
#[derive(Default)]
struct WindingState {
    count: i32,
    touches: bool,
}

impl WindingState {
    /// `None`: the point is on it, no other one needs to be asked.
    fn step(&mut self, p: Point, a: Point, b: Point) -> Option<()> {
        let (at_a, at_b) = (equals(a.x, p.x), equals(b.x, p.x));
        if at_a && at_b {
            self.touches = a.y <= p.y && b.y >= p.y || b.y <= p.y && a.y >= p.y;
            return (!self.touches).then_some(());
        }
        let round = match () {
            () if at_a => 1 - 2 * (b.x <= p.x) as i32,
            () if at_b => 1 - 2 * (a.x > p.x) as i32,
            () if a.x < p.x && b.x > p.x => 2,
            () if b.x < p.x && a.x > p.x => -2,
            () => return Some(()),
        };
        let side = if round.abs() == 1 {
            let y = if at_a { a.y } else { b.y };
            match () {
                () if equals(p.y, y) => 0,
                () if p.y < y => -round,
                () => round,
            }
        } else {
            side(a, b, p)
        };
        self.touches = side == 0;
        if side * round > 0 {
            self.count += round;
        }
        (!self.touches).then_some(())
    }

    fn result(&self) -> i32 {
        match () {
            () if self.touches => 0,
            () if self.count == 0 => -1,
            () => 1,
        }
    }
}

fn in_polygon(p: Point, rings: &[Ring]) -> i32 {
    let Some((outer, holes)) = rings.split_first() else {
        return -1;
    };
    match in_ring(p, outer) {
        1 => -holes
            .iter()
            .map(|hole| in_ring(p, hole))
            .find(|&place| place != -1)
            .unwrap_or(-1),
        place => place,
    }
}

/// `overlay::apply`: the polygons of the result of an operation on polygons.
pub(crate) fn overlay(a: &Shape, b: &Shape, overlay_type: OverlayType) -> Vec<Vec<Ring>> {
    if a.is_empty() && b.is_empty() {
        return Vec::new();
    }
    if a.is_empty() || b.is_empty() {
        if overlay_type == OverlayType::Intersection || overlay_type == OverlayType::Difference && a.is_empty() {
            return Vec::new();
        }
        return rings::assemble(a, b, &[], &BTreeMap::new(), overlay_type);
    }
    let views = [View::of(a, true), View::of(b, overlay_type != OverlayType::Difference)];
    let mut found = turns::get_turns(&views, turns::Policy::Areal { include_start: true });
    if !found.is_empty() {
        for (source, shape) in [a, b].into_iter().enumerate() {
            if shape.parts.len() > 1 || shape.parts.iter().any(|rings| rings.len() > 1) {
                turns::self_turns(&views, source, &mut found);
            }
        }
    }
    if is_stopped() {
        return Vec::new();
    }
    let clusters = enrich::enrich(&mut found, &views, [a, b], overlay_type);
    let (rings, mut info) = traverse::traverse(&mut found, &clusters, &views, overlay_type);
    if is_stopped() {
        return Vec::new();
    }
    rings::get_ring_turn_info(&mut info, &found, &clusters, overlay_type);
    rings::assemble(a, b, &rings, &info, overlay_type)
}
