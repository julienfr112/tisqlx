#!/usr/bin/env bash
# Dedicated TiDB for tisqlx tests: a standalone tidb-server (unistore, no PD/TiKV)
# on its own port, with TLS and a Unix socket. Never point tests at a shared server.
#
#   scripts/tidb.sh up | down | status | url
#   scripts/tidb.sh cluster-install | cluster-up | cluster-down | cluster-urls | cluster-url
#
# Uses the tidb-server binary from tiup (`tiup install tidb:$TIDB_VERSION`), or
# docker (`TIDB_RUNNER=docker`) with the pingcap/tidb image of the same version.
#
# `cluster-up` starts a real cluster for the cluster test tier with `tiup playground`:
# 2 TiDB, 1 PD, 1 TiKV, 1 TiFlash, every port shifted by $CLUSTER_PORT_OFFSET (10000)
# so it can run next to a default playground. It takes ~30 s and a few GB of RAM.
# CLUSTER_DB, CLUSTER_KV and CLUSTER_TIFLASH change the topology: `make bench-cluster`
# uses 1 TiDB and 3 TiKV (3 replicas, as in production), no TiFlash, at offset 20000.
#
#   scripts/tidb.sh cluster-stop-db N | cluster-start-db N
#
# Stop TiDB node N (0-based) of the cluster with SIGKILL, and start it again with the same
# command line (the playground does not restart it); for the node restart test.
#
#   scripts/tidb.sh rawkv-install | rawkv-up | rawkv-down | rawkv-pd
#   scripts/tidb.sh rawkv-stop-kv PORT | rawkv-start-kv PORT
#
# `rawkv-up` starts the RawKV tier: a TiKV-only playground (1 PD, 1 TiKV, no TiDB) at port
# offset $RAWKV_PORT_OFFSET (30000), with `storage.enable-ttl` so TTLs can be tested. That
# setting (API V1TTL) is for RawKV-only clusters (kvproto: "only available to RawKV").
# RAWKV_KV sets the number of TiKV: `make db-rawkv3` runs 3 at offset 35000 for the failover
# tests, which stop and restart the TiKV listening on PORT as above.
#
# `cluster-install` and `rawkv-install` download the tiup components up front, retrying: the
# tiup mirror now and then serves a root.json that fails signature checks ("no trusted root in
# the local manifests"), and a playground that has to download a component itself then dies.
set -euo pipefail

TIDB_VERSION="${TIDB_VERSION:-v8.5.8}"
TIDB_PORT="${TIDB_PORT:-4100}"
# Follows TIDB_PORT (4100 -> 10180), so two instances on different ports don't mistake each
# other for "already running".
TIDB_STATUS_PORT="${TIDB_STATUS_PORT:-$((TIDB_PORT + 6080))}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
STATE="${TIDB_STATE_DIR:-$ROOT/target/tidb}"
SOCKET="$STATE/tidb.sock"
RUNNER="${TIDB_RUNNER:-tiup}"
CONTAINER="tisqlx-tidb-$TIDB_PORT"

url() { echo "tidb://root@127.0.0.1:$TIDB_PORT"; }

wait_ready() {
  for _ in $(seq 1 120); do
    if curl -sf "http://127.0.0.1:$TIDB_STATUS_PORT/status" >/dev/null; then return 0; fi
    sleep 0.5
  done
  echo "TiDB did not become ready; see $STATE/tidb.log" >&2
  return 1
}

