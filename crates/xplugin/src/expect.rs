// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, plugin/x/src/expect/expect.cc, plugin/x/src/expect/expect_stack.cc, plugin/x/src/expect/expect_condition_field.cc,
// plugin/x/protocol/plugin/message_field_chain.cc.

//! Expectations: a client that sends several messages without waiting says with them that those after a failed one shall fail too, and asks
//! what the server knows.

use crate::messages::*;
use crate::protobuf::FieldInfo;
use crate::xpl_error::*;
use std::sync::LazyLock;

// `Expect.Open.Condition.Key`
const EXPECT_NO_ERROR: u32 = 1;
const EXPECT_FIELD_EXIST: u32 = 2;
const EXPECT_DOCID_GENERATED: u32 = 3;

/// `XProtocol_tags`: the way to each field of each message that a client can send, as `17.5.1`. A message inside itself is not entered
/// again.
static TAG_CHAINS: LazyLock<Vec<String>> = LazyLock::new(|| {
    let mut chains = Vec::new();
    for (id, fields) in CLIENT_MESSAGE_FIELDS {
        add_chains(id.to_string(), fields(), &mut Vec::new(), &mut chains);
    }
    chains
});

fn add_chains(
    chain: String,
    fields: &'static [FieldInfo],
    entered: &mut Vec<*const FieldInfo>,
    chains: &mut Vec<String>,
) {
    if fields.is_empty() || entered.contains(&fields.as_ptr()) {
        return chains.push(chain);
    }
    entered.push(fields.as_ptr());
    for field in fields {
        let chain = format!("{chain}.{}", field.number);
        match field.message {
            Some(message) => add_chains(chain, message(), entered, chains),
            None => chains.push(chain),
        }
    }
    entered.pop();
}

/// `is_chain_acceptable`: some way begins with these characters.
fn is_chain_acceptable(chain: &[u8]) -> bool {
    TAG_CHAINS.iter().any(|known| known.as_bytes().starts_with(chain))
}

/// `Expectation`
#[derive(Clone, Debug, Default)]
struct Expectation {
    error: Option<ErrorCode>,
    fail_on_error: bool,
    conditions: Vec<(u32, Vec<u8>)>,
}

impl Expectation {
    fn unset(&mut self, key: u32, value: &[u8]) {
        if key == EXPECT_NO_ERROR {
            self.fail_on_error = false;
            return;
        }
        self.conditions
            .retain(|(k, v)| *k != key || !(value.is_empty() || v == value));
    }

    fn set(&mut self, key: u32, value: &[u8]) -> Result {
        match (key, value) {
            (EXPECT_NO_ERROR, b"" | b"1") => self.fail_on_error = true,
            (EXPECT_NO_ERROR, b"0") => self.fail_on_error = false,
            (EXPECT_NO_ERROR, _) => {
                let text = [b"Invalid value '", value, b"' for expectation no_error"].concat();
                return Err(ErrorCode::new(ER_X_EXPECT_BAD_CONDITION_VALUE, text));
            }
            (EXPECT_FIELD_EXIST, _) => self.conditions.push((key, value.to_vec())),
            (EXPECT_DOCID_GENERATED, _) => self.conditions.push((key, Vec::new())),
            _ => {
                let text = format!("Unknown condition key: {key}");
                return Err(ErrorCode::new(ER_X_EXPECT_BAD_CONDITION, text));
            }
        }
        Ok(())
    }

    fn check_conditions(&mut self) -> Result {
        let wrong = |(key, value): &&(u32, Vec<u8>)| *key == EXPECT_FIELD_EXIST && !is_chain_acceptable(value);
        let Some((_, value)) = self.conditions.iter().find(wrong) else {
            return Ok(());
        };
        let text = [b"Expectation failed: field_exists = '", &value[..], b"'"].concat();
        let error = ErrorCode::new(ER_X_EXPECT_FIELD_EXISTS_FAILED, text);
        self.error = Some(error.clone());
        Err(error)
    }
}

/// `Expectation_stack`
#[derive(Debug, Default)]
pub struct ExpectationStack(Vec<Expectation>);

impl ExpectationStack {
    pub fn open(&mut self, open: &ExpectOpen) -> Result {
        let mut expect = Expectation::default();
        if let Some(last) = self.0.last() {
            if let Some(error) = last.error.clone() {
                expect.error = Some(error.clone());
                self.0.push(expect);
                return Err(error);
            }
            if open.op.unwrap_or_default() == CtxOperation::ExpectCtxCopyPrev {
                expect = last.clone();
            }
        }
        for cond in &open.cond {
            let value = cond.condition_value.as_deref().unwrap_or_default();
            match cond.op.unwrap_or_default() {
                ConditionOperation::ExpectOpSet => expect.set(cond.condition_key, value)?,
                ConditionOperation::ExpectOpUnset => expect.unset(cond.condition_key, value),
            }
        }
        let checked = expect.check_conditions();
        self.0.push(expect);
        checked
    }

    pub fn close(&mut self) -> Result {
        match self.0.pop() {
            None => Err(ErrorCode::new(ER_X_EXPECT_NOT_OPEN, "Expect block currently not open")),
            Some(last) => last.error.map_or(Ok(()), Err),
        }
    }

    /// `pre_client_stmt`
    pub fn before_message(&self, message_type: u8) -> Result {
        match self.0.last().and_then(|last| last.error.as_ref()) {
            Some(error) if !matches!(message_type, ClientMessages::EXPECT_OPEN | ClientMessages::EXPECT_CLOSE) => {
                Err(error.clone())
            }
            _ => Ok(()),
        }
    }

    /// `post_client_stmt_failed`
    pub fn after_failure(&mut self) {
        if let Some(last) = self.0.last_mut()
            && last.fail_on_error
            && last.error.is_none()
        {
            let error = ErrorCode::new(ER_X_EXPECT_NO_ERROR_FAILED, "Expectation failed: no_error");
            last.error = Some(error);
        }
    }
}

#[test]
fn fields_that_the_server_knows() {
    for (chain, is_known) in [
        ("1", true),
        ("12.1", true),
        ("12.9", false),
        // Find.criteria.type, and an expression in an expression
        ("17.5.1", true),
        ("17.5.5.2", true),
        ("17.5.5.2.1", false),
        ("99", false),
        ("17.", true),
    ] {
        assert_eq!(is_chain_acceptable(chain.as_bytes()), is_known, "{chain}");
    }
}
