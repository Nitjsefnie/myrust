// Copyright (c) 2026, the myrust authors.

//! Pairs of geometries against what MySQL 9.7.4 answers: the union, the intersection, the difference, the symmetric difference, and whether the
//! first lies within, contains, equals, touches, crosses, overlaps or meets the second (2: NULL), or is apart from it.

use gis::Geometry;
use gis::measure::intersects;
use gis::relate::{Relation, relation};
use gis::set_operation::{SetOperation, set_operation};

fn read(text: &str) -> Geometry {
    let mut geometry = gis::wkt::from_wkt(text.as_bytes()).expect("a geometry");
    geometry.correct();
    geometry
}

fn text_of(geometry: &Geometry) -> String {
    let mut text = Vec::new();
    gis::wkt::to_wkt(geometry, &mut text);
    String::from_utf8(text).expect("text")
}

fn relations(a: &Geometry, b: &Geometry) -> String {
    let code = |which, a: &Geometry, b: &Geometry| match relation(which, a, b) {
        Ok(found) => found.map_or(2, i32::from).to_string(),
        Err(_) => "error".to_string(),
    };
    let meet = intersects(a, b);
    [
        code(Relation::Within, a, b),
        code(Relation::Within, b, a),
        code(Relation::Equals, a, b),
        code(Relation::Touches, a, b),
        code(Relation::Crosses, a, b),
        code(Relation::Overlaps, a, b),
        i32::from(meet).to_string(),
        i32::from(!meet).to_string(),
    ]
    .join(" ")
}

#[test]
fn set_operations() {
    let operations = [
        SetOperation::Union,
        SetOperation::Intersection,
        SetOperation::Difference,
        SetOperation::SymDifference,
    ];
    let mut wrong = [0; 5];
    for line in include_str!("set_operations.tsv").lines() {
        let cells: Vec<&str> = line.split('\t').collect();
        let (a, b) = (read(cells[0]), read(cells[1]));
        let found = operations.map(|operation| match set_operation(operation, &a, &b) {
            Ok(geometry) => text_of(&geometry),
            Err(_) => "error 3037".to_string(),
        });
        let all = found.into_iter().chain([relations(&a, &b)]);
        for (i, (found, expected)) in all.zip(&cells[2..]).enumerate() {
            if found != *expected {
                wrong[i] += 1;
                println!("#{i} {}\t{}\n  {found}\n  {expected}", cells[0], cells[1]);
            }
        }
    }
    assert!(wrong == [0; 5], "{wrong:?} differ");
}

/// Pairs of lines and areas, valid and not, and only what MySQL says of how they lie to each other
#[test]
fn relations_of_lines_and_areas() {
    let mut wrong = 0;
    for line in include_str!("relations.tsv").lines() {
        let cells: Vec<&str> = line.split('\t').collect();
        let found = relations(&read(cells[0]), &read(cells[1]));
        if found != cells[2] {
            wrong += 1;
            println!("{}\t{}\n  {found}\n  {}", cells[0], cells[1], cells[2]);
        }
    }
    assert!(wrong == 0, "{wrong} differ");
}
