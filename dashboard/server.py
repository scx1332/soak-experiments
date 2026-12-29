#!/usr/bin/env python3
"""The soak dashboard: accepts traces from running tests and shows whether every
machine reaches the same state. Standard library only. See README.md.

  server.py serve --data DIR --tokens FILE [--socket FILE | --port 8099]
  server.py new-token NAME      print a token and the line for the tokens file
"""

import argparse
import hashlib
import hmac
import json
import os
import re
import secrets
import socket
import sqlite3
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlsplit

NAME = re.compile(r"[A-Za-z0-9][A-Za-z0-9._-]{0,63}")
SHARE = re.compile(r"/share/([0-9a-f]{32})(?:/api/(test|history))?")
HEX = re.compile(r"(?:[0-9a-f]{2})*")
MAGIC = "# golemdb-soak-trace 1"
COLUMNS = ("input", "state_root", "index_root", "content")
WIDTHS = (16, 32, 32)  # bytes of input, state_root, index_root
RECORD = sum(WIDTHS)
MAX_BODY = 4 << 20
MAX_TRACE = 4 << 30
MAX_ROWS = 20_000  # of page counts in one request
MAX_GAP = 100_000  # blocks a trace may skip
IO = ("process", "read", "written")
STALE = 45  # seconds without data before a running test counts as silent
METRICS_EVERY = 10  # seconds between rows of a run in metrics.sqlite
META_EVERY = 5  # seconds between writes of a run's meta.json
POINTS = 240  # samples kept per run for the chart
HERE = Path(__file__).resolve().parent


class Refused(Exception):
    def __init__(self, status, message, **extra):
        super().__init__(message)
        self.status, self.body = status, {"error": message, **extra}


