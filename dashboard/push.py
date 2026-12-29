#!/usr/bin/env python3
"""Sends a golemdb-soak run to the dashboard while it runs. Reads its --out
directory only; the test does not depend on it. Standard library only.

  push.py --url https://HOST --token-file FILE --test NAME --out DIR

With --cgroup it also keeps this machine at the pace of the slowest one, from
outside the test: the server answers how many blocks this run is ahead, and
the CPU time the cgroup may use follows from that.

Ends when the run has ended and everything is sent. Can be stopped and
started again at any time: the server says where to continue.
"""

import argparse
import json
import os
import signal
import time
import urllib.error
import urllib.request
from pathlib import Path

CHUNK = 1 << 20
HWMON = Path("/sys/class/hwmon")
CPU_SENSORS = ("cpu_thermal", "coretemp", "k10temp", "zenpower")
PERIOD = 100_000  # microseconds; the kernel hands out CPU time per period


class Throttle:
    """Limits a cgroup's CPU time, in % of one core. 100 means no limit.

    The slowest run is 0 blocks ahead, so its limit rises to 100 and stays
    there. A faster one settles at the limit that keeps it TARGET ahead. At
    `most` blocks ahead it is frozen until the slowest one gets further.
    """

    LOWEST, TARGET = 1, 2

    def __init__(self, cgroup, most):
        self.cgroup, self.most = cgroup, most
        self.base = self.limit = 100.0
        self.last = None
        self.set(100.0)

    def update(self, ahead, seconds):
        error = self.TARGET - ahead
        if ahead < self.most:  # while stopped, the base must not run away
            self.base = min(100.0, max(self.LOWEST, self.base + 1.5 * error * min(seconds, 5)))
        limit = min(100.0, max(self.LOWEST, self.base + 10 * error))
        self.set(limit if ahead < self.most else 0)

    def set(self, limit):
        self.limit = limit
        quota = "max" if limit >= 100 else int(max(limit, self.LOWEST) * PERIOD / 100)
        try:
            (self.cgroup / "cpu.max").write_text(f"{quota} {PERIOD}")
            (self.cgroup / "cgroup.freeze").write_text("0" if limit else "1")
        except OSError as error:
            print(f"cannot set the CPU limit: {error}", flush=True)

    def used(self):
        """CPU time used since the last call, in % of one core."""
        try:
            text = (self.cgroup / "cpu.stat").read_text()
        except OSError:
            return None
        now, usage = time.monotonic(), int(text.split("usage_usec ")[1].split()[0])
        last, self.last = self.last, (now, usage)
        if last is None or now - last[0] < 0.1:
            return None
        return round((usage - last[1]) / (now - last[0]) / 10_000, 1)


def temperature(names):
    """The hottest of the named sensors in °C, or None."""
    found = []
    for sensor in HWMON.glob("hwmon*"):
        try:
            if (sensor / "name").read_text().strip() in names:
                found.append(int((sensor / "temp1_input").read_text()) / 1000)
        except (OSError, ValueError):
            pass
    return round(max(found), 1) if found else None


class DiskUse:
    """What the drive under the database has read and written since the test
    process started. From the drive's own counters: `write_bytes` of a process
    can be many times too high on kernels with large folios. What happened
    before this script started is taken from the process's own count, which
    was within 1 % of the drive's."""

    def __init__(self, pid, db):
        self.stat = None
        try:
            device = db.stat().st_dev
            fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
            lines = Path(f"/proc/{pid}/io").read_text().splitlines()
            io = {key: int(value) for key, value in (line.split(": ") for line in lines)}
            self.process = int(fields[19]) << 22 | pid  # start time and pid
            stat = Path(f"/sys/dev/block/{os.major(device)}:{os.minor(device)}/stat")
            read, written = self.counters(stat)
        except (OSError, ValueError) as error:  # such as a database in memory
            print(f"no disk totals: {error}", flush=True)
            return
        self.stat, self.base = stat, (read - io["read_bytes"], written - io["wchar"])

    @staticmethod
    def counters(stat):
        fields = stat.read_text().split()
        return int(fields[2]) * 512, int(fields[6]) * 512

    def total(self):
        if self.stat is None:
            return None
        read, written = (a - b for a, b in zip(self.counters(self.stat), self.base))
        return {"process": self.process, "read": read, "written": written}


def read_summary(out):
    try:
        s = json.loads((out / "summary.json").read_text())
    except (FileNotFoundError, ValueError):
        return None, None
    window = s.get("latest_window") or {}
    # The start names the run. The summary's changes when a run resumes after
    # a crash, so the first one is kept.
    kept = out / "started"
    try:
        started = int(kept.read_text())
    except (FileNotFoundError, ValueError):
        started = s["first_started_unix_ms"]
        kept.write_text(f"{started}\n")
    return started, {
        "status": s["status"],
        "stop_reason": s["stop_reason"],
        "error": s["error"],
        "max_commits": s["config"]["stop"]["max_commits"],
        "database": {"hash": s["config"]["database"]["hash"]},
        "latest_window": {k: window.get(k) for k in ("file_bytes", "live")},
    }


