// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/handler/ha_innodb.cc (create_table_info_t), storage/innobase/handler/ha_innodb.h.

//! What CREATE TABLE and ALTER TABLE ask of InnoDB: whether the options fit together, in which tablespace the table goes, and the flags
//! that come of it.

use handler::*;
use innodb::dict0mem::*;
use innodb::fil0fil::*;
use innodb::fil0path::*;
use innodb::fsp0types::*;
use innodb::univ::*;
use session::{GLOBAL, Severity, Thd};

use errors::*;

/// `dict_sys_t::s_file_per_table_name`, `s_sys_space_name`, `s_temp_space_name`
pub(crate) const FILE_PER_TABLE_NAME: &str = "innodb_file_per_table";
pub(crate) const SYS_SPACE_NAME: &str = "innodb_system";
pub(crate) const TEMP_SPACE_NAME: &str = "innodb_temporary";

/// `create_table_info_t`
pub(crate) struct create_table_info_t<'a> {
    pub thd: &'a mut Thd,
    pub info: &'a HaCreateInfo,
    pub is_temp: bool,
    /// `schema/table`
    pub table_name: String,
    /// `m_use_shared_space`, `m_allow_file_per_table`, `m_use_file_per_table`, `m_use_data_dir`
    pub use_shared_space: bool,
    allow_file_per_table: bool,
    pub use_file_per_table: bool,
    pub use_data_dir: bool,
    /// `DICT_TF_…`
    pub flags: u32,
    /// `m_remote_path`: DATA DIRECTORY
    pub remote_path: Option<String>,
}

/// `is_shared_tablespace`
pub(crate) fn is_shared_tablespace(name: Option<&str>) -> bool {
    !matches!(name, None | Some("" | FILE_PER_TABLE_NAME))
}

/// `tablespace_is_shared_space`
pub(crate) fn tablespace_is_shared_space(info: &HaCreateInfo) -> bool {
    is_shared_tablespace(info.tablespace.as_deref())
}

/// `tablespace_is_general_space`
fn tablespace_is_general_space(info: &HaCreateInfo) -> bool {
    let name = info.tablespace.as_deref();
    tablespace_is_shared_space(info) && !matches!(name, Some(TEMP_SPACE_NAME | SYS_SPACE_NAME))
}

/// `get_row_format_name`
fn get_row_format_name(row_type: RowType) -> &'static str {
    match row_type {
        RowType::Compact => "ROW_FORMAT=COMPACT",
        RowType::Compressed => "ROW_FORMAT=COMPRESSED",
        RowType::Dynamic => "ROW_FORMAT=DYNAMIC",
        RowType::Redundant => "ROW_FORMAT=REDUNDANT",
        _ => "NOT USED",
    }
}

/// `Encryption::is_none`
pub(crate) fn encryption_is_none(value: &[u8]) -> bool {
    value.is_empty() || value.eq_ignore_ascii_case(b"n")
}

fn encryption_is_valid(value: &[u8]) -> bool {
    encryption_is_none(value) || value.eq_ignore_ascii_case(b"y")
}

/// The row format of a table that names none: `innodb_default_row_format`
pub(crate) fn default_row_format() -> RowType {
    match GLOBAL.innodb_default_row_format.get() {
        0 => RowType::Redundant,
        1 => RowType::Compact,
        _ => RowType::Dynamic,
    }
}

/// `ha_innobase::get_real_row_type`
pub(crate) fn get_real_row_type(info: &HaCreateInfo) -> RowType {
    let is_temp = info.options & HA_LEX_CREATE_TMP_TABLE != 0;
    let may_compress = !is_temp && (GLOBAL.innodb_file_per_table.get() || tablespace_is_shared_space(info));
    let mut asked = info.row_type;
    if asked == RowType::Default && info.key_block_size != 0 && may_compress {
        asked = RowType::Compressed;
    }
    match asked {
        RowType::Redundant | RowType::Dynamic | RowType::Compact => asked,
        RowType::Compressed if may_compress => asked,
        RowType::Default => default_row_format(),
        _ => RowType::Dynamic,
    }
}

const MIB: u64 = 1 << 20;

