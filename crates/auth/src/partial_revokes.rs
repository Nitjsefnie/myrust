// Copyright (c) 2018, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/auth/partial_revokes.cc.

//! `partial_revokes`: a global privilege with databases on which it does not count. A GRANT, a REVOKE and a role add such exceptions up.

use crate::sql_auth_cache::*;
use errors::{ER_DB_ACCESS_DENIED, ER_PARTIAL_REVOKE_AND_DB_GRANT_BOTH_EXISTS};
use session::auth_acls::*;
use session::security_ctx::{AclMap, AuthId, Restrictions, SecurityContext};
use session::{GLOBAL, Reported, Thd};
use std::collections::BTreeMap;

/// The statement, by the aggregator that it gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestrictionsOp<'a> {
    GlobalGrant,
    GlobalRevoke,
    GlobalRevokeAll,
    DbGrant(&'a [u8]),
    DbRevoke(&'a [u8]),
}

/// What becomes of the grantee's exceptions.
#[derive(Clone, Debug)]
pub struct Aggregation {
    pub restrictions: Restrictions,
    /// `find_if_require_next_level_operation`: what is left to be done in `mysql.db`.
    pub db_rights: Option<u64>,
}

/// `DB_restrictions::remove(privileges)`, and `remove(0)`: from every database; those without an exception go.
fn remove(restrictions: &mut Restrictions, privileges: u64) {
    restrictions.retain(|_, mask| {
        *mask &= !privileges;
        *mask != 0
    });
}

/// `aggregate_restrictions`
struct Sides<'a> {
    grantor: &'a Restrictions,
    grantee: &'a Restrictions,
    grantor_access: u64,
    grantee_access: u64,
    requested: u64,
}

impl Sides<'_> {
    /// `grantee_db_access` says what the grantee has on a database itself.
    fn aggregate(&self, grantee_db_access: impl Fn(&[u8]) -> u64) -> Restrictions {
        let mut result = Restrictions::new();
        if self.grantor.is_empty() {
            result = self.grantee.clone();
            remove(&mut result, self.requested);
            return result;
        }
        if self.grantee_access & self.requested == self.requested && self.grantee.is_empty() {
            return result;
        }
        let mut left = self.grantee.clone();
        for (db, grantor_mask) in self.grantor {
            let mut mask;
            if let Some(revokes) = left.get(db).copied() {
                mask = grantor_mask & self.requested & !self.grantee_access
                    | grantor_mask & self.grantee_access & revokes & self.grantor_access;
                *left.get_mut(db).expect("it was there") &= !(revokes & self.requested);
                remove(&mut left, 0);
            } else {
                mask = grantor_mask & self.requested & !grantee_db_access(db) & !self.grantee_access;
            }
            mask &= DB_ACLS;
            if mask != 0 {
                *result.entry(db.clone()).or_default() |= mask;
            }
        }
        remove(&mut left, self.grantor_access & self.requested);
        for (db, mask) in left {
            *result.entry(db).or_default() |= mask;
        }
        result
    }
}

/// `DB_restrictions_aggregator_set_role`, for a role whose own privileges are in the map already
pub(crate) fn aggregate_role(acl: &AclCaches, role: &AclUser, map: &mut AclMap) {
    let of_role = acl.restrictions.get(&role.id()).cloned().unwrap_or_default();
    if !GLOBAL.partial_revokes.get() || of_role.is_empty() && map.restrictions.is_empty() {
        return;
    }
    // A privilege on a database makes an exception of it void.
    let mut own = map.restrictions.clone();
    if !own.is_empty() {
        map.db_acls.retain(|db, privileges| {
            if let Some(mask) = own.get_mut(db) {
                let had = *mask;
                *mask &= !*privileges;
                *privileges &= !had;
            }
            *privileges != 0
        });
        remove(&mut own, 0);
    }
    let sides = Sides {
        grantor: &of_role,
        grantee: &own,
        grantor_access: role.access & DB_ACLS,
        grantee_access: map.global_acl & DB_ACLS,
        requested: role.access & DB_ACLS,
    };
    let result = sides.aggregate(|db| map.db_acls.get(db).copied().unwrap_or(0));
    map.restrictions = result;
}

/// `check_db_access_and_restrictions_collision`
fn check_collision(thd: &mut Thd, db_access: u64, restrictions: u64, db: &[u8]) -> Result<(), Reported> {
    if db_access & restrictions == 0 {
        return Ok(());
    }
    let first = acl_names(db_access).next().unwrap_or_default();
    Err(thd.my_error(ER_PARTIAL_REVOKE_AND_DB_GRANT_BOTH_EXISTS, &[first.into(), db.into()]))
}

