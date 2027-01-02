// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, plugin/x/protocol/protobuf/mysqlx*.proto.

//! The messages of the X protocol. A name that two packages share has its package before it: `ExprObject` is `Mysqlx.Expr.Object`.

use crate::protobuf::*;

/// The kind of a frame from the client, `ClientMessages.Type`
#[allow(non_snake_case)]
pub mod ClientMessages {
    pub const CON_CAPABILITIES_GET: u8 = 1;
    pub const CON_CAPABILITIES_SET: u8 = 2;
    pub const CON_CLOSE: u8 = 3;
    pub const SESS_AUTHENTICATE_START: u8 = 4;
    pub const SESS_AUTHENTICATE_CONTINUE: u8 = 5;
    pub const SESS_RESET: u8 = 6;
    pub const SESS_CLOSE: u8 = 7;
    pub const SQL_STMT_EXECUTE: u8 = 12;
    pub const CRUD_FIND: u8 = 17;
    pub const CRUD_INSERT: u8 = 18;
    pub const CRUD_UPDATE: u8 = 19;
    pub const CRUD_DELETE: u8 = 20;
    pub const EXPECT_OPEN: u8 = 24;
    pub const EXPECT_CLOSE: u8 = 25;
    pub const CRUD_CREATE_VIEW: u8 = 30;
    pub const CRUD_MODIFY_VIEW: u8 = 31;
    pub const CRUD_DROP_VIEW: u8 = 32;
    pub const PREPARE_PREPARE: u8 = 40;
    pub const PREPARE_EXECUTE: u8 = 41;
    pub const PREPARE_DEALLOCATE: u8 = 42;
    pub const CURSOR_OPEN: u8 = 43;
    pub const CURSOR_CLOSE: u8 = 44;
    pub const CURSOR_FETCH: u8 = 45;
    pub const COMPRESSION: u8 = 46;
}

/// The kind of a frame to the client, `ServerMessages.Type`
#[allow(non_snake_case)]
pub mod ServerMessages {
    pub const OK: u8 = 0;
    pub const ERROR: u8 = 1;
    pub const CONN_CAPABILITIES: u8 = 2;
    pub const SESS_AUTHENTICATE_CONTINUE: u8 = 3;
    pub const SESS_AUTHENTICATE_OK: u8 = 4;
    pub const NOTICE: u8 = 11;
    pub const RESULTSET_COLUMN_META_DATA: u8 = 12;
    pub const RESULTSET_ROW: u8 = 13;
    pub const RESULTSET_FETCH_DONE: u8 = 14;
    pub const RESULTSET_FETCH_SUSPENDED: u8 = 15;
    pub const RESULTSET_FETCH_DONE_MORE_RESULTSETS: u8 = 16;
    pub const SQL_STMT_EXECUTE_OK: u8 = 17;
    pub const RESULTSET_FETCH_DONE_MORE_OUT_PARAMS: u8 = 18;
    pub const COMPRESSION: u8 = 19;
}

