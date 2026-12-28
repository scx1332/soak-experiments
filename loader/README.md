# golemdb-soak

An open-ended load generator for [golemdb](https://github.com/scx1332/golemdb). It drives golemdb's
public `Api` with an Arkiv-like workload that holds the number of entities in the database
constant, and measures whether the database stops growing once that number is constant. It runs
until it is stopped, writes its metrics while it runs, and can be stopped, killed and resumed.

It also records the state after every block, so that the same seeded workload can be run on other
machines, configurations and golemdb versions and checked for exactly the same state: see
[Reproducing a run](#reproducing-a-run).

It is the open-ended sibling of golemdb's fixed-length load benchmark (`crates/bench/load`) and
shares its record shape and ideas: deterministic values, values named by rank in queries, MDBX
page counters for bytes written, and per-table statistics read by a child process.

- [Build and run](#build-and-run)
- [Reproducing a run](#reproducing-a-run)
- [Testing another golemdb commit](#testing-another-golemdb-commit)
- [What a block does](#what-a-block-does)
- [Configuration](#configuration)
- [Output files](#output-files)
- [The growth verdict](#the-growth-verdict)
- [Resume](#resume)
- [Self-checks](#self-checks)
- [Memory](#memory)
- [Known limits](#known-limits)
- [Probes](#probes)
- [Results](#results)

## Build and run

golemdb needs Rust 1.97; `rust-toolchain.toml` selects it.

```sh
export PATH=$HOME/.cargo/bin:$PATH
cd loader
cargo build --release
target/release/golemdb-soak soak-small.toml --db-dir /data/soak/db --out /data/soak/out
```

| Flag | Meaning |
| --- | --- |
| `<config.toml>` | The configuration (see below). Required. |
| `--db-dir <dir>` | The MDBX database directory. Required. |
| `--out <dir>` | Where the CSV files and `summary.json` go. Required. |
| (neither of the next two) | Start a new database; refuse if `--db-dir` already holds one. |
| `--fresh` | Delete the database in `--db-dir` first (only `mdbx.dat` and `mdbx.lck`; any other file there is an error), and start the output files over. |
| `--resume` | Continue the database in `--db-dir`; append to the output files. |
| `--expect <trace.csv>` | Compare every block with this trace, stop at the first that differs (exit 3) or at the trace's last block. |
| `--fail-on-growth` | Stop cleanly at the first window whose verdict is `growing`, and exit with 2. |

Exit codes: 0 after a clean stop, 1 after an error or a failed self-check (the summary then has
`"status": "failed"` and the error), 2 for `--fail-on-growth`, 3 for a state that differs (`--expect`, `compare`), 130 after a second SIGINT or
SIGTERM.

**Stopping.** SIGINT (Ctrl-C) or SIGTERM finishes the current block, runs the self-checks once
more, closes the current metrics window, writes the summary and exits with 0. The stop
conditions in `[stop]` do the same. A second signal exits at once; the database stays
consistent because MDBX commits are durable, so `--resume` works after it, as after SIGKILL.

A progress line goes to stdout every `progress_secs`:

```
commit 4124  26.2 blk/s  live 10000/10000  backlog 0 blk 0 ent  file 0.78 GiB  in-use 0.34 GiB (36888 B/entity, at 4100)  verdict growing (in-use +0.3%, file +66.7%)  trend -138.7 MiB/Mcommit  file last grew at 4100
```

`blk/s` is since the previous line; file and in-use sizes are from the last closed window.

Tests: `cargo test` runs the unit tests, `tests/api_contract.rs` (the golemdb API behaviour the
loader relies on, against the pinned golemdb) and `tests/e2e.rs`, which runs the binary on a tiny
configuration in a temporary directory (put `TMPDIR` on a filesystem with a few hundred MB free).

## Reproducing a run

The input is generated from the configuration and its `seed`; no input file is needed. Every run
writes `trace.csv`: for each block, a hash of the operations that went in and the state that came
out.

```sh
# On the first machine: the reference.
target/release/golemdb-soak soak-repro.toml --db-dir /data/db --out /data/ref

# On any other machine, configuration or version: stop at the first block that differs ...
target/release/golemdb-soak soak-repro.toml --db-dir /data/db --out /data/run --expect ref/trace.csv

# ... or let the runs finish and compare the traces afterwards.
target/release/golemdb-soak compare ref/trace.csv run/trace.csv other/trace.csv

# The same loader on another golemdb version: bin/golemdb-soak-<hash>.
./build-against.sh <full commit hash> [golemdb git url]

# For 64-bit ARM, cross-compiled with Docker: bin/golemdb-soak-arm64.
./build-arm64.sh
```

`compare` and `--expect` exit with 0 when every block recorded in both traces is the same, and
with 3 when one differs. Runs of different lengths compare up to the shorter one. After a mismatch
the database is left as it was at that block.

**What must be the same:** `seed`, `hash`, `limits`, `[population]`, `[operations]` and `[shape]`.
Their hash is the trace's `workload`; traces of different workloads are refused. **Everything else
may differ:** machine, golemdb version, page size, file growth, pruning window, pacing, metrics,
queries, stops and resumes. None of it may change the state, which is what the test shows.

| Column | Meaning |
| --- | --- |
| `block` | The block, 0 for genesis. |
| `input` | BLAKE3 (first 16 bytes) of the block's operations in order: purges, deletes, updates, extends, creates and the state record, with every value. |
| `state_root`, `index_root` | What `seal` returned. |
| `content` | Every `content_every` blocks and at `max_commits`: a hash of the state record and every live entity, read back with `get`. |

**Reading a difference:**

- `input` first: the runs did not apply the same operations. Purges delete what a query on
  `$expiresAt` returns, so either that query answered differently or the generator is at fault.
- a root first, `input` the same: golemdb turned the same operations into another state.
- roots differ but `content` is the same: the data agree and only the roots differ. Expected
  between versions that changed how roots are computed; such versions can only be compared by
  `content`, with `compare`.

The state root covers earlier commits too (`#roots`), so once two runs differ, all later roots do.

**What the generator does to be portable:** integer arithmetic for `zipf` values (`ln` and `exp`
may round differently on another machine), a fixed random generator (ChaCha8, versions pinned by
`Cargo.lock`), and no setting of the node in the state record. A change to the generator must raise
`GENERATOR` in `src/trace.rs`, so that old traces are refused instead of reported as different.

## Testing another golemdb commit

The golemdb under test is pinned in `Cargo.toml` by `rev`, on three lines (`golemdb-api`,
`golemdb-storage`, `golemdb-storage-mdbx`) that must name the same commit. Replace the full hash
on all three, for example

```sh
sed -i 's/681fdf1a3b0be64856a6aeb69514b585d6b3bd7a/<new full hash>/' Cargo.toml
cargo test && cargo build --release
```

`build.rs` reads the resolved commit from `Cargo.lock`, fails the build if the three resolve to
different commits, and puts the commit into `summary.json` as `golemdb_rev`. `libmdbx` is pinned
to the same exact version golemdb pins (`=0.6.6`); if a new golemdb changes its pin, cargo fails
to resolve and the pin here needs the same change. Run `tests/api_contract.rs` first: if one of
its tests fails, the loader's assumptions no longer hold for that commit.

A database written by one golemdb commit may not open with another (golemdb rejects other
storage formats); start such a run with `--fresh`.

## What a block does

One block is one golemdb branch, and the block number is the commit number (golemdb numbers
genesis 0 and the first commit 1). Every block:

1. **Begin** a branch.
2. **Purge**, as the Arkiv host does it (golemdb `docs/arkiv-tokenomics.md`, "Block Processing"
   and "Purge Budget"). `purge_cursor` is the oldest expiry block not fully purged. While the
   cursor is at most the current block B and the budget (`purge_limit` entities) lasts: query the
   committed state for `$expiresAt = cursor` with an empty projection (keys only), a limit of
   `min(budget left, purge_page_size)` and the total; delete what it returns; if that page held the
   whole expiry block, move the cursor to the next block and repeat, otherwise stop for this
   block. Queries read committed state only, so each expiry block is read once per block and the
   rest of it is read again in the next block, when the deletes are committed. With
   `purge_offset_paging` the purge instead reads further pages of the same expiry block with
   `offset` (the committed list does not change during the block). One difference from the
   tokenomics text: when the budget runs out exactly at the end of an expiry block, the cursor
   still moves past it (the doc would read the empty block again in the next block).
3. **The loader's operations**, after the fill only, in this order: owner deletes, updates
   (a patch rewriting every cell of the shape except `unique` ones and `$expiresAt`, as the
   benchmark's `Generator::patch` does), extends (a patch that only moves `$expiresAt` later), then
   creates. A target is never expired (`$expiresAt` ≤ B), never purged in this block and never
   touched twice in a block. An extend sets `min(old + extend_by_blocks, B + longest lifetime)`;
   an entity already at that limit is not picked.
4. **Creates** bring the number of entities back to `target_entities`, at most `fill_rate` per
   block during the fill and `max_creates_per_block` after it. Purged and deleted entities are
   therefore replaced in the same block, and after the fill the database holds exactly
   `target_entities` entities after every block, unless the cap is too low. Entities that have
   expired but are not purged yet count: they still occupy the disk.
5. **The state record**: one record (key `golemdb-soak loader state record`) with the loader's
   state as `u64` fields, written in every block, like the host's `arkiv_state`.
6. **Seal and commit.** The commit number must equal B.

**Fill.** Blocks 1 to F = ⌈target / fill_rate⌉ only create. Their entities expire at F + d, where
d is drawn from the steady state's remaining-lifetime distribution (density proportional to
P(lifetime ≥ d)), so the steady state begins with a flat expiry profile instead of a wave. After
the fill, a created entity expires at B + a lifetime drawn uniformly from
`lifetime_blocks × (1 ± lifetime_spread)`.

**Determinism.** Entity number n maps to a 32-byte key that looks random but inverts: the first 8
bytes are a bijective 64-bit mix of n and the seed, the other 24 are derived from them, and a key
decodes by inverting the mix and re-encoding. Values come from a random stream seeded by (seed,
block number); `unique` values derive from n. Nothing else feeds the database, so the same
workload gives the same state at the same commit, whether the run was stopped and resumed or not.
`tests/e2e.rs` checks this by comparing traces.

**Timers.** Generating values (between the purge and the operations) is outside every timer. A
block's time is purge + operations + state record + seal + commit.

## Configuration

One TOML file; unknown keys are errors. `soak-small.toml` is a documented example. Settings that
cannot reach a steady state (more expiries per block than `purge_limit` or `purge_page_size`, or
more replacements than `max_creates_per_block`) print a warning at start.

**Top level**

| Key | Default | Meaning |
| --- | --- | --- |
| `seed` | required | Seeds keys and values. A resume must use the database's seed. |

**`[database]`** (hash and limits are golemdb genesis settings: a resume must keep them)

| Key | Default | Meaning |
| --- | --- | --- |
| `hash` | required | `"keccak-256"` or `"blake3"`. |
| `limits` | required | `{ max_cell_name_len, max_str_len, max_bytes_len }`, golemdb's `CellLimits`. |
| `max_map_size_gib` | 1024 | MDBX's maximum size: address space, not disk. |
| `growth_step_mib` | MDBX default (16) | How much the file grows at a time. |
| `page_size` | 4096 | MDBX page size in bytes; used only when the database is created. |
| `pruning_window` | none | `PruningConfig::new(window)`: commits kept readable behind the head. Absent: no pruning. May change on resume. |

Record limits are unlimited, `min_retention` is 0 and prices are zero: every operation runs with
`Budget::Unlimited`, as in the benchmark.

**`[population]`**

| Key | Default | Meaning |
| --- | --- | --- |
| `target_entities` | required | Entities kept in the database: the main knob. May change on resume. |
| `lifetime_blocks` | required | Mean entity lifetime in blocks. |
| `lifetime_spread` | 0.5 | Lifetimes are uniform in `lifetime_blocks × (1 ± spread)`, so expiries do not come in waves. In [0, 1). |
| `fill_rate` | required | Creates per block during the fill. |
| `max_creates_per_block` | `fill_rate` | Creates per block after the fill. |

**`[operations]`** (per block, after the fill; a fractional mean like 2.5 rounds up with
probability 0.5 each block)

| Key | Default | Meaning |
| --- | --- | --- |
| `updates_per_block` | 0 | Mean updates per block. |
| `extends_per_block` | 0 | Mean extends per block. Picked among the youngest 3 × `target_entities` entity numbers, so repeatedly extended entities cannot keep the window (see [Memory](#memory)) open forever. |
| `extend_by_blocks` | `lifetime_blocks / 2` | How far an extend moves `$expiresAt`. |
| `deletes_per_block` | 0 | Mean owner deletes per block. |
| `purge_limit` | 1000 | Most entities purged per block: the purge budget, counted in entities. |
| `purge_page_size` | 100 | Limit of one purge query. golemdb caps query limits at 100 (`MAX_QUERY_LIMIT`). |
| `purge_offset_paging` | false | Read further pages of an expiry block in the same block (see step 2 above). |

**`[pacing]`**

| Key | Default | Meaning |
| --- | --- | --- |
| `blocks_per_second` | 0 | At most this many blocks per second; 0 runs as fast as possible. A slow block is not caught up. |

**`[stop]`** (any of them stops the run cleanly)

| Key | Default | Meaning |
| --- | --- | --- |
| `max_commits` | none | Stop when the head reaches this commit: an absolute block number, also across resumes. |
| `max_duration` | none | Stop after this long in this process: `"90s"`, `"30m"`, `"12h"`, `"2d"`, `"1h30m"`. |
| `min_free_disk_gib` | 10 | Stop when the filesystem of `--db-dir` has less free space (checked before every block). |

**`[metrics]`**

| Key | Default | Meaning |
| --- | --- | --- |
| `window_commits` | 500 | A `windows.csv` row when the head is a multiple of this, and one for the partial window at exit. |
| `tables_every` | 5000 | `tables.csv` rows when the head is a multiple of this (a multiple of `window_commits`), and at exit. |
| `checks_every` | 1000 | Self-checks when the head is a multiple of this, at resume and at a clean stop. |
| `check_samples` | 16 | Random live entities read back by each self-check. |
| `queries_every` | 5000 | The queries when the head is a multiple of this. |
| `query_runs` | 20 | Runs of each query; fewer if one query has taken 10 s. |
| `progress_secs` | 30 | A progress line this often. |

**`[trace]`** (see [Reproducing a run](#reproducing-a-run))

| Key | Default | Meaning |
| --- | --- | --- |
| `every` | 1 | A `trace.csv` line every N blocks (every block with `--expect`). About 170 bytes each. |
| `content_every` | 5000 | Read every live entity back and record its hash every N blocks, and at `max_commits`; 0 for never. |

**`[growth]`** (see [The growth verdict](#the-growth-verdict))

| Key | Default | Meaning |
| --- | --- | --- |
| `warmup_commits` | 2 × max(`lifetime_blocks`, `pruning_window`) | Commits after the fill before windows count as steady. |
| `baseline_windows` | 5 | Steady windows whose median is the baseline. |
| `max_growth_percent` | 5 | Growth over the baseline that makes the verdict `growing`. |

**`[shape]`**: the cells of every entity besides `$expiresAt`, which the loader sets and the shape
must not name. Absent, it is the shape of golemdb's `scenarios/arkiv.toml`, as written out in
`soak-small.toml`: `project`, `entityType`, `id`, `created`, `status`, `ref`, `$owner` as
attributes and a `payload` field of 1–4 KiB for 90% of entities and 4–100 KiB for 10%.

| Key (per cell, in `attributes` or `fields`) | Default | Meaning |
| --- | --- | --- |
| `name` | required | Cell name. |
| `type` | required | `u64`, `str`, or `bytes` (fields only). |
| `cardinality` | 1000 | Distinct values; ignored by `unique`. |
| `distribution` | `uniform` | `uniform`, `zipf` (exponent 1: rank 0 is the most common) or `unique` (derived from the entity number: entity n holds rank n + 1). |
| `len` | 32 | Bytes of a `str` or `bytes` value: a number, or weighted ranges `[{ min, max, weight }, …]` drawn uniformly. `bytes` values are random, so they do not compress. Checked against `limits`. |

**`[[queries]]`**

| Key | Default | Meaning |
| --- | --- | --- |
| `name` | required | Unique name, the `query` column of `queries.csv`. |
| `filter` | required | `{ eq = { <attribute> = <rank> } }`, `{ expires_within = N }` (`$expiresAt` in head+1 ..= head+N) or `{ and = [ <filter>, … ] }`. A rank is a number (the value of that rank, as in the benchmark; `str` attributes need a fixed `len`) or `"random"` (drawn per run from the attribute's distribution; for `unique`, from the entity numbers in the window). |
| `count` | false | Run `count` instead of `query`. |
| `limit` | none | Page limit; without one golemdb returns at most 100. |

## Output files

All files are in `--out`, appended to on `--resume` and started over otherwise. Every CSV row is
flushed when written, and `summary.json` is replaced atomically (written to `summary.json.tmp`,
then renamed), so a run killed with SIGKILL leaves complete files. `trace.csv` has a line
per block (see [Reproducing a run](#reproducing-a-run)); of the rest nothing is kept per commit: a
long run writes one `windows.csv` row per window, about 20 `tables.csv` rows per
`tables_every`, one `queries.csv` row per query per `queries_every` and about 8 `checks.csv`
rows per `checks_every`.

**`windows.csv`**, one row per window of `window_commits` (the first window after a resume and
the last at exit can be shorter):

| Column | Meaning |
| --- | --- |
| `commit_from`, `commit_to`, `commits` | The window's commits. |
| `unix_ms` | When the window closed. |
| `wall_s`, `aux_s` | Wall time of the window; the part spent in self-checks and queries. |
| `blocks_per_s` | `commits / (wall_s − aux_s)`, value generation and pacing included. |
| `busy_s` | Sum of the blocks' times (purge, operations, seal, commit). |
| `creates`, `updates`, `extends`, `deletes`, `purged` | Operations in the window. |
| `purge_queries` | Purge queries in the window. |
| `live` | Entities in the database at the end (expired but unpurged ones included). |
| `purge_cursor` | The cursor at the end. |
| `backlog_blocks`, `backlog_entities` | Expiry blocks up to the head not fully purged (`commit_to + 1 − purge_cursor`), and the entities in them. |
| `window_slots` | Entity numbers the loader tracks (see [Memory](#memory)). |
| `block_p50_ms`, `block_p99_ms`, `block_max_ms` | Block time quantiles (the smallest value at or above the quantile). |
| `purge_p50_ms`, `purge_p99_ms`, `purge_share` | The purge's time per block, and its share of `busy_s`. |
| `seal_p50_ms`, `seal_p99_ms`, `commit_p50_ms`, `commit_p99_ms` | `seal` and `commit` call times. |
| `payload_bytes` | Value bytes written logically: all cells of creates and updates, 8 per extend. |
| `file_bytes` | Size of `mdbx.dat`. |
| `pages_allocated`, `pages_free` | MDBX pages up to the last used page number, and pages in MDBX's free list (GC). |
| `in_use_bytes` | `(pages_allocated − pages_free) × page size`: pages holding data. |
| `in_use_per_entity` | `in_use_bytes / live`: the number comparable between runs of different targets. |
| `mdbx_written_bytes` | Bytes written in the window from MDBX's page counters (as golemdb's benchmark reads them). |
| `proc_write_bytes` | `write_bytes` of `/proc/self/io` in the window. **Not reliable here**: see [Known limits](#known-limits). |
| `rss_bytes`, `anon_bytes` | Resident memory (`VmRSS`), which includes the pages of the MDBX file mapped into the process, and its anonymous part (`RssAnon`), the loader's own memory. |
| `in_use_growth_pct`, `file_growth_pct` | Growth over the baseline; empty before there is one. |
| `verdict` | `warmup`, `baseline`, `ok` or `growing`. |

**`tables.csv`**: `commit,table,entries,depth,pages,mib`, one row per golemdb table (MDBX's own
statistics: leaf, branch and overflow pages), then rows without entries and depth: `allocated`
(pages up to the last used one), `free` (the free list), `other` (meta pages, the table catalog
and the free list's own pages), `unused` (file space grown ahead of need) and `file`. The tables
show whether history (`CellChangeSet`, `IndexChangeSet`, `CellHistory`, `IndexHistory`) and the
trie garbage list (`Stale`) stay bounded, i.e. whether pruning keeps up. The readings come from a
child process (the loader re-runs itself with `--table-stats <dir>`) because the MDBX file must
not be opened twice in one process; it runs between blocks, at every window end.

**`queries.csv`**: `commit,live,query,matches,returned,runs,first_ms,p50_ms,max_ms`; matches and
returned are medians over the runs (random values match different numbers).

**`checks.csv`**: `commit,check,ok,detail,ms`, one row per check.

**`summary.json`**: `status` (`running`, `stopped`, `failed`), `stop_reason`, `error`,
`golemdb_rev`, `loader_version`, `first_started_unix_ms` (carried across resumes),
`started_unix_ms` (this process), `updated_unix_ms`, `db_dir`, the whole `config`, `head`,
`state_root` (of the last block this process committed, or carried from the previous summary),
`state` (the state record: cursor, entity numbers, totals of every operation kind and of payload
bytes), `backlog_entities`, `checks_run`, `latest_window` (the last `windows.csv` row as an
object: rates, timings, storage), `growth` (the verdict and its state, below) and
`trend_bytes_per_mcommit`.

## The growth verdict

The question the soak answers: once the number of entities is constant, does the database stop
growing?

- **Warm-up.** Windows that start before `steady_from` = fill end + `warmup_commits` are
  `warmup`. The default warm-up, twice the longer of the mean lifetime and the pruning window,
  lets the first generation of entities expire and history fill the window.
- **Baseline.** The first `baseline_windows` steady windows are `baseline`; the median of their
  in-use bytes, and separately of their file sizes, is the baseline.
- **Verdict.** Every later window compares its in-use bytes and its file size with the baseline,
  in percent. The verdict is `growing` when either exceeds `max_growth_percent`, otherwise `ok`.
  It is recomputed at every window, so it can return to `ok`; `growth.max_in_use_growth_pct` and
  `growth.max_file_growth_pct` keep the largest values seen.
- **Trend.** A least-squares line through (commit, in-use bytes) of all steady windows, kept as
  five running sums, gives `trend_bytes_per_mcommit`: in-use bytes gained per million commits.
- **When the file last grew.** `growth.file_max_bytes` is the largest file size seen in any
  window, warm-up included, and `growth.file_max_commit` the commit of the window that first
  reached it. The progress line shows it as `file last grew at`. A file that grew during the
  baseline keeps the verdict at `growing` although it stopped long ago; this field tells the two
  apart.
- **In-use bytes per entity** (`in_use_per_entity`) is the number to compare between runs with
  different targets.

The verdict is printed in the progress line and at exit, and is in `summary.json` and in every
`windows.csv` row. It does not change the exit code unless `--fail-on-growth` is given.

In-use and file size are both judged because they can disagree: in-use bytes flat while the file
grows means MDBX allocates new pages while its free list grows (see [Results](#results)).

On `--resume` the tracker continues from `summary.json` when the previous summary's `seed`,
`database`, `population`, `operations` and `shape` equal the current ones. If they differ, it
starts over with a warm-up from the resume point; if there is no readable summary, it starts a
new baseline.

## Resume

`--resume` opens the existing database and reads the state record at the head: the block number,
the next entity number, the oldest live entity number, the purge cursor, the number of entities,
the fill's last block, the latest expiry block ever set and the totals. The previous pruning window
comes from `summary.json`.
The record must belong to the head's block (otherwise something else committed) and its seed must
match the configuration.

The per-entity knowledge (which entities are alive and when each expires) is not saved; it is
rebuilt from the database by reading every expiry block from the purge cursor to the latest
expiry ever set: one `$expiresAt = e` query per block (keys only; more pages for a block with
over 100 entities), decoding each key back to its entity number. No commit happens during the
rebuild, so all reads see one state. The rebuild must find exactly the number of entities in the
state record and the same oldest entity, or the resume fails. The self-checks then run once
before the first block. A signal during the rebuild exits with 0 having written nothing.

Cost: one query per expiry block in that range (about the longest lifetime plus the backlog) plus
one per 100 entities. With 10,000 entities it took under 0.1 s and with 100,000 entities
(expiries spread over 7,500 blocks) 0.2 s; at 10 million entities it has not been measured.

Because the per-block random streams depend only on the seed and the block number, and the
rebuild restores exactly what a continuous run would hold, a resumed run writes the same blocks
as one that never stopped.

The pruning window may change on resume (like any `[database]` key, that starts the growth
verdict over). Widened, the history check (below) waits until the new window has filled before
it requires reads at `head − window` to work; narrowed, it applies at once.

## Self-checks

Every `checks_every` commits, at resume and at a clean stop, between blocks. A failed check is
written to `checks.csv`, then stops the run with exit 1 and `"status": "failed"`.

| Check | Must hold |
| --- | --- |
| `entity_count` | `count(Exists $expiresAt)` equals the loader's entity count. |
| `is_live_term` | `count(Not(Exists $expiresAt))` is 1 (the state record): the `#is_live` term lists nothing else. |
| `none_before_cursor` | No entity has `$expiresAt` below the purge cursor. |
| `backlog` | `count($expiresAt in cursor..=head)` equals the expired entities the loader tracks as not yet purged. |
| `state_record` | The state record at the head equals the loader's state. |
| `sampled_entities` | `check_samples` random live entities read with `get` hold the tracked `$expiresAt` and the `unique` values of their entity number. |
| `history_inside_window` | With pruning: the state record read at commit `head − window` has `block = head − window`. |
| `history_outside_window` | With pruning: a read at `head − window − 1` fails with `CommitOutsideHistory` naming `head − window` as the earliest. |

Every block also checks, at no extra cost: the purge query's total for an expiry block equals the
entities the loader tracks there; every purged key decodes to a live entity with that expiry;
every operation succeeds; and the commit number equals the block number. Any failure stops the
run as a failed check does.

## Memory

Nothing is kept per commit; memory follows the number of entities.

- **Entities**: 4 bytes per entity number in the window from the oldest live entity to the next
  one to create: its expiry block, or 0 once it is gone. Gone entities newer than the oldest live
  one keep their slot until the window's front passes them. In the example run the window held
  about 2.3 slots per live entity in the steady state (3.1 at its peak, just after the fill's
  entities began to expire), so 9–12 bytes per entity: 90–125 MB at 10 million entities.
  Extends could keep an old entity alive and the window open; they pick only among the youngest
  3 × target entity numbers, so every older entity expires within one longest lifetime.
- **Expiry counts**: 4 bytes per block from the purge cursor to the latest expiry (the longest
  lifetime plus the purge backlog), independent of the number of entities.
- **Per window**: four timings per commit in the open window (32 bytes × `window_commits`).
- **Per block**: the block's operations and their values until the commit.

`anon_bytes` in `windows.csv` shows the loader's own memory; `rss_bytes` also counts the MDBX
file pages mapped into the process, which grow with the file.

## Known limits

- **`proc_write_bytes` overcounts.** On the development machine (Linux 7.0, ext4 on md RAID0)
  `/proc/self/io` `write_bytes` reported about 27 times what the devices received: in a 20 s run,
  58 GB against 2.16 GB in `/proc/diskstats`, while MDBX's page counters said 2.13 GB. Use
  `mdbx_written_bytes`. On tmpfs (`/dev/shm`) the column is 0.
- **The purge reads at most 100 entities of one expiry block per block** (golemdb's hardcoded
  `MAX_QUERY_LIMIT`, `crates/api/src/database.rs`), as the host's purge does. If more than about
  100 entities expire per block, the backlog grows without bound however large `purge_limit` is;
  the loader warns at start. `purge_offset_paging = true` removes this limit.
- The purge budget is counted in entities, not golemdb cost units: prices are zero.
- Updates keep `$expiresAt`; only extends move it (an Arkiv update also sets a new expiry).
- The fill only creates; updates, extends and deletes start after it.
- Block numbers are kept in 32 bits (4.29 × 10⁹ blocks).
- The resume rebuild has been measured only up to 100,000 entities.
- The verdict judges the file size as well as in-use bytes. MDBX can give back only free space at
  the end of the file, so a file that has grown usually stays large, and the verdict stays
  `growing` against the earlier baseline. With large payloads the file needs far longer to
  settle than the default warm-up (27,000 commits with 100,000 entities): set `warmup_commits`
  past that point to judge the file from a settled baseline.
- Changing `target_entities`, the lifetime or the operations on resume is allowed, but restarts
  the growth verdict (see above). Changing `hash` or `limits` fails (golemdb genesis mismatch);
  changing `seed` is refused.
- No export to the benchmark runner's ClickHouse yet; the CSV files are flushed per row, so they
  can be copied while a run goes on.

## Probes

`golemdb-soak probe` runs short, targeted experiments: one workload pattern, driven through the
public `Api` with pruning on, for a fixed number of commits, in a fresh database that is deleted
at the end. Each probe is one small `Pattern` in `src/probe/` (`patterns.rs` for growth,
`costs.rs` for query time); the runner (`src/probe/mod.rs`) begins a branch per commit, lets the
pattern stage its operations, seals and commits, and reads the same per-table statistics as the
soak (`src/space.rs`) at checkpoints.

```sh
target/release/golemdb-soak probe list
target/release/golemdb-soak probe churn n=1000 per_block=10 --commits 20000 --out probes/churn-c20000
```

| Flag | Default | Meaning |
| --- | --- | --- |
| `key=value` | the probe's defaults (`probe list`) | Probe parameters. An unknown key is an error. |
| `--commits N` | per probe | Commits to run. |
| `--every N` | commits / 40 | A checkpoint every N commits (and at commit 0 and the last). |
| `--window N` | 64 | `PruningConfig::new(N)`. Small, so the steady state comes quickly. |
| `--seed N` | 1 | Seeds keys; every probe's values come from fixed seeds, so runs are deterministic. |
| `--db-dir DIR` | `/dev/shm/soak-probes/<name>` | The database. Emptied first (only MDBX files may be in it), deleted at the end. |
| `--out PREFIX` | `probe-out/<name>-c<commits>` | Output file prefix. |
| `--keep` | off | Keep the database. |
| `--max-file-gib G` | 4 | Stop with an error when `mdbx.dat` grows past this. |
| `--max-fs-used-gib G` | 12 | Stop with an error when the database's filesystem has this much in use. |

The database has 4 KiB pages, Keccak-256, cell limits 64 / 64 / 4096 (name / `str` / `bytes`),
unlimited record caps and zero prices.

**Outputs.** `PREFIX.tables.csv` (as the soak's `tables.csv`, one set of rows per checkpoint),
`PREFIX.windows.csv` (per checkpoint: operations, mean time of the pattern's block call per commit
(operations and value generation, outside seal and commit), µs per
operation, seal and commit p50/p99/mean, MDBX bytes written per commit, file size, allocated and
free pages, in-use bytes, the probe's `RssAnon`), `PREFIX.measure.csv` (`commit,name,value`, from
probes that time queries), `PREFIX.summary.txt` and `PREFIX.slopes.csv`. The summary fits a
least-squares line through the checkpoints of the second half of the run (commit ≥ commits / 2)
and gives, per table, entries and bytes (pages × page size) at the middle and the end and their
slopes per commit; then the same for in-use bytes and the file, and the second half's timings.

**Reading a slope.** Every commit adds one `#roots` cell that is never removed, so even empty
blocks grow `Cell` by one row (≈ 173 B) and `CellTrie` by ≈ 0.3 rows and 0.8–1.1 KB per commit:
compare every probe with `empty` (or with `churn`) over the same number of commits, never with
zero. The pruner deletes in batches (at least 10,000 due rows, or after 50 commits), so the
history tables and `Stale` move in a sawtooth; their entry slopes scatter by about ±0.3 rows per
commit in a 10,000-commit run. A table grows for real when its slope is well above that, stays
there when the run is twice as long, and its end value keeps rising.

| Probe | Pattern |
| --- | --- |
| `empty` | Empty blocks: the baseline. |
| `churn` | `n` small entities (`attrs` attributes, a `payload`-byte field); each block deletes the `per_block` oldest and creates as many. `values=` small (below `card`), `random64`, `prefix64` (60 equal bytes, then 4 random), `unique`; `names=fresh` gives every entity attribute names never used before; `hot_share=` puts that share of entities into one term `hot = 1`. |
| `longlived` | `churn`, plus `long` entities that are never deleted, created one per block (`mode=spread`) or all in one block (`mode=bulk`). Compare the end sizes with `long=0`. |
| `keyreuse` | `k` keys deleted and created again every block, every other block, or created and deleted in the same block. |
| `update` | `n` entities; each block sets attribute `v` of `per_block` of them (random ones, or `targets=same`) to a new value: random 64-byte strings, increasing or decreasing `u64`, or cycling through `card` values. |
| `hot` | One entity patched every block: the same value, two values in turn, a cell added and removed, attribute ↔ field, `u64` ↔ `str`. |
| `spread` | `n` survivors whose record IDs lie `burn + 1` apart: `burn` throwaway records are created and deleted in the same block before each survivor (that uses up IDs and stores nothing). Each block replaces the oldest survivor. Measures the time of counting their shared term. |
| `bigblock` | Each block creates `k` entities (`fields` byte fields, `attrs` attributes) and deletes the `k` of the block before: whether pruning's per-commit batch limits keep up. |
| `wide` | One record of `width` cells: one cell patched per block, or the whole record replaced every block. |
| `discard` | Each block also stages creates on a second branch and seals it, then discards it, or drops the handle without discarding. |
| `sawtooth` | Fill to `n` entities, delete them all, repeat; compare the checkpoints at the same phase. |
| `query` | `n` entities, then eleven queries timed at every checkpoint after the fill (median of `runs`). Run it at two sizes. |

## Results

### The same state on two versions, configurations and CPU architectures (2026-12-28)

`soak-repro.toml` for 1,500 blocks (10,000 entities, seed 1) on tmpfs: `input`,
`state_root` and `index_root` were the same in every block, and `content` at blocks 500, 1,000 and
1,500, between

- golemdb `681fdf1`, 4 KiB pages, pruning window 256, x86-64 (the reference), and a second run of it;
- golemdb `ff5bf17`, same settings;
- golemdb `681fdf1`, 16 KiB pages, no pruning;
- golemdb `681fdf1` on a Raspberry Pi 5 (64-bit ARM, 16 KiB system pages), with `--expect`: 28
  blocks per second, 55 s.

State root at block 1,500: `ad511a5fd74971004ccc14855adf13120c4dc943b0f91e0154545dda0c08941d`.
Not yet run: `blake3`, long runs, runs on disk.

### `681fdf1` against `ff5bf17` (2026-12-28)

The loader is pinned to golemdb `681fdf1` (upstream `main` of 2026-12-23) and needed no code
change. Two probes on tmpfs, pruning window 64, gave the same table sizes as at `ff5bf17`:

- `empty`, 40,000 commits: 1,083 bytes in use per commit at both versions. The growth from the
  `#roots` cells, described below, is still there.
- `churn`, 10,000 commits: 1,415 bytes in use per commit at both versions.

The two-hour soak has not been repeated at this version.

### `ff5bf17` (2026-12-15)

golemdb `ff5bf17`, 4 KiB pages, pruning window 256, on the development machine (12 threads, NVMe
RAID0), 2026-12-15.

**In short:** purging and pruning keep up and the file stops growing, but the data in use grows
by about 1.4 KB per commit however few entities there are.

### 100,000 entities for two hours

`soak-100k.toml`, 121,091 commits. Per block: 21 creates, 5 updates, 2 extends, 2 owner deletes
and 18 purged; 2.54 million entities created and 2.20 million purged in total.

- **Entity count:** exactly 100,000 at the end of each of the 243 windows; the purge backlog was
  always 0. All 200 self-check rows passed (25 rounds), including history readable at
  `head − 256` and refused one commit earlier.
- **Speed:** 15.0 blocks per second while the file was growing and 17.5 after. Block time p50
  45 ms, p99 174 ms; seal p50 15 ms, commit p50 26 ms; the purge p50 1.3 ms, 2.3% of block time.
  The queries that match entities had a p50 of 0.14 to 1.2 ms. (This run's binary predates the
  fix to the `id random` query, which looked up entities that were gone.)
- **Writes:** MDBX wrote 1,005 GB for 24.6 GB of payload: 8.3 MB per block, 41 times the payload.
- **File size:** it grew by 403 KiB per commit until commit 27,000 and then stayed at 12.03 GiB
  for the remaining 94,000 commits. About 10 GiB of that is MDBX's free list, so the file is six
  times the data in use. The verdict compares with a baseline taken at commit 13,000, while the
  file was still growing, so it reports `file +93.5%`; see `file last grew at`.
- **Data in use:** 1.82 GiB at commit 5,000 and 1.99 GiB at the end. From commit 10,000 on it
  grew by 1.42 KB per commit, in a straight line. The growth is in `CellTrie`:

| Table (MiB) | Commit 10,000 | Commit 60,000 | Commit 120,000 |
| --- | ---: | ---: | ---: |
| `Cell` | 957 | 954 | 967 |
| `CellTrie` | 369 | 424 | 509 |
| `IndexTrie` | 251 | 244 | 254 |
| `IndexChangeSet` | 157 | 152 | 152 |
| `CellChangeSet` | 64 | 64 | 60 |
| `Index` | 30 | 33 | 35 |
| `CellHistory` | 15 | 14 | 14 |
| `Stale` | 9 | 9 | 9 |
| `IndexHistory` | 6 | 6 | 6 |
| Free list | 3,727 | 10,392 | 10,284 |

The loader's own memory (`anon_bytes`) went from 46 to 52 MiB.

### The growth is per commit, not per entity

`soak-per-commit.toml` is a control: 1,000 entities with 256-byte payloads, so that the entities
themselves take almost no space. It ran 177,127 commits in 20 minutes at 145 blocks per second.

- The data in use went from 23 MiB at commit 5,000 to 260 MiB at the end: 1.5 KB per commit,
  about the same rate as with 100,000 entities.
- `Cell` gained exactly one row per commit (34,075 rows at commit 25,000, 184,075 at 175,000),
  about 144 bytes each.
- `CellTrie` gained 1.32 KiB per commit (33 MiB at commit 25,000, 223 MiB at 175,000).
- Every other table, the free list and the entity count stayed flat. All self-checks passed.

The row is golemdb's `#roots` cell: sealing a commit writes the previous commit's state root and
index root into the state as a cell of the system record `#roots`, named by the commit number
(`crates/branch/src/seal.rs`; `docs/golemdb-api.md` lists it as "one cell per earlier commit").
Nothing removes these cells, and pruning does not apply to them: they are live state, not history.

The cell itself is small. Most of the cost is how its trie rows are stored. A scan of `CellTrie`
in the control database after the run found 80,030 rows holding 22 MB of keys and values on
55,212 leaf pages, 226 MB: the pages are about 10% full. Rows are keyed by the commit that wrote
them; pruning removes most rows of each commit and leaves the few still in use, here the branches
above the `#roots` cells (67,441 of the rows), with a page almost to themselves. In the
100,000-entity database the same scan found the leaf pages 33% full. Why MDBX does not merge
these pages has not been established (by its source, it merges a page with a neighbour only when
both are under 25% full, and only when a delete touches one of them).

At one commit every 2 seconds, 1.4 KB per commit is about 60 MB a day and 22 GB a year. At the
soak's 17.5 commits per second it is 2.1 GB a day.

### Patterns found by the probes

67 probe runs on tmpfs (see [Probes](#probes)), pruning window 64, small values. Most patterns
came out flat against the empty-block baseline: key reuse, attribute names never seen before,
never-seen or long-prefix values on indexed attributes, a hot entity patched every block in
five ways, record IDs spread thinly, one term holding every entity, fill-and-empty cycles, and
sealed-then-discarded branches. Four did not:

- **Long-lived entities created among short-lived ones cost five times the space.** 1,000
  churning entities plus one never-deleted entity per block: 9.2 KB in use per long-lived entity,
  against 1.8 KB when the same entities are created in one block (`Cell` 3.3 KB against 0.38 KB,
  `CellTrie` 5.9 KB against 1.4 KB). An empty record costs 5.7 KB this way. Record IDs are
  allocated in order, so entities created together are neighbours in `Cell` and in `CellTrie`;
  when the short-lived ones are deleted, the long-lived ones keep their pages, about 12% full.
  The space is not reclaimed later.
- **Some queries cost in proportion to the data, not the result.** At 10,000 / 100,000 / 300,000
  entities: a range or `Exists` over a unique attribute 20 / 92 / 250 ms; sorting a term that
  holds every entity, limit 10, 6 / 62 / 200 ms; `And(unique = 7, range)` returning one record
  14 / 54 / 82 ms. A count or an empty intersection of two half-size terms took 3.7 ms at
  300,000, and `Eq` on a unique value 2 µs at every size. Queries are not metered at this
  commit.
- **Blocks with more than 40,000 cell changes outrun the pruner.** The pruner deletes at most
  40,000 rows per table per commit. With 60,002 cell changes per commit `CellChangeSet` grew by
  exactly 20,002 rows per commit (2.0 MB of in-use space per commit) for as long as the load
  lasted; with 32,001 it stayed flat. Not run: whether the backlog drains when the load stops.
- **Sealed branches that are neither committed nor discarded stay in memory:** about 88 KB each
  with 10 creates (217 MiB after 2,500 blocks). Discarding them keeps memory flat. This is the
  host's memory, not the database file.

The commands are in the probe list; each run's first log line holds its parameters.

### File growth with large payloads

In every run with the Arkiv-like shape the file grows well past the data in use before it stops:
MDBX's free list grows while new pages are still taken from the end of the file.

- 100,000 entities: the file stopped at 12.03 GiB with 1.9 GiB in use, at commit 27,000.
- 10,000 entities (`soak-small.toml`, 3- and 4-minute runs): 0.34–0.36 GiB in use and tables
  flat, with the file at 1.10 GiB and still growing by 120 KiB per commit at commit 6,590. These
  runs ended before the file could level off.
- Controls at 10,000 entities and 3,000 commits: with every payload under 1.5 KB (inline in a
  4 KiB page) the free list stayed at 23 MiB and the file at 256 MiB; with `page_size = 16384`
  the file stayed at 416 MiB from commit 1,000 on, but MDBX wrote 8.4 MB per block instead of
  4.3; with 65536, 464 MiB and 16.5 MB per block. Without the table-statistics child the page
  counts were identical, so the loader's reader is not the cause.

So the slack comes from values spanning several pages, which need a run of adjacent free pages.
What sets its final size (here five times the data in use) has not been established.

### Other numbers from the 10,000-entity runs

27.6 blocks per second on disk (about 45 on tmpfs); block time p50 31 ms, p99 85 ms; 4.3 MB
written per block (confirmed by `/proc/diskstats`) for 0.2 MB of payload; 36 KB in use per
entity, against 19.5 KB at 100,000 entities, because the history of the last 256 commits is a
fixed cost.
