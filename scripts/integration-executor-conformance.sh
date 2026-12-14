#!/usr/bin/env bash
# Exercise Hubu v5 with both fixtures and Gongbu's refusal cases.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# Owner actions need owner presence (v0.3.0). These temp-database servers use
# the scripted fixture provider, which confirms every prompt; hubu-server
# refuses it for a database inside a managed profile.
export HUBU_OWNER_PRESENCE_PROVIDER="${HUBU_OWNER_PRESENCE_PROVIDER:-fixture}"
cd "${ROOT_DIR}"

cargo build --locked --bin hubu-server

python3 scripts/hubu-executor-conformance.py --list >/dev/null
python3 scripts/hubu-executor-conformance.py \
  --server-bin "${ROOT_DIR}/target/debug/hubu-server"
python3 scripts/hubu-executor-conformance.py \
  --server-bin "${ROOT_DIR}/target/debug/hubu-server" \
  --reference-plugin
cargo test --locked -p gongbu-api signed_claim_conformance
