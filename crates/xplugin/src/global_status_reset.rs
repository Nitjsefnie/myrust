// Copyright (c) 2018, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, plugin/x/tests/components/{global_status_reset,test_emit_gr_notifications}.cc.

//! The component `mysqlx_global_reset`: functions that count the status variables of the plugin from 0 again, and that tell its clients what
//! group replication would.

use crate::{NoticeType, publish, reset};
use components::{Component, Parts};
use item::item_udf_func::{UdfArg, UdfCall, UdfFunc, register_udf, unregister_udf};
use session::{Reported, Thd};

pub static COMPONENT: Component = Component {
    file: "component_mysqlx_global_reset",
    name: RESET,
    provides: &[],
    requires: &[],
    registration_failed: 0,
    parts: Parts {
        owner: "mysqlx_global_status_reset",
        system_variables: &[],
        status_variables: &[],
        instruments: &[],
        init: |_| {
            FUNCTIONS.iter().copied().for_each(register_udf);
            Ok(())
        },
        deinit: |_| FUNCTIONS.iter().for_each(|f| unregister_udf(f.name)),
    },
};

const RESET: &str = "mysqlx_reset_global_status_variables";

static FUNCTIONS: &[UdfFunc] = &[
    function(RESET, |_, _| Ok(()), |_, _| Ok(Some(reset().into()))),
    function("emit_member_role_change", one_argument, |_, args| {
        emit(NoticeType::GroupReplicationMemberRoleChanged, args)
    }),
    function("emit_member_state_change", one_argument, |_, args| {
        emit(NoticeType::GroupReplicationMemberStateChanged, args)
    }),
    function("emit_view_change", one_argument, |_, args| {
        emit(NoticeType::GroupReplicationViewChanged, args)
    }),
    function("emit_quorum_loss", one_argument, |_, args| {
        emit(NoticeType::GroupReplicationQuorumLoss, args)
    }),
];

const fn function(
    name: &'static str,
    init: fn(&mut Thd, &[UdfArg]) -> Result<(), &'static str>,
    func: fn(&mut Thd, &[UdfArg]) -> Result<Option<i64>, Reported>,
) -> UdfFunc {
    UdfFunc {
        name,
        init,
        func: UdfCall::Int(func),
        nullable_by_arguments: true,
    }
}

fn one_argument(_: &mut Thd, args: &[UdfArg]) -> Result<(), &'static str> {
    if args.len() == 1 { Ok(()) } else { Err("") }
}

fn emit(notice: NoticeType, args: &[UdfArg]) -> Result<Option<i64>, Reported> {
    let view_id = args[0].text();
    if view_id.is_empty() {
        return Ok(Some(0));
    }
    publish(notice, view_id);
    Ok(Some(1))
}
