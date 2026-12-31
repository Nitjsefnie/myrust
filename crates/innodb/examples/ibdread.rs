//! Prints every row of every index of the tables in one tablespace file: `ibdread FILE.ibd [database/table]`.
//! With `--pool` before the file it is read through a small buffer pool. With `--rewrite` each page of it is only
//! made dirty and written again, by way of a doublewrite file beside it: not a byte may change.
//! `--recover` mends its torn pages from the doublewrite files beside it.
//!
//! Before the rows of an index stands a line `#index`, tab, table, index, whether it is clustered, then each field as
//! `name:prefix length:type`. NULL is `\N`. Virtual columns appear in secondary indexes only.
//! Of the system tablespace and of an undo tablespace it prints the headers.

#[path = "../tests/common/mod.rs"]
mod common;

use std::io::Write;
use std::path::Path;
use std::sync::atomic::Ordering::Relaxed;

use common::*;
use innodb::buf0buf::*;
use innodb::buf0dblwr::*;
use innodb::buf0flu::*;
use innodb::dict0sdi::*;
use innodb::fil0fil::*;
use innodb::fil0types::*;
use innodb::fsp0fsp::*;
use innodb::fsp0types::*;
use innodb::fut0lst::*;
use innodb::mach0data::*;
use innodb::page0page::*;
use innodb::row0sel::*;
use innodb::sync0rw::*;
use innodb::trx0sys::*;
use innodb::trx0undo::*;
use innodb::univ::*;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args: Vec<_> = std::env::args().skip(1).collect();
    let mode = args[0].starts_with("--").then(|| args.remove(0));
    let file = Datafile::open_read_only(Path::new(&args[0]))?;
    srv_page_size_set(file.page_size.logical);
    let table = args.get(1).map(String::as_str);
    let Some(mode) = mode else {
        return rows(&file, &file, table);
    };
    let path = Path::new(&args[0]);
    let dir = path.parent().filter(|d| *d != Path::new("")).unwrap_or(Path::new("."));
    let name = path.file_name().ok_or("no file name")?.to_string_lossy();
    fil_init(dir, 10);
    let space = fil_space_create(&name, file.space_id, file.flags, FIL_TYPE_TABLESPACE).ok_or("space")?;
    fil_node_create(&space, &name, file.size);
    if mode == "--recover" {
        let copies = Pages::load(dir)?;
        println!("{} copies, {} pages mended", copies.len(), copies.recover(&space)?);
        return Ok(());
    }
    if mode == "--pool" {
        let pool = buf_pool_init(100 * srv_page_size(), dblwr_t::disabled(), |_| ())?;
        rows(&pool, &file, table)?;
    } else {
        let pool = buf_pool_init(100 * srv_page_size(), dblwr_t::open(dir)?, |_| ())?;
        let cleaner = buf_flush_page_cleaner::start(pool)?;
        for n in 0..file.size {
            let mut g = pool.page_get(page_id_t::new(file.space_id, n), RW_X_LATCH)?;
            // A page of zeros was never written and has no checksum.
            if g.data().iter().all(|&b| b == 0) {
                continue;
            }
            g.data_mut();
            g.note_modification(0, 0);
        }
        cleaner.stop();
        pool.flush_sync(lsn_t::MAX);
        println!(
            "{} pages of {} written",
            pool.stat.n_pages_written.load(Relaxed),
            file.size
        );
    }
    buf_pool_free();
    fil_close_all_files();
    Ok(())
}

