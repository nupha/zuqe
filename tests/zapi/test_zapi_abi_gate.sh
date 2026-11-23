#!/bin/sh
# Regression for kanban #184: the zapi ABI gate must decide *before* the
# extension's entry point is called.
#
# An extension built before the ABI marker existed carries the old
# `zq_module_register(api, info)` signature. Calling it through the current
# `(api, api_size, path)` shape makes it read the `api_size` integer as a
# descriptor pointer and SIGSEGV inside the extension, where the host cannot
# intercept it. The host now probes the `zq_module_abi` marker first, so such
# an extension is refused cleanly instead.
#
# Checks:
#   1. no marker            -> ReferenceError, exit != 0, entry point NOT called
#   2. marker reports ABI 3 -> ReferenceError naming the version, entry NOT called
#   3. marker reports ABI 4 -> the extension loads and runs normally
#
# The first two fixtures are compiled on the fly with `rustc` (no zapi crates
# needed); the third is a real build of examples/zapi_basic.
#
# Usage (from the repository root):
#   cargo build --example zjs --features zapi
#   cargo build --manifest-path examples/zapi_basic/Cargo.toml
#   sh tests/zapi/test_zapi_abi_gate.sh
#
# ZJS overrides the zjs binary (default: target/debug/examples/zjs).
# ZAPI_DEMO overrides the ABI-4 fixture
#   (default: examples/zapi_basic/target/debug/libzapi_demo.dylib).

set -u

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)
ZJS=${ZJS:-$ROOT/target/debug/examples/zjs}
DEMO=${ZAPI_DEMO:-$ROOT/examples/zapi_basic/target/debug/libzapi_demo.dylib}

case $(uname -s) in
    Darwin) EXT=dylib ;;
    *) EXT=so ;;
esac

if [ ! -x "$ZJS" ]; then
    echo "error: zjs not found at $ZJS (build it with --features zapi)" >&2
    exit 2
fi

TMP=$(mktemp -d) || exit 2
trap 'rm -rf "$TMP"' EXIT INT TERM

# ── fixtures ────────────────────────────────────────────────────────────────
# Both stubs print a sentinel from their entry point: if the gate ran too late
# the sentinel shows up in the output and the run fails below.
cat > "$TMP/no_marker.rs" <<'EOF'
use std::ffi::{c_char, c_void};

// Simulates an extension from before the ABI marker existed: same entry shape,
// no `zq_module_abi` symbol.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn zq_module_register(
    _api: *mut c_void,
    _api_size: usize,
    _path: *const c_char,
) -> *const c_void {
    eprintln!("ENTRY-CALLED");
    std::ptr::null()
}
EOF

cat > "$TMP/old_abi.rs" <<'EOF'
use std::ffi::{c_char, c_void};

// Simulates an extension built against ABI 3 that does carry the marker.
#[unsafe(no_mangle)]
pub extern "C" fn zq_module_abi() -> u32 {
    (3u32 << 16) | 1
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zq_module_register(
    _api: *mut c_void,
    _api_size: usize,
    _path: *const c_char,
) -> *const c_void {
    eprintln!("ENTRY-CALLED");
    std::ptr::null()
}
EOF

if ! rustc --edition 2021 --crate-type cdylib -O "$TMP/no_marker.rs" -o "$TMP/no_marker.$EXT" >/dev/null 2>&1; then
    echo "error: could not build the no-marker fixture" >&2
    exit 2
fi
if ! rustc --edition 2021 --crate-type cdylib -O "$TMP/old_abi.rs" -o "$TMP/old_abi.$EXT" >/dev/null 2>&1; then
    echo "error: could not build the ABI-3 fixture" >&2
    exit 2
fi

# ── driver ──────────────────────────────────────────────────────────────────
cat > "$TMP/driver.mjs" <<EOF
let failures = 0;
function report(ok, msg) {
    if (ok) {
        console.log("PASS " + msg);
    } else {
        failures++;
        console.log("FAIL " + msg);
    }
}

async function rejectCase(file, needle) {
    try {
        await import(file);
        report(false, file + ": loaded, but the ABI gate should have refused it");
    } catch (e) {
        const msg = String((e && e.message) || e);
        report(
            e && e.name === "ReferenceError" && msg.indexOf(needle) !== -1,
            file + ": " + (e && e.name) + ": " + msg,
        );
    }
}

await rejectCase("./no_marker.$EXT", "no zapi ABI marker");
await rejectCase("./old_abi.$EXT", "zapi ABI version 3 mismatch");
EOF

if [ -f "$DEMO" ]; then
    cp "$DEMO" "$TMP/demo.$EXT"
    cat >> "$TMP/driver.mjs" <<EOF

try {
    const demo = await import("./demo.$EXT");
    report(demo.add(2, 3) === 5, "ABI-4 fixture loads and add(2,3) = 5");
} catch (e) {
    report(false, "ABI-4 fixture failed to load: " + e);
}
EOF
    echo "ABI-4 fixture: $DEMO"
else
    echo "SKIP ABI-4 fixture (build examples/zapi_basic first): $DEMO"
fi

cat >> "$TMP/driver.mjs" <<'EOF'

if (failures !== 0) {
    throw Error(failures + " ABI-gate check(s) failed");
}
console.log("ALL PASS");
EOF

# ── run ─────────────────────────────────────────────────────────────────────
cd "$TMP" || exit 2
OUT=$("$ZJS" --module driver.mjs 2>&1)
STATUS=$?
printf '%s\n' "$OUT"

case "$OUT" in
    *ENTRY-CALLED*)
        echo "FAIL the extension entry point ran before the ABI gate admitted it"
        exit 1
        ;;
esac

if [ "$STATUS" -ne 0 ]; then
    exit 1
fi
case "$OUT" in
    *"ALL PASS"*) exit 0 ;;
    *) exit 1 ;;
esac
