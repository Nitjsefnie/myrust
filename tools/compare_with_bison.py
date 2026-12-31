#!/usr/bin/env python3
"""Holds the parser generator of crates/parser against Bison itself, state by state and token by token.

    cargo run -p parser --example lalr_dump -- sql_yacc.yy > ours
    bison --xml=theirs.xml -o /dev/null sql_yacc.yy          # Bison 3.8, for instance in a container
    tools/compare_with_bison.py ours theirs.xml

States are matched by walking both automata from the first state, so that their numbers do not matter; rules are
compared by number. What it compares for every state is what the parser does on each token after default reductions,
the default, the gotos and the number of conflicts.
"""

import sys
import xml.etree.ElementTree as ET


def read_ours(path):
    rules, states = {}, {}
    for line in open(path):
        word = line.split()
        if word[0] == "rule":
            rules[int(word[1])] = word[2:]
        elif word[0] == "state":
            state = {"conflicts": (int(word[2]), int(word[3])), "actions": {}, "gotos": {}}
            states[int(word[1])] = state
        elif word[1] == "goto":
            state["gotos"][word[0]] = int(word[2])
        else:
            state["actions"][word[0]] = (word[1], None if word[2] == "-" else int(word[2]))
    return rules, states


def read_bison(path):
    root = ET.parse(path).getroot()
    rules = {}
    for rule in root.iterfind("grammar/rules/*"):
        rules[int(rule.attrib["number"])] = [rule.findtext("lhs")] + [s.text for s in rule.findall("rhs/symbol")]
    states = {}
    for state in root.iterfind("automaton/state"):
        actions, gotos = {}, {}
        for t in state.findall("actions/transitions/transition"):
            if t.get("type") == "shift":
                actions[t.get("symbol")] = ("shift", int(t.attrib["state"]))
            else:
                gotos[t.get("symbol")] = int(t.attrib["state"])
        for e in state.findall("actions/errors/error"):
            actions[e.get("symbol")] = ("error", None)
        for r in state.findall("actions/reductions/reduction"):
            if r.get("enabled") == "true":
                if r.get("rule") == "accept":
                    actions[r.get("symbol")] = ("reduce", 0)
                else:
                    actions[r.get("symbol")] = ("reduce", int(r.attrib["rule"]))
        states[int(state.attrib["number"])] = {"actions": actions, "gotos": gotos}
    return rules, states


def total(states, kind):
    return sum(s["conflicts"][kind] for s in states.values())


def bison_totals(path):
    """Conflicts that precedence did not settle: Bison's XML has their losing side as a disabled reduction."""
    shift_reduce = reduce_reduce = 0
    for state in ET.parse(path).getroot().iterfind("automaton/state"):
        shifts = {t.get("symbol") for t in state.findall("actions/transitions/transition") if t.get("type") == "shift"}
        reductions = [r for r in state.findall("actions/reductions/reduction") if r.get("symbol") != "$default"]
        disabled = {r.get("symbol") for r in reductions if r.get("enabled") != "true"}
        shift_reduce += len(disabled & shifts)
        reduce_reduce += sum(1 for r in reductions if r.get("enabled") != "true" and r.get("symbol") not in shifts)
    return shift_reduce, reduce_reduce


def main():
    our_rules, ours = read_ours(sys.argv[1])
    their_rules, theirs = read_bison(sys.argv[2])
    wrong = []

    def plain(rule):  # Bison calls an action in the middle `$@7` or, if its value is used, `@7`.
        return ["mid" if s.lstrip("$").startswith("@") else s for s in rule]

    if {n: plain(r) for n, r in our_rules.items()} != {n: plain(r) for n, r in their_rules.items()}:
        wrong.append("the rules differ")
    match, todo, actions = {0: 0}, [(0, 0)], 0

    def meet(ours_next, theirs_next, where):
        if ours_next not in match:
            match[ours_next] = theirs_next
            todo.append((ours_next, theirs_next))
        elif match[ours_next] != theirs_next:
            wrong.append(f"{where}: other state")

    while todo:
        a, b = todo.pop()
        ours_here, theirs_here = ours[a], theirs[b]
        for token in ours_here["actions"].keys() | theirs_here["actions"].keys():
            actions += 1
            x, y = ours_here["actions"].get(token), theirs_here["actions"].get(token)
            if x and y and x[0] == y[0] == "shift":
                meet(x[1], y[1], f"state {a} on {token}")
            elif x != y:
                wrong.append(f"state {a} (Bison's {b}) on {token}: {x}, Bison {y}")
        if len(ours_here["gotos"]) != len(theirs_here["gotos"]):
            wrong.append(f"state {a}: number of gotos")
        for (x, xs), (y, ys) in zip(sorted(ours_here["gotos"].items(), key=key), sorted(theirs_here["gotos"].items(), key=key)):
            if plain([x]) != plain([y]):
                wrong.append(f"state {a}: goto on {x}, Bison {y}")
            else:
                meet(xs, ys, f"state {a} goto {x}")
    if len(ours) != len(theirs) or len(match) != len(ours) or len(set(match.values())) != len(theirs):
        wrong.append(f"{len(ours)} states, Bison {len(theirs)}, matched {len(match)}")
    mine, bisons = (total(ours, 0), total(ours, 1)), bison_totals(sys.argv[2])
    if mine != bisons:
        wrong.append(f"conflicts (shift/reduce, reduce/reduce) {mine}, Bison {bisons}")
    print(f"{len(our_rules)} rules, {len(ours)} states, conflicts {mine}, {actions} actions compared, {len(wrong)} differences")
    for line in wrong[:20]:
        print(" ", line)
    return bool(wrong)


def key(item):
    """Mid-rule symbols sort by their number, as both generators number them in order of appearance."""
    name = item[0].lstrip("$")
    return (1, int(name[1:]), "") if name.startswith("@") else (0, 0, name)


if __name__ == "__main__":
    sys.exit(main())
