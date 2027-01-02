// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, plugin/x/src/notices.cc, plugin/x/src/mq/notice_output_queue.cc, plugin/x/src/mq/notice_configuration.h,
// plugin/x/src/mq/broker_task.cc, plugin/x/src/ngs/notice_descriptor.cc.

//! Notices: warnings of a statement, and what the server tells a client without being asked, which waits in a queue of the session until
//! the client's thread sends it.

use crate::encoder::Encoder;
use crate::messages::{GroupReplicationStateChanged, NoticeWarning};
use crate::protobuf::Message;
use crate::server::instance;
use crate::status_variables::GLOBALS;
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering::Relaxed};

/// `Notice.Frame.Type`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameType {
    Warning = 1,
    SessionStateChanged = 3,
    GroupReplicationStateChanged = 4,
    ServerHello = 5,
}

/// `Notice.Frame.Scope`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameScope {
    Global = 1,
    Local = 2,
}

/// `Notice.Warning.Level`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WarningLevel {
    Note = 1,
    Warning = 2,
    Error = 3,
}

/// `Notice_type`: what a client can switch on and off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeType {
    Warning,
    GroupReplicationQuorumLoss,
    GroupReplicationViewChanged,
    GroupReplicationMemberRoleChanged,
    GroupReplicationMemberStateChanged,
}

/// `get_map_of_notice_names`, in its order
pub const NOTICE_NAMES: [(&str, NoticeType); 5] = [
    (
        "group_replication/membership/quorum_loss",
        NoticeType::GroupReplicationQuorumLoss,
    ),
    (
        "group_replication/membership/view",
        NoticeType::GroupReplicationViewChanged,
    ),
    (
        "group_replication/status/role_change",
        NoticeType::GroupReplicationMemberRoleChanged,
    ),
    (
        "group_replication/status/state_change",
        NoticeType::GroupReplicationMemberStateChanged,
    ),
    ("warnings", NoticeType::Warning),
];

/// `Notice_configuration` and `Notice_output_queue` of a session
pub struct NoticeQueue {
    enabled: AtomicU8,
    waiting: Mutex<VecDeque<(NoticeType, Arc<[u8]>)>>,
    /// Their number, so that a session with nothing to tell takes no lock for each row
    length: AtomicUsize,
}

impl Default for NoticeQueue {
    fn default() -> Self {
        NoticeQueue {
            enabled: AtomicU8::new(1 << NoticeType::Warning as u8),
            waiting: Mutex::default(),
            length: AtomicUsize::new(0),
        }
    }
}

impl NoticeQueue {
    pub fn is_enabled(&self, notice: NoticeType) -> bool {
        self.enabled.load(Relaxed) & 1 << notice as u8 != 0
    }

    pub fn set_enabled(&self, notice: NoticeType, on: bool) {
        let bit = 1 << notice as u8;
        match on {
            true => self.enabled.fetch_or(bit, Relaxed),
            false => self.enabled.fetch_and(!bit, Relaxed),
        };
    }

    /// `emplace`
    pub fn push(&self, notice: NoticeType, payload: Arc<[u8]>) {
        if self.is_enabled(notice) {
            let mut waiting = self.waiting.lock();
            waiting.push_back((notice, payload));
            self.length.store(waiting.len(), Relaxed);
        }
    }

    fn pop(&self) -> Option<(NoticeType, Arc<[u8]>, bool)> {
        if self.length.load(Relaxed) == 0 {
            return None;
        }
        let mut waiting = self.waiting.lock();
        let (notice, payload) = waiting.pop_front()?;
        self.length.store(waiting.len(), Relaxed);
        Some((notice, payload, waiting.is_empty()))
    }
}

impl Encoder {
    /// `encode_queued_items`; with `last_force_flush` the client gets them at once.
    pub fn send_queued_notices(&mut self, last_force_flush: bool) {
        let Some(session) = self.session.clone() else { return };
        while let Some((notice, payload, is_last)) = session.notices.pop() {
            let frame = match notice {
                NoticeType::Warning => FrameType::Warning,
                _ => FrameType::GroupReplicationStateChanged,
            };
            if !self.send_notice(frame, FrameScope::Global, &payload, last_force_flush && is_last) {
                break;
            }
        }
    }
}

/// `serialize_warning`
pub fn serialize_warning(level: WarningLevel, code: u32, msg: &[u8]) -> Vec<u8> {
    let warning = NoticeWarning {
        level: Some(level as u32),
        code,
        msg: msg.to_vec(),
        ..Default::default()
    };
    warning.to_bytes()
}

/// `Broker_task::distribute`: what group replication tells goes into the queue of each session.
pub fn publish(notice: NoticeType, view_id: &[u8]) {
    let Some(server) = instance() else { return };
    GLOBALS.notified_by_group_replication.add(1);
    let change = GroupReplicationStateChanged {
        type_: match notice {
            NoticeType::GroupReplicationQuorumLoss => 1,
            NoticeType::GroupReplicationViewChanged => 2,
            NoticeType::GroupReplicationMemberRoleChanged => 3,
            NoticeType::GroupReplicationMemberStateChanged => 4,
            NoticeType::Warning => return,
        },
        view_id: Some(view_id.to_vec()).filter(|id| !id.is_empty()),
        ..Default::default()
    };
    let payload: Arc<[u8]> = change.to_bytes().into();
    for client in server.clients() {
        if let Some(session) = client.session() {
            session.notices.push(notice, payload.clone());
        }
    }
}
