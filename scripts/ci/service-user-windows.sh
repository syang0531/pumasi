#!/usr/bin/env bash
# The Windows agent without administrator (1.27): `pumasi service install
# --user` writes the current user's Run key and starts the agent at once.
#
#   1. start a control plane (local network mode),
#   2. install the agent with --user and a join ticket; it comes online,
#      `service status` says it runs,
#   3. `service logs` shows its log, and the Event Log has its start,
#   4. `service restart` brings it back, `service set` changes an option,
#   5. `service uninstall` stops it and removes the Run value.
#
# Nothing here needs administrator; the GitHub runner's shell has it
# anyway, so this checks what the user agent does, not that Windows lets a
# standard user do it (the Run key never needs administrator).
#
# Usage: service-user-windows.sh BINARY WORK_DIR
set -euo pipefail

BIN=$1
WORK=$2
rm -rf "$WORK"
mkdir -p "$WORK/bin"
WORK=$(cd "$WORK" && pwd)
AGENT_BIN="$WORK/bin/pumasi.exe"
cp "$BIN" "$AGENT_BIN"
CHOME="$WORK/cluster-home"
AHOME="$WORK/agent-home"
NODE=ci-user-node
nat() { cygpath -w "$1"; }
admin() { "$AGENT_BIN" --home "$(nat "$CHOME")" "$@"; }
# A command that hangs fails the step in minutes, not at the job timeout.
svc() { timeout 300 "$AGENT_BIN" --home "$(nat "$AHOME")" service "$@"; }

cleanup() {
  set +e
  svc uninstall --user >/dev/null 2>&1
  [ -n "${CLUSTER_PID:-}" ] && kill "$CLUSTER_PID" 2>/dev/null
}
trap cleanup EXIT

dump() {
  echo "=== cluster log ==="; tail -n 50 "$WORK/cluster.log" || true
  echo "=== agent log ==="; tail -n 80 "$AHOME/logs/agent.log" 2>/dev/null || true
  reg query 'HKCU\Software\Microsoft\Windows\CurrentVersion\Run' || true
  tasklist | grep -i pumasi || true
}

wait_until() { # description, command...
  local what=$1; shift
  for _ in $(seq 1 120); do
    if "$@" >/dev/null 2>&1; then return 0; fi
    sleep 1
  done
  echo "timed out waiting for: $what"
  admin status || true
  dump
  exit 1
}

node_online() { admin status | grep -E "^[0-9a-f]+ +$NODE +online"; }
node_offline() { ! node_online; }

echo "--- starting the control plane"
"$AGENT_BIN" --home "$(nat "$CHOME")" cluster start --net local --no-token --name ci-user --no-follow-binary \
  >"$WORK/cluster.log" 2>&1 &
CLUSTER_PID=$!
wait_until "the control plane" test -s "$CHOME/cluster/admin.ticket"
TICKET=$(admin token --ttl 1h)

echo "--- installing the agent for this user"
svc install --user --dry-run -- --net local --name "$NODE" --slots 1 | tee "$WORK/dry.txt"
grep -q "CurrentVersion\\\\Run" "$WORK/dry.txt"
svc install --user --ticket "$TICKET" -- --net local --name "$NODE" --slots 1 | tee "$WORK/install.txt"
grep -q "starts when they sign in" "$WORK/install.txt"
reg query 'HKCU\Software\Microsoft\Windows\CurrentVersion\Run' //v 'Pumasi agent' | tee "$WORK/run.txt"
grep -q -- "--user-session" "$WORK/run.txt"
wait_until "the node to come online" node_online
# No flag: the user agent is the only one installed, so it is the one.
svc status | tee "$WORK/status.txt"
grep -q "state: *Running" "$WORK/status.txt"
grep -q "options: *--net local --name $NODE --slots 1" "$WORK/status.txt"

echo "--- its log and the Event Log"
svc logs agent -n 30 | tee "$WORK/logs.txt"
grep -q "user session: started" "$WORK/logs.txt"
powershell -NoProfile -Command "Get-WinEvent -FilterHashtable @{LogName='Application'; ProviderName='Pumasi'} -MaxEvents 20 | Format-List TimeCreated,Id,Message" | tee "$WORK/events.txt"
grep -q "Pumasi agent started" "$WORK/events.txt"

echo "--- restart and set"
svc restart agent --user
wait_until "the node to come back after a restart" node_online
NODE=ci-user-node-b
svc set --user -- --name "$NODE" | tee "$WORK/set.txt"
wait_until "the node to come back under its new name" node_online

echo "--- uninstalling"
svc uninstall --user | tee "$WORK/uninstall.txt"
wait_until "the node to go offline" node_offline
if reg query 'HKCU\Software\Microsoft\Windows\CurrentVersion\Run' //v 'Pumasi agent' >/dev/null 2>&1; then
  echo "the Run value is still there"; exit 1
fi
if [ -e "$AHOME/agent/user-session.pid" ]; then
  echo "the session's pid file is still there"; exit 1
fi
if svc status --user; then
  echo "status says it runs after the uninstall"; exit 1
fi
echo "--- ok"
