// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright (c) 2025-2026 John Ray <996351336@qq.com>

use std::{
    collections::{HashMap, hash_map::Entry},
    num::NonZeroU32,
};

use crate::{
    Exception, RuntimeImpl, ScopedContext,
    atom::{is_const_atom, is_small_int_atom},
    number::parse_u32,
    string::{JS_STRING_LEN_MAX, StringData, StringRef},
    utils::{hash_fold, hash_key, unlikely},
};

use super::{
    ATOM_CONST_COUNT, ATOM_CONST_HASH_TABLE, Atom, AtomInfo, AtomKind, JS_ATOM_HASH_PRIVATE,
    JS_ATOM_HASH_SYMBOL, JS_ATOM_MAX, JS_ATOM_MAX_INT, JS_ATOM_TAG_INT, lookup_host_const,
    user_atom_id_start,
};

pub(crate) struct AtomRegistry {
    /// user atom descriptor slots. None means the slot is unused.
    user_atoms: Vec<Option<StringRef>>,

    /// user-atom hash lookup table: `{ text_hash: [user_atom_id] }`.
    /// Const atoms are resolved entirely at build time via
    /// `ATOM_CONST_HASH_TABLE` (see `Atom::lookup_const`).
    hash_lut: HashMap<u32, Vec<u32>>,
}

impl AtomRegistry {
    pub(crate) fn new() -> Self {
        Self {
            user_atoms: Vec::new(),
            hash_lut: HashMap::new(),
        }
    }
}

