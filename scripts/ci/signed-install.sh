#!/bin/sh
# Signed releases (1.28), end to end without GitHub: signs a stand-in
# release with a throwaway key (scripts/sign-release.sh and `pumasi release
# sign`), then has install.sh, with that key written in as at publishing,
# take it and refuse a wrong, tampered or expired one, both with openssl
# and with an installed pumasi.
#
#   scripts/ci/signed-install.sh target/debug/pumasi
set -eu

BIN=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
W=$(mktemp -d)
trap 'rm -rf "$W"' EXIT

case "$(uname -s)" in Linux) os=linux ;; Darwin) os=macos ;; *) exit 1 ;; esac
case "$(uname -m)" in x86_64 | amd64) arch=x86_64 ;; *) arch=aarch64 ;; esac
asset="pumasi-$os-$arch"
version=$("$BIN" --version | awk '{print $2}')
tag="v$version"

pub=$("$BIN" release keygen --out "$W/key.pem" 2>/dev/null)
other=$("$BIN" release keygen --out "$W/other.pem" 2>/dev/null)

dist="$W/dist"
mkdir -p "$dist"
cp "$BIN" "$dist/$asset"
sed "s/@PUMASI_RELEASE_PUBKEY@/$pub/" "$ROOT/scripts/install.sh" >"$dist/install.sh"
(cd "$dist" && sha256sum "$asset" install.sh >SHA256SUMS)

sign() { # key file, [days]
  PUMASI_RELEASE_KEY="$(cat "$1")" PUMASI_SIGN_DAYS="${2:-45}" \
    sh "$ROOT/scripts/sign-release.sh" "$tag" "$dist/SHA256SUMS" >"$dist/release.json"
}

ok() { # what, install args...
  what="$1"; shift
  out=$(sh "$dist/install.sh" --base-url "$dist" "$@" 2>&1) || { echo "$out"; echo "FAIL: $what was refused"; exit 1; }
  echo "$out" | grep -q "signature ok" || { echo "$out"; echo "FAIL: $what: no signature check"; exit 1; }
  echo "ok: $what"
}

refused() { # what, wanted message, install args...
  what="$1"; want="$2"; shift 2
  if out=$(sh "$dist/install.sh" --base-url "$dist" "$@" 2>&1); then
    echo "$out"; echo "FAIL: $what was installed"; exit 1
  fi
  echo "$out" | grep -q "$want" || { echo "$out"; echo "FAIL: $what: wanted '$want'"; exit 1; }
  echo "ok: $what refused"
}

# Checked with openssl (nothing installed yet).
sign "$W/key.pem"
ok "a signed release (openssl)" --dir "$W/a"
"$W/a/pumasi" --version >/dev/null
sign "$W/other.pem"
refused "another key's signature" "not signed by the release key" --dir "$W/b"
sign "$W/key.pem" -1
refused "an expired signature" "has expired" --dir "$W/b"
ok "an expired signature for a named version" --dir "$W/b" --version "$tag"
rm "$dist/release.json"
refused "an unsigned release" "not signed" --dir "$W/b"
# A signature the Rust side made checks with openssl too.
"$BIN" release sign --key "$W/key.pem" --tag "$tag" "$dist/SHA256SUMS" --out "$dist/release.json" 2>/dev/null
ok "a signature by pumasi release sign (openssl)" --dir "$W/c"
cp "$dist/SHA256SUMS" "$W/sums.bak"
echo "0000000000000000000000000000000000000000000000000000000000000000  extra" >>"$dist/SHA256SUMS"
refused "a changed SHA256SUMS" "not the one that was signed" --dir "$W/c"
cp "$W/sums.bak" "$dist/SHA256SUMS"

# Checked by the pumasi installed in a/ (an upgrade).
sign "$W/key.pem"
ok "a signed release (installed pumasi)" --dir "$W/a"
sh "$dist/install.sh" --base-url "$dist" --dir "$W/a" 2>&1 | grep -q "checked by" || { echo "FAIL: the installed pumasi did not check"; exit 1; }
sign "$W/other.pem"
refused "another key's signature (installed pumasi)" "signature check" --dir "$W/a"
sign "$W/key.pem" -1
refused "an expired signature (installed pumasi)" "signature check" --dir "$W/a"

# And `pumasi release verify` on its own.
sign "$W/key.pem"
"$BIN" release verify "$dist" --tag "$tag" --key "$pub" --fresh
if "$BIN" release verify "$dist" --tag "$tag" --key "$other" 2>/dev/null; then
  echo "FAIL: verify took an untrusted key's release"; exit 1
fi
echo "signed releases: all checks passed"
