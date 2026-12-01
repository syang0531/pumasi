#!/bin/sh
# Installs the pumasi binary on Linux or macOS from a GitHub release,
# checks its SHA-256 against the release's SHA256SUMS and, for signed
# releases (1.28), the signature of SHA256SUMS against the project's
# release key, and optionally installs the agent as a service that joins
# a cluster.
#
#   curl -fsSL https://github.com/syang0531/pumasi/releases/latest/download/install.sh | sh
#   curl -fsSL .../install.sh | sudo sh -s -- --ticket pumasijoin... -- --allow-microvm
#
# Options:
#   --version TAG     release to install (default: latest)
#   --dir DIR         where to put the binary (default: /usr/local/bin as
#                     root, else ~/.local/bin)
#   --ticket TICKET   then run `pumasi service install --ticket TICKET`
#                     (a system service as root, else a user service)
#   --base-url URL    download from this URL or local directory instead
#                     of GitHub (a mirror holding the same release assets)
#   -- ARGS...        agent options for the service, e.g. --allow-microvm
#
# Environment: PUMASI_VERSION, PUMASI_BASE_URL, PUMASI_REPO (owner/name),
# PUMASI_TICKET, and GITHUB_TOKEN to download from a private repository.
#
# The signature is checked with an installed pumasi 1.28 or later when
# there is one (an upgrade), else with openssl 3; without either, only the
# checksum is (a note says so).
set -eu

# The release key, written in when the release is published; left as is,
# the script checks no signature.
RELEASE_KEY="@PUMASI_RELEASE_PUBKEY@"
case "$RELEASE_KEY" in @*) RELEASE_KEY="" ;; esac

REPO="${PUMASI_REPO:-syang0531/pumasi}"
VERSION="${PUMASI_VERSION:-latest}"
BASE_URL="${PUMASI_BASE_URL:-}"
TICKET="${PUMASI_TICKET:-}"
DIR=""

say() { printf '%s\n' "$*" >&2; }
die() { say "error: $*"; exit 1; }

while [ $# -gt 0 ]; do
  case "$1" in
    --version) VERSION="$2"; shift 2 ;;
    --dir) DIR="$2"; shift 2 ;;
    --ticket) TICKET="$2"; shift 2 ;;
    --base-url) BASE_URL="$2"; shift 2 ;;
    --) shift; break ;;
    -h | --help) sed -n '2,24p' "$0" 2>/dev/null || true; exit 0 ;;
    *) die "unknown option $1 (agent options go after --)" ;;
  esac
done

case "$(uname -s)" in
  Linux) OS=linux ;;
  Darwin) OS=macos ;;
  *) die "unsupported OS $(uname -s); on Windows use install.ps1" ;;
esac
case "$(uname -m)" in
  x86_64 | amd64) ARCH=x86_64 ;;
  arm64 | aarch64) ARCH=aarch64 ;;
  *) die "unsupported CPU $(uname -m)" ;;
esac
# A shell running under Rosetta reports x86_64 on Apple Silicon.
if [ "$OS" = macos ] && [ "$ARCH" = x86_64 ] &&
  [ "$(sysctl -n hw.optional.arm64 2>/dev/null || echo 0)" = 1 ]; then
  ARCH=aarch64
fi
ASSET="pumasi-$OS-$ARCH"

if [ -z "$DIR" ]; then
  if [ "$(id -u)" = 0 ]; then DIR=/usr/local/bin; else DIR="$HOME/.local/bin"; fi
fi

TMP=$(mktemp -d 2>/dev/null || mktemp -d -t pumasi)
trap 'rm -rf "$TMP"' EXIT

http_get() { # url, output file, [extra header]
  if command -v curl >/dev/null 2>&1; then
    if [ -n "${3:-}" ]; then
      curl -fsSL --retry 3 -H "$3" -o "$2" "$1"
    else
      curl -fsSL --retry 3 -o "$2" "$1"
    fi
  elif command -v wget >/dev/null 2>&1; then
    if [ -n "${3:-}" ]; then
      wget -q --header="$3" -O "$2" "$1"
    else
      wget -q -O "$2" "$1"
    fi
  else
    die "need curl or wget"
  fi
}

