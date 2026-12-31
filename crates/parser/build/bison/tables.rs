//! From actions to the tables of the parser: default reductions and packing, after Bison's `tables.c`.

use super::lalr::StateActions;
use super::lr0::Automaton;
use super::reader::{ERROR, Grammar};
use std::collections::HashMap;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Action {
    Shift(usize),
    Reduce(usize),
    Error,
}

/// What one state does.
pub struct Row {
    pub default: Option<usize>,
    /// By token, ascending; what is not in it is the default, or else an error.
    pub actions: Vec<(usize, Action)>,
}

pub fn rows(g: &Grammar, states: &[StateActions]) -> Vec<Row> {
    states.iter().map(|state| row(g, state)).collect()
}

fn row(g: &Grammar, state: &StateActions) -> Row {
    let mut actions: Vec<Option<Action>> = vec![None; g.ntokens];
    // The rule that stands first in the grammar wins, and a shift before any rule.
    for (rule, lookaheads) in state.reductions.iter().rev() {
        for token in lookaheads.iter() {
            actions[token] = Some(Action::Reduce(*rule));
        }
    }
    for &(token, next) in &state.shifts {
        actions[token] = Some(Action::Shift(next));
    }
    for &token in &state.errors {
        actions[token] = Some(Action::Error);
    }

    let mut default = None;
    if state.consistent {
        default = state.reductions.first().map(|&(rule, _)| rule);
    } else if !state.shifts.iter().any(|&(token, _)| token == ERROR) {
        let mut most = 0;
        for &(rule, _) in &state.reductions {
            let count = actions.iter().filter(|&&a| a == Some(Action::Reduce(rule))).count();
            if count > most {
                most = count;
                default = Some(rule);
            }
        }
    }
    let implied = default.map_or(Action::Error, Action::Reduce);
    let actions = actions.into_iter().enumerate().filter_map(|(t, a)| Some((t, a?)));
    Row {
        default,
        actions: actions.filter(|&(_, a)| a != implied).collect(),
    }
}

/// The value in `pact` and `table` that stands for "nothing here" and "an error here".
pub const NONE: i32 = i16::MIN as i32;

/// `yypact`, `yydefact` and the rest, by the names Bison gives them.
pub struct Tables {
    /// Where the row of a state begins in `table`, or `NONE`: then the next token does not matter.
    pub pact: Vec<i32>,
    /// The default reduction of a state, 0 for an error.
    pub defact: Vec<i32>,
    pub pgoto: Vec<i32>,
    pub defgoto: Vec<i32>,
    /// A state to go to, or a rule as a negative number, or `NONE` for an error.
    pub table: Vec<i32>,
    pub check: Vec<i32>,
}

pub fn pack(g: &Grammar, a: &Automaton, rows: &[Row]) -> Tables {
    let nnts = g.symbols.len() - g.ntokens;
    // First the states by token, then the nonterminals by state.
    let mut vectors: Vec<Vec<(usize, i32)>> = rows
        .iter()
        .map(|row| {
            let value = |action| match action {
                Action::Shift(state) => state as i32,
                Action::Reduce(rule) => -(rule as i32),
                Action::Error => NONE,
            };
            row.actions
                .iter()
                .map(|&(token, action)| (token, value(action)))
                .collect()
        })
        .collect();
    let mut gotos: Vec<Vec<(usize, i32)>> = vec![Vec::new(); nnts];
    for (from, state) in a.states.iter().enumerate() {
        for &(symbol, to) in state.transitions.iter().filter(|&&(s, _)| s >= g.ntokens) {
            gotos[symbol - g.ntokens].push((from, to as i32));
        }
    }
    let mut defgoto = Vec::with_capacity(nnts);
    for column in &mut gotos {
        let mut counts: HashMap<i32, usize> = HashMap::new();
        for &(_, to) in column.iter() {
            *counts.entry(to).or_default() += 1;
        }
        let most = counts
            .into_iter()
            .max_by_key(|&(to, n)| (n, -to))
            .map_or(NONE, |(to, _)| to);
        column.retain(|&(_, to)| to != most);
        defgoto.push(most);
    }
    vectors.append(&mut gotos);

    let width = |v: &[(usize, i32)]| v.last().unwrap().0 - v[0].0 + 1;
    let mut order: Vec<usize> = (0..vectors.len()).filter(|&v| !vectors[v].is_empty()).collect();
    order.sort_by_key(|&v| std::cmp::Reverse((width(&vectors[v]), vectors[v].len())));

    let mut place = vec![NONE; vectors.len()];
    let mut same: HashMap<&[(usize, i32)], i32> = HashMap::new();
    let mut taken = std::collections::HashSet::new();
    let mut table: Vec<Option<(i32, i32)>> = Vec::new();
    let mut lowest = 0;
    for v in order {
        let vector = &vectors[v][..];
        if let Some(&at) = same.get(vector) {
            place[v] = at;
            continue;
        }
        let mut at = lowest as i32 - vector[0].0 as i32;
        let free = |table: &[Option<(i32, i32)>], i: i32| table.get(i as usize).is_none_or(Option::is_none);
        while taken.contains(&at) || !vector.iter().all(|&(i, _)| free(&table, at + i as i32)) {
            at += 1;
        }
        for &(i, value) in vector {
            let i_in_table = (at + i as i32) as usize;
            if table.len() <= i_in_table {
                table.resize(i_in_table + 1, None);
            }
            table[i_in_table] = Some((value, i as i32));
        }
        while table.get(lowest).is_some_and(Option::is_some) {
            lowest += 1;
        }
        taken.insert(at);
        same.insert(vector, at);
        place[v] = at;
    }
    let pgoto = place.split_off(rows.len());
    Tables {
        pact: place,
        defact: rows.iter().map(|row| row.default.unwrap_or(0) as i32).collect(),
        pgoto,
        defgoto,
        table: table.iter().map(|e| e.map_or(0, |(value, _)| value)).collect(),
        check: table.iter().map(|e| e.map_or(-1, |(_, i)| i)).collect(),
    }
}
