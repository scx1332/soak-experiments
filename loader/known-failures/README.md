# Known failures

Settings that make golemdb fail, kept as they are to reproduce the error. Nothing here is fixed or
worked around.

## `invalid-argument-block-37.toml` (2026-12-28)

```sh
target/release/golemdb-soak known-failures/invalid-argument-block-37.toml --db-dir /dev/shm/kf --out /tmp/kf
# error: committing block 37: internal database error: storage backend error: Invalid argument: Invalid argument
```

Exit code 1. Failed at block 37 in every run so far (8 on x86-64, 1 on a Raspberry Pi 5), with
golemdb `681fdf1`, libmdbx 0.6.6 and mdbx-sys 13.11.0. The blocks before it are the same as in runs
that do not fail.

The same workload with other settings, runs of 40 to 70 seconds (112 to 188 blocks):

| `page_size` | `pruning_window` | Result |
|---|---|---|
| 16384 | 16 | fails at block 23 |
| 16384 | 32 | fails at block 37 |
| 16384 | 64 | no failure |
| 8192 | 32 | no failure |
| 8192 | 64 | no failure (Raspberry Pi 5) |
| 4096 | 32, 64 | no failure |

What was traced:

- No system call fails. The error is `MDBX_EINVAL` from `mdbx_is_dirty` (`mdbx.c:12536`). The Rust
  wrapper calls it after a read inside a write transaction (`codec.rs:37`) to decide whether to copy
  the value.
- The pointer it was given lies exactly on a page boundary (offset 0 of a 16 KiB page).

What probably happens (from reading the code, not proven): the value read is empty and is stored at
the very end of its page, so its address is already the start of the next page. If that page is the
inside of a large value, it has no page header and MDBX refuses the pointer. golemdb's pruning
queue (`STALE`, `crates/pruning/src/gc.rs`) stores empty values. If so, the settings above only
decide when the pages happen to line up, and "no failure" does not mean that a longer run is safe.

The same message was seen once at block 736 of a large-payload run on the branch `ev/enable-lifo`;
whether it has the same cause is unknown.
