// Copyright (c) 2016, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/gis/srs/srs.cc, sql/gis/srs/srs.h, sql/gis/srs/wkt_parser.cc, sql/dd/impl/types/spatial_reference_system_impl.h.

//! Spatial reference systems: what the text of a definition says.

use crate::Srid;
use mysys::dtoa::my_strtod;
use std::f64::consts::PI;

/// `Axis_direction`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AxisDirection {
    #[default]
    Unspecified,
    North,
    South,
    East,
    West,
    Other,
}

impl AxisDirection {
    /// `axis_direction_to_name`
    pub fn name(self) -> &'static str {
        match self {
            AxisDirection::Unspecified => "UNSPECIFIED",
            AxisDirection::North => "NORTH",
            AxisDirection::South => "SOUTH",
            AxisDirection::East => "EAST",
            AxisDirection::West => "WEST",
            AxisDirection::Other => "OTHER",
        }
    }
}

/// What is wrong with a definition.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SrsError {
    /// `ER_SRS_PARSE_ERROR`
    Parse,
    /// `ER_SRS_INVALID_SEMI_MAJOR_AXIS`
    SemiMajorAxis,
    /// `ER_SRS_INVALID_INVERSE_FLATTENING`
    InverseFlattening,
    /// `ER_SRS_INVALID_ANGULAR_UNIT`
    AngularUnit,
    /// `ER_SRS_INVALID_PRIME_MERIDIAN`
    PrimeMeridian,
    /// `ER_SRS_GEOGCS_INVALID_AXES`
    Axes(AxisDirection, AxisDirection),
}

/// `Geographic_srs`, and of a projected one what its GEOGCS says. Lengths are in metres.
#[derive(Clone, Debug, PartialEq)]
pub struct SpatialReferenceSystem {
    pub id: Srid,
    pub is_geographic: bool,
    pub semi_major_axis: f64,
    pub inverse_flattening: f64,
    pub towgs84: Option<[f64; 7]>,
    /// Radians in one unit.
    pub angular_unit: f64,
    pub prime_meridian: f64,
    pub axes: [AxisDirection; 2],
    pub projection: Option<Projection>,
    /// `m_is_wgs84`: it is EPSG 4326, and nothing in it says otherwise.
    pub is_wgs84: bool,
}

/// `Projected_cs`. shortcut: the parameters are kept as they stand, not checked against those the projection needs (`set_parameters`);
/// needed for `ST_Transform`.
#[derive(Clone, Debug, PartialEq)]
pub struct Projection {
    pub name: String,
    pub parameters: Vec<(String, f64)>,
    pub linear_unit: f64,
    pub axes: [AxisDirection; 2],
}

/// The brackets that a definition uses, and what of it is left.
struct Reader<'a> {
    text: &'a [u8],
    brackets: [u8; 2],
    /// An authority names another number than WGS 84 has there.
    has_conflicts: bool,
}

