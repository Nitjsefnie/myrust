//! A command whose results are calls: what the callbacks are told, in which order.

use handler::FieldType;
use mysys::{MyDecimal, MysqlTime};
use protocol::mysql_com::CLIENT_DEPRECATE_EOF;
use protocol::*;
use session::{Reported, SERVER_MORE_RESULTS_EXISTS, Thd};
use std::any::Any;
use strings::{CharsetInfo, my_charset_bin, my_charset_latin1};

#[derive(Default)]
struct Told(Vec<String>);

impl CommandCallbacks for Told {
    fn is_text(&self) -> bool {
        false
    }
    fn get_client_capabilities(&self) -> u32 {
        CLIENT_DEPRECATE_EOF
    }
    fn start_result_metadata(
        &mut self,
        _: &mut Thd,
        num_cols: usize,
        flags: u32,
        _: Option<&'static CharsetInfo>,
    ) -> Result<(), Reported> {
        self.0.push(format!("columns {num_cols} {flags}"));
        Ok(())
    }
    fn field_metadata(&mut self, field: &SendField<'_>, charset: &'static CharsetInfo) {
        let name = String::from_utf8_lossy(field.col_name);
        self.0.push(format!("{name} {:?} {}", field.field_type, charset.csname));
    }
    fn end_result_metadata(&mut self, _: &mut Thd, status: u32, warnings: u32) -> Result<(), Reported> {
        self.0.push(format!("end of columns {status} {warnings}"));
        Ok(())
    }
    fn start_row(&mut self) {
        self.0.push("row".into());
    }
    fn end_row(&mut self, _: &mut Thd) -> Result<(), Reported> {
        self.0.push("end of row".into());
        Ok(())
    }
    fn abort_row(&mut self) {
        self.0.push("no row".into());
    }
    fn get_null(&mut self) {
        self.0.push("null".into());
    }
    fn get_integer(&mut self, value: i64) {
        self.0.push(format!("integer {value}"));
    }
    fn get_longlong(&mut self, value: i64, is_unsigned: bool) {
        self.0.push(format!("longlong {value} {is_unsigned}"));
    }
    fn get_decimal(&mut self, _: &MyDecimal) {
        self.0.push("decimal".into());
    }
    fn get_double(&mut self, value: f64, _: u32) {
        self.0.push(format!("double {value}"));
    }
    fn get_date(&mut self, value: &MysqlTime) {
        self.0.push(format!("date {}", value.year));
    }
    fn get_time(&mut self, value: &MysqlTime, _: u32) {
        self.0.push(format!("time {}", value.hour));
    }
    fn get_datetime(&mut self, value: &MysqlTime, _: u32) {
        self.0.push(format!("datetime {}", value.year));
    }
    fn get_string(&mut self, value: &[u8], charset: &'static CharsetInfo) {
        self.0.push(format!("string {value:?} {}", charset.csname));
    }
    fn handle_ok(&mut self, status: u32, warnings: u32, rows: u64, id: u64, message: &[u8]) {
        let message = String::from_utf8_lossy(message);
        self.0.push(format!("ok {status} {warnings} {rows} {id} {message:?}"));
    }
    fn handle_error(&mut self, errno: u32, text: &[u8], _: &[u8; 5]) {
        self.0.push(format!("error {errno} {}", String::from_utf8_lossy(text)));
    }
}

fn column(name: &str, field_type: FieldType) -> SendField<'_> {
    SendField {
        db_name: b"",
        table_name: b"",
        org_table_name: b"",
        col_name: name.as_bytes(),
        org_col_name: b"",
        length: 1,
        flags: 0,
        decimals: 0,
        field_type,
    }
}

#[test]
fn a_result_set_as_calls() {
    let thd = &mut Thd::new(1);
    thd.server_status = SERVER_MORE_RESULTS_EXISTS;
    let net = Net::new(None, thd.shared.clone());
    let mut protocol = Protocol::with_callbacks(net, Box::new(Told::default()));
    // The commands of prepared statements do not make it a binary one.
    protocol.set_protocol_type(ProtocolType::Binary);
    assert_eq!(protocol.protocol_type(), ProtocolType::Callback);
    let columns = [
        (column("a", FieldType::Varchar), my_charset_latin1),
        (column("b", FieldType::Tiny), my_charset_bin),
    ];
    protocol
        .send_result_metadata(thd, columns.into_iter(), SEND_NUM_ROWS | SEND_EOF)
        .unwrap();
    protocol.start_row();
    // No conversion: that is for who has the callbacks.
    protocol.store_string(b"\xe4", my_charset_latin1);
    protocol.store_tiny(-1, 5);
    protocol.store_longlong(-1, true, 0);
    protocol.store_null();
    protocol.store_double(0.5, 2, 0);
    protocol.end_row(thd).unwrap();
    thd.my_eof();
    protocol.send_statement_status(thd);
    protocol.send_statement_status(thd);
    thd.da().reset_status();
    protocol.store_ps_status(thd, 7, 1, 2, 70000).unwrap();
    thd.da().disable_status();
    protocol.send_statement_status(thd);
    thd.da().reset_status();
    let _ = thd.my_error(errors::ER_BAD_DB_ERROR, &["d".into()]);
    protocol.send_statement_status(thd);

    let told: Box<dyn Any> = protocol.into_callbacks().unwrap();
    let told = told.downcast::<Told>().unwrap().0;
    let expected = "columns 2 5|a Varchar latin1|b Tiny binary|end of columns 8 0|row|string [228] latin1|integer -1|\
                    longlong -1 true|null|double 0.5|end of row|ok 8 0 0 0 \"\"|columns 4 5|stmt_id VarString utf8mb3|\
                    column_no VarString utf8mb3|param_no VarString utf8mb3|warning_no VarString utf8mb3|end of columns 8 0|\
                    row|integer 7|integer 1|integer 2|integer 65535|end of row|error 1049 Unknown database 'd'";
    assert_eq!(told.join("|"), expected);
}
