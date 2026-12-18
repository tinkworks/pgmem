#!/usr/bin/env bash
# pgmem's library crates must not enable serde_json features beyond `std`: features are additive
# across a consumer's whole dependency graph, so one pgmem would change serde_json for the program
# that links it (tinkworks/pgmem#398). Fails when one is enabled through any pgmem feature, for the
# workspace library crates and for a consumer crate that links pgmem.
set -euo pipefail
cd "$(dirname "$0")/.."

forbidden='serde_json feature "(arbitrary_precision|preserve_order|float_roundtrip|raw_value|unbounded_depth|indexmap)"'
status=0

check() {
    local label=$1 out=$2
    if grep -Eq "$forbidden" <<<"$out"; then
        echo "FAIL: $label enables serde_json features:" >&2
        grep -E "$forbidden" <<<"$out" | sort -u >&2
        status=1
    else
        echo "ok: $label enables no serde_json feature beyond std"
    fi
}

# The library crates: normal (non-dev) dependencies, every feature. A package that no longer
# depends on serde_json at all makes `cargo tree -i` fail, which is fine.
for pkg in pgmem pgmem-types pgmem-exec pgmem-wire pgmem-storage pgmem-catalog pgmem-parse pgmem-ir; do
    out=$(cargo tree --locked -p "$pkg" --all-features -e features,normal -i serde_json 2>/dev/null || true)
    check "$pkg (all features)" "$out"
done

# A consumer that links pgmem and asks for serde_json's defaults.
out=$(cargo tree --manifest-path clients/serde-json/Cargo.toml -e features -i serde_json)
check "consumer crate" "$out"
exit "$status"
