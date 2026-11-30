#!/usr/bin/env bash
# End-to-end check of the control plane and the remote API as OS services:
#
#   1. install the control plane as a system service (`service install
#      cluster`) in a home the invoking user owns, wait for its admin ticket
#      and read the status as that user,
#   2. install `pumasi ui --api-only` as a service and call the API with the
#      admin ticket,
#   3. restart the control plane's service and check both again,
#   4. move the API to another port with `pumasi service set ui` (the other
#      options stay) and read both services' options from `service status`,
#   5. restart both with `pumasi service restart`; on Windows, also a
#      control plane that ignores the stop, with `Restart-Service`,
#   6. uninstall both and check nothing is left running, nor their options
#      files.
#
# Usage: service-cluster.sh BINARY WORK_DIR
#
# Needs root (sudo) on Linux and macOS and an administrator shell on
# Windows.
set -euo pipefail

BIN=$1
WORK=$2
PORT=7499
PORT2=7498

case "$(uname -s)" in
  Linux*) OS=linux ;;
  Darwin*) OS=macos ;;
  MINGW* | MSYS* | CYGWIN*) OS=windows ;;
  *) echo "unsupported OS"; exit 1 ;;
esac

nat() { if [ "$OS" = windows ]; then cygpath -w "$1"; else echo "$1"; fi; }
as_root() { if [ "$OS" = windows ] || [ "$(id -u)" = 0 ]; then "$@"; else sudo "$@"; fi; }

rm -rf "$WORK"
mkdir -p "$WORK/home"
WORK=$(cd "$WORK" && pwd)
H="$WORK/home"

svc() { as_root "$BIN" --home "$(nat "$H")" service "$@"; }
pumasi() { "$BIN" --home "$(nat "$H")" "$@"; }

cleanup() {
  set +e
  svc uninstall ui >/dev/null 2>&1
  svc uninstall cluster >/dev/null 2>&1
}
trap cleanup EXIT