/// `validate_autoextend_size_value`. The error is told, and its number given back.
pub(crate) fn validate_autoextend_size_value(thd: &mut Thd, size: u64) -> Result<(), u32> {
    // `FSP_FREE_ADD` extents
    let step = 4 * u64::from(fsp_extent_size(srv_page_size())) * srv_page_size() as u64;
    let max = 4096 * MIB;
    if !(step..=max).contains(&size) {
        let args = [(step / MIB).into(), (max / MIB).into()];
        let _ = thd.my_error(ER_INNODB_AUTOEXTEND_SIZE_OUT_OF_RANGE, &args);
        return Err(ER_INNODB_AUTOEXTEND_SIZE_OUT_OF_RANGE);
    }
    if size % step != 0 {
        let _ = thd.my_error(ER_INNODB_INVALID_AUTOEXTEND_SIZE_VALUE, &[(step / MIB).into()]);
        return Err(ER_INNODB_INVALID_AUTOEXTEND_SIZE_VALUE);
    }
    Ok(())
}

/// `my_printf_error`
pub(crate) fn printf_error(thd: &mut Thd, code: u32, text: &str) {
    let _ = thd.my_message(code, text.as_bytes().to_vec());
}

impl<'a> create_table_info_t<'a> {
    /// `set_tablespace_type`. `altered_is_file_per_table`: the table that ALTER TABLE changes has a file of its own.
    pub fn new(thd: &'a mut Thd, info: &'a HaCreateInfo, table_name: &str, altered_is_file_per_table: bool) -> Self {
        let use_shared_space = tablespace_is_shared_space(info);
        let allow_file_per_table = GLOBAL.innodb_file_per_table.get()
            || altered_is_file_per_table
            || info.tablespace.as_deref() == Some(FILE_PER_TABLE_NAME);
        let is_temp = info.options & HA_LEX_CREATE_TMP_TABLE != 0;
        let use_file_per_table = allow_file_per_table && !is_temp && !use_shared_space;
        let directory = info.data_file_name.as_ref().filter(|d| !d.is_empty());
        create_table_info_t {
            use_data_dir: use_file_per_table && directory.is_some(),
            thd,
            info,
            is_temp,
            table_name: table_name.into(),
            use_shared_space,
            allow_file_per_table,
            use_file_per_table,
            flags: 0,
            remote_path: None,
        }
    }

    fn warn(&mut self, text: &str) {
        let text = text.as_bytes().to_vec();
        self.thd
            .push_warning_text(Severity::Warning, ER_ILLEGAL_HA_CREATE_OPTION, text);
    }

    fn refuse(&mut self, text: &str) -> bool {
        printf_error(self.thd, ER_ILLEGAL_HA_CREATE_OPTION, text);
        false
    }

    fn data_directory(&self) -> Option<String> {
        let directory = self.info.data_file_name.as_ref().filter(|d| !d.is_empty());
        directory.map(|d| String::from_utf8_lossy(d).into_owned())
    }

    /// `create_option_data_directory_is_valid`. `ignore`: it is ignored if it is not.
    fn data_directory_is_valid(&mut self, directory: &str, ignore: bool) -> bool {
        let mut is_valid = true;
        if !self.use_shared_space && !self.allow_file_per_table {
            self.warn("InnoDB: DATA DIRECTORY requires innodb_file_per_table.");
            is_valid = false;
        }
        if self.is_temp {
            self.warn("InnoDB: DATA DIRECTORY cannot be used for TEMPORARY tables.");
            is_valid = false;
        }
        if self.info.tablespace.is_some() {
            return is_valid;
        }
        let path = fil_path_of_table(directory, &self.table_name);
        let dir = fil_path_dirname(&path).to_owned();
        let mut wrong = |text: &str| {
            is_valid = false;
            if ignore {
                let text = format!(
                    "{text} The DATA DIRECTORY location will be ignored and the file will be put into the default datadir location."
                );
                self.thd
                    .push_warning_text(Severity::Warning, ER_WRONG_FILE_NAME, text.into_bytes());
            } else {
                printf_error(self.thd, ER_WRONG_FILE_NAME, text);
            }
        };
        let undo = fil_system().undo_dir_if_unique();
        if undo.is_some_and(|u| fil_path_is_same_as(u, &dir) || fil_path_is_ancestor(u, &dir)) {
            wrong("The DATA DIRECTORY location cannot be the undo directory.");
        }
        let in_datadir = fil_path_is_same_as("./", &dir);
        if in_datadir {
            wrong("The DATA DIRECTORY location cannot be the datadir.");
        }
        if !in_datadir && !fil_path_is_ancestor("./", &dir) && !fil_path_is_known(&dir) {
            wrong("The DATA DIRECTORY location must be in a known directory.");
        }
        is_valid
    }

