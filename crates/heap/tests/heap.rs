//! Random operations on tables of the engine MEMORY, against `heap.tsv`: what MySQL 9.7.4 answered to `tools/heap_cases.py`.

#[path = "../../handler/tests/common/mod.rs"]
mod common;

#[path = "../../handler/tests/common/rows.rs"]
mod rows;

#[test]
fn rows_come_as_from_mysql() {
    let engine = std::sync::Arc::new(heap::HeapHton);
    rows::rows_come_as_from_mysql(include_str!("heap.tsv"), engine, "./core", |_, _, _| None);
}
