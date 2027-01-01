// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/myisam/mi_open.cc.

//! Opening a table, and the head of the .MYI: the state, what CREATE TABLE has settled, the keys and the columns.

use crate::mf_keycache::{KeyCache, KeyFile, multi_key_cache_search};
use crate::mi_dynrec::REC_BUFF_OFFSET;
use crate::mi_locking::StatusHooks;
use crate::myisamdef::*;
use errors::HaError;
use handler::*;
use parking_lot::{Mutex, RwLock};
use session::GLOBAL;
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// `myisam_file_magic`
pub const MYISAM_FILE_MAGIC: [u8; 4] = [254, 254, 7, 1];

const SIZEOF_HEADER: usize = 24;
pub const MI_STATE_INFO_SIZE: usize = 24 + 14 * 8 + 7 * 4 + 2 * 2 + 8;
pub const MI_STATE_KEY_SIZE: usize = 8;
pub const MI_STATE_KEYBLOCK_SIZE: usize = 8;
pub const MI_STATE_KEYSEG_SIZE: usize = 4;
pub const MI_BASE_INFO_SIZE: usize = 5 * 8 + 8 * 4 + 4 + 4 * 2 + 16;
pub const MI_KEYDEF_SIZE: usize = 2 + 5 * 2;
pub const HA_KEYSEG_SIZE: usize = 6 + 2 * 2 + 4 * 2;
pub const MI_COLUMNDEF_SIZE: usize = 2 * 3 + 1;

/// `myisam_open_list`: the tables that are open, by the real path of their .MYI.
pub static MYISAM_OPEN_LIST: Mutex<Vec<Arc<MyisamShare>>> = Mutex::new(Vec::new());

/// `mi_change_key_cache`
pub fn change_key_cache(from: &Arc<KeyCache>, to: &Arc<KeyCache>) {
    for s in MYISAM_OPEN_LIST.lock().iter() {
        let mut cache = s.key_cache.write();
        if Arc::ptr_eq(&cache, from) {
            *cache = to.clone();
        }
    }
}

/// `test_if_reopen`
pub fn test_if_reopen(unique_file_name: &str) -> bool {
    let open = MYISAM_OPEN_LIST.lock();
    open.iter()
        .any(|s| s.unique_file_name == unique_file_name && s.last_version.get() != 0)
}

/// Writes numbers one behind the other, the highest byte first.
#[derive(Default)]
pub struct Out(pub Vec<u8>);

impl Out {
    pub fn put(&mut self, n: u64, length: usize) {
        self.0.extend(&n.to_be_bytes()[8 - length..]);
    }
}

/// Reads them back.
pub struct In<'a>(pub &'a [u8]);

impl In<'_> {
    /// Behind the end come zeros: who reads compares the lengths first.
    pub fn get(&mut self, length: usize) -> u64 {
        let (now, rest) = self.0.split_at_checked(length).unwrap_or_default();
        self.0 = rest;
        mi_korr(now)
    }
    fn size(&mut self, length: usize) -> usize {
        self.get(length) as usize
    }
}

impl Header {
    fn write(&self, out: &mut Out) {
        out.0.extend(self.file_version);
        for n in [
            self.options,
            self.header_length,
            self.state_info_length,
            self.base_info_length,
            self.base_pos,
            self.key_parts,
            self.unique_key_parts,
        ] {
            out.put(n.into(), 2);
        }
        out.0.extend([
            self.keys,
            self.uniques,
            self.language,
            self.max_block_size_index,
            self.fulltext_keys,
            0,
        ]);
    }

    fn read(from: &mut In) -> Header {
        let file_version = (from.get(4) as u32).to_be_bytes();
        let mut two = || from.get(2) as u16;
        let header = Header {
            file_version,
            options: two(),
            header_length: two(),
            state_info_length: two(),
            base_info_length: two(),
            base_pos: two(),
            key_parts: two(),
            unique_key_parts: two(),
            ..Header::default()
        };
        let mut one = || from.get(1) as u8;
        let header = Header {
            keys: one(),
            uniques: one(),
            language: one(),
            max_block_size_index: one(),
            fulltext_keys: one(),
            ..header
        };
        one();
        header
    }
}