dump() {
  if [ "$OS" = linux ]; then
    sudo journalctl -u pumasi-cluster -u pumasi-ui --no-pager -n 120 || true
  fi
  for f in "$H"/logs/*.log; do
    [ -f "$f" ] && { echo "=== $f"; tail -n 80 "$f"; }
  done
  ls -la "$H" "$H/cluster" 2>/dev/null || true
  # What answers on the control plane's port, and what a client sees when
  # it calls (1.13: the Intel macOS runner once could not reach a
  # restarted control plane for 6 minutes; this says why next time).
  echo "=== processes"
  ps -axo pid,ppid,stat,lstart,command 2>/dev/null | grep -i "[p]umasi" || true
  if [ "$OS" != windows ]; then
    echo "=== sockets"
    as_root lsof -nP -iUDP -iTCP 2>/dev/null | grep -i pumasi || true
  else
    netstat -ano | grep -E ":7481|:$PORT" || true
  fi
  echo "=== a call with debug logs"
  local t=""
  command -v timeout >/dev/null && t="timeout 60"
  command -v gtimeout >/dev/null && t="gtimeout 60"
  PUMASI_LOG=pumasi=debug,iroh=debug,noq=info,warn $t \
    "$BIN" --home "$(nat "$H")" status 2>&1 | tail -n 120 || true
}

wait_until() { # description, command...
  local what=$1; shift
  local start=$SECONDS
  # The Intel macOS runners take a minute or more to answer after a start.
  for _ in $(seq 1 300); do
    if "$@" >"$WORK/last.txt" 2>&1; then
      # How long it took, when that was long: the Intel macOS flake.
      [ $((SECONDS - start)) -lt 15 ] || echo "($what took $((SECONDS - start)) s)"
      return 0
    fi
    sleep 1
  done
  echo "timed out waiting for: $what (after $((SECONDS - start)) s); the last try said:"
  cat "$WORK/last.txt" || true
  dump
  exit 1
}

api() { # path
  curl -fsS -H "Authorization: Bearer $(tr -d '\r\n' <"$H/cluster/admin.ticket")" \
    "http://127.0.0.1:$PORT/api/v1$1"
}
# The `options:` line of `service status ROLE` must hold a text.
status_has() { # role, text
  svc status "$1" | tee "$WORK/status.txt"
  grep -q -e "$2" "$WORK/status.txt"
}
# grep reads all of its input (no -q): under pipefail, a grep that quits at
# the first match leaves the writer on a closed pipe, and pumasi then fails
# with "failed printing to stdout: Broken pipe" (as on macOS in 1.22's CI).
cluster_up() { pumasi status | grep '^cluster ci-svc' >/dev/null; }
api_up() { api /status | grep '"cluster_name":"ci-svc"' >/dev/null; }

echo "--- installing the control plane as a service"
svc install cluster -- --net local --name ci-svc --bind 127.0.0.1:7481
wait_until "the admin ticket" test -r "$H/cluster/admin.ticket"
wait_until "the control plane to answer" cluster_up
pumasi status
# No join ticket is printed into a service's log at every start.
pumasi token ls | tee "$WORK/tokens.txt"
grep -q "no usable join tickets" "$WORK/tokens.txt"

echo "--- installing the remote API as a service"
svc install ui -- --api-only --listen "127.0.0.1:$PORT"
wait_until "the API" curl -fsS "http://127.0.0.1:$PORT/api/openapi.json"
wait_until "the API to reach the control plane" api_up
svc status

echo "--- restarting the control plane's service"
case $OS in
  linux) sudo systemctl restart pumasi-cluster ;;
  macos) sudo launchctl kickstart -k system/pumasi.cluster ;;
  windows) powershell -NoProfile -Command "Restart-Service pumasi-cluster" ;;
esac
sleep 2
wait_until "the control plane after a restart" cluster_up
wait_until "the API after the control plane restarted" api_up

echo "--- reading and changing the services' options"
# Kept in files in the home, which its owner (who the services run as on
# Linux and macOS) can read; what a service needs was added at install.
status_has cluster "options: *--net local --name ci-svc --bind 127.0.0.1:7481 --no-token"
status_has ui "options: *--api-only --listen 127.0.0.1:$PORT --no-open"
test -r "$H/control-plane.toml"
test -r "$H/ui.toml"
# Another port for the API: the service restarts there, still API only.
svc set ui -- --listen "127.0.0.1:$PORT2" | tee "$WORK/set.txt"
grep -q "restarted the ui service" "$WORK/set.txt"
OLD_PORT=$PORT
PORT=$PORT2
wait_until "the API on its new port" api_up
if curl -fsS "http://127.0.0.1:$OLD_PORT/api/openapi.json" >/dev/null 2>&1; then
  echo "the API still answers on the old port"; exit 1
fi
status_has ui "options: *--api-only --listen 127.0.0.1:$PORT --no-open"
# --dry-run shows the result and changes nothing.
svc set ui --dry-run -- --login-only | tee "$WORK/set.txt"
grep -q -e "--login-only" "$WORK/set.txt"
status_has ui "options: *--api-only --listen 127.0.0.1:$PORT --no-open\$"

echo "--- restarting every service with \`service restart\`"
# The control plane first; the API finds it again by itself.
svc restart | tee "$WORK/restart.txt"
grep -q "restarted the cluster service" "$WORK/restart.txt"
grep -q "restarted the ui service" "$WORK/restart.txt"
sleep 2
wait_until "the control plane after \`service restart\`" cluster_up
wait_until "the API after \`service restart\`" api_up

# The Windows service manager waits for ever for a service to stop, and
# PowerShell gives up on one that still reads "Running" 2 s after the stop.
# A control plane that ignores the stop is ended after 30 s, and
# Restart-Service, which saw "StopPending" all along, starts it again.
if [ "$OS" = windows ]; then
  echo "--- restarting a control plane that does not stop"
  key='HKLM:\SYSTEM\CurrentControlSet\Services\pumasi-cluster'
  cluster_pid() { svc status cluster | sed -n 's/^pid: *//p' | tr -d '\r'; }
  powershell -NoProfile -Command "New-ItemProperty -Path '$key' -Name Environment \
    -PropertyType MultiString -Value 'PUMASI_TEST_STOP_HANGS=1' -Force | Out-Null; \
    Restart-Service pumasi-cluster"
  wait_until "the control plane that will not stop" cluster_up
  hung=$(cluster_pid)
  powershell -NoProfile -Command "Remove-ItemProperty -Path '$key' -Name Environment; \
    Restart-Service pumasi-cluster"
  wait_until "the control plane after it was ended" cluster_up
  wait_until "the API after the control plane was ended" api_up
  now=$(cluster_pid)
  if [ -z "$hung" ] || [ "$hung" = "$now" ]; then
    echo "the control plane was not started again (pid $hung, now $now)"; dump; exit 1
  fi
  if ! grep -q "did not stop within" "$H/logs/cluster.log"; then
    echo "the control plane stopped by itself: the test's stop did not hang"; dump; exit 1
  fi
fi

echo "--- uninstalling"
svc uninstall ui
svc uninstall cluster
if svc status; then
  echo "a service is still reported as installed"; exit 1
fi
wait_until "the API to stop" sh -c "! curl -fsS http://127.0.0.1:$PORT/api/openapi.json"
if [ -e "$H/ui.toml" ] || [ -e "$H/control-plane.toml" ]; then
  echo "an options file is still there after the uninstall"; exit 1
fi
echo "--- ok"
