// Copyright (c) 2018, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/auth/acl_table_user.cc (Acl_user_attributes, replace_user_metadata), sql/auth/partial_revokes.cc (the JSON of
// DB_restrictions).

//! `mysql.user.User_attributes`: what an account has that got no column of its own, as one JSON document.

use super::sql_user_table::column;
use errors::ER_INVALID_USER_ATTRIBUTE_JSON;
use handler::{FieldKind, Table};
use json::{JsonArray, JsonDom, JsonObject, JsonRef};
use parser::UserAttribute;
use session::auth_acls::{GLOBAL_ACLS_VECTOR, acl_names};
use session::security_ctx::Restrictions;
use session::{Reported, Thd};

const ADDITIONAL_PASSWORD: &[u8] = b"additional_password";
const RESTRICTIONS: &[u8] = b"Restrictions";
const PASSWORD_LOCKING: &[u8] = b"Password_locking";
const FAILED_LOGIN_ATTEMPTS: &[u8] = b"failed_login_attempts";
const PASSWORD_LOCK_TIME_DAYS: &[u8] = b"password_lock_time_days";
const METADATA: &[u8] = b"metadata";
const COMMENT: &[u8] = b"comment";
const MULTI_FACTOR_AUTHENTICATION: &[u8] = b"multi_factor_authentication";
const DATABASE: &[u8] = b"Database";
const PRIVILEGES: &[u8] = b"Privileges";

/// The document is not what the server writes.
pub struct Malformed;

/// `Acl_user_attributes`
#[derive(Default)]
pub struct UserAttributes(JsonObject);

/// What of it is changed.
#[derive(Default)]
pub struct AttributeChange<'a> {
    /// `Some("")` takes the second password away.
    pub second_password: Option<&'a [u8]>,
    pub restrictions: Option<&'a Restrictions>,
    pub failed_login_attempts: Option<u32>,
    pub password_lock_time: Option<i32>,
}

/// Changes the document of the row.
pub fn change_attributes(thd: &mut Thd, row: &mut Table, change: &AttributeChange) -> Result<(), Reported> {
    let mut attributes = UserAttributes::read(thd, row)?;
    attributes
        .update(change)
        .map_err(|Malformed| thd.my_error(ER_INVALID_USER_ATTRIBUTE_JSON, &[]))?;
    attributes.write(thd, row)
}

fn text(s: &str) -> JsonDom {
    JsonDom::String(s.as_bytes().into())
}

impl UserAttributes {
    /// The document of the row; that of NULL is empty.
    pub fn read(thd: &mut Thd, row: &Table) -> Result<UserAttributes, Reported> {
        let field = &row.share.fields[column(row, "User_attributes")];
        if field.is_null(&row.record[0]) {
            return Ok(UserAttributes::default());
        }
        let wrong = |thd: &mut Thd| thd.my_error(ER_INVALID_USER_ATTRIBUTE_JSON, &[]);
        if !matches!(field.kind, FieldKind::Json) {
            return Err(wrong(thd));
        }
        match JsonDom::from_binary(field.val_json(thd, &row.record[0])?) {
            Some(JsonDom::Object(document)) => Ok(UserAttributes(document)),
            _ => Err(wrong(thd)),
        }
    }

    pub fn write(self, thd: &mut Thd, row: &mut Table) -> Result<(), Reported> {
        let share = row.share.clone();
        let (field, record) = (&share.fields[column(row, "User_attributes")], &mut row.record[0]);
        if self.0.is_empty() {
            field.set_null(thd, record);
            return Ok(());
        }
        field.set_notnull(record);
        let _ = field.store_json(thd, record, JsonRef::Dom(&JsonDom::Object(self.0)));
        thd.check_error()
    }

    pub fn second_password(&self) -> Result<&[u8], Malformed> {
        match self.0.get(ADDITIONAL_PASSWORD) {
            None => Ok(b""),
            Some(JsonDom::String(password)) => Ok(password),
            Some(_) => Err(Malformed),
        }
    }

    pub fn restrictions(&self) -> Result<Restrictions, Malformed> {
        let mut restrictions = Restrictions::new();
        let all = match self.0.get(RESTRICTIONS) {
            None => return Ok(restrictions),
            Some(JsonDom::Array(all)) => all,
            Some(_) => return Err(Malformed),
        };
        for one in all.iter() {
            let JsonDom::Object(one) = one else {
                return Err(Malformed);
            };
            let (Some(JsonDom::String(db)), Some(JsonDom::Array(names))) = (one.get(DATABASE), one.get(PRIVILEGES))
            else {
                return Err(Malformed);
            };
            let mut mask = 0;
            for name in names.iter() {
                let is = |known: &&str| matches!(name, JsonDom::String(name) if **name == *known.as_bytes());
                mask |= 1
                    << GLOBAL_ACLS_VECTOR
                        .iter()
                        .position(|known| is(&known))
                        .ok_or(Malformed)?;
            }
            *restrictions.entry(db.to_vec()).or_default() |= mask;
        }
        Ok(restrictions)
    }