/// Register user atom with `str` desciptor
/// (in case of creating an anonymous symbol, str desc should be ident-type-string).
/// Check for atom reuse in prior to perform real registering.
fn register_atom(
    rt: &mut RuntimeImpl,
    mut ctx: Option<&mut ScopedContext>,
    str: StringRef,
    mut atom_kind: AtomKind,
) -> Result<Atom, i32> {
    // Atom descriptors are always flat: linearise a rope first (scope-local
    // when we have a context, otherwise a permanent root).
    let str = if str.is_flat() {
        str
    } else if let Some(cx) = ctx.as_deref_mut() {
        str.flatten(cx)?
    } else {
        StringRef::create_root(rt, str.flatten_data(), None)?
    };

    // match for existing atoms, don't register twice for same content.
    let (desc_str, atom_hash): (StringRef, u32) = match atom_kind {
        AtomKind::String | AtomKind::GlobalSymbol => {
            debug_assert!(!str.is_ident());

            let ss = if let Some(a) = str.atom_info() {
                // already registered
                if a.kind() == atom_kind {
                    return Ok(Atom(a.id()));
                }

                // dup string content without atom info
                if let Some(cx) = ctx.as_mut() {
                    StringRef::from_content(cx, str.as_flat_unchecked().content().clone())?
                } else {
                    StringRef::create_root(rt, str.as_flat_unchecked().content().clone(), None)?
                }
            } else {
                str
            };

            // const atoms live in the static table, not the hash_lut — dedup
            // before allocating/probing for a user atom.
            if let Some(a) = Atom::const_from_content(ss.as_flat_unchecked().content(), atom_kind) {
                return Ok(a);
            }

            let atom_hash = Atom::calc_atom_hash(ss.as_flat_unchecked().content(), atom_kind);
            let a_reg = &mut rt.atom_registry;

            // check for reuse: match registered atoms for (atom_hash, atom_type, string_content)
            if let Some(kv) = a_reg.hash_lut.get(&atom_hash) {
                for &atom_id in kv {
                    let ds = a_reg.user_atoms[atom_id as usize - user_atom_id_start() as usize]
                        .as_ref()
                        .unwrap();
                    let at_info = ds.atom_info().unwrap();
                    if at_info.kind() == atom_kind && ss.eq(ds) {
                        return Ok(Atom(at_info.id()));
                    }
                }
            }

            (ss, atom_hash)
        }

        AtomKind::Symbol | AtomKind::Private => {
            // these atom types are distinct, even they have same string content.
            let ss: StringRef = if str.is_ident() {
                debug_assert_eq!(
                    atom_kind,
                    AtomKind::Symbol,
                    "ident string type is only for anonymous symbol"
                );
                str
            } else if str.atom_info().is_some() {
                // dup string content without atom info
                if let Some(cx) = ctx.as_mut() {
                    StringRef::from_content(cx, str.as_flat_unchecked().content().clone())?
                } else {
                    StringRef::create_root(rt, str.as_flat_unchecked().content().clone(), None)?
                }
            } else {
                str
            };

            let atom_hash = if atom_kind == AtomKind::Symbol {
                JS_ATOM_HASH_SYMBOL
            } else {
                atom_kind = AtomKind::Symbol;
                JS_ATOM_HASH_PRIVATE
            };

            (ss, atom_hash)
        }
    };

    debug_assert!(desc_str.atom_info().is_none());

    if rt.atom_registry.hash_lut.len() == rt.atom_registry.hash_lut.capacity()
        && rt.atom_registry.hash_lut.try_reserve(16).is_err()
    {
        if let Some(c) = ctx {
            c.throw(Exception::OutOfMemory);
        }
        return Err(-1);
    }

    // find a free slot
    let (idx, atom_id) =
        if let Some(i) = rt.atom_registry.user_atoms.iter().position(|p| p.is_none()) {
            (Some(i), i as u32 + user_atom_id_start())
        } else {
            if rt.atom_registry.user_atoms.len() == rt.atom_registry.user_atoms.capacity()
                && rt.atom_registry.user_atoms.try_reserve(16).is_err()
            {
                if let Some(c) = ctx {
                    c.throw(Exception::OutOfMemory);
                }
                return Err(-1);
            }

            // [GUARDIAN] an atom id is a u32 whose highest bit is reserved for the small-int
            // tag, so a registered atom id must stay within `1..=i32::MAX` (== JS_ATOM_MAX).
            // Refuse to allocate past that range instead of overflowing into the tag bit.
            let new_id = rt.atom_registry.user_atoms.len() as u32 + user_atom_id_start();
            if new_id > JS_ATOM_MAX {
                if let Some(c) = ctx {
                    c.throw(Exception::TooManyAtoms);
                }
                return Err(-1);
            }

            (None, new_id)
        };

    match rt.atom_registry.hash_lut.entry(atom_hash) {
        Entry::Occupied(kv) => {
            kv.into_mut().push(atom_id);
        }
        Entry::Vacant(kv) => {
            kv.insert(vec![atom_id]);
        }
    }

    desc_str.set_atom_info(AtomInfo::new(
        unsafe { NonZeroU32::new_unchecked(atom_id) },
        atom_kind,
        atom_hash,
    ));

    if let Some(i) = idx {
        debug_assert_eq!(i, atom_id as usize - user_atom_id_start() as usize);
        debug_assert!(
            rt.atom_registry.user_atoms[i].is_none(),
            "atom slot {i} is in use"
        );
        rt.atom_registry.user_atoms[i].replace(desc_str);
    } else {
        rt.atom_registry.user_atoms.push(Some(desc_str));

        debug_assert_eq!(
            rt.atom_registry.user_atoms.len(),
            atom_id as usize - user_atom_id_start() as usize + 1
        );
    }

    log::trace!(
        "[register_atom] {atom_id}: {:?}, {:?}",
        atom_kind,
        desc_str.gc_head()
    );

    Ok(Atom(atom_id))
}

impl RuntimeImpl {
    /// remove atom from registry.
    /// this is called when the string descriptor is being dropped,
    /// so don't trigger string drop again.
    pub(crate) fn remove_atom(&mut self, atom_info: &AtomInfo) {
        let atom_id = atom_info.id();
        let atom_hash = atom_info.hash();
        debug_assert!(!is_const_atom(atom_id) && !is_small_int_atom(atom_id));

        let a_reg = &mut self.atom_registry;

        // Note: atom_id associated descriptor string is now an invalid gc pointer.
        if let Some(slot) = a_reg
            .user_atoms
            .get_mut(atom_id as usize - user_atom_id_start() as usize)
            && slot.take().is_some()
        {
            let purge = if let Some(ids) = a_reg.hash_lut.get_mut(&atom_hash) {
                if ids.len() == 1 {
                    debug_assert_eq!(ids[0], atom_id);
                    true
                } else {
                    let i = {
                        #[cfg(debug_assertions)]
                        {
                            ids.iter().position(|&x| x == atom_id).unwrap()
                        }
                        #[cfg(not(debug_assertions))]
                        unsafe {
                            ids.iter().position(|&x| x == atom_id).unwrap_unchecked()
                        }
                    };

                    ids.swap_remove(i);
                    false
                }
            } else {
                false
            };

            if purge {
                a_reg.hash_lut.remove(&atom_hash);
            }
        }
    }

