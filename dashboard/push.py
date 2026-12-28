#!/usr/bin/env python3
"""Sends a golemdb-soak run to the dashboard while it runs. Reads its --out
directory only; the test does not depend on it. Standard library only.

  push.py --url https://HOST --token-file FILE --test NAME --out DIR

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
    args = parser.parse_args()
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
        body["summary"] = summary
        request = urllib.request.Request(
            args.url.rstrip("/") + "/ingest",
            json.dumps(body).encode(),
            {"Authorization": f"Bearer {token}", "Content-Type": "application/json"},
        )
        try:
            with urllib.request.urlopen(request, timeout=30) as response:
                offset, wait = json.load(response)["offset"], args.every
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
