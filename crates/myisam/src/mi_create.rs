// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/myisam/mi_create.cc, mi_delete_table.cc, mi_rename.cc.

//! Making the files of a table, renaming and deleting them.

use crate::mi_open::*;
use crate::myisamdef::*;
use errors::HaError;
use handler::*;
use session::GLOBAL;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, symlink};
use std::path::{Path, PathBuf};

pub const MI_EXTEND_BLOCK_LENGTH: usize = crate::mi_dynrec::MI_EXTEND_BLOCK_LENGTH;
const INT_MAX32: u64 = i32::MAX as u64;

/// `MI_CREATE_INFO`
#[derive(Clone, Debug, Default)]
pub struct MiCreateInfo {
    /// Where the files stand if not in the directory of the database; links lead there.
    pub index_file_name: Option<String>,
    pub data_file_name: Option<String>,
    pub max_rows: u64,
    pub reloc_rows: u64,
    pub auto_increment: u64,
    pub data_file_length: u64,
    pub key_file_length: u64,
    pub language: u32,
    pub with_auto_increment: bool,
}

/// What the keys add to the layout of the table.
#[derive(Default)]
struct Keys {
    options: u64,
    key_segs: usize,
    fulltext_keys: usize,
    max_key_length: usize,
    max_key_block_length: usize,
    tot_length: u64,
    auto_key: usize,
    rec_per_key_part: Vec<Shared32>,
}

/// `MI_BLOCK_SIZE`: a page as long that four keys and their pointers fit.
fn mi_block_size(key_length: usize, data_pointer: usize, key_pointer: usize, block_size: usize) -> usize {
    (((key_length + data_pointer + key_pointer) * 4 + key_pointer + 2) / block_size + 1) * block_size
}