    /// `create_option_tablespace_is_valid`
    fn tablespace_is_valid(&mut self) -> bool {
        let info = self.info;
        let name = info.tablespace.as_deref().unwrap_or_default();
        let is_file_per_table = name == FILE_PER_TABLE_NAME;
        let is_general = tablespace_is_general_space(info);
        if self.is_temp && (is_file_per_table || name == TEMP_SPACE_NAME) {
            if self.thd.variables.innodb_strict_mode && is_file_per_table {
                return self.refuse(&format!(
                    "InnoDB: TABLESPACE={name} option is disallowed for temporary tables with INNODB_STRICT_MODE=ON. This option is \
                     deprecated and will be removed in a future release"
                ));
            }
            self.warn(&format!(
                "InnoDB: TABLESPACE={name} option is ignored. All temporary tables are created in a session temporary tablespace. This \
                 option is deprecated and will be removed in a future release."
            ));
        }
        if !encryption_is_valid(&info.encrypt_type) {
            let _ = self.thd.my_error(ER_INVALID_ENCRYPTION_OPTION, &[]);
            return false;
        }
        let of_system = !self.use_shared_space && !self.use_file_per_table || self.use_shared_space && !is_general;
        if of_system {
            if !encryption_is_none(&info.encrypt_type) {
                return self.refuse("InnoDB : ENCRYPTION=Y is not accepted for system tablespace.");
            }
            if info.autoextend_size > 0 && (!self.use_shared_space || info.autoextend_size_change) {
                return self.refuse("InnoDB : AUTOEXTEND_SIZE is not accepted for system tablespace.");
            }
        }
        if !self.is_temp
            && is_general
            && self.use_shared_space
            && info.autoextend_size_change
            && info.autoextend_size > 0
        {
            let _ = self
                .thd
                .my_error(ER_INNODB_INCOMPATIBLE_WITH_TABLESPACE, &["AUTOEXTEND_SIZE".into()]);
            return false;
        }
        if info.autoextend_size > 0 && validate_autoextend_size_value(self.thd, info.autoextend_size).is_err() {
            return false;
        }
        if !self.use_shared_space {
            return true;
        }
        self.shared_space_is_valid(name)
    }

    fn shared_space_is_valid(&mut self, name: &str) -> bool {
        let Some(space) = fil_space_get_by_name(name) else {
            let text = format!("InnoDB: A general tablespace named `{name}` cannot be found.");
            printf_error(self.thd, ER_TABLESPACE_MISSING, &text);
            return false;
        };
        if fsp_is_undo_tablespace(space.id) && space.id != TRX_SYS_SPACE {
            let text = "InnoDB: An undo tablespace cannot contain tables.";
            printf_error(self.thd, ER_WRONG_TABLESPACE_NAME, text);
            return false;
        }
        let flags = space.flags();
        if fsp_is_file_per_table(space.id, flags) {
            return self.refuse(&format!(
                "InnoDB: Tablespace `{name}` is file-per-table so no other table can be added to it."
            ));
        }
        let is_create_table = self.thd.sql_command == session::Sqlcom::CreateTable;
        if is_create_table && self.data_directory().is_some() {
            return self.refuse("InnoDB: DATA DIRECTORY cannot be used with a TABLESPACE assignment.");
        }
        let is_compressed = self.info.key_block_size != 0 || self.info.row_type == RowType::Compressed;
        let is_temporary_space = fsp_is_system_temporary(space.id);
        if self.is_temp {
            if !is_temporary_space {
                return self.refuse(&format!("InnoDB: Tablespace `{name}` cannot contain TEMPORARY tables."));
            }
            if is_compressed {
                return self.refuse(&format!(
                    "InnoDB: Temporary tablespace `{name}` cannot contain COMPRESSED tables."
                ));
            }
        } else if is_temporary_space {
            return self.refuse(&format!(
                "InnoDB: Tablespace `{name}` can only contain TEMPORARY tables."
            ));
        }
        let needed = match self.info.key_block_size {
            0 if is_compressed => (srv_page_size() / 2).min(UNIV_ZIP_SIZE_MAX),
            0 => srv_page_size(),
            kib => kib as usize * 1024,
        };
        let physical = space.page_size().physical;
        if is_compressed && physical == srv_page_size() {
            return self.refuse(&format!(
                "InnoDB: Tablespace `{name}` cannot contain a COMPRESSED table"
            ));
        }
        if needed != physical {
            return self.refuse(&format!(
                "InnoDB: Tablespace `{name}` uses block size {physical} and cannot contain a table with physical page size {needed}"
            ));
        }
        true
    }