class Storage:
    """MDBX's page counts, which the loader writes to windows.csv and
    tables.csv between two blocks. Rows: block, part, first block it counts
    from (only for `written`), entries, depth, pages."""

    CHUNK = 1 << 17

    def __init__(self, out):
        self.files = out / "windows.csv", out / "tables.csv"
        self.columns, self.offsets, self.next = [None, None], [0, 0], [0, 0]

    def rows(self):
        """What the server does not have yet; `sent` moves on."""
        found = []
        for i, path in enumerate(self.files):
            text = whole_lines(path, self.offsets[i], self.CHUNK)
            self.next[i] = self.offsets[i] + len(text)
            for line in text.splitlines():
                cells = line.split(",")
                if cells[0] in ("commit", "commit_from"):
                    self.columns[i] = cells
                    continue
                row = dict(zip(self.columns[i], cells))
                found += self.table(row) if i else self.window(row)
        return found

    def sent(self):
        self.offsets = list(self.next)

    def window(self, row):
        block, since = int(row["commit_to"]), int(row["commit_from"])
        allocated, free = int(row["pages_allocated"]), int(row["pages_free"])
        page = int(row["in_use_bytes"]) // (allocated - free)
        yield [block, "file", None, None, None, int(row["file_bytes"]) // page]
        yield [block, "allocated", None, None, None, allocated]
        yield [block, "free", None, None, None, free]
        yield [block, "written", since, None, None, int(row["mdbx_written_bytes"]) // page]

    def table(self, row):
        number = lambda text: int(text) if text else None
        yield [int(row["commit"]), row["table"], None, number(row["entries"]), number(row["depth"]), int(row["pages"])]


class Trace:
    """Where to continue in trace.csv. Found by block number, not by the
    server's size: after a crash the file can be shorter than what was sent,
    and a resume adds a line."""

    def __init__(self, path):
        self.path, self.block, self.offset, self.file = path, -1, 0, None

    def read(self):
        try:
            file = self.path.stat().st_ino
        except FileNotFoundError:
            return ""
        if file != self.file:  # a resume may replace the file by a shorter one
            self.file = file
            self.find(self.block)
        return whole_lines(self.path, self.offset)

    def find(self, block):
        self.block, self.offset = block, 0
        if block < 0 or not self.path.exists():
            return
        at = 0
        with self.path.open("rb") as file:
            for line in file:
                at += len(line)
                number = line.split(b",", 1)[0]
                if number.isdigit():
                    if int(number) > block:
                        break
                    self.offset = at

    def sent(self, text, block):
        self.offset, self.block = self.offset + len(text), block


def alive(pid):
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        pass
    return True


def whole_lines(path, offset, limit=CHUNK):
    try:
        with path.open("rb") as file:
            file.seek(offset)
            data = file.read(limit)
    except FileNotFoundError:
        return ""
    return data[: data.rfind(b"\n") + 1].decode("ascii")


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--url", required=True)
    parser.add_argument("--token-file", type=Path, required=True)
    parser.add_argument("--test", required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--every", type=float, default=3, help="seconds between sends")
    parser.add_argument("--cgroup", type=Path, help="the test's cgroup: throttle it")
    parser.add_argument("--pid", type=int, help="the test's process, for the disk totals")
    parser.add_argument("--db", type=Path, help="its database directory, for the disk totals")
    parser.add_argument("--ahead", type=int, default=5, help="blocks ahead at which it stops")
    args = parser.parse_args()
    throttle = Throttle(args.cgroup, args.ahead) if args.cgroup else None
    if throttle:

        def stop(*_):
            throttle.set(100)  # a frozen test could not end
            os._exit(0)

        signal.signal(signal.SIGTERM, stop)
    updated = time.monotonic()
    disk = storage = None
    token = args.token_file.read_text().strip()
    trace, size, wait = Trace(args.out / "trace.csv"), 0, args.every
    while True:
        # The process and the summary first: once they say the run ended, the
        # trace is complete. An old summary says so too while a resume starts.
        running = args.pid is not None and alive(args.pid)
        started, summary = read_summary(args.out)
        if started is None:
            time.sleep(1)
            continue
        if running:
            summary.update(status="running", stop_reason=None, error=None)
        text = trace.read()
        body = {"test": args.test, "started": started, "offset": size, "trace": text}
        if throttle:
            summary["cpu_limit"], summary["cpu_used"] = round(throttle.limit, 1), throttle.used()
        summary["cpu_temp"] = temperature(CPU_SENSORS)
        summary["disk_temp"] = temperature(("nvme",))
        if disk is None and args.pid and args.db:
            disk = DiskUse(args.pid, args.db)
        summary["disk_io"] = disk.total() if disk else None
        body["summary"] = summary
        storage = storage or Storage(args.out)
        body["storage"] = storage.rows()
        request = urllib.request.Request(
            args.url.rstrip("/") + "/ingest",
            json.dumps(body).encode(),
            {"Authorization": f"Bearer {token}", "Content-Type": "application/json"},
        )
        try:
            with urllib.request.urlopen(request, timeout=30) as response:
                answer = json.load(response)
                size, wait = answer["offset"], args.every
                trace.sent(text, answer["block"])
            if answer.get("storage"):
                storage.sent()
            if throttle:  # without an answer the last limit stays
                now = time.monotonic()
                throttle.update(answer.get("ahead", 0), now - updated)
                updated = now
        except urllib.error.HTTPError as error:
            if error.code == 409:
                answer = json.load(error)
                size = answer["offset"]
                trace.find(answer["block"])
                continue
            if error.code < 500:
                raise SystemExit(f"refused ({error.code}): {error.read(300).decode()}")
            print(f"server error {error.code}, retrying", flush=True)
            wait = min(wait * 2, 60)
        except OSError as error:
            print(f"cannot reach the dashboard ({error}), retrying", flush=True)
            wait = min(wait * 2, 60)
        else:
            if len(text) > CHUNK // 2:
                continue
            if not text and not body["storage"] and summary["status"] != "running":
                print("the run has ended and everything is sent")
                return
        time.sleep(wait)


if __name__ == "__main__":
    main()