impl Keys {
    /// The loop over `keydefs`: completes a key and adds what it takes.
    fn add(
        &mut self,
        keydef: &mut MiKeydef,
        number: usize,
        ci: &MiCreateInfo,
        pointer: usize,
        max_rows: u64,
    ) -> HaResult<()> {
        let (mut length, mut min_key_length_skip, mut real_length_diff) = (0, 0, 0);
        let mut key_length = pointer;
        let mut flag = keydef.flag();
        // A length takes one byte, or three if it may be 255 and more.
        let mut with_length = |length: &mut usize, seg: &HaKeyseg| {
            let bytes = if seg.length >= 255 { 3 } else { 1 };
            *length += bytes;
            min_key_length_skip += seg.length + bytes - 1;
        };
        let var_length = |seg: &mut HaKeyseg| {
            if matches!(seg.key_type, VARTEXT1 | VARTEXT2 | VARBINARY1 | VARBINARY2) && seg.flag & HA_BLOB_PART == 0 {
                seg.flag |= HA_VAR_LENGTH_PART;
                seg.bit_start = if matches!(seg.key_type, VARTEXT1 | VARBINARY1) {
                    1
                } else {
                    2
                };
            }
        };
        // storage/myisam/ft_update.cc is not ported either.
        if flag & (HA_SPATIAL | HA_FULLTEXT) != 0 {
            return Err(HaError::UNSUPPORTED);
        } else if flag & HA_FULLTEXT != 0 {
            flag = HA_FULLTEXT | HA_PACK_KEY | HA_VAR_LENGTH_KEY;
            self.options |= HA_OPTION_PACK_KEYS;
            for seg in &mut keydef.seg {
                if !seg.is_text() {
                    return Err(HaError::WRONG_CREATE_OPTION);
                }
                var_length(seg);
            }
            self.fulltext_keys += 1;
            key_length += HA_FT_MAXBYTELEN + HA_FT_WLEN;
            length += 1;
            min_key_length_skip += HA_FT_MAXBYTELEN;
            real_length_diff = HA_FT_MAXBYTELEN - FT_MAX_WORD_LEN_FOR_SORT;
        } else {
            if flag & HA_PACK_KEY != 0 {
                let seg = &mut keydef.seg[0];
                if seg.key_type == NUM {
                    seg.flag &= !HA_SPACE_PACK;
                }
                if seg.has_length() {
                    seg.flag |= SEG_PACK_KEY;
                    flag |= HA_VAR_LENGTH_KEY;
                    self.options |= HA_OPTION_PACK_KEYS;
                } else {
                    flag &= !HA_PACK_KEY;
                    flag |= HA_BINARY_PACK_KEY | HA_VAR_LENGTH_KEY;
                }
            }
            if flag & HA_BINARY_PACK_KEY != 0 {
                self.options |= HA_OPTION_PACK_KEYS;
            }
            if flag & HA_AUTO_KEY != 0 && ci.with_auto_increment {
                self.auto_key = number + 1;
            }
            for seg in &mut keydef.seg {
                match seg.key_type {
                    SHORT_INT | LONG_INT | FLOAT | DOUBLE | USHORT_INT | ULONG_INT | LONGLONG | ULONGLONG | INT24
                    | UINT24 | INT8 => seg.flag |= HA_SWAP_KEY,
                    _ => var_length(seg),
                }
                if seg.flag & HA_SPACE_PACK != 0 {
                    flag |= HA_SPACE_PACK_USED | HA_VAR_LENGTH_KEY;
                    self.options |= HA_OPTION_PACK_KEYS;
                    with_length(&mut length, seg);
                }
                if seg.flag & (HA_VAR_LENGTH_PART | HA_BLOB_PART) != 0 {
                    flag |= HA_VAR_LENGTH_KEY;
                    self.options |= HA_OPTION_PACK_KEYS;
                    with_length(&mut length, seg);
                }
                key_length += seg.length;
                if seg.null_bit != 0 {
                    key_length += 1;
                    self.options |= HA_OPTION_PACK_KEYS;
                    seg.flag |= HA_NULL_PART;
                    flag |= HA_VAR_LENGTH_KEY | HA_NULL_PART_KEY;
                }
            }
        }
        keydef.set_flag(flag);
        if keydef.seg.len() > MI_MAX_KEY_SEG {
            return Err(HaError::WRONG_CREATE_OPTION);
        }
        self.key_segs += keydef.seg.len();
        self.rec_per_key_part.resize_with(self.key_segs, Shared32::default);
        if flag & (HA_NOSAME | HA_NULL_PART_KEY) == HA_NOSAME && self.key_segs > 0 {
            self.rec_per_key_part[self.key_segs - 1].set(1);
        }
        length += key_length;
        let block_length = match keydef.block_length {
            0 => GLOBAL.myisam_block_size.get() as usize,
            n => n,
        };
        let block_length = block_length
            .next_power_of_two()
            .clamp(MI_MIN_KEY_BLOCK_LENGTH, MI_MAX_KEY_BLOCK_LENGTH);
        keydef.block_length = mi_block_size(length - real_length_diff, pointer, MI_MAX_KEYPTR_SIZE, block_length);
        if keydef.block_length > MI_MAX_KEY_BLOCK_LENGTH || length >= MI_MAX_KEY_BUFF {
            return Err(HaError::WRONG_CREATE_OPTION);
        }
        self.max_key_block_length = self.max_key_block_length.max(keydef.block_length);
        keydef.keylength = key_length;
        keydef.minlength = length - min_key_length_skip;
        keydef.maxlength = length;
        self.max_key_length = self.max_key_length.max(length);
        let pages = max_rows / ((keydef.block_length - 5) / (length * 2)) as u64;
        self.tot_length = self
            .tot_length
            .wrapping_add(pages.wrapping_mul(keydef.block_length as u64));
        Ok(())
    }
}

