//! Writes the parser: the tables, the enum of all value types, and for every action a typed
//! function, with an untyped one around it that takes its values off the stack.
//!
//! In an action `$$`, `$1`, `$<T>1`, `@$` and `@1` mean what they mean in Bison. A type in `<...>` is a Rust type. A
//! value is moved into the action that names it; an action in the middle of a rule sees references, because the
//! values still belong to the rule, unless it takes one with `$<take>1`, which no later one may name. An action may `return Err(...)` with a `Stop`.

use super::lalr;
use super::lr0;
use super::reader::{Grammar, Rule};
use super::tables;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

/// What an action says between its Rust.
struct Body {
    text: String,
    values: BTreeSet<usize>,
    /// Those that an action in the middle moves out.
    taken: BTreeSet<usize>,
    locations: BTreeSet<usize>,
    /// `@$`
    location: bool,
    /// The type in `$<T>$`.
    result: Option<String>,
}

fn variant(tag: &str) -> String {
    let name: String = tag
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|part| !part.is_empty())
        .map(|part| part[..1].to_ascii_uppercase() + &part[1..])
        .collect();
    if name.is_empty() {
        "Unit".to_owned()
    } else {
        format!("V{name}")
    }
}

/// `tags`: the types of the symbols before the action, for `$<T>1` to be checked against.
fn body(rule: &Rule, action: &str, tags: &[Option<&str>]) -> Body {
    let fail = |what: &str| -> ! { panic!("grammar, action near line {}: {what}", rule.line) };
    let mut b = Body {
        text: String::with_capacity(action.len()),
        values: BTreeSet::new(),
        taken: BTreeSet::new(),
        locations: BTreeSet::new(),
        location: false,
        result: None,
    };
    let mut rest = action;
    while let Some(at) = rest.find(['$', '@']) {
        let sign = rest.as_bytes()[at];
        b.text.push_str(&rest[..at]);
        let mut after = &rest[at + 1..];
        let mut tag = None;
        if sign == b'$' && after.starts_with('<') {
            let mut depth = 0;
            let end = after.find(|c| {
                depth += (c == '<') as i32 - (c == '>') as i32;
                depth == 0
            });
            let end = end.unwrap_or_else(|| fail("tag without an end"));
            tag = Some(&after[1..end]);
            after = &after[end + 1..];
        }
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        if after.starts_with('$') {
            after = &after[1..];
            if sign == b'$' {
                b.text.push_str("yyval");
                if tag.is_some() {
                    b.result = tag.map(str::to_owned);
                }
            } else {
                b.text.push_str("yyl");
                b.location = true;
            }
        } else if digits > 0 {
            let n: usize = after[..digits].parse().unwrap();
            after = &after[digits..];
            if n == 0 || n > tags.len() {
                fail(&format!("there is no symbol {n} before it"));
            }
            if sign == b'$' {
                let Some(known) = tags[n - 1] else {
                    fail(&format!("${n} has no type"))
                };
                match tag {
                    Some("take") => b.taken.insert(n),
                    Some(t) if t != known => fail(&format!("${n} is a {known}")),
                    _ => b.values.insert(n),
                };
                write!(b.text, "yy{n}").unwrap();
            } else {
                b.locations.insert(n);
                write!(b.text, "yyl{n}").unwrap();
            }
        } else if tag.is_some() {
            fail("a tag without a number");
        } else {
            b.text.push(sign as char);
        }
        rest = after;
    }
    b.text.push_str(rest);
    b
}

fn array(out: &mut String, name: &str, kind: &str, values: &[i32]) {
    write!(out, "static {name}: [{kind}; {}] = [", values.len()).unwrap();
    for (i, v) in values.iter().enumerate() {
        write!(out, "{}{v},", if i % 24 == 0 { "\n" } else { "" }).unwrap();
    }
    out.push_str("\n];\n");
}

