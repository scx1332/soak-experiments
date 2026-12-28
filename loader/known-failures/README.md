# Known failures

Settings that make golemdb fail, kept as they are to reproduce the error.

## `invalid-argument-block-37.toml` (2026-12-28)

Fails with golemdb `681fdf1` (libmdbx 0.6.6). No longer fails with `af81d0e` in the fork, which only
updates libmdbx to 0.9.0: the same settings pass, with the same states as a run that never failed.

```sh
LIBMDBX=0.6.6 ./build-against.sh 681fdf1a3b0be64856a6aeb69514b585d6b3bd7a
bin/golemdb-soak-681fdf1a3b0b known-failures/invalid-argument-block-37.toml --db-dir /dev/shm/kf --out /tmp/kf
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

The cause, confirmed by a trace of the failing call:

- The value read is empty (length 0) and stored at the very end of its page, so its address is
  already the start of the next page. In the traced run it was in the table `CellChangeSet`.
- The next page had no page header in the file (all zeros), so MDBX refused the pointer.
- libmdbx 0.7.0 fixed it (commit `f49babe`): it copies values read in a write transaction and no
  longer calls `mdbx_is_dirty`.

The settings only decide when pages happen to line up this way: with 0.6.6, "no failure" in the
table does not mean that a longer run is safe.

The same message was seen once at block 736 of a large-payload run on the branch `ev/enable-lifo`;
whether it has the same cause is unknown.