enumeration! {
    // mysqlx_datatypes.proto
    ScalarType {
        VSint = 1,
        VUint = 2,
        VNull = 3,
        VOctets = 4,
        VDouble = 5,
        VFloat = 6,
        VBool = 7,
        VString = 8,
    }
    AnyType { Scalar = 1, Object = 2, Array = 3 }
    // mysqlx_expr.proto
    ExprType {
        Ident = 1,
        Literal = 2,
        Variable = 3,
        FuncCall = 4,
        Operator = 5,
        Placeholder = 6,
        Object = 7,
        Array = 8,
    }
    DocumentPathItemType {
        Member = 1,
        MemberAsterisk = 2,
        ArrayIndex = 3,
        ArrayIndexAsterisk = 4,
        DoubleAsterisk = 5,
    }
    // mysqlx_crud.proto
    DataModel { Document = 1, Table = 2 }
    Direction { Asc = 1, Desc = 2 }
    UpdateType {
        Set = 1,
        ItemRemove = 2,
        ItemSet = 3,
        ItemReplace = 4,
        ItemMerge = 5,
        ArrayInsert = 6,
        ArrayAppend = 7,
        MergePatch = 8,
    }
    RowLock { SharedLock = 1, ExclusiveLock = 2 }
    RowLockOptions { Nowait = 1, SkipLocked = 2 }
    ViewAlgorithm { Undefined = 1, Merge = 2, Temptable = 3 }
    ViewSqlSecurity { Invoker = 1, Definer = 2 }
    ViewCheckOption { Local = 1, Cascaded = 2 }
    // mysqlx_expect.proto
    ConditionOperation { ExpectOpSet = 0, ExpectOpUnset = 1 }
    CtxOperation { ExpectCtxCopyPrev = 0, ExpectCtxEmpty = 1 }
    // mysqlx_prepare.proto
    PrepareType { Find = 0, Insert = 1, Update = 2, Delete = 4, Stmt = 5 }
    // mysqlx_cursor.proto
    CursorOpenType { PrepareExecute = 0 }
}

// mysqlx_datatypes.proto
messages! {
    ScalarString {
        1: required value: Vec<u8>,
        2: optional collation: u64,
    }
    ScalarOctets {
        1: required value: Vec<u8>,
        2: optional content_type: u32,
    }
    Scalar {
        1: required type_: ScalarType,
        2: optional v_signed_int: i64,
        3: optional v_unsigned_int: u64,
        5: optional v_octets: ScalarOctets,
        6: optional v_double: f64,
        7: optional v_float: f32,
        8: optional v_bool: bool,
        9: optional v_string: ScalarString,
    }
    ObjectField {
        1: required key: Vec<u8>,
        2: required value: Any,
    }
    Object {
        1: repeated fld: ObjectField,
    }
    Array {
        1: repeated value: Any,
    }
    Any {
        1: required type_: AnyType,
        2: optional scalar: Scalar,
        3: optional obj: Object,
        4: optional array: Array,
    }
}

// mysqlx_sql.proto
messages! {
    StmtExecute {
        3: optional namespace: Vec<u8>,
        1: required stmt: Vec<u8>,
        2: repeated args: Any,
        4: optional compact_metadata: bool,
    }
}

// mysqlx_session.proto
messages! {
    AuthenticateStart {
        1: required mech_name: Vec<u8>,
        2: optional auth_data: Vec<u8>,
        3: optional initial_response: Vec<u8>,
    }
    /// From both sides
    AuthenticateContinue {
        1: required auth_data: Vec<u8>,
    }
    AuthenticateOk {
        1: optional auth_data: Vec<u8>,
    }
    SessionReset {
        1: optional keep_open: bool,
    }
}

// mysqlx_connection.proto
messages! {
    Capability {
        1: required name: Vec<u8>,
        2: required value: Any,
    }
    Capabilities {
        1: repeated capabilities: Capability,
    }
    CapabilitiesSet {
        1: required capabilities: Capabilities,
    }
}

// mysqlx_notice.proto
messages! {
    /// `level` is a `Warning.Level`
    NoticeWarning {
        1: optional level: u32,
        2: required code: u32,
        3: required msg: Vec<u8>,
    }
    /// `param` is a `SessionStateChanged.Parameter`
    SessionStateChanged {
        1: required param: u32,
        2: repeated value: Scalar,
    }
    GroupReplicationStateChanged {
        1: required type_: u32,
        2: optional view_id: Vec<u8>,
    }
}

// mysqlx_expect.proto
messages! {
    ExpectCondition {
        1: required condition_key: u32,
        2: optional condition_value: Vec<u8>,
        3: optional op: ConditionOperation,
    }
    ExpectOpen {
        1: optional op: CtxOperation,
        2: repeated cond: ExpectCondition,
    }
}