impl MiStateInfo {
    /// `mi_state_info_write`: with `all` also what changes seldom.
    pub fn to_bytes(&self, all: bool) -> Vec<u8> {
        let mut out = Out::default();
        let state = &self.state;
        self.header.write(&mut out);
        out.put(self.open_count.get().into(), 2);
        out.put(self.changed.get().into(), 1);
        out.put(self.sortkey.get().into(), 1);
        for n in [
            state.records.get(),
            state.del.get(),
            self.split.get(),
            self.dellink.get(),
            state.key_file_length.get(),
            state.data_file_length.get(),
            state.empty.get(),
            state.key_empty.get(),
            self.auto_increment.get(),
            state.checksum.get().into(),
        ] {
            out.put(n, 8);
        }
        for n in [&self.process, &self.unique, &self.status, &self.update_count] {
            out.put(n.get().into(), 4);
        }
        for n in self.key_root.iter().chain(&self.key_del) {
            out.put(n.get(), 8);
        }
        if all {
            for n in [&self.sec_index_changed, &self.sec_index_used, &self.version] {
                out.put(n.get().into(), 4);
            }
            for n in [
                &self.key_map,
                &self.create_time,
                &self.recover_time,
                &self.check_time,
                &self.rec_per_key_rows,
            ] {
                out.put(n.get(), 8);
            }
            for n in &self.rec_per_key_part {
                out.put(n.get().into(), 4);
            }
        }
        out.0
    }

    pub fn write(&self, file: &File, all: bool) -> HaResult<()> {
        file.write_all_at(&self.to_bytes(all), 0).map_err(io_error)
    }

    /// `mi_state_info_read`
    fn read(head: &[u8]) -> MiStateInfo {
        let from = &mut In(head);
        let header = Header::read(from);
        let n32 = |n: u64| Shared32::new(n as u32);
        let open_count = n32(from.get(2));
        let changed = n32(from.get(1));
        let sortkey = n32(from.get(1));
        let mut long = || Shared64::new(from.get(8));
        let (records, del, split, dellink) = (long(), long(), long(), long());
        let (key_file_length, data_file_length, empty, key_empty) = (long(), long(), long(), long());
        let (auto_increment, checksum) = (long(), long());
        let mut int = || n32(from.get(4));
        let (process, unique, status, update_count) = (int(), int(), int(), int());
        from.get(
            (header.state_info_length as usize)
                .saturating_sub(MI_STATE_INFO_SIZE)
                .min(8),
        );
        let key_root = (0..header.keys).map(|_| Shared64::new(from.get(8))).collect();
        let key_del = (0..header.max_block_size_index)
            .map(|_| Shared64::new(from.get(8)))
            .collect();
        let mut int = || n32(from.get(4));
        let (sec_index_changed, sec_index_used, version) = (int(), int(), int());
        let mut long = || Shared64::new(from.get(8));
        let (key_map, create_time, recover_time, check_time, rec_per_key_rows) =
            (long(), long(), long(), long(), long());
        let rec_per_key_part = (0..header.key_parts).map(|_| n32(from.get(4))).collect();
        MiStateInfo {
            header,
            state: Arc::new(MiStatusInfo {
                records,
                del,
                empty,
                key_empty,
                key_file_length,
                data_file_length,
                checksum: n32(checksum.get()),
            }),
            split,
            dellink,
            auto_increment,
            process,
            unique,
            update_count,
            status,
            rec_per_key_part,
            key_root,
            key_del,
            rec_per_key_rows,
            sec_index_changed,
            sec_index_used,
            key_map,
            version,
            create_time,
            recover_time,
            check_time,
            sortkey,
            open_count,
            changed,
            locks: LockCounts::default(),
        }
    }
}

