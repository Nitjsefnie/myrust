//! An undo tablespace that is made anew while transactions begin and end

mod common;

use std::sync::atomic::{AtomicUsize, Ordering::*};

use common::engine::*;
use common::rows::*;
use innodb::log0log::*;
use innodb::trx0purge::*;
use innodb::trx0sys::*;
use innodb::trx0trx::*;
use innodb::undo::undo_space_state::*;
use innodb::undo::*;

static MADE: AtomicUsize = AtomicUsize::new(0);

fn of(num: u8) -> undo_space_info {
    let mut all = undo_spaces().all().into_iter();
    all.find(|space| undo_id2num(space.0) == num).unwrap()
}

/// In place of the dictionary: as long as the log file says that the undo tablespace is being made, no transaction may get it.
fn told(name: &str, change: &mut dyn FnMut() -> Option<undo_change_t>) -> bool {
    let Some((id, state)) = change() else { return false };
    let num = undo_id2num(id);
    assert_eq!((name, state), ("u3", "active"));
    assert!(undo_spaces().is_active_truncate_log_present(num));
    assert_eq!(of(num).3, INACTIVE_IMPLICIT);
    // The first time the dictionary cannot be written: it is tried again.
    MADE.fetch_add(1, Relaxed) > 0
}

#[test]
fn not_used_before_it_is_made() {
    let dir = TestDir::new("undo", 16384);
    let srv = dir.start();
    dd_change_undo_space.set(told).unwrap();
    let t = create_rows_table(50, false);
    let first = undo_spaces().create("u3", "u3.ibu").unwrap().unwrap();
    let num = undo_id2num(first);
    let mut sessions: Vec<_> = (0..6).map(|_| Session::new(&t)).collect();
    for (k, s) in (0..).zip(&mut sessions) {
        s.begin(REPEATABLE_READ);
        s.insert((k, k, 10)).unwrap();
    }
    assert_eq!(undo_spaces().alter_inactive(num, false), Ok(true));
    purge_sys().purge_all().unwrap();
    assert_eq!((of(num).0, of(num).3), (first, INACTIVE_EXPLICIT));
    undo_spaces().alter_active(num);
    sessions.iter_mut().for_each(Session::commit);
    for _ in 0..3 {
        purge_sys().purge_all().unwrap();
    }
    assert_eq!(MADE.load(Relaxed), 2);
    assert!(of(num).0 < first && of(num).3 == ACTIVE);
    assert!(!undo_spaces().is_active_truncate_log_present(num));
    assert_eq!(sessions[0].read(0, 10).unwrap().len(), 6);
    for (k, s) in (10..).zip(&mut sessions) {
        s.insert((k, k, 10)).unwrap();
    }
    log_sys().flush_to_disk();
    drop((sessions, t));
    srv.crash();
    // A start that deletes what was not finished is killed: the log has changes of a file that is gone.
    std::fs::write(dir.path.join(format!("undo_{num}_trunc.log")), [0; 16384]).unwrap();
    std::fs::remove_file(dir.path.join("u3.ibu")).unwrap();
    let srv = dir.start();
    assert_eq!(undo_spaces().all().len(), 2);
    srv.crash();
}
