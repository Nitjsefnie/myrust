// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/myisam/ha_myisam.cc, storage/myisam/ha_myisam.h.

//! Tables as files of rows (`.MYD`) and of B-trees (`.MYI`), byte for byte as MySQL writes them.

use crate::mi_create::*;
use crate::mi_open::*;
use crate::mi_rkey::IndexCond;
use crate::myisamdef::*;
use error_log::{ERROR_LEVEL, log_err};
use errors::HaError;
use handler::*;
use session::{GLOBAL, Thd};
use std::any::Any;
use std::sync::Arc;

/// `HA_RECOVER_OFF`
const HA_RECOVER_OFF: u64 = 16;

/// `MyISAM`, the engine.
#[derive(Debug, Default)]
pub struct MyisamHton;

/// `Field::zero_pack`: a value of zeros only is left out of a row that is packed.
fn zero_pack(field: &Field) -> bool {
    !matches!(
        field.kind,
        FieldKind::NewDecimal { .. }
            | FieldKind::Timestamp
            | FieldKind::String
            | FieldKind::Varstring { .. }
            | FieldKind::Enum { .. }
    )
}

/// `table2myisam`: the keys and columns as MyISAM knows them.
pub fn table2myisam(share: &TableShare) -> (Vec<MiKeydef>, Vec<MiColumndef>) {
    let options = share.db_options_in_use;
    let keys = share.keys.iter().enumerate().map(|(i, key)| {
        let mut flag = key.flags & (HA_NOSAME | HA_FULLTEXT | HA_SPATIAL);
        let packs = options & HA_OPTION_PACK_KEYS != 0
            || key.flags & (HA_PACK_KEY | HA_BINARY_PACK_KEY | HA_SPACE_PACK_USED) != 0;
        let mut seg = Vec::with_capacity(key.user_parts().len());
        for (j, part) in key.user_parts().iter().enumerate() {
            let field = &share.fields[part.field_index as usize];
            let key_type = part.field(&share.fields).key_type();
            let mut seg_flag = part.key_part_flag;
            if packs {
                let is_text = matches!(key_type, KeyType::Text | KeyType::Num)
                    || (key_type == KeyType::Binary && !zero_pack(field));
                if part.length > 8 && is_text {
                    if j == 0 {
                        flag |= HA_PACK_KEY;
                    }
                    let is_string = matches!(field.field_type(), FieldType::String | FieldType::VarString);
                    let digits = i32::from(part.length) - i32::from(field.dec);
                    if field.flags & ZEROFILL_FLAG == 0 && (is_string || digits >= 4) {
                        seg_flag |= HA_SPACE_PACK;
                    }
                } else if j == 0 && (key.flags & HA_NOSAME == 0 || key.key_length > 16) {
                    flag |= HA_BINARY_PACK_KEY;
                }
            }
            let mut segment = HaKeyseg {
                flag: seg_flag,
                key_type: key_type as u8,
                start: part.offset as usize,
                length: part.length.into(),
                language: field.charset_for_protocol().number as u16,
                null_bit: field.null_bit,
                null_pos: if field.null_bit != 0 {
                    field.null_offset as usize
                } else {
                    0
                },
                ..HaKeyseg::default()
            };
            match field.kind {
                FieldKind::Bit {
                    bit_len,
                    bit_ofs,
                    bit_offset,
                } => {
                    segment.bit_length = bit_len;
                    segment.bit_start = bit_ofs;
                    segment.bit_pos = bit_offset as usize;
                }
                _ if is_blob(field) => {
                    segment.flag |= HA_BLOB_PART;
                    segment.bit_start = (field.pack_length() as usize - BLOB_REF_LENGTH) as u8;
                }
                _ => {}
            }
            seg.push(segment);
        }
        if share.found_next_number_field.is_some() && share.next_number_index == i as u32 {
            flag |= HA_AUTO_KEY;
        }
        let keydef = MiKeydef {
            keysegs: seg.len(),
            key_alg: key.algorithm as u8,
            block_length: key.block_size as usize,
            seg,
            ..MiKeydef::default()
        };
        keydef.set_flag(flag);
        keydef
    });
    let keys = keys.collect();
    let mut columns = Vec::with_capacity(share.fields.len() + 2);
    let gap = |length: u32| MiColumndef {
        length: length as usize,
        ..MiColumndef::default()
    };
    let mut recpos = 0;
    while recpos < share.stored_rec_length {
        // The next field in the record; of several at one place the shortest.
        let behind = share
            .fields
            .iter()
            .filter(|f| f.offset >= recpos && f.pack_length_in_rec() > 0);
        let Some(field) = behind.min_by_key(|f| (f.offset, f.pack_length_in_rec())) else {
            columns.push(gap(share.reclength - recpos));
            break;
        };
        if field.offset != recpos {
            columns.push(gap(field.offset - recpos));
        }
        let length = field.pack_length_in_rec();
        let field_type = if field.flags & BLOB_FLAG != 0 {
            EnFieldtype::Blob
        } else if field.field_type() == FieldType::Varchar {
            EnFieldtype::Varchar
        } else if options & HA_OPTION_PACK_RECORD == 0 {
            EnFieldtype::Normal
        } else if zero_pack(field) {
            EnFieldtype::SkipZero
        } else if length <= 3 || field.flags & ZEROFILL_FLAG != 0 {
            EnFieldtype::Normal
        } else if matches!(field.field_type(), FieldType::String | FieldType::VarString) {
            EnFieldtype::SkipEndspace
        } else {
            EnFieldtype::SkipPrespace
        };
        columns.push(MiColumndef {
            field_type,
            length: length as usize,
            null_bit: field.null_bit,
            null_pos: if field.null_bit != 0 {
                field.null_offset as u16
            } else {
                0
            },
            blob: field.blob_index.into(),
        });
        recpos = field.offset + length;
    }
    (keys, columns)
}