    /// The days of the lock (-1: for ever), and after how many failed logins it comes.
    pub fn password_lock(&self) -> Result<(i32, u32), Malformed> {
        let lock = match self.0.get(PASSWORD_LOCKING) {
            None => return Ok((0, 0)),
            Some(JsonDom::Object(lock)) => lock,
            Some(_) => return Err(Malformed),
        };
        let number = |key| match lock.get(key) {
            None => Ok(0),
            Some(JsonDom::Int(n)) => Ok(*n),
            Some(_) => Err(Malformed),
        };
        let days = i32::try_from(number(PASSWORD_LOCK_TIME_DAYS)?).map_err(|_| Malformed)?;
        let attempts = u32::try_from(number(FAILED_LOGIN_ATTEMPTS)?).map_err(|_| Malformed)?;
        if days < -1 {
            Err(Malformed)
        } else {
            Ok((days, attempts))
        }
    }

    /// What COMMENT and ATTRIBUTE have set, as text.
    pub fn metadata(&self) -> Vec<u8> {
        let mut out = Vec::new();
        if let Some(metadata) = self.0.get(METADATA) {
            // It was read from a row, so it is not too deep.
            let _ = JsonRef::Dom(metadata).to_string(&mut out, true, usize::MAX);
        }
        out
    }

    /// `update_user_attributes`. Keys that the server does not know do not survive it.
    pub fn update(&mut self, change: &AttributeChange) -> Result<(), Malformed> {
        let (days, attempts) = self.password_lock()?;
        let mut new = JsonObject::default();
        for key in [ADDITIONAL_PASSWORD, RESTRICTIONS, METADATA, MULTI_FACTOR_AUTHENTICATION] {
            if let Some(value) = self.0.remove(key) {
                new.add(key, value);
            }
        }
        if let Some(password) = change.second_password {
            new.remove(ADDITIONAL_PASSWORD);
            if !password.is_empty() {
                new.add(ADDITIONAL_PASSWORD, JsonDom::String(password.into()));
            }
        }
        if let Some(restrictions) = change.restrictions {
            new.remove(RESTRICTIONS);
            let one = |(db, mask): (&Vec<u8>, &u64)| {
                let mut one = JsonObject::default();
                one.add(DATABASE, JsonDom::String(db[..].into()));
                let names: JsonArray = acl_names(*mask).map(text).collect();
                one.add(PRIVILEGES, JsonDom::Array(names));
                JsonDom::Object(one)
            };
            if !restrictions.is_empty() {
                new.add(RESTRICTIONS, JsonDom::Array(restrictions.iter().map(one).collect()));
            }
        }
        let days = change.password_lock_time.unwrap_or(days);
        let attempts = change.failed_login_attempts.unwrap_or(attempts);
        if (days, attempts) != (0, 0) {
            let mut lock = JsonObject::default();
            lock.add(PASSWORD_LOCK_TIME_DAYS, JsonDom::Int(days.into()));
            lock.add(FAILED_LOGIN_ATTEMPTS, JsonDom::Int(attempts.into()));
            new.add(PASSWORD_LOCKING, JsonDom::Object(lock));
        }
        self.0 = new;
        Ok(())
    }

    /// `replace_user_metadata`: COMMENT is a text in it, ATTRIBUTE is merged with what is there.
    pub fn replace_metadata(&mut self, thd: &mut Thd, attribute: &UserAttribute) -> Result<(), Reported> {
        let mut metadata = match self.0.remove(METADATA) {
            Some(JsonDom::Object(metadata)) => metadata,
            _ => JsonObject::default(),
        };
        match attribute {
            UserAttribute::None => {}
            UserAttribute::Comment(comment) => metadata.add(COMMENT, JsonDom::String(comment[..].into())),
            UserAttribute::Attribute(patch) => {
                let Ok(JsonDom::Object(patch)) = json::parse(patch) else {
                    return Err(thd.my_error(ER_INVALID_USER_ATTRIBUTE_JSON, &[]));
                };
                metadata.merge_patch(patch);
            }
        }
        self.0.add(METADATA, JsonDom::Object(metadata));
        Ok(())
    }
}
