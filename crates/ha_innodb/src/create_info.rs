// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/handler/ha_innodb.cc (create_table_info_t), storage/innobase/os/file.cc
// (Compression::check), storage/innobase/os/os0enc.cc (Encryption::validate), storage/innobase/include/dict0dd.ic.

//! Whether InnoDB can make a table with the options that the statement gives it, and what it makes of them.

use crate::hton::validate_autoextend_size_value;
use crate::tablespace::is_undo;
use dd::{DictionaryClient, EnumIndexType, EnumRowFormat, Table as DdTable};
use error_log::{ERROR_LEVEL, WARNING_LEVEL, log_err};
use errors::*;
use handler::*;
use innodb::dict0mem::{FTS_DOC_ID, FTS_DOC_ID_INDEX};
use innodb::fsp0types::*;
use innodb::srv0start::DICT_SPACE_NAME;
use innodb::univ::*;
use session::{GLOBAL, Reported, Severity, Str, Thd};
use std::path::{Path, PathBuf};

pub(crate) const FILE_PER_TABLE: &str = "innodb_file_per_table";
const TEMP_SPACE: &str = "innodb_temporary";
const SYS_SPACE: &str = "innodb_system";
/// The greatest KEY_BLOCK_SIZE
pub(crate) const KBS_MAX: u32 = 16;

pub(crate) struct create_table_info_t<'a> {
    thd: &'a mut Thd,
    info: &'a HaCreateInfo,
    /// The table goes into a general tablespace or the system tablespace, which the statement names.
    use_shared_space: bool,
    allow_file_per_table: bool,
    use_file_per_table: bool,
}

/// What `innobase_table_flags` decides
pub(crate) struct TableFlags {
    pub row_format: EnumRowFormat,
    /// Its pages are compressed, by ROW_FORMAT or by COMPRESSION.
    pub is_compressed: bool,
}

/// `is_shared_tablespace`
pub(crate) fn is_shared_tablespace(name: Option<&str>) -> bool {
    name.is_some_and(|n| !n.is_empty() && n != FILE_PER_TABLE)
}

/// `Compression::check`: whether pages are to be compressed, or no answer for an algorithm that there is not.
fn compression_check(algorithm: &[u8]) -> Option<bool> {
    match &algorithm.to_ascii_lowercase()[..] {
        b"" | b"none" => Some(false),
        b"zlib" | b"lz4" => Some(true),
        _ => None,
    }
}

fn is_encrypted(option: &[u8]) -> bool {
    !matches!(option, b"" | b"n" | b"N")
}

fn get_row_format_name(row_type: RowType) -> &'static str {
    match row_type {
        RowType::Compact => "ROW_FORMAT=COMPACT",
        RowType::Compressed => "ROW_FORMAT=COMPRESSED",
        RowType::Dynamic => "ROW_FORMAT=DYNAMIC",
        RowType::Redundant => "ROW_FORMAT=REDUNDANT",
        _ => "NOT USED",
    }
}

fn warn(thd: &mut Thd, code: u32, text: String) {
    thd.push_warning_text(Severity::Warning, code, text.into_bytes());
}

/// `validate_tablespace_name`; without a command for a table that is put there
pub(crate) fn validate_tablespace_name(thd: &mut Thd, command: Option<TsCommandType>, name: &str) -> bool {
    use TsCommandType::*;
    let wrong = |thd: &mut Thd, text: String| {
        let _ = thd.my_message(ER_WRONG_TABLESPACE_NAME, text.into_bytes());
        false
    };
    let mut valid = true;
    if [FILE_PER_TABLE, TEMP_SPACE, SYS_SPACE].contains(&name) {
        if command.is_some() {
            valid = wrong(thd, format!("InnoDB: `{name}` is a reserved tablespace name."));
        }
    } else if name.starts_with("innodb_") {
        let is_default = matches!(name, "innodb_undo_001" | "innodb_undo_002");
        if !(command == Some(AlterUndoTablespace) || command == Some(DropUndoTablespace) && !is_default) {
            let text = "InnoDB: Tablespace names starting with `innodb_` are reserved.";
            valid = wrong(thd, text.into());
        }
    } else if name == DICT_SPACE_NAME && matches!(command, Some(CreateTablespace | DropTablespace)) {
        valid = wrong(thd, "InnoDB: `mysql` is a reserved tablespace name.".into());
    }
    if name.contains('/') {
        let text = "InnoDB: A general tablespace name cannot contain '/'.";
        valid = wrong(thd, text.into());
    }
    valid
}