fn is_blob(field: &Field) -> bool {
    matches!(
        field.field_type(),
        FieldType::Blob | FieldType::Vector | FieldType::Geometry
    )
}

/// `check_definition`: whether the table has the keys and columns that the dictionary says.
pub fn check_definition(
    (t1_keyinfo, t1_recinfo): (&[MiKeydef], &[MiColumndef]),
    (t2_keyinfo, t2_recinfo): (&[MiKeydef], &[MiColumndef]),
    strict: bool,
) -> bool {
    let (n1, n2) = (t1_keyinfo.len(), t2_keyinfo.len());
    if (if strict { n1 != n2 } else { n1 > n2 }) || t1_recinfo.len() != t2_recinfo.len() {
        return false;
    }
    let same_key = |(k1, k2): (&MiKeydef, &MiKeydef)| {
        for kind in [HA_FULLTEXT, HA_SPATIAL] {
            if k1.has(kind) || k2.has(kind) {
                return k1.has(kind) && k2.has(kind);
            }
        }
        // `HA_KEY_ALG_HASH` was asked for and a B-tree made.
        let same_algorithm = k1.key_alg == k2.key_alg || (k1.key_alg == HA_KEY_ALG_BTREE && k2.key_alg == 3);
        let same_seg = |(s1, s2): (&HaKeyseg, &HaKeyseg)| {
            let mut key_type = s1.key_type;
            if s1.flag & HA_BLOB_PART != 0 && s2.flag & HA_BLOB_PART != 0 {
                key_type = match (key_type, s2.key_type) {
                    (VARTEXT2, VARTEXT1) => VARTEXT1,
                    (VARBINARY2, VARBINARY1) => VARBINARY1,
                    _ => key_type,
                };
            }
            s1.language == s2.language
                && key_type == s2.key_type
                && s1.null_bit == s2.null_bit
                && s1.length == s2.length
                && s1.start == s2.start
        };
        same_algorithm && k1.keysegs == k2.keysegs && k1.seg.iter().zip(&k2.seg).take(k1.keysegs).all(same_seg)
    };
    let same_column = |(c1, c2): (&MiColumndef, &MiColumndef)| {
        let shortened = c1.field_type == EnFieldtype::SkipZero && c1.length == 1;
        (c1.field_type == c2.field_type || (shortened && c2.field_type == EnFieldtype::Normal))
            && c1.length == c2.length
            && c1.null_bit == c2.null_bit
    };
    t1_keyinfo.iter().zip(t2_keyinfo).all(same_key) && t1_recinfo.iter().zip(t2_recinfo).all(same_column)
}