# A test CA and a server certificate it signed, valid for the IP 127.0.0.1 only (no host name):
# the live tests check `verify-ca` (which ignores the name, so `localhost` passes) and
# `verify-identity` (127.0.0.1 passes, `localhost` fails) against it. Kept across restarts.
make_certs() {
  local dir="$1"
  [ -f "$dir/server.pem" ] && return 0
  mkdir -p "$dir"
  openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 3650 \
    -subj /CN=tisqlx-test-ca -addext basicConstraints=critical,CA:TRUE \
    -addext keyUsage=critical,keyCertSign,cRLSign -keyout "$dir/ca.key" -out "$dir/ca.pem" 2>/dev/null
  openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -subj /CN=tisqlx-test-server \
    -keyout "$dir/server.key" -out "$dir/server.csr" 2>/dev/null
  printf 'subjectAltName=IP:127.0.0.1\nbasicConstraints=CA:FALSE\nkeyUsage=digitalSignature\nextendedKeyUsage=serverAuth\n' \
    >"$dir/server.ext"
  openssl x509 -req -in "$dir/server.csr" -CA "$dir/ca.pem" -CAkey "$dir/ca.key" -CAcreateserial -days 3650 \
    -extfile "$dir/server.ext" -out "$dir/server.pem" 2>/dev/null
  chmod 644 "$dir"/*.key # read by the container's user too
}

up() {
  mkdir -p "$STATE"
  if curl -sf "http://127.0.0.1:$TIDB_STATUS_PORT/status" >/dev/null; then
    echo "TiDB already running: $(url)"; return 0
  fi
  make_certs "$STATE/tls"
  # The certificates' directory as the server sees it.
  local tls="$STATE/tls"
  [ "$RUNNER" = docker ] && tls=/tls
  cat >"$STATE/tidb.toml" <<TOML
[security]
ssl-cert = "$tls/server.pem"
ssl-key = "$tls/server.key"
TOML
  case "$RUNNER" in
    tiup)
      local bin="${TIDB_SERVER:-$HOME/.tiup/components/tidb/$TIDB_VERSION/tidb-server}"
      [ -x "$bin" ] || { echo "missing $bin: run \`tiup install tidb:$TIDB_VERSION\` or set TIDB_RUNNER=docker" >&2; exit 1; }
      rm -f "$SOCKET"
      nohup "$bin" -P "$TIDB_PORT" -status "$TIDB_STATUS_PORT" --host 127.0.0.1 --status-host 127.0.0.1 \
        --store unistore --path "$STATE/data" --socket "$SOCKET" \
        --config "$STATE/tidb.toml" --log-file "$STATE/tidb.log" >"$STATE/stdout.log" 2>&1 &
      echo $! >"$STATE/tidb.pid"
      ;;
    docker)
      docker run -d --rm --name "$CONTAINER" \
        -p "127.0.0.1:$TIDB_PORT:4000" -p "127.0.0.1:$TIDB_STATUS_PORT:10080" \
        -v "$STATE/tidb.toml:/tidb.toml:ro" -v "$STATE/tls:/tls:ro" \
        "pingcap/tidb:$TIDB_VERSION" --store unistore --path /data --config /tidb.toml >/dev/null
      ;;
    *) echo "unknown TIDB_RUNNER=$RUNNER" >&2; exit 1 ;;
  esac
  wait_ready
  echo "TiDB $TIDB_VERSION ready: $(url)"
}

down() {
  case "$RUNNER" in
    tiup)
      if [ -f "$STATE/tidb.pid" ]; then
        kill "$(cat "$STATE/tidb.pid")" 2>/dev/null || true
        rm -f "$STATE/tidb.pid"
      fi
      ;;
    docker) docker rm -f "$CONTAINER" >/dev/null 2>&1 || true ;;
  esac
}

CLUSTER_PORT_OFFSET="${CLUSTER_PORT_OFFSET:-10000}"
CLUSTER_DB="${CLUSTER_DB:-2}"
CLUSTER_KV="${CLUSTER_KV:-1}"
CLUSTER_TIFLASH="${CLUSTER_TIFLASH:-1}"
# Per offset, so a benchmark cluster and the test cluster can run side by side.
CLUSTER_STATE="$ROOT/target/tidb-cluster-$CLUSTER_PORT_OFFSET"

# One URL per TiDB node, comma-separated (the cluster tests' TISQLX_TEST_CLUSTER).
cluster_urls() {
  local urls=()
  for i in $(seq 0 $((CLUSTER_DB - 1))); do urls+=("tidb://root@127.0.0.1:$((4000 + i + CLUSTER_PORT_OFFSET))"); done
  (IFS=,; echo "${urls[*]}")
}

# One tisqlx URL listing every TiDB node.
cluster_url() {
  local hosts=()
  for i in $(seq 0 $((CLUSTER_DB - 1))); do hosts+=("127.0.0.1:$((4000 + i + CLUSTER_PORT_OFFSET))"); done
  (IFS=,; echo "tidb://root@${hosts[*]}")
}

# Runs tiup with the given arguments, up to 3 times (see the header on the tiup mirror).
tiup_retry() {
  local i
  for i in 1 2 3; do
    tiup "$@" && return 0
    echo "tiup $* failed (attempt $i of 3)" >&2
    [ "$i" -lt 3 ] && sleep $((i * 10))
  done
  return 1
}

# Waits up to $2 seconds for the readiness check $1, giving up early if the playground
# started with pid $3 exits. 0 once ready.
wait_playground() {
  local check="$1" seconds="$2" pid="$3"
  for _ in $(seq 1 $((seconds / 2))); do
    if "$check"; then return 0; fi
    kill -0 "$pid" 2>/dev/null || { echo "tiup playground exited" >&2; return 1; }
    sleep 2
  done
  return 1
}

port_busy() { (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null; }

# Ready once TiDB answers on its status port and PD lists every TiKV and TiFlash store as Up.
cluster_ready() {
  curl -sf "http://127.0.0.1:$((10080 + CLUSTER_PORT_OFFSET))/status" >/dev/null || return 1
  local up
  up=$(curl -sf "http://127.0.0.1:$((2379 + CLUSTER_PORT_OFFSET))/pd/api/v1/stores" | grep -o '"state_name": *"Up"' | wc -l)
  [ "$up" -ge $((CLUSTER_KV + CLUSTER_TIFLASH)) ]
}

cluster_up() {
  if cluster_ready; then echo "cluster already running: $(cluster_urls)"; return 0; fi
  # Refuse to start over someone else's ports (e.g. another project's playground).
  for p in 4000 4001 2379 2380 20160 20180 3930 3931 9000 8234 10080 10081; do
    if port_busy $((p + CLUSTER_PORT_OFFSET)); then
      echo "port $((p + CLUSTER_PORT_OFFSET)) is in use; set CLUSTER_PORT_OFFSET to another value" >&2
      exit 1
    fi
  done
  mkdir -p "$CLUSTER_STATE"
  # No `--tag`: the playground then deletes its data directory itself when it exits.
  nohup tiup playground "$TIDB_VERSION" --db "$CLUSTER_DB" --kv "$CLUSTER_KV" --pd 1 --tiflash "$CLUSTER_TIFLASH" \
    --without-monitor --port-offset "$CLUSTER_PORT_OFFSET" >"$CLUSTER_STATE/playground.log" 2>&1 &
  echo $! >"$CLUSTER_STATE/playground.pid"
  if wait_playground cluster_ready 240 $!; then echo "cluster ready: $(cluster_urls)"; return 0; fi
  echo "cluster did not become ready; see $CLUSTER_STATE/playground.log" >&2
  return 1
}

# Download the playground and its components. `cluster-up` would fetch them too, but inside
# its readiness wait: on a machine without them (CI) that wait then runs out.
cluster_install() {
  tiup_retry install playground "tidb:$TIDB_VERSION" "pd:$TIDB_VERSION" "tikv:$TIDB_VERSION" "tiflash:$TIDB_VERSION"
}

# Stops (SIGKILL, as in a crash) the server whose command line is a path ending in "$2 ..." and
# saves its command line and working directory under $1, for `restart_proc`. The playground
# notices ("quit") but keeps the rest of the cluster running.
stop_proc() {
  local state="$1" pattern="$2" pid
  pid="$(pgrep -f -- "^[^ ]*$pattern " | head -1 || true)"
  [ -n "$pid" ] || { echo "no process matches '$pattern'" >&2; return 1; }
  mkdir -p "$state"
  cat "/proc/$pid/cmdline" >"$state/cmdline"
  readlink "/proc/$pid/cwd" >"$state/cwd"
  rm -f "$state/pid"
  kill -9 "$pid"
  for _ in $(seq 1 40); do kill -0 "$pid" 2>/dev/null || return 0; sleep 0.25; done
  echo "process $pid did not exit" >&2
  return 1
}

# Starts a process stopped by `stop_proc` again, with the same command line (same ports and data
# directory). It is no longer the playground's child: its pid goes in $1/pid for the `*-down`
# actions to stop it.
restart_proc() {
  local state="$1" pattern="$2" args=()
  [ -f "$state/cmdline" ] || { echo "nothing stopped in $state" >&2; return 1; }
  if pgrep -f -- "^[^ ]*$pattern " >/dev/null; then return 0; fi
  mapfile -d '' args <"$state/cmdline"
  (cd "$(cat "$state/cwd")" || exit 1; nohup "${args[@]}" >/dev/null 2>&1 & echo $! >"$state/pid")
}

# Stops the processes `restart_proc` started under the directory $1.
# SIGKILL: the playground deletes their data next, and a TiKV left without its PD can hang
# on SIGTERM.
stop_restarted() {
  local f pid
  for f in "$1"/restarted-*/pid; do
    [ -f "$f" ] || continue
    pid="$(cat "$f")"
    kill -9 "$pid" 2>/dev/null || continue
    for _ in $(seq 1 40); do kill -0 "$pid" 2>/dev/null || break; sleep 0.25; done
  done
  rm -rf "$1"/restarted-*
}

