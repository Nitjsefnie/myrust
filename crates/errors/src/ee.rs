// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, include/mysys_err.h, mysys/errors.cc.

//! The errors of the base library, `EE_…`: files, options, character set files. A message about a file gets its name, the
//! number of the system's error and its text.

macro_rules! global_errors {
    ($($name:ident = $code:literal, $text:literal;)*) => {
        $(pub const $name: u32 = $code;)*
        pub(crate) static GLOBERRS: &[(&str, &str)] = &[$((stringify!($name), $text)),*];
    };
}

global_errors! {
    EE_CANTCREATEFILE = 1, "Can't create/write to file '%s' (OS errno %d - %s)";
    EE_READ = 2, "Error reading file '%s' (OS errno %d - %s)";
    EE_WRITE = 3, "Error writing file '%s' (OS errno %d - %s)";
    EE_BADCLOSE = 4, "Error on close of '%s' (OS errno %d - %s)";
    EE_OUTOFMEMORY = 5, "Out of memory (Needed %u bytes)";
    EE_DELETE = 6, "Error on delete of '%s' (OS errno %d - %s)";
    EE_LINK = 7, "Error on rename of '%s' to '%s' (OS errno %d - %s)";
    EE_8 = 8, "";
    EE_EOFERR = 9, "Unexpected EOF found when reading file '%s' (OS errno %d - %s)";
    EE_CANTLOCK = 10, "Can't lock file (OS errno %d - %s)";
    EE_CANTUNLOCK = 11, "Can't unlock file (OS errno %d - %s)";
    EE_DIR = 12, "Can't read dir of '%s' (OS errno %d - %s)";
    EE_STAT = 13, "Can't get stat of '%s' (OS errno %d - %s)";
    EE_CANT_CHSIZE = 14, "Can't change size of file (OS errno %d - %s)";
    EE_CANT_OPEN_STREAM = 15, "Can't open stream from handle (OS errno %d - %s)";
    EE_GETWD = 16, "Can't get working directory (OS errno %d - %s)";
    EE_SETWD = 17, "Can't change dir to '%s' (OS errno %d - %s)";
    EE_LINK_WARNING = 18, "Warning: '%s' had %d links";
    EE_OPEN_WARNING = 19, "Warning: %d files and %d streams are left open";
    EE_DISK_FULL = 20, "Disk is full writing '%s' (OS errno %d - %s). Waiting for someone to free space...";
    EE_CANT_MKDIR = 21, "Can't create directory '%s' (OS errno %d - %s)";
    EE_UNKNOWN_CHARSET = 22, "Character set '%s' is not a compiled character set and is not specified in the '%s' file";
    EE_OUT_OF_FILERESOURCES = 23, "Out of resources when opening file '%s' (OS errno %d - %s)";
    EE_CANT_READLINK = 24, "Can't read value for symlink '%s' (Error %d - %s)";
    EE_CANT_SYMLINK = 25, "Can't create symlink '%s' pointing at '%s' (Error %d - %s)";
    EE_REALPATH = 26, "Error on realpath() on '%s' (Error %d - %s)";
    EE_SYNC = 27, "Can't sync file '%s' to disk (OS errno %d - %s)";
    EE_UNKNOWN_COLLATION = 28, "Collation '%s' is not a compiled collation and is not specified in the '%s' file";
    EE_FILENOTFOUND = 29, "File '%s' not found (OS errno %d - %s)";
    EE_FILE_NOT_CLOSED = 30, "File '%s' (fileno: %d) was not closed";
    EE_CHANGE_OWNERSHIP = 31, "Cannot change ownership of the file '%s' (OS errno %d - %s)";
    EE_CHANGE_PERMISSIONS = 32, "Cannot change permissions of the file '%s' (OS errno %d - %s)";
    EE_CANT_SEEK = 33, "Cannot seek in file '%s' (OS errno %d - %s)";
    EE_CAPACITY_EXCEEDED = 34, "Memory capacity exceeded (capacity %llu bytes)";
    EE_DISK_FULL_WITH_RETRY_MSG = 35, "Disk is full writing '%s' (OS errno %d - %s). Waiting for someone to free space... Retry in %d secs. Message reprinted in %d secs.";
    EE_FAILED_TO_CREATE_TIMER = 36, "Failed to create timer (OS errno %d).";
    EE_FAILED_TO_DELETE_TIMER = 37, "Failed to delete timer (OS errno %d).";
    EE_FAILED_TO_CREATE_TIMER_QUEUE = 38, "Failed to create timer queue (OS errno %d).";
    EE_FAILED_TO_START_TIMER_NOTIFY_THREAD = 39, "Failed to start timer notify thread.";
    EE_FAILED_TO_CREATE_TIMER_NOTIFY_THREAD_INTERRUPT_EVENT = 40, "Failed to create event to interrupt timer notifier thread (OS errno %d).";
    EE_EXITING_TIMER_NOTIFY_THREAD = 41, "Failed to register timer event with queue (OS errno %d), exiting timer notifier thread.";
    EE_WIN_LIBRARY_LOAD_FAILED = 42, "LoadLibrary(\"kernel32.dll\") failed: GetLastError returns %lu.";
    EE_WIN_RUN_TIME_ERROR_CHECK = 43, "%s.";
    EE_FAILED_TO_DETERMINE_LARGE_PAGE_SIZE = 44, "Failed to determine large page size.";
    EE_FAILED_TO_KILL_ALL_THREADS = 45, "Error in my_thread_global_end(): %d thread(s) did not exit.";
    EE_FAILED_TO_CREATE_IO_COMPLETION_PORT = 46, "Failed to create IO completion port (OS errno %d).";
    EE_FAILED_TO_OPEN_DEFAULTS_FILE = 47, "Failed to open required defaults file: %s";
    EE_FAILED_TO_HANDLE_DEFAULTS_FILE = 48, "Fatal error in defaults handling. Program aborted!";
    EE_WRONG_DIRECTIVE_IN_CONFIG_FILE = 49, "Wrong '!%s' directive in config file %s at line %d.";
    EE_SKIPPING_DIRECTIVE_DUE_TO_MAX_INCLUDE_RECURSION = 50, "Skipping '%s' directive as maximum include recursion level was reached in file %s at line %d.";
    EE_INCORRECT_GRP_DEFINITION_IN_CONFIG_FILE = 51, "Wrong group definition in config file %s at line %d.";
    EE_OPTION_WITHOUT_GRP_IN_CONFIG_FILE = 52, "Found option without preceding group in config file %s at line %d.";
    EE_CONFIG_FILE_PERMISSION_ERROR = 53, "%s should be readable/writable only by current user.";
    EE_IGNORE_WORLD_WRITABLE_CONFIG_FILE = 54, "World-writable config file '%s' is ignored.";
    EE_USING_DISABLED_OPTION = 55, "%s: Option '%s' was used, but is disabled.";
    EE_USING_DISABLED_SHORT_OPTION = 56, "%s: Option '-%c' was used, but is disabled.";
    EE_USING_PASSWORD_ON_CLI_IS_INSECURE = 57, "Using a password on the command line interface can be insecure.";
    EE_UNKNOWN_SUFFIX_FOR_VARIABLE = 58, "Unknown suffix '%c' used for variable '%s' (value '%s').";
    EE_SSL_ERROR_FROM_FILE = 59, "SSL error: %s from '%s'.";
    EE_SSL_ERROR = 60, "SSL error: %s.";
    EE_NET_SEND_ERROR_IN_BOOTSTRAP = 61, "%d  %s.";
    EE_PACKETS_OUT_OF_ORDER = 62, "Packets out of order (found %u, expected %u).";
    EE_UNKNOWN_PROTOCOL_OPTION = 63, "Unknown option to protocol: %s.";
    EE_FAILED_TO_LOCATE_SERVER_PUBLIC_KEY = 64, "Failed to locate server public key '%s'.";
    EE_PUBLIC_KEY_NOT_IN_PEM_FORMAT = 65, "Public key is not in Privacy Enhanced Mail format: '%s'.";
    EE_DEBUG_INFO = 66, "%s.";
    EE_UNKNOWN_VARIABLE = 67, "unknown variable '%s'.";
    EE_UNKNOWN_OPTION = 68, "unknown option '--%s'.";
    EE_UNKNOWN_SHORT_OPTION = 69, "%s: unknown option '-%c'.";
    EE_OPTION_WITHOUT_ARGUMENT = 70, "%s: option '--%s' cannot take an argument.";
    EE_OPTION_REQUIRES_ARGUMENT = 71, "%s: option '--%s' requires an argument.";
    EE_SHORT_OPTION_REQUIRES_ARGUMENT = 72, "%s: option '-%c' requires an argument.";
    EE_OPTION_IGNORED_DUE_TO_INVALID_VALUE = 73, "%s: ignoring option '--%s' due to invalid value '%s'.";
    EE_OPTION_WITH_EMPTY_VALUE = 74, "%s: Empty value for '%s' specified.";
    EE_FAILED_TO_ASSIGN_MAX_VALUE_TO_OPTION = 75, "%s: Maximum value of '%s' cannot be set.";
    EE_INCORRECT_BOOLEAN_VALUE_FOR_OPTION = 76, "option '%s': boolean value '%s' was not recognized. Set to OFF.";
    EE_FAILED_TO_SET_OPTION_VALUE = 77, "%s: Error while setting value '%s' to '%s'.";
    EE_INCORRECT_INT_VALUE_FOR_OPTION = 78, "Incorrect integer value: '%s'.";
    EE_INCORRECT_UINT_VALUE_FOR_OPTION = 79, "Incorrect unsigned integer value: '%s'.";
    EE_ADJUSTED_SIGNED_VALUE_FOR_OPTION = 80, "option '%s': signed value %s adjusted to %s.";
    EE_ADJUSTED_UNSIGNED_VALUE_FOR_OPTION = 81, "option '%s': unsigned value %s adjusted to %s.";
    EE_ADJUSTED_ULONGLONG_VALUE_FOR_OPTION = 82, "option '%s': value %s adjusted to %s.";
    EE_ADJUSTED_DOUBLE_VALUE_FOR_OPTION = 83, "option '%s': value %g adjusted to %g.";
    EE_INVALID_DECIMAL_VALUE_FOR_OPTION = 84, "Invalid decimal value for option '%s'.";
    EE_COLLATION_PARSER_ERROR = 85, "%s.";
    EE_FAILED_TO_RESET_BEFORE_PRIMARY_IGNORABLE_CHAR = 86, "Failed to reset before a primary ignorable character %s.";
    EE_FAILED_TO_RESET_BEFORE_TERTIARY_IGNORABLE_CHAR = 87, "Failed to reset before a tertiary ignorable character %s.";
    EE_SHIFT_CHAR_OUT_OF_RANGE = 88, "Shift character out of range: %s.";
    EE_RESET_CHAR_OUT_OF_RANGE = 89, "Reset character out of range: %s.";
    EE_UNKNOWN_LDML_TAG = 90, "Unknown LDML tag: '%.*s'.";
    EE_FAILED_TO_RESET_BEFORE_SECONDARY_IGNORABLE_CHAR = 91, "Failed to reset before a secondary ignorable character %s.";
    EE_FAILED_PROCESSING_DIRECTIVE = 92, "Stopped processing the '%s' directive in file %s at line %d.";
    EE_PTHREAD_KILL_FAILED = 93, "pthread_kill(thread_id:%lu, signal:%s) returned '%s'.";
    EE_COLLATION_ALIAS_ERROR = 94, "%s.";
}

pub const EE_ERROR_FIRST: u32 = 1;
pub const EE_ERROR_LAST: u32 = GLOBERRS.len() as u32;
