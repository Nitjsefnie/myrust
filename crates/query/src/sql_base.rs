// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_base.cc (finding columns), sql/table.cc (Field_iterator_…, Natural_join_column).

//! Names: which column of which table an identifier means, what `*` stands for, what NATURAL and USING join.

use crate::Resolver;
use crate::sql_lex::*;
use errors::*;
use handler::{FIELD_IS_INVISIBLE, Table};
use item::*;
use session::Reported;
use session::auth_acls::{SELECT_ACL, VIEW_ANY_ACL};
use std::sync::Arc;
use strings::{my_charset_utf8mb3_bin, my_charset_utf8mb3_general_ci};

/// `REPORT_…`: which failures of a search are errors.
pub const REPORT_NO_ERRORS: u8 = 0;
pub const REPORT_NON_UNIQUE: u8 = 1;
pub const REPORT_BAD_FIELD: u8 = 2;
pub const REPORT_UNKNOWN_TABLE: u8 = 4;
pub const REPORT_ALL_ERRORS: u8 = 7;

/// `enum_mark_columns`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MarkColumns {
    #[default]
    None,
    Read,
    Write,
    Temp,
}

/// `Find_field_result`, with what was found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Found {
    Nothing,
    BaseField(TableId, u16),
    ViewField(ItemId),
}

/// `enum_resolution_type`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resolution {
    NotResolved,
    ResolvedBehindAlias,
    ResolvedWithNoAlias,
    ResolvedAgainstAlias,
    ResolvedIgnoringAlias,
}

/// A column as the iterators give it: `Field_iterator_table`, `Field_iterator_view`, `Field_iterator_natural_join`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColumnPos {
    Table(TableId, u16),
    View(TableId, u32),
    NaturalJoin(NjColumnId),
}

/// Compares names of columns: `my_strcasecmp(system_charset_info, …) == 0`.
pub fn same_name(a: &[u8], b: &[u8]) -> bool {
    my_charset_utf8mb3_general_ci.strcasecmp(a, b) == 0
}

/// Compares names of tables and aliases, whose case counts (`lower_case_table_names` is 0): `table_alias_charset`.
pub fn same_table_name(a: &[u8], b: &[u8]) -> bool {
    my_charset_utf8mb3_bin.strcasecmp(a, b) == 0
}

/// `is_infoschema_db`
pub fn is_infoschema_db(name: &[u8]) -> bool {
    same_name(name, b"information_schema")
}

/// `Item_ident::full_name`
pub fn full_name(ident: &ItemIdent) -> Vec<u8> {
    let mut name = Vec::new();
    if let Some(table) = ident.table_name.as_deref().filter(|t| !t.is_empty()) {
        if let Some(db) = ident.db_name.as_deref().filter(|d| !d.is_empty()) {
            name.extend_from_slice(db);
            name.push(b'.');
        }
        name.extend_from_slice(table);
        name.push(b'.');
    }
    name.extend_from_slice(&ident.field_name);
    name
}

/// `Item::full_name`: that of a name, or what the item is called.
pub fn item_full_name(items: &Items, id: ItemId) -> Vec<u8> {
    match &items[id].kind {
        ItemKind::Field(f) => full_name(&f.ident),
        ItemKind::Ref(r) => full_name(&r.ident),
        _ => match &items[id].base.item_name.name {
            Some(name) => name.to_vec(),
            None => b"???".to_vec(),
        },
    }
}

/// The names in a column reference: `Item_ident`, if the item is one.
pub fn item_ident(items: &Items, id: ItemId) -> Option<&ItemIdent> {
    match &items[id].kind {
        ItemKind::Field(f) => Some(&f.ident),
        ItemKind::Ref(r) => Some(&r.ident),
        _ => None,
    }
}

/// `field_for_view_update`: the column that is written where the item is assigned to; `None` if it is an expression.
pub fn field_for_view_update(items: &Items, item: ItemId) -> Option<(TableId, u16)> {
    match &items[items.real_item(item)].kind {
        ItemKind::Field(f) => f.table.map(|table| (table, f.field_index)),
        _ => None,
    }
}

