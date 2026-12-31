#!/usr/bin/env python3
"""Measures the score: which of MySQL's own tests pass, run unchanged by MySQL's own test runner.

    score.py prepare BASE [--mysqld FILE]      fetch MySQL's packages into BASE; FILE replaces the server
    score.py run BASE OUT [--shard I/N] [TEST..]   run tests in the container, write one line per result to OUT
    score.py reference DIR                     merge the runs of MySQL itself into reference.tsv and left-out.tsv
    score.py record DIR COMMIT [--date D]      merge the runs of myrust into history.tsv and passed.txt

A result line is `test<TAB>combination<TAB>pass|fail|skip<TAB>milliseconds<TAB>comment`. The denominator is every
line of reference.tsv: what MySQL itself passes in this setup. left-out.tsv names every other test with the reason.
"""
import argparse
import datetime
import hashlib
import json
import os
import pathlib
import re
import subprocess
import sys
import tarfile
import urllib.request

VERSION = "9.7.4"
HERE = pathlib.Path(__file__).resolve().parent
URL = "https://cdn.mysql.com/Downloads/MySQL-9.7/"
PACKAGES = {
    f"mysql-{VERSION}-linux-glibc2.28-x86_64-minimal.tar.xz": "1b022d85e2901e85d6f4df5482a03b036b5b2cf55ad786c9a788f805c6687665",
    f"mysql-test-{VERSION}-linux-glibc2.28-x86_64-minimal.tar.xz": "ed801cc956ce018df0af0c06059040d8b4512484d3499d2291d9f015ed0ed783",
}
IMAGE = "myrust-mtr"
NO_RESULT = "the runner gave no result"
RESULT = re.compile(
    r"^\[\s*\d+%\]\s+(?P<test>[\w\-/]+\.[\w.\-]+)(?:\s+(?P<combination>'[^']*'))?\s+(?:w\d+\s+)?"
    r"\[ (?P<status>[\w-]+) \]\s*(?P<ms>\d+)?\s*(?P<comment>.*)$")
STATUS = {"pass": "pass", "retry-pass": "pass", "fail": "fail", "retry-fail": "fail", "skipped": "skip",
          "disabled": "skip"}


def prepare(base, mysqld):
    base.mkdir(parents=True, exist_ok=True)
    for name, digest in PACKAGES.items():
        mark = base / f".{name}"
        if mark.exists():
            continue
        archive = base / name
        urllib.request.urlretrieve(URL + name, archive)
        with open(archive, "rb") as f:
            if hashlib.file_digest(f, "sha256").hexdigest() != digest:
                sys.exit(f"{name}: not the package this score is defined on")
        with tarfile.open(archive) as t:
            for m in t:
                m.name = m.name.partition("/")[2]
                if m.name:
                    if m.islnk():
                        m.linkname = m.linkname.partition("/")[2]
                    t.extract(m, base, filter="tar")
        archive.unlink()
        mark.touch()
    if mysqld:
        target = base / "bin/mysqld"
        target.unlink()
        target.write_bytes(mysqld.read_bytes())
        target.chmod(0o755)
    # The container's user owns it: some tests write beside the plugins, and what everybody may write MySQL ignores.
    subprocess.run([*(["sudo"] if os.geteuid() else []), "chown", "-R", "1000:1000", base], check=True)


def mtr(base, lists, memory, *options):
    """The runner, in the container both servers are measured in, as an ordinary user."""
    if not subprocess.run(["docker", "images", "-q", IMAGE], capture_output=True, check=True).stdout:
        subprocess.run(["docker", "build", "-q", "-t", IMAGE, HERE / "image"], check=True)
    command = ["docker", "run", "--rm", "--name", f"myrust-mtr-{os.getpid()}", "--init", "--memory", memory,
               "--ulimit", "core=0", "--ulimit", "nofile=65536", "--shm-size=1g", "-v", f"{base}:/base",
               "--mount", "type=tmpfs,destination=/var/mtr,tmpfs-mode=1777",
               # MySQL warns about a container's limits and a refused NUMA policy, and a warning fails a test.
               "--cap-add", "SYS_NICE", "--mount", "type=tmpfs,destination=/sys/fs/cgroup,ro"]
    command += ["-v", f"{lists}:/lists:ro", "-w", "/base/mysql-test", IMAGE, "./mtr", "--vardir=/var/mtr/v"]
    return subprocess.Popen([*command, *options], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
                            errors="replace")


def every_test(base):
    """Every test file the package holds, named as the runner names it."""
    root = base / "mysql-test"
    names = [f"main.{p.stem}" for p in root.glob("t/*.test")]
    names += [f"{p.parent.parent.relative_to(root / 'suite')}.{p.stem}" for p in root.glob("suite/**/t/*.test")]
    if not names:
        sys.exit(f"{base}: no tests")
    return sorted(names)


def selections(tests, lists):
    """The runner's options that pick exactly these tests; a suite inside a suite is only reachable by its name.

    >>> list(selections(["ndb/a.x", "ndb/a.y"], None))
    [['--suite=ndb/a', '--do-test=^(x|y)$']]
    """
    nested, flat = {}, []
    for t in tests:
        suite, _, name = t.rpartition(".")
        if "/" in suite:
            nested.setdefault(suite, []).append(name)
        else:
            flat.append(t)
    if flat:
        (lists / "tests").write_text("".join(t + "\n" for t in flat))
        yield ["--do-test-list=/lists/tests"]
    for suite, names in nested.items():
        yield [f"--suite={suite}", "--do-test=^(" + "|".join(names) + ")$"]


