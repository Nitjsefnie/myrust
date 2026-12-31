//! What MySQL 9.7.4 does: INSERT INTO b VALUES (0, 'x'), (0, 'y') sets LAST_INSERT_ID() to 1 each time it runs, and b stays empty.

#[path = "../../handler/tests/common/mod.rs"]
mod common;

use blackhole::BlackholeHton;
use common::table_of;
use errors::HaError;
use handler::*;
use session::{Thd, ThreadType};
use std::sync::Arc;

#[test]
fn takes_rows_and_has_none() {
    let thd = &mut Thd::new(1);
    let types = ["int not null auto_increment", "varchar(9)"];
    let share = table_of(thd, Arc::new(BlackholeHton), RowType::Default, &types, &["PRIMARY c0"]);
    let mut table = Table::open(thd, Arc::new(share), 0).unwrap();
    table.use_all_columns();
    for _ in 0..2 {
        for id in 1..=2 {
            table.restore_default_values();
            table.next_number_field = Some(0);
            table.ha_write_row(thd).unwrap();
            assert_eq!(table.state.insert_id_for_cur_row, id);
        }
        table.ha_release_auto_increment();
    }
    table.info(thd, HA_STATUS_VARIABLE | HA_STATUS_AUTO).unwrap();
    assert_eq!(
        (table.file.stats().records, table.file.stats().auto_increment_value),
        (0, 1)
    );
    table.ha_rnd_init(thd, true).unwrap();
    assert_eq!(table.ha_rnd_next(thd), Err(HaError::END_OF_FILE));
    assert_eq!(table.ha_delete_row(thd, 0), Err(HaError::WRONG_COMMAND));
    // The applier of a replica finds and deletes what is not there.
    thd.system_thread = ThreadType::SlaveWorker;
    assert_eq!(table.ha_rnd_next(thd), Ok(()));
    assert_eq!(table.ha_delete_row(thd, 0), Ok(()));
}
