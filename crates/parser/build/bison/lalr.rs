//! Lookaheads after DeRemer and Pennello, and the resolution of conflicts, both as in Bison's `lalr.c` and
//! `conflicts.c`.

use super::BitSet;
use super::lr0::Automaton;
use super::reader::{Assoc, Grammar};
use std::collections::HashMap;

pub struct StateActions {
    /// Token and next state; what precedence took away is missing.
    pub shifts: Vec<(usize, usize)>,
    /// Rule and the tokens on which it is reduced.
    pub reductions: Vec<(usize, BitSet)>,
    /// Tokens that `%nonassoc` makes an error.
    pub errors: Vec<usize>,
    /// Only one thing to do: the next token is not even read.
    pub consistent: bool,
    pub shift_reduce: usize,
    pub reduce_reduce: usize,
}

pub fn build(g: &Grammar, a: &Automaton) -> Vec<StateActions> {
    let lookaheads = lookaheads(g, a);
    a.states
        .iter()
        .zip(lookaheads)
        .map(|(state, lookaheads)| {
            let shifts: Vec<_> = state
                .transitions
                .iter()
                .copied()
                .filter(|&(s, _)| s < g.ntokens)
                .collect();
            let consistent = lookaheads.is_empty();
            let reductions = if consistent {
                state.reductions.iter().map(|&r| (r, BitSet::new(g.ntokens))).collect()
            } else {
                state.reductions.iter().copied().zip(lookaheads).collect()
            };
            let mut actions = StateActions {
                shifts,
                reductions,
                errors: Vec::new(),
                consistent,
                shift_reduce: 0,
                reduce_reduce: 0,
            };
            if !consistent {
                resolve(g, &mut actions);
            }
            actions
        })
        .collect()
}

/// For every state that needs them, the lookahead set of each of its reductions; none for the others.
fn lookaheads(g: &Grammar, a: &Automaton) -> Vec<Vec<BitSet>> {
    let needs = |s: usize| {
        let state = &a.states[s];
        let shifts = state.transitions.first().is_some_and(|&(symbol, _)| symbol < g.ntokens);
        state.reductions.len() > 1 || (state.reductions.len() == 1 && shifts)
    };
    let mut sets: Vec<Vec<BitSet>> = (0..a.states.len())
        .map(|s| {
            if needs(s) {
                vec![BitSet::new(g.ntokens); a.states[s].reductions.len()]
            } else {
                Vec::new()
            }
        })
        .collect();

    // Every transition on a nonterminal has a number.
    let mut gotos = Vec::new();
    let mut number = HashMap::new();
    for (from, state) in a.states.iter().enumerate() {
        for &(symbol, to) in state.transitions.iter().filter(|&&(s, _)| s >= g.ntokens) {
            number.insert((from, symbol), gotos.len() as u32);
            gotos.push((from, symbol, to));
        }
    }

    // What can be read right after it, and which further transitions follow over symbols that are empty.
    let mut follow: Vec<BitSet> = Vec::with_capacity(gotos.len());
    let mut reads: Vec<Vec<u32>> = Vec::with_capacity(gotos.len());
    for &(_, _, to) in &gotos {
        let mut tokens = BitSet::new(g.ntokens);
        let mut edges = Vec::new();
        for &(symbol, _) in &a.states[to].transitions {
            if symbol < g.ntokens {
                tokens.insert(symbol);
            } else if a.nullable[symbol] {
                edges.push(number[&(to, symbol)]);
            }
        }
        follow.push(tokens);
        reads.push(edges);
    }
    digraph(&reads, &mut follow);

    let mut rules_of: Vec<Vec<usize>> = vec![Vec::new(); g.symbols.len()];
    for (i, rule) in g.rules.iter().enumerate() {
        rules_of[rule.lhs].push(i);
    }
    let mut includes: Vec<Vec<u32>> = vec![Vec::new(); gotos.len()];
    let mut lookback = Vec::new();
    for (i, &(from, lhs, _)) in gotos.iter().enumerate() {
        for &rule in &rules_of[lhs] {
            let rhs = &g.rules[rule].rhs;
            let mut state = from;
            let mut path = Vec::with_capacity(rhs.len());
            for &symbol in rhs {
                path.push(state);
                state = a.goto(state, symbol);
            }
            if !sets[state].is_empty() {
                let place = a.states[state].reductions.binary_search(&rule).unwrap();
                lookback.push((state, place, i));
            }
            for (&symbol, &state) in rhs.iter().zip(&path).rev() {
                if symbol < g.ntokens {
                    break;
                }
                includes[number[&(state, symbol)] as usize].push(i as u32);
                if !a.nullable[symbol] {
                    break;
                }
            }
        }
    }
    digraph(&includes, &mut follow);

    for (state, place, i) in lookback {
        sets[state][place].union(&follow[i]);
    }
    sets
}

