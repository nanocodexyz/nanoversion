#!/usr/bin/env bash
# Fleet benchmark across machines: Postgres on one, nv-server serve processes on others,
# nanoversion-bench load generators on the rest. Run it from any machine that can ssh to all of them
# without a password (with sudo there). Ubuntu 22.04 or 24.04; Rust comes from rustup.
#
#   PG_HOST=10.0.0.1 SERVER_HOSTS="10.0.0.2 10.0.0.3" GEN_HOSTS="10.0.0.4 10.0.0.5" scripts/fleet-bench.sh all
#
# Optional variables:
#   SERVER_ADDRESSES   space-separated private IPs/hostnames matching SERVER_HOSTS for --advertise/--peers
#   EVENT_LOOPS        HTTP event loops per nv-server process (default: bounded 16)
#   WORKERS            blocking store/peer worker threads per nv-server process (default: bounded 128)
#   TEAM_REFS          number of team/* refs for build-repo and team workload (default: 64; sets NV_FLEET_REFS)
#   IDLE_TIMEOUT_MS    keep-alive idle timeout in ms (default: 600000 for 1M-connection runs)
#   WORKLOADS          comma-separated workloads: hot,team,team:N,reads,conns (default: hot,team,reads)
#
# Host sysctl guidance (applied by setup on every host; needed for 8,192+ agents and 1M connections):
#   fs.file-max=4194304 fs.nr_open=2097152 net.netfilter.nf_conntrack_max=2097152
#   net.core.somaxconn=65535 net.ipv4.tcp_max_syn_backlog=65535
#   net.ipv4.ip_local_port_range='10000 65000' net.ipv4.tcp_tw_reuse=1
#   net.ipv4.tcp_rmem='4096 16384 4194304' net.ipv4.tcp_wmem='4096 16384 4194304'
#   net.core.rmem_max=16777216 net.core.wmem_max=16777216
#
# Steps: setup (packages, rustup, clone, build, kernel limits on every host), postgres (install, tune,
# create role and database), build-repo (seed the repository once), run (every server count x agent
# count, every generator starting each row at the same wall-clock moment), report (sum the JSON rows).
# Servers are spread round-robin over SERVER_HOSTS and forward lands to the owner of each ref (--peers --advertise).
# A host named "local" runs on this machine without ssh, so the whole flow can be tried on one box.
set -euo pipefail

PG_HOST="${PG_HOST:?set PG_HOST}"
SERVER_HOSTS="${SERVER_HOSTS:?set SERVER_HOSTS (space separated)}"
SERVER_ADDRESSES="${SERVER_ADDRESSES:-}"
GEN_HOSTS="${GEN_HOSTS:?set GEN_HOSTS (space separated)}"
PG_ADDRESS="${PG_ADDRESS:-$PG_HOST}"
SSH_USER="${SSH_USER:-$(id -un)}"
REPO_URL="${REPO_URL:-https://github.com/nanocodexyz/nanoversion}"
REV="${REV:-master}"
SERVERS="${SERVERS:-1 2 4 8}"
AGENTS="${AGENTS:-128 1024 8192}"
SECONDS_PER_ROW="${SECONDS_PER_ROW:-30}"
WORKLOADS="${WORKLOADS:-hot,team,reads}"
TEAM_REFS="${TEAM_REFS:-64}"
FILES="${FILES:-100000}"
HISTORY="${HISTORY:-10000}"
PG_TLS="${PG_TLS:-disable}"
POOL_CONNECTIONS="${POOL_CONNECTIONS:-128}"
EVENT_LOOPS="${EVENT_LOOPS:-16}"
WORKERS="${WORKERS:-128}"
IDLE_TIMEOUT_MS="${IDLE_TIMEOUT_MS:-600000}"
LAND_MAILBOX="${LAND_MAILBOX:-16384}"
PORT_BASE="${PORT_BASE:-7400}"
OUT="${OUT:-fleet-$(date +%Y%m%d-%H%M%S).jsonl}"
STATE="${STATE:-.fleet-bench-state}"
DIR='$HOME/nanoversion-fleet'
BIN="$DIR/src/target/release"