/// `Restrictions_aggregator_factory::create`, `generate`. `None`: `partial_revokes` is off, or there is no such account.
pub fn aggregate_restrictions(
    thd: &mut Thd,
    acl: &AclCaches,
    grantee: &AuthId,
    op: RestrictionsOp,
    requested: u64,
) -> Result<Option<Aggregation>, Reported> {
    let Some(user) = acl.find_user(grantee).filter(|_| GLOBAL.partial_revokes.get()) else {
        return Ok(None);
    };
    let ctx = thd.security_ctx.clone();
    let of_grantee = acl.restrictions.get(&user.id()).cloned().unwrap_or_default();
    let of_grantor = ctx.restrictions.clone();
    let db_access = |db: &[u8]| {
        if ctx.priv_id() == user.id() && !ctx.active_roles.is_empty() {
            return db_acl(&ctx, db, false);
        }
        acl.acl_get(user.host.name(), user.host.name(), &user.user, db, false)
    };
    let requested_db = requested & DB_ACLS;
    let mut aggregation = Aggregation {
        restrictions: of_grantee.clone(),
        db_rights: None,
    };
    let denied = |thd: &mut Thd, db: &[u8]| {
        let args = [&ctx.priv_user[..], &ctx.priv_host[..], db].map(|a| a.into());
        Err(thd.my_error(ER_DB_ACCESS_DENIED, &args))
    };
    match op {
        RestrictionsOp::GlobalGrant => {
            for (db, mask) in &of_grantee {
                check_collision(thd, db_access(db), *mask, db)?;
            }
            let sides = Sides {
                grantor: &of_grantor,
                grantee: &of_grantee,
                grantor_access: ctx.master_access,
                grantee_access: user.access,
                requested,
            };
            aggregation.restrictions = sides.aggregate(db_access);
        }
        RestrictionsOp::GlobalRevoke | RestrictionsOp::GlobalRevokeAll => {
            let all = op == RestrictionsOp::GlobalRevokeAll;
            if of_grantor == of_grantee && (all || requested == user.access) {
                aggregation.restrictions = Restrictions::new();
                return Ok(Some(aggregation));
            }
            if of_grantee.is_empty() {
                let hit = |mask: &u64| match all {
                    true => requested & mask == *mask,
                    false => mask & requested == requested,
                };
                if of_grantor.values().any(hit) {
                    return denied(thd, of_grantor.keys().next().expect("there is one"));
                }
            } else {
                for (db, mask) in of_grantor.iter().filter(|(_, mask)| **mask & requested != 0) {
                    let revokes = of_grantee.get(db).copied().unwrap_or(0);
                    if mask & !revokes & requested != 0 {
                        return denied(thd, db);
                    }
                }
                for (db, mask) in &of_grantee {
                    check_collision(thd, db_access(db), *mask, db)?;
                }
            }
            if all {
                aggregation.restrictions.clear();
            } else if user.access & requested == requested {
                remove(&mut aggregation.restrictions, requested);
            }
        }
        RestrictionsOp::DbGrant(db) => {
            if of_grantee.is_empty() {
                aggregation.db_rights = Some(requested);
                return Ok(Some(aggregation));
            }
            let revokes = of_grantee.get(db).copied().unwrap_or(0);
            check_collision(thd, db_access(db), revokes, db)?;
            if let Some(mask) = aggregation.restrictions.get_mut(db) {
                *mask &= !requested;
            }
            remove(&mut aggregation.restrictions, 0);
            aggregation.db_rights = Some(requested & !revokes).filter(|rights| *rights != 0);
        }
        RestrictionsOp::DbRevoke(db) => {
            let has = db_access(db);
            check_collision(thd, has, of_grantee.get(db).copied().unwrap_or(0), db)?;
            if user.access == 0 && has == 0 {
                aggregation.db_rights = Some(requested);
                return Ok(Some(aggregation));
            }
            if has & requested == requested {
                aggregation.db_rights = Some(requested);
                return Ok(Some(aggregation));
            }
            let mask = user.access & requested & !has & requested_db;
            if mask != 0 {
                *aggregation.restrictions.entry(db.to_vec()).or_default() |= mask;
            }
            aggregation.db_rights = Some(requested ^ mask).filter(|rights| *rights != 0);
        }
    }
    Ok(Some(aggregation))
}

/// `Restrictions::has_more_db_restrictions`: the context has exceptions, with these privileges, that the other has not.
pub fn has_more_db_restrictions(this: &SecurityContext, other: &SecurityContext, access: u64) -> bool {
    let mine: &BTreeMap<Vec<u8>, u64> = &this.restrictions;
    other.restrictions.iter().any(|(db, mask)| {
        let mask = mask & access & DB_ACLS;
        mask != 0 && mine.get(db).is_none_or(|own| mask & own != mask)
    })
}