/// `create_table_check_doc_id_col`
fn check_doc_id_col(thd: &mut Thd, share: &TableShare) -> HaResult<()> {
    let stored = |f: &&Field| f.stored_in_db();
    let is = |f: &&Field| f.field_name.eq_ignore_ascii_case(FTS_DOC_ID);
    if let Some(f) = share.fields.iter().filter(stored).find(is) {
        let is_number = f.field_type() == FieldType::Longlong && !f.is_nullable();
        if !is_number || f.field_name != FTS_DOC_ID {
            let text =
                "InnoDB: FTS_DOC_ID column must be of BIGINT NOT NULL type, and named in all capitalized characters";
            warn(thd, ER_ILLEGAL_HA_CREATE_OPTION, text.into());
            let _ = thd.my_error(ER_WRONG_COLUMN_NAME, &[(&f.field_name).into()]);
            return Err(HaError::GENERIC);
        }
    }
    Ok(())
}

/// `dict_col_name_is_reserved`
pub(crate) fn check_column_names(thd: &mut Thd, share: &TableShare) -> HaResult<()> {
    let of_system = ["DB_ROW_ID", "DB_TRX_ID", "DB_ROLL_PTR"];
    let is = |f: &&Field| of_system.iter().any(|name| f.field_name.eq_ignore_ascii_case(name));
    if let Some(f) = share.fields.iter().find(is) {
        let _ = thd.my_error(ER_WRONG_COLUMN_NAME, &[(&f.field_name).into()]);
        return Err(HaError(-1));
    }
    Ok(())
}

/// Where a path leads, as far as it exists
pub(crate) fn real_path(path: &Path) -> PathBuf {
    let mut rest = Vec::new();
    for from in path.ancestors() {
        // The last of a relative path is empty.
        let from = if from.as_os_str().is_empty() {
            Path::new(".")
        } else {
            from
        };
        if let Ok(real) = from.canonicalize() {
            return rest.iter().rev().fold(real, |path, name| path.join(name));
        }
        rest.extend(from.file_name());
    }
    path.to_owned()
}

/// Where files may lie: `MySQL_datadir_path`, `MySQL_undo_path` and the others that the start looks through
pub(crate) struct Directories {
    pub datadir: PathBuf,
    undo: Option<PathBuf>,
    others: Vec<PathBuf>,
}

impl Directories {
    pub fn new() -> Directories {
        let others = known_directories();
        Directories {
            datadir: real_path(Path::new(".")),
            undo: undo_directory().map(|d| real_path(&d)),
            others: others.iter().map(|d| real_path(d)).collect(),
        }
    }

    /// Whether it lies in the directory of the undo logs, which is not the data directory.
    pub fn is_undo(&self, path: &Path) -> bool {
        let undo = self.undo.as_ref().filter(|undo| **undo != self.datadir);
        undo.is_some_and(|undo| path.starts_with(undo))
    }

    /// `fil_path_is_known`, without the data directory
    pub fn has(&self, path: &Path) -> bool {
        self.others.iter().any(|known| path.starts_with(known))
    }
}

fn text(v: Option<Str>) -> Option<String> {
    v.map(|v| String::from_utf8_lossy(&v).into_owned())
        .filter(|v| !v.is_empty())
}

/// `innodb_undo_directory`
pub(crate) fn undo_directory() -> Option<PathBuf> {
    text(GLOBAL.innodb_undo_directory.get()).map(PathBuf::from)
}