# Private repositories: find the asset through the API.
api_asset_url() { # asset name
  rel="$TMP/api-release.json"
  if [ "$VERSION" = latest ]; then
    path="releases/latest"
  else
    path="releases/tags/$VERSION"
  fi
  [ -f "$rel" ] || http_get "https://api.github.com/repos/$REPO/$path" "$rel" \
    "Authorization: Bearer $GITHUB_TOKEN"
  # One key per line: an asset's "url" comes before its "name".
  awk -v want="$1" '
    /"url": *"https:\/\/api\.github\.com\/repos\/.*\/releases\/assets\// {
      u = $0; sub(/.*"url": *"/, "", u); sub(/".*/, "", u)
    }
    /"name": *"/ {
      n = $0; sub(/.*"name": *"/, "", n); sub(/".*/, "", n)
      if (n == want && u != "") { print u; exit }
    }' "$rel"
}

fetch() { # asset name, output file
  if [ -n "$BASE_URL" ]; then
    case "$BASE_URL" in
      *://*) http_get "$BASE_URL/$1" "$2" ;;
      *) cp "$BASE_URL/$1" "$2" ;;
    esac
  elif [ -n "${GITHUB_TOKEN:-}" ]; then
    command -v curl >/dev/null 2>&1 || die "downloading with GITHUB_TOKEN needs curl"
    url=$(api_asset_url "$1")
    [ -n "$url" ] || die "release $VERSION of $REPO has no asset $1"
    curl -fsSL --retry 3 -H "Authorization: Bearer $GITHUB_TOKEN" \
      -H "Accept: application/octet-stream" -o "$2" "$url"
  else
    if [ "$VERSION" = latest ]; then
      base="https://github.com/$REPO/releases/latest/download"
    else
      base="https://github.com/$REPO/releases/download/$VERSION"
    fi
    http_get "$base/$1" "$2" ||
      die "could not download $1 (for a private repository set GITHUB_TOKEN)"
  fi
}

sha256() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum <"$1" | cut -d' ' -f1
  else
    shasum -a 256 <"$1" | cut -d' ' -f1
  fi
}

# A JSON string field of a one-line document.
json_field() { # name, file
  sed -n "s/.*\"$1\": *\"\{0,1\}\([^\",}]*\).*/\1/p" "$2" | head -n1
}

# Hex to bytes, without xxd.
unhex() {
  printf '%s' "$1" | awk '{
    h = "0123456789abcdef"; s = tolower($0)
    for (i = 1; i < length(s); i += 2)
      printf "\\%03o", (index(h, substr(s, i, 1)) - 1) * 16 + index(h, substr(s, i + 1, 1)) - 1
  }'
}

# Checks release.json with openssl: the signature by $RELEASE_KEY, then
# what it covers. Returns 2 when openssl cannot check Ed25519 here.
verify_openssl() {
  command -v openssl >/dev/null 2>&1 || return 2
  meta="$TMP/release.json"
  signed=$(json_field signed "$meta")
  sig=$(awk -v k="$RELEASE_KEY" '
    /"key":/ { c = $0; sub(/.*"key": *"/, "", c); sub(/".*/, "", c) }
    /"sig":/ { s = $0; sub(/.*"sig": *"/, "", s); sub(/".*/, "", s); if (tolower(c) == tolower(k)) { print s; exit } }' "$meta")
  [ -n "$signed" ] || die "release.json is not signed metadata"
  [ -n "$sig" ] || die "release.json is not signed by the release key $RELEASE_KEY"
  printf '%s' "$signed" | openssl base64 -d -A >"$TMP/payload" || die "release.json: bad base64"
  { printf 'pumasi/signed/v1\000'; cat "$TMP/payload"; } >"$TMP/msg"
  printf '%s' "$sig" | openssl base64 -d -A >"$TMP/sig" || die "release.json: bad signature encoding"
  # shellcheck disable=SC2059
  printf "$(unhex "302a300506032b6570032100$RELEASE_KEY")" >"$TMP/pub.der"
  openssl pkey -pubin -inform DER -in "$TMP/pub.der" -out "$TMP/pub.pem" 2>/dev/null || return 2
  out=$(openssl pkeyutl -verify -pubin -inkey "$TMP/pub.pem" -rawin -in "$TMP/msg" -sigfile "$TMP/sig" 2>&1) || {
    case "$out" in
      *"Signature Verification Failure"*) die "the signature of release.json is wrong" ;;
      *) return 2 ;;
    esac
  }
  tag=$(json_field tag "$TMP/payload")
  digest=$(json_field sums_sha256 "$TMP/payload")
  expires=$(json_field expires_unix "$TMP/payload")
  [ "$(json_field type "$TMP/payload")" = pumasi-release ] || die "release.json is not release metadata"
  [ "$digest" = "$(sha256 "$TMP/SHA256SUMS")" ] || die "SHA256SUMS is not the one that was signed"
  if [ "$VERSION" = latest ]; then
    [ "$expires" -gt "$(date +%s)" ] ||
      die "the signature of release $tag has expired: the release site may be a stale mirror (pass --version $tag to install it anyway)"
  else
    [ "$tag" = "$VERSION" ] || die "release.json was signed for $tag, not $VERSION"
  fi
  # The binary must be the version that was signed.
  grep -aq "pumasi-build-info:v=${tag#v};" "$TMP/pumasi" || die "$ASSET is not pumasi $tag"
  say "signature ok ($tag, release key $RELEASE_KEY)"
}