# TiDB node $1 (0-based) of the cluster tier, on port 4000 + $1 + offset.
cluster_db_port() { echo $((4000 + ${1:?TiDB node number} + CLUSTER_PORT_OFFSET)); }

cluster_stop_db() {
  stop_proc "$CLUSTER_STATE/restarted-db-$1" "tidb-server -P $(cluster_db_port "$1")"
}

# Waits until the node answers on its status port (10080 + $1 + offset), as `cluster-up` does.
cluster_start_db() {
  restart_proc "$CLUSTER_STATE/restarted-db-$1" "tidb-server -P $(cluster_db_port "$1")"
  local status=$((10080 + $1 + CLUSTER_PORT_OFFSET))
  for _ in $(seq 1 120); do
    if curl -sf "http://127.0.0.1:$status/status" >/dev/null; then return 0; fi
    sleep 0.5
  done
  echo "TiDB node $1 did not come back" >&2
  return 1
}

cluster_down() {
  stop_restarted "$CLUSTER_STATE"
  if [ -f "$CLUSTER_STATE/playground.pid" ]; then
    local pid
    pid="$(cat "$CLUSTER_STATE/playground.pid")"
    kill "$pid" 2>/dev/null || true
    # The playground stops its components one by one (TiFlash takes a while), then deletes
    # its data directory: wait for that.
    for _ in $(seq 1 90); do kill -0 "$pid" 2>/dev/null || break; sleep 1; done
    rm -f "$CLUSTER_STATE/playground.pid"
  fi
}

