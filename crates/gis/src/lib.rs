// Copyright (c) 2017, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/gis/.

pub mod buffer;
pub mod cast;
mod geometry;
pub mod interrupt;
pub mod measure;
mod overlay;
pub mod relate;
mod relate_collection;
pub mod rtree_support;
pub mod set_operation;
mod side;
pub mod srs;
pub mod wkb;
pub mod wkt;

pub use geometry::{Geometry, GeometryType, Mbr, Point, Ring};
pub use srs::SpatialReferenceSystem;

pub type Srid = u32;