/// `fil_set_scan_dirs`: the directories that the options name beside the data directory
pub(crate) fn known_directories() -> Vec<PathBuf> {
    let named = text(GLOBAL.innodb_directories.get()).unwrap_or_default();
    let named = named.split(';').filter(|d| !d.is_empty()).map(str::to_owned);
    let others = [GLOBAL.innodb_data_home_dir.get(), GLOBAL.innodb_undo_directory.get()];
    let others = others.into_iter().filter_map(text);
    named.chain(others).map(PathBuf::from).collect()
}

impl<'a> create_table_info_t<'a> {
    /// `set_tablespace_type`
    pub fn new(thd: &'a mut Thd, info: &'a HaCreateInfo, altered_is_file_per_table: bool) -> Self {
        let tablespace = info.tablespace.as_deref();
        let use_shared_space = is_shared_tablespace(tablespace);
        let allow_file_per_table =
            GLOBAL.innodb_file_per_table.get() || altered_is_file_per_table || tablespace == Some(FILE_PER_TABLE);
        create_table_info_t {
            thd,
            info,
            use_shared_space,
            allow_file_per_table,
            use_file_per_table: allow_file_per_table && !info.is_temporary() && !use_shared_space,
        }
    }

    fn warn(&mut self, text: String) {
        warn(self.thd, ER_ILLEGAL_HA_CREATE_OPTION, text);
    }

    fn refuse(&mut self, text: String) -> Reported {
        self.thd.my_message(ER_ILLEGAL_HA_CREATE_OPTION, text.into_bytes())
    }

    fn create_option_tablespace_is_valid(&mut self) -> Result<(), Reported> {
        let info = self.info;
        let is_temp = info.is_temporary();
        let name = info.tablespace.as_deref().unwrap_or_default();
        if is_temp && (name == FILE_PER_TABLE || name == TEMP_SPACE) {
            if self.thd.variables.innodb_strict_mode && name == FILE_PER_TABLE {
                return Err(self.refuse(format!(
                    "InnoDB: TABLESPACE={name} option is disallowed for temporary tables with INNODB_STRICT_MODE=ON. \
                     This option is deprecated and will be removed in a future release"
                )));
            }
            self.warn(format!(
                "InnoDB: TABLESPACE={name} option is ignored. All temporary tables are created in a session temporary \
                 tablespace. This option is deprecated and will be removed in a future release."
            ));
        }
        self.encryption_is_valid()?;
        // An ALTER TABLE takes the size over from the old table without a word about it.
        let extends = info.autoextend_size > 0 && info.used_fields & HA_CREATE_USED_AUTOEXTEND_SIZE != 0;
        let in_system = if self.use_shared_space {
            name == SYS_SPACE || name == TEMP_SPACE
        } else {
            !self.use_file_per_table
        };
        if in_system {
            let option = match () {
                () if is_encrypted(&info.encrypt_type) => Some("ENCRYPTION=Y"),
                () if extends => Some("AUTOEXTEND_SIZE"),
                () => None,
            };
            if let Some(option) = option {
                let text = format!("InnoDB : {option} is not accepted for system tablespace.");
                return Err(self.refuse(text));
            }
        }
        if extends && self.use_shared_space && !in_system && !is_temp {
            let args = ["AUTOEXTEND_SIZE".into()];
            return Err(self.thd.my_error(ER_INNODB_INCOMPATIBLE_WITH_TABLESPACE, &args));
        }
        if info.autoextend_size > 0 {
            validate_autoextend_size_value(self.thd, info.autoextend_size)?;
        }
        if !self.use_shared_space {
            return Ok(());
        }
        let Some(space) = DictionaryClient::acquire_tablespace(self.thd, name)? else {
            let text = format!("InnoDB: A general tablespace named `{name}` cannot be found.");
            return Err(self.thd.my_message(ER_TABLESPACE_MISSING, text.into_bytes()));
        };
        if space.se_private_data.get("id").is_some_and(is_undo) {
            let text = b"InnoDB: An undo tablespace cannot contain tables.";
            return Err(self.thd.my_message(ER_WRONG_TABLESPACE_NAME, text.to_vec()));
        }
        let flags: u32 = space.se_private_data.get("flags").unwrap_or(0);
        if info.data_file_name.as_ref().is_some_and(|d| !d.is_empty())
            && self.thd.sql_command == session::sql_command::Sqlcom::CreateTable
        {
            return Err(self.refuse("InnoDB: DATA DIRECTORY cannot be used with a TABLESPACE assignment.".into()));
        }
        let is_compressed = info.key_block_size != 0 || info.row_type == RowType::Compressed;
        let of_temporary = flags & FSP_FLAGS_MASK_TEMPORARY != 0;
        let text = match () {
            () if is_temp && !of_temporary => format!("InnoDB: Tablespace `{name}` cannot contain TEMPORARY tables."),
            () if is_temp && is_compressed => {
                format!("InnoDB: Temporary tablespace `{name}` cannot contain COMPRESSED tables.")
            }
            () if is_temp => return Ok(()),
            () if of_temporary => format!("InnoDB: Tablespace `{name}` can only contain TEMPORARY tables."),
            () => {
                let has = page_size_t::from_flags(flags).physical;
                let needed = match info.key_block_size as usize {
                    0 if is_compressed => srv_page_size() / 2,
                    0 => srv_page_size(),
                    kbs => kbs * 1024,
                };
                if is_compressed && has == srv_page_size() {
                    format!("InnoDB: Tablespace `{name}` cannot contain a COMPRESSED table")
                } else if needed != has {
                    format!(
                        "InnoDB: Tablespace `{name}` uses block size {has} and cannot contain a table with physical page \
                         size {needed}"
                    )
                } else {
                    return Ok(());
                }
            }
        };
        Err(self.refuse(text))
    }

