// Copyright (c) 2005, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql-common/my_decimal.cc.

//! What a session says when a decimal operation goes wrong.

use crate::{Severity, Thd};
use errors::Arg;
use mysys::MyDecimal;
use mysys::decimal::*;
use mysys::my_decimal::DecimalCheck;

/// `DECIMAL_MAX_STR_LENGTH`
const DECIMAL_MAX_STR_LENGTH: usize = 9 * 9 + 2;

impl DecimalCheck for Thd {
    fn report(&mut self, result: i32, value: &MyDecimal) {
        let mut buf = [0; DECIMAL_MAX_STR_LENGTH + 1];
        let text = |buf: &mut [u8]| decimal2string(value, buf, 0, 0).1;
        let no_row = Arg::from(-1i64);
        match result {
            E_DEC_TRUNCATED => {
                self.push_warning(Severity::Warning, errors::WARN_DATA_TRUNCATED, &["".into(), no_row]);
            }
            E_DEC_OVERFLOW => {
                let len = text(&mut buf);
                let args = ["DECIMAL".into(), buf[..len].into()];
                self.push_warning(Severity::Warning, errors::ER_TRUNCATED_WRONG_VALUE, &args);
            }
            E_DEC_DIV_ZERO => self.push_warning(Severity::Warning, errors::ER_DIVISION_BY_ZERO, &[]),
            E_DEC_BAD_NUM => {
                let len = text(&mut buf);
                let args = ["DECIMAL".into(), buf[..len].into(), "".into(), no_row];
                self.push_warning(Severity::Warning, errors::ER_TRUNCATED_WRONG_VALUE_FOR_FIELD, &args);
            }
            _ => {
                let _ = self.my_error(errors::ER_OUT_OF_RESOURCES, &[]);
            }
        }
    }
}
