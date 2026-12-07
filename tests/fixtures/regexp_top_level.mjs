// Fixture: the module's first evaluation step is a regexp literal, the shape
// `src/tools/http.ts` has at its top level (`const HTTP_HEADER_NAME_RE = /.../`).
// A build of this literal must not consult the frame slot below it.
export const HEADER_RE = /^[a-z]+$/;

export function test(s) {
    return HEADER_RE.test(s);
}
