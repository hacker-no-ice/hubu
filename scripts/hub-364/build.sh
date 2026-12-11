#!/usr/bin/env bash
# Run from the workspace root. Keep the installed stack and Cargo outputs intact.
set -euo pipefail
umask 077
out="$PWD/target/hub-364"
mkdir -p "$out"
cargo build --locked --release -p gongbu-api --bin gongbu-server
cp "${CARGO_TARGET_DIR:-target}/release/gongbu-server" "$out/gongbu-server"
swiftc -O -module-cache-path "$out/cache" scripts/hub-364/Vault.swift -o "$out/vault"
for binary in "$out/vault" "$out/gongbu-server"; do
  codesign --force --sign - --options runtime --timestamp=none "$binary"
  codesign --verify --strict "$binary"
  info=$(codesign --display --verbose=2 "$binary" 2>&1)
  grep -Fx 'Signature=adhoc' <<<"$info"
  grep -E '^CodeDirectory .*flags=.*runtime' <<<"$info"
  [[ -z "$(codesign --display --entitlements - "$binary" 2>/dev/null)" ]]
done
ulimit -c 0
"$out/gongbu-server" --version
