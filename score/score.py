#!/usr/bin/env python3
"""Measures the score: which of MySQL's own tests pass, run unchanged by MySQL's own test runner.

    score.py prepare BASE [--mysqld FILE]      fetch MySQL's packages into BASE; FILE replaces the server
    score.py run BASE OUT [--shard I/N] [--scored] [TEST..]
                                               run tests in the container, write one line per result to OUT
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
import time
import urllib.request

VERSION = "9.7.4"
HERE = pathlib.Path(__file__).resolve().parent
URL = "https://cdn.mysql.com/Downloads/MySQL-9.7/"
PACKAGES = {
    f"mysql-{VERSION}-linux-glibc2.28-x86_64-minimal.tar.xz": "1b022d85e2901e85d6f4df5482a03b036b5b2cf55ad786c9a788f805c6687665",
    f"mysql-test-{VERSION}-linux-glibc2.28-x86_64-minimal.tar.xz": "ed801cc956ce018df0af0c06059040d8b4512484d3499d2291d9f015ed0ed783",
}
IMAGE = "myrust-mtr"
IN_MEMORY, ON_DISK = "/var/mtr/v", "/home/mysql/v"
NO_RESULT = "the runner gave no result"
RESULT = re.compile(
    r"^\[\s*\d+%\]\s+(?P<test>[\w\-/]+\.[\w.\-]+)(?:\s+(?P<combination>'[^']*'))?\s+(?:(?P<worker>w\d+)\s+)?"
    r"\[ (?P<status>[\w-]+) \]\s*(?P<ms>\d+)?\s*(?P<comment>.*)$")
UNSET = re.compile(r"\.opt file references '(\w+)' which is not set")
LONG = 300_000  # milliseconds: a test that fails on MySQL after more than this is not run again, and one that passes gets the disk
FULL = re.compile(r"No space left on device|\berrno: 28\b")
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


def mtr(base, lists, memory, on_disk, *options):
    """The runner, in the container both servers are measured in, as an ordinary user, with its files in memory or on the disk."""
    if not subprocess.run(["docker", "images", "-q", IMAGE], capture_output=True, check=True).stdout:
        subprocess.run(["docker", "build", "-q", "-t", IMAGE, HERE / "image"], check=True)
    command = ["docker", "run", "--rm", "--name", f"myrust-mtr-{os.getpid()}", "--init", "--memory", memory,
               "--ulimit", "core=0", "--ulimit", "nofile=65536", "--shm-size=1g", "-v", f"{base}:/base",
               "--mount", "type=tmpfs,destination=/var/mtr,tmpfs-mode=1777",
               # MySQL warns about a container's limits and a refused NUMA policy, and a warning fails a test.
               "--cap-add", "SYS_NICE", "--mount", "type=tmpfs,destination=/sys/fs/cgroup,ro"]
    command += ["-v", f"{lists}:/lists:ro", "-w", "/base/mysql-test", IMAGE, "./mtr",
                f"--vardir={ON_DISK if on_disk else IN_MEMORY}"]
    return subprocess.Popen([*command, *options], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
                            errors="replace")


def errors_of_servers(worker, on_disk):
    """What the servers of a worker told last: a replica that stopped is waited for until the time of the test is over."""
    logs = f"{ON_DISK if on_disk else IN_MEMORY}/{worker.removeprefix('w') if worker else ''}/log/mysqld.*.err"
    command = ["docker", "exec", f"myrust-mtr-{os.getpid()}", "sh", "-c", f"grep -h '\\[ERROR\\]' {logs} | sed 's/^[^ ]* [0-9]* //' | tail -n 5"]
    return subprocess.run(command, capture_output=True, text=True, errors="replace", check=False).stdout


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


def share(tests, times, i, n):
    """The tests of shard i of n: the longest first, each to the shard that has least to do until then.

    >>> [share(["a", "b", "c", "d"], {"a": 9000, "b": 5000, "c": 5000}, i, 2) for i in (0, 1)]
    [['a', 'd'], ['b', 'c']]
    """
    load, mine = [0] * n, []
    # A test without a time is a new one.
    for test in sorted(tests, key=lambda t: (-times.get(t, 0), t)):
        shard = load.index(min(load))
        load[shard] += times.get(test, 0) + 200
        if shard == i:
            mine.append(test)
    return mine


def recorded():
    """From the runs on MySQL: the milliseconds of each test, the combinations that pass, and the results of those that fail."""
    times, good, failed = {}, set(), {}
    for line in (HERE / "reference.tsv").read_text().splitlines():
        test, combination, ms = line.split("\t")
        good.add((test, combination))
        times[test] = times.get(test, 0) + int(ms)
    for line in (HERE / "left-out.tsv").read_text().splitlines():
        test, combination, status, ms, reason = line.split("\t", 4)
        times[test] = times.get(test, 0) + int(ms)
        if status == "fail" and reason != NO_RESULT:
            failed[test, combination] = status, ms, reason
    return times, good, failed


def needs(base, test, variables):
    """The variable of these that an .opt file of the test names, or None."""
    suite, _, name = test.rpartition(".")
    folder = base / "mysql-test" / ("t" if suite == "main" else f"suite/{suite}/t")
    text = "".join(p.read_text(errors="replace") for p in folder.glob(f"{name}-*.opt"))
    return next((v for v in variables if re.search(rf"\${v}\b", text)), None)


def run(base, out, shard, tests, scored, parallel, memory, timeout, minutes):
    results = {}
    # A test may ask for hours of its own: what has a result by then is kept, and the rest has failed.
    ends = time.monotonic() + 60 * minutes
    times, good, failed = recorded()
    if not tests:
        passing = {test for test, _ in good}
        # It would only take that long again, and a second time when it is tried again.
        stopped = {k: r for k, r in failed.items() if int(r[1]) >= LONG and k[0] not in passing}
        times.update({test: 0 for test, _ in stopped})
        tests = share(passing if scored else every_test(base), times, *map(int, shard.split("/")))
        results = {k: r for k, r in stopped.items() if k[0] in tests}
        tests = [t for t in tests if not any(t == k[0] for k in results)]
    # Most tests that fail do so every time. Those that count are tried once, and once more at the end if they passed in the last record.
    tries, once_more = ["--retry=1"] * scored, set()
    if scored:
        once_more = {line.split("\t")[0] for line in (HERE / "passed.txt").read_text().splitlines()}
    out = out.resolve()
    out.parent.mkdir(parents=True, exist_ok=True)
    lists = out.parent / f"{out.name}.lists"
    lists.mkdir(exist_ok=True)
    with open(f"{out}.log", "w", buffering=1) as log:
        # What runs that long writes more than the memory holds, and would begin again on the disk.
        left, on_disk = tests, any(times.get(t, 0) >= LONG for t in tests)
        while left and time.monotonic() < ends:
            full, unset, before = False, set(), len(results)
            for chosen in selections(left, lists):
                rest = int(ends - time.monotonic()) // 60
                if rest < 1:
                    break
                p = mtr(base, lists, memory, on_disk, *chosen, "--big-test", "--force", "--max-test-fail=0", "--nounit-tests",
                        # What it keeps of failed tests fills the memory that the servers need.
                        "--max-save-datadir=1", "--max-save-core=0",
                        f"--parallel={parallel}", f"--testcase-timeout={timeout}", f"--suite-timeout={rest}", *tries)
                assert p.stdout  # a pipe, as mtr() asks for one
                start, ended = time.monotonic(), {}
                for line in p.stdout:
                    log.write(line)
                    unset.update(UNSET.findall(line))
                    if not full and FULL.search(line):
                        full = True
                        if not on_disk:
                            # Servers that wait for room would hold the runner until its time is over.
                            subprocess.run(["docker", "kill", f"myrust-mtr-{os.getpid()}"], stdout=subprocess.DEVNULL, check=False)
                    m = RESULT.match(line)
                    if m and m["comment"].strip().startswith("timeout after"):
                        log.write(errors_of_servers(m["worker"], on_disk))
                    if m and m["status"] in STATUS:
                        key = m["test"], (m["combination"] or "").strip("'")
                        # The runner gives no time for a failed test: it is what its worker took since the test before.
                        now = time.monotonic()
                        ms = int(m["ms"] or 1000 * (now - ended.get(m["worker"], start)) * (STATUS[m["status"]] == "fail"))
                        ended[m["worker"]] = now
                        # A test the runner tried again is written once for every try: one pass is a pass.
                        earlier = results.get(key, ("", 0))
                        if earlier[0] != "pass":
                            results[key] = STATUS[m["status"]], int(earlier[1]) + ms, m["comment"].strip()
                p.wait()
                if full and not on_disk:
                    break
            # A runner that lost a worker leaves tests out: they get another one, as long as that brings results.
            # One whose options need what this setup lacks ends the worker: it is named, and the rest goes on without it.
            seen = {test for test, _ in results}
            for t in left:
                variable = needs(base, t, unset) if t not in seen else None
                if variable:
                    results[t, ""] = "fail", 0, f"its .opt file needs {variable}, which the runner does not set"
                    seen.add(t)
            cut_short = {test for test, combination in good if (test, combination) not in results}
            left = [t for t in left if t not in seen or t in cut_short]
            if full and not on_disk:
                # The files of a few tests are larger than the memory, and fail those that run beside them, too.
                # What fails on MySQL every time has had its run on the disk already.
                on_disk = True
                left = sorted({*left, *(k[0] for k, r in results.items() if r[0] == "fail" and k not in failed)} & {*tests})
                continue
            if len(results) == before:
                left = []
            if not left:
                left = sorted({k[0] for k, r in results.items() if r[0] == "fail"} & once_more & {*tests})
                once_more = set()
    for t in {*tests} - {test for test, _ in results}:
        results[t, ""] = "fail", 0, NO_RESULT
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
            before = rows.get((test, combination))
            # Of several runs a pass counts, and any result before none.
            if not before or before[0] != "pass" and comment != NO_RESULT:
                rows[test, combination] = status, int(ms), comment
    if not rows:
        sys.exit(f"{directory}: no results")
    known = {test for (test, _), row in rows.items() if row[2] != NO_RESULT}
    return {k: row for k, row in rows.items() if row[2] != NO_RESULT or k[0] not in known}


def denominator():
    lines = (HERE / "reference.tsv").read_text().splitlines()
    return {tuple(line.split("\t")[:2]) for line in lines}


def reference(directory):
    """The denominator only grows: a test that has passed in this setup stays, whatever a later run says of it."""
    rows = read(directory)
    for line in (HERE / "reference.tsv").read_text().splitlines():
        test, combination, ms = line.split("\t")
        if rows.get((test, combination), ("",))[0] != "pass":
            rows[test, combination] = "pass", int(ms), ""
    good_tests = {test for (test, _), row in rows.items() if row[0] == "pass"}
    with open(HERE / "reference.tsv", "w") as good, open(HERE / "left-out.tsv", "w") as rest:
        for (test, combination), (status, ms, comment) in sorted(rows.items()):
            if status == "pass":
                print(test, combination, ms, sep="\t", file=good)
            elif comment != NO_RESULT or test not in good_tests:
                reason = comment or "fails on MySQL itself in this setup"
                print(test, combination, status, ms, reason, sep="\t", file=rest)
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
    show()
    print(f"{len(passed)} of {len(wanted)} tests pass")


def chart(days):
    """The shares by day as SVG: a line for all tests and one for the suite `main`. `days`: day, share, share of `main`.

    >>> chart([("2027-01-01", 0.0, 0.0), ("2027-01-02", 0.5, 1.0)]).count("<circle")
    4
    """
    width, height, left, bottom = 760, 260, 48, 30
    span = max(len(days) - 1, 1)

    def at(day, value):
        return f"{left + day * (width - left - 20) / span:.1f}", f"{height - bottom - value * (height - bottom - 30):.1f}"

    # The numbers have to be readable on GitHub's white and on its black.
    out = [f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {width} {height}" font-family="sans-serif" font-size="12" '
           'fill="#808080">']
    for tick in range(0, 101, 25):
        y = at(0, tick / 100)[1]
        out.append(f'<path d="M{left} {y}H{width - 20}" stroke="#808080" stroke-opacity=".3"/>'
                   f'<text x="{left - 6}" y="{y}" dy="4" text-anchor="end">{tick}%</text>')
    for column, (name, colour) in enumerate((("all suites", "#2f81f7"), ("suite main", "#db6d28")), 1):
        points = [at(i, day[column]) for i, day in enumerate(days)]
        out.append(f'<polyline fill="none" stroke="{colour}" stroke-width="2" points="{" ".join(",".join(p) for p in points)}"/>')
        out += [f'<circle cx="{x}" cy="{y}" r="3" fill="{colour}"/>' for x, y in points]
        out.append(f'<text x="{left + 110 * (column - 1)}" y="16" fill="{colour}">{name}</text>')
    for i in sorted({0, len(days) - 1}):
        out.append(f'<text x="{at(i, 0)[0]}" y="{height - 8}" text-anchor="{"end" if i else "start"}">{days[i][0]}</text>')
    return "\n".join([*out, "</svg>\n"])


def show():
    """Draws history.tsv, and writes its last numbers into the README."""
    days = {}
    for line in (HERE / "history.tsv").read_text().splitlines():
        date, _, suite, good, of = line.split("\t")
        days.setdefault(date, {})[suite] = int(good), int(of)
    shares = [(date, *(day[s][0] / day[s][1] for s in ("all", "main"))) for date, day in sorted(days.items())]
    (HERE / "chart.svg").write_text(chart(shares))
    date = max(days)
    (good, of), (main_good, main_of) = days[date]["all"], days[date]["main"]
    text = (f"**{good:,} of {of:,}** tests pass ({good / of:.1%}), of the suite `main` {main_good:,} of {main_of:,} "
            f"({main_good / main_of:.1%}), on {date}.\n\n![The score by day](score/chart.svg)")
    readme = HERE.parent / "README.md"
    old = readme.read_text()
    readme.write_text(re.sub("(?s)(<!-- score -->\n).*(\n<!-- /score -->)", lambda m: m[1] + text + m[2], old))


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
    p.add_argument("--scored", action="store_true", help="only tests that count: those of reference.tsv")
    p.add_argument("--parallel", type=int, default=4)
    p.add_argument("--memory", default="12g")
    p.add_argument("--timeout", type=int, default=30, help="minutes for one test")
    p.add_argument("--minutes", type=int, default=330, help="for the whole run")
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
        run(a.base.resolve(), a.out, a.shard, a.tests, a.scored, a.parallel, a.memory, a.timeout, a.minutes)
    elif a.command == "reference":
        reference(a.directory)
    else:
        record(a.directory, a.commit, a.date)


if __name__ == "__main__":
    main()
