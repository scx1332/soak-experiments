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
import time
import urllib.error
import urllib.request
from pathlib import Path

CHUNK = 1 << 20
PERIOD = 100_000  # microseconds; the kernel hands out CPU time per period


class Throttle:
    """Limits a cgroup's CPU time, in % of one core. 100 means no limit.

    The slowest run is 0 blocks ahead, so its limit rises to 100 and stays
    there. A faster one settles at the limit that keeps it TARGET ahead.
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
        limit = self.base + 10 * error if ahead < self.most else self.LOWEST
        self.set(min(100.0, max(self.LOWEST, limit)))

    def set(self, limit):
        self.limit = limit
        quota = "max" if limit >= 100 else int(limit * PERIOD / 100)
        try:
            (self.cgroup / "cpu.max").write_text(f"{quota} {PERIOD}")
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


def read_summary(out):
    try:
        s = json.loads((out / "summary.json").read_text())
    except (FileNotFoundError, ValueError):
        return None, None
    window = s.get("latest_window") or {}
    return s["first_started_unix_ms"], {
        "status": s["status"],
        "stop_reason": s["stop_reason"],
        "error": s["error"],
        "max_commits": s["config"]["stop"]["max_commits"],
        "database": {"hash": s["config"]["database"]["hash"]},
        "latest_window": {k: window.get(k) for k in ("file_bytes", "live")},
    }


def whole_lines(path, offset):
    try:
        with path.open("rb") as file:
            file.seek(offset)
            data = file.read(CHUNK)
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
    parser.add_argument("--ahead", type=int, default=5, help="blocks ahead at which it stops")
    args = parser.parse_args()
    throttle = Throttle(args.cgroup, args.ahead) if args.cgroup else None
    updated = time.monotonic()
    token = args.token_file.read_text().strip()
    offset, wait = 0, args.every
    while True:
        # The summary first: once it says the run ended, the trace is complete.
        started, summary = read_summary(args.out)
        if started is None:
            time.sleep(1)
            continue
        text = whole_lines(args.out / "trace.csv", offset)
        body = {"test": args.test, "started": started, "offset": offset, "trace": text}
        if throttle:
            summary["cpu_limit"], summary["cpu_used"] = round(throttle.limit, 1), throttle.used()
        body["summary"] = summary
        request = urllib.request.Request(
            args.url.rstrip("/") + "/ingest",
            json.dumps(body).encode(),
            {"Authorization": f"Bearer {token}", "Content-Type": "application/json"},
        )
        try:
            with urllib.request.urlopen(request, timeout=30) as response:
                answer = json.load(response)
                offset, wait = answer["offset"], args.every
            if throttle:  # without an answer the last limit stays
                now = time.monotonic()
                throttle.update(answer.get("ahead", 0), now - updated)
                updated = now
        except urllib.error.HTTPError as error:
            if error.code == 409:
                offset = json.load(error)["offset"]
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
            if not text and summary["status"] != "running":
                print("the run has ended and everything is sent")
                return
        time.sleep(wait)


if __name__ == "__main__":
    main()
