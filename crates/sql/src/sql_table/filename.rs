// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_table.cc (filename_to_tablename, tablename_to_filename, build_table_filename,
// build_tmptable_filename), mysys/my_access.cc (check_if_legal_tablename).

//! Names of tables and databases as they are in the file system.

use session::GLOBAL;
use strings::{my_charset_filename, my_charset_utf8mb3_general_ci as system_charset_info, my_convert};

/// `tmp_file_prefix`: how the name of a table begins that a statement makes for itself.
pub const TMP_FILE_PREFIX: &str = "#sql";
/// The path of the table is its name as it is (`FN_IS_TMP`), for `build_table_filename`.
pub const FN_IS_TMP: u32 = 3;
/// `mysql_data_home`: the server works in its data directory.
const MYSQL_DATA_HOME: &str = "./";
/// `FN_REFLEN`
pub const FN_REFLEN: usize = 512;

/// Names that Windows keeps for itself.
const RESERVED_NAMES: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1", "LPT2",
    "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// `filename_to_tablename`; the second value is `false` if the file name is not one of the server's.
pub fn filename_to_tablename(from: &str) -> (String, bool) {
    if from.starts_with(TMP_FILE_PREFIX) {
        return (from.into(), true);
    }
    let mut to = vec![0; from.len() * 3 + 1];
    let (length, errors) = my_convert(&mut to, system_charset_info, from.as_bytes(), my_charset_filename);
    to.truncate(length);
    (String::from_utf8_lossy(&to).into_owned(), errors == 0)
}

/// `tablename_to_filename`
pub fn tablename_to_filename(from: &str) -> String {
    let mut to = vec![0; from.len() * 5 + 6];
    let (length, _) = my_convert(&mut to, my_charset_filename, from.as_bytes(), system_charset_info);
    to.truncate(length);
    let mut to = String::from_utf8_lossy(&to).into_owned();
    if RESERVED_NAMES.iter().any(|name| to.eq_ignore_ascii_case(name)) {
        to += "@@@";
    }
    to
}

/// `build_table_filename`: `./db/table` and what stands behind it; with an empty table the directory, `./db/`.
pub fn build_table_filename(db: &str, table_name: &str, ext: &str, flags: u32) -> String {
    let table = if flags & FN_IS_TMP != 0 {
        table_name.to_owned()
    } else {
        tablename_to_filename(table_name)
    };
    format!("{MYSQL_DATA_HOME}{}/{table}{ext}", tablename_to_filename(db))
}

/// `build_tmptable_filename`: where a temporary table lies; `number` counts those of the session.
pub fn build_tmptable_filename(thread_id: u32, number: u32) -> String {
    let dir = GLOBAL.tmpdir.get();
    let dir = dir.as_deref().map(String::from_utf8_lossy).unwrap_or_default();
    let pid = std::process::id();
    let dir = dir.trim_end_matches('/');
    format!("{dir}/{TMP_FILE_PREFIX}{pid:x}_{thread_id:x}_{number:x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_go_there_and_back() {
        // The names of directories that MySQL 9.7.4 made.
        for (name, file) in [
            ("abc_9", "abc_9"),
            ("a-b c$", "a@002db@0020c@0024"),
            ("näme with `ticks", "n@0kme@0020with@0020@0060ticks"),
            ("日本", "@65e5@672c"),
            ("Ω", "@7P"),
            ("Жß", "@M0@1j"),
            ("Ａ", "@A@"),
            ("ῴ", "@1ff4"),
            ("con", "con@@@"),
        ] {
            assert_eq!(tablename_to_filename(name), file);
            if name != "con" {
                assert_eq!(filename_to_tablename(file), (name.into(), true));
            }
        }
        assert!(!filename_to_tablename("a-b").1);
    }
}
