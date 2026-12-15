# Open-ended high-throughput tests for Arkiv and golemdb

2026-12-15 · Sieciech Czajka

Run the load benchmark against Arkiv and golemdb with no fixed end, on a pool of machines, and save every run's metrics so later runs can be compared with them. A test runs for as long as it is useful; we close it by hand when its machine is needed for a new one.

## Why

- **Today's load tests stop early.** The longest, `load-large`, ends after replacing 9% of its 10.2 million records.
- **Rates are known only for short runs:** 923 operations per second for Arkiv and 702 for golemdb over 10,000 commits.
- **Slow effects need long runs:** file growth, pruning falling behind deletes, memory creep. The one long run so far, 7.5 hours of Arkiv in November, found three problems that no short test had shown.

## What is soaked

A test covers one of two scopes. Runs are compared only within the same scope.

| Scope | What runs | What it shows |
| --- | --- | --- |
| Database only | The load generator calls the engine's API directly. No node, no network. | The engine's own limits at full rate. Arkiv and golemdb compare directly. |
| Full setup | A node producing blocks from transactions sent through the SDK, a follower syncing from it, and queries served while it writes. | Transaction inclusion time, blocks produced on schedule, follower lag and restart time. The rate is capped by the block size and block period. |

Database only comes first: its load generator and metrics exist for both engines. For the full setup, Arkiv has a node soak script to start from; whether golemdb's node has one is still to be checked.

## How a test runs

1. It takes a free machine from the pool and starts one engine at one commit, as database only or as a full setup.
2. It fills the database to 10.2 million records, then writes blocks of creates, updates and deletes with no end, at the highest rate its scope allows. Creates equal deletes, so the size stays constant.
3. Metrics are saved as it runs: throughput, block, seal and commit times, file size, bytes written, and the benchmark's 15 queries every 50,000 commits.
4. We close it by hand. Closing frees the machine; the metrics stay.

The generator, its record shape and what it needs for open-ended runs are described in [data-generator.md](data-generator.md).

The open-ended loader for golemdb is in [loader/](loader/README.md): it keeps a configurable number of entities in the database, purges expired ones each block, runs with pruning on, and reports whether the database stops growing.

## Saved metrics

Every run is kept in the benchmark runner's ClickHouse tables under its engine, commit, scenario and machine. Any two runs can be compared at the same commit count: Arkiv against golemdb, or a new release against the last one after the same amount of work.

## Machine pool

- **Machines:** identical, one test per machine, so runs are comparable. Proposed: four, each with 12 threads, 64 GB RAM and a 1 TB NVMe drive.
- **Rotation:** when the pool is full and a new test is needed, we choose a running test to close. Nothing closes by itself.
- **Drives are a running cost:** at the short run's rates an engine writes 9 to 10 TB a day. A 1 TB consumer drive, rated for about 600 TB written, lasts about two months at that rate.

## Work and decisions

- **Work for database only, about a week (estimate):** a block group that repeats without end in the load generator, an open-ended job with a close command in the runner, and copying result rows to ClickHouse while a test runs.
- **Decisions:** the pool's size and machine type (the monthly price is not confirmed), and a budget for replacement drives.
