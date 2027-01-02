// Copyright (c) 2016, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd/impl/types/spatial_reference_system_impl.cc, sql/dd/impl/tables/spatial_reference_systems.cc.

//! The rows of `mysql.st_spatial_reference_systems`. What a definition means is `gis`'s.

use crate::cache::{dictionary, report};
use crate::raw_table::{Exchange, OpenTables};
use crate::tables::rows;
use crate::types::Column;
use handler::ExternalLock;
use session::{Reported, Thd};

const TABLE: &str = "st_spatial_reference_systems";

/// `Spatial_reference_system`
#[derive(Clone, Debug, Default)]
pub struct SpatialReferenceSystem {
    pub id: u32,
    pub name: String,
    pub last_altered: u64,
    pub created: u64,
    /// The organization and the number that it gives the system.
    pub organization: Option<(String, u32)>,
    pub definition: String,
    pub description: Option<String>,
}

fn exchange(s: &mut SpatialReferenceSystem, x: &mut Exchange) {
    x.number("id", &mut s.id);
    x.number("catalog_id", &mut 1u64);
    x.text("name", &mut s.name);
    x.timestamp("last_altered", &mut s.last_altered);
    x.timestamp("created", &mut s.created);
    let mut no_organization = s.organization.is_none();
    let (mut name, mut code) = s.organization.take().unwrap_or_default();
    x.opt_text("organization", &mut name, &mut no_organization);
    x.opt_number("organization_coordsys_id", &mut code, &mut no_organization);
    s.organization = (!no_organization).then_some((name, code));
    x.text("definition", &mut s.definition);
    let mut no_description = s.description.is_none();
    let mut description = s.description.take().unwrap_or_default();
    x.opt_text("description", &mut description, &mut no_description);
    s.description = (!no_description).then_some(description);
    x.nothing("options");
}

fn with_tables<T>(
    thd: &mut Thd,
    lock: ExternalLock,
    f: impl FnOnce(&mut OpenTables) -> Result<T, Reported>,
) -> Result<Option<T>, Reported> {
    // A dictionary of files, which tests have, knows no reference systems.
    let Some(tables) = dictionary().tables() else {
        return Ok(None);
    };
    match tables.with_tables(lock, f) {
        Ok(value) => Ok(Some(value)),
        Err(error) => Err(report(thd, error)),
    }
}

impl SpatialReferenceSystem {
    /// `Srs_fetcher::acquire`
    pub fn acquire(thd: &mut Thd, id: u32) -> Result<Option<SpatialReferenceSystem>, Reported> {
        let found = with_tables(thd, ExternalLock::Read, |o| o.read(TABLE, "id", id.into(), exchange))?;
        Ok(found.and_then(|mut found| found.pop()))
    }

    /// The same for a thread that serves no client. `None` also if the table cannot be read.
    pub fn find(id: u32) -> Option<SpatialReferenceSystem> {
        let read = |o: &mut OpenTables| o.read(TABLE, "id", id.into(), exchange);
        dictionary().tables()?.with_tables(ExternalLock::Read, read).ok()?.pop()
    }

    /// `store`, or `update` of the one with this number. It is committed at once.
    pub fn store(mut self, thd: &mut Thd) -> Result<(), Reported> {
        let stored = with_tables(thd, ExternalLock::Write, |o| {
            o.delete(TABLE, "id", self.id.into())?;
            o.insert(TABLE, &mut |x| exchange(&mut self, x))
        });
        stored.map(|_| ())
    }

    pub fn drop(thd: &mut Thd, id: u32) -> Result<(), Reported> {
        with_tables(thd, ExternalLock::Write, |o| o.delete(TABLE, "id", id.into())).map(|_| ())
    }

    /// `srs_is_used`: a column has it.
    pub fn is_used(thd: &mut Thd, id: u32) -> Result<bool, Reported> {
        let columns = with_tables(thd, ExternalLock::Read, |o| o.scan("columns", rows::columns))?;
        let mut columns = columns.into_iter().flatten().map(|c: rows::Part<Column>| c.object);
        Ok(columns.any(|c| c.srs_id.0 == Some(id)))
    }
}