on() {
  local host="$1"
  shift
  if [ "$host" = local ]; then
    bash -c "$*"
  else
    ssh -o BatchMode=yes -o StrictHostKeyChecking=accept-new "$SSH_USER@$host" "$*"
  fi
}

all_hosts() {
  printf '%s\n' "$PG_HOST" $SERVER_HOSTS $GEN_HOSTS | sort -u
}

first_gen() {
  echo $GEN_HOSTS | awk '{print $1}'
}

password() {
  if [ ! -s "$STATE.password" ]; then
    echo "nv-bench-$(date +%s)-$RANDOM" > "$STATE.password"
  fi
  cat "$STATE.password"
}

pg_url() {
  if [ "$PG_TLS" = disable ]; then
    echo "postgres://nv@$PG_ADDRESS:5432/nv?sslmode=disable"
  else
    echo "postgres://nv@$PG_ADDRESS:5432/nv?sslmode=verify-full&sslrootcert=$DIR/pg-ca.pem"
  fi
}

setup_host() {
  local host="$1"
  on "$host" "set -e
    sudo DEBIAN_FRONTEND=noninteractive apt-get update -qq
    sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -qq build-essential git curl ca-certificates python3 >/dev/null
    if [ ! -x \$HOME/.cargo/bin/cargo ] && ! command -v cargo >/dev/null; then
      curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal >/dev/null
    fi
    export PATH=\$HOME/.cargo/bin:\$PATH
    mkdir -p $DIR /tmp/nv-fleet
    if [ ! -d $DIR/src/.git ]; then git clone -q $REPO_URL $DIR/src; fi
    cd $DIR/src
    git fetch -q origin
    git checkout -q --detach origin/$REV 2>/dev/null || git checkout -q --detach $REV
    cargo build --release -q -p nv-server -p nanoversion-bench
    sudo sysctl -q -w fs.file-max=4194304 fs.nr_open=2097152 net.netfilter.nf_conntrack_max=2097152 \
      net.core.somaxconn=65535 net.ipv4.tcp_max_syn_backlog=65535 \
      net.ipv4.ip_local_port_range='10000 65000' net.ipv4.tcp_tw_reuse=1 \
      net.ipv4.tcp_rmem='4096 16384 4194304' net.ipv4.tcp_wmem='4096 16384 4194304' \
      net.core.rmem_max=16777216 net.core.wmem_max=16777216 \
      kernel.threads-max=4194304 vm.max_map_count=1048576 kernel.pid_max=4194304 >/dev/null 2>&1 || true
    echo \"$host at \$(git rev-parse --short=12 HEAD), \$(nproc) cores, \$(awk '/MemTotal/ {print int(\$2/1048576)}' /proc/meminfo) GiB\""
}

setup() {
  for host in $(all_hosts); do
    setup_host "$host" &
  done
  wait
}