/// `mi_report_error`: the number is that of the engine, and the text has the end of the file's name.
pub fn mi_report_error(thd: &mut Thd, error: HaError, file_name: &str) {
    let code = match error {
        HaError::CRASHED => errors::ER_NOT_KEYFILE,
        HaError::CRASHED_ON_USAGE => errors::ER_CRASHED_ON_USAGE,
        HaError::CRASHED_ON_REPAIR => errors::ER_CRASHED_ON_REPAIR,
        _ => errors::ER_OUT_OF_RESOURCES,
    };
    let start = (file_name.len().saturating_sub(64)..)
        .find(|&i| file_name.is_char_boundary(i))
        .unwrap_or(0);
    let text = errors::format(
        errors::text_in(code, thd.message_language),
        &[(&file_name[start..]).into()],
    );
    log_err!(
        ERROR_LEVEL,
        errors::ER_ERROR_INFO_FROM_DA,
        &String::from_utf8_lossy(&text).into_owned()
    );
    thd.my_message(error.0 as u32, text);
}

/// `HA_CREATE_KEEP_FILES`, `HA_LEX_CREATE_TMP_TABLE`
const HA_LEX_CREATE_TMP_TABLE: u32 = 1;

impl Handlerton for MyisamHton {
    fn name(&self) -> &'static str {
        "MyISAM"
    }
    fn comment(&self) -> &'static str {
        "MyISAM storage engine"
    }
    fn db_type(&self) -> u8 {
        DB_TYPE_MYISAM
    }
    fn flags(&self) -> u32 {
        HTON_CAN_RECREATE | HTON_SUPPORT_LOG_TABLES | HTON_SUPPORTS_PACKED_KEYS
    }
    fn create_handler(&self, _: bool) -> Box<dyn Handler> {
        Box::new(HaMyisam::default())
    }

    /// `ha_myisam::create`
    fn create_table(
        &self,
        thd: &mut Thd,
        name: &str,
        share: &Arc<TableShare>,
        info: &HaCreateInfo,
        _: &mut dyn Any,
    ) -> HaResult<()> {
        let mut create_flags = 0;
        if share.keys.iter().any(|key| key.flags & HA_USES_PARSER != 0) {
            create_flags |= HA_CREATE_RELIES_ON_SQL_LAYER;
        }
        let (mut keydefs, mut recinfo) = table2myisam(share);
        let mut create_info = MiCreateInfo {
            max_rows: share.max_rows,
            reloc_rows: share.min_rows,
            with_auto_increment: share.next_number_key_offset == 0,
            auto_increment: info.auto_increment_value.saturating_sub(1),
            data_file_length: share.max_rows.wrapping_mul(share.avg_row_length.into()),
            language: share.table_charset.number,
            ..MiCreateInfo::default()
        };
        let path = |name: &Option<Vec<u8>>| name.as_ref().map(|n| String::from_utf8_lossy(n).into_owned());
        if GLOBAL.have_symlink.get() == 0 {
            create_info.data_file_name = path(&info.data_file_name);
            create_info.index_file_name = path(&info.index_file_name);
        } else {
            let ignored = [
                (&info.data_file_name, "DATA DIRECTORY"),
                (&info.index_file_name, "INDEX DIRECTORY"),
            ];
            for (_, option) in ignored.into_iter().filter(|(name, _)| name.is_some()) {
                thd.push_warning(
                    session::Severity::Warning,
                    errors::WARN_OPTION_IGNORED,
                    &[option.into()],
                );
            }
        }
        let options = share.db_options_in_use;
        for (on, flag) in [
            (info.options & HA_LEX_CREATE_TMP_TABLE != 0, HA_CREATE_TMP_TABLE),
            (options & HA_OPTION_PACK_RECORD != 0, HA_PACK_RECORD),
            (options & HA_OPTION_CHECKSUM != 0, HA_CREATE_CHECKSUM),
            (options & HA_OPTION_DELAY_KEY_WRITE != 0, HA_CREATE_DELAY_KEY_WRITE),
        ] {
            create_flags |= if on { flag } else { 0 };
        }
        mi_create(name, &mut keydefs, &mut recinfo, create_info, create_flags)
    }

    fn delete_table(&self, _: &mut Thd, name: &str, _: &dyn Any) -> HaResult<()> {
        mi_delete_table(name)
    }

    fn rename_table(&self, _: &mut Thd, from: &str, to: &str, _: &dyn Any, _: &mut dyn Any) -> HaResult<()> {
        mi_rename(from, to)
    }

    fn panic(&self) -> HaResult<()> {
        crate::mi_locking::mi_panic();
        Ok(())
    }
}

