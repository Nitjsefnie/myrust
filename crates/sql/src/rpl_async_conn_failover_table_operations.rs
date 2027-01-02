// Copyright (c) 2020, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/rpl_async_conn_failover_table_operations.cc, sql/rpl_sys_table_access.cc.

//! The sources that a replica may turn to (`mysql.replication_asynchronous_connection_failover`), and the groups that are to name some
//! (`..._managed`). The error is the text for the client.

use crate::rpl_sys_table_access::{InfoValue, find, in_own_transaction_with, read_info};
use error_log::{SYSTEM_LEVEL, log_err};
use errors::*;
use handler::{KeyRange, RkeyFunction, Table, TypeConversionStatus as Status, key_copy};
use session::{Reported, Thd};
use strings::{my_charset_bin, my_charset_utf8mb4_bin};

const TABLE_FAILOVER: &str = "replication_asynchronous_connection_failover";
const TABLE_MANAGED: &str = "replication_asynchronous_connection_failover_managed";
const TABLE_VERSION: &str = "replication_group_configuration_version";

const SOURCE_FIELDS: [&str; 6] = ["channel", "host", "port", "network_namespace", "weight", "managed_name"];
const MANAGED_FIELDS: [&str; 4] = ["channel", "managed_name", "managed_type", "configuration"];

/// A column by its number, and its value
type Field<'a> = (usize, Value<'a>);

#[derive(Clone, Copy)]
enum Value<'a> {
    Text(&'a [u8]),
    Json(&'a str),
    Number(u32),
}
use Value::{Json, Number, Text};

/// A source, as the client names it: the texts are bytes in latin1, and are stored as they are.
#[derive(Clone, Copy)]
pub struct Source<'a> {
    pub channel: &'a [u8],
    pub host: &'a [u8],
    pub port: u32,
}

/// `store_field`
fn store(thd: &mut Thd, table: &mut Table, (i, value): Field) -> bool {
    let field = &table.share.fields[i];
    let row = &mut table.record[0];
    field.set_notnull(row);
    let stored = match value {
        Text(text) => field.store_str(thd, row, text, my_charset_bin),
        Json(text) => field.store_str(thd, row, text.as_bytes(), my_charset_utf8mb4_bin),
        Number(n) => field.store_int(thd, row, n.into(), true),
    };
    stored == Status::Ok
}

/// `handler_delete_row_func`: all rows with these values in the first `parts` of the index, of which there is one at least
fn delete_rows(thd: &mut Thd, table: &mut Table, index: u32, parts: usize) -> Result<(), &'static str> {
    const FAILED: &str = "Error deleting row from the table.";
    let share = table.share.clone();
    let of_index = &share.keys[index as usize];
    let length = of_index.key_part[..parts]
        .iter()
        .map(|p| u32::from(p.store_length))
        .sum();
    let mut key = vec![0; length as usize];
    key_copy(&mut key, &table.record[0], &share.fields, of_index, length);
    let range = KeyRange {
        key: &key,
        keypart_map: (1 << parts) - 1,
        flag: RkeyFunction::ReadKeyExact,
    };
    let mut read = table
        .ha_index_init(thd, index, true)
        .and_then(|()| table.ha_index_read(thd, range));
    if let Err(HaError::KEY_NOT_FOUND | HaError::END_OF_FILE) = read {
        let _ = table.ha_index_or_rnd_end();
        return Err("Error no matching row was found to be deleted.");
    }
    while read.is_ok() {
        if table.ha_delete_row(thd, 0).is_err() {
            let _ = table.ha_index_or_rnd_end();
            return Err(FAILED);
        }
        read = table.ha_index_next_same(thd, &key);
    }
    let ended = table.ha_index_or_rnd_end();
    match (read, ended) {
        (Err(HaError::KEY_NOT_FOUND | HaError::END_OF_FILE), Ok(())) => Ok(()),
        _ => Err("Error ending key access."),
    }
}

/// `increment_version`; with `deletes` `delete_version`
fn change_version(thd: &mut Thd, versions: &mut Table, table_name: &str, deletes: bool) -> Result<(), Reported> {
    let row = |n| [InfoValue::Text(table_name.into()), InfoValue::Number(n)];
    let found = find(thd, versions, &row(0))?;
    let print = |versions: &mut Table, thd: &mut Thd, e| versions.print_error(thd, e);
    let mut version = 1;
    if found {
        version += versions.share.fields[1].val_int(thd, &versions.record[0])? as u64;
        versions.ha_delete_row(thd, 0).map_err(|e| print(versions, thd, e))?;
    }
    if deletes {
        return Ok(());
    }
    crate::rpl_sys_table_access::store(thd, versions, &row(version));
    versions.ha_write_row(thd).map_err(|e| print(versions, thd, e))
}