postgres() {
  local secret
  secret=$(password)
  on "$PG_HOST" "set -e
    sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -qq postgresql openssl >/dev/null
    CONF=\$(ls -d /etc/postgresql/*/main | tail -1)
    MEM_MB=\$(awk '/MemTotal/ {print int(\$2/1024)}' /proc/meminfo)
    SHARED=\$(( MEM_MB / 4 )); [ \$SHARED -gt 32768 ] && SHARED=32768
    printf '%s\n' \"listen_addresses = '*'\" 'max_connections = 4000' \"shared_buffers = \$(( SHARED ))MB\" \
      \"effective_cache_size = \$(( MEM_MB / 2 ))MB\" 'synchronous_commit = on' 'wal_compression = on' \
      'max_wal_size = 32GB' 'checkpoint_timeout = 15min' 'wal_buffers = 64MB' | sudo tee \$CONF/conf.d/nanoversion.conf >/dev/null
    if [ $PG_TLS != disable ]; then
      mkdir -p $DIR && cd $DIR
      openssl req -x509 -newkey rsa:2048 -nodes -days 30 -subj /CN=nv-bench-ca -keyout pg-ca.key -out pg-ca.pem 2>/dev/null
      openssl req -newkey rsa:2048 -nodes -subj /CN=$PG_ADDRESS -keyout pg.key -out pg.csr 2>/dev/null
      echo 'subjectAltName=DNS:$PG_ADDRESS,IP:$PG_ADDRESS' > san.ext
      openssl x509 -req -in pg.csr -CA pg-ca.pem -CAkey pg-ca.key -CAcreateserial -days 30 -extfile san.ext -out pg.pem 2>/dev/null \
        || { echo 'subjectAltName=DNS:$PG_ADDRESS' > san.ext; openssl x509 -req -in pg.csr -CA pg-ca.pem -CAkey pg-ca.key -CAcreateserial -days 30 -extfile san.ext -out pg.pem 2>/dev/null; }
      sudo install -o postgres -m 600 pg.key \$CONF/nv.key
      sudo install -o postgres -m 644 pg.pem \$CONF/nv.pem
      printf '%s\n' 'ssl = on' \"ssl_cert_file = '\$CONF/nv.pem'\" \"ssl_key_file = '\$CONF/nv.key'\" | sudo tee -a \$CONF/conf.d/nanoversion.conf >/dev/null
    fi
    sudo grep -q 'nanoversion bench' \$CONF/pg_hba.conf || echo 'host nv nv 0.0.0.0/0 scram-sha-256 # nanoversion bench' | sudo tee -a \$CONF/pg_hba.conf >/dev/null
    sudo systemctl restart postgresql 2>/dev/null || sudo service postgresql restart >/dev/null
    cd /tmp
    sudo -u postgres psql -qtAc 'DROP DATABASE IF EXISTS nv' >/dev/null
    sudo -u postgres psql -qtAc 'DROP ROLE IF EXISTS nv' >/dev/null
    sudo -u postgres psql -qtAc \"CREATE ROLE nv LOGIN PASSWORD '$secret'\" >/dev/null
    sudo -u postgres psql -qtAc 'CREATE DATABASE nv OWNER nv' >/dev/null
    echo \"postgres ready: \$(sudo -u postgres psql -qtAc 'show server_version')\""
  if [ "$PG_TLS" != disable ]; then
    on "$PG_HOST" "cat $DIR/pg-ca.pem" > "$STATE.ca.pem"
    for host in $SERVER_HOSTS $GEN_HOSTS; do
      on "$host" "mkdir -p $DIR && cat > $DIR/pg-ca.pem" < "$STATE.ca.pem"
    done
  fi
}

build_repo() {
  on "$(first_gen)" "NV_FLEET_REFS=$TEAM_REFS PGPASSWORD='$(password)' $BIN/nanoversion-bench --sections fleet --fleet-store '$(pg_url)' --fleet-build only \
    --files $FILES --history $HISTORY --work /tmp/nv-fleet --json 2>/tmp/nv-fleet/build.log" | grep '^{' | tee -a "$OUT"
}

server_address_for() {
  local slot="$1" hosts=($SERVER_HOSTS) addrs=()
  if [ -n "$SERVER_ADDRESSES" ]; then
    addrs=($SERVER_ADDRESSES)
    if [ "${#addrs[@]}" -ne "${#hosts[@]}" ]; then
      echo "SERVER_ADDRESSES count (${#addrs[@]}) must match SERVER_HOSTS count (${#hosts[@]})" >&2
      exit 2
    fi
  else
    addrs=("${hosts[@]}")
  fi
  local address="${addrs[$(( slot % ${#addrs[@]} ))]}"
  [ "$address" = local ] && address=127.0.0.1
  echo "$address"
}

server_list() {
  local count="$1" index=0 urls=()
  while [ "$index" -lt "$count" ]; do
    local address
    address=$(server_address_for "$index")
    urls+=("http://$address:$(( PORT_BASE + index ))")
    index=$(( index + 1 ))
  done
  local IFS=,
  echo "${urls[*]}"
}

start_servers() {
  local count="$1" hosts=($SERVER_HOSTS) peers secret
  peers=$(server_list "$count")
  secret=$(password)
  for index in $(seq 0 $(( count - 1 ))); do
    local host="${hosts[$(( index % ${#hosts[@]} ))]}"
    local address
    address=$(server_address_for "$index")
    local port=$(( PORT_BASE + index ))
    local advertise="http://$address:$port"
    on "$host" "mkdir -p /tmp/nv-fleet && sudo --preserve-env=HOME bash -c 'ulimit -n 1200000 2>/dev/null || ulimit -n 1048576; ulimit -u unlimited; \
      PGPASSWORD=$secret nohup $BIN/nv-server serve --listen 0.0.0.0:$port --store \"$(pg_url)\" --auth off \
      --event-loops $EVENT_LOOPS --workers $WORKERS --idle-timeout-ms $IDLE_TIMEOUT_MS \
      --connections-pending 65536 --land-mailbox $LAND_MAILBOX --pool-connections $POOL_CONNECTIONS --peers $peers --advertise $advertise \
      > /tmp/nv-fleet/serve-$index.log 2>&1 < /dev/null &'"
  done
  for url in ${peers//,/ }; do
    local tries=0
    until on "$(first_gen)" "curl -fsS $url/v1/health" >/dev/null 2>&1; do
      tries=$(( tries + 1 ))
      if [ "$tries" -gt 120 ]; then
        echo "server $url did not come up" >&2
        exit 1
      fi
      sleep 1
    done
  done
}

stop_servers() {
  for host in $SERVER_HOSTS; do
    on "$host" "sudo pkill -f 'nv-server [s]erve --listen 0.0.0.0:' || true"
  done
  sleep 2
}

run() {
  local gens=($GEN_HOSTS)
  for servers in $SERVERS; do
    stop_servers
    start_servers "$servers"
    local urls
    urls=$(server_list "$servers")
    for agents in $AGENTS; do
      local per=$(( (agents + ${#gens[@]} - 1) / ${#gens[@]} ))
      local start=$(( $(date +%s%3N) + 20000 ))
      echo "servers $servers, agents $agents: $per on each of ${#gens[@]} generators" >&2
      local index=0
      for gen in "${gens[@]}"; do
        on "$gen" "sudo --preserve-env=HOME bash -c 'ulimit -n 1200000 2>/dev/null || ulimit -n 1048576; ulimit -u unlimited; NV_FLEET_REFS=$TEAM_REFS $BIN/nanoversion-bench --sections fleet --fleet-urls $urls \
          --fleet-build off --fleet-agents $per --fleet-workloads $WORKLOADS --seconds $SECONDS_PER_ROW --fleet-start-at $start \
          --fleet-label gen$index --files $FILES --history $HISTORY --work /tmp/nv-fleet --json 2>/tmp/nv-fleet/gen-$index.log'" \
          | grep '^{' | sed "s/^{/{\"generator\":\"$gen\",\"total_agents\":$agents,/" >> "$OUT" &
        index=$(( index + 1 ))
      done
      wait
    done
  done
  stop_servers
}

report() {
  python3 - "$OUT" <<'EOF'
import collections
import json
import sys

rows = collections.defaultdict(list)
for line in open(sys.argv[1]):
    row = json.loads(line)
    if "workload" in row:
        rows[(row["servers"], row.get("total_agents", row["agents"]), row["workload"])].append(row)
print("| servers | agents | workload | ops/s, all generators | p50 ms, worst | p99 ms, worst | contended | server CPU ms per 1k ops |")
print("| --- | --- | --- | --- | --- | --- | --- | --- |")
for (servers, agents, workload), group in sorted(rows.items()):
    ops = sum(row["ops_per_s"] for row in group)
    operations = sum(row["operations"] for row in group)
    cpu = max(row["server_cpu_ms"] for row in group)
    p50 = max(row["p50_ms"] for row in group)
    p99 = max(row["p99_ms"] for row in group)
    contended = sum(row["contended"] for row in group)
    label = workload
    if workload == "conns":
        conns = sum(row.get("connections", 0) for row in group)
        bpc = max(row.get("bytes_per_conn", 0.0) for row in group)
        label = f"conns ({conns:,} open, {bpc:.0f} B/conn)"
    print(f"| {servers} | {agents} | {label} | {ops:,.0f} | {p50:.1f} | {p99:.1f} | {contended} | {cpu * 1000 / max(operations, 1):.0f} |")
EOF
}

case "${1:-all}" in
  setup) setup ;;
  postgres) postgres ;;
  build-repo) build_repo ;;
  run) run; report ;;
  report) report ;;
  all) setup; postgres; build_repo; run; report ;;
  *) echo "usage: $0 setup|postgres|build-repo|run|report|all" >&2; exit 2 ;;
esac