    /// `create_option_compression_is_valid`
    fn compression_is_valid(&mut self) -> bool {
        let compress = String::from_utf8_lossy(&self.info.compress).into_owned();
        if compress.is_empty() {
            return true;
        }
        // `Compression::check`
        if !["none", "zlib", "lz4"].iter().any(|n| compress.eq_ignore_ascii_case(n)) {
            let text = format!("InnoDB: Unsupported compression algorithm '{compress}'");
            self.thd
                .push_warning_text(Severity::Warning, ER_UNSUPPORTED_EXTENSION, text.into_bytes());
            return false;
        }
        if compress.eq_ignore_ascii_case("none") {
            return true;
        }
        let unsupported = HaError::UNSUPPORTED.0 as u32;
        let (code, what) = match () {
            () if self.info.key_block_size != 0 || self.info.row_type == RowType::Compressed => {
                let what = "with row_format=compressed or key_block_size > 0";
                (ER_UNSUPPORTED_EXTENSION, what)
            }
            () if self.is_temp => (unsupported, "for temporary tables"),
            () if tablespace_is_general_space(self.info) => (unsupported, "for shared general tablespaces"),
            () if !self.use_file_per_table => (unsupported, "for the system tablespace"),
            () => return true,
        };
        let text = format!("InnoDB: Page Compression is not supported {what}");
        self.thd.push_warning_text(Severity::Warning, code, text.into_bytes());
        false
    }

