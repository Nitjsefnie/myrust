// Copyright (c) 2016, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, include/mysql/components/services/{validate_password,event_tracking_connection_service}.h

//! What the server asks of components and plugins that may be there or not. Who is installed enters a function here and takes it out again.

use crate::{Reported, Thd};
use std::sync::RwLock;

/// Functions by who has brought them, in the order in which they came
pub struct Services<T: Copy + 'static>(RwLock<Vec<(&'static str, T)>>);

impl<T: Copy> Services<T> {
    pub const fn new() -> Services<T> {
        Services(RwLock::new(Vec::new()))
    }

    pub fn register(&self, owner: &'static str, service: T) {
        self.0.write().unwrap_or_else(|e| e.into_inner()).push((owner, service));
    }

    pub fn unregister(&self, owner: &'static str) {
        self.0
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(o, _)| *o != owner);
    }

    /// Nobody is kept from leaving while one of them runs.
    pub fn all(&self) -> Vec<T> {
        self.0
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|s| s.1)
            .collect()
    }

    pub fn first(&self) -> Option<T> {
        self.0.read().unwrap_or_else(|e| e.into_inner()).first().map(|s| s.1)
    }
}

impl<T: Copy> Default for Services<T> {
    fn default() -> Self {
        Services::new()
    }
}

/// `validate_password`, `validate_password_changed_characters`. Passwords are in `utf8mb3`.
#[derive(Clone, Copy)]
pub struct PasswordValidation {
    pub validate: fn(&mut Thd, &[u8]) -> bool,
    /// From 0 to 100; `None`: the password cannot be weighed.
    pub get_strength: fn(&mut Thd, &[u8]) -> Option<u32>,
    /// How many characters had to be new, and how many are, if these are too few
    pub changed_characters: Option<fn(current: &[u8], new: &[u8]) -> Result<(), (u32, u32)>>,
}

pub static PASSWORD_VALIDATION: Services<PasswordValidation> = Services::new();

/// `EVENT_TRACKING_CONNECTION_CONNECT`, `…_CHANGE_USER`: a client has tried to log in; the number of its error, or 0.
pub static CONNECTION_EVENTS: Services<fn(&mut Thd, u32)> = Services::new();

/// Tells of a login, and how it ended.
pub fn notify_connection(thd: &mut Thd, status: u32) {
    for notify in CONNECTION_EVENTS.all() {
        notify(thd, status);
    }
}

/// `my_validate_password_policy`
pub fn validate_password_policy(thd: &mut Thd, password: &[u8]) -> Result<(), Reported> {
    match PASSWORD_VALIDATION.first() {
        Some(service) if !(service.validate)(thd, password) => Err(thd.my_error(errors::ER_NOT_VALID_PASSWORD, &[])),
        _ => Ok(()),
    }
}

/// `my_calculate_password_strength`
pub fn calculate_password_strength(thd: &mut Thd, password: &[u8]) -> u32 {
    let service = PASSWORD_VALIDATION.first();
    service
        .and_then(|service| (service.get_strength)(thd, password))
        .unwrap_or(0)
}