fn rows<S: PageSource>(src: &S, file: &Datafile, table: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    let sdi = if file.space_id == TRX_SYS_SPACE {
        None
    } else {
        dict_sdi_read_all(src, file.space_id)?
    };
    let Some(sdi) = sdi else { return headers(file) };
    for (typ, _, json) in sdi {
        if typ != SDI_TYPE_TABLE {
            continue;
        }
        let Some(info) = table_from_sdi(&json, file.space_id) else {
            continue;
        };
        if table.is_some_and(|n| *n != info.table.name) {
            continue;
        }
        for index in &info.table.indexes {
            write!(
                out,
                "#index\t{}\t{}\t{}",
                info.table.name,
                index.name,
                index.is_clustered() as u8
            )?;
            let mut fields = Vec::new();
            for (i, f) in index.fields[..index.n_fields].iter().enumerate() {
                let c = &f.col;
                let s = if c.is_virtual() {
                    &info.v_show[c.ind as usize]
                } else {
                    &info.show[c.ind as usize]
                };
                if s.typ != 0 && (!index.is_clustered() || f.prefix_len == 0) {
                    write!(out, "\t{}:{}:{}", s.name, f.prefix_len, s.typ)?;
                    fields.push((i, s));
                }
            }
            writeln!(out)?;
            let mut value = Vec::new();
            let mut entry = Default::default();
            row_scan_index(src, index, |p, rec, offsets| {
                rebuild(p, rec, index, offsets, &mut entry);
                for (n, (i, s)) in fields.iter().enumerate() {
                    value.clear();
                    let some = row_sel_fetch_field(src, index, p, rec, offsets, *i, &mut value)?;
                    let sep = if n == 0 { "" } else { "\t" };
                    let v = match some {
                        false => "\\N".into(),
                        true if index.is_spatial() && n == 0 => hex(&value),
                        true => text(s, &value)
                            .replace('\\', "\\\\")
                            .replace('\t', "\\t")
                            .replace('\n', "\\n"),
                    };
                    write!(out, "{sep}{v}").unwrap();
                }
                writeln!(out).unwrap();
                Ok(true)
            })?;
            let segs = src.with_page(page_id_t::new(file.space_id, index.page), |p| {
                [PAGE_BTR_SEG_LEAF, PAGE_BTR_SEG_TOP].map(|o| fseg_header_read(p, PAGE_HEADER + o))
            })?;
            let mut pages = (0, 0);
            for s in segs {
                let (reserved, used) = fseg_n_reserved_pages(src, s)?;
                pages = (pages.0 + reserved, pages.1 + used);
            }
            assert!(!fseg_page_is_free(src, file.space_id, index.page)?);
            writeln!(out, "#pages\t{}\t{}", pages.0, pages.1)?;
        }
    }
    assert_eq!(file.page_size, page_size_t::from_flags(file.flags));
    Ok(())
}

fn headers(file: &Datafile) -> Result<(), Box<dyn std::error::Error>> {
    let id = |no| page_id_t::new(file.space_id, no);
    let rsegs = if file.space_id == TRX_SYS_SPACE {
        use dict_hdr::*;
        file.with_page(id(FSP_DICT_HDR_PAGE_NO), |p| {
            let n = |o| mach_read_from_8(p, DICT_HDR + o);
            println!(
                "next row, table, index: {} {} {}",
                n(DICT_HDR_ROW_ID),
                n(DICT_HDR_TABLE_ID),
                n(DICT_HDR_INDEX_ID)
            );
            println!("max space: {}", mach_read_from_4(p, DICT_HDR + DICT_HDR_MAX_SPACE_ID));
        })?;
        file.with_page(id(TRX_SYS_PAGE_NO), |p| {
            println!("transaction number: {}", trx_sys_read_trx_id_store(p));
            (0..TRX_SYS_N_RSEGS)
                .filter_map(|i| trx_sysf_rseg_get(p, i))
                .map(|r| r.page_no)
                .collect()
        })?
    } else {
        file.with_page(id(FSP_RSEG_ARRAY_PAGE_NO), trx_rseg_array_read)?
            .ok_or("no rollback segments")?
    };
    let (mut history, mut logs) = (0, 0);
    for &r in &rsegs {
        let undo: Vec<_> = file.with_page(id(r), |p| {
            history += flst_get_len(p, TRX_RSEG + TRX_RSEG_HISTORY);
            (0..trx_rseg_n_slots(p.len()))
                .map(|n| trx_rsegf_get_nth_undo(p, n))
                .filter(|&u| u != FIL_NULL)
                .collect()
        })?;
        for u in undo {
            file.with_page(id(u), |p| {
                assert_eq!(fil_page_get_type(p), FIL_PAGE_UNDO_LOG);
                assert!(mach_read_from_2(p, TRX_UNDO_SEG_HDR + TRX_UNDO_STATE) <= TRX_UNDO_PREPARED_IN_TC);
                logs += trx_undo_logs(p).len();
            })?;
        }
    }
    println!(
        "rollback segments: {}, undo logs: {logs}, history: {history}",
        rsegs.len()
    );
    Ok(())
}
