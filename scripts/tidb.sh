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
#   scripts/tidb.sh rawkv-install | rawkv-up | rawkv-down | rawkv-pd
#
# `rawkv-up` starts the RawKV tier: a TiKV-only playground (1 PD, 1 TiKV, no TiDB) at port
# offset $RAWKV_PORT_OFFSET (30000), with `storage.enable-ttl` so TTLs can be tested. That
# setting (API V1TTL) is for RawKV-only clusters (kvproto: "only available to RawKV").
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

cluster_down() {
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
RAWKV_STATE="$ROOT/target/rawkv-$RAWKV_PORT_OFFSET"

rawkv_pd() { echo "127.0.0.1:$((2379 + RAWKV_PORT_OFFSET))"; }

# Ready once PD lists the TiKV store as Up and has a region for it.
rawkv_ready() {
  curl -sf "http://$(rawkv_pd)/pd/api/v1/stores" | grep -q '"state_name": *"Up"' || return 1
  curl -sf "http://$(rawkv_pd)/pd/api/v1/regions/count" | grep -q '"count": *[1-9]'
}

rawkv_install() {
  tiup_retry install playground "pd:$TIDB_VERSION" "tikv:$TIDB_VERSION"
}

rawkv_up() {
  if rawkv_ready; then echo "RawKV cluster already running: PD $(rawkv_pd)"; return 0; fi
  for p in 2379 2380 20160 20180; do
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
  nohup tiup playground "$TIDB_VERSION" --mode tikv-slim --kv 1 --pd 1 --without-monitor \
    --kv.config "$RAWKV_STATE/tikv.toml" --port-offset "$RAWKV_PORT_OFFSET" \
    >"$RAWKV_STATE/playground.log" 2>&1 &
  echo $! >"$RAWKV_STATE/playground.pid"
  if wait_playground rawkv_ready 300 $!; then echo "RawKV cluster ready: PD $(rawkv_pd)"; return 0; fi
  echo "RawKV cluster did not become ready; see $RAWKV_STATE/playground.log" >&2
  return 1
}

rawkv_down() {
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
  cluster-url) cluster_url ;;
  rawkv-install) rawkv_install ;;
  rawkv-up) rawkv_up ;;
  rawkv-down) rawkv_down ;;
  rawkv-pd) rawkv_pd ;;
  *) echo "usage: $0 up|down|status|url|cluster-install|cluster-up|cluster-down|cluster-urls|cluster-url|rawkv-install|rawkv-up|rawkv-down|rawkv-pd" >&2; exit 2 ;;
esac
