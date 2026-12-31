#!/usr/bin/env bash
# Proves the code in core/src and the models in core/proofs. Needs Verus 0.2026.12.20 in the path:
# https://github.com/verus-lang/verus/releases
set -euo pipefail
cd "$(dirname "$0")"
verus core/proofs/system.rs
verus core/proofs/takeover.rs
cargo verus focus -p minobserve-core "$@"
