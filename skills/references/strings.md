# Native Strings: Flat, Ropes, and Streaming Reads

Read this before touching a JS string from host/builtin Rust: reading its
content, converting it to a Rust string/bytes, comparing it, searching it, or
passing it to an API that wants contiguous data.

## Mental model

- `StringRef` is a 1-word handle to a GC node. The node is either:
  - **flat** — one `StringImpl { content: StringData, … }`, or
  - **rope** — a lazy `RopeImpl` tree whose leaves are flat strings.
- JS concatenation (`+`, template literals, `Array.prototype.join`,
  `String.prototype.concat/repeat` accumulation, …) may produce a rope.
  **Never assume a `StringRef` from JS is flat.**
- There is no `StringRef::content()` and no `StringRef::chars()/chars_since()/
  chars_range()` any more. Contiguous access is explicit and flat-only.
- The relevant types are re-exported at the crate root:
  `zuqe::{StringRef, StringData, StringBuf, CharCode, StringImpl}` and the
  stream types `zuqe::{StringSlice, FlattenSlices, FlattenUnits, FlattenChars,
  WindowChars}` (also under `zuqe::string::…`).

## What to call

### Streaming (works for flat and rope, no allocation)

| Need | API |
| --- | --- |
| leaves | `iter_slices() -> impl Iterator<Item = StringSlice>` |
| UTF-16 code units | `iter_units() -> impl Iterator<Item = u16>` |
| code points + start unit index | `iter_chars()`, `iter_chars_from(start)`, `iter_chars_range(range)` |
| code point at a unit index | `char_at_unit(idx)` |
| lossy `char` stream | `chars_lossy()`, `chars_range_lossy(range)` |

`iter_chars*` merges surrogate pairs **across leaf boundaries**;
`iter_chars_range(range)` only merges pairs whose two units fall inside the
range (same rule as `StringData::chars_range`). `char_at_unit(idx)` pairs with
`idx + 1` when that is a low surrogate, and reports a lone surrogate as
`CharCode::Code`.

### Rope-aware readers (flat and rope)

`len`, `is_empty`, `is_wide`, `get`, `hash`, `cmp`, `eq_str`, `eq_buf`,
`index_of`, `index_of_str`, `index_of_code`, `index_of_char`,
`index_of_next(_i64)`, `to_buf`, `to_buf_range`, `utf8_len`, `parse_u32`,
`parse_i64`, `quote_into`, `encode_utf8`, `encode_utf8_bytes`,
`encode_utf8_range`.

Notes:

- `encode_utf8*` returns `Cow::Borrowed` for a flat string and `Cow::Owned` for
  a rope; do not assume `Cow::Borrowed`.
- `to_buf*` returns `Result<_, TryReserveError>` — keep the fallible path.
- `ascii()` returns `Option<&[u8]>`; a rope returns `None`. Treat it as an
  optional fast path, never as “this is not a string”.

### Contiguous access (flat-only)

```rust
// Public checked accessor: None for a rope, no panic.
if let Some(flat) = s.as_flat() {
    let data: &StringData = flat.content(); // StringImpl::content
    // …
}
```

Inside the engine crate only, where flatness is already established by
construction, use the internal unchecked accessor:

```rust
// pub(crate); debug-asserts is_flat(). Only for handles known to be flat
// (flatten(ctx) result, create_string_with_buf result, atom descriptor,
// the flat branch of an is_flat() check).
let data: &StringData = s.as_flat_unchecked().content();
```

To make a rope contiguous:

```rust
// Scope-local, GC-protected flat handle (also memoised on the rope with a
// write barrier). Keep it alive while borrowing its content.
let flat: StringRef = s.flatten(ctx)?;
let data: &StringData = flat.as_flat().unwrap().content();
```

To keep an **owned** copy without a `ScopedContext`:

```rust
let buf: StringBuf = s.to_buf()?;            // rope-aware
let data: StringData = StringData::from_buf(buf);
```

To append a `StringRef` to a `StringBuf` without materialising it:

```rust
buf.push_ref(&s)?; // flat: bulk copy; rope: leaf-by-leaf streaming
```

## Rules

1. **Start streaming.** Most reads (compare, search, encode, JSON quote, append)
   have a rope-aware API above; use it instead of flattening.
2. **`as_flat()` is checked and non-panicking.** Do not `unwrap()` a handle that
   came from JS without knowing it is flat; either stream it or `flatten(ctx)`.
3. **Borrow lifetime.** `flatten(ctx)` returns a handle protected by the current
   GC scope. The `&StringData` borrow is tied to that handle; never return it
   from the scope and never keep it across JS calls that can trigger GC.
4. **No JS re-entry / GC while an iterator is live.** All `iter_*` views are
   pure reads over the existing rope; stop before calling JS, or finish the
   stream into an owned buffer first.
5. **Fallible allocation.** Use `try_reserve*` / `StringBuf` APIs; do not
   `collect::<Vec<_>>()` huge streams in engine code.
6. **No permanent roots.** Never materialise a rope just to read it; the old
   `content()`-on-rope path that allocated a ROOT is gone by design.
7. **Representation is not content.** `is_wide()` describes storage; the same
   content can be Ascii or Utf16. Compare/search by units or code points, not
   by picking a representation.
8. **`chars*` removed.** `StringRef::chars()/chars_since()/chars_range()` were
   removed with `content()`; `StringData::chars*` still exist for values that
   are already `&StringData`.

## `StringData` is a different type

`StringData` is the owned contiguous payload (`Empty`, `Ascii`, `Utf16`,
`AsciiStatic`, `Ident`). Most of the confusion comes from its methods:

- `StringData::content()` does **not** exist; `StringImpl::content()` returns
  `&StringData`.
- `StringData::chars()/chars_since()/chars_range()` return the concrete
  `StringCharIter` and are fine on a flat payload.
- A `StringData` clone is a full copy: use it for atom descriptors,
  `RegExpData` patterns/flags, or sort caches, not for hot per-value reads.

## Tests to write

- Build a rope in JS (`"a".repeat(600) + "中".repeat(600)`), then assert the
  streamed result equals the flattened one for units, chars, slices,
  `to_buf(_range)`, `index_of*`, `eq_*`, `utf8_len`, `parse_*`, `quote_into`.
- Cover a surrogate pair split across leaves
  (`"\uD800".repeat(600) + "\uDC00".repeat(600)`).
- Cover an empty leaf in a rope (temporary empty concat results).
- Assert `rope.as_flat().is_none()` and that `flatten(ctx)` yields a flat handle.
- Run the string/JSON test262 subset with `gc_generations` and `--gc-stress`
  when changing read paths.

See [GC Safety Rules](gc-safety.md) for scope/lifetime and write-barrier rules;
`flatten(ctx)` uses the existing memoisation + write barrier and needs no new
barrier code from the caller.