RAWKV_PORT_OFFSET="${RAWKV_PORT_OFFSET:-30000}"
RAWKV_KV="${RAWKV_KV:-1}"
RAWKV_STATE="$ROOT/target/rawkv-$RAWKV_PORT_OFFSET"

rawkv_pd() { echo "127.0.0.1:$((2379 + RAWKV_PORT_OFFSET))"; }

# Ready once PD lists every TiKV store as Up and has a region.
rawkv_ready() {
  local up
  up=$(curl -sf "http://$(rawkv_pd)/pd/api/v1/stores" | grep -o '"state_name": *"Up"' | wc -l)
  [ "$up" -ge "$RAWKV_KV" ] || return 1
  curl -sf "http://$(rawkv_pd)/pd/api/v1/regions/count" | grep -q '"count": *[1-9]'
}

rawkv_install() {
  tiup_retry install playground "pd:$TIDB_VERSION" "tikv:$TIDB_VERSION"
}

rawkv_up() {
  if rawkv_ready; then echo "RawKV cluster already running: PD $(rawkv_pd)"; return 0; fi
  for p in 2379 2380 $(seq 20160 $((20159 + RAWKV_KV))) $(seq 20180 $((20179 + RAWKV_KV))); do
    if port_busy $((p + RAWKV_PORT_OFFSET)); then
      echo "port $((p + RAWKV_PORT_OFFSET)) is in use; set RAWKV_PORT_OFFSET to another value" >&2
      exit 1
    fi
  done
  mkdir -p "$RAWKV_STATE"
  cat >"$RAWKV_STATE/tikv.toml" <<TOML
[storage]
api-version = 1
enable-ttl = true
TOML
  nohup tiup playground "$TIDB_VERSION" --mode tikv-slim --kv "$RAWKV_KV" --pd 1 --without-monitor \
    --kv.config "$RAWKV_STATE/tikv.toml" --port-offset "$RAWKV_PORT_OFFSET" \
    >"$RAWKV_STATE/playground.log" 2>&1 &
  echo $! >"$RAWKV_STATE/playground.pid"
  if wait_playground rawkv_ready 300 $!; then echo "RawKV cluster ready: PD $(rawkv_pd)"; return 0; fi
  echo "RawKV cluster did not become ready; see $RAWKV_STATE/playground.log" >&2
  return 1
}

