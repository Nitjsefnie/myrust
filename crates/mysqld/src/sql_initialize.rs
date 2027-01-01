// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_initialize.cc.

//! `--initialize`: the data directory, and the statements that fill it.

use crate::ServerHooks;
use crate::bootstrap::CommandIterator;
use crate::options::log_my_error;
use crate::sql_bootstrap::{BootstrapParser, NextQuery};
use error_log::{ERROR_LEVEL, INFORMATION_LEVEL, Logged, WARNING_LEVEL, log_err, my_strerror};
use errors::*;
use mysys::my_rnd::random_bytes;
use session::GLOBAL;
use session::mysqld_options::OPT;
use std::fs::{self, DirBuilder};
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

/// The scripts that MySQL compiles in from `scripts/`. A higher crate has their texts (`ServerHooks::script`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SystemScript {
    /// `mysql_system_tables.sql`
    SystemTables,
    /// `mysql_system_tables_data.sql`
    SystemData,
    /// `fill_help_tables.sql`
    FillHelpTables,
    /// `mysql_system_users.sql`
    SystemUsers,
    /// The files of `sys_schema/`, in the order of its `CMakeLists.txt`
    SysSchema,
}

const GENERATED_PASSWORD_LENGTH: usize = 12;

/// `generate_password`: characters of all four kinds.
pub fn generate_password(size: usize) -> io::Result<Vec<u8>> {
    const UPPER: &[u8] = b"QWERTYUIOPASDFGHJKLZXCVBNM";
    const LOWER: &[u8] = b"qwertyuiopasdfghjklzxcvbnm";
    const NUMERIC: &[u8] = b"1234567890";
    const SPECIAL: &[u8] = b",.-+*;:_!#%&/()=?><";
    let all = [LOWER, SPECIAL, UPPER, NUMERIC].concat();
    let kinds = [UPPER, SPECIAL, NUMERIC, LOWER];
    let one_of = |set: &[u8]| loop {
        // Bytes beyond the last whole multiple would make some characters likelier.
        let byte = usize::from(random_bytes::<1>()?[0]);
        if byte < 256 / set.len() * set.len() {
            return io::Result::Ok(set[byte % set.len()]);
        }
    };
    let mut had = [false; 4];
    let mut password = Vec::with_capacity(size);
    for left in (1..=size).rev() {
        // The last four places are for the kinds that are missing.
        let missing = kinds.get(left - 1).filter(|_| !had[left - 1]);
        let c = one_of(missing.unwrap_or(&all.as_slice()))?;
        for (had, kind) in had.iter_mut().zip(kinds) {
            *had |= kind.contains(&c);
        }
        password.push(c);
    }
    Ok(password)
}

/// Where the iterator is in `cmds`.
enum Part<'a> {
    Statements(std::vec::IntoIter<String>),
    Script(BootstrapParser<&'a [u8]>),
}

/// `Compiled_in_command_iterator`
pub struct CompiledInCommandIterator<'a> {
    hooks: &'a dyn ServerHooks,
    parts: std::array::IntoIter<(&'static str, Option<SystemScript>), 7>,
    current: Part<'a>,
    create_root: String,
}

impl<'a> CompiledInCommandIterator<'a> {
    pub fn new(hooks: &'a dyn ServerHooks) -> Self {
        CompiledInCommandIterator {
            hooks,
            parts: [
                ("Creating the system database", None),
                ("Creating the system tables", Some(SystemScript::SystemTables)),
                ("Filling in the system tables, part 1", None),
                ("Filling in the system tables, part 2", Some(SystemScript::SystemData)),
                ("Filling in the mysql.help table", Some(SystemScript::FillHelpTables)),
                (
                    "Creating the system users for internal usage",
                    Some(SystemScript::SystemUsers),
                ),
                ("Creating the sys schema", Some(SystemScript::SysSchema)),
            ]
            .into_iter(),
            current: Part::Statements(Vec::new().into_iter()),
            create_root: String::new(),
        }
    }

    fn next_part(&mut self) -> bool {
        let Some((description, script)) = self.parts.next() else {
            return false;
        };
        log_err!(INFORMATION_LEVEL, ER_SERVER_INIT_COMPILED_IN_COMMANDS, description);
        self.current = match script {
            Some(script) => Part::Script(BootstrapParser::new(description, self.hooks.script(script))),
            None => {
                let statements = if self.parts.len() == 6 {
                    vec!["USE mysql;\n".into()]
                } else {
                    vec![
                        "FLUSH PRIVILEGES".into(),
                        self.create_root.clone(),
                        "GRANT ALL PRIVILEGES ON *.* TO root@localhost WITH GRANT OPTION;\n".into(),
                        "GRANT PROXY ON ''@'' TO 'root'@'localhost' WITH GRANT OPTION;\n".into(),
                        "INSERT IGNORE INTO mysql.global_grants VALUES ('root', 'localhost', 'AUDIT_ABORT_EXEMPT', \
                         'Y');\n"
                            .into(),
                        "INSERT IGNORE INTO mysql.global_grants VALUES ('root', 'localhost', 'FIREWALL_EXEMPT', 'Y')"
                            .into(),
                    ]
                };
                Part::Statements(statements.into_iter())
            }
        };
        true
    }
}

