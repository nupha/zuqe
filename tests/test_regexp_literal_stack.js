// A regexp literal must not inspect a stale stack slot when it builds.
//
// `OpCode::REGEXP` replaces the two slots holding `[empty-str, id]` with the
// RegExp and drops one (`[id, ^] -> [regexp, ^]`), so the result sits at `-1`.
// The success check used to read `-2` after the drop — the slot *below* the
// expression, which belongs to the frame's variable/argument area. When that
// slot happened to hold a leftover `Exception` marker, the interpreter took the
// exception path with **no exception set**. The resulting `Exception::No` was
// then converted to `undefined` and carried onward as a real error value.
//
// The realistic trigger is a module whose body starts with a regexp literal:
// the module frame's slot area is not zeroed between evaluations, so the stale
// marker is whatever the previous frame left behind. Observing it needs a
// module that is evaluated in the same runtime as other code that threw.
//
// Run: cargo run --example zjs -- tests/test_regexp_literal_stack.js

var failures = 0;

function fail(label, msg) {
    failures++;
    console.log("FAIL " + label + ": " + msg);
}

function check(cond, label) {
    if (!cond) fail(label, "expected true");
}

// 1. The literal at the very top of a module body (the http.ts shape: a
//    top-level `const NAME = /.../` compiled into the module's own frame).
async function topLevelLiteral() {
    var m = await import("./fixtures/regexp_top_level.mjs");
    check(m.HEADER_RE instanceof RegExp, "top-level literal is a RegExp");
    check(m.HEADER_RE.source === "^[a-z]+$", "top-level literal source");
    check(m.test("abc") === true, "top-level literal works");
}

// 2. Same, but the importing frame has just thrown and caught, so the frame
//    buffers in the arena were recently used by a frame holding an exception.
async function afterThrownFrame() {
    for (var i = 0; i < 8; i++) {
        try {
            throw new Error("dirty the frame arena");
        } catch (e) {
            // deliberately swallowed: this is what leaves the arena warm
        }
    }
    var m = await import("./fixtures/regexp_top_level.mjs");
    check(m.test("xyz") === true, "literal still works after thrown frames");
}

// 3. Plain literals in ordinary positions keep working (guards against an
//    over-eager exception check in the fixed version).
function ordinaryLiterals() {
    check(/a(b+)c/g.source === "a(b+)c", "literal source in a function");
    var re = /x+/;
    check(re.test("xxx"), "literal test in a function");
    check([/p/, /q/][1].source === "q", "literal inside an array");
}

async function main() {
    await topLevelLiteral();
    await afterThrownFrame();
    ordinaryLiterals();

    if (failures > 0) {
        console.log("test_regexp_literal_stack: " + failures + " FAILED");
    } else {
        console.log("test_regexp_literal_stack: all passed");
    }
}

main();
