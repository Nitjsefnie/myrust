#!/usr/bin/env python3
"""Counts the instructions a server spends on each workload below, with callgrind: the same number on every machine.
Only the threads that serve a client count, and for `start` the main thread: the work of the others depends on the machine's load.

    instructions.py measure MYSQLD [--client MYSQL]    print the counts as JSON; any MySQL server can be measured
    instructions.py check COUNTS [BASE]                hold them to budget.json

A workload fails when it costs more than its budget and the tolerance, when it has no budget, and when a budget has no count.
With BASE, a commit, a budget above the one at BASE also fails unless a commit since names it on a line of its message:

    Budget-Raise: <workload> <from> -> <to>

>>> table, bad = judge({"join": 105, "load": 90, "new": 1}, {"join": 100, "load": 100, "gone": 5}, 0.02)
>>> [row[0] + ": " + row[3] for row in table]
['gone: not measured', 'join: over budget', 'load: ok, lower its budget', 'new: no budget']
>>> bad
True
>>> undeclared({"join": 120, "load": 90, "new": 7}, {"join": 100, "load": 100}, "x\\nBudget-Raise: join 100 -> 120\\n")
['new none -> 7']
"""
import argparse
import concurrent.futures
import contextlib
import json
import pathlib
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time

HERE = pathlib.Path(__file__).resolve().parent
BUDGET = HERE / "budget.json"
ROWS = 5000


def row(n):
    """
    >>> row(5)
    "(5,5,'owner 5',395.95,'2020-06-06','note 5')"
    """
    note = "NULL" if n % 5 else f"'note {n % 97}'"
    return f"({n},{n % 40},'owner {n % 500}',{n * 7919 % 1000003 / 100:.2f},'{2020 + n % 5}-{1 + n % 12:02}-{1 + n % 28:02}',{note})"


# The tables are filled a hundred rows a statement; every other workload runs after `load`, in a connection of its own, and only that one counts.
LOAD = ["CREATE DATABASE b", "USE b",
        "CREATE TABLE account (id INT PRIMARY KEY, branch INT NOT NULL, owner VARCHAR(20) NOT NULL, balance DECIMAL(15,2) NOT NULL, "
        "opened DATE NOT NULL, note VARCHAR(20), KEY (branch) USING BTREE) ENGINE=MEMORY",
        "CREATE TABLE branch (id INT PRIMARY KEY, name VARCHAR(20) NOT NULL) ENGINE=MEMORY",
        "INSERT INTO branch VALUES " + ",".join(f"({n},'branch {n}')" for n in range(40)),
        *("INSERT INTO account VALUES " + ",".join(map(row, range(n, n + 100))) for n in range(1, ROWS, 100))]
WORKLOADS = {
    "aggregate": ["SELECT branch, COUNT(*), SUM(balance), AVG(balance), MIN(opened) FROM account GROUP BY branch ORDER BY branch",
                  "SELECT note, COUNT(*), MAX(balance) FROM account WHERE opened >= '2022-01-01' GROUP BY note ORDER BY 2 DESC, 1 LIMIT 10",
                  "SELECT COUNT(DISTINCT owner), COUNT(DISTINCT note) FROM account"],
    "expressions": ["SELECT SUM(LENGTH(CONCAT(UPPER(owner), '-', COALESCE(note, 'none')))), SUM(balance * 1.21 + id % 7), "
                    "SUM(YEAR(opened) * 12 + MONTH(opened)), SUM(CASE WHEN owner LIKE '%7' THEN 1 ELSE 0 END) FROM account"],
    "join": ["SELECT b.name, COUNT(*), SUM(a.balance) FROM account a JOIN branch b ON b.id = a.branch GROUP BY b.name ORDER BY b.name",
             "SELECT id, owner FROM account a WHERE balance = (SELECT MAX(balance) FROM account c WHERE c.branch = a.branch) ORDER BY id"],
    "lookups": [f"SELECT owner, balance FROM account WHERE id = {n * 37 % ROWS + 1}" for n in range(500)],
    "scan": ["SELECT * FROM account"],
    "sort": ["SELECT id, owner, balance FROM account ORDER BY owner, balance DESC"],
}


def total(outputs):
    """The instructions of the main thread and of those that serve clients; callgrind writes a file for each thread, the main one first.

    >>> total(["fn=(1) main\\ntotals: 7\\n", "fn=(1) purge\\ntotals: 100\\n", "cfn=(9) mysqld::handle_connection\\ntotals: 20\\n"])
    (7, 20)
    """
    first, *others = [(int(re.findall(r"^totals: (\d+)", text, re.M)[-1]), "handle_connection" in text) for text in outputs]
    assert any(serves for _, serves in others), "no thread served a client"
    return first[0], sum(spent for spent, serves in others if serves)


def listens(path):
    """Whether a server listens on the socket: the file is there from `bind` on, before that. A trial connection would be counted."""
    lines = [line.split() for line in pathlib.Path("/proc/net/unix").read_text(encoding="utf-8").splitlines()]
    return any(line[-1] == path and int(line[3], 16) & 0x10000 for line in lines[1:])


def threads(pid):
    """The names of a process's threads; the one that serves a client is called `connection` in MySQL, too."""
    for task in pathlib.Path(f"/proc/{pid}/task").iterdir():
        with contextlib.suppress(OSError):  # it has ended meanwhile
            yield (task / "comm").read_text(encoding="utf-8").strip()