    /// `create_options_are_invalid`: the option that does not fit
    pub fn create_options_are_invalid(&mut self) -> Option<&'static str> {
        let info = self.info;
        if !self.tablespace_is_valid() {
            return Some("TABLESPACE");
        }
        if !self.use_shared_space && !self.thd.variables.innodb_strict_mode {
            return None;
        }
        let mut wrong = None;
        let (row_format, kbs) = (info.row_type, info.key_block_size);
        if kbs != 0 {
            if self.is_temp {
                let _ = self.thd.my_error(ER_UNSUPPORT_COMPRESSED_TEMPORARY_TABLE, &[]);
                return Some("KEY_BLOCK_SIZE");
            }
            if matches!(kbs, 1 | 2 | 4 | 8 | 16) {
                let max = (srv_page_size() / 1024).min(16) as u32;
                if kbs > max {
                    self.warn(&format!("InnoDB: KEY_BLOCK_SIZE={kbs} cannot be larger than {max}."));
                    wrong = Some("KEY_BLOCK_SIZE");
                }
                if !self.use_shared_space && !self.allow_file_per_table {
                    self.warn("InnoDB: KEY_BLOCK_SIZE requires innodb_file_per_table.");
                    wrong = Some("KEY_BLOCK_SIZE");
                }
            } else {
                self.warn(&format!(
                    "InnoDB: invalid KEY_BLOCK_SIZE = {kbs}. Valid values are [1, 2, 4, 8, 16]"
                ));
                wrong = Some("KEY_BLOCK_SIZE");
            }
        }
        match row_format {
            RowType::Compressed => {
                if self.is_temp {
                    let _ = self.thd.my_error(ER_UNSUPPORT_COMPRESSED_TEMPORARY_TABLE, &[]);
                    return Some("ROW_FORMAT");
                }
                if !self.use_shared_space && !self.allow_file_per_table {
                    let name = get_row_format_name(row_format);
                    self.warn(&format!("InnoDB: {name} requires innodb_file_per_table."));
                    wrong = Some("ROW_FORMAT");
                }
            }
            RowType::Dynamic | RowType::Compact | RowType::Redundant if kbs != 0 => {
                let name = get_row_format_name(row_format);
                self.warn(&format!("InnoDB: cannot specify {name} with KEY_BLOCK_SIZE."));
                wrong = Some("KEY_BLOCK_SIZE");
            }
            RowType::Fixed | RowType::Paged => {
                self.warn("InnoDB: invalid ROW_FORMAT specifier.");
                wrong = Some("ROW_TYPE");
            }
            _ => (),
        }
        if let Some(directory) = self.data_directory()
            && !self.data_directory_is_valid(&directory, false)
        {
            wrong = Some("DATA DIRECTORY");
        }
        if info.index_file_name.is_some() {
            self.warn("InnoDB: INDEX DIRECTORY is not supported");
            wrong = Some("INDEX DIRECTORY");
        }
        if (kbs != 0 || row_format == RowType::Compressed) && srv_page_size() > UNIV_PAGE_SIZE_DEF {
            self.warn("InnoDB: Cannot create a COMPRESSED table when innodb_page_size > 16k.");
            wrong = Some(if kbs != 0 { "KEY_BLOCK_SIZE" } else { "ROW_TYPE" });
        }
        if !self.compression_is_valid() {
            return Some("COMPRESSION");
        }
        wrong
    }

    /// `innobase_table_flags`: sets the flags.
    fn innobase_table_flags(&mut self) {
        let kbs = self.info.key_block_size;
        let mut zip_allowed = !self.is_temp;
        let mut zip_ssize = 0;
        // It only warns here.
        self.compression_is_valid();
        if kbs > 0 && self.is_temp {
            self.warn("InnoDB: KEY_BLOCK_SIZE is ignored for TEMPORARY TABLE.");
        } else if kbs > 0 {
            // `get_zip_shift_size`
            if kbs.is_power_of_two() && kbs <= 16 {
                zip_ssize = kbs.trailing_zeros() + 1;
            }
            if !self.allow_file_per_table && !self.use_shared_space {
                self.warn("InnoDB: KEY_BLOCK_SIZE requires innodb_file_per_table.");
                zip_allowed = false;
            }
            if !zip_allowed || zip_ssize == 0 {
                self.warn(&format!("InnoDB: ignoring KEY_BLOCK_SIZE={kbs}."));
            }
        }
        let mut row_type = self.info.row_type;
        if zip_ssize != 0 && zip_allowed {
            if row_type == RowType::Default {
                row_type = RowType::Compressed;
            } else if row_type != RowType::Compressed {
                self.warn(&format!(
                    "InnoDB: ignoring KEY_BLOCK_SIZE={kbs} as ROW_FORMAT is not COMPRESSED."
                ));
                zip_allowed = false;
            }
        } else if row_type == RowType::Compressed && zip_allowed {
            zip_ssize = (srv_page_size() / UNIV_ZIP_SIZE_MIN).ilog2() + 1;
            zip_ssize = zip_ssize.min(5) - 1;
        }
        let assumes_dynamic = "InnoDB: assuming ROW_FORMAT=DYNAMIC.";
        let format = match row_type {
            RowType::Redundant | RowType::Compact | RowType::Dynamic => row_type,
            RowType::Compressed => {
                let name = get_row_format_name(row_type);
                if self.is_temp {
                    self.warn(&format!("InnoDB: {name} is ignored for TEMPORARY TABLE."));
                    self.warn(assumes_dynamic);
                    RowType::Dynamic
                } else if !self.allow_file_per_table && !self.use_shared_space {
                    self.warn(&format!("InnoDB: {name} requires innodb_file_per_table."));
                    self.warn(assumes_dynamic);
                    zip_allowed = false;
                    RowType::Dynamic
                } else {
                    RowType::Compressed
                }
            }
            RowType::Fixed | RowType::Paged => {
                self.warn(assumes_dynamic);
                RowType::Dynamic
            }
            RowType::Default => get_real_row_type(self.info),
        };
        if zip_allowed && zip_ssize != 0 && srv_page_size() > UNIV_PAGE_SIZE_DEF {
            self.warn(
                "InnoDB: Cannot create a COMPRESSED table when innodb_page_size > 16k. Assuming ROW_FORMAT=DYNAMIC.",
            );
            zip_allowed = false;
        }
        if !zip_allowed {
            zip_ssize = 0;
        }
        // `dict_tf_set`
        self.flags = match format {
            RowType::Redundant => 0,
            RowType::Compact => DICT_TF_COMPACT,
            RowType::Compressed => DICT_TF_COMPACT | 1 << DICT_TF_POS_ATOMIC_BLOBS | zip_ssize << DICT_TF_POS_ZIP_SSIZE,
            _ => DICT_TF_COMPACT | 1 << DICT_TF_POS_ATOMIC_BLOBS,
        };
        if self.use_data_dir {
            self.flags |= 1 << DICT_TF_POS_DATA_DIR;
        }
        if self.use_shared_space && !self.is_temp {
            self.flags |= 1 << DICT_TF_POS_SHARED_SPACE;
        }
    }

    /// `prepare_create_table`, `parse_table_name`
    pub fn prepare_create_table(&mut self) -> HaResult<()> {
        if self.create_options_are_invalid().is_some() {
            return Err(HaError::WRONG_CREATE_OPTION);
        }
        self.innobase_table_flags();
        if let Some(directory) = self.data_directory() {
            if self.data_directory_is_valid(&directory, true) && self.use_data_dir {
                self.remote_path = Some(directory);
            } else {
                self.thd
                    .push_warning(Severity::Warning, WARN_OPTION_IGNORED, &["DATA DIRECTORY".into()]);
                self.flags &= !(1 << DICT_TF_POS_DATA_DIR);
            }
        }
        if self.info.index_file_name.is_some() {
            self.thd
                .push_warning(Severity::Warning, WARN_OPTION_IGNORED, &["INDEX DIRECTORY".into()]);
        }
        Ok(())
    }
}
