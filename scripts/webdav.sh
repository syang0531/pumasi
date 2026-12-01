#!/usr/bin/env bash
# WebDAV at `/dav` of `pumasi ui` (1.26) against real clients: the litmus
# suite (basic, copymove, props, locks, http), a davfs2 mount (when run as
# root or with passwordless sudo), rclone (when installed) and curl; then
# sign-in with an S3 key, dataset sharing between two accounts (refused
# without a share, read with one, written with --write), and retention
# pruning old versions.
#
#   scripts/webdav.sh [--bin target/release/pumasi]
#
# Needs litmus and curl; davfs2 and rclone are used when present.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
bin=$root/target/release/pumasi
while [ $# -gt 0 ]; do
  case $1 in
    --bin) bin=$2; shift 2 ;;
    -h|--help) sed -n '2,11p' "$0"; exit 0 ;;
    *) echo "unknown option $1"; exit 2 ;;
  esac
done
bin=$(cd "$(dirname "$bin")" && pwd)/$(basename "$bin")
[ -x "$bin" ] || { echo "no pumasi binary at $bin (build it, or pass --bin)"; exit 2; }
for c in litmus curl; do
  command -v "$c" >/dev/null || { echo "webdav.sh needs $c"; exit 2; }
done
sudo=
[ "$(id -u)" = 0 ] || sudo=sudo