impl CommandIterator for CompiledInCommandIterator<'_> {
    fn begin(&mut self) -> Result<(), Logged> {
        self.next_part();
        if OPT.initialize_insecure.get() {
            self.create_root = "CREATE USER root@localhost;\n".into();
            log_err!(WARNING_LEVEL, ER_INIT_ROOT_WITHOUT_PASSWORD);
            return Ok(());
        }
        let Ok(password) = generate_password(GENERATED_PASSWORD_LENGTH) else {
            log_err!(ERROR_LEVEL, ER_INIT_FAILED_TO_GENERATE_ROOT_PASSWORD);
            return Err(Logged);
        };
        // None of its characters needs an escape in a statement.
        let password = String::from_utf8_lossy(&password).into_owned();
        error_log::set_verbosity(3);
        log_err!(INFORMATION_LEVEL, ER_INIT_GENERATING_TEMP_PASSWORD_FOR_ROOT, &password);
        error_log::set_verbosity(GLOBAL.log_error_verbosity.get());
        self.create_root = format!("CREATE USER root@localhost IDENTIFIED BY '{password}' PASSWORD EXPIRE;\n");
        Ok(())
    }

    fn next(&mut self) -> NextQuery {
        loop {
            let query = match &mut self.current {
                Part::Statements(all) => all.next().map(String::into_bytes),
                Part::Script(parser) => parser.next_query()?,
            };
            if query.is_some() || !self.next_part() {
                return Ok(query);
            }
        }
    }

    fn end(&mut self) {
        log_err!(INFORMATION_LEVEL, ER_INIT_BOOTSTRAP_COMPLETE);
    }
}

/// `mysql_initialize_directory_freshly_created`
static FRESHLY_CREATED: AtomicBool = AtomicBool::new(false);

/// `initialize_create_data_directory`: makes it, or takes an empty one.
pub fn initialize_create_data_directory(data_home: &str) -> Result<(), Logged> {
    if let Ok(entries) = fs::read_dir(data_home) {
        let is_file = |name: &std::ffi::OsStr| !name.as_encoded_bytes().starts_with(b".") && name != "lost+found";
        if entries.flatten().any(|e| is_file(&e.file_name())) {
            log_err!(ERROR_LEVEL, ER_INIT_DATADIR_NOT_EMPTY_WONT_INITIALIZE);
            return Err(Logged);
        }
        log_err!(INFORMATION_LEVEL, ER_INIT_DATADIR_EXISTS_WONT_INITIALIZE);
        let path = format!("{data_home}is_writable");
        if let Err(e) = fs::File::create(&path).and_then(|_| fs::remove_file(&path)) {
            let errno = e.raw_os_error().unwrap_or(0);
            log_my_error(
                EE_CANTCREATEFILE,
                &[(&path).into(), errno.into(), (&my_strerror(&e)).into()],
            );
            log_err!(ERROR_LEVEL, ER_INIT_DATADIR_EXISTS_AND_NOT_WRITABLE_WONT_INITIALIZE);
            return Err(Logged);
        }
        return Ok(());
    }
    log_err!(INFORMATION_LEVEL, ER_INIT_CREATING_DD, data_home);
    if let Err(e) = DirBuilder::new().mode(0o750).create(data_home) {
        let errno = e.raw_os_error().unwrap_or(0);
        log_my_error(
            EE_CANT_MKDIR,
            &[data_home.into(), errno.into(), (&my_strerror(&e)).into()],
        );
        return Err(Logged);
    }
    FRESHLY_CREATED.store(true, Relaxed);
    Ok(())
}

/// The start of `unireg_abort`, when it was `--initialize`.
pub fn log_data_directory_unusable(data_home: &str) {
    let code = if FRESHLY_CREATED.load(Relaxed) {
        ER_DATA_DIRECTORY_UNUSABLE_DELETABLE
    } else {
        ER_DATA_DIRECTORY_UNUSABLE
    };
    log_err!(ERROR_LEVEL, code, data_home);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_password_has_all_kinds() {
        for _ in 0..200 {
            let p = generate_password(GENERATED_PASSWORD_LENGTH).unwrap();
            assert_eq!(p.len(), GENERATED_PASSWORD_LENGTH);
            assert!(p.iter().any(u8::is_ascii_uppercase) && p.iter().any(u8::is_ascii_lowercase));
            assert!(p.iter().any(u8::is_ascii_digit) && p.iter().any(u8::is_ascii_punctuation));
        }
    }
}