    /// `Encryption::validate`
    fn encryption_is_valid(&mut self) -> Result<(), Reported> {
        if matches!(&self.info.encrypt_type[..], b"" | b"y" | b"Y" | b"n" | b"N") {
            return Ok(());
        }
        Err(self.thd.my_error(ER_INVALID_ENCRYPTION_OPTION, &[]))
    }

    fn create_option_compression_is_valid(&mut self) -> bool {
        let info = self.info;
        match compression_check(&info.compress) {
            None => {
                let name = String::from_utf8_lossy(&info.compress);
                let text = format!("InnoDB: Unsupported compression algorithm '{name}'");
                warn(self.thd, ER_UNSUPPORTED_EXTENSION, text);
                return false;
            }
            Some(false) => return true,
            Some(true) => {}
        }
        let unsupported = HaError::UNSUPPORTED.0 as u32;
        let name = info.tablespace.as_deref();
        let (code, why) = match () {
            () if info.key_block_size != 0 || info.row_type == RowType::Compressed => (
                ER_UNSUPPORTED_EXTENSION,
                "with row_format=compressed or key_block_size > 0",
            ),
            () if info.is_temporary() => (unsupported, "for temporary tables"),
            () if self.use_shared_space && name != Some(SYS_SPACE) && name != Some(TEMP_SPACE) => {
                (unsupported, "for shared general tablespaces")
            }
            () if !self.use_file_per_table => (unsupported, "for the system tablespace"),
            () => return true,
        };
        warn(
            self.thd,
            code,
            format!("InnoDB: Page Compression is not supported {why}"),
        );
        false
    }

