//! The records and keys of random tables against `tables.tsv`: what MySQL 9.7.4 made of them (`tools/table_cases.py`).

mod common;

use common::table_of;
use handler::*;
use session::{CheckFields, Thd};
use std::sync::Arc;
use strings::my_charset_utf8mb4_0900_ai_ci;

/// What InnoDB says about its keys, without its rows, and with more table flags.
#[derive(Debug, Default)]
struct LikeInnodb(NoEngine, TableFlags);

impl Handler for LikeInnodb {
    fn table_type(&self) -> &'static str {
        "InnoDB"
    }
    fn table_flags(&self, _: &Thd) -> TableFlags {
        HA_NULL_IN_KEY | HA_PRIMARY_KEY_IN_READ_INDEX | self.1
    }
    fn index_flags(&self, _: &TableShare, _: u32, _: u32, _: bool) -> IndexFlags {
        HA_READ_NEXT | HA_READ_PREV | HA_READ_ORDER | HA_READ_RANGE | HA_KEYREAD_ONLY | HA_DO_INDEX_COND_PUSHDOWN
    }
    fn ref_length(&self) -> u32 {
        6
    }
    fn open(&mut self, cx: &mut HaContext, name: &str, flags: u32) -> HaResult<()> {
        self.0.open(cx, name, flags)
    }
    fn close(&mut self) -> HaResult<()> {
        self.0.close()
    }
    fn rnd_init(&mut self, cx: &mut HaContext, scan: bool) -> HaResult<()> {
        self.0.rnd_init(cx, scan)
    }
    fn rnd_next(&mut self, cx: &mut HaContext, buf: &mut Record) -> HaResult<()> {
        self.0.rnd_next(cx, buf)
    }
    fn rnd_pos(&mut self, cx: &mut HaContext, buf: &mut Record, pos: &[u8]) -> HaResult<()> {
        self.0.rnd_pos(cx, buf, pos)
    }
    fn position(&mut self, _: &TableShare, _: &Record, _: &mut Vec<u8>) {}
    fn info(&mut self, _: &mut HaContext, _: u32) -> HaResult<()> {
        Ok(())
    }
    fn stats(&self) -> &HaStatistics {
        self.0.stats()
    }
}

/// `NoEngine`, but for its handler, which has these table flags too, and the keys that go on with the primary key.
#[derive(Debug)]
struct Engine(TableFlags);

impl Handlerton for Engine {
    fn name(&self) -> &'static str {
        "InnoDB"
    }
    fn comment(&self) -> &'static str {
        ""
    }
    fn db_type(&self) -> u8 {
        12
    }
    fn flags(&self) -> u32 {
        HTON_SUPPORTS_EXTENDED_KEYS
    }
    fn create_handler(&self, _: bool) -> Box<dyn Handler> {
        Box::new(LikeInnodb(NoEngine::default(), self.0))
    }
    fn create_table(
        &self,
        thd: &mut Thd,
        name: &str,
        share: &Arc<TableShare>,
        info: &HaCreateInfo,
        dd: &mut dyn std::any::Any,
    ) -> HaResult<()> {
        NoEngine::default().create_table(thd, name, share, info, dd)
    }
    fn delete_table(&self, thd: &mut Thd, name: &str, dd: &dyn std::any::Any) -> HaResult<()> {
        NoEngine::default().delete_table(thd, name, dd)
    }
    fn rename_table(
        &self,
        thd: &mut Thd,
        from: &str,
        to: &str,
        dd_from: &dyn std::any::Any,
        dd_to: &mut dyn std::any::Any,
    ) -> HaResult<()> {
        NoEngine::default().rename_table(thd, from, to, dd_from, dd_to)
    }
}

#[test]
fn tables_are_laid_out_as_mysqls() {
    let thd = &mut Thd::new(1);
    thd.variables.time_zone = Some(session::Str::Static("+01:00"));
    thd.variables.sql_mode = 0;
    thd.check_for_truncated_fields = CheckFields::Warn;
    let mut wrong = Vec::new();
    let (mut count, mut types, mut tables) = (0, Vec::new(), None);
    for line in include_str!("tables.tsv").lines() {
        count += 1;
        let columns: Vec<&str> = line.split('\t').collect();
        let (expected, ours) = match columns[..] {
            ["C", ref columns @ ..] => {
                types = columns.to_vec();
                continue;
            }
            ["K", ref keys @ ..] => {
                let keys: Vec<_> = keys.iter().filter(|k| !k.is_empty()).copied().collect();
                // The records are those of MyISAM, without the keys and what they make NOT NULL.
                let rows = table_of(thd, Arc::new(Engine(HA_CAN_BIT_FIELD)), RowType::Fixed, &types, &[]);
                tables = Some((
                    table_of(thd, Arc::new(Engine(0)), RowType::Default, &types, &keys),
                    rows,
                ));
                continue;
            }
            ["M", ref flags @ ..] => {
                let (share, _) = tables.as_ref().unwrap();
                let ours = share.fields.iter().map(|f| (f.flags as u16).to_le_bytes());
                let ours: Vec<_> = ours.map(|[a, b]| format!("{a:02x}{b:02x}")).collect();
                (flags.join(" "), ours.join(" "))
            }
            ["L", ref lengths @ ..] => {
                let (share, _) = tables.as_ref().unwrap();
                let mut lengths: Vec<_> = lengths
                    .iter()
                    .filter(|l| !l.is_empty())
                    .map(|l| l.to_string())
                    .collect();
                let mut ours: Vec<_> = share
                    .keys
                    .iter()
                    .map(|k| format!("{}={}", k.name, k.key_length))
                    .collect();
                lengths.sort();
                ours.sort();
                (lengths.join(" "), ours.join(" "))
            }
            ["R", values, record] => {
                let (_, share) = tables.as_ref().unwrap();
                let mut row = share.default_values.clone();
                for (field, value) in share.fields.iter().zip(values.split('|')) {
                    if value == "NULL" {
                        // MySQL leaves the bytes of the default.
                        let _ = field.reset(&mut row);
                        field.set_null(thd, &mut row);
                    } else {
                        field.set_notnull(&mut row);
                        let _ = field.store_str(thd, &mut row, value.as_bytes(), my_charset_utf8mb4_0900_ai_ci);
                    }
                }
                let ours: String = row.buf.iter().map(|b| format!("{b:02x}")).collect();
                // MyISAM writes seven bytes at least.
                (record.to_owned(), format!("{ours:0<14}"))
            }
            _ => panic!("{line}"),
        };
        if ours != expected {
            let keys = &tables.as_ref().unwrap().0.keys;
            let keys: Vec<_> = keys.iter().map(|k| &k.name).collect();
            wrong.push(format!("{types:?} {keys:?}\n    MySQL {expected}\n    ours  {ours}"));
        }
    }
    let shown: Vec<_> = wrong.iter().step_by(wrong.len().div_ceil(12).max(1)).cloned().collect();
    assert!(
        wrong.is_empty(),
        "{} of {count} differ:\n{}",
        wrong.len(),
        shown.join("\n")
    );
}