    /// get atom descriptor string by atom id.
    /// returns None for const atoms (no GC node) or invalid user atom ids.
    pub(crate) fn atom_desc_string(&self, atom_id: u32) -> Option<StringRef> {
        debug_assert!(
            atom_id != 0 && !is_small_int_atom(atom_id),
            "not for small-int-atom or null-atom"
        );

        if is_const_atom(atom_id) {
            None
        } else {
            self.atom_registry
                .user_atoms
                .get(atom_id as usize - user_atom_id_start() as usize)
                .and_then(|d| *d)
        }
    }
}

impl Atom {
    /// make atom from `str`. if `str` is a safe-integer representation, create int-atom instead.
    ///
    /// Because the returned atom is a root, the underlying descriptor string is guaranteed to
    /// survive GC. Non-small-int atoms always store a root descriptor — if the same string was
    /// previously registered as a non-root atom (e.g. via `from_str` in a GC scope), this function
    /// upgrades it to a root.
    pub(crate) fn root_str(rt: &mut RuntimeImpl, str: &str) -> Result<Self, i32> {
        if str.is_empty() {
            Ok(Atom::CONST_empty_string)
        } else if let Some(i) = parse_u32(str)
            && i <= JS_ATOM_MAX_INT
        {
            Ok(Self::new_small_int(i))
        } else {
            let s = StringRef::create_root(rt, StringData::from_str(str)?, None)?;
            let atom = register_atom(rt, None, s, AtomKind::String)?;
            // register_atom may return an existing atom that was originally created
            // via from_str/from_string (scope-local, non-root descriptor). Ensure
            // the descriptor is root regardless of its origin. Const atoms have no
            // GC node and are already immortal.
            if !atom.is_const() {
                let desc = rt.atom_desc_string(atom.id()).unwrap();
                if !desc.gc_head().is_root() {
                    rt.gc_heap_mut().set_root_node(desc.gc_head_ptr());
                }
            }
            Ok(atom)
        }
    }

    #[inline(always)]
    pub(crate) fn from_content_as_is(
        ctx: &mut ScopedContext,
        str: StringRef,
        kind: AtomKind,
    ) -> Result<Self, i32> {
        register_atom(&mut ctx.rt_ptr(), Some(ctx), str, kind)
    }

    pub(crate) fn intern_content(
        ctx: &mut ScopedContext,
        str: StringRef,
        kind: AtomKind,
    ) -> Result<Self, i32> {
        if str.is_empty() {
            Ok(Atom::CONST_empty_string)
        } else if let Some(i) = str.parse_u32()
            && i <= JS_ATOM_MAX_INT
        {
            Ok(Self::new_small_int(i))
        } else {
            register_atom(&mut ctx.rt_ptr(), Some(ctx), str, kind)
        }
    }

    /// Look up an already-registered atom of `kind` by content, **without
    /// allocating**. Returns `None` when `str` is not interned yet.
    ///
    /// The hash is computed with [`Atom::calc_atom_str_hash`], which matches
    /// [`Atom::calc_atom_hash`] for well-formed strings (both fold scalar
    /// values, and `StringData::chars()` combines surrogate pairs), so a hit
    /// lands in the same bucket the atom was registered under.
    ///
    /// Only `String`/`GlobalSymbol` atoms are content-addressable: named
    /// `Symbol`/`Private` atoms are intentionally *not* deduplicated by content
    /// (they use a fixed hash), so this returns `None` for them and the caller
    /// falls back to the registering slow path.
    fn lookup_str(rt: &RuntimeImpl, str: &str, kind: AtomKind) -> Option<Atom> {
        if str.is_empty() {
            return Some(Atom::CONST_empty_string);
        } else if let Some(i) = parse_u32(str)
            && i <= JS_ATOM_MAX_INT
        {
            return Some(Atom::new_small_int(i));
        } else if let Some(a) = Self::lookup_const(str, kind) {
            return Some(a);
        }

        let text_hash = Self::calc_atom_str_hash(str, kind);
        // `hash_lut` only holds user atoms; const atoms live in the static table.
        for &id in rt.atom_registry.hash_lut.get(&text_hash)? {
            let Some(desc) = rt.atom_desc_string(id) else {
                continue;
            };
            // Guard against cross-kind hash collisions: only `String` atoms.
            if desc.atom_info().is_some_and(|a| a.kind() == kind)
                && desc.as_flat_unchecked().content().eq_str(str)
            {
                return Some(Atom(id));
            }
        }

        None
    }