class Run:
    """One run of one machine: its trace file and what the panel needs of it.

    Roots are kept as fixed-size records indexed by block, 80 bytes each.
    """

    def __init__(self, folder: Path):
        self.folder = folder
        self.machine, _, started = folder.name.rpartition("@")
        self.started = int(started)
        self.header, self.content = {}, {}
        self.roots = bytearray()
        self.last, self.size = -1, 0
        self.recent = []
        self.saved = 0
        self.meta = {"summary": {}, "samples": [], "seen": 0}
        if (path := folder / "meta.json").exists():
            self.meta = json.loads(path.read_text())
        self.trace = folder / "trace.csv"
        if self.trace.exists():
            with self.trace.open("rb") as file:
                for line in file:
                    if line.endswith(b"\n"):
                        self.size += len(line)
                        self.line(line.decode("ascii").rstrip("\n"))
            if self.trace.stat().st_size != self.size:
                os.truncate(self.trace, self.size)

    def line(self, line):
        if line.startswith("#"):
            key, eq, value = line[2:].partition("=")
            if eq and " " not in key:
                self.header.setdefault(key, value)
            return
        if line.startswith("block,"):
            return
        cells = line.split(",")
        if len(cells) != 5 or not cells[0].isdecimal():
            raise ValueError(f"bad trace line: {line[:80]!r}")
        block, values = int(cells[0]), cells[1:4]
        if not self.last < block <= self.last + MAX_GAP:
            raise ValueError(f"block {block} after block {self.last}")
        record = b""
        for value, width in zip(values, WIDTHS):
            if value and (len(value) != 2 * width or not HEX.fullmatch(value)):
                raise ValueError(f"bad hash in block {block}")
            record += bytes.fromhex(value) or bytes(width)
        if len(cells[4]) > 64 or not HEX.fullmatch(cells[4]):
            raise ValueError(f"bad content hash in block {block}")
        self.roots += bytes((block - len(self.roots) // RECORD) * RECORD) + record
        if cells[4]:
            self.content[block] = cells[4]
        self.last = block

    def append(self, text, summary):
        # Checked on a copy first, so a bad chunk changes nothing.
        saved = (dict(self.header), dict(self.content), len(self.roots), self.last)
        try:
            if self.size == 0 and text and not text.startswith(MAGIC + "\n"):
                raise ValueError("not a golemdb-soak trace")
            for line in text.splitlines():
                self.line(line)
        except ValueError as error:
            self.header, self.content, length, self.last = saved
            del self.roots[length:]
            raise Refused(400, str(error)) from None
        if text:
            with self.trace.open("ab") as file:
                file.write(text.encode("ascii"))
            self.size += len(text)
        now = time.time()
        self.meta["seen"] = now
        ended = summary.get("status") != self.meta["summary"].get("status")
        if summary:
            self.meta["summary"] = summary
            self.add_io(summary.get("disk_io"))
        if text:
            self.sample([round(now, 1), max(self.last, 0)])
        if not ended and now - self.saved < META_EVERY:
            return
        self.saved = now
        tmp = self.folder / "meta.json.tmp"
        tmp.write_text(json.dumps(self.meta))
        tmp.replace(self.folder / "meta.json")

    def add_io(self, io):
        """Disk totals of the whole run: a process counts from its own start,
        so what earlier ones (before a resume) did is added."""
        if not (isinstance(io, dict) and all(type(io.get(k)) is int for k in IO)):
            return
        total = self.meta.setdefault("disk", {"process": None, "before": [0, 0], "now": [0, 0]})
        now = [io["read"], io["written"]]
        if io["process"] != total["process"]:
            total["before"] = [a + b for a, b in zip(total["before"], total["now"])]
        else:  # a restarted sender may begin a little lower
            now = [max(a, b) for a, b in zip(now, total["now"])]
        total["process"], total["now"] = io["process"], now

    def disk(self):
        total = self.meta.get("disk")
        return [a + b for a, b in zip(total["before"], total["now"])] if total else [None, None]

    def sample(self, point):
        """Evenly spaced points for the chart, however long the run: the step
        between them doubles when there are too many. The last is the newest."""
        self.recent = [p for p in self.recent if p[0] >= point[0] - 60] + [point]
        samples, step = self.meta["samples"], self.meta.setdefault("step", 2)
        if len(samples) > 1 and samples[-1][0] - samples[-2][0] < step:
            samples[-1] = point
        else:
            samples.append(point)
        if len(samples) > 2 * POINTS:
            self.meta["step"] = 2 * step
            samples[:] = samples[:-1:2] + samples[-1:]

    def record(self, block):
        if not 0 <= block <= self.last:
            return None
        return bytes(self.roots[block * RECORD : (block + 1) * RECORD])

    def values(self, block):
        """The block's column values as hex; empty where nothing is recorded."""
        record, out, at = self.record(block), {}, 0
        for name, width in zip(COLUMNS, WIDTHS):
            part = record[at : at + width] if record else b""
            out[name] = part.hex() if any(part) else ""
            at += width
        out["content"] = self.content.get(block, "")
        return out

    def view(self):
        summary, now = self.meta["summary"], time.time()
        status = summary.get("status", "running")
        if status == "running" and now - self.meta["seen"] > STALE:
            status = "silent"
        samples = self.meta["samples"]
        recent = self.recent
        rate = None
        if len(recent) > 1 and recent[-1][0] > recent[0][0]:
            rate = (recent[-1][1] - recent[0][1]) / (recent[-1][0] - recent[0][0])
        elapsed = samples[-1][0] - self.started / 1000 if samples else 0
        window = summary.get("latest_window") or {}
        database = summary.get("database") or {}
        return {
            "id": self.folder.name,
            "machine": self.machine,
            "started": self.started / 1000,
            "seen": self.meta["seen"],
            "status": status,
            "stop_reason": summary.get("stop_reason"),
            "error": summary.get("error"),
            "block": max(self.last, 0),
            "target": summary.get("max_commits"),
            "rate": rate if status == "running" else None,
            "average": self.last / elapsed if elapsed > 1 and self.last > 0 else None,
            "file_bytes": window.get("file_bytes"),
            "live": window.get("live"),
            "cpu_limit": summary.get("cpu_limit"),
            "cpu_used": summary.get("cpu_used"),
            "cpu_temp": summary.get("cpu_temp"),
            "disk_temp": summary.get("disk_temp"),
            "disk_read": self.disk()[0],
            "disk_written": self.disk()[1],
            "platform": self.header.get("platform", "?"),
            "golemdb": self.header.get("golemdb", "?"),
            "workload": self.header.get("workload", "?"),
            "seed": self.header.get("seed", "?"),
            "page_size": self.header.get("page_size", "?"),
            "pruning_window": self.header.get("pruning_window", "?"),
            "hash": database.get("hash"),
            "samples": thin([[t - self.started / 1000, b] for t, b in samples]),
        }


def thin(points):
    if len(points) <= POINTS:
        return points
    step = len(points) / POINTS
    return [points[int(i * step)] for i in range(POINTS)] + points[-1:]


class Pair:
    """The comparison of a run with the reference, continued as blocks arrive."""

    def __init__(self):
        self.next = 0
        self.compared = 0
        self.first = {}

    def advance(self, a: Run, b: Run):
        end = min(a.last, b.last) + 1
        if self.first.keys() >= set(COLUMNS[:3]):
            return
        while self.next < end:
            # Equal stretches in one step; block by block only where they differ.
            stop = min(end, self.next + 4096)
            x = a.roots[self.next * RECORD : stop * RECORD]
            if x == b.roots[self.next * RECORD : stop * RECORD]:
                empty = bytes(RECORD)
                self.compared += sum(
                    x[i : i + RECORD] != empty for i in range(0, len(x), RECORD)
                )
                self.next = stop
                continue
            for block in range(self.next, stop):
                p, q = a.values(block), b.values(block)
                if not (p["state_root"] and q["state_root"]):
                    continue
                self.compared += 1
                for name in COLUMNS[:3]:
                    if p[name] and q[name] and p[name] != q[name]:
                        self.first.setdefault(name, block)
            self.next = stop

    def view(self, a: Run, b: Run):
        if a.header.get("workload") != b.header.get("workload"):
            return {"comparable": False}
        self.advance(a, b)
        common = sorted(a.content.keys() & b.content.keys())
        first = dict(self.first)
        for block in common:
            if a.content[block] != b.content[block]:
                first["content"] = block
                break
        return {
            "comparable": True,
            "compared": self.compared,
            "last": self.next - 1,
            "contents": len(common),
            "first": first,
        }


class Metrics:
    """The history of every run in SQLite. It is only added to: removing a
    test's directory or changing the panel does not touch it."""

    RUN = ("platform", "golemdb", "workload", "seed", "page_size", "pruning_window", "hash")
    STATE = ("status", "stop_reason", "error", "block", "target", "seen")
    SAMPLE = ("block", "rate", "file_bytes", "live", "cpu_limit", "cpu_used")
    SAMPLE += ("cpu_temp", "disk_temp", "disk_read", "disk_written")
    ADDED = {"cpu_temp": "REAL", "disk_temp": "REAL", "disk_read": "INTEGER", "disk_written": "INTEGER"}
    HISTORY = ("cpu_used", "cpu_temp", "disk_temp", "disk_read", "disk_written")

    def __init__(self, path):
        self.db = sqlite3.connect(path, check_same_thread=False, isolation_level=None)
        self.db.executescript("""
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            CREATE TABLE IF NOT EXISTS runs (
                id INTEGER PRIMARY KEY,
                test TEXT NOT NULL, machine TEXT NOT NULL, started REAL NOT NULL,
                platform TEXT, golemdb TEXT, workload TEXT, seed TEXT,
                page_size TEXT, pruning_window TEXT, hash TEXT,
                status TEXT, stop_reason TEXT, error TEXT, block INTEGER, target INTEGER, seen REAL,
                reference TEXT, compared INTEGER, same_until INTEGER, contents_compared INTEGER,
                first_difference INTEGER, different TEXT,
                UNIQUE (test, machine, started)
            );
            CREATE TABLE IF NOT EXISTS samples (
                run INTEGER NOT NULL REFERENCES runs (id), time REAL NOT NULL,
                block INTEGER NOT NULL, rate REAL, file_bytes INTEGER, live INTEGER,
                cpu_limit REAL, cpu_used REAL, ahead INTEGER,
                PRIMARY KEY (run, time)
            ) WITHOUT ROWID;
            CREATE TABLE IF NOT EXISTS storage (
                run INTEGER NOT NULL REFERENCES runs (id), block INTEGER NOT NULL, part TEXT NOT NULL,
                since INTEGER, entries INTEGER, depth INTEGER, pages INTEGER NOT NULL,
                PRIMARY KEY (run, block, part)
            ) WITHOUT ROWID;
            CREATE TABLE IF NOT EXISTS shares (test TEXT PRIMARY KEY, uid TEXT NOT NULL UNIQUE);
        """)
        have = {row[1] for row in self.db.execute("PRAGMA table_info(samples)")}
        for name, kind in self.ADDED.items():
            if name not in have:
                self.db.execute(f"ALTER TABLE samples ADD COLUMN {name} {kind}")
        self.due = {}

    def share(self, test):
        """The random ID in the test's link that needs no login."""
        self.db.execute("INSERT OR IGNORE INTO shares VALUES (?, ?)", (test, secrets.token_hex(16)))
        return self.db.execute("SELECT uid FROM shares WHERE test = ?", (test,)).fetchone()[0]

    def shared(self, uid):
        row = self.db.execute("SELECT test FROM shares WHERE uid = ?", (uid,)).fetchone()
        return row and row[0]

    def save(self, test, view, reference):
        """Brings the run's own row up to date."""
        compare = view.get("compare") or {}
        first = compare.get("first") or {}
        differs = min(first, key=first.get) if first else None
        row = {k: view[k] for k in ("machine", "started") + self.RUN + self.STATE}
        row.update(
            test=test,
            reference=reference,
            compared=compare.get("compared"),
            same_until=first[differs] - 1 if first else compare.get("last"),
            contents_compared=compare.get("contents"),
            first_difference=first.get(differs),
            different=differs,
        )
        return self.upsert(row)

    def sample(self, run, test, view, ahead):
        self.add(run, view["seen"], ahead=ahead, **{k: view[k] for k in self.SAMPLE})
        self.due[test, view["id"]] = view["seen"] + METRICS_EVERY

    def upsert(self, row):
        names, keys = list(row), ("test", "machine", "started")
        self.db.execute(
            f"INSERT INTO runs ({', '.join(names)}) VALUES ({', '.join('?' * len(names))}) "
            f"ON CONFLICT ({', '.join(keys)}) DO UPDATE SET "
            + ", ".join(f"{n} = excluded.{n}" for n in names if n not in keys),
            [plain(row[n]) for n in names],
        )
        where = [row[k] for k in keys]
        return self.db.execute(
            "SELECT id FROM runs WHERE test = ? AND machine = ? AND started = ?", where
        ).fetchone()[0]

    def add(self, run, at, **values):
        self.db.execute(
            f"INSERT OR IGNORE INTO samples (run, time, {', '.join(values)}) "
            f"VALUES (?, ?{', ?' * len(values)})",
            [run, round(at, 1), *map(plain, values.values())],
        )

    def add_storage(self, run, rows):
        self.db.execute("BEGIN")
        try:
            self.db.executemany(
                "INSERT OR REPLACE INTO storage (run, block, part, since, entries, depth, pages) "
                "VALUES (?, ?, ?, ?, ?, ?, ?)",
                [(run, *row) for row in rows],
            )
        except sqlite3.Error:
            self.db.execute("ROLLBACK")
            raise
        self.db.execute("COMMIT")

    def storage(self, test, runs):
        """Compares the page counts of these runs at every block that at least
        two of them have, and returns the newest ones."""
        blocks, checks, first = {}, 0, None
        for run in runs:
            rows = self.db.execute(
                "SELECT block, part, since, entries, depth, pages FROM storage WHERE run = "
                "(SELECT id FROM runs WHERE test = ? AND machine = ? AND started = ?)",
                (test, run.machine, run.started / 1000),
            )
            for block, part, *values in rows:
                blocks.setdefault(block, {}).setdefault(part, {})[run.folder.name] = values
        latest, newest, tables = [], [], None
        for block in sorted(blocks):
            parts, compared, different = blocks[block], False, []
            for part, by_run in parts.items():
                values = list(by_run.values())
                # Pages written since different blocks say nothing.
                if len(values) < 2 or len({v[0] for v in values}) > 1:
                    continue
                compared = True
                if any(v != values[0] for v in values):
                    different.append(part)
            checks += compared
            if different and first is None:
                first = {"block": block, "parts": sorted(different)}
            entry = {"block": block, "compared": compared, "different": sorted(different), "parts": parts}
            newest = newest[-9:] + [entry]
            if compared:
                latest = latest[-9:] + [entry]
            if any(v[1] is not None for by_run in parts.values() for v in by_run.values()):
                if compared or tables is None or not tables["compared"]:
                    tables = entry
        last = latest[-1]["block"] if latest else None
        return {
            "runs": [run.folder.name for run in runs],
            "checks": checks,
            "last": last,
            "first": first,
            "latest": (latest or newest)[::-1],
            "tables": tables,
        }

    def history(self, test, minutes):
        """The runs' values over the last minutes before the newest sample (0:
        all), as means over up to POINTS equal steps of time."""
        runs = self.db.execute(
            "SELECT id, machine, started FROM runs WHERE test = ? ORDER BY started, machine", (test,)
        ).fetchall()
        ids = ", ".join(str(run[0]) for run in runs)
        first, last = self.db.execute(
            f"SELECT min(time), max(time) FROM samples WHERE run IN ({ids})"
        ).fetchone()
        if last is None:
            return {"from": 0, "to": 0, "runs": []}
        first = max(first, last - minutes * 60) if minutes else first
        step = max(METRICS_EVERY, (last - first) / POINTS)
        means = ", ".join(f"avg({name})" for name in self.HISTORY)
        out = []
        for run, machine, started in runs:
            rows = self.db.execute(
                f"SELECT avg(time), {means} FROM samples WHERE run = ? AND time >= ? "
                "GROUP BY CAST((time - ?) / ? AS INTEGER) ORDER BY 1",
                (run, first, first, step),
            ).fetchall()
            series = {
                name: [[round(row[0], 1), round(row[i], 1)] for row in rows if row[i] is not None]
                for i, name in enumerate(self.HISTORY, 1)
            }
            out.append({"id": f"{machine}@{round(started * 1000)}", "series": series})
        return {"from": first, "to": last, "step": step, "runs": out}

    def known(self, test, run):
        return self.db.execute(
            "SELECT 1 FROM runs WHERE test = ? AND machine = ? AND started = ?",
            (test, run.machine, run.started / 1000),
        ).fetchone()


def page_count(row):
    """Block, part, first block counted, entries, depth, pages."""
    if not (isinstance(row, list) and len(row) == 6 and isinstance(row[1], str) and NAME.fullmatch(row[1])):
        return False
    numbers, needed = (row[0], *row[2:]), (row[0], row[5])
    return None not in needed and all(n is None or (type(n) is int and 0 <= n < 1 << 63) for n in numbers)


def plain(value):
    """Senders choose some values: only what SQLite can hold is stored."""
    if isinstance(value, int) and not -(1 << 63) <= value < 1 << 63:
        return None
    return value if value is None or isinstance(value, (int, float)) else str(value)[:1000]


class Store:
    def __init__(self, root: Path):
        self.root, self.lock = root, threading.Lock()
        self.tests, self.pairs, self.storage = {}, {}, {}
        for folder in sorted(root.glob("*/*@*")):
            try:
                self.tests.setdefault(folder.parent.name, {})[folder.name] = Run(folder)
            except (ValueError, OSError) as error:
                print(f"skipping {folder}: {error}", file=sys.stderr)
        self.metrics = Metrics(root / "metrics.sqlite")
        # Runs from before there was a database: their chart is all that is left.
        for test, runs in self.tests.items():
            new = [run for run in runs.values() if not self.metrics.known(test, run)]
            for run in new:
                self.record(test, run)
                row = self.metrics.known(test, run) and self.metrics.db.execute(
                    "SELECT id FROM runs WHERE test = ? AND machine = ? AND started = ?",
                    (test, run.machine, run.started / 1000),
                ).fetchone()[0]
                for at, block in run.meta["samples"]:
                    self.metrics.add(row, at, block=block)

    def compared(self, test):
        """The runs in order and their views; the first is the reference."""
        runs = sorted(self.tests[test].values(), key=lambda r: (r.started, r.machine))
        views = [run.view() for run in runs]
        for run, view in zip(runs[1:], views[1:]):
            pair = self.pairs.setdefault((test, run.folder.name), Pair())
            view["compare"] = pair.view(runs[0], run)
        return runs, views

    def record(self, test, run):
        runs, views = self.compared(test)
        own = None
        for view in views:  # all of them: this run's blocks may complete a comparison
            reference = None if view is views[0] else views[0]["machine"]
            row = self.metrics.save(test, view, reference)
            if view["id"] == run.folder.name:
                self.metrics.sample(row, test, view, self.ahead(test, run))
                own = row
        return own

    def page_counts(self, test):
        """Only runs with the settings of the first one lay out their file alike."""
        if test not in self.storage:
            runs = sorted(self.tests[test].values(), key=lambda r: (r.started, r.machine))
            keys = ("workload", "golemdb", "page_size", "pruning_window")
            settings = [[run.header.get(k) for k in keys] for run in runs]
            alike = [run for run, own in zip(runs, settings) if own == settings[0]]
            self.storage[test] = self.metrics.storage(test, alike)
        return self.storage[test]

    def ahead(self, test, run):
        """Blocks between this run and the slowest machine of the test. It is
        waited for without an end, also if it failed, stopped or went silent:
        blocks nobody compares are of no use. Only the newest run of a machine
        counts, and only runs of the same workload."""
        newest = {}
        for r in sorted(self.tests[test].values(), key=lambda r: r.started):
            if r.header.get("workload") == run.header.get("workload"):
                newest[r.machine] = max(r.last, 0)
        return max(run.last, 0) - min(newest.values(), default=max(run.last, 0))

    def ingest(self, machine, body):
        test, started, offset = (body.get(k) for k in ("test", "started", "offset"))
        text, summary = body.get("trace", ""), body.get("summary") or {}
        if not (isinstance(test, str) and NAME.fullmatch(test)):
            raise Refused(400, "bad `test` name")
        if not (type(started) is int and 0 < started < 1 << 45 and type(offset) is int):
            raise Refused(400, "`started` and `offset` must be integers")
        if not (isinstance(text, str) and text.isascii() and isinstance(summary, dict)):
            raise Refused(400, "bad `trace` or `summary`")
        storage = body.get("storage") or []
        if not (isinstance(storage, list) and len(storage) <= MAX_ROWS and all(map(page_count, storage))):
            raise Refused(400, "bad `storage`")
        if text and not text.endswith("\n"):
            raise Refused(400, "`trace` must hold whole lines")
        with self.lock:
            runs = self.tests.setdefault(test, {})
            name = f"{machine}@{started}"
            if name not in runs:
                folder = self.root / test / name
                folder.mkdir(parents=True, exist_ok=True)
                runs[name] = Run(folder)
            run = runs[name]
            if offset != run.size:
                raise Refused(409, "send from `offset`", offset=run.size, block=run.last)
            if run.size + len(text) > MAX_TRACE:
                raise Refused(413, "the trace is too large")
            before, known = run.meta["summary"].get("status"), bool(run.header)
            run.append(text, summary)
            if run.header and not known:
                self.storage.pop(test, None)
            due = self.metrics.due.get((test, name), 0)
            if run.header and (time.time() >= due or summary.get("status", before) != before):
                try:
                    self.record(test, run)
                except sqlite3.Error as error:  # the comparison goes on without it
                    print(f"metrics: {error}", file=sys.stderr, flush=True)
            stored = False
            if run.header and storage:
                try:
                    self.metrics.add_storage(self.record(test, run), storage)
                    self.storage.pop(test, None)
                    stored = True
                except sqlite3.Error as error:  # it is sent again
                    print(f"page counts: {error}", file=sys.stderr, flush=True)
            return {"offset": run.size, "block": run.last, "ahead": self.ahead(test, run), "storage": stored}

    def history(self, name, minutes):
        if not (minutes.isdecimal() and len(minutes) < 8):
            raise Refused(400, "bad `minutes`")
        with self.lock:
            if not self.tests.get(name):
                raise Refused(404, "no such test")
            return self.metrics.history(name, int(minutes))

    def names(self):
        with self.lock:
            tests = [
                {
                    "name": name,
                    "uid": self.metrics.share(name),
                    "started": max(r.started for r in runs.values()) / 1000,
                    "running": any(r.view()["status"] == "running" for r in runs.values()),
                }
                for name, runs in self.tests.items()
                if runs
            ]
        return sorted(tests, key=lambda t: -t["started"])

    def shared(self, uid):
        with self.lock:
            name = self.metrics.shared(uid)
            if not self.tests.get(name):
                raise Refused(404, "no such test")
            return name

    def test(self, name):
        with self.lock:
            if not self.tests.get(name):
                raise Refused(404, "no such test")
            runs, views = self.compared(name)
            compared = [
                (r, v["compare"]) for r, v in zip(runs[1:], views[1:]) if v["compare"]["comparable"]
            ]
            blocks = []
            if compared:
                bad = [b for _, c in compared for b in c["first"].values()]
                last = min(c["last"] for _, c in compared)
                end = min(bad) + 2 if bad else last
                for block in range(end, max(end - 10, -1), -1):
                    rows = [r.values(block) for r in runs]
                    blocks.append({"block": block, "runs": rows})
            storage = self.page_counts(name)
            return {"name": name, "now": time.time(), "runs": views, "blocks": blocks, "storage": storage}


def load_tokens(path):
    tokens = {}
    for line in Path(path).read_text().splitlines():
        if line.strip() and not line.startswith("#"):
            name, digest = line.split()
            if not (NAME.fullmatch(name) and re.fullmatch(r"[0-9a-f]{64}", digest)):
                raise SystemExit(f"bad line in {path}")
            tokens[name] = digest
    return tokens


class Handler(BaseHTTPRequestHandler):
    server_version, sys_version = "soak-dashboard", ""
    timeout = 60
    store = tokens = None

    def do_GET(self):
        url = urlsplit(self.path)
        if url.path == "/":
            return self.page()
        if match := SHARE.fullmatch(url.path):
            return self.do_share(*match.groups(), url)
        self.answer(lambda: self.read(url))

    def page(self):
        self.reply(200, (HERE / "index.html").read_bytes(), "text/html; charset=utf-8")

    def do_share(self, uid, what, url):
        """One test for anyone who has its link: nginx asks for no login here,
        so nothing may be shown that does not belong to this test."""
        try:
            name = self.store.shared(uid)
        except Refused as refused:
            return self.reply(refused.status, b"This link is not valid.\n", "text/plain; charset=utf-8")
        if what is None:
            return self.page()
        if what == "history":
            minutes = parse_qs(url.query).get("minutes", ["0"])[0]
            return self.answer(lambda: self.store.history(name, minutes))
        test = self.store.test(name)
        for run in test["runs"]:
            run["error"] = None  # can hold paths of the machine
        self.answer(lambda: test)

    def read(self, url):
        if url.path == "/api/tests":
            return self.store.names()
        if url.path == "/api/test":
            return self.store.test(parse_qs(url.query).get("name", [""])[0])
        if url.path == "/api/history":
            query = parse_qs(url.query)
            return self.store.history(query.get("name", [""])[0], query.get("minutes", ["0"])[0])
        raise Refused(404, "not found")

    def do_POST(self):
        self.answer(self.write)

    def write(self):
        if self.path != "/ingest":
            raise Refused(404, "not found")
        machine = self.machine()
        length = self.headers.get("Content-Length", "")
        if not length.isdecimal() or int(length) > MAX_BODY:
            raise Refused(413, f"send at most {MAX_BODY} bytes, with a Content-Length")
        try:
            body = json.loads(self.rfile.read(int(length)))
        except ValueError:
            raise Refused(400, "not JSON") from None
        if not isinstance(body, dict):
            raise Refused(400, "not a JSON object")
        return self.store.ingest(machine, body)

    def machine(self):
        """The machine the token belongs to: a sender cannot choose its name."""
        scheme, _, token = self.headers.get("Authorization", "").partition(" ")
        digest = hashlib.sha256(token.encode()).hexdigest()
        found = None
        for name, expected in self.tokens.items():
            if hmac.compare_digest(digest, expected):
                found = name
        if scheme != "Bearer" or found is None:
            self.close_connection = True
            raise Refused(401, "a valid token is needed")
        return found

    def answer(self, action):
        try:
            status, body = 200, action()
        except Refused as refused:
            status, body = refused.status, refused.body
            if status in (401, 404, 413):
                self.close_connection = True
        self.reply(status, json.dumps(body).encode(), "application/json")

    def reply(self, status, body, kind):
        self.send_response(status)
        self.send_header("Content-Type", kind)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        if self.close_connection:
            self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass


class SocketServer(ThreadingHTTPServer):
    """Listens on a socket file, so that the container needs no network."""

    address_family = socket.AF_UNIX

    def server_bind(self):
        Path(self.server_address).unlink(missing_ok=True)
        self.socket.bind(self.server_address)
        os.chmod(self.server_address, 0o660)  # its directory decides the group
        self.server_name, self.server_port = "dashboard", 0


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    commands = parser.add_subparsers(dest="command", required=True)
    serve = commands.add_parser("serve")
    serve.add_argument("--data", type=Path, required=True)
    serve.add_argument("--tokens", required=True)
    serve.add_argument("--port", type=int, default=8099)
    serve.add_argument("--socket", help="listen on this socket file instead of a port")
    commands.add_parser("new-token").add_argument("name")
    args = parser.parse_args()
    if args.command == "new-token":
        if not NAME.fullmatch(args.name):
            raise SystemExit("bad name")
        token = secrets.token_urlsafe(32)
        print(token)
        print(args.name, hashlib.sha256(token.encode()).hexdigest())
        return
    args.data.mkdir(parents=True, exist_ok=True)
    Handler.tokens, Handler.store = load_tokens(args.tokens), Store(args.data)
    if args.socket:
        server = SocketServer(args.socket, Handler)
    else:
        server = ThreadingHTTPServer(("127.0.0.1", args.port), Handler)
    print(f"listening on {args.socket or f'127.0.0.1:{args.port}'}", flush=True)
    server.serve_forever()


if __name__ == "__main__":
    main()
