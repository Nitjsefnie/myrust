//! How temporary tables are laid out, against `tmp_tables.tsv`: what MySQL 9.7.4 answered to `tools/tmp_table_cases.py`.

mod common;

use common::table_of;
use handler::*;
use session::Thd;
use std::sync::Arc;

/// An engine that is only named.
#[derive(Debug)]
struct Named(u8);

impl Handlerton for Named {
    fn name(&self) -> &'static str {
        match self.0 {
            DB_TYPE_HEAP => "MEMORY",
            DB_TYPE_TEMPTABLE => "TempTable",
            _ => "InnoDB",
        }
    }
    fn comment(&self) -> &'static str {
        ""
    }
    fn db_type(&self) -> u8 {
        self.0
    }
    fn create_handler(&self, partitioned: bool) -> Box<dyn Handler> {
        NoEngine::default().create_handler(partitioned)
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

/// `create_tmp_field` of a column.
fn tmp_column(share: &Arc<TableShare>, number: u16) -> TmpColumn {
    let org = &share.fields[number as usize];
    if org.field_type() != FieldType::Bit {
        let default_field = Some((share.clone(), number));
        let field = create_tmp_field_from_field(org, &org.field_name, false);
        return TmpColumn { field, default_field };
    }
    let definition = FieldDefinition {
        field_type: FieldType::Bit,
        field_length: org.field_length,
        is_nullable: org.is_nullable(),
        treat_bit_as_char: true,
        ..FieldDefinition::default()
    };
    let mut field = make_field(&definition, FieldPlace::default()).unwrap();
    field.flags |= org.flags & NOT_NULL_FLAG;
    TmpColumn {
        field,
        default_field: None,
    }
}

/// `make_string_field` of a text of more than 512 characters.
fn long_text(org: &Field) -> TmpColumn {
    let definition = FieldDefinition {
        field_type: FieldType::Blob,
        field_length: org.field_length,
        is_nullable: org.is_nullable(),
        charset: org.charset,
        ..FieldDefinition::default()
    };
    let mut field = make_field(&definition, FieldPlace::default()).unwrap();
    field.flags |= org.flags & NOT_NULL_FLAG;
    TmpColumn {
        field,
        default_field: None,
    }
}

/// `COUNT(*)`
fn counter() -> TmpColumn {
    let definition = FieldDefinition {
        field_type: FieldType::Longlong,
        field_length: 21,
        ..FieldDefinition::default()
    };
    let mut field = make_field(&definition, FieldPlace::default()).unwrap();
    field.flags |= NOT_NULL_FLAG;
    TmpColumn {
        field,
        default_field: None,
    }
}

/// `calc_group_buffer`
fn group_length(share: &TableShare, group: &[u16]) -> u32 {
    let lengths = group.iter().map(|&g| {
        let field = &share.fields[g as usize];
        u32::from(field.is_nullable())
            + match field.field_type() {
                FieldType::Blob => 16_777_216,
                FieldType::Varchar => field.field_length + 2,
                FieldType::Bit => 8,
                _ => field.pack_length(),
            }
    });
    lengths.fold(0, u32::saturating_add)
}

#[test]
fn tmp_tables_are_laid_out_as_mysqls() {
    for db_type in [DB_TYPE_HEAP, DB_TYPE_TEMPTABLE, DB_TYPE_INNODB] {
        ha_install_engine(Arc::new(Named(db_type)));
    }
    let thd = &mut Thd::new(1);
    thd.variables.sql_mode = 0;
    let (mut count, mut wrong, mut share, mut what) = (0, Vec::new(), None, "");
    for line in include_str!("tmp_tables.tsv").lines() {
        let words: Vec<&str> = line.split('\t').collect();
        if let ["T", types @ ..] = &words[..] {
            share = Some(Arc::new(table_of(
                thd,
                Arc::new(Named(DB_TYPE_MYISAM)),
                RowType::Default,
                types,
                &[],
            )));
            what = line;
            continue;
        }
        let [kind, engine, size, selected, group, expected @ ..] = &words[..] else {
            panic!("{line}")
        };
        count += 1;
        let share = share.as_ref().unwrap();
        thd.variables.internal_tmp_mem_storage_engine = u8::from(*engine == "TempTable").into();
        thd.variables.tmp_table_size = size.parse().unwrap();
        let numbers = |list: &str| -> Vec<u16> {
            let list = list.split(',').filter(|c| !c.is_empty());
            list.map(|c| c[1..].parse().unwrap()).collect()
        };
        let selected = numbers(selected);
        // DISTINCT becomes GROUP BY.
        let group = if *kind == "D" { selected.clone() } else { numbers(group) };
        let mut chosen: Vec<u16> = group.iter().copied().filter(|g| !selected.contains(g)).collect();
        let hidden_field_count = chosen.len();
        chosen.extend(&selected);
        let group_items: Vec<TmpGroupItem> = group
            .iter()
            .map(|&g| {
                let field = &share.fields[g as usize];
                TmpGroupItem {
                    column: chosen.iter().position(|&c| c == g).unwrap() as u16,
                    max_char_length: field.field_length / field.charset.mbmaxlen,
                    is_non_deterministic: false,
                }
            })
            .collect();
        let is_set_operation = matches!(*kind, "E" | "I");
        let columns = chosen.iter().map(|&c| {
            let org = &share.fields[c as usize];
            let is_long = org.field_length / org.charset.mbmaxlen > CONVERT_IF_BIGGER_TO_BLOB;
            if is_set_operation && is_long && !org.is_blob() {
                long_text(org)
            } else {
                tmp_column(share, c)
            }
        });
        let param = TmpTableParam {
            columns: columns.chain((*kind == "G").then(counter)).collect(),
            hidden_field_count,
            group: &group_items,
            group_length: group_length(share, &group),
            operation: match *kind {
                "E" => TmpTableOperation::Except,
                "I" => TmpTableOperation::Intersect,
                _ => TmpTableOperation::UnionOrTable,
            },
            skip_create_table: true,
            ..TmpTableParam::default()
        };
        let (table, _) = create_tmp_table(thd, param).unwrap();
        let made = &table.share;
        let yes = |is: bool| if is { "True" } else { "False" }.to_owned();
        let mut last = String::new();
        let location = match made.db_type.db_type() {
            DB_TYPE_HEAP => {
                last = made.max_rows.to_string();
                "memory (heap)"
            }
            DB_TYPE_TEMPTABLE => "TempTable",
            _ => {
                let packed = made.db_create_options & HA_OPTION_PACK_RECORD != 0;
                (if packed { "packed" } else { "fixed" }).clone_into(&mut last);
                "disk (InnoDB)"
            }
        };
        let is_union = table.set_op.is_none();
        let ours = [
            made.fields.len().to_string(),
            made.reclength.to_string(),
            // Without a key where a hash table in memory does its work.
            if is_union { made.keys[0].key_length } else { 0 }.to_string(),
            yes(!is_union || table.hash_field.is_some()),
            yes(table.group.is_some()),
            yes(made.is_distinct),
            location.to_owned(),
            last,
        ];
        if ours != *expected {
            wrong.push(format!(
                "{what}\n  {}\n    MySQL {expected:?}\n    ours  {ours:?}",
                words[..5].join(" ")
            ));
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
