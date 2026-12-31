#!/usr/bin/env python3
"""Writes the letters that the character set `filename` has a short form for: crates/strings/src/filename.bin.

Usage: filename_table.py MYSQL_SOURCE_DIR OUTPUT
MySQL has them in both directions in strings/ctype-utf8.cc; one is the inverse of the other but for U+1FF4, which is read in
its short form and not written so. That is checked here.
"""
import pathlib
import re
import struct
import sys


def array(text, name):
    """The numbers of one C array."""
    body = re.search(rf"\b{name}\[[^]]*\] = {{(.*?)}};", text, re.DOTALL)
    assert body, name
    return [int(n, 16) for n in re.findall(r"0x[0-9A-Fa-f]+", re.sub(r"/\*.*?\*/", "", body[1]))]


def main():
    """Reads the source and writes the table."""
    source, output = sys.argv[1:]
    text = pathlib.Path(source, "strings/ctype-utf8.cc").read_text(encoding="latin-1")
    to_uni = array(text, "touni")
    from_uni = {}
    for name in re.findall(r"uint16_t (uni_[0-9A-F]{4}_[0-9A-F]{4})\[", text):
        # The first name is wrong in the source: the table begins at 0x00C0.
        first = 0xC0 if name == "uni_0C00_05FF" else int(name[4:8], 16)
        from_uni.update({first + i: code for i, code in enumerate(array(text, name)) if code})
    assert from_uni == {wc: code for code, wc in enumerate(to_uni) if wc not in (0, 0x1FF4)}
    pathlib.Path(output).write_bytes(struct.pack(f"<{len(to_uni)}H", *to_uni))


main()
