// Copyright (c) 2017, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/parse_tree_window.h, the frames of sql/parse_tree_nodes.h and of sql/window_lex.h.

//! `WINDOW w AS (...)` and `OVER (...)`.

use crate::lex_string::LexString;
use crate::parse_location::Pos;
use crate::parse_tree_items::Expr;
use crate::parse_tree_nodes::PtOrderList;
use mysys::my_time::IntervalType;

/// `PT_window`
#[derive(Clone, Debug)]
pub struct PtWindow {
    pub pos: Pos,
    /// `m_name`: given by `WINDOW name AS`, or a reference: `OVER name`, where nothing else is set.
    pub name: Option<LexString>,
    pub partition_by: Option<PtOrderList>,
    pub order_by: Option<PtOrderList>,
    /// `None` only for a reference.
    pub frame: Option<PtFrame>,
    /// `m_inherit_from`: the name in `(name ...)`.
    pub inherit_from: Option<LexString>,
    /// `is_reference()`
    pub is_reference: bool,
}

/// `enum_window_frame_unit`
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WindowFrameUnit {
    Rows,
    Range,
    Groups,
}

/// `enum_window_border_type`
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WindowBorderType {
    UnboundedPreceding,
    UnboundedFollowing,
    CurrentRow,
    ValuePreceding,
    ValueFollowing,
}

/// `enum_window_frame_exclusion`
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WindowFrameExclusion {
    NoOthers,
    CurrentRow,
    Ties,
    Group,
}

/// `PT_border`
#[derive(Clone, Debug)]
pub struct PtBorder {
    pub pos: Pos,
    pub border_type: WindowBorderType,
    pub value: Option<Expr>,
    /// `m_date_time`, `m_int_type`: the value is an interval.
    pub int_type: Option<IntervalType>,
}

/// `PT_frame`, with its `PT_borders` and `PT_exclusion`
#[derive(Clone, Debug)]
pub struct PtFrame {
    pub pos: Pos,
    pub unit: WindowFrameUnit,
    pub from: PtBorder,
    pub to: PtBorder,
    pub exclusion: Option<WindowFrameExclusion>,
    /// The statement has none: this one is equivalent.
    pub originally_absent: bool,
}

impl PtWindow {
    /// `OVER name`
    pub(crate) fn reference(pos: Pos, name: LexString) -> Box<PtWindow> {
        Box::new(PtWindow {
            pos,
            name: Some(name),
            partition_by: None,
            order_by: None,
            frame: None,
            inherit_from: None,
            is_reference: true,
        })
    }
}

impl PtBorder {
    pub(crate) fn new(pos: Pos, border_type: WindowBorderType) -> Box<PtBorder> {
        Box::new(PtBorder {
            pos,
            border_type,
            value: None,
            int_type: None,
        })
    }

    pub(crate) fn at(
        pos: Pos,
        border_type: WindowBorderType,
        value: Expr,
        int_type: Option<IntervalType>,
    ) -> Box<PtBorder> {
        Box::new(PtBorder {
            pos,
            border_type,
            value: Some(value),
            int_type,
        })
    }
}

impl PtFrame {
    /// The frame of a window that names none.
    pub(crate) fn absent(ordered: bool) -> PtFrame {
        let to = match ordered {
            true => WindowBorderType::CurrentRow,
            false => WindowBorderType::UnboundedFollowing,
        };
        PtFrame {
            pos: Pos::default(),
            unit: WindowFrameUnit::Range,
            from: *PtBorder::new(Pos::default(), WindowBorderType::UnboundedPreceding),
            to: *PtBorder::new(Pos::default(), to),
            exclusion: None,
            originally_absent: true,
        }
    }
}
