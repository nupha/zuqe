// Module evaluation errors are arbitrary JS values, not just Error objects.
//
// A module body that throws `undefined`/`null`/`0`/`""`/`false` is legal
// ECMAScript (`throw` takes any value). The module loader caches the thrown
// value as the module's evaluation error and re-throws it on every later
// import, so the empty state ("no error") cannot be spelled as a JSValue
// sentinel — `undefined` is a legal payload.
//
// Regression guard for two defects:
//   1. `ModuleDef::set_eval_error` asserted the value was neither undefined nor
//      null, so evaluating such a module panicked in a debug build.
//   2. `Exception::No` (no exception) reaching the error-conversion helper
//      produced `undefined`, which then travelled onward as a bogus error.
//
// Run: cargo run --example zjs -- tests/test_module_throw_nonerror.js

var failures = 0;

function fail(label, msg) {
    failures++;
    console.log("FAIL " + label + ": " + msg);
}

function eq(actual, expected, label) {
    if (actual !== expected) {
        fail(label, "got " + String(actual) + ", want " + String(expected));
    }
}

async function throwsValue(fn, expected, label) {
    var got = "no-throw";
    try {
        await fn();
    } catch (e) {
        got = e;
    }
    eq(got, expected, label);
}

// `throw undefined` must reach the importer as undefined, and must not be
// confused with "no error" (which would resolve the import instead).
async function main() {
    await throwsValue(function () { return import("./fixtures/throw_undefined.mjs"); }, undefined, "throw undefined");
    await throwsValue(function () { return import("./fixtures/throw_null.mjs"); }, null, "throw null");
    await throwsValue(function () { return import("./fixtures/throw_zero.mjs"); }, 0, "throw 0");
    await throwsValue(function () { return import("./fixtures/throw_empty_string.mjs"); }, "", 'throw ""');
    await throwsValue(function () { return import("./fixtures/throw_false.mjs"); }, false, "throw false");

    // A module error is cached: importing twice throws the same value both times.
    await throwsValue(function () { return import("./fixtures/throw_undefined.mjs"); }, undefined, "cached throw undefined (2nd import)");
    await throwsValue(function () { return import("./fixtures/throw_null.mjs"); }, null, "cached throw null (2nd import)");

    if (failures > 0) {
        console.log("test_module_throw_nonerror: " + failures + " FAILED");
    } else {
        console.log("test_module_throw_nonerror: all passed");
    }
}

main();