impl Resolver<'_> {
    pub(crate) fn table(&self, id: TableId) -> &Table {
        &self.tables[id]
    }

    pub(crate) fn has_table(&self, id: TableId) -> bool {
        self.tables.tables.get(id.0 as usize).is_some_and(Option::is_some)
    }

    /// `TABLE::mark_column_used`
    pub fn mark_column_used(&mut self, table: TableId, field_index: u16, mark: MarkColumns) {
        let t = &mut self.tables[table];
        let field = &t.share.fields[field_index as usize];
        let generated = field.gcol_info.is_some();
        let is_virtual = field.is_virtual_gcol();
        match mark {
            MarkColumns::None => return,
            MarkColumns::Read => {
                t.read_set.set(field_index as u32);
                t.read_set_internal.set(field_index as u32);
                let r = &mut self.lex[table];
                r.covering_keys &= field.part_of_key | field.part_of_prefixkey;
                r.merge_keys |= field.part_of_key;
            }
            MarkColumns::Write => t.write_set.set(field_index as u32),
            MarkColumns::Temp => t.read_set.set(field_index as u32),
        }
        if is_virtual || (generated && mark == MarkColumns::Write) {
            self.mark_gcol_in_maps(table, field_index);
        }
    }

    /// `TABLE::mark_gcol_in_maps`: a generated column needs what it is computed from.
    fn mark_gcol_in_maps(&mut self, table: TableId, field_index: u16) {
        let t = &mut self.tables[table];
        t.write_set.set(field_index as u32);
        let share = t.share.clone();
        let Some(generator) = &share.fields[field_index as usize].gcol_info else {
            return;
        };
        for i in generator.base_columns.iter() {
            t.read_set.set(i);
            if share.fields[i as usize].is_virtual_gcol() {
                t.write_set.set(i);
            }
        }
    }

    /// `Item::mark_field_in_map` over a whole expression, subqueries included.
    pub fn mark_fields_of(&mut self, item: ItemId, mark: MarkColumns) {
        let mut found = Vec::new();
        self.walk_all(item, &mut |items, id| {
            if let ItemKind::Field(f) = &items[id].kind
                && let Some(table) = f.table
            {
                found.push((table, f.field_index));
            }
            false
        });
        for (table, field_index) in found {
            if self.has_table(table) {
                self.mark_column_used(table, field_index, mark);
            }
        }
    }

    // The columns of a table, view or join, in order.

    /// `Table_ref::is_leaf_for_name_resolution`
    pub fn is_leaf_for_name_resolution(&self, id: TableId) -> bool {
        let t = &self.lex[id];
        t.is_view_or_derived() || t.is_natural_join || t.is_join_columns_complete || t.nested_join.is_none()
    }

    /// `Table_ref::first_leaf_for_name_resolution`
    pub fn first_leaf_for_name_resolution(&self, mut id: TableId) -> TableId {
        while !self.is_leaf_for_name_resolution(id) {
            id = *self.lex[id].nested_join.as_ref().unwrap().tables.last().unwrap();
        }
        id
    }

    /// `Table_ref::last_leaf_for_name_resolution`
    pub fn last_leaf_for_name_resolution(&self, mut id: TableId) -> TableId {
        while !self.is_leaf_for_name_resolution(id) {
            id = self.lex[id].nested_join.as_ref().unwrap().tables[0];
        }
        id
    }

    /// `Field_iterator_table_ref`: the columns of `id`, with the leaf each comes from.
    pub fn columns_of(&self, id: TableId) -> Vec<(TableId, ColumnPos)> {
        let last = self.last_leaf_for_name_resolution(id);
        let mut leaf = self.first_leaf_for_name_resolution(id);
        let mut columns = Vec::new();
        loop {
            let t = &self.lex[leaf];
            if t.is_join_columns_complete {
                let joined = t.join_columns.iter().flatten();
                columns.extend(joined.map(|&c| (leaf, ColumnPos::NaturalJoin(c))));
            } else if let Some(translation) = &t.field_translation {
                columns.extend((0..translation.len() as u32).map(|i| (leaf, ColumnPos::View(leaf, i))));
            } else {
                let count = self.table(leaf).share.fields.len() as u16;
                columns.extend((0..count).map(|i| (leaf, ColumnPos::Table(leaf, i))));
            }
            if leaf == last {
                return columns;
            }
            leaf = t.next_name_resolution_table.expect("the leaves of a join are linked");
        }
    }

    /// `Field_iterator::name`
    pub fn column_name(&self, column: ColumnPos) -> Arc<[u8]> {
        match column {
            ColumnPos::Table(table, i) => self.table(table).share.fields[i as usize].field_name.as_bytes().into(),
            ColumnPos::View(view, i) => self.lex[view].field_translation.as_ref().unwrap()[i as usize]
                .name
                .clone(),
            ColumnPos::NaturalJoin(c) => self.lex[c].name.clone(),
        }
    }

    /// `Field_iterator::field`: that of a table; a view has none.
    pub fn column_field(&self, column: ColumnPos) -> Option<(TableId, u16)> {
        match column {
            ColumnPos::Table(table, i) => Some((table, i)),
            ColumnPos::View(..) => None,
            ColumnPos::NaturalJoin(c) => self.lex[c].table_field.map(|(_, i)| (self.lex[c].table_ref, i)),
        }
    }

    /// `Field_iterator::create_item`
    pub fn create_column_item(&mut self, column: ColumnPos) -> ItemId {
        match column {
            ColumnPos::Table(table, i) => {
                let block = self.lex[table].query_block.expect("a table is in a query block");
                let context = self.lex[block].context.unwrap();
                let item = self.new_field_item(context, table, i);
                if self.is_null_on_empty_table(item) {
                    self.items[item].base.nullable = true;
                    self.lex[table].nullable = true;
                }
                item
            }
            ColumnPos::View(view, i) => self.create_view_field(view, i),
            ColumnPos::NaturalJoin(c) => match self.lex[c].table_field {
                Some((item, _)) => item,
                None => self.create_view_field(self.lex[c].table_ref, self.lex[c].view_field.unwrap()),
            },
        }
    }

    /// `new Item_field(thd, context, field)`
    pub fn new_field_item(&mut self, context: ContextId, table: TableId, field_index: u16) -> ItemId {
        let t = &self.lex[table];
        let ident = ItemIdent {
            context: context.0,
            db_name: Some(t.db.clone()),
            table_name: Some(t.alias.clone()),
            field_name: self.table(table).share.fields[field_index as usize]
                .field_name
                .as_bytes()
                .into(),
            orig_field_name: Some(
                self.table(table).share.fields[field_index as usize]
                    .field_name
                    .as_bytes()
                    .into(),
            ),
            orig_table_name: Some(t.table_name.clone()),
            orig_db_name: Some(t.db.clone()),
            alias_name_used: self.lex.need_correct_ident() && t.alias != t.table_name,
            ..Default::default()
        };
        let name = ident.field_name.clone();
        let item = self.items.add(Item::field(ident));
        self.items[item].base.item_name.set(&name);
        self.items[item].base.item_name.is_autogenerated = false;
        self.set_field(item, table, field_index);
        // A column of a materialized view keeps the names of the table that it was made from.
        let field = &self.tables[table].share.fields[field_index as usize];
        let (db, name) = (field.db_name.as_bytes().into(), field.table_name.as_bytes().into());
        if let ItemKind::Field(f) = &mut self.items[item].kind
            && self.lex[table].uses_materialization()
            && !field.table_name.is_empty()
        {
            (f.ident.orig_db_name, f.ident.orig_table_name) = (Some(db), Some(name));
        }
        item
    }

    /// `Item_field::set_field`
    pub fn set_field(&mut self, item: ItemId, table: TableId, field_index: u16) {
        let map = self.lex[table].map;
        let nullable = self.lex[table].nullable;
        self.items.set_field(item, table, &self.tables[table], field_index);
        if let ItemKind::Field(f) = &self.items[item].kind
            && !f.can_use_prefix_key
        {
            let field = &self.tables[table].share.fields[field_index as usize];
            self.lex[table].covering_keys &= !field.part_of_prefixkey;
        }
        let t = &self.lex[table];
        if let ItemKind::Field(f) = &mut self.items[item].kind {
            let field = &self.tables[table].share.fields[field_index as usize];
            f.ident.table_name = Some(t.alias.clone());
            f.ident.db_name = Some(t.db.clone());
            let origin = |own: &Arc<[u8]>, column: &Arc<str>| {
                Some(if t.is_derived() {
                    column.clone().into()
                } else {
                    own.clone()
                })
            };
            f.ident.orig_db_name = origin(&t.db, &field.db_name);
            f.ident.orig_table_name = origin(&t.table_name, &field.table_name);
            f.ident.orig_field_name = Some(field.field_name.as_bytes().into());
            f.ident.alias_name_used = self.lex.need_correct_ident() && t.is_alias;
        }
        // A column of a view that can be merged has the name that it has there, unless the statement gives it another.
        let is_merged = t.is_view
            && t.view
                .as_ref()
                .is_some_and(|v| v.algorithm != crate::ViewAlgorithm::Temptable)
            && t.derived.is_some_and(|d| self.lex.is_mergeable(d));
        if is_merged {
            let field_name = self.tables[table].share.fields[field_index as usize]
                .field_name
                .as_bytes();
            let name = self.items[item].base.item_name.as_bytes();
            // One that it gives differs from the name of the column as it stands there, if only in its letters' case.
            let is_typed = item_ident(self.items, item).is_some_and(|ident| *ident.field_name == *name);
            if is_typed && crate::same_name(name, field_name) {
                self.items[item].base.item_name.name = Some(field_name.into());
            }
        }
        let base = &mut self.items[item].base;
        base.used_tables = map;
        base.not_null_tables = map;
        base.nullable |= nullable;
        base.fixed = true;
    }

    /// `create_view_field`
    fn create_view_field(&mut self, view: TableId, i: u32) -> ItemId {
        let translator = &self.lex[view].field_translation.as_ref().expect("the view is merged")[i as usize];
        let (slot, name) = (translator.slot, translator.name.clone());
        let block = self.lex.current_query_block.unwrap();
        let context = self.lex[block].context.unwrap();
        let v = &self.lex[view];
        let field = self.items.real_item(self.items.slot(slot));
        let (db_name, original_table) = if v.is_view {
            (Some(v.db.clone()), v.table_name.clone())
        } else {
            match &self.items[field].kind {
                ItemKind::Field(f) => (None, f.ident.table_name.clone().unwrap_or_default()),
                _ => (None, Default::default()),
            }
        };
        let ident = ItemIdent {
            context: context.0,
            db_name,
            table_name: Some(v.alias.clone()),
            field_name: name.clone(),
            orig_table_name: Some(original_table),
            ..Default::default()
        };
        let first_inner_table = self.first_inner_table(view);
        let kind = RefKind::View {
            first_inner_table,
            inner_map: first_inner_table.map_or(0, |t| self.lex[t].map),
        };
        let item = self.items.new_ref(slot, kind, ident);
        self.items[item].base.item_name.set(&name);
        if first_inner_table.is_some() {
            // Item_view_ref::fix_fields: the row of the inner tables may be the all-NULL one.
            self.items[item].base.nullable = true;
        }
        item
    }

    /// `Item_view_ref::set_first_inner_table`: a view on the inner side of an outer join gives NULL when its first table is NULL-complemented.
    fn first_inner_table(&self, view: TableId) -> Option<TableId> {
        let mut nest = Some(view);
        while let Some(t) = nest {
            if self.lex[t].outer_join {
                return self.any_outer_leaf_table(view);
            }
            nest = self.lex[t].embedding;
        }
        None
    }

    /// `Table_ref::any_outer_leaf_table`
    fn any_outer_leaf_table(&self, view: TableId) -> Option<TableId> {
        let mut t = view;
        while !self.lex[t].merge_underlying_list.is_empty() {
            let list = &self.lex[t].merge_underlying_list;
            t = *list.iter().find(|&&u| !self.lex[u].outer_join)?;
        }
        Some(t)
    }

    // Finding a name.

    /// `find_field_in_view`
    fn find_field_in_view(&mut self, view: TableId, name: &[u8], alias: Option<&[u8]>) -> Option<ItemId> {
        let translation = self.lex[view].field_translation.as_ref()?;
        let i = translation.iter().position(|f| same_name(&f.name, name))?;
        let item = self.create_view_field(view, i as u32);
        self.rename(item, alias);
        Some(item)
    }

    /// Gives an item from a view the name it has in the select list.
    fn rename(&mut self, item: ItemId, alias: Option<&[u8]>) {
        if let Some(alias) = alias {
            for id in [item, self.items.real_item(item)] {
                let name = &mut self.items[id].base.item_name;
                name.set(alias);
                name.is_autogenerated = false;
            }
        }
    }

    /// `find_field_in_natural_join`
    fn find_field_in_natural_join(
        &mut self,
        join: TableId,
        name: &[u8],
        alias: Option<&[u8]>,
    ) -> Result<Found, Reported> {
        let mut found = None;
        for &c in self.lex[join]
            .join_columns
            .as_ref()
            .expect("the join's columns are known")
        {
            if same_name(&self.lex[c].name, name) {
                if found.is_some() {
                    return Err(self
                        .thd
                        .my_error(ER_NON_UNIQ_ERROR, &[name.into(), self.lex.where_.into()]));
                }
                found = Some(c);
            }
        }
        let Some(c) = found else {
            return Ok(Found::Nothing);
        };
        if let Some((_, i)) = self.lex[c].table_field {
            return Ok(Found::BaseField(self.lex[c].table_ref, i));
        }
        let item = self.create_column_item(ColumnPos::NaturalJoin(c));
        self.rename(item, alias);
        Ok(Found::ViewField(item))
    }

    /// `find_field_in_table`. `_rowid` is a name for the only column of a primary or unique key, if it is an integer.
    pub fn find_field_in_table(&self, table: TableId, name: &[u8], allow_rowid: bool) -> Option<u16> {
        let share = &self.table(table).share;
        if let Some(i) = share
            .fields
            .iter()
            .position(|f| same_name(f.field_name.as_bytes(), name))
        {
            return Some(i as u16);
        }
        if allow_rowid && same_name(name, b"_rowid") {
            return share.rowid_field_offset.checked_sub(1);
        }
        None
    }

    /// `find_field_in_table_ref`
    fn find_field_in_table_ref(
        &mut self,
        table_ref: TableId,
        names: &ItemIdent,
        alias: Option<&[u8]>,
        allow_rowid: bool,
    ) -> Result<Found, Reported> {
        let t = &self.lex[table_ref];
        let name = &names.field_name;
        if let Some(table_name) = &names.table_name
            && (t.nested_join.is_none() || t.field_translation.is_some())
            && (!same_table_name(&t.alias, table_name) || names.db_name.as_ref().is_some_and(|db| *db != t.db))
        {
            return Ok(Found::Nothing);
        }
        let found = if t.field_translation.is_some() {
            match self.find_field_in_view(table_ref, name, alias) {
                Some(item) => Found::ViewField(item),
                None => Found::Nothing,
            }
        } else if let Some(nest) = &t.nested_join {
            if names.table_name.is_some() {
                for inner in nest.tables.clone() {
                    let found = self.find_field_in_table_ref(inner, names, alias, allow_rowid)?;
                    if found != Found::Nothing {
                        return Ok(found);
                    }
                }
                return Ok(Found::Nothing);
            }
            self.find_field_in_natural_join(table_ref, name, alias)?
        } else {
            match self.find_field_in_table(table_ref, name, allow_rowid) {
                Some(i) => Found::BaseField(table_ref, i),
                None => Found::Nothing,
            }
        };
        match found {
            Found::Nothing => {}
            Found::BaseField(table, i) => {
                let column = self.table(table).share.fields[usize::from(i)].field_name.clone();
                self.check_column_grant(table, column.as_bytes())?;
                self.mark_column_used(table, i, self.lex.mark_used_columns);
            }
            Found::ViewField(item) => {
                if self.lex[table_ref].is_view {
                    self.check_column_grant(table_ref, name)?;
                }
                self.check_column_privileges(item)?;
                self.mark_fields_of(item, self.lex.mark_used_columns);
            }
        }
        Ok(found)
    }

    /// `check_column_grant_in_table_ref`, for `Lex::want_privilege`.
    fn check_column_grant(&mut self, table: TableId, column: &[u8]) -> Result<(), Reported> {
        let (t, want) = (&self.lex[table], self.lex.want_privilege);
        if want & !t.grant.privilege == 0 || t.is_internal() || self.is_temporary(table) {
            return Ok(());
        }
        let (db, name, grant) = (t.db.clone(), t.table_name.clone(), t.grant);
        self.with_security_ctx(table, |thd| {
            auth::check_grant_column(thd, want, grant, (&db, &name, column))
        })
    }

    fn check_grant_of_missing(&mut self, table: TableId, column: &[u8]) -> Result<(), Reported> {
        if self.lex[table].nested_join.is_some() && !self.lex[table].is_view {
            let inner = self.lex[table].nested_join.as_ref().map(|nest| nest.tables.clone());
            return inner
                .into_iter()
                .flatten()
                .try_for_each(|t| self.check_grant_of_missing(t, column));
        }
        self.check_column_grant(table, column)
    }

    /// A temporary table of the user: the one that holds the rows of a view is none.
    fn is_temporary(&self, table: TableId) -> bool {
        !self.lex[table].is_view
            && self.has_table(table)
            && self.table(table).share.tmp_table != handler::TmpTableType::NoTmpTable
    }

    /// Runs a check as the account that the view of the table runs as.
    fn with_security_ctx<T>(&mut self, table: TableId, f: impl FnOnce(&mut session::Thd) -> T) -> T {
        self.thd.with_security_ctx(self.lex[table].security_ctx.as_deref(), f)
    }

    /// `check_grant_all_columns`, for `SELECT *` and INSERT without a list: each column of a natural join is one of its own table.
    pub fn check_grant_all_columns(&mut self, table: TableId, want: u64) -> Result<(), Reported> {
        let whole = &self.lex[table];
        if whole.nested_join.is_none() && (want & !whole.grant.privilege == 0 || whole.is_internal()) {
            return Ok(());
        }
        let mut some = false;
        for (leaf, column) in self.columns_of(table) {
            let of = match column {
                ColumnPos::NaturalJoin(c) => self.lex[c].table_ref,
                _ => leaf,
            };
            if let Some((t, i)) = self.column_field(column)
                && self.table(t).share.fields[usize::from(i)].flags & FIELD_IS_INVISIBLE != 0
            {
                continue;
            }
            let t = &self.lex[of];
            if want & !t.grant.privilege == 0 || t.is_internal() || self.is_temporary(of) {
                continue;
            }
            let (db, name, grant) = (t.db.clone(), t.table_name.clone(), t.grant);
            let column = self.column_name(column);
            auth::check_grant_of_all(self.thd, want, grant, (&db, &name, &column), &mut some)?;
        }
        Ok(())
    }

    /// `Item::check_column_privileges` over an expression.
    fn check_column_privileges(&mut self, item: ItemId) -> Result<(), Reported> {
        if self.lex.want_privilege == 0 || self.thd.security_ctx.skip_grants {
            return Ok(());
        }
        let mut found = Vec::new();
        self.walk_all(item, &mut |items, id| {
            if let ItemKind::Field(f) = &items[id].kind
                && let Some(table) = f.table
            {
                found.push((table, f.field_index, ContextId(f.ident.context)));
            }
            false
        });
        for (table, i, context) in found {
            if self.has_table(table) {
                let column = self.table(table).share.fields[usize::from(i)].field_name.clone();
                let view = self.lex[context].view_error_handler_arg;
                if let Some(view) = view {
                    let handler = crate::view_error_handler(self.thd, self.lex, view);
                    self.thd.push_internal_handler(handler);
                }
                let checked = self.check_column_grant(table, column.as_bytes());
                if view.is_some() {
                    self.thd.pop_internal_handler();
                }
                checked?;
            }
        }
        Ok(())
    }

    /// `find_field_in_tables`: looks for a name in the tables of a context, from `first` on, up to and with `last`.
    pub fn find_field_in_tables(
        &mut self,
        item: ItemId,
        first: Option<TableId>,
        last: Option<TableId>,
        report: u8,
    ) -> Result<Found, Reported> {
        let any = self.lex.any_privileges.iter().position(|(field, _)| *field == item);
        let Some(any) = any else {
            return self.find_field_in_tables_inner(item, first, last, report);
        };
        let want = std::mem::take(&mut self.lex.want_privilege);
        let found = self.find_field_in_tables_inner(item, first, last, report);
        self.lex.want_privilege = want;
        let found = found?;
        let (table, column) = match found {
            Found::BaseField(table, i) => (table, self.table(table).share.fields[usize::from(i)].field_name.clone()),
            other => return Ok(other),
        };
        let t = &self.lex[table];
        let (db, name, grant) = (t.db.clone(), t.table_name.clone(), t.grant);
        let has = |thd: &mut session::Thd| {
            let rights = auth::get_column_grant(&thd.security_ctx, grant, &db, &name, column.as_bytes());
            match rights & VIEW_ANY_ACL {
                0 => Err(auth::column_access_denied(thd, "ANY", &name, column.as_bytes())),
                rights => Ok(rights),
            }
        };
        let rights = match t.is_internal() || self.is_temporary(table) {
            true => VIEW_ANY_ACL,
            false => self.with_security_ctx(table, has)?,
        };
        self.lex.any_privileges[any].1 = rights;
        Ok(found)
    }

    fn find_field_in_tables_inner(
        &mut self,
        item: ItemId,
        first: Option<TableId>,
        last: Option<TableId>,
        report: u8,
    ) -> Result<Found, Reported> {
        let mut names = item_ident(self.items, item).expect("a name").clone();
        names.db_name = names.db_name.filter(|db| !db.is_empty());
        if let Some(db) = &mut names.db_name
            && is_infoschema_db(db)
        {
            *db = db.to_ascii_lowercase().into();
        }
        let alias = Some(&self.items[item].base.item_name)
            .filter(|n| !n.is_autogenerated)
            .and_then(|n| n.name.clone());
        let alone = first.is_some_and(|t| match self.lex[t].query_block {
            Some(block) => self.lex[block].table_list.last() == Some(&t),
            None => true,
        });
        let allow_rowid = names.table_name.is_some() || alone;
        // Inside a derived table in FROM, only what stands left of it (LATERAL) is visible.
        let lateral = first
            .and_then(|t| self.lex[t].query_block)
            .and_then(|b| self.lex[b].end_lateral_table);
        let end = lateral.or_else(|| last.and_then(|t| self.lex[t].next_name_resolution_table));

        let mut result = Found::Nothing;
        let mut table = first;
        while table != end {
            let Some(t) = table else { break };
            let found = self.find_field_in_table_ref(t, &names, alias.as_deref(), allow_rowid)?;
            if found != Found::Nothing {
                if names.db_name.is_some() {
                    return Ok(found);
                }
                if result != Found::Nothing {
                    if report & REPORT_NON_UNIQUE != 0 {
                        let name = full_name(&names);
                        return Err(self
                            .thd
                            .my_error(ER_NON_UNIQ_ERROR, &[(&name[..]).into(), self.lex.where_.into()]));
                    }
                    return Ok(Found::Nothing);
                }
                result = found;
            }
            table = self.lex[t].next_name_resolution_table;
        }
        if result != Found::Nothing {
            return Ok(result);
        }
        if let Some(table_name) = &names.table_name
            && first == end
            && report & REPORT_UNKNOWN_TABLE != 0
        {
            return Err(self
                .thd
                .my_error(ER_UNKNOWN_TABLE, &[(&table_name[..]).into(), self.lex.where_.into()]));
        }
        if report & REPORT_BAD_FIELD != 0 {
            // Who may not read the table is not told which columns it lacks.
            if let Some(first) = first {
                self.check_grant_of_missing(first, &names.field_name)?;
            }
            return Err(self.bad_field(&full_name(&names)));
        }
        Ok(Found::Nothing)
    }

    /// ER_BAD_FIELD_ERROR for the clause being resolved.
    pub fn bad_field(&mut self, name: &[u8]) -> Reported {
        self.thd
            .my_error(ER_BAD_FIELD_ERROR, &[name.into(), self.lex.where_.into()])
    }

    /// `find_item_in_list`: looks for an expression, or a name, among the visible ones of a select list. Gives its place, counted over all of
    /// `list` and over the visible ones.
    pub fn find_item_in_list(
        &mut self,
        find: ItemId,
        list: &[ItemId],
    ) -> Result<Option<(usize, usize, Resolution)>, Reported> {
        let ident = item_ident(self.items, find).cloned();
        let mut found: Option<(usize, usize, Resolution)> = None;
        let mut unaliased: Option<(usize, usize)> = None;
        let mut unaliased_non_uniq = false;
        let visible = list.iter().enumerate().filter(|&(_, &i)| !self.items[i].base.hidden);
        for (counter, (place, &item)) in visible.enumerate() {
            let real = self.items.real_item(item);
            let is_column = matches!(self.items[real].kind, ItemKind::Field(_));
            let other = item_ident(self.items, item);
            match (&ident, other) {
                (Some(find_ident), Some(other)) if is_column => {
                    let name = &self.items[item].base.item_name;
                    let Some(item_name) = &name.name else { continue };
                    if let Some(table_name) = &find_ident.table_name {
                        if same_name(&other.field_name, &find_ident.field_name)
                            && other
                                .table_name
                                .as_ref()
                                .is_some_and(|t| same_table_name(t, table_name))
                            && find_ident
                                .db_name
                                .as_ref()
                                .is_none_or(|db| other.db_name.as_ref() == Some(db))
                        {
                            if let Some((p, _)) = unaliased {
                                if self.items.eq(list[p], item) {
                                    continue;
                                }
                                return Err(self.non_unique(find));
                            }
                            unaliased = Some((place, counter));
                            if find_ident.db_name.is_some() {
                                break;
                            }
                        }
                    } else {
                        let same_field = same_name(&other.field_name, &find_ident.field_name);
                        if same_name(item_name, &find_ident.field_name) {
                            if let Some((p, ..)) = found {
                                if self.items.eq(list[p], item) {
                                    continue;
                                }
                                return Err(self.non_unique(find));
                            }
                            let how = if same_field {
                                Resolution::ResolvedWithNoAlias
                            } else {
                                Resolution::ResolvedAgainstAlias
                            };
                            found = Some((place, counter, how));
                        } else if same_field {
                            if let Some((p, _)) = unaliased {
                                if self.items.eq(list[p], item) {
                                    continue;
                                }
                                unaliased_non_uniq = true;
                            }
                            unaliased = Some((place, counter));
                        }
                    }
                }
                (None, _) | (Some(ItemIdent { table_name: None, .. }), _) => {
                    let named = ident.is_some()
                        && self.items[item]
                            .base
                            .item_name
                            .eq_safe(&self.items[find].base.item_name);
                    if named || self.items.eq(find, item) {
                        let how = if named {
                            Resolution::ResolvedAgainstAlias
                        } else {
                            Resolution::ResolvedIgnoringAlias
                        };
                        found = Some((place, counter, how));
                        break;
                    }
                }
                (Some(find_ident), Some(other)) => {
                    // A column of a view that is an expression there.
                    let is_view_ref =
                        matches!(&self.items[item].kind, ItemKind::Ref(r) if matches!(r.kind, RefKind::View { .. }));
                    let table_name = find_ident.table_name.as_ref().unwrap();
                    if is_view_ref
                        && same_name(&other.field_name, &find_ident.field_name)
                        && other
                            .table_name
                            .as_ref()
                            .is_some_and(|t| same_table_name(t, table_name))
                        && find_ident
                            .db_name
                            .as_ref()
                            .is_none_or(|db| other.db_name.as_ref() == Some(db))
                    {
                        found = Some((place, counter, Resolution::ResolvedIgnoringAlias));
                        break;
                    }
                }
                (Some(_), None) => {}
            }
        }
        if found.is_none() {
            if unaliased_non_uniq {
                return Err(self.non_unique(find));
            }
            found = unaliased.map(|(place, counter)| (place, counter, Resolution::ResolvedBehindAlias));
        }
        Ok(found)
    }

    fn non_unique(&mut self, item: ItemId) -> Reported {
        let name = item_full_name(self.items, item);
        self.thd
            .my_error(ER_NON_UNIQ_ERROR, &[(&name[..]).into(), self.lex.where_.into()])
    }

    // NATURAL JOIN and USING.

    /// `Field_iterator_table_ref::get_or_create_column_ref`
    fn get_or_create_column_ref(&mut self, leaf: TableId, column: ColumnPos, parent: Option<TableId>) -> NjColumnId {
        let (new, count) = match column {
            ColumnPos::NaturalJoin(c) => return c,
            ColumnPos::Table(table, i) => {
                let block = self.lex[leaf].query_block.unwrap();
                let context = self.lex[block].context.unwrap();
                let item = self.new_field_item(context, table, i);
                let new = NaturalJoinColumn {
                    view_field: None,
                    table_field: Some((item, i)),
                    name: self.column_name(column),
                    table_ref: leaf,
                    is_common: false,
                };
                (new, self.table(leaf).share.fields.len())
            }
            ColumnPos::View(view, i) => {
                let new = NaturalJoinColumn {
                    view_field: Some(i),
                    table_field: None,
                    name: self.column_name(column),
                    table_ref: leaf,
                    is_common: false,
                };
                (new, self.lex[view].field_translation.as_ref().unwrap().len())
            }
        };
        let id = NjColumnId(self.lex.nj_columns.len() as u32);
        self.lex.nj_columns.push(new);
        let owner = &mut self.lex[parent.unwrap_or(leaf)];
        let columns = owner.join_columns.get_or_insert_default();
        columns.push(id);
        if parent.is_none() && columns.len() == count {
            owner.is_join_columns_complete = true;
        }
        id
    }

    /// Whether NATURAL JOIN leaves a column out: `is_hidden_by_system`, `is_hidden_by_user`.
    fn is_non_participant_column(&self, column: ColumnPos, using: bool) -> bool {
        self.column_field(column).is_some_and(|(table, i)| {
            let field = &self.table(table).share.fields[i as usize];
            field.is_hidden_by_system() || (!using && field.flags & FIELD_IS_INVISIBLE != 0)
        })
    }

    /// `mark_common_columns`: finds the columns two tables share, joins them by equalities, and says how many of USING were found.
    fn mark_common_columns(
        &mut self,
        table_1: TableId,
        table_2: TableId,
        using: Option<&[Box<[u8]>]>,
    ) -> Result<usize, Reported> {
        let leaf = |lex: &Lex, t: TableId| (lex[t].nested_join.is_none() || lex[t].is_natural_join).then_some(t);
        let (leaf_1, leaf_2) = (leaf(self.lex, table_1), leaf(self.lex, table_2));
        let columns_1 = self.columns_of(table_1);
        let columns_2 = self.columns_of(table_2);
        // MySQL makes the columns as it first meets them, which is in this order, too.
        let mut refs_2: Vec<(NjColumnId, ColumnPos)> = Vec::new();
        let mut found_using_fields = 0;
        for &(leaf_of_1, column_1) in &columns_1 {
            let nj_1 = self.get_or_create_column_ref(leaf_of_1, column_1, leaf_1);
            if self.is_non_participant_column(column_1, using.is_some()) {
                continue;
            }
            if refs_2.is_empty() {
                for &(leaf_of_2, column_2) in &columns_2 {
                    refs_2.push((self.get_or_create_column_ref(leaf_of_2, column_2, leaf_2), column_2));
                }
                if let Some(t) = leaf_2 {
                    self.lex[t].is_join_columns_complete = true;
                }
            }
            let name = self.lex[nj_1].name.clone();
            let is_using_column = using.is_some_and(|list| list.iter().any(|u| same_name(u, &name)));
            let wanted = using.is_none() || is_using_column;
            let mut nj_2 = None;
            for &(c, column_2) in &refs_2 {
                if self.is_non_participant_column(column_2, using.is_some()) || !same_name(&name, &self.lex[c].name) {
                    continue;
                }
                if self.lex[c].is_common || (nj_2.is_some() && wanted) {
                    return Err(self
                        .thd
                        .my_error(ER_NON_UNIQ_ERROR, &[(&name[..]).into(), self.lex.where_.into()]));
                }
                nj_2 = Some((c, column_2));
            }
            let Some((nj_2, column_2)) = nj_2.filter(|_| wanted) else {
                continue;
            };
            let item_1 = self.create_column_item(ColumnPos::NaturalJoin(nj_1));
            let item_2 = self.create_column_item(ColumnPos::NaturalJoin(nj_2));
            self.set_new_item_local_context(item_1, self.lex[nj_1].table_ref);
            self.set_new_item_local_context(item_2, self.lex[nj_2].table_ref);
            let equality = self.items.new_eq(item_1, item_2);
            self.add_join_on(table_2, equality);
            self.lex[nj_1].is_common = true;
            self.lex[nj_2].is_common = true;
            for (item, column) in [
                (item_1, self.column_field(ColumnPos::NaturalJoin(nj_1))),
                (item_2, self.column_field(column_2)),
            ] {
                match column {
                    Some((table, i)) => self.mark_column_used(table, i, MarkColumns::Read),
                    None => self.mark_fields_of(item, MarkColumns::Read),
                }
            }
            if using.is_some() {
                found_using_fields += 1;
            }
        }
        if let Some(t) = leaf_1 {
            self.lex[t].is_join_columns_complete = true;
        }
        Ok(found_using_fields)
    }

    /// `set_new_item_local_context`
    fn set_new_item_local_context(&mut self, item: ItemId, table: TableId) {
        let query_block = self.lex[table].query_block;
        let context = self.lex.add_context(NameResolutionContext {
            first_name_resolution_table: Some(table),
            last_name_resolution_table: Some(table),
            query_block,
            ..Default::default()
        });
        match &mut self.items[item].kind {
            ItemKind::Field(f) => f.ident.context = context.0,
            ItemKind::Ref(r) => r.ident.context = context.0,
            _ => unreachable!("a column is a name"),
        }
    }

    /// `add_join_on`
    pub fn add_join_on(&mut self, table: TableId, condition: ItemId) {
        let joined = match self.lex[table].join_cond {
            None => condition,
            Some(old) => self.and_conds(old, condition),
        };
        self.lex[table].join_cond = Some(joined);
    }

    /// `store_natural_using_join_columns`: the columns of the join: the common ones, then the others of the left and of the right side.
    fn store_natural_using_join_columns(
        &mut self,
        join: TableId,
        table_1: TableId,
        table_2: TableId,
        using: Option<&[Box<[u8]>]>,
        found_using_fields: usize,
    ) -> Result<(), Reported> {
        let mut joined = Vec::new();
        let mut others = Vec::new();
        let natural = |column| match column {
            ColumnPos::NaturalJoin(c) => c,
            _ => unreachable!("the operands of the join have their columns"),
        };
        for (_, column) in self.columns_of(table_1) {
            let c = natural(column);
            if self.lex[c].is_common {
                joined.push(c);
                self.lex[c].is_common = false;
            } else {
                others.push(c);
            }
        }
        if let Some(using) = using
            && found_using_fields < using.len()
        {
            for name in using {
                if !joined.iter().any(|&c| same_name(&self.lex[c].name, name)) {
                    return Err(self.bad_field(name));
                }
            }
        }
        for (_, column) in self.columns_of(table_2) {
            let c = natural(column);
            if self.lex[c].is_common {
                self.lex[c].is_common = false;
            } else {
                others.push(c);
            }
        }
        joined.extend(others);
        self.lex[join].join_columns = Some(joined);
        self.lex[join].is_join_columns_complete = true;
        Ok(())
    }

    /// `store_top_level_join_columns`
    fn store_top_level_join_columns(
        &mut self,
        table: TableId,
        left_neighbor: Option<TableId>,
        right_neighbor: Option<TableId>,
    ) -> Result<(), Reported> {
        let tables = self.lex[table].nested_join.as_ref().unwrap().tables.clone();
        for (i, &inner) in tables.iter().enumerate() {
            if self.natural_join_pending(inner) {
                let left = tables.get(i + 1).copied().or(left_neighbor);
                let right = if i > 0 { Some(tables[i - 1]) } else { right_neighbor };
                self.store_top_level_join_columns(inner, left, right)?;
            }
        }
        if self.lex[table].is_natural_join {
            let (table_2, table_1) = (tables[0], tables[1]);
            let using = self.lex[table].join_using_fields.clone();
            let found = self.mark_common_columns(table_1, table_2, using.as_deref())?;
            self.store_natural_using_join_columns(table, table_1, table_2, using.as_deref(), found)?;
            self.lex[table_1].natural_join = None;
            self.lex[table_2].natural_join = None;
            if self.lex[table_2].outer_join && self.lex[table_2].join_cond.is_none() {
                self.lex[table_2].join_cond = Some(self.items.add(Item::bool(true)));
            }
            if let Some(left) = left_neighbor {
                let last = self.last_leaf_for_name_resolution(left);
                self.lex[last].next_name_resolution_table = Some(table);
            }
            self.lex[table].next_name_resolution_table =
                right_neighbor.map(|right| self.first_leaf_for_name_resolution(right));
        }
        self.lex[table].nested_join.as_mut().unwrap().natural_join_processed = true;
        Ok(())
    }

    fn natural_join_pending(&self, table: TableId) -> bool {
        self.lex[table]
            .nested_join
            .as_ref()
            .is_some_and(|n| !n.natural_join_processed)
    }

    /// `setup_natural_join_row_types`. The list of a nest is in the reverse order of the text.
    pub fn setup_natural_join_row_types(
        &mut self,
        from_clause: &[TableId],
        context: ContextId,
    ) -> Result<(), Reported> {
        self.lex.where_ = "from clause";
        for (i, &table) in from_clause.iter().enumerate() {
            let left = from_clause.get(i + 1).copied();
            let right = if i > 0 { Some(from_clause[i - 1]) } else { None };
            if self.natural_join_pending(table) {
                self.store_top_level_join_columns(table, left, right)?;
            }
            if let Some(left) = left {
                let first = self.first_leaf_for_name_resolution(table);
                self.lex[left].next_name_resolution_table = Some(first);
            }
        }
        if let Some(&last) = from_clause.last() {
            let first = self.first_leaf_for_name_resolution(last);
            self.lex[context].first_name_resolution_table = Some(first);
        }
        Ok(())
    }

    // The select list.

    /// `Tables_in_user_order_iterator`: a RIGHT JOIN was turned round, but `*` shows its tables as they were written.
    fn tables_in_user_order(&self, block: QueryBlockId, qualified: bool) -> Vec<TableId> {
        let context = &self.lex[self.lex[block].context.unwrap()];
        if qualified {
            return self.lex[block].table_list.clone();
        }
        let mut tables = Vec::new();
        if !self.lex[block].m_right_joins {
            let mut next = context.first_name_resolution_table;
            while let Some(t) = next {
                tables.push(t);
                next = self.lex[t].next_name_resolution_table;
            }
            return tables;
        }
        self.fill_user_order(&self.lex[block].table_nest, &mut tables);
        tables
    }

    fn fill_user_order(&self, nest: &[TableId], out: &mut Vec<TableId>) {
        let swapped = nest.first().is_some_and(|&t| self.lex[t].join_order_swapped);
        let mut add = |t: TableId| {
            if self.is_leaf_for_name_resolution(t) {
                out.push(t);
            } else if let Some(inner) = &self.lex[t].nested_join {
                self.fill_user_order(&inner.tables, out);
            }
        };
        if swapped {
            nest.iter().for_each(|&t| add(t));
        } else {
            nest.iter().rev().for_each(|&t| add(t));
        }
    }

    /// `insert_fields`: puts the columns that `*`, `t.*` or `db.t.*` at `place` stands for in its place. Gives how many there are.
    pub fn insert_fields(
        &mut self,
        block: QueryBlockId,
        db_name: Option<&[u8]>,
        table_name: Option<&[u8]>,
        place: usize,
    ) -> Result<usize, Reported> {
        let db_name = db_name.map(|db| {
            if is_infoschema_db(db) {
                db.to_ascii_lowercase()
            } else {
                db.to_vec()
            }
        });
        let mut inserted = Vec::new();
        for table in self.tables_in_user_order(block, table_name.is_some()) {
            let t = &self.lex[table];
            if table_name.is_some_and(|name| !same_table_name(name, &t.alias))
                || db_name.as_ref().is_some_and(|db| db[..] != t.db[..])
            {
                continue;
            }
            if self.has_table(table) {
                let map = self.lex[table].map;
                self.lex[block].select_list_tables |= map;
            }
            self.check_grant_all_columns(table, self.lex.want_privilege & SELECT_ACL)?;
            let using = self.lex[table].join_using_fields.clone();
            for (_, column) in self.columns_of(table) {
                let field = self.column_field(column);
                if let Some((t, i)) = field {
                    let f = &self.table(t).share.fields[i as usize];
                    let named = using.iter().flatten().any(|u| same_name(u, f.field_name.as_bytes()));
                    if f.is_hidden() && !named {
                        continue;
                    }
                }
                let item = self.create_column_item(column);
                let used = self.items[item].base.used_tables;
                self.lex[block].select_list_tables |= used;
                match field {
                    Some((t, i)) => self.mark_column_used(t, i, self.lex.mark_used_columns),
                    None => {
                        self.check_column_privileges(item)?;
                        self.mark_fields_of(item, self.lex.mark_used_columns);
                    }
                }
                inserted.push(item);
            }
        }
        if !inserted.is_empty() {
            let count = inserted.len();
            self.lex[block].fields.splice(place..=place, inserted);
            return Ok(count);
        }
        match table_name.filter(|t| !t.is_empty()) {
            None => Err(self.thd.my_error(ER_NO_TABLES_USED, &[])),
            Some(table) => {
                let mut name = db_name.map(|db| [&db[..], b"."].concat()).unwrap_or_default();
                name.extend_from_slice(table);
                Err(self.thd.my_error(ER_BAD_TABLE_ERROR, &[(&name[..]).into()]))
            }
        }
    }
}
