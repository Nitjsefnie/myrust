//! The LR(0) automaton, its states numbered as Bison numbers them.

use super::BitSet;
use super::reader::Grammar;
use std::collections::HashMap;

pub struct State {
    /// Symbol and next state, tokens before nonterminals, ascending.
    pub transitions: Vec<(usize, usize)>,
    /// Rules that end here, ascending.
    pub reductions: Vec<usize>,
}

pub struct Automaton {
    pub states: Vec<State>,
    /// Whether a symbol can stand for nothing.
    pub nullable: Vec<bool>,
}

impl Automaton {
    pub fn goto(&self, state: usize, symbol: usize) -> usize {
        let t = &self.states[state].transitions;
        t[t.binary_search_by_key(&symbol, |&(s, _)| s).unwrap()].1
    }
}

fn nullable(g: &Grammar) -> Vec<bool> {
    let mut nullable = vec![false; g.symbols.len()];
    loop {
        let mut changed = false;
        for rule in &g.rules {
            if !nullable[rule.lhs] && rule.rhs.iter().all(|&s| nullable[s]) {
                nullable[rule.lhs] = true;
                changed = true;
            }
        }
        if !changed {
            return nullable;
        }
    }
}

/// For every nonterminal, the rules that can begin where it is expected.
fn first_rules(g: &Grammar) -> Vec<BitSet> {
    let n = g.symbols.len() - g.ntokens;
    let mut reach: Vec<BitSet> = (0..n)
        .map(|i| {
            let mut set = BitSet::new(n);
            set.insert(i);
            set
        })
        .collect();
    for rule in &g.rules {
        if let Some(&first) = rule.rhs.first().filter(|&&s| s >= g.ntokens) {
            reach[rule.lhs - g.ntokens].insert(first - g.ntokens);
        }
    }
    for k in 0..n {
        let via = reach[k].clone();
        for set in reach.iter_mut().filter(|set| set.contains(k)) {
            set.union(&via);
        }
    }
    reach
        .iter()
        .map(|set| {
            let mut rules = BitSet::new(g.rules.len());
            for (i, rule) in g.rules.iter().enumerate() {
                if set.contains(rule.lhs - g.ntokens) {
                    rules.insert(i);
                }
            }
            rules
        })
        .collect()
}

pub fn build(g: &Grammar) -> Automaton {
    // Items are numbers: all right sides one after the other, each with a place for its end.
    let mut start_of = Vec::with_capacity(g.rules.len());
    let mut item_symbol: Vec<Option<usize>> = Vec::new();
    let mut item_rule = Vec::new();
    for (i, rule) in g.rules.iter().enumerate() {
        start_of.push(item_symbol.len() as u32);
        item_symbol.extend(rule.rhs.iter().copied().map(Some));
        item_symbol.push(None);
        item_rule.resize(item_symbol.len(), i);
    }
    let first_rules = first_rules(g);

    let mut kernels: Vec<Box<[u32]>> = vec![vec![0].into()];
    let mut known: HashMap<Box<[u32]>, usize> = HashMap::from([(kernels[0].clone(), 0)]);
    let mut states = Vec::new();
    let mut after: Vec<Vec<u32>> = vec![Vec::new(); g.symbols.len()];
    while states.len() < kernels.len() {
        let kernel = kernels[states.len()].clone();
        let mut rules = BitSet::new(g.rules.len());
        for &item in &kernel {
            if let Some(s) = item_symbol[item as usize].filter(|&s| s >= g.ntokens) {
                rules.union(&first_rules[s - g.ntokens]);
            }
        }
        let mut items: Vec<u32> = kernel
            .iter()
            .copied()
            .chain(rules.iter().map(|r| start_of[r]))
            .collect();
        items.sort_unstable();
        items.dedup();

        let mut symbols = Vec::new();
        let mut reductions = Vec::new();
        for item in items {
            match item_symbol[item as usize] {
                None => reductions.push(item_rule[item as usize]),
                Some(s) => {
                    if after[s].is_empty() {
                        symbols.push(s);
                    }
                    after[s].push(item + 1);
                }
            }
        }
        symbols.sort_unstable();
        let transitions = symbols
            .into_iter()
            .map(|s| {
                let kernel: Box<[u32]> = std::mem::take(&mut after[s]).into();
                let next = *known.entry(kernel).or_insert_with_key(|kernel| {
                    kernels.push(kernel.clone());
                    kernels.len() - 1
                });
                (s, next)
            })
            .collect();
        states.push(State {
            transitions,
            reductions,
        });
    }
    Automaton {
        states,
        nullable: nullable(g),
    }
}