/// Adds to the set of every node the sets of all nodes it reaches. Tarjan's strong components, without recursion.
fn digraph(edges: &[Vec<u32>], sets: &mut [BitSet]) {
    const DONE: usize = usize::MAX;
    let mut depth = vec![0; edges.len()];
    let mut stack = Vec::new();
    let mut calls: Vec<(usize, usize)> = Vec::new();
    for root in 0..edges.len() {
        if depth[root] != 0 {
            continue;
        }
        calls.push((root, 0));
        stack.push(root);
        depth[root] = stack.len();
        let mut low = vec![stack.len()];
        while let Some(&mut (node, ref mut at)) = calls.last_mut() {
            if let Some(&next) = edges[node].get(*at) {
                let next = next as usize;
                if depth[next] == 0 {
                    stack.push(next);
                    depth[next] = stack.len();
                    low.push(stack.len());
                    calls.push((next, 0));
                    continue;
                }
                *at += 1;
                let l = low.last_mut().unwrap();
                *l = (*l).min(depth[next]);
                if node != next {
                    let from = sets[next].clone();
                    sets[node].union(&from);
                }
            } else {
                calls.pop();
                let l = low.pop().unwrap();
                if l == depth[node] {
                    while let Some(member) = stack.pop() {
                        depth[member] = DONE;
                        if member == node {
                            break;
                        }
                        sets[member] = sets[node].clone();
                    }
                }
                // The caller looks at this edge once more and takes the finished set.
                if let Some(parent) = low.last_mut() {
                    *parent = (*parent).min(l.min(depth[node]));
                }
            }
        }
    }
}

fn resolve(g: &Grammar, actions: &mut StateActions) {
    let mut seen = BitSet::new(g.ntokens);
    for &(token, _) in &actions.shifts {
        seen.insert(token);
    }
    for (rule, lookaheads) in &mut actions.reductions {
        let Some((level, _)) = g.rules[*rule].prec.and_then(|s| g.symbols[s].prec) else {
            continue;
        };
        let clashes: Vec<usize> = lookaheads.iter().filter(|&t| seen.contains(t)).collect();
        for token in clashes {
            let Some((token_level, assoc)) = g.symbols[token].prec else {
                continue;
            };
            let (shift, reduce) = match (token_level.cmp(&level), assoc) {
                (std::cmp::Ordering::Less, _) | (_, Assoc::Left) if token_level <= level => (false, true),
                (std::cmp::Ordering::Greater, _) | (_, Assoc::Right) => (true, false),
                (_, Assoc::NonAssoc) => (false, false),
                _ => (true, true),
            };
            if !shift {
                seen.remove(token);
                actions.shifts.retain(|&(t, _)| t != token);
            }
            if !reduce {
                lookaheads.remove(token);
            }
            if !shift && !reduce {
                actions.errors.push(token);
            }
        }
    }
    let mut all = BitSet::new(g.ntokens);
    for (_, lookaheads) in &actions.reductions {
        actions.reduce_reduce += lookaheads.iter().filter(|&t| all.contains(t)).count();
        all.union(lookaheads);
    }
    actions.shift_reduce = actions.shifts.iter().filter(|&&(t, _)| all.contains(t)).count();
}