// mysqlx_expr.proto
messages! {
    Expr {
        1: required type_: ExprType,
        2: optional identifier: ColumnIdentifier,
        3: optional variable: Vec<u8>,
        4: optional literal: Scalar,
        5: optional function_call: FunctionCall,
        6: optional operator: Operator,
        7: optional position: u32,
        8: optional object: ExprObject,
        9: optional array: ExprArray,
    }
    Identifier {
        1: required name: Vec<u8>,
        2: optional schema_name: Vec<u8>,
    }
    DocumentPathItem {
        1: required type_: DocumentPathItemType,
        2: optional value: Vec<u8>,
        3: optional index: u32,
    }
    ColumnIdentifier {
        1: repeated document_path: DocumentPathItem,
        2: optional name: Vec<u8>,
        3: optional table_name: Vec<u8>,
        4: optional schema_name: Vec<u8>,
    }
    FunctionCall {
        1: required name: Identifier,
        2: repeated param: Expr,
    }
    Operator {
        1: required name: Vec<u8>,
        2: repeated param: Expr,
    }
    ExprObjectField {
        1: required key: Vec<u8>,
        2: required value: Expr,
    }
    ExprObject {
        1: repeated fld: ExprObjectField,
    }
    ExprArray {
        1: repeated value: Expr,
    }
}

// mysqlx_crud.proto
messages! {
    Column {
        1: optional name: Vec<u8>,
        2: optional alias: Vec<u8>,
        3: repeated document_path: DocumentPathItem,
    }
    Projection {
        1: required source: Expr,
        2: optional alias: Vec<u8>,
    }
    Collection {
        1: required name: Vec<u8>,
        2: optional schema: Vec<u8>,
    }
    Limit {
        1: required row_count: u64,
        2: optional offset: u64,
    }
    LimitExpr {
        1: required row_count: Expr,
        2: optional offset: Expr,
    }
    Order {
        1: required expr: Expr,
        2: optional direction: Direction,
    }
    UpdateOperation {
        1: required source: ColumnIdentifier,
        2: required operation: UpdateType,
        3: optional value: Expr,
    }
    Find {
        2: required collection: Collection,
        3: optional data_model: DataModel,
        4: repeated projection: Projection,
        11: repeated args: Scalar,
        5: optional criteria: Expr,
        6: optional limit: Limit,
        7: repeated order: Order,
        8: repeated grouping: Expr,
        9: optional grouping_criteria: Expr,
        12: optional locking: RowLock,
        13: optional locking_options: RowLockOptions,
        14: optional limit_expr: LimitExpr,
    }
    TypedRow {
        1: repeated field: Expr,
    }
    Insert {
        1: required collection: Collection,
        2: optional data_model: DataModel,
        3: repeated projection: Column,
        4: repeated row: TypedRow,
        5: repeated args: Scalar,
        6: optional upsert: bool,
    }
    Update {
        2: required collection: Collection,
        3: optional data_model: DataModel,
        4: optional criteria: Expr,
        5: optional limit: Limit,
        6: repeated order: Order,
        7: repeated operation: UpdateOperation,
        8: repeated args: Scalar,
        9: optional limit_expr: LimitExpr,
    }
    Delete {
        1: required collection: Collection,
        2: optional data_model: DataModel,
        3: optional criteria: Expr,
        4: optional limit: Limit,
        5: repeated order: Order,
        6: repeated args: Scalar,
        7: optional limit_expr: LimitExpr,
    }
    CreateView {
        1: required collection: Collection,
        2: optional definer: Vec<u8>,
        3: optional algorithm: ViewAlgorithm,
        4: optional security: ViewSqlSecurity,
        5: optional check: ViewCheckOption,
        6: repeated column: Vec<u8>,
        7: required stmt: Find,
        8: optional replace_existing: bool,
    }
    ModifyView {
        1: required collection: Collection,
        2: optional definer: Vec<u8>,
        3: optional algorithm: ViewAlgorithm,
        4: optional security: ViewSqlSecurity,
        5: optional check: ViewCheckOption,
        6: repeated column: Vec<u8>,
        7: optional stmt: Find,
    }
    DropView {
        1: required collection: Collection,
        2: optional if_exists: bool,
    }
}