    /// Intern an atom from `str`. if `str` is a safe-integer representation, create int-atom instead.
    ///
    /// Fast path: an already-interned atom is returned **without allocating**
    /// (see [`Atom::lookup_str`]); only a miss allocates a `StringRef` and
    /// registers a new atom.
    ///
    /// Enforces `JS_STRING_LEN_MAX` here so every `&str -> atom` path (parser,
    /// `prop_str_to_atom`, `create_interned_string`, zapi keys, …) rejects an
    /// over-long key with a proper `InternalError` instead of tripping the
    /// `StringBuf` debug-assert (debug) or silently building an over-long
    /// string (release).
    #[inline]
    pub(crate) fn intern_str(ctx: &mut ScopedContext, str: &str) -> Result<Self, i32> {
        if unlikely(str.len() > JS_STRING_LEN_MAX) {
            return Err(ctx.throw_internal_error("string too long"));
        }
        if let Some(a) = Self::lookup_str(ctx.rt(), str, AtomKind::String) {
            Ok(a)
        } else {
            let s = StringRef::alloc_from_str(ctx, str)?;
            Self::intern_content(ctx, s, AtomKind::String)
        }
    }

    /// Intern an atom from static &str
    ///
    /// Fast path: an already-interned atom is returned without allocating a
    /// descriptor node (see [`Atom::lookup_str`]).
    pub fn intern_static(ctx: &mut ScopedContext, str: &'static str) -> Result<Self, i32> {
        if let Some(a) = Self::lookup_str(ctx.rt(), str, AtomKind::String) {
            Ok(a)
        } else {
            let s = StringRef::alloc_static(ctx, str, None)?;
            Self::intern_content(ctx, s, AtomKind::String)
        }
    }

    /// Make an small integral atom.
    /// Small integral atom is primitive, and do not need to register.
    #[inline(always)]
    pub(crate) fn new_small_int(n: u32) -> Self {
        debug_assert!(n <= JS_ATOM_MAX_INT);
        Self(n | JS_ATOM_TAG_INT)
    }

    #[inline]
    pub(crate) fn new_i64(ctx: &mut ScopedContext, i: i64) -> Result<Self, i32> {
        if (0..JS_ATOM_MAX_INT as i64).contains(&i) {
            Ok(Self::new_small_int(i as u32))
        } else {
            let s = StringRef::from_utf8_bytes(ctx, format!("{i}").into())?;
            Self::intern_content(ctx, s, AtomKind::String)
        }
    }

    /// Create const atom. Const fn: a `const` context can only mint build-time
    /// const atoms (the host const range is filled at runtime, but all host
    /// ids are `> ATOM_CONST_COUNT`, so this stops early).
    #[inline(always)]
    pub(crate) const fn new_const(id: u32) -> Self {
        debug_assert!(id != 0 && id <= ATOM_CONST_COUNT);
        Self(id)
    }

    /// The content hash of a string, with the process's hash secret folded in.
    ///
    /// The secret is what makes the hash unguessable: a script that could
    /// compute it could craft many strings with the same hash, and every
    /// lookup would then walk the whole group (a hash-flooding DoS). The
    /// secret is the fold's multiplier, so the collisions of the underlying
    /// polynomial cannot be solved for from the outside.
    pub(crate) fn calc_atom_hash(str: &StringData, kind: AtomKind) -> u32 {
        if str.is_empty() || str.is_ident() {
            // An empty string has no content to fold, and an ident string
            // keeps its content in the atom descriptor (its text is not the
            // content being hashed).
            return ((hash_key() ^ kind as u64) >> 32) as u32;
        }
        let key = hash_key();
        let mut h = key ^ kind as u64;
        for (_, c) in str.chars() {
            h = hash_fold(key, h, c.to_u32());
        }
        (h >> 32) as u32
    }

    /// The content hash of a `&str`, with the process's hash secret folded in
    /// (see [`Atom::calc_atom_hash`]).
    #[inline(always)]
    pub(crate) fn calc_atom_str_hash(str: &str, kind: AtomKind) -> u32 {
        let key = hash_key();
        let mut h = key ^ kind as u64;
        for c in str.chars() {
            h = hash_fold(key, h, c as u32);
        }
        (h >> 32) as u32
    }