/// `ha_myisam`
#[derive(Default)]
pub struct HaMyisam {
    pub(crate) file: Option<MiInfo>,
    pub(crate) stats: HaStatistics,
    ref_length: u32,
    has_checksum: bool,
    can_enable_indexes: bool,
    bulk_insert_buff_size: u64,
    dup_ref: Vec<u8>,
    errkey: Option<u32>,
}

/// `my_get_ptr`
fn get_ptr(pos: &[u8]) -> u64 {
    mi_korr(pos)
}

impl HaMyisam {
    #[inline]
    pub(crate) fn file(&mut self) -> &mut MiInfo {
        self.file.as_mut().expect("the table is open")
    }

    /// An error of a call: what `mi_print_error` had to say comes before it.
    #[inline]
    fn done<T>(&mut self, cx: &mut HaContext, result: HaResult<T>) -> HaResult<T> {
        if result.is_err() {
            self.report(cx.thd);
        }
        result
    }

    #[cold]
    pub(crate) fn report(&mut self, thd: &mut Thd) {
        let file = self.file();
        for error in std::mem::take(&mut file.reports) {
            mi_report_error(thd, error, &file.s.index_file_name);
        }
    }

    /// A read through the active index with the condition that was pushed for it (`index_cond_func_myisam`).
    fn with_index<T>(
        &mut self,
        cx: &mut HaContext,
        read: impl FnOnce(&mut MiInfo, IndexCond) -> HaResult<T>,
    ) -> HaResult<T> {
        let file = self.file.as_mut().expect("the table is open");
        let result = match cx.index_cond.take() {
            None => read(file, None),
            Some(cond) => {
                let index = &cx.share.keys[cx.state.active_index as usize];
                let (thd, range, share) = (&mut *cx.thd, &cx.state.end_range, cx.share);
                let mut check = |row: &Record| {
                    if let Some(range) = range {
                        // `compare_key_icp`
                        let order = range.compare(thd.variables.sql_mode, row, share, index);
                        let order = if range.descending { order.reverse() } else { order };
                        if order.is_gt() {
                            return Ok(IcpResult::OutOfRange);
                        }
                    }
                    cond(thd, row).map_err(|_| HaError(1))
                };
                read(file, Some(&mut check))
            }
        };
        self.done(cx, result)
    }
}

impl Drop for HaMyisam {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

impl Handler for HaMyisam {
    fn table_type(&self) -> &'static str {
        "MyISAM"
    }
    fn table_flags(&self, _: &Thd) -> TableFlags {
        HA_NULL_IN_KEY
            | HA_CAN_FULLTEXT
            | HA_CAN_SQL_HANDLER
            | HA_BINLOG_ROW_CAPABLE
            | HA_BINLOG_STMT_CAPABLE
            | HA_DUPLICATE_POS
            | HA_CAN_INDEX_BLOBS
            | HA_AUTO_PART_KEY
            | HA_FILE_BASED
            | HA_CAN_GEOMETRY
            | HA_NO_TRANSACTIONS
            | HA_CAN_BIT_FIELD
            | HA_CAN_RTREEKEYS
            | HA_COUNT_ROWS_INSTANT
            | HA_STATS_RECORDS_IS_EXACT
            | HA_CAN_REPAIR
            | HA_GENERATED_COLUMNS
            | HA_ATTACHABLE_TRX_COMPATIBLE
            | HA_SUPPORTS_DEFAULT_EXPRESSION
            | if self.has_checksum { HA_HAS_CHECKSUM } else { 0 }
    }
    fn index_flags(&self, share: &TableShare, idx: u32, _: u32, _: bool) -> IndexFlags {
        let key = &share.keys[idx as usize];
        if key.algorithm == KeyAlgorithm::Fulltext {
            return 0;
        }
        let spatial = if key.flags & HA_SPATIAL != 0 {
            HA_KEY_SCAN_NOT_ROR
        } else {
            0
        };
        HA_READ_NEXT
            | HA_READ_PREV
            | HA_READ_RANGE
            | HA_READ_ORDER
            | HA_KEYREAD_ONLY
            | HA_DO_INDEX_COND_PUSHDOWN
            | spatial
    }
    fn max_supported_keys(&self) -> u32 {
        MI_MAX_KEY as u32
    }
    fn max_supported_key_length(&self) -> u32 {
        MI_MAX_KEY_LENGTH as u32
    }
    fn max_supported_key_part_length(&self, _: &HaCreateInfo) -> u32 {
        MI_MAX_KEY_LENGTH as u32
    }
    fn get_default_index_algorithm(&self) -> KeyAlgorithm {
        KeyAlgorithm::Btree
    }
    fn is_index_algorithm_supported(&self, algorithm: KeyAlgorithm) -> bool {
        matches!(algorithm, KeyAlgorithm::Btree | KeyAlgorithm::Rtree)
    }
    fn ref_length(&self) -> u32 {
        self.ref_length
    }

