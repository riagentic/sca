#!/usr/bin/env python3
"""Unpack a .sca archive by following src/recipe/layout.txt, without sca.

Usage: unpack-by-recipe.py ARCHIVE OUTPUT_DIR [DELTA_REFERENCE]

It checks the recipe against the Rust code; CI runs it on fresh archives.
Calls these commands for the formats an archive uses: zstd, brotli, and
unzpaq (build it from scripts/unzpaq.cpp, around the original libzpaq).
For archives you made: names are not checked.
"""
import lzma
import os
import struct
import subprocess
import sys


def run(*command):
    return lambda data: subprocess.run(
        command, input=data, stdout=subprocess.PIPE, check=True).stdout


UNPACK = {0: bytes, 1: run("zstd", "-dcq"), 2: lzma.decompress,
          3: run("brotli", "-dc"), 4: run("unzpaq")}


class Reader:
    def __init__(self, data):
        self.data, self.pos = data, 0

    def take(self, n):
        self.pos += n
        return self.data[self.pos - n:self.pos]

    def num(self):
        v = shift = 0
        while True:
            b = self.take(1)[0]
            v, shift = v | (b & 127) << shift, shift + 7
            if b < 128:
                return v

    def step(self, previous):
        v = self.num()
        return previous + (v >> 1 ^ -(v & 1))

    def str(self):
        return self.take(self.num())

    def items(self, read):
        return [read() for _ in range(self.num())]


def patch(ops, ref):
    r, out, end = Reader(ops), b"", 0
    while r.pos < len(ops):
        if r.take(1)[0]:
            out += r.str()
        else:
            start = r.step(end)
            end = start + r.num()
            out += ref[start:end]
    return out


def undo_columns(blob):
    magic, delim, last, rows, cols = struct.unpack_from("<4scBII", blob)
    assert magic == b"SCT1"
    r = Reader(blob)
    r.pos = 14
    table = [[r.take(*struct.unpack("<I", r.take(4))) for _ in range(rows)] for _ in range(cols)]
    return b"\n".join(delim.join(row) for row in zip(*table)) + b"\n" * last


def main(path, out, reference=None):
    with open(path, "rb") as f:
        r = Reader(f.read())
    assert r.take(5) == b"SCA1\1"
    flags = r.take(1)[0]
    r.num()
    size = r.num()
    if flags & 4:
        r.num()
    packed = r.take(size)
    r.take(16)
    data, r = r, Reader(UNPACK[1](packed) if flags & 4 else packed)

    base = []
    if flags & 2:
        r.str()
        for name, _, _ in r.items(lambda: (r.str(), r.num(), r.take(16))):
            whole = os.path.isfile(reference)
            with open(reference if whole else os.path.join(reference, os.fsdecode(name)), "rb") as f:
                base.append(f.read())

    mtime = index = 0

    def file():
        nonlocal mtime, index
        name, kind = os.fsdecode(r.str()), r.take(1)[0]
        r.num()
        mtime = r.step(mtime)
        ids = []
        if kind != 1:
            r.take(8)
            for _ in range(r.num()):
                ids.append(r.step(index))
                index = ids[-1] + 1
        return name, kind, ids

    files = r.items(file)
    part = end = 0

    def chunk():
        nonlocal part, end
        size, kind = r.num(), r.take(1)[0]
        start = dlen = rlen = old = off = 0
        if kind != 1:
            previous, part = part, r.step(part)
            start = r.step(end if part == previous else 0)
            dlen = size
        if kind == 2:
            dlen, rlen = r.num(), r.num()
        end = start + dlen if kind != 1 else end
        if kind:
            old, off = r.num(), r.num()
        return size, kind, part, start, dlen, rlen, old, off

    chunks = r.items(chunk)

    def unpack():
        size, packed, method, columns = r.num(), r.num(), r.take(1)[0], r.take(1)[0]
        if columns:
            r.num()
        blob = UNPACK[method](data.take(packed))
        blob = undo_columns(blob) if columns else blob
        assert len(blob) == size
        return blob

    parts = r.items(unpack)
    assert r.pos == len(r.data)

    def content(size, kind, part, start, dlen, rlen, old, off):
        if kind == 1:
            return base[old][off:off + size]
        blob = parts[part][start:start + dlen]
        return patch(blob, base[old][off:off + rlen]) if kind else blob

    for name, kind, ids in sorted(files, key=lambda f: f[1] != 1):
        dest = os.path.join(out, name)
        os.makedirs(dest if kind == 1 else os.path.dirname(dest), exist_ok=True)
        body = b"".join(content(*chunks[i]) for i in ids)
        if kind == 0:
            with open(dest, "wb") as f:
                f.write(body)
        elif kind == 2:
            os.symlink(body, dest)


if __name__ == "__main__":
    main(*sys.argv[1:])
