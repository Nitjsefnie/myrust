#!/usr/bin/env python3
"""Compares what crates/parser refuses with what MySQL refuses, on every statement of MySQL's own test suite.

Usage: compare_syntax.py MYSQL_TEST_DIR CACHE_DIR RUST_PROGRAM [SHOWN]
MySQL listens at 127.0.0.1:33970 (MYSQL_HOST, MYRUST_MYSQL_PORT; root without a password). RUST_PROGRAM is the built example
`syntax` of the crate. A statement is only prepared (COM_STMT_PREPARE), so nothing is executed: the server parses it,
then resolves it or says that it cannot be prepared. Its answers are kept in CACHE_DIR/answers.pickle, by statement.
Every error the crate reports must be MySQL's, and every error 1064 of MySQL's must be the crate's. SHOWN is how many
differences are printed.
"""
import collections
import multiprocessing
import os
import pathlib
import pickle
import re
import socket
import struct
import subprocess
import sys

COMMANDS = set("""connection query connect sleep inc dec source disconnect let echo expr while end save_master_pos
sync_with_master sync_slave_with_master error send reap dirty_close replace_result replace_column ping eval
enable_query_log disable_query_log enable_result_log disable_result_log enable_connect_log disable_connect_log
wait_for_slave_to_stop enable_warnings disable_warnings enable_info disable_info enable_session_track_info
disable_session_track_info enable_metadata disable_metadata enable_async_client disable_async_client exec execw
exec_in_background delimiter disable_abort_on_error enable_abort_on_error vertical_results horizontal_results
query_vertical query_horizontal sorted_result partially_sorted_result lowercase_result skip_if_hypergraph start_timer
end_timer character_set disable_ps_protocol enable_ps_protocol if disable_testcase enable_testcase replace_regex
replace_numeric_round remove_file file_exists write_file copy_file perl die assert exit skip chmod append_file cat_file
diff_files send_quit change_user mkdir rmdir force-rmdir force-cpdir list_files list_files_write_file
list_files_append_file send_shutdown shutdown_server result_format move_file remove_files_wildcard copy_files_wildcard
send_eval output reset_connection query_attributes select_db""".split())
# These have a statement behind them.
WRAPPERS = {"query", "eval", "send", "send_eval", "query_vertical", "query_horizontal"}
WITH_BODY = {"write_file", "append_file", "perl"}
# Errors that only the grammar's actions raise come from the crate too; what a later step raises is not compared.
PARSE_ERROR = 1064


def piece_end(text, at, delimiter):
    """Where the delimiter stands, outside of quotes."""
    stops = re.compile(rb"['\"`]|" + re.escape(delimiter))
    while found := stops.search(text, at):
        if found.group() not in (b"'", b'"', b"`") or found.group() == delimiter:
            return found.start()
        at = text.find(found.group(), found.end()) + 1
        if not at:
            break
    return len(text)


def pieces(text):
    """What mysqltest reads as one command each, without comments."""
    delimiter = b";"
    at, end = 0, len(text)
    while at < end:
        blank = re.compile(rb"\s+").match(text, at)
        if blank:
            at = blank.end()
            continue
        if text[at:at + 1] in b"{}":
            at += 1
            continue
        if text[at:at + 1] == b"#" or text[at:at + 2] == b"--":
            line_end = text.find(b"\n", at)
            line_end = end if line_end < 0 else line_end
            piece = text[at + 2:line_end].strip() if text[at:at + 1] == b"-" else b""
            at = line_end + 1
        else:
            condition = re.match(rb"(?:if|while)\b\s*\(", text[at:at + 40])
            stop = piece_end(text, at, b"{" if condition else delimiter)
            piece = text[at:stop].strip()
            at = stop + (len(delimiter) if text.startswith(delimiter, stop) else 1)
        word = re.split(rb"[^\w-]", piece, maxsplit=1)[0].decode("latin1").lower()
        if word == "delimiter":
            delimiter = piece[9:].strip() or delimiter
        elif word in WITH_BODY:
            rest = piece[len(word):].split()
            mark = b"EOF" if len(rest) < (1 if word == "perl" else 2) else rest[-1]
            found = re.compile(rb"^" + re.escape(mark) + rb"\s*$", re.M).search(text, at)
            at = found.end() if found else at
        yield word, piece


def statements(directory):
    """Every statement in the test files, once."""
    found = {}
    for path in sorted(pathlib.Path(directory).rglob("*")):
        if path.suffix not in (".test", ".inc") or not path.is_file():
            continue
        for word, piece in pieces(path.read_bytes().replace(b"\r\n", b"\n")):
            if word in WRAPPERS:
                piece = piece[len(word):].strip()
            elif word in COMMANDS:
                continue
            # The server takes this off the text of a command.
            piece = piece.strip(b"; \t\n\r\f\v")
            if piece and b"\0" not in piece and len(piece) < 1 << 16:
                found[piece] = None
    return list(found)