    fn open(&mut self, cx: &mut HaContext, name: &str, mut flags: u32) -> HaResult<()> {
        let is_temporary = cx.share.tmp_table != TmpTableType::NoTmpTable;
        if is_temporary {
            flags |= HA_OPEN_TMP_TABLE;
        }
        if GLOBAL.myisam_recover_options.get() != HA_RECOVER_OFF {
            flags |= HA_OPEN_ABORT_IF_CRASHED;
        }
        let file = mi_open(name, flags, &cx.share.fields).inspect_err(|&e| {
            if matches!(
                e,
                HaError::CRASHED | HaError::CRASHED_ON_USAGE | HaError::CRASHED_ON_REPAIR
            ) {
                mi_report_error(cx.thd, e, name);
            }
        })?;
        let s = file.s.clone();
        self.file = Some(file);
        if !is_temporary {
            if (cx.share.real_row_type == RowType::Compressed) != (s.options & HA_OPTION_COMPRESS_RECORD != 0) {
                let _ = self.close();
                return Err(HaError::ROW_FORMAT_CHANGED);
            }
            let (keys, columns) = table2myisam(cx.share);
            if !check_definition((&keys, &columns), (&s.keyinfo, &s.rec), true) {
                let _ = self.close();
                return Err(HaError::CRASHED);
            }
        }
        self.has_checksum = s.options & (HA_OPTION_CHECKSUM | HA_OPTION_COMPRESS_RECORD) != 0;
        self.bulk_insert_buff_size = cx.thd.variables.bulk_insert_buffer_size;
        self.info(cx, HA_STATUS_NO_LOCK | HA_STATUS_VARIABLE | HA_STATUS_CONST)
    }

    fn close(&mut self) -> HaResult<()> {
        let Some(mut file) = self.file.take() else {
            return Ok(());
        };
        file.lock.unlock();
        file.mi_close().0
    }

    fn store_lock(&mut self, thd: &mut Thd, lock_type: ThrLockType) -> Option<&mut ThrLockData> {
        self.bulk_insert_buff_size = thd.variables.bulk_insert_buffer_size;
        let lock = &mut self.file().lock;
        if lock_type != ThrLockType::Ignore && lock.lock_type == ThrLockType::Unlock {
            lock.lock_type = lock_type;
        }
        Some(lock)
    }

    fn external_lock(&mut self, cx: &mut HaContext, lock: ExternalLock) -> HaResult<()> {
        let is_temporary = cx.share.tmp_table != TmpTableType::NoTmpTable;
        let lock = match lock {
            ExternalLock::Unlock => LockType::Unlock,
            _ if is_temporary => LockType::Extra,
            ExternalLock::Read => LockType::Read,
            ExternalLock::Write => LockType::Write,
        };
        let file = self.file();
        file.thread_id = cx.thd.shared.thread_id;
        file.sync_status();
        let result = file.mi_lock_database(lock);
        self.done(cx, result)
    }

    fn reset(&mut self) -> HaResult<()> {
        self.file().mi_reset();
        Ok(())
    }

    fn rnd_init(&mut self, _: &mut HaContext, scan: bool) -> HaResult<()> {
        if scan {
            self.file().mi_scan_init();
        } else {
            self.file().mi_reset();
        }
        Ok(())
    }

    fn rnd_next(&mut self, cx: &mut HaContext, buf: &mut Record) -> HaResult<()> {
        cx.status().ha_read_rnd_next_count.add(1);
        let read = self.file().mi_scan(buf);
        self.done(cx, read)
    }

    fn rnd_pos(&mut self, cx: &mut HaContext, buf: &mut Record, pos: &[u8]) -> HaResult<()> {
        cx.status().ha_read_rnd_count.add(1);
        let read = self.file().mi_rrnd(buf, get_ptr(pos));
        self.done(cx, read)
    }