work=$(mktemp -d)
pids=()
mnt=$work/mnt
cleanup() {
  status=$?
  if mountpoint -q "$mnt" 2>/dev/null; then $sudo umount "$mnt" || true; fi
  for p in "${pids[@]}"; do kill "$p" 2>/dev/null || true; done
  if [ "$status" != 0 ]; then
    for f in "$work"/*.log; do [ -e "$f" ] && { echo "=== $f"; tail -n 60 "$f"; }; done
  fi
  $sudo rm -rf "$work" 2>/dev/null || rm -rf "$work"
}
trap cleanup EXIT

passed=0
ok() { passed=$((passed + 1)); echo "ok   $*"; }
fail() { echo "FAIL $*"; exit 1; }
wait_for() {
  local what=$1; shift
  for _ in $(seq 1 200); do
    if "$@" >/dev/null 2>&1; then return 0; fi
    sleep 0.5
  done
  fail "timed out waiting for $what"
}

export PUMASI_HOME=$work/admin
port=$(( 20000 + RANDOM % 20000 ))
uiport=$(( 40000 + RANDOM % 20000 ))
dav=http://127.0.0.1:$uiport/dav
"$bin" cluster start --net local --bind "127.0.0.1:$port" --no-token --name dav-e2e \
  >>"$work/cluster.log" 2>&1 &
pids+=($!)
wait_for "the control plane" "$bin" status
"$bin" ui --listen "127.0.0.1:$uiport" --no-open --max-upload 1GiB >>"$work/ui.log" 2>&1 &
pids+=($!)
wait_for "the dashboard" curl -fsS -o /dev/null "http://127.0.0.1:$uiport/healthz"
ticket=$(cat "$PUMASI_HOME/cluster/admin.ticket")

# code METHOD URL USER:PASS [curl args...]: the HTTP status.
code() {
  local m=$1 url=$2 cred=$3; shift 3
  curl -sS -o "$work/body" -w '%{http_code}' -X "$m" -u "$cred" "$@" "$url"
}

[ "$(curl -sS -o /dev/null -w '%{http_code}' -X PROPFIND "$dav/")" = 401 ] || fail "an anonymous PROPFIND was not asked to sign in"
[ "$(code PROPFIND "$dav/" "me:wrong" -H 'Depth: 0')" = 401 ] || fail "a wrong password was accepted"
"$bin" store mount "http://127.0.0.1:$uiport" >"$work/mount.txt"
grep -q "$dav/" "$work/mount.txt" || fail "pumasi store mount does not print the WebDAV URL"
ok "sign-in is required; pumasi store mount prints the steps"

# litmus: every suite, in a dataset of its own.
[ "$(code MKCOL "$dav/litmus" "admin:$ticket")" = 201 ] || fail "MKCOL of a dataset: $(cat "$work/body")"
(cd "$work" && litmus "$dav/litmus/" admin "$ticket") >"$work/litmus.log" 2>&1 || { cat "$work/litmus.log"; fail "litmus"; }
grep -E '^<- summary' "$work/litmus.log"
if grep -E '^<- summary' "$work/litmus.log" | grep -qv ' 0 failed'; then
  cat "$work/litmus.log"; fail "litmus reported failures"
fi
ok "litmus: basic, copymove, props, locks and http pass"

# davfs2: write, rename, delete and read back through a mount.
mkdir -p "$work/src"
head -c 3000000 /dev/urandom >"$work/src/random.bin"
echo "hello dav" >"$work/src/hello.txt"
if command -v mount.davfs >/dev/null && { [ -z "$sudo" ] || sudo -n true 2>/dev/null; }; then
  mkdir -p "$mnt"
  printf '%s admin %s\n' "$dav/" "$ticket" >"$work/secrets"
  chmod 600 "$work/secrets"
  # Newer kernels read folders in 32 KiB, more than davfs2's default buffer.
  printf 'secrets %s\nbuf_size 64\nuse_locks 1\n' "$work/secrets" >"$work/davfs2.conf"
  $sudo chown root:root "$work/secrets" "$work/davfs2.conf"
  domount() {
    $sudo mount -t davfs -o "conf=$work/davfs2.conf,uid=$(id -u),gid=$(id -g)" "$dav/" "$mnt" \
      >>"$work/davfs.log" 2>&1
  }
  domount || fail "mount -t davfs: $(cat "$work/davfs.log")"
  ls "$mnt" | grep -q litmus || fail "the mount does not list the datasets"
  mkdir "$mnt/mounted"
  mkdir -p "$mnt/mounted/sub/deeper"
  cp "$work/src/random.bin" "$mnt/mounted/sub/"
  cp "$work/src/hello.txt" "$mnt/mounted/"
  mv "$mnt/mounted/hello.txt" "$mnt/mounted/sub/deeper/renamed.txt"
  echo junk >"$mnt/mounted/junk.txt"
  rm "$mnt/mounted/junk.txt"
  $sudo umount "$mnt"
  domount || fail "mount -t davfs again"
  cmp -s "$work/src/random.bin" "$mnt/mounted/sub/random.bin" || fail "a file came back different through davfs2"
  [ "$(cat "$mnt/mounted/sub/deeper/renamed.txt")" = "hello dav" ] || fail "a renamed file is missing"
  [ ! -e "$mnt/mounted/junk.txt" ] || fail "a deleted file came back"
  $sudo umount "$mnt"
  "$bin" store ls mounted | grep -q mounted || fail "the mounted folder is not a dataset"
  ok "davfs2: mkdir, copy, rename, delete, read back after a remount"
else
  echo "skip davfs2 (not installed, or no root)"
fi

# rclone's WebDAV backend.
if command -v rclone >/dev/null; then
  pass=$(rclone obscure "$ticket")
  r() { rclone --webdav-url "$dav/" --webdav-user admin --webdav-pass "$pass" "$@"; }
  r copy "$work/src" :webdav:viarclone/ >"$work/rclone.log" 2>&1 || fail "rclone copy: $(cat "$work/rclone.log")"
  r check "$work/src" :webdav:viarclone/ >>"$work/rclone.log" 2>&1 || fail "rclone check: $(tail "$work/rclone.log")"
  ok "rclone copy and check over WebDAV"
else
  echo "skip rclone (not installed)"
fi

# An S3 key signs in too (id as the name, secret as the password).
read -r key_id key_secret <<<"$("$bin" s3 create-key --label webdav 2>/dev/null |
  awk '/access key id/ { id = $NF } /secret access key/ { s = $NF } END { print id, s }')"
[ -n "$key_secret" ] || fail "pumasi s3 create-key printed no key"
[ "$(code PROPFIND "$dav/" "$key_id:$key_secret" -H 'Depth: 1')" = 207 ] || fail "an S3 key could not sign in"
[ "$(code PROPFIND "$dav/" "$key_id:wrong" -H 'Depth: 1')" = 401 ] || fail "an S3 key with a wrong secret signed in"
ok "an S3 key signs in"

# Sharing: alice's dataset, bob's tickets.
tix() { "$bin" access create "$1" --role submitter --account "$1" 2>/dev/null | grep -o 'pumasiadmin[A-Za-z0-9]*' | head -n1; }
alice=$(tix alice)
bob=$(tix bob)
[ -n "$alice" ] && [ -n "$bob" ] || fail "pumasi access create printed no tickets"
[ "$(code MKCOL "$dav/alicedata" "alice:$alice")" = 201 ] || fail "alice's MKCOL: $(cat "$work/body")"
[ "$(code PUT "$dav/alicedata/a.txt" "alice:$alice" --data-binary 'from alice')" = 201 ] || fail "alice's PUT"
"$bin" store ls alicedata | grep -q alice || fail "alice's dataset is not hers"
st=$(code GET "$dav/alicedata/a.txt" "bob:$bob")
[ "$st" = 403 ] || [ "$st" = 404 ] || fail "bob read alice's dataset without a share ($st)"
code PROPFIND "$dav/" "bob:$bob" -H 'Depth: 1' >/dev/null
grep -q alicedata "$work/body" && fail "bob sees alice's dataset without a share"
PUMASI_ADMIN=$bob "$bin" store share alicedata bob >/dev/null 2>&1 && fail "bob shared alice's dataset with himself"
PUMASI_ADMIN=$alice "$bin" store share alicedata bob >/dev/null
[ "$(code GET "$dav/alicedata/a.txt" "bob:$bob")" = 200 ] || fail "bob cannot read a shared dataset"
[ "$(cat "$work/body")" = "from alice" ] || fail "bob read something else"
[ "$(code PUT "$dav/alicedata/b.txt" "bob:$bob" --data-binary 'from bob')" = 403 ] || fail "bob wrote with a read share"
PUMASI_ADMIN=$alice "$bin" store share alicedata bob --write >/dev/null
[ "$(code PUT "$dav/alicedata/b.txt" "bob:$bob" --data-binary 'from bob')" = 201 ] || fail "bob cannot write with a write share"
"$bin" store ls alicedata | tail -n1 | grep -q alice || fail "bob's version is not alice's"
PUMASI_ADMIN=$bob "$bin" store ls | grep -q alicedata || fail "pumasi store ls does not show bob the shared dataset"
PUMASI_ADMIN=$alice "$bin" store unshare alicedata bob >/dev/null
st=$(code GET "$dav/alicedata/a.txt" "bob:$bob")
[ "$st" = 403 ] || [ "$st" = 404 ] || fail "bob still reads after the share ended ($st)"
ok "sharing: refused without a share, read with one, written with --write (as the owner's)"

# Retention: four more versions, keep two; a pinned one stays.
"$bin" store pin alicedata >/dev/null 2>&1
pinned=$("$bin" store ls alicedata | awk 'NR > 1 { v = $2 } END { print v }')
for i in 1 2 3 4; do
  [ "$(code PUT "$dav/alicedata/n$i.txt" "alice:$alice" --data-binary "$i")" = 201 ] || fail "PUT n$i"
done
# Gateway writes replace their previous version unless it is pinned, so
# store versions through the CLI too.
for i in 1 2 3; do
  echo "$i" >"$work/v$i.txt"
  "$bin" store put alicedata "$work/v$i.txt" --account alice >/dev/null 2>&1
done
before=$("$bin" store ls alicedata | tail -n +2 | wc -l)
"$bin" store keep alicedata 2 >/dev/null 2>&1
"$bin" store prune alicedata --dry-run | grep -q alicedata || fail "prune --dry-run lists nothing"
"$bin" store prune alicedata >/dev/null
after=$("$bin" store ls alicedata | tail -n +2 | wc -l)
[ "$after" = 3 ] || fail "retention kept $after of $before versions (want the 2 newest and the pinned one)"
"$bin" store ls alicedata | awk 'NR > 1 { print $2 }' | grep -qx "$pinned" || fail "the pinned version was pruned"
"$bin" store settings alicedata | grep -qi "2" || fail "pumasi store settings does not show the retention"
ok "retention keeps the 2 newest versions and the pinned one"

echo "webdav.sh: $passed checks passed"