impl MiBaseInfo {
    /// `mi_base_info_write`
    pub fn write(&self, out: &mut Out) {
        for n in [
            self.keystart,
            self.max_data_file_length,
            self.max_key_file_length,
            self.records,
            self.reloc,
        ] {
            out.put(n, 8);
        }
        for n in [
            self.mean_row_length as usize,
            self.reclength,
            self.pack_reclength,
            self.min_pack_length,
            self.max_pack_length,
            self.min_block_length,
            self.fields,
            self.pack_fields,
        ] {
            out.put(n as u64, 4);
        }
        for n in [self.rec_reflength, self.key_reflength, self.keys, self.auto_key] {
            out.put(n as u64, 1);
        }
        for n in [
            self.pack_bits,
            self.blobs,
            self.max_key_block_length,
            self.max_key_length,
            self.extra_alloc_bytes.into(),
        ] {
            out.put(n as u64, 2);
        }
        out.0.push(self.extra_alloc_procent);
        out.0.extend([0; 13]);
    }

    /// `my_n_base_info_read`
    fn read(from: &mut In) -> MiBaseInfo {
        let base = MiBaseInfo {
            keystart: from.get(8),
            max_data_file_length: from.get(8),
            max_key_file_length: from.get(8),
            records: from.get(8),
            reloc: from.get(8),
            mean_row_length: from.get(4) as u32,
            reclength: from.size(4),
            pack_reclength: from.size(4),
            min_pack_length: from.size(4),
            max_pack_length: from.size(4),
            min_block_length: from.size(4),
            fields: from.size(4),
            pack_fields: from.size(4),
            rec_reflength: from.size(1),
            key_reflength: from.size(1),
            keys: from.size(1),
            auto_key: from.size(1),
            pack_bits: from.size(2),
            blobs: from.size(2),
            max_key_block_length: from.size(2),
            max_key_length: from.size(2),
            extra_alloc_bytes: from.get(2) as u16,
            extra_alloc_procent: from.get(1) as u8,
            margin_key_file_length: 0,
        };
        from.get(8);
        from.get(5);
        base
    }
}

impl MiKeydef {
    /// `mi_keydef_write`
    pub fn write(&self, keysegs: usize, out: &mut Out) {
        out.0.extend([keysegs as u8, self.key_alg]);
        for n in [
            self.flag() as usize,
            self.block_length,
            self.keylength,
            self.minlength,
            self.maxlength,
        ] {
            out.put(n as u64, 2);
        }
    }

    /// `mi_keydef_read`; the number of its parts comes with it.
    fn read(from: &mut In) -> (MiKeydef, usize) {
        let keysegs = from.size(1);
        let key_alg = from.get(1) as u8;
        let flag = from.get(2) as u32;
        let block_length = from.size(2);
        let keydef = MiKeydef {
            key_alg,
            block_length,
            underflow_block_length: block_length / 3,
            block_size_index: (block_length / MI_MIN_KEY_BLOCK_LENGTH).saturating_sub(1),
            keylength: from.size(2),
            minlength: from.size(2),
            maxlength: from.size(2),
            ..MiKeydef::default()
        };
        keydef.set_flag(flag);
        (keydef, keysegs)
    }
}

impl HaKeyseg {
    /// `mi_keyseg_write`
    pub fn write(&self, out: &mut Out) {
        let [high, low] = self.language.to_be_bytes();
        out.0
            .extend([self.key_type, low, self.null_bit, self.bit_start, high, self.bit_length]);
        out.put(self.flag.into(), 2);
        out.put(self.length as u64, 2);
        out.put(self.start as u64, 4);
        out.put(
            if self.null_bit != 0 {
                self.null_pos
            } else {
                self.bit_pos
            } as u64,
            4,
        );
    }