/// `mysql_file_create_with_symlink`: the file, and with a directory of its own a link to it where it would stand else.
fn create_file(name: &str, ext: &str, elsewhere: Option<&str>, is_temporary: bool) -> HaResult<File> {
    let usual = file_name(name, ext);
    let path = match elsewhere {
        None => {
            let _ = std::fs::remove_file(&usual);
            usual.clone()
        }
        Some(other) if is_temporary => {
            let dir = Path::new(other).parent().unwrap_or(Path::new("."));
            dir.join(usual.file_name().unwrap_or_default())
        }
        Some(other) => PathBuf::from(format!("{}{ext}", other.strip_suffix(ext).unwrap_or(other))),
    };
    let has_link = elsewhere.is_some() && path != usual;
    if has_link && usual.symlink_metadata().is_ok() {
        return Err(HaError(libc::EEXIST));
    }
    let mut options = OpenOptions::new();
    let options = options.read(true).write(true).mode(0o640);
    let options = if elsewhere.is_some() {
        options.create_new(true)
    } else {
        options.create(true).truncate(true)
    };
    let file = options.open(&path).map_err(io_error)?;
    if has_link && let Err(e) = symlink(path.canonicalize().unwrap_or(path.clone()), &usual) {
        let _ = std::fs::remove_file(&path);
        return Err(io_error(e));
    }
    Ok(file)
}

pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// `mi_create`. The keys have their columns in `seg`; `recinfo` are the columns.
pub fn mi_create(
    name: &str,
    keydefs: &mut [MiKeydef],
    recinfo: &mut [MiColumndef],
    mut ci: MiCreateInfo,
    flags: u32,
) -> HaResult<()> {
    use EnFieldtype::*;
    let has = |flag: u32| flags & flag != 0;
    if keydefs.len() > MI_MAX_KEY || recinfo.is_empty() {
        return Err(HaError::WRONG_CREATE_OPTION);
    }
    let mut base = MiBaseInfo::default();
    ci.reloc_rows = ci.reloc_rows.min(ci.max_rows);
    let (mut packed, mut min_pack_length, mut varchar_length, mut long_varchar_count) = (0, 0, 0, 0);
    // `INT_MAX32`: a LONGBLOB knows no limit.
    let mut pack_reclength = 0_u64;
    let mut more = |n: u64| {
        pack_reclength = if pack_reclength == INT_MAX32 || n == INT_MAX32 {
            INT_MAX32
        } else {
            pack_reclength + n
        }
    };
    for rec in &*recinfo {
        match rec.field_type {
            Normal | Check => min_pack_length += rec.length,
            Blob => {
                packed += 1;
                base.blobs += 1;
                let size = rec.length - BLOB_REF_LENGTH;
                more(if size == 4 { INT_MAX32 } else { 1 << (size * 8) });
            }
            SkipPrespace | SkipEndspace => {
                packed += 1;
                more(if rec.length > 255 { 2 } else { 1 });
                min_pack_length += 1;
            }
            Varchar => {
                varchar_length += rec.length - 1;
                min_pack_length += 1;
                let is_long = rec.length >= 257;
                long_varchar_count += usize::from(is_long);
                more(if is_long { 3 } else { 1 });
            }
            SkipZero => packed += 1,
            _ => min_pack_length += rec.length,
        }
    }
    if packed & 7 == 1 {
        // A whole byte of flags for one column that is a byte long itself is not worth it.
        if let Some(rec) = recinfo
            .iter_mut()
            .rev()
            .find(|r| r.field_type == SkipZero && r.length == 1)
        {
            rec.field_type = Normal;
            packed -= 1;
            min_pack_length += 1;
        }
    }
    let reclength: usize = recinfo.iter().map(|r| r.length).sum();
    let mut options = 0;
    if packed > 0 || has(HA_PACK_RECORD) {
        options |= HA_OPTION_PACK_RECORD;
    } else {
        min_pack_length += varchar_length;
    }
    let is_packed = options & HA_OPTION_PACK_RECORD != 0;
    if has(HA_CREATE_TMP_TABLE) {
        options |= HA_OPTION_TMP_TABLE;
    }
    if has(HA_CREATE_CHECKSUM) {
        options |= HA_OPTION_CHECKSUM;
        min_pack_length += 1;
    }
    if has(HA_CREATE_DELAY_KEY_WRITE) {
        options |= HA_OPTION_DELAY_KEY_WRITE;
    }
    if has(HA_CREATE_RELIES_ON_SQL_LAYER) {
        options |= HA_OPTION_RELIES_ON_SQL_LAYER;
    }
    let has_checksum = options & HA_OPTION_CHECKSUM != 0;
    let pack_bits = usize::div_ceil(packed, 8);
    if pack_reclength != INT_MAX32 {
        pack_reclength += (reclength + pack_bits + usize::from(has_checksum && is_packed)) as u64;
    }
    min_pack_length += pack_bits;
    if ci.data_file_length == 0 && ci.max_rows != 0 {
        ci.data_file_length = if pack_reclength == INT_MAX32 {
            u64::MAX
        } else {
            ci.max_rows.saturating_mul(pack_reclength)
        };
    } else if ci.max_rows == 0 {
        ci.max_rows = ci.data_file_length / (min_pack_length + if is_packed { 3 } else { 0 }) as u64;
    }
    let default_pointer = GLOBAL.myisam_data_pointer_size.get() as usize;
    let counted = if is_packed { ci.data_file_length } else { ci.max_rows };
    let pointer = mi_get_pointer_length(counted, default_pointer);
    let max_rows = match ci.max_rows {
        0 => ((1 << (pointer * 8)) - 1) / min_pack_length as u64,
        n => n,
    };
    let stored_reclength = if is_packed {
        reclength + long_varchar_count
    } else {
        reclength.max(pointer + 1)
    };
    let mut all = Keys::default();
    for (i, keydef) in keydefs.iter_mut().enumerate() {
        all.add(keydef, i, &ci, pointer, max_rows)?;
    }
    options |= all.options;
    let keys = keydefs.len();
    let key_blocks = all.max_key_block_length / MI_MIN_KEY_BLOCK_LENGTH;
    let base_pos = MI_STATE_INFO_SIZE
        + keys * MI_STATE_KEY_SIZE
        + key_blocks * MI_STATE_KEYBLOCK_SIZE
        + all.key_segs * MI_STATE_KEYSEG_SIZE;
    let info_length = base_pos
        + MI_BASE_INFO_SIZE
        + keys * MI_KEYDEF_SIZE
        + all.key_segs * HA_KEYSEG_SIZE
        + recinfo.len() * MI_COLUMNDEF_SIZE;
    if info_length > 65535 {
        return Err(HaError::WRONG_CREATE_OPTION);
    }
    let pages = all
        .tot_length
        .wrapping_add((all.max_key_block_length * keys) as u64 * MI_INDEX_BLOCK_MARGIN);
    let pages = pages / MI_MIN_KEY_BLOCK_LENGTH as u64;
    let aligned_key_start = match all.max_key_block_length {
        0 => GLOBAL.myisam_block_size.get() as usize,
        n => n,
    };
    let keystart = info_length.next_multiple_of(aligned_key_start.next_power_of_two()) as u64;
    base = MiBaseInfo {
        keystart,
        max_data_file_length: if has(HA_CREATE_TMP_TABLE) {
            ci.data_file_length
        } else {
            0
        },
        records: ci.max_rows,
        reloc: ci.reloc_rows,
        reclength,
        pack_reclength: stored_reclength + usize::from(has_checksum),
        min_pack_length,
        max_pack_length: pack_reclength as usize,
        fields: recinfo.len(),
        pack_fields: pack_bits,
        rec_reflength: pointer,
        key_reflength: mi_get_pointer_length(ci.key_file_length.max(pages), 3),
        keys,
        auto_key: all.auto_key,
        pack_bits,
        max_key_block_length: all.max_key_block_length,
        max_key_length: (all.max_key_length + 4).next_multiple_of(8),
        ..base
    };
    base.min_block_length = if base.pack_reclength + 3 < MI_EXTEND_BLOCK_LENGTH && base.blobs == 0 {
        base.pack_reclength.max(crate::mi_dynrec::MI_MIN_BLOCK_LENGTH)
    } else {
        MI_EXTEND_BLOCK_LENGTH
    };
    let none = |n: usize| (0..n).map(|_| Shared64::new(HA_OFFSET_ERROR)).collect::<Vec<_>>();
    let state = MiStateInfo {
        header: Header {
            file_version: MYISAM_FILE_MAGIC,
            options: options as u16,
            header_length: info_length as u16,
            state_info_length: MI_STATE_INFO_SIZE as u16,
            base_info_length: MI_BASE_INFO_SIZE as u16,
            base_pos: base_pos as u16,
            key_parts: all.key_segs as u16,
            keys: keys as u8,
            language: ci.language as u8,
            max_block_size_index: key_blocks as u8,
            fulltext_keys: all.fulltext_keys as u8,
            ..Header::default()
        },
        dellink: Shared64::new(HA_OFFSET_ERROR),
        auto_increment: Shared64::new(ci.auto_increment),
        process: Shared32::new(std::process::id()),
        version: Shared32::new(now() as u32),
        sortkey: Shared32::new(0xff),
        create_time: Shared64::new(now()),
        key_root: none(keys),
        key_del: none(key_blocks),
        rec_per_key_part: all.rec_per_key_part,
        key_map: Shared64::new(mi_get_mask_all_keys_active(keys)),
        ..MiStateInfo::default()
    };
    state.state.key_file_length.set(keystart);
    let mut out = Out(state.to_bytes(true));
    base.write(&mut out);
    for keydef in &*keydefs {
        keydef.write(keydef.seg.len(), &mut out);
        keydef.seg.iter().for_each(|seg| seg.write(&mut out));
    }
    recinfo.iter().for_each(|rec| rec.write(&mut out));
    out.0.resize(keystart as usize, 0);
    if test_if_reopen(&real_name(name, MI_NAME_IEXT)) {
        return Err(HaError::TABLE_EXIST);
    }
    let is_temporary = has(HA_CREATE_TMP_TABLE);
    let mut file = create_file(name, MI_NAME_IEXT, ci.index_file_name.as_deref(), is_temporary)?;
    let written = create_file(name, MI_NAME_DEXT, ci.data_file_name.as_deref(), is_temporary).and_then(|_| {
        file.write_all(&out.0)
            .map_err(io_error)
            .inspect_err(|_| remove_with_symlink(name, MI_NAME_DEXT))
    });
    if written.is_err() {
        remove_with_symlink(name, MI_NAME_IEXT);
    }
    written
}

