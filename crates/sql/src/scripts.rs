//! The scripts of `--initialize`, made by `tools/system_scripts.py`.

pub const SYSTEM_TABLES: &[u8] = include_bytes!("scripts/mysql_system_tables.sql");
pub const SYSTEM_DATA: &[u8] = include_bytes!("scripts/mysql_system_tables_data.sql");
pub const FILL_HELP_TABLES: &[u8] = include_bytes!("scripts/fill_help_tables.sql");
pub const SYSTEM_USERS: &[u8] = include_bytes!("scripts/mysql_system_users.sql");
pub const SYS_SCHEMA: &[u8] = include_bytes!("scripts/sys_schema.sql");
