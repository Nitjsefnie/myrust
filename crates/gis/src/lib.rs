// Copyright (c) 2017, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/gis/, sql/spatial.cc.

//! Geometries and spatial reference systems, without a session: a caller makes the messages.
//!
//! MySQL has two kinds of geometry objects, one on the bytes of a value (sql/spatial.cc) and one of its own (sql/gis). Here there is one
//! tree, [`Geometry`]; how strictly bytes are read is the reader's choice ([`wkb::Reading`]).

pub mod cast;
mod geometry;
pub mod measure;
mod overlay;
pub mod relate;
pub mod set_operation;
mod side;
pub mod srs;
pub mod wkb;
pub mod wkt;

pub use geometry::{Geometry, GeometryType, Mbr, Point, Ring};
pub use srs::SpatialReferenceSystem;

/// `srid_t`
pub type Srid = u32;
