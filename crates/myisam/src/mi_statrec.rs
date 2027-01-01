// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/myisam/mi_statrec.cc, storage/myisam/mi_checksum.cc.

//! Rows that are all of one length. The first byte of a deleted one is 0, and behind it stands the place of the one deleted before.

use crate::mi_dynrec::{blob_length, varchar_pack_length};
use crate::myisamdef::*;
use errors::HaError;
use handler::*;
use std::os::unix::fs::FileExt;

impl MiInfo {
    /// `file_read`, `file_write`
    pub fn file_read(&self, buff: &mut [u8], pos: u64) -> HaResult<()> {
        self.dfile.read_exact_at(buff, pos).map_err(io_error)
    }

    pub fn file_write(&self, buff: &[u8], pos: u64) -> HaResult<()> {
        self.dfile.write_all_at(buff, pos).map_err(io_error)
    }

    /// `_mi_write_static_record`
    pub fn write_static_record(&mut self, s: &MyisamShare, record: &Record) -> HaResult<()> {
        let base = &s.base;
        let row = &record.buf[..base.reclength];
        let state = self.state.clone();
        let filepos = s.state.dellink.get();
        if filepos != HA_OFFSET_ERROR && !self.append_insert_at_end {
            let mut next = [0; 8];
            let next = &mut next[..base.rec_reflength];
            self.file_read(next, filepos + 1)?;
            s.state.dellink.set(s.rec_pos(next));
            state.del.sub(1);
            state.empty.sub(base.pack_reclength as u64);
            return self.file_write(row, filepos);
        }
        let end = state.data_file_length.get();
        if end > base.max_data_file_length - base.pack_reclength as u64 {
            return Err(HaError::RECORD_FILE_FULL);
        }
        self.file_write(row, end)?;
        if base.pack_reclength != base.reclength {
            self.file_write(
                &[0; 9][..base.pack_reclength - base.reclength],
                end + base.reclength as u64,
            )?;
        }
        state.data_file_length.add(base.pack_reclength as u64);
        s.state.split.add(1);
        Ok(())
    }

    /// `_mi_update_static_record`
    pub fn update_static_record(&mut self, s: &MyisamShare, pos: u64, record: &Record) -> HaResult<()> {
        self.file_write(&record.buf[..s.base.reclength], pos)
    }

    /// `_mi_delete_static_record`
    pub fn delete_static_record(&mut self, s: &MyisamShare) -> HaResult<()> {
        self.state.del.add(1);
        self.state.empty.add(s.base.pack_reclength as u64);
        let mut head = [0; 9];
        let head = &mut head[..1 + s.base.rec_reflength];
        s.dpointer(&mut head[1..], s.state.dellink.get());
        s.state.dellink.set(self.lastpos);
        self.file_write(head, self.lastpos)
    }

    /// `_mi_cmp_static_record`: the row is still the one that was read.
    pub fn cmp_static_record(&mut self, s: &MyisamShare, old: &Record) -> HaResult<()> {
        if self.opt_flag & READ_CHECK_USED == 0 {
            return Ok(());
        }
        let mut buff = std::mem::take(&mut self.rec_buff);
        let read = self.file_read(&mut buff[..s.base.reclength], self.lastpos);
        let is_same = buff[..s.base.reclength] == old.buf[..s.base.reclength];
        self.rec_buff = buff;
        read?;
        if is_same { Ok(()) } else { Err(HaError::RECORD_CHANGED) }
    }

    /// `_mi_read_static_record`
    pub fn read_static_record(&mut self, s: &MyisamShare, pos: u64, record: &mut Record) -> HaResult<()> {
        self.file_read(&mut record.buf[..s.base.reclength], pos)?;
        if record.buf[0] == 0 {
            return Err(HaError::RECORD_DELETED);
        }
        self.update |= HA_STATE_AKTIV;
        Ok(())
    }

    /// `_mi_read_rnd_static_record`
    pub fn read_rnd_static_record(&mut self, s: &MyisamShare, record: &mut Record, pos: u64) -> HaResult<()> {
        if pos >= self.state.data_file_length.get() {
            return Err(HaError::END_OF_FILE);
        }
        self.lastpos = pos;
        self.nextpos = pos + s.base.pack_reclength as u64;
        self.read_static_record(s, pos, record)
    }
}

/// `my_checksum`: that of zlib, going on from `crc`.
pub fn my_checksum(crc: u32, bytes: &[u8]) -> u32 {
    static TABLE: [u32; 256] = {
        let mut table = [0; 256];
        let mut i = 0;
        while i < 256 {
            let mut c = i as u32;
            let mut bit = 0;
            while bit < 8 {
                c = if c & 1 != 0 { 0xedb8_8320 ^ (c >> 1) } else { c >> 1 };
                bit += 1;
            }
            table[i] = c;
            i += 1;
        }
        table
    };
    !(bytes.iter()).fold(!crc, |crc, &b| {
        TABLE[((crc ^ u32::from(b)) & 255) as usize] ^ (crc >> 8)
    })
}

impl MyisamShare {
    /// `mi_checksum`, `mi_static_checksum`
    pub fn calc_checksum(&self, record: &Record) -> u32 {
        if self.options & HA_OPTION_PACK_RECORD == 0 {
            return my_checksum(0, &record.buf[..self.base.reclength]);
        }
        let (mut crc, mut from) = (0, 0);
        for rec in &self.rec {
            let value = &record.buf[from..from + rec.length];
            let value = match rec.field_type {
                EnFieldtype::Blob => &record.blobs[rec.blob][..blob_length(&value[..rec.length - BLOB_REF_LENGTH])],
                EnFieldtype::Varchar => {
                    let pack_length = varchar_pack_length(rec.length - 1);
                    &value[pack_length..][..blob_length(&value[..pack_length])]
                }
                _ => value,
            };
            crc = my_checksum(crc, value);
            from += rec.length;
        }
        crc
    }
}