impl Reader<'_> {
    fn skip_space(&mut self) {
        let n = self.text.iter().take_while(|c| matches!(c, b' ' | 9..=13)).count();
        self.text = &self.text[n..];
    }

    fn symbol(&mut self, symbol: u8) -> Option<()> {
        self.skip_space();
        (self.text.first() == Some(&symbol)).then(|| self.text = &self.text[1..])
    }

    fn keyword(&mut self, word: &str) -> Option<()> {
        self.skip_space();
        let found = self.text.get(..word.len())?.eq_ignore_ascii_case(word.as_bytes());
        found.then(|| self.text = &self.text[word.len()..])
    }

    fn string(&mut self) -> Option<String> {
        self.symbol(b'"')?;
        let end = self.text.iter().position(|&c| c == b'"').filter(|&end| end > 0)?;
        let string = String::from_utf8_lossy(&self.text[..end]).into_owned();
        self.text = &self.text[end + 1..];
        Some(string)
    }

    fn number(&mut self) -> Option<f64> {
        self.skip_space();
        let parsed = my_strtod(self.text);
        self.text = &self.text[parsed.end..];
        (parsed.end > 0 && !parsed.overflow).then_some(parsed.value)
    }

    fn comma_number(&mut self) -> Option<f64> {
        self.symbol(b',')?;
        self.number()
    }

    /// `WORD["name" …]`; `inside` reads what follows the name. The text stays where it was if the clause is another one.
    fn clause<T>(&mut self, word: &str, inside: impl FnOnce(&mut Self) -> Option<T>) -> Option<(String, T)> {
        self.keyword(word)?;
        self.symbol(self.brackets[0])?;
        let name = self.string()?;
        let value = inside(self)?;
        self.symbol(self.brackets[1])?;
        Some((name, value))
    }

    fn comma_clause<T>(&mut self, word: &str, inside: impl FnOnce(&mut Self) -> Option<T>) -> Option<(String, T)> {
        self.symbol(b',')?;
        self.clause(word, inside)
    }

    /// What may stand there or not.
    fn optional<T>(&mut self, read: impl FnOnce(&mut Self) -> Option<T>) -> Option<T> {
        let before = self.text;
        let found = read(self);
        if found.is_none() {
            self.text = before;
        }
        found
    }

    /// `has_no_conflicting_authority`: whether EPSG has given it this number. `None`: that is not said.
    fn authority(&mut self, number: i32) -> Option<bool> {
        let (name, code) = self.optional(|r| {
            r.comma_clause("AUTHORITY", |r| {
                r.symbol(b',')?;
                r.string()
            })
        })?;
        let is_same = name.eq_ignore_ascii_case("EPSG") && code.trim().parse() == Ok(number);
        self.has_conflicts |= !is_same;
        Some(is_same)
    }

    fn number_clause(&mut self, word: &str, epsg: i32) -> Option<(String, f64)> {
        self.comma_clause(word, |r| {
            let number = r.comma_number()?;
            r.authority(epsg);
            Some(number)
        })
    }

    fn axis(&mut self) -> Option<AxisDirection> {
        use AxisDirection::*;
        let (_, direction) = self.comma_clause("AXIS", |r| {
            r.symbol(b',')?;
            let mut all = [North, South, East, West, Other].into_iter();
            all.find(|d| r.keyword(d.name()).is_some())
        })?;
        Some(direction)
    }

    fn axes(&mut self) -> Option<[AxisDirection; 2]> {
        Some([self.axis()?, self.axis()?])
    }

    fn towgs84(&mut self) -> Option<[f64; 7]> {
        self.symbol(b',')?;
        self.keyword("TOWGS84")?;
        self.symbol(self.brackets[0])?;
        let mut values = [self.number()?, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        for value in &mut values[1..] {
            *value = self.comma_number()?;
        }
        self.symbol(self.brackets[1])?;
        Some(values)
    }

    fn geographic(&mut self, id: Srid) -> Option<SpatialReferenceSystem> {
        let inside = |r: &mut Self| {
            let (_, (semi_major_axis, inverse_flattening, towgs84)) = r.comma_clause("DATUM", |r| {
                let (_, (axis, flattening)) = r.comma_clause("SPHEROID", |r| {
                    let numbers = (r.comma_number()?, r.comma_number()?);
                    r.authority(7030);
                    Some(numbers)
                })?;
                let towgs84 = r.optional(Self::towgs84);
                r.authority(6326);
                Some((axis, flattening, towgs84))
            })?;
            let (_, prime_meridian) = r.number_clause("PRIMEM", 8901)?;
            let (_, angular_unit) = r.number_clause("UNIT", 9122)?;
            let axes = r.axes()?;
            let is_wgs84 = r.authority(4326) == Some(true)
                && !r.has_conflicts
                && (semi_major_axis, inverse_flattening) == (6378137.0, 298.257223563)
                && (prime_meridian, angular_unit) == (0.0, 0.017453292519943278)
                && towgs84.is_none_or(|t| t == [0.0; 7])
                && axes == [AxisDirection::North, AxisDirection::East];
            Some(SpatialReferenceSystem {
                id,
                is_geographic: true,
                semi_major_axis,
                inverse_flattening,
                towgs84,
                angular_unit,
                prime_meridian,
                axes,
                projection: None,
                is_wgs84,
            })
        };
        self.clause("GEOGCS", inside).map(|(_, srs)| srs)
    }

    fn projected(&mut self, id: Srid) -> Option<SpatialReferenceSystem> {
        let inside = |r: &mut Self| {
            r.symbol(b',')?;
            let mut srs = r.geographic(id)?;
            let (name, ()) = r.comma_clause("PROJECTION", |r| {
                r.authority(0);
                Some(())
            })?;
            let parameters = std::iter::from_fn(|| r.optional(|r| r.number_clause("PARAMETER", 0))).collect();
            let (_, linear_unit) = r.number_clause("UNIT", 0)?;
            let axes = r.optional(Self::axes).unwrap_or_default();
            r.authority(0);
            srs.is_geographic = false;
            srs.projection = Some(Projection {
                name,
                parameters,
                linear_unit,
                axes,
            });
            Some(srs)
        };
        self.clause("PROJCS", inside).map(|(_, srs)| srs)
    }
}

