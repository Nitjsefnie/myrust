// Copyright (c) 2017, 2026, Oracle and/or its affiliates.
// What MySQL 9.7.4 calls of Boost.Geometry: strategy/cartesian/side_robust.hpp, util/precise_math.hpp, strategies/cartesian/intersection.hpp.

//! On which side of a line a point lies, without an error of rounding, and what follows from that.

use crate::Point;

/// `two_sum`: the sum and what rounding has cut.
fn two_sum(a: f64, b: f64) -> (f64, f64) {
    let sum = a + b;
    let of_b = sum - a;
    (sum, (a - (sum - of_b)) + (b - of_b))
}

/// The sign of a sum of products without rounding: a sum of numbers that do not overlap, the largest last.
fn exact_sign(products: &[(f64, f64)]) -> i32 {
    let mut parts: Vec<f64> = Vec::with_capacity(2 * products.len());
    for &(a, b) in products {
        let product = a * b;
        for term in [a.mul_add(b, -product), product] {
            let mut carry = term;
            for part in &mut parts {
                (carry, *part) = two_sum(carry, *part);
            }
            parts.push(carry);
        }
    }
    let largest = parts.iter().rev().find(|p| **p != 0.0);
    largest.map_or(0, |p| if *p > 0.0 { 1 } else { -1 })
}

/// 1: `p` lies left of the line from `a` to `b`; -1: right; 0: on it.
pub fn side(a: Point, b: Point, p: Point) -> i32 {
    let (left, right) = ((a.x - p.x) * (b.y - p.y), (a.y - p.y) * (b.x - p.x));
    let determinant = left - right;
    // `ccwerrboundA` of Shewchuk
    let bound = (3.0 + 16.0 * f64::EPSILON / 2.0) * f64::EPSILON / 2.0 * (left.abs() + right.abs());
    if determinant > bound {
        return 1;
    }
    if determinant < -bound {
        return -1;
    }
    exact_sign(&[
        (a.x, b.y),
        (-a.x, p.y),
        (-p.x, b.y),
        (-a.y, b.x),
        (a.y, p.x),
        (p.y, b.x),
    ])
}

/// Whether a point lies on a segment, its ends included.
pub fn on_segment(p: Point, a: Point, b: Point) -> bool {
    let between = |v: f64, a: f64, b: f64| a.min(b) <= v && v <= a.max(b);
    between(p.x, a.x, b.x) && between(p.y, a.y, b.y) && side(a, b, p) == 0
}

/// Whether two segments have a point in common.
pub fn segments_meet(a: Point, b: Point, c: Point, d: Point) -> bool {
    if a.x.max(b.x) < c.x.min(d.x)
        || c.x.max(d.x) < a.x.min(b.x)
        || a.y.max(b.y) < c.y.min(d.y)
        || c.y.max(d.y) < a.y.min(b.y)
    {
        return false;
    }
    side(a, b, c) * side(a, b, d) <= 0 && side(c, d, a) * side(c, d, b) <= 0
}
