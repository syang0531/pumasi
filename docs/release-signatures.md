# Signed releases

Since 1.28 a Pumasi release can carry `release.json`: an Ed25519
signature, by the project's release key, over the release's tag, the
SHA-256 of its `SHA256SUMS`, when it was signed and when the signature
expires. Binaries built after the key was set trust it, and so do the
install scripts published with them:

- `pumasi upgrade latest` (and the dashboard's upgrade page) refuses a
  release that is not signed, is signed by a key the binary does not
  trust, is signed for another tag, or whose `SHA256SUMS` is not the one
  that was signed. For the newest release it also refuses an expired
  signature, so a stale mirror or an old release served as the newest is
  noticed. A tag asked for by name may be older than 45 days.
- `install.sh` checks with an installed pumasi (`pumasi release
  verify`), else with `openssl`, and refuses a release without
  `release.json`.
- `install.ps1` checks with an installed pumasi 1.28 or newer. Windows
  PowerShell has no Ed25519, so a first install says it relies on HTTPS
  and `SHA256SUMS`; later upgrades check the signature.

These signatures are Pumasi's own and are not code signing: Windows
SmartScreen and macOS Gatekeeper still see unsigned binaries until
SignPath Foundation approves the project.

## Setting the key (once, by the owner)

```sh
pumasi release keygen --out pumasi-release.key
gh secret set PUMASI_RELEASE_KEY --repo syang0531/pumasi < pumasi-release.key
```

`keygen` prints the public key on standard output and the `gh` command
on standard error. Keep `pumasi-release.key` offline (a password
manager, a USB stick in a drawer): anyone with it can sign releases the
binaries accept. The same key works with OpenSSL (`openssl genpkey
-algorithm ed25519` makes one too; it is a PKCS#8 PEM file).

From the next release on, the release workflow:

1. derives the public key from the secret and builds it into every
   binary (`PUMASI_RELEASE_PUBKEY`) and into `install.sh` and
   `install.ps1`;
2. signs `SHA256SUMS` into `release.json` (`scripts/sign-release.sh`,
   openssl only) and checks it with the Linux binary it just built;
3. attaches `keys.json` if `release/keys.json` is in the repository.

A scheduled workflow (`resign.yml`, weekly, or by hand from the Actions
tab) signs the newest release's `release.json` again with a fresh
45-day expiry, so it never expires while it is the newest. It does
nothing for a release that was never signed.

Until the secret is set, releases are built and published as before,
and binaries without a built-in key take releases unsigned.

## Replacing the key

1. Make the new key: `pumasi release keygen --out new.key` (prints the
   new public key).
2. Sign a key list with the old key that adds the new one:
   `pumasi release sign-keys --key pumasi-release.key --add NEWHEX
   --valid 730d --out release/keys.json`, and commit `release/keys.json`.
3. Replace the secret: `gh secret set PUMASI_RELEASE_KEY --repo
   syang0531/pumasi < new.key`.

Releases from then on are signed with the new key and carry
`keys.json`, which binaries that trust only the old key accept for as
long as it is valid; binaries built from then on trust the new key
directly. If the old key leaked, do not sign a key list with it: build
a release with the new key and tell people to install it with the
install script (whose built-in key is the new one).

## By hand

```sh
pumasi release pubkey --key pumasi-release.key
pumasi release sign --key pumasi-release.key --tag v1.28.0 SHA256SUMS   # writes release.json
pumasi release verify DIR --tag v1.28.0 [--key HEX] [--fresh]            # DIR has SHA256SUMS, release.json, binaries
```

`--key-env VAR` reads the key from an environment variable instead of a
file. `verify` also checks every file of `SHA256SUMS` that is in `DIR`.

## The format

```json
{"signed": "<base64 of the payload bytes>",
 "signatures": [{"key": "<public key, hex>", "sig": "<base64>"}]}
```

The payload of `release.json` is `{"type": "pumasi-release", "tag":
"v1.28.0", "sums_sha256": "<hex>", "issued_unix": N, "expires_unix":
N}`; that of `keys.json` is `{"type": "pumasi-keys", "keys": ["<hex>"],
"expires_unix": N}`. Each signature is Ed25519 over `pumasi/signed/v1`,
a zero byte, and the payload bytes as they are in `signed`, so no
canonical JSON is needed. This is a small part of TUF's ideas (expiry
against freeze attacks, signed metadata over the files, a key list for
rotation), not TUF itself: there is one key and no threshold.
