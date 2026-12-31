// Copyright (c) 2016, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd_sql_view.cc.

//! What a change of a table or view does to the views that read it: their columns are found again, or they are marked as invalid.

use crate::lock::{check_schema_readonly, table_lock};
use crate::mdl::{MdlContext, MdlDuration, MdlRequest, MdlType, Namespace};
use crate::sql_base::tdc_remove_table;
use crate::sql_view::{ViewText, fill_dd_view_definition, is_updatable_view, resolve_view};
use crate::table::TableName;
use crate::thread_tables::close_thread_tables;
use dd::cache::Object;
use dd::{DictionaryClient, Kind, ObjectId, View};
use errors::{ER_LOCK_DEADLOCK, ER_LOCK_WAIT_TIMEOUT, ER_NO_SUCH_USER, ER_STACK_OVERRUN_NEED_MORE};
use item::{Items, OpenTables};
use parser::ViewAlgorithm;
use query::{Lex, Resolver};
use session::{InternalErrorHandler, Reported, SqlCondition, Sqlcom, Thd};
use std::sync::Arc;

/// What the statement does to the table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    /// It is new or other than before: the views may find their columns now.
    Update,
    /// It goes away.
    Drop,
}

/// `View_metadata_updater_error_handler`: an error in a view says that it is invalid, and is not told.
struct ViewErrors;

impl InternalErrorHandler for ViewErrors {
    fn handle_condition(&mut self, condition: &mut SqlCondition) -> bool {
        !matches!(
            condition.mysql_errno,
            ER_LOCK_WAIT_TIMEOUT | ER_LOCK_DEADLOCK | ER_STACK_OVERRUN_NEED_MORE | ER_NO_SUCH_USER
        ) || condition.mysql_errno == ER_NO_SUCH_USER
    }
    fn as_any(self: Box<Self>) -> Box<dyn std::any::Any> {
        self
    }
}

/// `prepare_view_tables_list`: the views that read the table, and those that read these, each once. `skip_db`: not those of this schema.
fn referencing_views(thd: &mut Thd, table: &TableName, skip_db: Option<&str>) -> Result<Vec<Arc<View>>, Reported> {
    let mut ids = DictionaryClient::fetch_referencing_views_object_id(thd, &table.db, &table.table_name);
    let mut seen: Vec<ObjectId> = Vec::new();
    let mut views = Vec::new();
    let mut next = 0;
    while let Some(&id) = ids.get(next) {
        next += 1;
        if seen.contains(&id) {
            continue;
        }
        let Some(Object::View(view)) = DictionaryClient::acquire_by_id(thd, Kind::AbstractTable, id)? else {
            continue;
        };
        if skip_db.is_some_and(|db| crate::table::same_name(db, &view.schema_ref)) {
            continue;
        }
        seen.push(id);
        ids.extend(DictionaryClient::fetch_referencing_views_object_id(
            thd,
            &view.schema_ref,
            &view.name,
        ));
        views.push(view);
    }
    Ok(views)
}

fn lock_views(thd: &mut Thd, views: &[Arc<View>]) -> Result<(), Reported> {
    let (ix, statement) = (MdlType::IntentionExclusive, MdlDuration::Statement);
    let requests = views.iter().flat_map(|v| {
        [
            MdlRequest::new(Namespace::Schema, &v.schema_ref, "", ix, statement),
            table_lock(&v.schema_ref, &v.name, MdlType::Exclusive, statement),
        ]
    });
    MdlContext::acquire_locks(thd, requests.collect())?;
    views.iter().try_for_each(|v| check_schema_readonly(thd, &v.schema_ref))
}

/// `update_view_status`: `view_valid`
fn mark_invalid(thd: &mut Thd, view: &View) {
    let mut view = view.clone();
    view.options.set_bool("view_valid", false);
    DictionaryClient::update(thd, Arc::new(view));
}

/// `mark_referencing_views_invalid`, for a table that is dropped; `skip_db` when its whole schema goes.
pub fn mark_referencing_views_invalid(thd: &mut Thd, table: &TableName, skip_db: Option<&str>) -> Result<(), Reported> {
    let views = referencing_views(thd, table, skip_db)?;
    if views.is_empty() {
        return Ok(());
    }
    lock_views(thd, &views)?;
    // They may have changed before the locks were there.
    for view in referencing_views(thd, table, skip_db)? {
        mark_invalid(thd, &view);
        tdc_remove_table(&view.schema_ref, &view.name);
    }
    Ok(())
}

/// `update_referencing_views_metadata`: `new_name` is the one that a table has after its renaming. The caller commits.
pub fn update_referencing_views_metadata(
    thd: &mut Thd,
    table: &TableName,
    new_name: Option<&TableName>,
    change: Change,
) -> Result<(), Reported> {
    for table in std::iter::once(table).chain(new_name) {
        if change == Change::Drop {
            mark_referencing_views_invalid(thd, table, None)?;
            continue;
        }
        let views = referencing_views(thd, table, None)?;
        if !views.is_empty() {
            open_views_and_update_metadata(thd, &views)?;
        }
    }
    Ok(())
}

fn open_views_and_update_metadata(thd: &mut Thd, views: &[Arc<View>]) -> Result<(), Reported> {
    lock_views(thd, views)?;
    for view in views {
        // As the ones before it have left it.
        let current = DictionaryClient::acquire_view(thd, &view.schema_ref, &view.name)?;
        let Some(view) = current else {
            continue;
        };
        let mut new = View::clone(&view);
        let (mut items, mut tables) = (Items::default(), OpenTables::default());
        let mut lex = Lex {
            sql_command: Sqlcom::ShowFields,
            ..Lex::default()
        };
        let mode = std::mem::replace(&mut thd.variables.sql_mode, 0);
        thd.push_internal_handler(Box::new(ViewErrors));
        let mut r = Resolver {
            thd,
            items: &mut items,
            tables: &mut tables,
            lex: &mut lex,
        };
        let resolved = resolve_view(&mut r, &view);
        r.thd.pop_internal_handler();
        let done = match resolved {
            Ok(()) => {
                let name = TableName {
                    db: view.schema_ref.clone(),
                    table_name: view.name.clone(),
                };
                let unit = r.lex.unit.expect("the view was resolved");
                let algorithm = match view.algorithm {
                    dd::EnumViewAlgorithm::TemporaryTable => ViewAlgorithm::Temptable,
                    _ => ViewAlgorithm::Undefined,
                };
                let text = ViewText::print(&mut r, unit, algorithm);
                new.is_updatable = is_updatable_view(&r, &name, view.algorithm);
                new.last_altered = dd::utils::my_time_t_to_ull_datetime(r.thd.start_time / 1_000_000);
                // `definition_utf8` is not made again.
                let shown = std::mem::take(&mut new.definition_utf8);
                fill_dd_view_definition(&mut r, &mut new, text).map(|()| new.definition_utf8 = shown)
            }
            Err(reported) if r.thd.da().is_error() => Err(reported),
            Err(_) => {
                new.options.set_bool("view_valid", false);
                Ok(())
            }
        };
        close_thread_tables(thd, &mut tables);
        thd.variables.sql_mode = mode;
        done?;
        DictionaryClient::update(thd, Arc::new(new));
        tdc_remove_table(&view.schema_ref, &view.name);
    }
    Ok(())
}