    /// `ignore`: the table is made all the same, without the option. `table` is the normalized name, which begins with the directory of
    /// the schema.
    fn create_option_data_directory_is_valid(&mut self, dir: &[u8], table: &str, ignore: bool) -> bool {
        let mut valid = true;
        if !self.use_shared_space && !self.allow_file_per_table {
            self.warn("InnoDB: DATA DIRECTORY requires innodb_file_per_table.".into());
            valid = false;
        }
        if self.info.is_temporary() {
            self.warn("InnoDB: DATA DIRECTORY cannot be used for TEMPORARY tables.".into());
            valid = false;
        }
        if self.info.tablespace.is_some() {
            return valid;
        }
        let dir = PathBuf::from(String::from_utf8_lossy(dir).into_owned());
        let schema = Path::new(table).parent().and_then(Path::file_name);
        let path = real_path(&dir.join(schema.unwrap_or_default()));
        let known = Directories::new();
        let wrong = [
            (
                known.is_undo(&path),
                "The DATA DIRECTORY location cannot be the undo directory.",
            ),
            (
                path == known.datadir,
                "The DATA DIRECTORY location cannot be the datadir.",
            ),
            (
                !path.starts_with(&known.datadir) && !known.has(&path),
                "The DATA DIRECTORY location must be in a known directory.",
            ),
        ];
        for (_, text) in wrong.iter().filter(|(is, _)| *is) {
            valid = false;
            if ignore {
                let text = format!(
                    "{text} The DATA DIRECTORY location will be ignored and the file will be put into the default datadir \
                     location."
                );
                log_err!(WARNING_LEVEL, ER_IB_MSG_INVALID_LOCATION_FOR_TABLE, table, &text);
                warn(self.thd, ER_WRONG_FILE_NAME, text);
            } else {
                log_err!(ERROR_LEVEL, ER_IB_MSG_INVALID_LOCATION_FOR_TABLE, table, *text);
                let _ = self.thd.my_message(ER_WRONG_FILE_NAME, text.as_bytes().to_vec());
            }
        }
        valid
    }