/// `execute_handler_func_send`. `delete`: an index and how many of its columns name the rows to delete.
fn execute(table_name: &str, names: &[&str], fields: &[Field], delete: Option<(u32, usize)>) -> Result<(), String> {
    let mut why = format!("Error opening mysql.{table_name} table.");
    let done = in_own_transaction_with([table_name, TABLE_VERSION], true, |thd, [table, versions]| {
        table.restore_default_values();
        why.clear();
        for &field in fields {
            if !store(thd, table, field) {
                why = format!("Error saving {} field of mysql.{table_name}.", names[field.0]);
            }
        }
        if why.is_empty() {
            let changed = match delete {
                Some((index, parts)) => delete_rows(thd, table, index, parts),
                None => table.ha_write_row(thd).map_err(|_| "Error inserting row to the table."),
            };
            why = changed.err().unwrap_or_default().into();
        }
        if !why.is_empty() {
            return Err(thd.my_error(ER_UDF_ERROR, &[table_name.into(), (&why).into()]));
        }
        why = format!("Error incrementing member action configuration version for mysql.{table_name} table.");
        change_version(thd, versions, table_name, false)?;
        why = format!("Error sending mysql.{table_name} table data to group replication members.");
        Ok(())
    });
    done.map_err(|_| why)
}

fn text_of(text: &[u8]) -> String {
    String::from_utf8_lossy(text).into_owned()
}

pub fn add_source(source: Source, weight: u32, managed_name: &[u8]) -> Result<(), String> {
    let fields = [
        (0, Text(source.channel)),
        (1, Text(source.host)),
        (2, Number(source.port)),
        (3, Text(b"")),
        (4, Number(weight)),
        (5, Text(managed_name)),
    ];
    execute(TABLE_FAILOVER, &SOURCE_FIELDS, &fields, None)
}

pub fn add_managed(
    source: Source,
    managed_type: &[u8],
    managed_name: &[u8],
    [primary_weight, secondary_weight]: [u32; 2],
) -> Result<(), String> {
    let configuration = format!("{{\"Primary_weight\": {primary_weight}, \"Secondary_weight\": {secondary_weight}}}");
    let fields = [
        (0, Text(source.channel)),
        (1, Text(managed_name)),
        (2, Text(managed_type)),
        (3, Json(&configuration)),
    ];
    execute(TABLE_MANAGED, &MANAGED_FIELDS, &fields, None)?;
    let (channel, managed) = (text_of(source.channel), text_of(managed_name));
    log_err!(SYSTEM_LEVEL, ER_RPL_ASYNC_MANAGED_NAME_ADDED, &managed, &channel);
    add_source(source, secondary_weight, managed_name)?;
    let (host, port) = (text_of(source.host), source.port);
    log_err!(
        SYSTEM_LEVEL,
        ER_RPL_ASYNC_SENDER_ADDED,
        &host,
        port,
        "",
        &channel,
        &managed
    );
    Ok(())
}

pub fn delete_source(source: Source) -> Result<(), String> {
    let fields = [
        (0, Text(source.channel)),
        (1, Text(source.host)),
        (2, Number(source.port)),
        (3, Text(b"")),
        (5, Text(b"")),
    ];
    execute(TABLE_FAILOVER, &SOURCE_FIELDS, &fields, Some((0, 5)))
}

pub fn delete_managed(channel: &[u8], managed_name: &[u8]) -> Result<(), String> {
    let of_managed = [(0, Text(channel)), (1, Text(managed_name))];
    execute(TABLE_MANAGED, &MANAGED_FIELDS, &of_managed, Some((0, 2)))?;
    let (channel_name, managed) = (text_of(channel), text_of(managed_name));
    log_err!(SYSTEM_LEVEL, ER_RPL_ASYNC_MANAGED_NAME_REMOVED, &managed, &channel_name);
    let of_source = [(0, Text(channel)), (5, Text(managed_name))];
    execute(TABLE_FAILOVER, &SOURCE_FIELDS, &of_source, Some((1, 2)))
}

/// Both tables become empty, and their versions are forgotten.
pub fn reset() -> Result<(), Reported> {
    for table_name in [TABLE_MANAGED, TABLE_FAILOVER] {
        in_own_transaction_with([table_name, TABLE_VERSION], true, |thd, [table, versions]| {
            let mut read = table
                .ha_index_init(thd, 0, true)
                .and_then(|()| table.ha_index_first(thd));
            while read.is_ok() {
                read = table.ha_delete_row(thd, 0).and_then(|()| table.ha_index_next(thd));
            }
            let _ = table.ha_index_or_rnd_end();
            match read {
                Err(HaError::END_OF_FILE | HaError::KEY_NOT_FOUND) => change_version(thd, versions, table_name, true),
                Err(e) => Err(table.print_error(thd, e)),
                Ok(()) => unreachable!("the loop ends with an error"),
            }
        })?;
    }
    Ok(())
}

/// `read_source_random_rows`
pub fn sources() -> Result<Vec<Vec<InfoValue>>, Reported> {
    read_info(TABLE_FAILOVER)
}

/// `read_managed_random_rows`
pub fn managed() -> Result<Vec<Vec<InfoValue>>, Reported> {
    read_info(TABLE_MANAGED)
}