/// `mysql_file_delete_with_symlink`: the file, and the link to it.
fn delete_with_symlink(name: &str, ext: &str) -> HaResult<()> {
    let path = file_name(name, ext);
    let target = std::fs::read_link(&path);
    std::fs::remove_file(&path).map_err(io_error)?;
    if let Ok(target) = target {
        std::fs::remove_file(target).map_err(io_error)?;
    }
    Ok(())
}

fn remove_with_symlink(name: &str, ext: &str) {
    let _ = delete_with_symlink(name, ext);
}

/// `mi_delete_table`
pub fn mi_delete_table(name: &str) -> HaResult<()> {
    delete_with_symlink(name, MI_NAME_IEXT)?;
    delete_with_symlink(name, MI_NAME_DEXT)
}

/// `mi_rename`. Files that stand elsewhere get the new name there.
pub fn mi_rename(from: &str, to: &str) -> HaResult<()> {
    for ext in [MI_NAME_IEXT, MI_NAME_DEXT] {
        // `my_rename_with_symlink`
        let (from, to) = (file_name(from, ext), file_name(to, ext));
        let Ok(target) = std::fs::read_link(&from) else {
            std::fs::rename(from, to).map_err(io_error)?;
            continue;
        };
        let new_target = target.with_file_name(to.file_name().unwrap_or_default());
        if target != new_target && new_target.exists() {
            return Err(HaError(libc::EEXIST));
        }
        symlink(&new_target, &to).map_err(io_error)?;
        if target != new_target
            && let Err(e) = std::fs::rename(&target, &new_target)
        {
            let _ = std::fs::remove_file(&to);
            return Err(io_error(e));
        }
        std::fs::remove_file(&from).map_err(io_error)?;
    }
    Ok(())
}
