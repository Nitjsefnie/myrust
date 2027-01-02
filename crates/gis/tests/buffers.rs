// Copyright (c) 2026, the myrust authors.

//! Geometries, distances and strategies against what MySQL 9.7.4 gives as the buffer.

use gis::Geometry;
use gis::buffer::{BufferError, End, Join, PointShape, Strategies, buffer};

fn buffer_of(text: &str, distance: &str, strategies: &str) -> String {
    let mut geometry = gis::wkt::from_wkt(text.as_bytes()).expect("a geometry");
    geometry.correct();
    let mut all = Strategies {
        distance: distance.parse().expect("a distance"),
        ..Strategies::default()
    };
    for strategy in strategies.split_whitespace() {
        let (name, value) = strategy.split_once(':').unwrap_or((strategy, "0"));
        let value: f64 = value.parse().expect("a number");
        match name {
            "end_round" => all.end = Some(End::Round(value as usize)),
            "end_flat" => all.end = Some(End::Flat),
            "join_round" => all.join = Some(Join::Round(value as usize)),
            "join_miter" => all.join = Some(Join::Miter(value)),
            "point_circle" => all.point = Some(PointShape::Circle(value as usize)),
            _ => all.point = Some(PointShape::Square),
        }
    }
    let of_error = |error| match error {
        BufferError::Argument => "error 1210",
        BufferError::Result => "error 3035",
        BufferError::Geometry => "error 3037",
        BufferError::NotImplemented => "error 3618",
    };
    let text_of = |geometry: Geometry| {
        let mut text = Vec::new();
        gis::wkt::to_wkt(&geometry, &mut text);
        String::from_utf8(text).expect("text")
    };
    buffer(&geometry, None, &all).map_or_else(|error| of_error(error).to_string(), text_of)
}

#[test]
fn buffers() {
    let (mut wrong, mut count) = (0, 0);
    for line in include_str!("buffers.tsv").lines() {
        let cells: Vec<&str> = line.split('\t').collect();
        let found = buffer_of(cells[0], cells[1], cells[2]);
        count += 1;
        if found != cells[3] {
            wrong += 1;
            println!("# {}\t{}\t{}\n  {found}\n  {}", cells[0], cells[1], cells[2], cells[3]);
        }
    }
    assert!(wrong == 0, "{wrong} of {count} differ");
}
