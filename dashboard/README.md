# Soak dashboard

Shows, while a test runs, how far every machine is and whether all of them reach exactly the same
state. The panel is read-only and behind a login. Tests send their data to it with a token.

- `server.py`: receives traces, compares them block by block, serves the panel (`index.html`).
  Python standard library only. Runs in a container behind nginx.
- `push.py`: runs next to a test and sends its `trace.csv` and progress. The test does not depend
  on it: without a connection it retries, and the server tells it where to continue.
  With `--cgroup` it also limits the test's CPU time (below).
- `run-test.sh`: runs the loader and `push.py` together.

## Report a test

```sh
export DASHBOARD_URL=https://dashboard.example.org DASHBOARD_TOKEN_FILE=token
dashboard/run-test.sh <test name> <golemdb-soak binary> <config.toml> <db dir> <out dir>
```

Use the same test name on every machine: runs of one test are compared with the one that started
first. The settings that decide the input must be the same (see `loader/README.md`, "Reproducing a
run"); runs of another workload are shown but not compared. The machine's name comes from its
token. A run without data for 45 seconds is shown as silent.

## Share a test without the login

"Copy link without login" in the panel gives `/share/<id>`, with a random ID per test. Whoever has
the link sees that test, live and read-only, and no other; error texts are left out. To make a link
invalid, delete the test's row in the table `shares` of `metrics.sqlite`: the test gets a new ID.

## Keep all machines at the pace of the slowest

With `THROTTLE=1`, `run-test.sh` puts the loader in a cgroup of its own and `push.py` limits that
cgroup's CPU time. The loader does not know about it. No root is needed once systemd has started
the service with a delegated cgroup:

```sh
sudo systemd-run --unit=soak --uid=$USER -p Delegate=cpu -p DelegateSubgroup=control -p KillMode=mixed \
  -p TimeoutStopSec=300 --setenv=THROTTLE=1 --setenv=DASHBOARD_URL=... --setenv=DASHBOARD_TOKEN_FILE=... \
  $PWD/dashboard/run-test.sh <the arguments above, with absolute paths>
```

Every second the server answers how many blocks a run is ahead of the slowest one of the test.
The slowest gets 100 % of a core (no limit); the others get the share that keeps them about 2
blocks ahead. At 5 blocks ahead (`--ahead`) a run is frozen (`cgroup.freeze`) until the slowest gets
further, without a time limit: also if that machine failed, stopped or went silent. To let a test go
on without a machine, start it without `THROTTLE=1`. Without a connection the last limit stays. Set `blocks_per_second = 0`.

## Continue after a drive drops out

`soak-keeper.sh` (root, `soak-keeper.service`) is for a machine whose database drive can drop off
the bus. When the drive cannot be read for 30 seconds it reboots the machine (after 3 reboots
without a new block, once an hour); after every boot it checks the file system (`e2fsck -p`), mounts the drive
and continues the test with `--resume`. If the file system needs a check by hand it does nothing.
A test that ends while the drive is fine has failed or was stopped by hand, and is left alone until
`sudo soak-keeper.sh start`; `new` starts over at block 0. Its log is `/var/lib/soak-keeper/log`.

Settings, in `/etc/soak-keeper.conf`: `TEST RUN_AS DIR BINARY CONFIG DB OUT TOKEN URL DEVICE MOUNT`
(`NAME=value` lines). Only `DB` belongs on the drive that can fail: keep `DIR` and `OUT` elsewhere,
because the end of a file written just before is lost. `DIR` holds `run-test.sh` and `push.py`.

## History

`/var/lib/soak-dashboard/metrics.sqlite` keeps, for good, a row per run (`runs`: settings, status,
error, how far it was compared, first difference) and one per run every 10 seconds (`samples`:
block, speed, database size, entities, CPU allowed and used in % of a core, blocks ahead, CPU and
SSD temperature in °C, bytes read and written by the drive under the database since the test
started). Values that were not recorded yet at the time are NULL. The panel draws them from
`/api/history?name=<test>&minutes=<n>` (0: the whole test).

The table `storage` keeps MDBX's page counts per run and block: file size, pages allocated, free
and written (every `window_commits` blocks), and entries, tree depth and pages of every table
(every `tables_every` blocks). The loader reads them between two blocks, so runs with the same
settings count at the same blocks and are compared there. `since` is the first block `written`
counts from. A difference is shown as a warning: it means the files are laid out differently, for
instance after a restart of one machine, not that their data differs. For a full comparison of two
stopped databases see `loader/tools/dbfile.py`.

The disk totals come from the drive's counters in `/sys/dev/block/*/stat`, not from `write_bytes`
in `/proc/<pid>/io`: on Linux 7.0 that was 18 times too high (large folios are counted whole).
Other programs on the same drive are included.

```sh
sudo sqlite3 -readonly /var/lib/soak-dashboard/metrics.sqlite 'SELECT test, machine, status, block, same_until FROM runs'
```

## Install

Needs a host name with a certificate; replace `dashboard.example.org` in `nginx.conf`.

```sh
sudo install -d -o 64731 -g 64731 -m 750 /var/lib/soak-dashboard
sudo install -d -o 64731 -g www-data -m 2750 /var/lib/soak-dashboard-socket
sudo install -d /etc/soak-dashboard
python3 server.py new-token <machine>     # the token, then its line for the tokens file
sudoedit /etc/soak-dashboard/tokens       # one "<machine> <sha256>" line each
sudo chown root:64731 /etc/soak-dashboard/tokens && sudo chmod 640 /etc/soak-dashboard/tokens
echo "user:$(openssl passwd -6)" | sudo tee /etc/nginx/soak-dashboard.htpasswd
docker compose up -d --build              # also after a change to server.py or index.html
```

The container (`compose.yaml`) has no network: nginx reaches it through the socket file in
`/var/lib/soak-dashboard-socket`, which only the group `www-data` can open. It runs as user 64731
without capabilities, on a read-only file system, with limits on memory, CPU and processes. It can
write only its data and the socket, and sees nothing else of the machine. Docker starts it at boot.

The panel's login is checked by nginx, tokens by the dashboard; it stores only their hashes. nginx
answers a wrong password after 2 seconds and takes 10 panel requests at a time per address, so a
password that is easy to type (a few random words) is enough. The tokens have no such limit and
are long. After a change to the tokens file: `docker restart soak-dashboard`. Senders continue by
themselves.

Data is in `/var/lib/soak-dashboard/<test>/<machine>@<start>/`. To remove a test, delete its
directory and restart the container; its history stays in `metrics.sqlite`. In memory a run takes 80 bytes per block.