    /// `mi_keyseg_read`
    fn read(from: &mut In) -> HaKeyseg {
        let mut one = || from.get(1) as u8;
        let (key_type, low, null_bit, bit_start, high, bit_length) = (one(), one(), one(), one(), one(), one());
        let mut seg = HaKeyseg {
            key_type,
            language: u16::from_be_bytes([high, low]),
            null_bit,
            bit_start,
            bit_length,
            flag: from.get(2) as u16,
            length: from.size(2),
            start: from.size(4),
            ..HaKeyseg::default()
        };
        let pos = from.size(4);
        if null_bit != 0 {
            (seg.null_pos, seg.bit_pos) = (pos, pos + usize::from(null_bit == 1 << 7));
        } else {
            seg.bit_pos = pos;
        }
        seg
    }

    /// The collation that its number names.
    fn resolve_charset(&mut self) -> HaResult<()> {
        if self.is_text() {
            let charset = match self.language {
                0 => Some(strings::my_charset_latin1),
                n => strings::find_by_id(n.into()),
            };
            self.charset = Some(charset.ok_or(HaError::UNKNOWN_CHARSET)?);
        } else if self.key_type == BINARY {
            self.charset = Some(strings::my_charset_bin);
        }
        Ok(())
    }
}

impl MiColumndef {
    /// `mi_recinfo_write`
    pub fn write(&self, out: &mut Out) {
        out.put(self.field_type as u64, 2);
        out.put(self.length as u64, 2);
        out.0.push(self.null_bit);
        out.put(self.null_pos.into(), 2);
    }

    /// `mi_recinfo_read`
    fn read(from: &mut In) -> HaResult<MiColumndef> {
        Ok(MiColumndef {
            field_type: EnFieldtype::from_number(from.get(2)).ok_or(HaError::CRASHED)?,
            length: from.size(2),
            null_bit: from.get(1) as u8,
            null_pos: from.get(2) as u16,
            blob: 0,
        })
    }
}

/// The two parts of a full-text key: the word's weight, and behind it the row (`ft_keysegs`).
fn ft_keysegs(before: &HaKeyseg) -> [HaKeyseg; FT_SEGS] {
    let word = HaKeyseg {
        key_type: VARTEXT2,
        language: before.language,
        charset: before.charset,
        flag: HA_VAR_LENGTH_PART | SEG_PACK_KEY,
        length: HA_FT_MAXBYTELEN,
        start: HA_FT_WLEN,
        bit_start: 2,
        ..HaKeyseg::default()
    };
    let weight = HaKeyseg {
        key_type: FLOAT,
        flag: HA_NO_SORT,
        length: HA_FT_WLEN,
        ..HaKeyseg::default()
    };
    [word, weight]
}

/// `setup_key_functions`
fn setup_key_functions(keyinfo: &mut MiKeydef) {
    (keyinfo.search, keyinfo.pack) = if keyinfo.has(HA_BINARY_PACK_KEY) {
        (SearchKind::Seq, PackKind::BinPack)
    } else if keyinfo.has(HA_VAR_LENGTH_KEY) {
        let seg = &keyinfo.seg[0];
        if seg.flag & SEG_PACK_KEY != 0 {
            let simple = seg.charset.is_some_and(|cs| !cs.use_strnxfrm() && cs.mbminlen == 1);
            if simple && seg.flag & HA_NULL_PART == 0 {
                (SearchKind::Prefix, PackKind::VarPack)
            } else {
                (SearchKind::Seq, PackKind::VarPack)
            }
        } else {
            (SearchKind::Seq, PackKind::Var)
        }
    } else {
        (SearchKind::Bin, PackKind::Static)
    };
}

fn open_rw(path: &Path, read_only: bool) -> std::io::Result<(File, bool)> {
    let open = |write| {
        let mut options = OpenOptions::new();
        options
            .read(true)
            .write(write)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
    };
    match open(!read_only) {
        Ok(file) => Ok((file, read_only)),
        Err(e) if matches!(e.raw_os_error(), Some(libc::EROFS | libc::EACCES)) => Ok((open(false)?, true)),
        Err(e) => Err(e),
    }
}