/// The whole module. Its prologue has to bring in `Pos`, `Stop`, `Tables` and the types of the values.
pub fn emit(g: &Grammar) -> String {
    let automaton = lr0::build(g);
    let states = lalr::build(g, &automaton);
    let conflicts: usize = states.iter().map(|s| s.shift_reduce).sum();
    let reduce_reduce: usize = states.iter().map(|s| s.reduce_reduce).sum();
    assert!(
        conflicts == g.expect && reduce_reduce == 0,
        "grammar: {conflicts} shift/reduce conflicts where {} are expected, {reduce_reduce} reduce/reduce",
        g.expect
    );
    let rows = tables::rows(g, &states);
    let packed = tables::pack(g, &automaton, &rows);
    let last = automaton.states.iter().position(|s| s.reductions == [0]).unwrap();

    // Actions in the middle take their type from `$<T>$`.
    let mut tags: Vec<Option<String>> = g.symbols.iter().map(|s| s.tag.clone()).collect();
    let mut bodies: Vec<Option<Body>> = Vec::new();
    for rule in &g.rules {
        let parsed = rule.action.as_ref().map(|action| {
            let before: Vec<_> = rule
                .midrule
                .as_ref()
                .unwrap_or(&rule.rhs)
                .iter()
                .map(|&s| tags[s].as_deref())
                .collect();
            body(rule, action, &before)
        });
        if rule.midrule.is_some() {
            tags[rule.lhs] = parsed.as_ref().and_then(|b| b.result.clone());
        }
        bodies.push(parsed);
    }
    let types: BTreeMap<String, &str> = {
        let mut types = BTreeMap::new();
        for tag in tags.iter().flatten() {
            let old = types.insert(variant(tag), tag.as_str());
            assert!(
                old.is_none_or(|old| old == tag),
                "grammar: {tag} and {old:?} get the same name"
            );
        }
        types
    };

    let [param] = &g.params[..] else {
        panic!("grammar: one %parse-param is wanted")
    };
    let (param_name, kind) = param.split_once(':').map(|(n, k)| (n.trim(), k.trim())).unwrap();
    let mut out = format!(
        "// Generated from the grammar by the build script.\n{}\n\
         #[allow(unused_macros)]\n\
         macro_rules! take {{ ($v:ident, $n:expr, $t:ident) => {{ match std::mem::take(&mut $v[$n]) {{\n\
         Value::$t(x) => x, _ => wrong() }} }} }}\n\
         #[allow(unused_macros)]\n\
         macro_rules! see {{ ($v:ident, $n:expr, $t:ident) => {{ match &$v[$n] {{\n\
         Value::$t(x) => x, _ => wrong() }} }} }}\n\
         #[cold]\nfn wrong() -> ! {{ unreachable!(\"a value of another type\") }}\n",
        g.prologue
    );
    out.push_str("#[derive(Default)]\npub enum Value {\n#[default]\nNone,\n");
    for (name, tag) in &types {
        writeln!(out, "{name}({tag}),").unwrap();
    }
    out.push_str("}\n");
    for s in &g.symbols[..g.ntokens] {
        if s.name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_') && s.name != "error" {
            writeln!(out, "pub const {}: u32 = {};", s.name, s.number.unwrap()).unwrap();
        }
    }

    // Each action is called through a table: one function with all of them takes the compiler many minutes.
    let mut actions = Vec::new();
    for (i, (rule, parsed)) in g.rules.iter().zip(&bodies).enumerate().skip(1) {
        let result = tags[rule.lhs].as_deref();
        let Some(b) = parsed else {
            match (result, rule.rhs.first().and_then(|&s| tags[s].as_deref())) {
                (None, _) => actions.push("nothing".to_owned()),
                (Some(t), Some(first_type)) if t == first_type => actions.push("first".to_owned()),
                (Some(t), other) => panic!(
                    "grammar line {}: {} is a {t}, its rule has no action and begins with {other:?}",
                    rule.line, g.symbols[rule.lhs].name
                ),
            }
            continue;
        };
        actions.push(format!("a{i}"));
        let before = rule.midrule.as_ref().unwrap_or(&rule.rhs);
        let (mut head, mut call) = (String::new(), String::new());
        for &n in b.taken.iter().chain(&b.values) {
            let tag = tags[before[n - 1]].as_deref().unwrap();
            if rule.midrule.is_some() && !b.taken.contains(&n) {
                write!(head, ", yy{n}: &{tag}").unwrap();
                write!(call, ", see!(v, {}, {})", n - 1, variant(tag)).unwrap();
            } else {
                write!(head, ", mut yy{n}: {tag}").unwrap();
                write!(call, ", take!(v, {}, {})", n - 1, variant(tag)).unwrap();
            }
        }
        for &n in &b.locations {
            write!(head, ", yyl{n}: Pos").unwrap();
            write!(call, ", l[{}]", n - 1).unwrap();
        }
        if b.location {
            head.push_str(", yyl: Pos");
            call.push_str(", yyl");
        }
        writeln!(out, "// {}, line {}", g.symbols[rule.lhs].name, rule.line).unwrap();
        match result {
            Some(t) => {
                writeln!(
                    out,
                    "fn r{i}({param}{head}) -> Result<{t}, Stop> {{ let mut yyval: {t}; {{{}}} Ok(yyval) }}",
                    b.text
                )
                .unwrap();
                writeln!(
                    out,
                    "fn a{i}({param}, v: &mut [Value], l: &[Pos], yyl: Pos) -> Result<Value, Stop> \
                     {{ Ok(Value::{}(r{i}({param_name}{call})?)) }}",
                    variant(t)
                )
                .unwrap();
            }
            None => {
                writeln!(
                    out,
                    "fn r{i}({param}{head}) -> Result<(), Stop> {{ {{{}}} Ok(()) }}",
                    b.text
                )
                .unwrap();
                writeln!(
                    out,
                    "fn a{i}({param}, v: &mut [Value], l: &[Pos], yyl: Pos) -> Result<Value, Stop> \
                     {{ r{i}({param_name}{call})?; Ok(Value::None) }}"
                )
                .unwrap();
            }
        }
    }
    out.push_str(&format!(
        "fn first({param}, v: &mut [Value], l: &[Pos], yyl: Pos) -> Result<Value, Stop> \
         {{ Ok(std::mem::take(&mut v[0])) }}\n\
         fn nothing({param}, v: &mut [Value], l: &[Pos], yyl: Pos) -> Result<Value, Stop> {{ Ok(Value::None) }}\n\
         static ACTIONS: [fn({kind}, &mut [Value], &[Pos], Pos) -> Result<Value, Stop>; {}] = [nothing, {}];\n\
         /// Does the action of a rule. `v` and `l`: the values and places of its symbols, or of those before an\n\
         /// action in the middle.\n\
         pub fn reduce(rule: usize, {param}, v: &mut [Value], l: &[Pos], yyl: Pos) -> Result<Value, Stop> \
         {{ ACTIONS[rule]({param_name}, v, l, yyl) }}\n",
        actions.len() + 1,
        actions.join(", ")
    ));

    array(&mut out, "YYPACT", "i32", &packed.pact);
    array(&mut out, "YYDEFACT", "i16", &packed.defact);
    array(&mut out, "YYPGOTO", "i32", &packed.pgoto);
    array(&mut out, "YYDEFGOTO", "i16", &packed.defgoto);
    array(&mut out, "YYTABLE", "i16", &packed.table);
    array(&mut out, "YYCHECK", "i16", &packed.check);
    let lhs: Vec<i32> = g.rules.iter().map(|r| (r.lhs - g.ntokens) as i32).collect();
    let len: Vec<i32> = g.rules.iter().map(|r| r.rhs.len() as i32).collect();
    let see: Vec<i32> = g
        .rules
        .iter()
        .map(|r| match (&r.midrule, &r.action, &r.rhs[..]) {
            // The value stays where it is.
            (None, None, [only]) if tags[*only] == tags[r.lhs] => 0,
            _ => r.midrule.as_ref().unwrap_or(&r.rhs).len() as i32,
        })
        .collect();
    array(&mut out, "YYLHS", "u16", &lhs);
    array(&mut out, "YYLEN", "u8", &len);
    array(&mut out, "YYSEES", "u8", &see);
    let most = g.symbols[..g.ntokens].iter().filter_map(|s| s.number).max().unwrap();
    let mut translate = vec![super::reader::UNDEFINED as i32; most as usize + 1];
    for (i, s) in g.symbols[..g.ntokens].iter().enumerate() {
        translate[s.number.unwrap() as usize] = i as i32;
    }
    array(&mut out, "YYTRANSLATE", "u16", &translate);
    writeln!(
        out,
        "pub static YYTABLES: Tables = Tables {{ last: {last}, pact: &YYPACT, defact: &YYDEFACT, pgoto: &YYPGOTO, \
         defgoto: &YYDEFGOTO, table: &YYTABLE, check: &YYCHECK, lhs: &YYLHS, len: &YYLEN, sees: &YYSEES, \
         translate: &YYTRANSLATE }};"
    )
    .unwrap();
    out
}