    fn position(&mut self, _: &TableShare, _: &Record, pos: &mut Vec<u8>) {
        let length = self.ref_length as usize;
        pos.clear();
        pos.extend_from_slice(&self.file().lastpos.to_be_bytes()[8 - length..]);
    }

    fn index_read(&mut self, cx: &mut HaContext, buf: &mut Record, key: KeyRange) -> HaResult<()> {
        cx.status().ha_read_key_count.add(1);
        let inx = cx.state.active_index;
        if self.file().s.keyinfo[inx as usize].has(HA_FULLTEXT) {
            return Err(HaError::KEY_NOT_FOUND);
        }
        self.with_index(cx, |file, cond| file.mi_rkey(buf, inx, key, cond))
    }

    fn index_read_idx(&mut self, cx: &mut HaContext, buf: &mut Record, idx: u32, key: KeyRange) -> HaResult<()> {
        cx.status().ha_read_key_count.add(1);
        let read = self.file().mi_rkey(buf, idx, key, None);
        self.done(cx, read)
    }

    fn index_next(&mut self, cx: &mut HaContext, buf: &mut Record) -> HaResult<()> {
        cx.status().ha_read_next_count.add(1);
        let inx = cx.state.active_index;
        self.with_index(cx, |file, cond| file.mi_rnext(buf, inx, cond))
    }

    fn index_prev(&mut self, cx: &mut HaContext, buf: &mut Record) -> HaResult<()> {
        cx.status().ha_read_prev_count.add(1);
        let inx = cx.state.active_index;
        self.with_index(cx, |file, cond| file.mi_rprev(buf, inx, cond))
    }

    fn index_first(&mut self, cx: &mut HaContext, buf: &mut Record) -> HaResult<()> {
        cx.status().ha_read_first_count.add(1);
        let inx = cx.state.active_index;
        self.with_index(cx, |file, cond| file.mi_rfirst(buf, inx, cond))
    }

    fn index_last(&mut self, cx: &mut HaContext, buf: &mut Record) -> HaResult<()> {
        cx.status().ha_read_last_count.add(1);
        let inx = cx.state.active_index;
        self.with_index(cx, |file, cond| file.mi_rlast(buf, inx, cond))
    }

    fn index_next_same(&mut self, cx: &mut HaContext, buf: &mut Record, _: &[u8]) -> HaResult<()> {
        cx.status().ha_read_next_count.add(1);
        self.with_index(cx, |file, cond| file.mi_rnext_same(buf, cond))
    }

    fn records_in_range(&mut self, _: &mut HaContext, idx: u32, min: Option<KeyRange>, max: Option<KeyRange>) -> u64 {
        self.file().mi_records_in_range(idx, min, max)
    }

    fn write_row(&mut self, cx: &mut HaContext, row: &mut Record) -> HaResult<()> {
        cx.status().ha_write_count.add(1);
        if cx.next_number_field.is_some() {
            cx.update_auto_increment(self, row)?;
        }
        let written = self.file().mi_write(row);
        self.done(cx, written)
    }

    fn update_row(&mut self, cx: &mut HaContext, old: &Record, new: &mut Record) -> HaResult<()> {
        cx.status().ha_update_count.add(1);
        let updated = self.file().mi_update(old, new);
        self.done(cx, updated)
    }

    fn delete_row(&mut self, cx: &mut HaContext, row: &Record) -> HaResult<()> {
        cx.status().ha_delete_count.add(1);
        let deleted = self.file().mi_delete(row);
        self.done(cx, deleted)
    }

    fn delete_all_rows(&mut self, cx: &mut HaContext) -> HaResult<()> {
        let deleted = self.file().mi_delete_all_rows();
        self.done(cx, deleted)
    }

    fn start_bulk_insert(&mut self, rows: u64) {
        /// `MI_MIN_ROWS_TO_USE_BULK_INSERT`
        const MIN_ROWS: u64 = 100;
        let size = self.bulk_insert_buff_size;
        let file = self.file();
        file.sync_status();
        let all_active = !mi_indexes_are_disabled(&file.s);
        self.can_enable_indexes = all_active;
        let file = self.file();
        if file.bulk_insert.is_none() && (rows == 0 || rows >= MIN_ROWS) {
            file.mi_init_bulk_insert(size, rows);
        }
    }

