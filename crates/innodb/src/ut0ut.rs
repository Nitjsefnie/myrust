// Copyright (c) 1994, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/include/ut0ut.h (ib::info, ib::warn, ib::error), storage/innobase/srv/srv0start.cc (srv_fatal_error).
//! What InnoDB writes into the error log.

/// A message by its number. Where the number's text is a mere `%s`, the whole message is the argument.
#[macro_export]
macro_rules! ib_log {
    ($level:ident, $code:expr $(, $arg:expr)* $(,)?) => {
        $crate::error_log::log_message(
            $crate::error_log::LogLevel::$level,
            $code,
            "InnoDB",
            &[$($crate::errors::Arg::from($arg)),*],
        )
    };
}

/// `srv_fatal_error`: InnoDB cannot go on, and ends the server.
pub fn srv_fatal_error() -> ! {
    ib_log!(Error, errors::ER_IB_MSG_1156);
    error_log::flush_error_log_messages();
    std::process::exit(3)
}