class Connection:
    """As much of the client's side of the protocol as is needed to prepare a text."""

    def __init__(self):
        port = os.environ.get("MYRUST_MYSQL_PORT") or os.environ.get("MYSQL_PORT", "33970")
        where = os.environ.get("MYSQL_HOST", "127.0.0.1"), int(port)
        self.socket = socket.create_connection(where)
        self.socket.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        self.file = self.socket.makefile("rb")
        self.packet()
        # LONG_PASSWORD, PROTOCOL_41, TRANSACTIONS, SECURE_CONNECTION, PLUGIN_AUTH; utf8mb4.
        self.send(struct.pack("<IIB23x", 0x1 | 0x200 | 0x2000 | 0x8000 | 0x80000, 1 << 24, 255) + b"root\0\0caching_sha2_password\0", 1)
        while self.packet()[0] != 0:
            pass
        self.query("create database if not exists parser")
        self.query("use parser")
        self.query("set sql_mode='', autocommit=1")

    def send(self, data, number=0):
        """One packet."""
        self.socket.sendall(struct.pack("<I", len(data))[:3] + bytes([number]) + data)

    def packet(self):
        """The next packet."""
        head = self.file.read(4)
        if len(head) < 4:
            raise ConnectionError("the server has gone")
        return self.file.read(int.from_bytes(head[:3], "little"))

    def until_eof(self):
        """The packets up to the next EOF packet."""
        rows = []
        while (packet := self.packet())[0] != 0xfe or len(packet) > 8:
            rows.append(packet)
        return rows

    def query(self, text):
        """The rows of a query, not taken apart."""
        self.send(b"\x03" + text.encode())
        first = self.packet()
        if first[0] in (0, 0xff):
            return []
        self.until_eof()
        return self.until_eof()

    def prepare(self, text):
        """`(error number, message)`, 0 for none, and the messages of warnings."""
        self.send(b"\x16" + text)
        first = self.packet()
        if first[0] == 0xff:
            return int.from_bytes(first[1:3], "little"), first[9:], []
        statement, columns, parameters, _, warnings = struct.unpack("<IHHBH", first[1:12])
        for count in (parameters, columns):
            if count:
                self.until_eof()
        rows = self.query("show warnings") if warnings else []
        self.send(b"\x19" + struct.pack("<I", statement))
        return 0, b"", rows


def ask(some):
    """MySQL's answers to some statements."""
    connection = Connection()
    answers = []
    for statement in some:
        try:
            answers.append(connection.prepare(statement))
        except ConnectionError:
            answers.append((-1, b"", []))
            connection = Connection()
    return answers


def unescaped(match):
    """The byte that an escape of the example program stands for."""
    escape: bytes = match[1]
    if len(escape) > 1:
        return bytes([int(escape[1:], 16)])
    return {b"n": b"\n", b"r": b"\r", b"t": b"\t"}.get(escape, escape)


def ours(program, all_of_them, cache):
    """The crate's answers: `(error number, message)`."""
    path = cache / "statements.nul"
    path.write_bytes(b"\0".join(b"0\t" + s for s in all_of_them))
    out = subprocess.run([program, path, "prepare"], check=True, stdout=subprocess.PIPE).stdout
    for line in out.splitlines():
        text = re.sub(rb"\\(x..|.)", unescaped, line)
        yield (0, b"") if text.startswith(b"ok") else (int(text.split(b" ", 1)[0]), text.split(b" ", 1)[1])


def main():
    """Asks both and counts."""
    directory, cache, program = sys.argv[1], pathlib.Path(sys.argv[2]), sys.argv[3]
    shown = int(sys.argv[4]) if len(sys.argv) > 4 else 20
    all_of_them = statements(directory)
    kept = cache / "answers.pickle"
    answers = pickle.loads(kept.read_bytes()) if kept.exists() else {}
    new = [s for s in all_of_them if s not in answers]
    if new:
        parts = [new[i:i + 2000] for i in range(0, len(new), 2000)]
        with multiprocessing.Pool(6) as pool:
            for part, some in zip(parts, pool.imap(ask, parts)):
                answers.update(zip(part, some))
        kept.write_bytes(pickle.dumps(answers))
    counts = collections.Counter()
    others = collections.Counter()
    for statement, own in zip(all_of_them, ours(program, all_of_them, cache), strict=True):
        code, message, _ = answers[statement]
        if own == (code, message) or own[0] == 0 and code != PARSE_ERROR:
            counts["same" if own[0] == code else "resolver's"] += 1
            others[code] += own[0] == 0 != code
            continue
        kind = f"MySQL {code or 'ok'}, here {own[0] or 'ok'}"
        counts[kind] += 1
        if counts[kind] <= shown:
            print(f"{kind}: {statement[:200]!r}\n    MySQL: {message[:300]!r}\n    here:  {own[1][:300]!r}")
    print(f"{len(all_of_them)} statements:", ", ".join(f"{n} {kind}" for kind, n in counts.most_common()))
    print("errors not raised by the parser:", ", ".join(f"{code} {n}" for code, n in others.most_common(60) if n))


if __name__ == "__main__":
    main()
