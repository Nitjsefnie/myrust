// Copyright (c) 2026, the myrust authors.

//! Pairs of geometries against what MySQL answers (`tools/set_operation_cases.py`).

use gis::Geometry;
use gis::set_operation::{SetOperation, set_operation};

#[test]
fn set_operations() {
    let operations = [
        SetOperation::Union,
        SetOperation::Difference,
        SetOperation::Intersection,
        SetOperation::SymDifference,
    ];
    let read = |text: &str| -> Geometry {
        let mut geometry = gis::wkt::from_wkt(text.as_bytes()).expect("a geometry");
        geometry.correct();
        geometry
    };
    let (mut count, mut wrong) = (0, 0);
    for line in include_str!("set_operations.tsv").lines() {
        let cells: Vec<&str> = line.split('\t').collect();
        let (a, b) = (read(cells[0]), read(cells[1]));
        for (operation, expected) in operations.into_iter().zip(&cells[2..]) {
            let found = match set_operation(operation, &a, &b) {
                Ok(geometry) => {
                    let mut text = Vec::new();
                    gis::wkt::to_wkt(&geometry, &mut text);
                    String::from_utf8(text).expect("text")
                }
                Err(_) => "error".to_string(),
            };
            count += 1;
            if found != *expected {
                wrong += 1;
                println!("{operation:?} {} {}\n  {found}\n  {expected}", cells[0], cells[1]);
            }
        }
    }
    assert!(wrong == 0, "{wrong} of {count} differ");
}