def run(base, out, shard, tests, parallel, memory, timeout):
    if not tests:
        i, n = map(int, shard.split("/"))
        tests = [t for t in every_test(base) if int(hashlib.sha256(t.encode()).hexdigest(), 16) % n == i]
    out = out.resolve()
    out.parent.mkdir(parents=True, exist_ok=True)
    lists = out.parent / f"{out.name}.lists"
    lists.mkdir(exist_ok=True)
    results = {}
    with open(f"{out}.log", "w", buffering=1) as log:
        left = tests
        while left:
            for chosen in selections(left, lists):
                p = mtr(base, lists, memory, *chosen, "--big-test", "--force", "--max-test-fail=0", "--nounit-tests",
                        # What it keeps of failed tests fills the memory that the servers need.
                        "--max-save-datadir=1", "--max-save-core=0",
                        f"--parallel={parallel}", f"--testcase-timeout={timeout}", "--suite-timeout=330")
                assert p.stdout  # a pipe, as mtr() asks for one
                for line in p.stdout:
                    log.write(line)
                    m = RESULT.match(line)
                    if m and m["status"] in STATUS:
                        key = m["test"], (m["combination"] or "").strip("'")
                        # A test the runner tried again is written once for every try: one pass is a pass.
                        if results.get(key, ("",))[0] != "pass":
                            results[key] = STATUS[m["status"]], m["ms"] or "0", m["comment"].strip()
                p.wait()
            # A runner that lost a worker leaves tests out: they get another one, as long as that brings results.
            seen = {test for test, _ in results}
            again = [t for t in left if t not in seen]
            if len(again) == len(left):
                break
            left = again
    for t in left:
        results[t, ""] = "fail", "0", NO_RESULT
    with open(out, "w") as f:
        for (test, combination), rest in sorted(results.items()):
            print(test, combination, *rest, sep="\t", file=f)
    counts = {s: sum(r[0] == s for r in results.values()) for s in ("pass", "fail", "skip")}
    print(json.dumps(counts))


def read(directory):
    rows = {}
    for path in sorted(directory.glob("**/*.tsv")):
        for line in path.read_text().splitlines():
            test, combination, status, ms, comment = line.split("\t", 4)
            if rows.get((test, combination), ("",))[0] != "pass":
                rows[test, combination] = status, int(ms), comment
    if not rows:
        sys.exit(f"{directory}: no results")
    known = {test for (test, _), row in rows.items() if row[2] != NO_RESULT}
    return {k: row for k, row in rows.items() if row[2] != NO_RESULT or k[0] not in known}


def denominator():
    lines = (HERE / "reference.tsv").read_text().splitlines()
    return {tuple(line.split("\t")[:2]) for line in lines}


def reference(directory):
    rows = read(directory)
    with open(HERE / "reference.tsv", "w") as good, open(HERE / "left-out.tsv", "w") as rest:
        for (test, combination), (status, ms, comment) in sorted(rows.items()):
            if status == "pass":
                print(test, combination, ms, sep="\t", file=good)
            else:
                reason = comment or "fails on MySQL itself in this setup"
                print(test, combination, status, reason, sep="\t", file=rest)
    print(sum(r[0] == "pass" for r in rows.values()), "of", len(rows), "pass on MySQL itself")


def record(directory, commit, date):
    rows = read(directory)
    wanted = denominator()
    passed = sorted(k for k in wanted if rows.get(k, ("",))[0] == "pass")
    (HERE / "passed.txt").write_text("".join("\t".join(k).rstrip() + "\n" for k in passed))
    by_suite = {}
    for test, _ in wanted:
        by_suite.setdefault(test.rpartition(".")[0], [0, 0])[1] += 1
    for test, _ in passed:
        by_suite[test.rpartition(".")[0]][0] += 1
    with open(HERE / "history.tsv", "a") as f:
        for suite, (good, of) in [("all", (len(passed), len(wanted))), *sorted(by_suite.items())]:
            print(date, commit, suite, good, of, sep="\t", file=f)
    print(f"{len(passed)} of {len(wanted)}")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    p = sub.add_parser("prepare")
    p.add_argument("base", type=pathlib.Path)
    p.add_argument("--mysqld", type=pathlib.Path)
    p = sub.add_parser("run")
    p.add_argument("base", type=pathlib.Path)
    p.add_argument("out", type=pathlib.Path)
    p.add_argument("tests", nargs="*")
    p.add_argument("--shard", default="0/1")
    p.add_argument("--parallel", type=int, default=4)
    p.add_argument("--memory", default="12g")
    p.add_argument("--timeout", type=int, default=30, help="minutes for one test")
    p = sub.add_parser("reference")
    p.add_argument("directory", type=pathlib.Path)
    p = sub.add_parser("record")
    p.add_argument("directory", type=pathlib.Path)
    p.add_argument("commit")
    p.add_argument("--date", default=datetime.datetime.now(datetime.UTC).date().isoformat())
    a = parser.parse_args()
    if a.command == "prepare":
        prepare(a.base.resolve(), a.mysqld)
    elif a.command == "run":
        run(a.base.resolve(), a.out, a.shard, a.tests, a.parallel, a.memory, a.timeout)
    elif a.command == "reference":
        reference(a.directory)
    else:
        record(a.directory, a.commit, a.date)


if __name__ == "__main__":
    main()