    /// The name of an option that the table cannot have; why is told. `table`: its normalized name, if it is made and not altered.
    pub fn create_options_are_invalid(&mut self, table: Option<&str>) -> Option<&'static str> {
        let info = self.info;
        if self.create_option_tablespace_is_valid().is_err() {
            return Some("TABLESPACE");
        }
        if !self.use_shared_space && !self.thd.variables.innodb_strict_mode {
            return None;
        }
        let is_temp = info.is_temporary();
        let kbs = info.key_block_size;
        let mut wrong = None;
        if kbs != 0 {
            if is_temp {
                let _ = self.thd.my_error(ER_UNSUPPORT_COMPRESSED_TEMPORARY_TABLE, &[]);
                return Some("KEY_BLOCK_SIZE");
            }
            if !(kbs.is_power_of_two() && kbs <= KBS_MAX) {
                self.warn(format!(
                    "InnoDB: invalid KEY_BLOCK_SIZE = {kbs}. Valid values are [1, 2, 4, 8, 16]"
                ));
                wrong = Some("KEY_BLOCK_SIZE");
            } else if !self.use_shared_space && !self.allow_file_per_table {
                self.warn("InnoDB: KEY_BLOCK_SIZE requires innodb_file_per_table.".into());
                wrong = Some("KEY_BLOCK_SIZE");
            }
        }
        let name = get_row_format_name(info.row_type);
        match info.row_type {
            RowType::Compressed if is_temp => {
                let _ = self.thd.my_error(ER_UNSUPPORT_COMPRESSED_TEMPORARY_TABLE, &[]);
                return Some("ROW_FORMAT");
            }
            RowType::Compressed if !self.use_shared_space && !self.allow_file_per_table => {
                self.warn(format!("InnoDB: {name} requires innodb_file_per_table."));
                wrong = Some("ROW_FORMAT");
            }
            RowType::Dynamic | RowType::Compact | RowType::Redundant if kbs != 0 => {
                self.warn(format!("InnoDB: cannot specify {name} with KEY_BLOCK_SIZE."));
                wrong = Some("KEY_BLOCK_SIZE");
            }
            RowType::Fixed | RowType::Paged => {
                self.warn("InnoDB: invalid ROW_FORMAT specifier.".into());
                wrong = Some("ROW_TYPE");
            }
            _ => {}
        }
        if let (Some(dir), Some(table)) = (info.data_file_name.as_deref().filter(|d| !d.is_empty()), table)
            && !self.create_option_data_directory_is_valid(dir, table, false)
        {
            wrong = Some("DATA DIRECTORY");
        }
        if info.index_file_name.is_some() {
            self.warn("InnoDB: INDEX DIRECTORY is not supported".into());
            wrong = Some("INDEX DIRECTORY");
        }
        if (kbs != 0 || info.row_type == RowType::Compressed) && srv_page_size() > UNIV_PAGE_SIZE_ORIG {
            self.warn("InnoDB: Cannot create a COMPRESSED table when innodb_page_size > 16k.".into());
            wrong = Some(if kbs != 0 { "KEY_BLOCK_SIZE" } else { "ROW_TYPE" });
        }
        if !self.create_option_compression_is_valid() {
            return Some("COMPRESSION");
        }
        wrong
    }

    /// What the table gets, with a warning for each option that is ignored. An error is told already.
    pub fn innobase_table_flags(&mut self, t: &DdTable, share: &TableShare) -> Result<TableFlags, Reported> {
        let info = self.info;
        let is_temp = info.is_temporary();
        let may_compress = self.create_option_compression_is_valid();
        self.encryption_is_valid()?;
        self.check_fulltext(t, is_temp)?;
        let kbs = info.key_block_size;
        let mut zip_allowed = !is_temp;
        let mut zip = false;
        if is_temp && kbs > 0 {
            self.warn("InnoDB: KEY_BLOCK_SIZE is ignored for TEMPORARY TABLE.".into());
        } else if kbs > 0 {
            zip = kbs.is_power_of_two() && kbs <= KBS_MAX;
            if !self.allow_file_per_table && !self.use_shared_space {
                self.warn("InnoDB: KEY_BLOCK_SIZE requires innodb_file_per_table.".into());
                zip_allowed = false;
            }
            if !zip_allowed || !zip {
                self.warn(format!("InnoDB: ignoring KEY_BLOCK_SIZE={kbs}."));
            }
        }
        let mut row_type = info.row_type;
        if zip && zip_allowed {
            match row_type {
                RowType::Default => row_type = RowType::Compressed,
                RowType::Compressed => {}
                _ => {
                    self.warn(format!(
                        "InnoDB: ignoring KEY_BLOCK_SIZE={kbs} as ROW_FORMAT is not COMPRESSED."
                    ));
                    zip_allowed = false;
                }
            }
        } else if row_type == RowType::Compressed && zip_allowed {
            zip = true;
        }
        let assumed = "InnoDB: assuming ROW_FORMAT=DYNAMIC.";
        let name = get_row_format_name(row_type);
        let mut row_format = match row_type {
            RowType::Redundant => EnumRowFormat::Redundant,
            RowType::Compact => EnumRowFormat::Compact,
            RowType::Dynamic => EnumRowFormat::Dynamic,
            RowType::Compressed if is_temp => {
                self.warn(format!("InnoDB: {name} is ignored for TEMPORARY TABLE."));
                self.warn(assumed.into());
                EnumRowFormat::Dynamic
            }
            RowType::Compressed if !self.allow_file_per_table && !self.use_shared_space => {
                self.warn(format!("InnoDB: {name} requires innodb_file_per_table."));
                self.warn(assumed.into());
                zip_allowed = false;
                EnumRowFormat::Dynamic
            }
            RowType::Compressed => EnumRowFormat::Compressed,
            RowType::Fixed | RowType::Paged => {
                self.warn(assumed.into());
                EnumRowFormat::Dynamic
            }
            RowType::Default => self.row_format_of(share).row_format,
        };
        if zip_allowed && zip && srv_page_size() > UNIV_PAGE_SIZE_ORIG {
            self.warn(
                "InnoDB: Cannot create a COMPRESSED table when innodb_page_size > 16k. Assuming ROW_FORMAT=DYNAMIC."
                    .into(),
            );
            zip_allowed = false;
            row_format = EnumRowFormat::Dynamic;
        }
        let compresses = may_compress && compression_check(&info.compress) == Some(true);
        Ok(TableFlags {
            row_format,
            is_compressed: zip && zip_allowed || compresses,
        })
    }

    /// What a table gets whose options were looked at before
    pub fn row_format_of(&self, share: &TableShare) -> TableFlags {
        let row_format = match share.real_row_type {
            RowType::Redundant => EnumRowFormat::Redundant,
            RowType::Compact => EnumRowFormat::Compact,
            _ => EnumRowFormat::Dynamic,
        };
        TableFlags {
            row_format,
            is_compressed: false,
        }
    }

    /// The part of `innobase_table_flags` about FULLTEXT indexes
    fn check_fulltext(&mut self, t: &DdTable, is_temp: bool) -> Result<(), Reported> {
        let is_fulltext = |i: &&dd::Index| i.type_ == EnumIndexType::Fulltext;
        if !t.indexes.iter().any(|i| is_fulltext(&i)) {
            return Ok(());
        }
        if is_temp {
            return Err(self.thd.my_error(ER_INNODB_NO_FT_TEMP_TABLE, &[]));
        }
        let named = |i: &&dd::Index| !i.hidden && i.name.eq_ignore_ascii_case(FTS_DOC_ID_INDEX);
        let is_bad = |i: &&dd::Index| {
            let first = i.elements.iter().find(|e| !e.hidden);
            let on_doc_id = first.is_some_and(|e| {
                e.order != dd::EnumIndexElementOrder::Desc && t.columns[e.column_opx as usize].name == FTS_DOC_ID
            });
            i.type_ != EnumIndexType::Unique || i.name != FTS_DOC_ID_INDEX || !on_doc_id
        };
        match t.indexes.iter().filter(named).find(is_bad) {
            Some(i) => Err(self.thd.my_error(ER_INNODB_FT_WRONG_DOCID_INDEX, &[(&i.name).into()])),
            None => Ok(()),
        }
    }

    /// `prepare_create_table`, and what `create_table_def` refuses; `table` is the normalized name.
    pub fn prepare_create_table(&mut self, table: &str, t: &DdTable, share: &TableShare) -> HaResult<TableFlags> {
        if self.create_options_are_invalid(Some(table)).is_some() {
            return Err(HaError::WRONG_CREATE_OPTION);
        }
        let flags = self.innobase_table_flags(t, share);
        let flags = flags.map_err(|_| HaError::WRONG_CREATE_OPTION)?;
        let info = self.info;
        // parse_table_name
        let dir = info.data_file_name.as_deref().filter(|d| !d.is_empty());
        let ignored = [
            (
                dir.is_some_and(|dir| !self.create_option_data_directory_is_valid(dir, table, true)),
                "DATA DIRECTORY",
            ),
            (info.index_file_name.is_some(), "INDEX DIRECTORY"),
        ];
        for (_, option) in ignored.iter().filter(|(is, _)| *is) {
            self.thd
                .push_warning(Severity::Warning, WARN_OPTION_IGNORED, &[(*option).into()]);
        }
        check_doc_id_col(self.thd, share)?;
        check_column_names(self.thd, share)?;
        let unsupported = HaError::UNSUPPORTED;
        let what = match () {
            () if info.is_temporary() && !info.compress.is_empty() => "temporary tables",
            () if info.is_temporary() && is_encrypted(&info.encrypt_type) => {
                let _ = self.thd.my_error(ER_TABLESPACE_CANNOT_ENCRYPT, &[]);
                return Err(unsupported);
            }
            () if !self.use_file_per_table && !matches!(&info.compress.to_ascii_lowercase()[..], b"" | b"none") => {
                "shared tablespaces"
            }
            () => return Ok(flags),
        };
        let text = format!("InnoDB: Compression not supported for {what}");
        warn(self.thd, unsupported.0 as u32, text);
        Err(unsupported)
    }

    /// `format_validate`: what is wrong with the options that the table has already, when it is made again
    pub fn warn_of_wrong_compression(&mut self) {
        if compression_check(&self.info.compress).is_none() {
            let args = ["COMPRESSION".into(), (&self.info.compress).into()];
            self.thd.push_warning(Severity::Warning, ER_WRONG_VALUE, &args);
        }
    }
}