def count(mysqld, client, ready, statements, before=(), kept=None):
    """The instructions, as `total` gives them, of a server that starts on a copy of `ready`, runs the statements for one client and stops.
    What it spends up to the end of the statements `before`, which another client gives it, is not counted."""
    def run(sql):
        subprocess.run([client, "--no-defaults", "-uroot", f"-S{socket}"], input=";\n".join(sql) + ";\n", text=True,
                       stdout=subprocess.DEVNULL, check=True, timeout=600)

    with tempfile.TemporaryDirectory() as work:
        socket, data = f"{work}/s", f"{work}/data"
        subprocess.run(["cp", "-a", ready, data], check=True)
        command = ["valgrind", "--tool=callgrind", "--separate-threads=yes", f"--callgrind-out-file={work}/out", mysqld, "--no-defaults",
                   f"--datadir={data}", f"--socket={socket}", "--skip-networking", "--skip-mysqlx", "--thread-cache-size=0",
                   f"--log-error={work}/log", "--user=root"]
        with subprocess.Popen(command, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) as server:
            try:
                deadline = time.monotonic() + 300
                while not listens(socket):
                    if server.poll() is not None or time.monotonic() > deadline:
                        sys.exit("The server did not start:\n" + pathlib.Path(work, "log").read_text(encoding="utf-8")[-2000:])
                    time.sleep(0.1)
                if before:
                    run(before)
                    # The thread of that client still cleans up when the client is gone.
                    while "connection" in threads(server.pid):
                        assert time.monotonic() < deadline, "the thread of the first client does not end"
                        time.sleep(0.1)
                    subprocess.run(["vgdb", f"--pid={server.pid}", "zero"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True, timeout=60)
                run(statements)
            finally:
                server.terminate()
        files = sorted(pathlib.Path(work).glob("out-*"))
        if kept:
            for file in files:
                shutil.copy(file, f"{kept}{file.name.removeprefix('out')}")
        return total([file.read_text(encoding="utf-8") for file in files])


def measure(mysqld, client, keep=None):
    with tempfile.TemporaryDirectory() as work, concurrent.futures.ThreadPoolExecutor(2) as pool:
        ready = f"{work}/ready"
        # A slow shutdown leaves no purge behind, which each start would do and count.
        subprocess.run([mysqld, "--no-defaults", "--initialize-insecure", "--innodb-fast-shutdown=0", "--user=root", f"--datadir={ready}",
                        f"--log-error={work}/log"], check=True)
        runs = {"start": (["SELECT 1"],), "load": (LOAD,), **{name: (["USE b", *statements], LOAD) for name, statements in WORKLOADS.items()}}
        waiting = {name: pool.submit(count, mysqld, client, ready, *run, kept=keep and keep / f"callgrind.{name}") for name, run in runs.items()}
        counts = {name: one.result() for name, one in waiting.items()}
    served = {name: serving for name, (_, serving) in counts.items()}
    return {"start": sum(counts["start"]), **{name: served[name] - served["start"] for name in ("load", *WORKLOADS)}}


def judge(counts, budgets, tolerance):
    """-> ([(workload, count, budget, verdict)], whether one fails)."""
    table, bad = [], False
    for name in sorted({*counts, *budgets}):
        spent, budget = counts.get(name), budgets.get(name)
        if spent is None or budget is None:
            verdict = "not measured" if spent is None else "no budget"
        elif spent > budget * (1 + tolerance):
            verdict = "over budget"
        else:
            verdict = "ok, lower its budget" if spent < budget * (1 - tolerance) else "ok"
        bad |= not verdict.startswith("ok")
        table.append((name, spent, budget, verdict))
    return table, bad


def undeclared(budgets, base, messages):
    """The budgets above those of `base` that no Budget-Raise line of `messages` names."""
    named = set(re.findall(r"^Budget-Raise: (\S+ \S+ -> \d+)\s*$", messages, re.M))
    raised = [f"{name} {base.get(name, 'none')} -> {budget}" for name, budget in sorted(budgets.items()) if budget > base.get(name, 0)]
    return [entry for entry in raised if entry not in named]


def git(*args):
    return subprocess.run(["git", "-C", str(HERE), *args], check=True, capture_output=True, text=True).stdout


def check(counts, base):
    document = json.loads(BUDGET.read_text(encoding="utf-8"))
    table, bad = judge(json.loads(counts.read_text(encoding="utf-8")), document["workloads"], document["tolerance"])
    lines = ["| Workload | Instructions | Budget | |", "|---|---:|---:|---|"]
    lines += [f"| {name} | {spent or '-'} | {budget or '-'} | {verdict} |" for name, spent, budget, verdict in table]
    if base and git("ls-tree", base, "--", BUDGET.name):
        before = json.loads(git("show", f"{base}:./{BUDGET.name}"))
        raised = undeclared(document["workloads"], before["workloads"], git("log", "--format=%B", f"{base}..HEAD"))
        if document["tolerance"] > before["tolerance"]:
            raised.append(f"tolerance {before['tolerance']} -> {document['tolerance']}")
        lines += ["", *(f"Raised without a `Budget-Raise:` line: {entry}" for entry in raised)]
        bad |= bool(raised)
    print("\n".join(lines))
    return int(bad)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    p = sub.add_parser("measure")
    p.add_argument("mysqld", type=pathlib.Path)
    p.add_argument("--client", default="mysql")
    p.add_argument("--keep", type=pathlib.Path, metavar="DIR", help="a directory for the files of callgrind")
    p = sub.add_parser("check")
    p.add_argument("counts", type=pathlib.Path)
    p.add_argument("base", nargs="?")
    a = parser.parse_args()
    # The end by a signal removes the temporary directories as well.
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    if a.command == "check":
        return check(a.counts, a.base)
    print(json.dumps(measure(a.mysqld.resolve(), a.client, a.keep), indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