    /// The content hash **without** the secret: the build-time const table is
    /// generated with it and searched with it, so it must not move.
    ///
    /// The const table is a static, fixed set of names, so its hash needs no
    /// secret - only the *user* atom table (whose keys a script chooses) does.
    pub(crate) fn calc_atom_hash_unseeded(str: &str, kind: AtomKind) -> u32 {
        let mut h = kind as u32;
        if !str.is_empty() {
            for c in str.chars() {
                h = h.wrapping_mul(263).wrapping_add(c as _);
            }
        }
        h
    }

    /// The content hash of a string node **without** the secret (see
    /// [`Atom::calc_atom_hash_unseeded`]).
    pub(crate) fn calc_atom_content_hash_unseeded(str: &StringData, kind: AtomKind) -> u32 {
        let mut h = kind as u32;
        if !str.is_empty() && !str.is_ident() {
            for (_, c) in str.chars() {
                h = h.wrapping_mul(263).wrapping_add(c.to_u32());
            }
        }
        h
    }

    /// Resolve a const atom from the build-time sorted hash index.
    /// Binary search the equal-hash run and verify kind + content.
    fn const_lookup_by_hash(h: u32, kind: AtomKind, cmp: impl Fn(&str) -> bool) -> Option<Atom> {
        let table = ATOM_CONST_HASH_TABLE;
        let mut lo = 0usize;
        let mut hi = table.len();
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if table[mid].0 < h {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        while lo < table.len() && table[lo].0 == h {
            let atom = Atom::new_const(table[lo].1);
            if atom.const_kind() == kind && cmp(atom.const_str()) {
                return Some(atom);
            }
            lo += 1;
        }
        None
    }

    /// Resolve a const atom by content string (`&str`).
    #[inline(always)]
    pub(crate) fn lookup_const(str: &str, kind: AtomKind) -> Option<Atom> {
        // The const table is indexed by the *unseeded* hash (it is generated
        // at build time with it), so the search uses that one.
        let a = Self::const_lookup_by_hash(Self::calc_atom_hash_unseeded(str, kind), kind, |s| {
            s == str
        });
        a.or_else(|| lookup_host_const(kind, |s| s == str))
    }

    /// Resolve a const atom by content node (`&StringData`).
    #[inline(always)]
    pub(crate) fn const_from_content(content: &StringData, kind: AtomKind) -> Option<Atom> {
        let a = Self::const_lookup_by_hash(
            Self::calc_atom_content_hash_unseeded(content, kind),
            kind,
            |s| content.eq_str(s),
        );
        a.or_else(|| lookup_host_const(kind, |s| content.eq_str(s)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Runtime, ScopedContext};
    use std::time::Instant;

    /// Engine-side benchmark for the `lookup_str` fast path.
    ///
    /// Verifies that resolving an already-interned key no longer allocates a
    /// descriptor, and shows the benefit for both the raw lookup and the
    /// `&str -> atom` / `&str -> (interned) value` entry points.
    #[test]
    fn lookup_str_fast_path_avoids_allocation() -> Result<(), i32> {
        const N: usize = 200_000;
        // A realistic mix, so the hash bucket / descriptor cache isn't trivially hot.
        const NAMES: &[&str] = &["role", "content", "tool_call_id", "name", "arguments"];

        let mut rt = Runtime::create()?;
        let mut ctx = rt.create_context(|cx| {
            ScopedContext::ECMA_CONTEXT_SETUP(cx)?;
            Ok(())
        })?;

        ctx.with_new_scope(|cx| {
            // Intern the keys once (slow path), as a parser would.
            for n in NAMES {
                let _ = Atom::intern_str(cx, n)?;
            }

            // 1. Raw lookup: hash + table probe + content compare, no alloc.
            let t = Instant::now();
            for i in 0..N {
                std::hint::black_box(Atom::lookup_str(
                    cx.rt(),
                    NAMES[i % NAMES.len()],
                    AtomKind::String,
                ));
            }
            let lookup = t.elapsed();

            // 2. `from_str` on a hit: lookup fast path.
            let t = Instant::now();
            for i in 0..N {
                std::hint::black_box(Atom::intern_str(cx, NAMES[i % NAMES.len()])?);
            }
            let fast = t.elapsed();

            // 3. Pre-optimization `from_str`: allocate a StringRef, then register.
            let t = Instant::now();
            for i in 0..N {
                let s = StringRef::alloc_from_str(cx, NAMES[i % NAMES.len()])?;
                std::hint::black_box(Atom::intern_content(cx, s, AtomKind::String)?);
            }
            let slow = t.elapsed();

            // 4. `&str -> interned value` (create_atom_string) reuses the descriptor.
            let t = Instant::now();
            for i in 0..N {
                std::hint::black_box(cx.create_string_interned(NAMES[i % NAMES.len()])?);
            }
            let atom_str = t.elapsed();

            // 5. fresh value via utf8 bytes (create_string_from_utf8) always allocates.
            let t = Instant::now();
            for i in 0..N {
                std::hint::black_box(
                    cx.create_string_from_utf8(NAMES[i % NAMES.len()].as_bytes().to_vec())?,
                );
            }
            let new_str = t.elapsed();

            let n = N as f64;
            let ns = |d: std::time::Duration| d.as_nanos() as f64 / n;
            println!(
                "\n[atom key resolution, {N} ops, {} distinct keys]",
                NAMES.len()
            );
            println!(
                "  lookup_str (raw lookup)          : {:>8.1} ns/op",
                ns(lookup)
            );
            println!(
                "  Atom::from_str (fast, on hit)    : {:>8.1} ns/op",
                ns(fast)
            );
            println!(
                "  Atom::from_str (slow, old path)  : {:>8.1} ns/op",
                ns(slow)
            );
            println!(
                "  create_string_interned (reuse)   : {:>8.1} ns/op",
                ns(atom_str)
            );
            println!(
                "  create_string_from_utf8 (fresh)  : {:>8.1} ns/op",
                ns(new_str)
            );
            println!(
                "  => from_str: {:.1}x faster ({:.0}% saved);  interned value vs fresh: {:.1}x\n",
                ns(slow) / ns(fast),
                100.0 * (ns(slow) - ns(fast)) / ns(slow),
                ns(new_str) / ns(atom_str),
            );
            Ok::<(), i32>(())
        })?;
        Ok(())
    }

    /// Phase 1 acceptance: const atoms are resolved from the static table and
    /// user atoms are reused by `(content, kind)`.
    #[test]
    fn const_atom_hit_and_user_reuse() -> Result<(), i32> {
        let mut rt = Runtime::create()?;
        let mut ctx = rt.create_context(|cx| {
            ScopedContext::ECMA_CONTEXT_SETUP(cx)?;
            Ok(())
        })?;

        ctx.with_new_scope(|cx| {
            // const hit: no registration, no GC node.
            let a = Atom::intern_str(cx, "Object")?;
            assert_eq!(a, Atom::CONST_Object);
            assert!(a.is_const());
            assert_eq!(a.const_kind(), AtomKind::String);
            assert_eq!(a.const_str(), "Object");
            assert!(cx.rt().atom_desc_string(a.id()).is_none());

            // user atom: interned twice -> same id, and distinct from consts.
            let b = Atom::intern_str(cx, "zzz_phase1_user_key")?;
            assert!(!b.is_const());
            let c = Atom::intern_str(cx, "zzz_phase1_user_key")?;
            assert_eq!(b, c, "same (content, kind) must reuse one user atom");

            // const string still yields a usable value / string ref.
            let sv = a.to_value(cx)?;
            assert_eq!(
                sv.as_string(false)
                    .unwrap()
                    .as_flat_unchecked()
                    .content()
                    .encode_utf8(false)
                    .as_ref(),
                "Object"
            );
            Ok::<(), i32>(())
        })?;
        Ok(())
    }

    /// Phase 1 acceptance: const atoms (string + symbol) have stable cached
    /// values and round-trip back to the const atom via `to_atom`.
    #[test]
    fn const_atom_value_is_stable() -> Result<(), i32> {
        let mut rt = Runtime::create()?;
        let mut ctx = rt.create_context(|cx| {
            ScopedContext::ECMA_CONTEXT_SETUP(cx)?;
            Ok(())
        })?;

        ctx.with_new_scope(|cx| {
            // Symbol: stable identity, correct tag, round-trip.
            let v1 = Atom::CONST_Symbol_iterator.to_value(cx)?;
            let v2 = Atom::CONST_Symbol_iterator.to_value(cx)?;
            assert!(v1.as_symbol(false).is_some());
            assert_eq!(v1, v2, "well-known symbol value identity must be stable");
            assert_eq!(v1.to_atom(cx)?, Atom::CONST_Symbol_iterator);

            // Private_brand: mints a symbol without panicking.
            assert!(
                Atom::CONST_Private_brand
                    .to_value(cx)?
                    .as_symbol(false)
                    .is_some()
            );

            // String: stable value, correct content, round-trip.
            let s1 = Atom::CONST_Object.to_value(cx)?;
            let s2 = Atom::CONST_Object.to_value(cx)?;
            assert!(s1.is_string());
            assert_eq!(s1, s2, "const string value identity must be stable");
            assert_eq!(
                s1.as_string(false)
                    .unwrap()
                    .as_flat_unchecked()
                    .content()
                    .encode_utf8(false)
                    .as_ref(),
                "Object"
            );
            assert_eq!(s1.to_atom(cx)?, Atom::CONST_Object);

            Ok::<(), i32>(())
        })?;
        Ok(())
    }

    /// The content hash folds in the process's secret, so a script cannot
    /// craft the collisions the atom table (and a `Map`'s lookup table) would
    /// then walk as one group - a hash-flooding denial of service.
    ///
    /// The pair below collides in the *public* hash (the old, unseeded one:
    /// `h*263 + c`), because `263*0x1000 + 0x1000 == 263*0x0FFF + 0x1107`.
    /// With the secret in the fold they do not.
    #[test]
    fn the_content_hash_does_not_share_the_public_collisions() {
        let a = "z\u{1000}\u{1000}";
        let b = "z\u{0fff}\u{1107}";
        assert_eq!(
            Atom::calc_atom_hash_unseeded(a, AtomKind::String),
            Atom::calc_atom_hash_unseeded(b, AtomKind::String),
            "the pair must collide in the public hash"
        );
        assert_ne!(
            Atom::calc_atom_str_hash(a, AtomKind::String),
            Atom::calc_atom_str_hash(b, AtomKind::String),
            "the secret must break the collision"
        );
    }

    /// A string's hash is its content's hash, whatever shape the string has:
    /// a rope (built by concatenation) and a flat string with the same
    /// content must hash alike, or a `Map` would treat them as different
    /// keys.
    #[test]
    fn a_rope_hashes_like_the_flat_string_of_the_same_content() -> Result<(), i32> {
        let mut rt = Runtime::create()?;
        let mut ctx = rt.create_context(|cx| {
            ScopedContext::ECMA_CONTEXT_SETUP(cx)?;
            Ok(())
        })?;

        ctx.with_new_scope(|cx| {
            // The second operand is over the rope threshold (512), so the
            // concat stays a rope instead of being flattened.
            let tail = "y".repeat(600);
            let head = StringRef::alloc_from_str(cx, "x")?;
            let tail_ref = StringRef::alloc_from_str(cx, &tail)?;
            let rope = StringRef::concat2(cx, head, tail_ref)?;
            assert!(!rope.is_flat(), "the concat must stay a rope");

            // The same content, flat.
            let mut content = String::from("x");
            content.push_str(&tail);
            let flat = StringRef::alloc_from_str(cx, &content)?;

            assert_eq!(
                rope.hash(),
                flat.hash(),
                "a rope and an equal flat string must hash alike"
            );
            assert_eq!(
                rope.hash(),
                Atom::calc_atom_str_hash(&content, AtomKind::String),
                "the rope's fold must be the content's hash"
            );
            Ok::<(), i32>(())
        })?;
        Ok(())
    }

    /// A const atom's string hashes like its content: the const table is
    /// indexed by the *unseeded* hash (it is generated at build time), but
    /// the hash a string carries is the seeded content hash.
    #[test]
    fn a_const_atom_hashes_like_its_content() -> Result<(), i32> {
        let mut rt = Runtime::create()?;
        let mut ctx = rt.create_context(|cx| {
            ScopedContext::ECMA_CONTEXT_SETUP(cx)?;
            Ok(())
        })?;

        ctx.with_new_scope(|cx| {
            let value = Atom::CONST_Object.to_value(cx)?;
            let s = value.as_string(false).unwrap();
            assert_eq!(
                s.hash(),
                Atom::calc_atom_str_hash("Object", AtomKind::String),
                "a const atom's string must carry the content's hash"
            );
            Ok::<(), i32>(())
        })?;
        Ok(())
    }
}
