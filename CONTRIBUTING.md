# Contributing to this repository

Issues and pull requests are welcome, most of all a statement that this server answers differently from MySQL 9.7.4, with both
answers.

An LLM or a coding agent may write a contribution. Say so with a trailer on each commit it wrote, in the model's plain name, and
submit nothing you have not run:

```
Co-Authored-By: <Model Name> <noreply@example.com>
```

## The rule for the code

This is a port, not an imitation: [docs/porting.md](docs/porting.md) says how a file of MySQL becomes a file here, and
[docs/architecture.md](docs/architecture.md) where it belongs. Expected values come from a real MySQL 9.7.4, never from our own output,
and no code looks at a test's name, table or text.

## Issues

Use the [issue form](.github/ISSUE_TEMPLATE/issue.md). A security hole goes to a
[private report](https://github.com/Nitjsefnie/myrust/security/advisories/new), not to the tracker.

Comment `/claim` on an open issue nobody holds to have it assigned to you, and `/unclaim` or `/release` to give it back. How many
you may hold depends on your role; a claim that stands idle for 7 days can be taken over.

## Pull requests

Claim the issue first and name it in the pull request, whose text follows the
[template](.github/PULL_REQUEST_TEMPLATE.md): a check compares the two. One logical change per commit.

`ci gate` runs every check as a leg, and its job `aggregate` says whether all of them passed. On `main`, which takes direct pushes,
the same workflows run on their own.

| Leg | What fails it | To run it yourself |
|---|---|---|
| tests | a test of the workspace | `cargo test --locked -p <crate>` |
| rust | a file that is not formatted, a warning of clippy | `cargo fmt --check` and `cargo clippy --workspace --all-targets --locked -- -D warnings` |
| python | pycodestyle, pylint, an example in a script | `pip install -r requirements-lint.txt`, then the commands of `python-checks.yml` |
| types | more pyright errors than `pyright-baseline.json` records | `pyright` |
| audit | a crate with a published advisory, or a `Cargo.lock` out of step with its manifest | `cargo update --workspace --locked` |
| codeql | an analysis that does not finish; findings go to the Security tab | |
| actionlint | a workflow that is malformed or unsafe | `actionlint` and `zizmor .github/workflows/` |
| secrets | something that looks like a key or a password | |
| size | a file that is new or grew over 6000 lines under `crates/`, 500 elsewhere | |
| comments | a file over 30 % comments that is new or whose share rose | |
| instructions | a workload that costs 5 % more instructions than its budget | see below |

The recorded numbers (`.github/*.json`, `pyright-baseline.json`) move by themselves on `main`: leave them alone in a pull request.
`aggregate` is also red when a merge-conflict marker is committed, when `main` has a newer commit that defines a check (rebase),
and when a commit's scope breaks the rule below.

## The score

The score is the share of MySQL's own tests that pass, out of those MySQL itself passes in the same container. `score/score.py`
needs Docker and Python 3.15; put your server in MySQL's place and name the tests you touched:

```
python3 score/score.py prepare /somewhere/base --mysqld target/release/mysqld
python3 score/score.py run /somewhere/base out.tsv main.select_all
```

## The instruction budget

`benchmarks/budget.json` says what each workload of `benchmarks/instructions.py` may cost the release build, counted by callgrind.
It needs valgrind and a `mysql` client:

```
python3 benchmarks/instructions.py measure target/release/mysqld > counts.json
python3 benchmarks/instructions.py check counts.json
```

Given MySQL's own `mysqld` instead, `measure` says what MySQL spends. When a change has to cost more, raise the number and name it
in the message of the commit that does, on a line of its own: `Budget-Raise: join 100 -> 120`.

## A release

A new `version` in `Cargo.toml` on `main` is the whole of it: once the other workflows pass on that commit, `release` tags it and
publishes `mysqld` for x86-64 Linux with glibc 2.28 or later, its checksum and a build attestation
(`gh attestation verify FILE -R Nitjsefnie/myrust`). Started by hand, it builds and tries the same package without publishing a
version that has its tag already.

## Commit messages

[Conventional Commits](https://www.conventionalcommits.org/en/v1.0.0/): `type(scope)!: summary`.

- The type is one of `build`, `chore`, `ci`, `docs`, `feat`, `fix`, `perf`, `refactor`, `revert`, `style`, `test`.
- The scope is optional and names the subject of the change: a crate (`parser`, `innodb`), or an area (`score`, `readme`).
- A workflow's name is a scope for the type `ci` alone: `ci(tests)` changes the workflow `tests`, and `fix(tests)` is refused.
- `!` marks a change that breaks what a user relies on.
- The summary says what is true after the change, the body why.
