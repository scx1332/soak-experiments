#!/usr/bin/env python3
"""Compares golemdb's MDBX files byte by byte. Standard library only.

  dbfile.py fingerprint mdbx.dat [--pages FILE]   hashes of a closed database
  dbfile.py diff A B                              which bytes differ, and what they are

Three byte ranges of a file are not data and can differ between any two runs:
- the random database ID and the machine's boot ID in the three meta pages;
- padding: MDBX does not clear the first 20 bytes of the last page of a large
  value, so if the value ends within them, the rest is leftover memory;
- the gap between the index and the entries of a tree page: free space, where
  MDBX leaves memory addresses it used while the page was in memory.
`data` in the output is the hash of the meta pages and all pages in use with
exactly these set to zero. Free pages hold no data, and can hold such padding
from before they were freed: they are counted separately.
For the format of mdbx-sys 14.4.0 (MDBX 0.14), little-endian.
"""

import argparse
import hashlib
import mmap
import struct
import sys

HEADER = 20
BRANCH, LEAF, LARGE = 1, 2, 4
NONE = 0xFFFFFFFF
META = HEADER  # a meta page's body
TREES = {"gc": META + 40, "main": META + 88}


class File:
    def __init__(self, path):
        with open(path, "rb") as file:
            self.data = mmap.mmap(file.fileno(), 0, access=mmap.ACCESS_READ)
        # The page size is the distance to the second meta page.
        magic = self.data[META : META + 8]
        self.ps = next(p for p in (1 << i for i in range(8, 17)) if self.data[p + META : p + META + 8] == magic)
        self.count = len(self.data) // self.ps
        self.use, self.pad = {}, {}  # page: what it is; page: (from, to) of padding
        txnids = [struct.unpack_from("<Q", self.data, i * self.ps + META + 8)[0] for i in range(3)]
        self.txnid = max(txnids)
        base = txnids.index(self.txnid) * self.ps
        self.tables = {}
        for name, offset in TREES.items():
            self.tree(struct.unpack_from("<I", self.data, base + offset + 8)[0], name)
        for name, root in self.tables.items():
            self.tree(root, name)

    def tree(self, root, name):
        stack = [root]
        while stack:
            page = stack.pop()
            if page == NONE:
                continue
            at = page * self.ps
            _, _, flags, lower, upper, number = struct.unpack_from("<QHHHHI", self.data, at)
            if number != page or not flags & (BRANCH | LEAF) or page in self.use:
                raise SystemExit(f"cannot read page {page} of {name}: is the database closed and of this format?")
            self.use[page] = name
            self.pad[page] = (HEADER + lower, HEADER + upper)
            for i in range(lower // 2):
                node = at + HEADER + struct.unpack_from("<H", self.data, at + HEADER + 2 * i)[0]
                size, kind, _, key = struct.unpack_from("<IBBH", self.data, node)
                value = node + 8 + key
                if flags & BRANCH:
                    stack.append(size)
                elif kind & 1:
                    self.large(struct.unpack_from("<I", self.data, value)[0], size, name)
                elif kind & 2:
                    self.tables[self.data[node + 8 : value].decode()] = struct.unpack_from("<I", self.data, value + 8)[0]

    def large(self, first, size, name):
        pages = (HEADER + size + self.ps - 1) // self.ps
        for i in range(pages):
            self.use[first + i] = f"{name}, large value"
        end = HEADER + size - (pages - 1) * self.ps  # in the last page
        if pages > 1 and end < HEADER:
            self.pad[first + pages - 1] = (end, HEADER)

    def ids(self):
        """The two ID fields of the meta pages, found by what they hold."""
        return (META + 208, META + 224), (META + 192, META + 208)

    def page(self, number):
        return self.data[number * self.ps : (number + 1) * self.ps]

    def clean(self, number):
        page = self.page(number)
        spans = self.ids() if number < 3 else [self.pad[number]] if number in self.pad else []
        for start, end in spans:
            page = page[:start] + bytes(end - start) + page[end:]
        return page

    def kind(self, number):
        return "meta" if number < 3 else self.use.get(number, "free")


def ranges(p, q):
    at = [i for i in range(len(p)) if p[i] != q[i]]
    return at[0], at[-1] + 1


def diff(a, b):
    a, b = File(a), File(b)
    print(f"sizes {len(a.data)} {len(b.data)}, page size {a.ps} {b.ps}, transaction {a.txnid} {b.txnid}, pages in use {len(a.use)} {len(b.use)}")
    if a.ps != b.ps or a.count != b.count:
        raise SystemExit("different layout")
    raw, real, free = 0, [], 0
    for n in range(a.count):
        if a.page(n) != b.page(n):
            raw += 1
            p, q = a.clean(n), b.clean(n)
            if p != q and a.kind(n) == b.kind(n) == "free":
                free += 1
            elif p != q:
                real.append((n, a.kind(n), b.kind(n), *ranges(p, q)))
    print(f"{raw} of {a.count} pages differ; {len(real)} of them in their data, {free} are free pages, the rest in IDs and unused space")
    for row in real[:20]:
        print("  page {} ({} / {}): bytes {} to {}".format(*row))
    print("SAME DATA" if not real else "DIFFERENT")
    return bool(real)


def fingerprint(path, pages):
    file = File(path)
    raw, data, free = hashlib.sha256(file.data), hashlib.sha256(), hashlib.sha256()
    out = open(pages, "w") if pages else None
    for n in range(file.count):
        page = file.clean(n)
        (free if file.kind(n) == "free" else data).update(page)
        if out:
            print(n, hashlib.sha256(page).hexdigest()[:16], file.kind(n), file=out)
    print(f"size {len(file.data)}\npage_size {file.ps}\ntransaction {file.txnid}\npages_in_use {len(file.use)}")
    print(f"raw {raw.hexdigest()}\nfree {free.hexdigest()}\ndata {data.hexdigest()}")


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    commands = parser.add_subparsers(dest="command", required=True)
    one = commands.add_parser("fingerprint")
    one.add_argument("file")
    one.add_argument("--pages", help="write a hash per page to this file")
    two = commands.add_parser("diff")
    two.add_argument("a")
    two.add_argument("b")
    args = parser.parse_args()
    if args.command == "diff":
        sys.exit(diff(args.a, args.b))
    fingerprint(args.file, args.pages)


if __name__ == "__main__":
    main()
