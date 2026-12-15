# Data generator

The tests use golemdb's load generator, `crates/bench/load` in [Arkiv-Network/golemdb](https://github.com/Arkiv-Network/golemdb). It is deterministic: one scenario file and one seed always give the same blocks of operations, so Arkiv and golemdb receive identical input. It runs today for a fixed number of blocks; the last section lists what it needs for open-ended tests.

Read from the source at golemdb `a4a7388`.

## Scenario file

One TOML file describes a test: the seed, the database settings (hash, limits, pruning window), the record shape, the workload and the queries. The scenarios in use are `arkiv-10k`, `arkiv` and `arkiv-large`. They share one shape and one set of queries and differ in the number of blocks.

## Records

A record has a 32-byte key and a set of cells. The key is pseudo-random and unique per seed and record number. Cells are either attributes, which are indexed, or fields, which are not.

| Cell option | Choices |
| --- | --- |
| Type | `u64`, `str`, or `bytes` (fields only) |
| Distribution | `uniform`, `zipf` (a few hot values, exponent 1), or `unique` (never repeats) |
| Cardinality | The number of distinct values |
| Length | Fixed, or weighted ranges drawn uniformly |

`bytes` values are random, so they do not compress.

The shape used by all three scenarios:

| Cell | Type and length | Values |
| --- | --- | --- |
| `project` | `str`, 16 | 50, zipf: the top value is on about 22% of records |
| `entityType` | `str`, 12 | 10, uniform |
| `id` | `str`, 36 | Unique |
| `created` | `u64` | Unique |
| `status` | `str`, 8 | 4, uniform |
| `ref` | `str`, 64 | 10,000, zipf |
| `$owner` | `str`, 40 | 10,000, zipf: the top value is on about 10% of records |
| `$expiresAt` | `u64` | 1,000,000, uniform |
| `payload` (field) | `bytes` | 1 to 4 KiB for 90% of records, 4 to 100 KiB for 10%; 7.6 KB on average |

`$expiresAt` is an ordinary attribute here. Nothing expires: a record leaves the database only through a delete operation.

## Workload

- **One writer.** It commits blocks one after another with no pause: begin, the operations, seal, commit.
- **Block groups.** The workload is a list of groups, each a block size and a repeat count, run in order. A fill block is 17 creates, about 130 KB of values. A steady-state block is 26 operations.
- **Mix.** Each operation is drawn from the group's weights: 35 create, 30 update, 35 delete in the steady state. An update or delete picks a random live record. If that record already has an operation in the same block, the operation becomes a create.
- **Updates are full size.** An update writes new values for every cell except the unique ones, including a new payload. It costs about as much data as a create.
- **No metering.** Every operation runs with an unlimited budget, pricing is zero and the per-record caps are off. The test measures engine work.
- **Time.** Generating a block is outside the block's measured time.

## Queries

- **When.** The 15 queries run between blocks, after the commits a scenario lists. No block is being written while they run.
- **Runs.** Each query runs 50 times, and stops early after 10 seconds.
- **Values by rank.** A query names a value by its rank in the attribute's distribution, not literally, so it means the same at any database size.
- **Random values.** `"random"` draws a new value for every run from the attribute's own distribution, so a run is not just the previous one read back from the page cache. The draws are seeded by scenario seed, commit and query, so both engines get the same ones.

## What it records

| File | One row per | Contents |
| --- | --- | --- |
| `commits.csv` | Commit, flushed at once | Operations, payload bytes, seal, commit and whole-block time, database size, bytes written, state root and index root |
| `queries.csv` | Query, each time the queries run | Records, matches, first run, median, slowest 1%, maximum |
| `tables.csv` | Table, every `table_log_every` commits | Entries, pages and size of each table, and the free space in the file |
| `summary.json` | Run, written at the end | The headline numbers a benchmark runner compares |

Bytes written come from different sources: MDBX's page counters for golemdb, and the process's write counter in `/proc` for Arkiv. They compare only roughly.

## How each engine is driven

Both engines are called through golemdb's public `Api`, with no node and no network.

- **golemdb:** the generator opens its MDBX store directly.
- **Arkiv:** the same generator, built against Arkiv's implementation of the `Api`. A patch of 65 changed lines replaces the three places where the generator reaches into MDBX: opening the store, the write counters and the table sizes.

## Needed for open-ended tests

| Today | Needed |
| --- | --- |
| Every block group has a repeat count, and the total is known up front | A last group that repeats without end |
| Queries run at commits listed in the scenario | Queries every N commits |
| `summary.json` is written after the last commit | A summary for a window of commits, written while the test runs |
| Every commit's row stays in memory until the end, about 70 bytes each: about 150 MB a day at 25 commits per second | Keep only the window the next summary needs |
| A start deletes the database it finds | Open an existing database and continue |
| The generator's state lives only in memory: the random stream, the unique counters and the list of live keys (32 bytes per record, 330 MB at 10.2 million records) | A checkpoint of that state at a commit, so a stopped or killed test continues instead of filling again |
| No pacing: the next block starts when the last one commits | Unchanged for database only; a full setup needs a rate set by block size and block period |

`commits.csv` and `queries.csv` are already flushed as they are written, so copying rows to ClickHouse during a test needs no change in the generator.

## Full setup

This generator calls the engine's API in-process, so it cannot load a node. A full-setup test needs the same shape and mix sent as transactions through the SDK. Arkiv's node soak has its own load script with a different record shape; porting this shape and mix to it is the first step, so that database-only and full-setup runs write the same data.