// mysqlx_prepare.proto
messages! {
    PrepareOneOfMessage {
        1: required type_: PrepareType,
        2: optional find: Find,
        3: optional insert: Insert,
        4: optional update: Update,
        5: optional delete: Delete,
        6: optional stmt_execute: StmtExecute,
    }
    Prepare {
        1: required stmt_id: u32,
        2: required stmt: PrepareOneOfMessage,
    }
    PrepareExecute {
        1: required stmt_id: u32,
        2: repeated args: Any,
        3: optional compact_metadata: bool,
    }
    PrepareDeallocate {
        1: required stmt_id: u32,
    }
}

// mysqlx_cursor.proto
messages! {
    CursorOpenOneOfMessage {
        1: required type_: CursorOpenType,
        2: optional prepare_execute: PrepareExecute,
    }
    CursorOpen {
        1: required cursor_id: u32,
        4: required stmt: CursorOpenOneOfMessage,
        5: optional fetch_rows: u64,
    }
    CursorFetch {
        1: required cursor_id: u32,
        5: optional fetch_rows: u64,
    }
    CursorClose {
        1: required cursor_id: u32,
    }
    /// A message without fields: `Close`, `CapabilitiesGet`, …
    Empty {}
}

macro_rules! client_messages {
    ($($id:ident: $Variant:ident($t:ty),)*) => {
        /// `Message_request`: a message of the client, taken apart.
        #[derive(Clone, Debug, PartialEq)]
        pub enum ClientMessage {
            $($Variant(Box<$t>),)*
            /// Of a kind that the server does not know
            Unknown,
        }

        impl ClientMessage {
            /// `Message_cache::alloc_message`, and the parsing
            pub fn parse(message_type: u8, payload: &[u8]) -> Result<ClientMessage, ParseError> {
                Ok(match message_type {
                    $(ClientMessages::$id => ClientMessage::$Variant(Box::new(parse(payload)?)),)*
                    _ => ClientMessage::Unknown,
                })
            }

            pub fn is_known(message_type: u8) -> bool {
                matches!(message_type, $(ClientMessages::$id)|*)
            }
        }

        /// The messages that have a client's number, with their fields
        pub static CLIENT_MESSAGE_FIELDS: &[(u8, fn() -> &'static [FieldInfo])] = &[$((
            ClientMessages::$id,
            || <$t as Value>::FIELDS.map_or(&[], |fields| fields()),
        ),)*];
    };
}