impl SpatialReferenceSystem {
    /// `parse_wkt`, `Geographic_srs::init`
    pub fn parse(id: Srid, definition: &[u8]) -> Result<SpatialReferenceSystem, SrsError> {
        let last = definition.trim_ascii_end().last();
        let brackets = if last == Some(&b')') { *b"()" } else { *b"[]" };
        let mut reader = Reader {
            text: definition,
            brackets,
            has_conflicts: false,
        };
        let projected = reader.optional(|r| r.projected(id));
        let srs = projected.or_else(|| reader.geographic(id)).ok_or(SrsError::Parse)?;
        reader.skip_space();
        if !reader.text.is_empty() {
            return Err(SrsError::Parse);
        }
        srs.check()
    }

    /// Nothing that matters to a geometry changes. Where this one is not WGS 84, the way to it may be added.
    pub fn can_be_modified_to(&self, new: &SpatialReferenceSystem) -> bool {
        let towgs84 = match (&self.towgs84, &new.towgs84) {
            (_, None) if self.is_wgs84 => true,
            (None, Some(values)) if self.is_wgs84 => *values == [0.0; 7],
            (None, _) => true,
            (old, new) => old == new,
        };
        let without = |srs: &SpatialReferenceSystem| SpatialReferenceSystem {
            towgs84: None,
            ..srs.clone()
        };
        towgs84 && without(self) == without(new)
    }

    fn check(self) -> Result<SpatialReferenceSystem, SrsError> {
        use AxisDirection::*;
        if self.semi_major_axis <= 0.0 {
            return Err(SrsError::SemiMajorAxis);
        }
        if self.inverse_flattening != 0.0 && self.inverse_flattening <= 1.0 {
            return Err(SrsError::InverseFlattening);
        }
        if self.angular_unit <= 0.0 {
            return Err(SrsError::AngularUnit);
        }
        let meridian = self.prime_meridian * self.angular_unit;
        if meridian <= -PI || meridian > PI {
            return Err(SrsError::PrimeMeridian);
        }
        match self.axes {
            [North | South, East | West] | [East | West, North | South] => Ok(self),
            [a, b] => Err(SrsError::Axes(a, b)),
        }
    }

    pub fn is_cartesian(&self) -> bool {
        !self.is_geographic
    }

    /// Whether the first coordinate is the latitude.
    pub fn is_lat_long(&self) -> bool {
        self.is_geographic && matches!(self.axes[0], AxisDirection::North | AxisDirection::South)
    }

    pub fn positive_east(&self) -> bool {
        self.axes.contains(&AxisDirection::East)
    }

    pub fn positive_north(&self) -> bool {
        self.axes.contains(&AxisDirection::North)
    }

    pub fn semi_minor_axis(&self) -> f64 {
        match self.inverse_flattening {
            0.0 => self.semi_major_axis,
            f => self.semi_major_axis * (1.0 - 1.0 / f),
        }
    }

    pub fn to_radians(&self, d: f64) -> f64 {
        d * self.angular_unit
    }

    pub fn from_radians(&self, d: f64) -> f64 {
        d / self.angular_unit
    }

    /// A latitude as it is computed with: in radians, positive in the north.
    pub fn to_normalized_latitude(&self, d: f64) -> f64 {
        let latitude = self.to_radians(d);
        if self.positive_north() { latitude } else { -latitude }
    }

    pub fn from_normalized_latitude(&self, d: f64) -> f64 {
        let latitude = self.from_radians(d);
        if self.positive_north() { latitude } else { -latitude }
    }

    /// A longitude in radians east of Greenwich.
    pub fn to_normalized_longitude(&self, d: f64) -> f64 {
        let longitude = if self.positive_east() { d } else { -d };
        (longitude + self.prime_meridian) * self.angular_unit
    }

    pub fn from_normalized_longitude(&self, d: f64) -> f64 {
        let longitude = d / self.angular_unit - self.prime_meridian;
        if self.positive_east() { longitude } else { -longitude }
    }
}
