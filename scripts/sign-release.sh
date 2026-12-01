#!/bin/sh
# Signs a release (1.28): prints release.json for TAG's SHA256SUMS, signed
# with the Ed25519 key in $PUMASI_RELEASE_KEY (PKCS#8 PEM, as `pumasi
# release keygen` or `openssl genpkey -algorithm ed25519` makes it). Only
# openssl 3 is used, so the release workflow signs without running any
# binary. The format is the one `pumasi release sign` writes and every
# pumasi from 1.28 on checks (pumasi_proto::signing).
#
#   PUMASI_RELEASE_KEY="$(cat key.pem)" scripts/sign-release.sh v1.28.0 dist/SHA256SUMS > dist/release.json
#
# PUMASI_SIGN_DAYS sets how long the signature holds (default 45 days; the
# workflow signs the newest release again every week).
set -eu

[ $# -eq 2 ] || { echo "usage: $0 TAG SHA256SUMS" >&2; exit 2; }
tag="$1"
sums="$2"
case "$tag" in
  *[!A-Za-z0-9._+-]* | "") echo "bad tag $tag" >&2; exit 2 ;;
esac
[ -n "${PUMASI_RELEASE_KEY:-}" ] || { echo "PUMASI_RELEASE_KEY is not set" >&2; exit 1; }
days="${PUMASI_SIGN_DAYS:-45}"

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
umask 077
printf '%s\n' "$PUMASI_RELEASE_KEY" >"$tmp/key.pem"

now=$(date +%s)
expires=$((now + days * 86400))
digest=$(sha256sum <"$sums" | cut -d' ' -f1)
printf '{"type":"pumasi-release","tag":"%s","sums_sha256":"%s","issued_unix":%s,"expires_unix":%s}' \
  "$tag" "$digest" "$now" "$expires" >"$tmp/payload"
# Domain separated, as in pumasi_proto::signing::message.
{ printf 'pumasi/signed/v1\000'; cat "$tmp/payload"; } >"$tmp/msg"
openssl pkeyutl -sign -inkey "$tmp/key.pem" -rawin -in "$tmp/msg" -out "$tmp/sig"
pub=$(openssl pkey -in "$tmp/key.pem" -pubout -outform DER | tail -c 32 | od -An -tx1 | tr -d ' \n')
[ ${#pub} -eq 64 ] || { echo "not an Ed25519 key" >&2; exit 1; }

printf '{\n  "signed": "%s",\n  "signatures": [\n    {\n      "key": "%s",\n      "sig": "%s"\n    }\n  ]\n}\n' \
  "$(openssl base64 -A <"$tmp/payload")" "$pub" "$(openssl base64 -A <"$tmp/sig")"