client_messages! {
    CON_CAPABILITIES_GET: CapabilitiesGet(Empty),
    CON_CAPABILITIES_SET: CapabilitiesSet(CapabilitiesSet),
    CON_CLOSE: ConnectionClose(Empty),
    SESS_AUTHENTICATE_START: AuthenticateStart(AuthenticateStart),
    SESS_AUTHENTICATE_CONTINUE: AuthenticateContinue(AuthenticateContinue),
    SESS_RESET: SessionReset(SessionReset),
    SESS_CLOSE: SessionClose(Empty),
    SQL_STMT_EXECUTE: StmtExecute(StmtExecute),
    CRUD_FIND: Find(Find),
    CRUD_INSERT: Insert(Insert),
    CRUD_UPDATE: Update(Update),
    CRUD_DELETE: Delete(Delete),
    EXPECT_OPEN: ExpectOpen(ExpectOpen),
    EXPECT_CLOSE: ExpectClose(Empty),
    CRUD_CREATE_VIEW: CreateView(CreateView),
    CRUD_MODIFY_VIEW: ModifyView(ModifyView),
    CRUD_DROP_VIEW: DropView(DropView),
    PREPARE_PREPARE: Prepare(Prepare),
    PREPARE_EXECUTE: PrepareExecute(PrepareExecute),
    PREPARE_DEALLOCATE: PrepareDeallocate(PrepareDeallocate),
    CURSOR_OPEN: CursorOpen(CursorOpen),
    CURSOR_CLOSE: CursorClose(CursorClose),
    CURSOR_FETCH: CursorFetch(CursorFetch),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proto2_as_clients_see_it() {
        let scalar = |bytes: &[u8]| parse::<Scalar>(bytes);
        // type V_SINT, v_signed_int -2
        let parsed = scalar(b"\x08\x01\x10\x03").unwrap();
        assert_eq!((parsed.type_, parsed.v_signed_int), (ScalarType::VSint, Some(-2)));
        // The type is required, and 9 is none.
        assert_eq!(scalar(b"\x10\x03"), Err(ParseError::Malformed));
        assert_eq!(scalar(b"\x08\x09"), Err(ParseError::Malformed));
        // A field that nobody knows, and a known one of another wire type, are passed over.
        assert!(
            scalar(b"\x08\x03\xa2\x06\x02ab\x15\0\0\0\0")
                .unwrap()
                .v_signed_int
                .is_none()
        );
        // A message in two parts is one: content_type comes alone, then the required value.
        let parsed = scalar(b"\x08\x04\x2a\x02\x10\x02\x2a\x03\x0a\x01x").unwrap();
        let octets = parsed.v_octets.unwrap();
        assert_eq!((&octets.value[..], octets.content_type), (&b"x"[..], Some(2)));
        assert_eq!(scalar(b"\x08\x04\x2a\x02\x10\x02"), Err(ParseError::Malformed));
        for cut in [&b"\x08"[..], b"\x08\x04\x2a\x05", b"\x00\x00"] {
            assert_eq!(scalar(cut), Err(ParseError::Malformed), "{cut:?}");
        }
        // 0 and the end of a group end the outermost message, and nothing may follow.
        for end in [&b"\x0c"[..], b"\x04", b"\x00"] {
            let message = [b"\x08\x04", end].concat();
            assert!(scalar(&message).is_ok(), "{end:?}");
            assert_eq!(
                scalar(&[&message[..], b"\x08"].concat()),
                Err(ParseError::BytesLeft),
                "{end:?}"
            );
        }
        assert_eq!(
            parse::<Any>(b"\x08\x01\x12\x03\x08\x04\x00"),
            Err(ParseError::Malformed)
        );
    }

    #[test]
    fn nesting_has_an_end() {
        // Arrays in arrays: each level is two messages, Any and Array.
        let nested = |levels: usize| {
            let mut any = b"\x08\x03".to_vec();
            for _ in 0..levels {
                let mut array = Vec::new();
                put_field_bytes(&mut array, 1, &any);
                any = b"\x08\x03".to_vec();
                put_field_bytes(&mut any, 4, &array);
            }
            parse::<Any>(&any)
        };
        assert!(nested(50).is_ok());
        assert_eq!(nested(51), Err(ParseError::TooDeep));
    }

    #[test]
    fn what_is_written_reads_the_same() {
        let any = Any {
            type_: AnyType::Array,
            array: Some(Array {
                value: vec![Any {
                    type_: AnyType::Scalar,
                    scalar: Some(Scalar {
                        type_: ScalarType::VString,
                        v_string: Some(ScalarString {
                            value: b"PLAIN".to_vec(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        // As the C++ library writes it.
        let expected = b"\x08\x03\x22\x11\x0a\x0f\x08\x01\x12\x0b\x08\x08\x4a\x07\x0a\x05PLAIN";
        assert_eq!(any.to_bytes(), expected);
        assert_eq!(parse::<Any>(expected).unwrap().to_bytes(), expected);
    }
}