    fn end_bulk_insert(&mut self) -> HaResult<()> {
        self.file().mi_end_bulk_insert();
        Ok(())
    }

    fn disable_indexes(&mut self, mode: KeySwitch) -> HaResult<()> {
        match mode {
            KeySwitch::All => {
                mi_disable_indexes(self.file());
                Ok(())
            }
            KeySwitch::NonuniqSave => self.file().no_keys(),
            _ => Err(HaError::WRONG_COMMAND),
        }
    }

    fn indexes_are_disabled(&self) -> bool {
        self.file.as_ref().is_some_and(|file| mi_indexes_are_disabled(&file.s))
    }

    fn get_auto_increment(&mut self, cx: &mut HaContext, row: &Record, _: u64, _: u64, _: u64) -> (u64, u64) {
        if cx.share.next_number_key_offset == 0 {
            let next = self.file().s.state.auto_increment.get().wrapping_add(1);
            return (if next == 0 { u64::MAX } else { next }, u64::MAX);
        }
        self.file().mi_flush_bulk_insert(cx.share.next_number_index as usize);
        cx.get_auto_increment_by_index(self, row)
    }

    /// `mi_status`
    fn info(&mut self, cx: &mut HaContext, flag: u32) -> HaResult<()> {
        let file = self.file.as_mut().expect("the table is open");
        file.sync_status();
        let (s, state) = (file.s.clone(), file.state.clone());
        let stats = &mut self.stats;
        let time = |n: u64| (n != 0).then_some(n as i64);
        if flag & HA_STATUS_VARIABLE != 0 {
            stats.records = state.records.get();
            stats.deleted = state.del.get();
            stats.delete_length = state.empty.get();
            stats.data_file_length = state.data_file_length.get();
            stats.index_file_length = state.key_file_length.get();
            stats.check_time = time(s.state.check_time.get());
            let used = stats.data_file_length.wrapping_sub(stats.delete_length);
            stats.mean_rec_length = used.checked_div(stats.records).unwrap_or(0) as u32;
        }
        if flag & HA_STATUS_CONST != 0 {
            stats.max_data_file_length = s.base.max_data_file_length;
            stats.max_index_file_length = s.base.max_key_file_length;
            stats.create_time = time(s.state.create_time.get());
            let pointer_size = GLOBAL.myisam_data_pointer_size.get() as usize;
            self.ref_length = mi_get_pointer_length(s.base.max_data_file_length, pointer_size) as u32;
            stats.block_size = GLOBAL.myisam_block_size.get() as u32;
            let mut rec_per_key = s.state.rec_per_key_part.iter().map(|n| match n.get() {
                0 => -1.0,
                n => n as f32,
            });
            let of_key = |key: &Key| rec_per_key.by_ref().take(key.user_parts().len()).collect();
            stats.rec_per_key = cx.share.keys.iter().map(of_key).collect();
        }
        if flag & HA_STATUS_ERRKEY != 0 {
            self.errkey = u32::try_from(file.errkey).ok();
            self.dup_ref = file.dupp_key_pos.to_be_bytes()[8 - self.ref_length as usize..].to_vec();
        }
        if flag & HA_STATUS_TIME != 0 {
            use std::os::unix::fs::MetadataExt;
            stats.update_time = file.dfile.metadata().ok().map(|m| m.mtime());
        }
        if flag & HA_STATUS_AUTO != 0 {
            let next = s.state.auto_increment.get().wrapping_add(1);
            stats.auto_increment_value = if next == 0 { u64::MAX } else { next };
        }
        Ok(())
    }

    fn stats(&self) -> &HaStatistics {
        &self.stats
    }
    fn keys_in_use(&self) -> u64 {
        self.file.as_ref().map_or(0, |file| file.s.state.key_map.get())
    }
    fn errkey(&self) -> Option<u32> {
        self.errkey
    }
    fn dup_ref(&self) -> &[u8] {
        &self.dup_ref
    }

    fn extra(&mut self, operation: HaExtra) -> HaResult<()> {
        self.file().mi_extra(operation)
    }

    fn is_crashed(&self) -> bool {
        self.file
            .as_ref()
            .is_some_and(|file| file.s.is_crashed() || file.s.state.open_count.get() != 0)
    }

    fn auto_repair(&self) -> bool {
        GLOBAL.myisam_recover_options.get() != HA_RECOVER_OFF
    }
}
