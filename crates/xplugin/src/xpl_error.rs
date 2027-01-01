// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, plugin/x/src/xpl_error.h, plugin/x/src/ngs/error_code.h.

//! The errors of the X plugin. Their numbers stand in no message file, and a client gets them with the texts that are written where they
//! are made.

use errors::ER_ACCESS_DENIED_ERROR;

macro_rules! numbers {
    ($($name:ident = $number:literal,)*) => {
        $(pub const $name: u32 = $number;)*
    };
}

numbers! {
    ER_X_BAD_MESSAGE = 5000,
    ER_X_CAPABILITIES_PREPARE_FAILED = 5001,
    ER_X_CAPABILITY_NOT_FOUND = 5002,
    ER_X_INVALID_PROTOCOL_DATA = 5003,
    ER_X_BAD_CONNECTION_SESSION_ATTRIBUTE_VALUE_LENGTH = 5004,
    ER_X_BAD_CONNECTION_SESSION_ATTRIBUTE_KEY_LENGTH = 5005,
    ER_X_BAD_CONNECTION_SESSION_ATTRIBUTE_EMPTY_KEY = 5006,
    ER_X_BAD_CONNECTION_SESSION_ATTRIBUTE_LENGTH = 5007,
    ER_X_BAD_CONNECTION_SESSION_ATTRIBUTE_TYPE = 5008,
    ER_X_CAPABILITY_SET_NOT_ALLOWED = 5009,
    ER_X_SERVICE_ERROR = 5010,
    ER_X_SESSION = 5011,
    ER_X_INVALID_ARGUMENT = 5012,
    ER_X_MISSING_ARGUMENT = 5013,
    ER_X_BAD_INSERT_DATA = 5014,
    ER_X_CMD_NUM_ARGUMENTS = 5015,
    ER_X_CMD_ARGUMENT_TYPE = 5016,
    ER_X_CMD_ARGUMENT_VALUE = 5017,
    ER_X_BAD_UPSERT_DATA = 5018,
    ER_X_DUPLICATED_CAPABILITIES = 5019,
    ER_X_CMD_ARGUMENT_OBJECT_EMPTY = 5020,
    ER_X_CMD_INVALID_ARGUMENT = 5021,
    ER_X_BAD_UPDATE_DATA = 5050,
    ER_X_BAD_TYPE_OF_UPDATE = 5051,
    ER_X_BAD_COLUMN_TO_UPDATE = 5052,
    ER_X_BAD_MEMBER_TO_UPDATE = 5053,
    ER_X_BAD_STATEMENT_ID = 5110,
    ER_X_BAD_CURSOR_ID = 5111,
    ER_X_BAD_SCHEMA = 5112,
    ER_X_BAD_TABLE = 5113,
    ER_X_BAD_PROJECTION = 5114,
    ER_X_DOC_ID_MISSING = 5115,
    ER_X_DUPLICATE_ENTRY = 5116,
    ER_X_DOC_REQUIRED_FIELD_MISSING = 5117,
    ER_X_PROJ_BAD_KEY_NAME = 5120,
    ER_X_BAD_DOC_PATH = 5121,
    ER_X_CURSOR_EXISTS = 5122,
    ER_X_CURSOR_REACHED_EOF = 5123,
    ER_X_PREPARED_STATMENT_CAN_HAVE_ONE_CURSOR = 5131,
    ER_X_PREPARED_EXECUTE_ARGUMENT_NOT_SUPPORTED = 5133,
    ER_X_PREPARED_EXECUTE_ARGUMENT_CONSISTENCY = 5134,
    ER_X_EXPR_BAD_OPERATOR = 5150,
    ER_X_EXPR_BAD_NUM_ARGS = 5151,
    ER_X_EXPR_MISSING_ARG = 5152,
    ER_X_EXPR_BAD_TYPE_VALUE = 5153,
    ER_X_EXPR_BAD_VALUE = 5154,
    ER_X_INVALID_COLLECTION = 5156,
    ER_X_INVALID_ADMIN_COMMAND = 5157,
    ER_X_EXPECT_NOT_OPEN = 5158,
    ER_X_EXPECT_NO_ERROR_FAILED = 5159,
    ER_X_EXPECT_BAD_CONDITION = 5160,
    ER_X_EXPECT_BAD_CONDITION_VALUE = 5161,
    ER_X_INVALID_NAMESPACE = 5162,
    ER_X_BAD_NOTICE = 5163,
    ER_X_CANNOT_DISABLE_NOTICE = 5164,
    ER_X_BAD_CONFIGURATION = 5165,
    ER_X_MYSQLX_ACCOUNT_MISSING_PERMISSIONS = 5167,
    ER_X_EXPECT_FIELD_EXISTS_FAILED = 5168,
    ER_X_BAD_LOCKING = 5169,
    ER_X_FRAME_COMPRESSION_DISABLED = 5170,
    ER_X_DECOMPRESSION_FAILED = 5171,
    ER_X_BAD_COMPRESSED_FRAME = 5174,
    ER_X_CAPABILITY_COMPRESSION_INVALID_ALGORITHM = 5175,
    ER_X_CAPABILITY_COMPRESSION_INVALID_SERVER_STYLE = 5176,
    ER_X_CAPABILITY_COMPRESSION_INVALID_CLIENT_STYLE = 5177,
    ER_X_CAPABILITY_COMPRESSION_INVALID_OPTION = 5178,
    ER_X_CAPABILITY_COMPRESSION_MISSING_REQUIRED_FIELDS = 5179,
    ER_X_DOCUMENT_DOESNT_MATCH_EXPECTED_SCHEMA = 5180,
    ER_X_COLLECTION_OPTION_DOESNT_EXISTS = 5181,
    ER_X_INVALID_VALIDATION_SCHEMA = 5182,
}

/// `Error_code::MAX_MESSAGE_LENGTH`, with the zero behind it
const MAX_MESSAGE_LENGTH: usize = 1024;

/// `Error_code`; what has gone well is an `Ok`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ErrorCode {
    pub error: u32,
    pub message: Vec<u8>,
    pub sql_state: [u8; 5],
    /// `FATAL`: the connection ends with it.
    pub is_fatal: bool,
}

pub type Result<T = ()> = std::result::Result<T, ErrorCode>;

impl ErrorCode {
    /// `Error_code(e, m, "HY000", ERROR)`
    pub fn new(error: u32, message: impl Into<Vec<u8>>) -> ErrorCode {
        let mut message = message.into();
        message.truncate(MAX_MESSAGE_LENGTH - 1);
        ErrorCode {
            error,
            message,
            sql_state: *b"HY000",
            is_fatal: false,
        }
    }

    /// `Fatal`
    pub fn fatal(self) -> ErrorCode {
        ErrorCode { is_fatal: true, ..self }
    }

    /// `SQLError_access_denied`
    pub fn access_denied() -> ErrorCode {
        ErrorCode::new(ER_ACCESS_DENIED_ERROR, "Invalid user or password")
    }

    pub fn text(&self) -> String {
        text(&self.message)
    }
}

/// Bytes of a client as the text of a message
pub fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// `SQLError`: an error of the server, with its text and without its SQLSTATE.
macro_rules! sql_error {
    ($code:expr $(, $arg:expr)* $(,)?) => {
        $crate::xpl_error::ErrorCode::new($code, ::errors::error!($code $(, $arg)*))
    };
}
pub(crate) use sql_error;