# An installed pumasi 1.28 or later checks with the key built into it.
verify_installed() {
  old="$DIR/pumasi"
  [ -x "$old" ] || old=$(command -v pumasi 2>/dev/null) || return 2
  "$old" release verify --help >/dev/null 2>&1 || return 2
  signed=$(json_field signed "$TMP/release.json")
  tag=$(printf '%s' "$signed" | { openssl base64 -d -A 2>/dev/null || base64 -d 2>/dev/null; } | sed -n 's/.*"tag":"\([^"]*\)".*/\1/p')
  [ -n "$tag" ] || return 2
  [ "$VERSION" = latest ] || [ "$tag" = "$VERSION" ] || die "release.json was signed for $tag, not $VERSION"
  mkdir -p "$TMP/check"
  cp "$TMP/SHA256SUMS" "$TMP/release.json" "$TMP/check/"
  [ -f "$TMP/keys.json" ] && cp "$TMP/keys.json" "$TMP/check/"
  cp "$TMP/pumasi" "$TMP/check/$ASSET"
  fresh=""
  [ "$VERSION" = latest ] && fresh="--fresh"
  "$old" release verify "$TMP/check" --tag "$tag" --key "$RELEASE_KEY" $fresh ||
    die "the release does not pass the installed pumasi's signature check"
  grep -aq "pumasi-build-info:v=${tag#v};" "$TMP/pumasi" || die "$ASSET is not pumasi $tag"
  say "signature ok ($tag, checked by $old)"
}

say "downloading $ASSET ($VERSION)"
fetch SHA256SUMS "$TMP/SHA256SUMS"
fetch "$ASSET" "$TMP/pumasi"

want=$(awk -v f="$ASSET" '$2 == f || $2 == "*"f { print $1 }' "$TMP/SHA256SUMS")
[ -n "$want" ] || die "SHA256SUMS has no entry for $ASSET"
got=$(sha256 "$TMP/pumasi")
[ "$got" = "$want" ] || die "checksum mismatch for $ASSET: got $got, expected $want"
say "checksum ok ($got)"

if [ -n "$RELEASE_KEY" ]; then
  (fetch release.json "$TMP/release.json") 2>/dev/null ||
    die "the release has no release.json: it is not signed, and this installer takes only signed releases"
  (fetch keys.json "$TMP/keys.json") 2>/dev/null || rm -f "$TMP/keys.json"
  if verify_installed; then
    :
  else
    rc=0
    verify_openssl || rc=$?
    if [ "$rc" = 2 ]; then
      say "note: could not check the release signature here (no openssl 3 with Ed25519, no pumasi 1.28 installed); the checksum matched, and pumasi checks signatures itself from the next upgrade on"
    fi
  fi
fi

mkdir -p "$DIR"
chmod 755 "$TMP/pumasi"
mv -f "$TMP/pumasi" "$DIR/pumasi" 2>/dev/null || cp -f "$TMP/pumasi" "$DIR/pumasi"
say "installed $DIR/pumasi ($("$DIR/pumasi" --version))"
case ":$PATH:" in
  *":$DIR:"*) ;;
  *) say "note: $DIR is not on your PATH" ;;
esac

if [ -n "$TICKET" ]; then
  # microVM jobs need the guest kernel (and the VMM) in the same home the
  # service uses: set it up first, as the same user.
  for a in "$@"; do
    if [ "$a" = --allow-microvm ]; then
      say "setting up microVMs (pumasi vm setup)"
      "$DIR/pumasi" vm setup || say "note: pumasi vm setup failed; microVM jobs wait until it is done (run it again as $(id -un))"
      break
    fi
  done
  say "installing the agent service"
  "$DIR/pumasi" service install --ticket "$TICKET" -- "$@"
  if [ "$(id -u)" = 0 ] && [ -n "${SUDO_USER:-}" ]; then
    say "note: the agent service runs as root; for commands about it (pumasi vm setup, service status) use sudo"
  fi
fi