/// `fn_format(name, "", ext, 4)`, and where a link leads to.
pub fn file_name(name: &str, ext: &str) -> PathBuf {
    PathBuf::from(format!("{name}{ext}"))
}

fn real_path(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

pub fn real_name(name: &str, ext: &str) -> String {
    real_path(&file_name(name, ext)).to_string_lossy().into_owned()
}

/// `mi_safe_mul`
pub fn mi_safe_mul(a: u64, b: u64) -> u64 {
    a.saturating_mul(b)
}

impl MyisamShare {
    /// The first half of `mi_open_share`: a table that nobody has open.
    fn open(name: &str, flags: u32, fields: &[Field]) -> HaResult<MyisamShare> {
        let index_path = file_name(name, MI_NAME_IEXT);
        let unique = real_path(&index_path);
        let (mut kfile, read_only) = open_rw(&unique, false).map_err(io_error)?;
        let mut head = [0; SIZEOF_HEADER];
        kfile.read_exact(&mut head).map_err(|_| HaError::NOT_A_TABLE)?;
        if head[..4] != MYISAM_FILE_MAGIC {
            return Err(HaError::NOT_A_TABLE);
        }
        let header = Header::read(&mut In(&head));
        let options = u64::from(header.options);
        let known = HA_OPTION_PACK_RECORD
            | HA_OPTION_PACK_KEYS
            | HA_OPTION_COMPRESS_RECORD
            | HA_OPTION_READ_ONLY_DATA
            | HA_OPTION_TEMP_COMPRESS_RECORD
            | HA_OPTION_CHECKSUM
            | HA_OPTION_TMP_TABLE
            | HA_OPTION_DELAY_KEY_WRITE
            | HA_OPTION_RELIES_ON_SQL_LAYER;
        if options & !known != 0 {
            return Err(HaError::OLD_FILE);
        }
        let mut disk = vec![0; header.header_length.into()];
        kfile.read_exact_at(&mut disk, 0).map_err(|_| HaError::CRASHED)?;
        let state = MiStateInfo::read(&disk);
        let keys: usize = header.keys.into();
        let fulltext_keys: usize = header.fulltext_keys.into();
        let base_pos = usize::from(header.base_pos);
        let from = &mut In(disk.get(base_pos..).ok_or(HaError::CRASHED)?);
        let mut base = MiBaseInfo::read(from);
        let changed = |bits: u8| state.changed.has(bits.into());
        if flags & HA_OPEN_FOR_REPAIR == 0
            && (changed(STATE_CRASHED) || (flags & HA_OPEN_ABORT_IF_CRASHED != 0 && state.open_count.get() != 0))
        {
            return Err(if changed(STATE_CRASHED_ON_REPAIR) {
                HaError::CRASHED_ON_REPAIR
            } else {
                HaError::CRASHED_ON_USAGE
            });
        }
        if base.keystart > 65535 || base.rec_reflength > 8 || base.key_reflength > 7 || base.rec_reflength < 2 {
            return Err(HaError::CRASHED);
        }
        let key_parts = usize::from(header.key_parts) + fulltext_keys * FT_SEGS;
        if base.max_key_length > MI_MAX_KEY_BUFF || keys > MI_MAX_KEY || key_parts > MI_MAX_KEY * MI_MAX_KEY_SEG {
            return Err(HaError::UNSUPPORTED);
        }
        let is_packed = options & PACKED_OR_COMPRESSED != 0;
        let pointers = |bytes: usize| 1_u64.checked_shl(bytes as u32 * 8);
        base.max_data_file_length = match pointers(base.rec_reflength) {
            Some(n) if is_packed => n - 1,
            Some(n) => mi_safe_mul(base.pack_reclength as u64, n) - 1,
            None => u64::MAX,
        };
        let pages = pointers(base.key_reflength).map_or(u64::MAX, |n| n - 1);
        base.max_key_file_length = mi_safe_mul(MI_MIN_KEY_BLOCK_LENGTH as u64, pages);
        if options & HA_OPTION_COMPRESS_RECORD != 0 {
            base.max_key_length += 2;
        }
        base.max_key_length += base.key_reflength;
        let mut blocksize = IO_SIZE.min(GLOBAL.myisam_block_size.get() as usize);
        let mut keyinfo = Vec::with_capacity(keys);
        let mut ft2_keyinfo = MiKeydef::default();
        let mut have_rtree = false;
        for _ in 0..keys {
            let (mut key, keysegs) = MiKeydef::read(from);
            if keysegs * HA_KEYSEG_SIZE > from.0.len() || key.block_length < MI_MIN_KEY_BLOCK_LENGTH {
                return Err(HaError::CRASHED);
            }
            have_rtree |= key.key_alg == HA_KEY_ALG_RTREE;
            blocksize = blocksize.min(key.block_length);
            let mut segs = Vec::with_capacity(keysegs + 1);
            for _ in 0..keysegs {
                let mut seg = HaKeyseg::read(from);
                if seg.flag & HA_BLOB_PART != 0 && !is_packed {
                    return Err(HaError::CRASHED);
                }
                seg.resolve_charset()?;
                if !key.has(HA_SPATIAL) && seg.start > base.reclength {
                    return Err(HaError::CRASHED);
                }
                segs.push(seg);
            }
            if key.has(HA_SPATIAL) {
                let sides = segs.split_off(segs.len().checked_sub(SPDIMS * 2).ok_or(HaError::CRASHED)?);
                key.columns = std::mem::replace(&mut segs, sides);
            } else if key.has(HA_FULLTEXT) {
                let last = segs
                    .last()
                    .filter(|seg| seg.charset.is_some())
                    .ok_or(HaError::CRASHED)?;
                let parts = ft_keysegs(last);
                key.columns = std::mem::replace(&mut segs, parts.to_vec());
            }
            key.keysegs = segs.len();
            segs.push(HaKeyseg {
                key_type: END,
                length: base.rec_reflength,
                ..HaKeyseg::default()
            });
            key.seg = segs;
            if key.has(HA_FULLTEXT) {
                if ft2_keyinfo.seg.is_empty() {
                    let length = HA_FT_WLEN + base.rec_reflength;
                    ft2_keyinfo = MiKeydef {
                        keysegs: 1,
                        keylength: length,
                        minlength: length,
                        maxlength: length,
                        seg: key.seg[1..].to_vec(),
                        key_alg: key.key_alg,
                        block_length: key.block_length,
                        underflow_block_length: key.underflow_block_length,
                        block_size_index: key.block_size_index,
                        ..MiKeydef::default()
                    };
                    setup_key_functions(&mut ft2_keyinfo);
                }
                key.ftkey_nr = keyinfo.iter().filter(|k: &&MiKeydef| k.has(HA_FULLTEXT)).count() + 1;
            }
            setup_key_functions(&mut key);
            keyinfo.push(key);
        }
        if base.fields * MI_COLUMNDEF_SIZE > from.0.len() {
            return Err(HaError::CRASHED);
        }
        let mut rec = (0..base.fields)
            .map(|_| MiColumndef::read(from))
            .collect::<HaResult<Vec<_>>>()?;
        if rec.iter().map(|r| r.length).sum::<usize>() > base.reclength {
            return Err(HaError::CRASHED);
        }
        resolve_blobs(fields, &mut keyinfo, &mut rec);
        let margin = MI_INDEX_BLOCK_MARGIN * (blocksize * keys) as u64;
        base.margin_key_file_length = base.max_key_file_length - margin;
        if options & HA_OPTION_COMPRESS_RECORD != 0 {
            // storage/myisam/mi_packrec.cc
            return Err(HaError::UNSUPPORTED);
        }
        if is_packed {
            base.pack_reclength += base.pack_bits;
        }
        let data_path = file_name(name, MI_NAME_DEXT);
        let concurrent = GLOBAL.concurrent_insert.get() != 0
            && options & (HA_OPTION_READ_ONLY_DATA | HA_OPTION_TMP_TABLE) == 0
            && flags & HA_OPEN_TMP_TABLE == 0
            && !have_rtree;
        let state = Arc::new(state);
        let lock = if concurrent {
            ThrLock::with_status(Box::new(StatusHooks(state.clone())))
        } else {
            ThrLock::new()
        };
        let unique_file_name = unique.to_string_lossy().into_owned();
        Ok(MyisamShare {
            base,
            ft2_keyinfo,
            keyinfo,
            rec,
            key_cache: RwLock::new(multi_key_cache_search(&unique_file_name)),
            unique_file_name,
            data_file_name: real_path(&data_path).to_string_lossy().into_owned(),
            index_file_name: index_path.to_string_lossy().into_owned(),
            kfile: RwLock::new(KeyFile::new(kfile)),
            read_only,
            options,
            this_process: std::process::id(),
            last_process: Shared32::new(state.process.get()),
            last_version: Shared32::new(state.version.get().max(1)),
            is_log_table: Shared32::default(),
            changed: Shared32::default(),
            global_changed: Shared32::default(),
            not_flushed: Shared32::default(),
            temporary: Shared32::default(),
            delay_key_write: Shared32::default(),
            concurrent_insert: concurrent,
            has_checksum: options & HA_OPTION_CHECKSUM != 0,
            lock,
            intern_lock: Mutex::default(),
            key_root_lock: (0..keys).map(|_| RwLock::new(())).collect(),
            state,
        })
    }
}

/// `mi_open_datafile`
pub fn mi_open_datafile(path: &str, read_only: bool) -> HaResult<Arc<File>> {
    let opened = open_rw(Path::new(path), read_only).map_err(io_error)?;
    Ok(Arc::new(opened.0))
}

/// `mi_open_share`: another opening of a table, which `MYISAM_OPEN_LIST` may have open already. A table of a session's own (`HA_OPEN_TMP_TABLE`)
/// is opened for itself. `fields` are the columns, for the blobs among them.
pub fn mi_open(name: &str, flags: u32, fields: &[Field]) -> HaResult<MiInfo> {
    let unique = real_name(name, MI_NAME_IEXT);
    let mut open = MYISAM_OPEN_LIST.lock();
    let known = open
        .iter()
        .find(|s| s.unique_file_name == unique && s.last_version.get() != 0)
        .cloned();
    let (s, is_new) = match known {
        Some(s) => (s, false),
        None => (Arc::new(MyisamShare::open(name, flags, fields)?), true),
    };
    let dfile = mi_open_datafile(&s.data_file_name, s.read_only)?;
    if is_new {
        open.push(s.clone());
    }
    static OPENED: Shared32 = Shared32::new(0);
    let key_length = s.base.max_key_length;
    let mut info = MiInfo {
        state: s.state.state.clone(),
        append_insert_at_end: false,
        bulk_insert: None,
        ft1_to_ft2: None,
        dfile,
        buff: vec![0; s.base.max_key_block_length * 2 + MI_MAX_KEY_BUFF * 2],
        lastkey: vec![0; MI_MAX_KEY_BUFF + key_length],
        lastkey2: vec![0; MI_MAX_KEY_BUFF + key_length],
        save_lastkey: Vec::new(),
        search_key: vec![0; MI_MAX_KEY_BUFF + key_length],
        rnext_same_key: Vec::new(),
        rec_buff: vec![0; REC_BUFF_OFFSET * 3 + s.base.pack_reclength.max(key_length)],
        page_buffs: Vec::new(),
        int_keypos: 0,
        int_maxpos: 0,
        int_nod_flag: 0,
        int_keytree_version: 0,
        read_key_only: false,
        // MySQL takes the number of the file.
        this_unique: OPENED.next(),
        last_unique: s.state.unique.get(),
        this_loop: 0,
        last_loop: s.state.update_count.get(),
        lastpos: HA_OFFSET_ERROR,
        nextpos: 0,
        save_lastpos: 0,
        last_keypage: 0,
        last_search_keypage: 0,
        dupp_key_pos: 0,
        checksum: 0,
        opt_flag: READ_CHECK_USED,
        update: HA_STATE_NEXT_FOUND | HA_STATE_PREV_FOUND,
        lastinx: 0,
        save_lastinx: 0,
        save_update: 0,
        lastkey_length: 0,
        last_rkey_length: 0,
        last_key_func: RkeyFunction::ReadKeyExact,
        errkey: -1,
        lock_type: LockType::Unlock,
        quick_mode: false,
        page_changed: true,
        buff_used: false,
        set_rnext_same_key: false,
        thread_id: 0,
        reports: Vec::new(),
        lock: ThrLockData::new(s.lock.clone()),
        s: s.clone(),
    };
    let mut intern = s.intern_lock.lock();
    intern.reopen += 1;
    let locks = &s.state.locks;
    if s.read_only {
        info.lock_type = LockType::Read;
        locks.r_locks.add(1);
        locks.tot_locks.add(1);
    }
    if flags & HA_OPEN_TMP_TABLE != 0 || s.options & HA_OPTION_TMP_TABLE != 0 {
        s.temporary.set(1);
        s.delay_key_write.set(1);
        locks.w_locks.add(1);
        locks.tot_locks.add(1);
        info.lock_type = LockType::Write;
    }
    // `delay_key_write` ALL is for every table, ON for those that ask for it.
    let delayed = match GLOBAL.delay_key_write.get() {
        1 => s.options & HA_OPTION_DELAY_KEY_WRITE != 0,
        n => n == 2,
    };
    if delayed {
        s.delay_key_write.set(1);
    }
    drop(intern);
    Ok(info)
}

/// The blobs of a record lie beside it: which one a column or a part of a key is, from its place in the record.
fn resolve_blobs(fields: &[Field], keys: &mut [MiKeydef], columns: &mut [MiColumndef]) {
    let blob_at = |offset: usize| {
        let field = fields
            .iter()
            .find(|f| f.flags & BLOB_FLAG != 0 && f.offset as usize == offset);
        field.map_or(0, |f| f.blob_index.into())
    };
    for key in keys {
        for seg in key.seg.iter_mut().chain(&mut key.columns) {
            if seg.flag & HA_BLOB_PART != 0 {
                seg.blob = blob_at(seg.start);
            }
        }
    }
    let mut offset = 0;
    for column in columns {
        if column.field_type == EnFieldtype::Blob {
            column.blob = blob_at(offset);
        }
        offset += column.length;
    }
}

/// `mi_disable_indexes`
pub fn mi_disable_indexes(info: &MiInfo) {
    info.s.state.key_map.set(0);
}

/// `mi_enable_indexes`: of an empty table.
pub fn mi_enable_indexes(info: &mut MiInfo) -> HaResult<()> {
    let s = info.s.clone();
    let state = &s.state.state;
    if state.data_file_length.get() != 0 || state.key_file_length.get() != s.base.keystart {
        return Err(info.crashed());
    }
    s.state.key_map.set(mi_get_mask_all_keys_active(s.base.keys));
    Ok(())
}

/// `mi_indexes_are_disabled`
pub fn mi_indexes_are_disabled(s: &MyisamShare) -> bool {
    s.base.keys != 0 && s.state.key_map.get() != mi_get_mask_all_keys_active(s.base.keys)
}
