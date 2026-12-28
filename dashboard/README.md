# Soak dashboard

Shows, while a test runs, how far every machine is and whether all of them reach exactly the same
state. The panel is read-only and behind a login. Tests send their data to it with a token.

- `server.py`: receives traces, compares them block by block, serves the panel (`index.html`).
  Python standard library only. Listens on 127.0.0.1 behind nginx.
- `push.py`: runs next to a test and sends its `trace.csv` and progress. The test does not depend
  on it: without a connection it retries, and the server tells it where to continue.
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

## Install

Needs a host name with a certificate; replace `dashboard.example.org` in `nginx.conf`.

```sh
sudo install -d /opt/soak-dashboard /etc/soak-dashboard
sudo install -m 644 server.py index.html /opt/soak-dashboard/
python3 server.py new-token <machine>     # the token, then its line for the tokens file
sudoedit /etc/soak-dashboard/tokens       # one "<machine> <sha256>" line each; chmod 600
echo "user:$(openssl passwd -6)" | sudo tee /etc/nginx/soak-dashboard.htpasswd
sudo install -m 644 soak-dashboard.service /etc/systemd/system/
sudo systemctl enable --now soak-dashboard
```

The panel's login is checked by nginx, tokens by the dashboard; it stores only their hashes. After
a change to the tokens file: `sudo systemctl restart soak-dashboard`. Senders continue by
themselves.

Data is in `/var/lib/soak-dashboard/<test>/<machine>@<start>/`. To remove a test, delete its
directory and restart the service. In memory a run takes 80 bytes per block.
