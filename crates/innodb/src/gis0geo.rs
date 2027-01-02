// Copyright (c) 2013, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/gis/gis0geo.cc, storage/innobase/include/gis0geo.h.
//! R-trees: which entries of a full page go to the new one (Guttman's quadratic split).

use std::hash::BuildHasher;

use gis::rtree_support::*;
use gis::{Mbr, SpatialReferenceSystem};

/// An entry of the page to split, or the new one
#[derive(Clone, Copy, Debug)]
pub struct rtr_split_node_t {
    square: f64,
    /// The group: 1 or 2, 0 as long as it has none
    pub n_node: u8,
    /// The record in the page; 0 for the new one
    pub key: usize,
    pub coords: Mbr,
}

impl rtr_split_node_t {
    pub fn new(key: usize, coords: Mbr) -> Self {
        rtr_split_node_t {
            square: 0.0,
            n_node: 0,
            key,
            coords,
        }
    }
}

/// `pick_seeds`: the two that waste most area together
fn pick_seeds(node: &[rtr_split_node_t], srs: Option<&SpatialReferenceSystem>) -> (usize, usize) {
    let (mut max_d, mut seeds) = (-f64::MAX, (0, 1));
    for (i, a) in node.iter().enumerate() {
        for (j, b) in node.iter().enumerate().skip(i + 1) {
            let d = mbr_join_area(srs, &a.coords, &b.coords) - a.square - b.square;
            if d > max_d {
                (max_d, seeds) = (d, (i, j));
            }
        }
    }
    seeds
}

/// `pick_next`: the one that it matters most for, and the group that grows less by it; a coin decides between equals.
fn pick_next(node: &[rtr_split_node_t], g1: &Mbr, g2: &Mbr, srs: Option<&SpatialReferenceSystem>) -> (usize, u8) {
    let (mut max_diff, mut choice) = (-f64::MAX, (0, 1));
    for (i, n) in node.iter().enumerate().filter(|(_, n)| n.n_node == 0) {
        let diff = mbr_join_area(srs, g1, &n.coords) - mbr_join_area(srs, g2, &n.coords);
        if diff.abs() > max_diff {
            max_diff = diff.abs();
            let second = diff > 0.0 || diff == 0.0 && std::hash::RandomState::new().hash_one(i) & 1 != 0;
            choice = (i, 1 + second as u8);
        }
    }
    choice
}

fn mark_all_entries(node: &mut [rtr_split_node_t], n_group: u8) {
    node.iter_mut()
        .filter(|n| n.n_node == 0)
        .for_each(|n| n.n_node = n_group);
}

/// Gives each entry its group; there are two of them at least. Sizes are in bytes: of all entries, of each one, and the least of a group.
/// Returns the group of the record `first_rec`, which has to stay in its page.
pub fn split_rtree_node(
    node: &mut [rtr_split_node_t],
    all_size: usize,
    key_size: usize,
    min_size: usize,
    (mut size1, mut size2): (usize, usize),
    first_rec: Option<usize>,
    srs: Option<&SpatialReferenceSystem>,
) -> u8 {
    let mut first_rec_group = 1;
    if all_size < min_size * 2 {
        return 1;
    }
    for n in node.iter_mut() {
        n.square = compute_area(srs, &n.coords);
        n.n_node = 0;
    }
    let (a, b) = pick_seeds(node, srs);
    (node[a].n_node, node[b].n_node) = (1, 2);
    let (mut g1, mut g2) = (node[a].coords, node[b].coords);
    (size1, size2) = (size1 + key_size, size2 + key_size);
    for _ in 2..node.len() {
        if all_size < min_size + size2 + key_size {
            mark_all_entries(node, 1);
            break;
        }
        if all_size < min_size + size1 + key_size {
            mark_all_entries(node, 2);
            break;
        }
        let (next, group) = pick_next(node, &g1, &g2, srs);
        let (size, g) = if group == 1 {
            (&mut size1, &mut g1)
        } else {
            (&mut size2, &mut g2)
        };
        *size += key_size;
        mbr_join(srs, g, &node[next].coords);
        node[next].n_node = group;
        if first_rec == Some(node[next].key) {
            first_rec_group = group;
        }
    }
    first_rec_group
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nodes(at: &[f64]) -> Vec<rtr_split_node_t> {
        let square = |&x: &f64| Mbr {
            xmin: x,
            xmax: x + 1.0,
            ymin: x,
            ymax: x + 1.0,
        };
        let coords = at.iter().map(square).enumerate();
        coords.map(|(i, m)| rtr_split_node_t::new(100 + i, m)).collect()
    }

    fn groups(node: &[rtr_split_node_t]) -> Vec<u8> {
        node.iter().map(|n| n.n_node).collect()
    }

    #[test]
    fn what_lies_together_stays_together() {
        let mut node = nodes(&[0., 50., 3., 53., 1., 51.]);
        let group = split_rtree_node(&mut node, 600, 100, 0, (2, 2), Some(100), None);
        assert_eq!((groups(&node), group), (vec![1, 2, 1, 2, 1, 2], 1));
        // The first record is neither of the two farthest from each other.
        let mut node = nodes(&[49., 0., 50., 1.]);
        let group = split_rtree_node(&mut node, 400, 100, 0, (2, 2), Some(100), None);
        assert_eq!((groups(&node), group), (vec![2, 1, 2, 1], 2));
    }

    #[test]
    fn a_group_gets_its_least_size() {
        let mut node = nodes(&[0., 50., 1., 2., 3., 4.]);
        split_rtree_node(&mut node, 600, 100, 300, (0, 0), None, None);
        let second = groups(&node).iter().filter(|&&g| g == 2).count();
        assert_eq!(second, 3);
    }
}