# The TiKV store of the RawKV tier listening on port $1 (as in PD's store list).
rawkv_stop_kv() {
  stop_proc "$RAWKV_STATE/restarted-kv-${1:?TiKV port}" "tikv-server --addr=127.0.0.1:$1"
}

# Returns once PD lists every store as Up again.
rawkv_start_kv() {
  restart_proc "$RAWKV_STATE/restarted-kv-${1:?TiKV port}" "tikv-server --addr=127.0.0.1:$1"
  for _ in $(seq 1 60); do
    if rawkv_ready; then return 0; fi
    sleep 1
  done
  echo "TiKV on port $1 did not come back" >&2
  return 1
}

rawkv_down() {
  stop_restarted "$RAWKV_STATE"
  if [ -f "$RAWKV_STATE/playground.pid" ]; then
    local pid
    pid="$(cat "$RAWKV_STATE/playground.pid")"
    kill "$pid" 2>/dev/null || true
    for _ in $(seq 1 60); do kill -0 "$pid" 2>/dev/null || break; sleep 1; done
    rm -f "$RAWKV_STATE/playground.pid"
  fi
}

case "${1:-}" in
  up) up ;;
  down) down ;;
  status) curl -sf "http://127.0.0.1:$TIDB_STATUS_PORT/status" && echo ;;
  url) url ;;
  cluster-install) cluster_install ;;
  cluster-up) cluster_up ;;
  cluster-down) cluster_down ;;
  cluster-urls) cluster_urls ;;
  cluster-stop-db) cluster_stop_db "${2:-}" ;;
  cluster-start-db) cluster_start_db "${2:-}" ;;
  cluster-url) cluster_url ;;
  rawkv-install) rawkv_install ;;
  rawkv-up) rawkv_up ;;
  rawkv-down) rawkv_down ;;
  rawkv-pd) rawkv_pd ;;
  rawkv-stop-kv) rawkv_stop_kv "${2:-}" ;;
  rawkv-start-kv) rawkv_start_kv "${2:-}" ;;
  *) echo "usage: $0 up|down|status|url|cluster-install|cluster-up|cluster-down|cluster-urls|cluster-url|cluster-stop-db N|cluster-start-db N|rawkv-install|rawkv-up|rawkv-down|rawkv-pd|rawkv-stop-kv PORT|rawkv-start-kv PORT" >&2; exit 2 ;;
esac
