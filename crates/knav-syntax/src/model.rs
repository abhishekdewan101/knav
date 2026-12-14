use serde::{Deserialize, Serialize};
use std::borrow::Borrow;
use std::collections::HashMap;
use std::fmt;
use std::num::NonZeroU32;
use std::ops::Deref;
use std::ptr;
use std::sync::atomic::{AtomicPtr, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock, RwLock};

// ---------------------------------------------------------------------------
// Interned identifier names
// ---------------------------------------------------------------------------

/// An interned identifier string (4-byte id).
///
/// Occurrence-heavy summaries store a 4-byte id instead of an owned `String`, so a name that
/// appears thousands of times has exactly one heap allocation for the whole process. Reads are
/// lock-free: the id selects a slot in a chunked slot table and the slot publishes the string
/// through an atomic pointer (#212).
///
/// # Handle lifetime
///
/// Slots are reference counted per indexed file: `knav-index` calls
/// [`retain_summary_symbols`] when a file enters the index and [`release_summary_symbols`]
/// when it is re-parsed or removed. A slot index is recycled once the count reaches zero, but
/// every handle also carries the slot generation it was created in. A stale handle therefore
/// never observes the string of a later occupant: it resolves its own retired allocation,
/// which is pinned by the first read and stays alive for the rest of the process.
/// [`reclaim_retired_if_quiescent`] frees only retired allocations that no handle has ever
/// resolved. Ad-hoc interns that never enter an index are kept for the lifetime of the
/// process as well.
#[derive(Clone, Copy)]
pub struct Symbol(NonZeroU32);

/// A slot id is `SLOT_INDEX_BITS` wide; the remaining bits of a 4-byte handle carry the
/// generation. Generation `0` is never used and the all-ones generation is the overflow
/// sentinel, so a slot is retired permanently after `SLOT_MAX_GENERATION` reuses.
const SLOT_INDEX_BITS: u32 = 22;
const SLOT_INDEX_MASK: u32 = (1 << SLOT_INDEX_BITS) - 1;
const SLOT_MAX_GENERATION: u32 = (1 << (32 - SLOT_INDEX_BITS)) - 2;
const SLOT_RETIRED_GENERATION: u32 = (1 << (32 - SLOT_INDEX_BITS)) - 1;

fn pack_slot(id: u32, generation: u32) -> NonZeroU32 {
    debug_assert!(id <= SLOT_INDEX_MASK);
    debug_assert!(generation >= 1 && generation <= SLOT_MAX_GENERATION);
    NonZeroU32::new((generation << SLOT_INDEX_BITS) | id).unwrap()
}

fn unpack_slot(raw: u32) -> (u32, u32) {
    (raw & SLOT_INDEX_MASK, raw >> SLOT_INDEX_BITS)
}

fn retired_key(id: u32, generation: u32) -> u64 {
    ((id as u64) << 32) | generation as u64
}

const SYMBOL_CHUNK_BITS: usize = 12;
const SYMBOL_CHUNK_SIZE: usize = 1 << SYMBOL_CHUNK_BITS;
const SYMBOL_CHUNK_MASK: usize = SYMBOL_CHUNK_SIZE - 1;
/// 1024 chunks * 4096 slots = 4,194,304 concurrently interned names. Slots are recycled, so
/// this bounds the number of live names, not the number of names a session ever sees.
const SYMBOL_MAX_CHUNKS: usize = 1024;
const SYMBOL_CAPACITY: usize = SYMBOL_CHUNK_SIZE * SYMBOL_MAX_CHUNKS;

/// One publish-once-then-recyclable pointer plus the generation of its current occupant.
/// Readers only ever perform atomic loads, so `as_str`/`as_slice` stay lock-free on the
/// current-generation fast path.
struct InternSlot<T> {
    ptr: AtomicPtr<T>,
    generation: AtomicU32,
}

impl<T> InternSlot<T> {
    const fn new() -> Self {
        Self {
            ptr: AtomicPtr::new(ptr::null_mut()),
            generation: AtomicU32::new(1),
        }
    }
}

/// One retired allocation kept for stale handles.
///
/// `pinned` is set (under the map lock) the first time a reader resolves the entry. A pinned
/// allocation is never freed: `as_str`/`as_slice` hand out `&'static` references into it that
/// the type system cannot tie to a guard, so there is no point at which reclamation could
/// prove the reference is gone. Unpinned entries have never been handed to a reader and are
/// safe to free from [`reclaim_retired_if_quiescent`].
struct RetiredAlloc {
    ptr: usize,
    pinned: bool,
}

/// Retired allocations indexed by `(slot id, generation)`. Handles are `Copy` and untracked,
/// so an allocation can never be proven unreachable; retiring it keeps every stale handle
/// valid while the map entry and slot index are reclaimed. Entries are removed only by
/// [`reclaim_retired_if_quiescent`], which the caller may run when no transient handle can
/// still reference them.
static RETIRED_SYMBOLS: OnceLock<Mutex<HashMap<u64, RetiredAlloc>>> = OnceLock::new();
static RETIRED_CHAINS: OnceLock<Mutex<HashMap<u64, RetiredAlloc>>> = OnceLock::new();

static SYMBOL_SLOTS: [OnceLock<Box<[InternSlot<String>]>>; SYMBOL_MAX_CHUNKS] =
    [const { OnceLock::new() }; SYMBOL_MAX_CHUNKS];

fn alloc_symbol_slot(id: usize) -> &'static InternSlot<String> {
    debug_assert!(id < SYMBOL_CAPACITY);
    let chunk = SYMBOL_SLOTS[id >> SYMBOL_CHUNK_BITS].get_or_init(|| {
        (0..SYMBOL_CHUNK_SIZE)
            .map(|_| InternSlot::new())
            .collect::<Vec<_>>()
            .into_boxed_slice()
    });
    &chunk[id & SYMBOL_CHUNK_MASK]
}

fn symbol_slot(id: usize) -> Option<&'static InternSlot<String>> {
    let chunk = SYMBOL_SLOTS.get(id >> SYMBOL_CHUNK_BITS)?.get()?;
    Some(&chunk[id & SYMBOL_CHUNK_MASK])
}

struct StringInterner {
    map: HashMap<&'static str, u32>,
    /// Reference count per slot id. `0` means "not owned by a file": ad-hoc interns stay in
    /// the map but are never reclaimed automatically.
    refs: Vec<u32>,
    free: Vec<u32>,
    /// Ids whose count reached zero while a summary was being parsed/deserialized but not
    /// yet retained; drained once no such summary can still hold a handle.
    pending: Vec<u32>,
}

static STRING_INTERNER: OnceLock<RwLock<StringInterner>> = OnceLock::new();

fn string_interner() -> &'static RwLock<StringInterner> {
    STRING_INTERNER.get_or_init(|| {
        RwLock::new(StringInterner {
            map: HashMap::new(),
            refs: Vec::new(),
            free: Vec::new(),
            pending: Vec::new(),
        })
    })
}

/// Counts summaries that are parsed (or deserialized) but not yet retained. Slots are not
/// reclaimed while this is non-zero, so an in-flight summary can always register safely.
static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

/// RAII guard for the window between interning a summary's strings and retaining them in
/// the index. `knav-index` holds one around every parse/deserialize + retain pair.
pub struct InternGuard(());

impl InternGuard {
    pub fn begin() -> Self {
        IN_FLIGHT.fetch_add(1, Ordering::AcqRel);
        Self(())
    }
}

impl Drop for InternGuard {
    fn drop(&mut self) {
        if IN_FLIGHT.fetch_sub(1, Ordering::AcqRel) == 1 {
            drain_pending_symbols();
            drain_pending_chains();
        }
    }
}

fn reclaim_symbol_locked(it: &mut StringInterner, id: u32) {
    let Some(slot) = symbol_slot(id as usize) else {
        return;
    };
    let generation = slot.generation.load(Ordering::Acquire);
    let raw = slot.ptr.load(Ordering::Acquire);
    if raw.is_null() {
        return;
    }
    // Retire the allocation *before* clearing the slot: a concurrent reader that sees the
    // null pointer must still be able to resolve this generation. Retired allocations are
    // never freed, so stale `Copy` handles can never observe a later occupant.
    let key: &'static str = unsafe { (*raw).as_str() };
    retired_symbols()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            retired_key(id, generation),
            RetiredAlloc {
                ptr: raw as usize,
                pinned: false,
            },
        );
    slot.ptr.store(ptr::null_mut(), Ordering::Release);
    it.map.remove(key);
    if generation < SLOT_MAX_GENERATION {
        slot.generation.store(generation + 1, Ordering::Release);
        it.free.push(id);
    } else {
        // The handle generation field is exhausted: keep the slot retired forever rather
        // than letting a stale handle alias a much later occupant.
        slot.generation
            .store(SLOT_RETIRED_GENERATION, Ordering::Release);
    }
}

fn retired_symbols() -> &'static Mutex<HashMap<u64, RetiredAlloc>> {
    RETIRED_SYMBOLS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn retired_symbol(id: u32, generation: u32) -> Option<&'static str> {
    let ptr = {
        let mut retired = retired_symbols().lock().unwrap_or_else(|e| e.into_inner());
        let entry = retired.get_mut(&retired_key(id, generation))?;
        // Pin before handing out the reference. Reclamation drains only unpinned entries
        // while holding this same lock, so a pinned allocation can never be freed.
        entry.pinned = true;
        entry.ptr
    };
    // SAFETY: the entry was pinned under the retired-map lock above and `pinned` is never
    // cleared, so `reclaim_retired_if_quiescent` never frees this allocation.
    Some(unsafe { &*(ptr as *const String) }.as_str())
}

fn drain_pending_symbols() {
    let mut guard = string_interner().write().unwrap_or_else(|e| e.into_inner());
    let pending = std::mem::take(&mut guard.pending);
    for id in pending {
        if guard.refs.get(id as usize).copied() == Some(0) {
            reclaim_symbol_locked(&mut guard, id);
        }
    }
}

impl Symbol {
    fn from_slot(id: u32, generation: u32) -> Self {
        Self(pack_slot(id, generation))
    }

    fn current(id: u32) -> Self {
        let generation = symbol_slot(id as usize)
            .map(|slot| slot.generation.load(Ordering::Acquire))
            .unwrap_or(1);
        if generation > SLOT_MAX_GENERATION {
            return Self::overflow();
        }
        Self::from_slot(id, generation)
    }

    /// Sentinel returned when the live-name capacity is exhausted: it has no backing string
    /// (`as_str` yields `""`), so interning can never index past the slot table.
    fn overflow() -> Self {
        Self(NonZeroU32::new(u32::MAX).unwrap())
    }

    fn is_overflow(self) -> bool {
        self.0.get() == u32::MAX
    }

    fn slot_id(self) -> Option<u32> {
        if self.is_overflow() {
            return None;
        }
        Some(unpack_slot(self.0.get()).0)
    }

    pub fn intern(s: &str) -> Self {
        {
            let guard = string_interner().read().unwrap_or_else(|e| e.into_inner());
            if let Some(&id) = guard.map.get(s) {
                return Self::current(id);
            }
        }
        let mut guard = string_interner().write().unwrap_or_else(|e| e.into_inner());
        intern_symbol_locked(&mut guard, s)
    }

    pub fn as_str(self) -> &'static str {
        if self.is_overflow() {
            return "";
        }
        let (id, generation) = unpack_slot(self.0.get());
        let Some(slot) = symbol_slot(id as usize) else {
            return "";
        };
        // Seqlock-style read: the generation may change while the pointer is being replaced.
        loop {
            let before = slot.generation.load(Ordering::Acquire);
            let raw = slot.ptr.load(Ordering::Acquire);
            let after = slot.generation.load(Ordering::Acquire);
            if before != after {
                continue;
            }
            if before == generation {
                if !raw.is_null() {
                    // SAFETY: published allocations are never freed.
                    return unsafe { (*raw).as_str() };
                }
            }
            break;
        }
        retired_symbol(id, generation).unwrap_or("")
    }
}

fn intern_symbol_locked(it: &mut StringInterner, s: &str) -> Symbol {
    if let Some(&id) = it.map.get(s) {
        return Symbol::current(id);
    }
    let id = if let Some(id) = it.free.pop() {
        id
    } else {
        if it.refs.len() >= SYMBOL_CAPACITY {
            return Symbol::overflow();
        }
        it.refs.push(0);
        (it.refs.len() - 1) as u32
    };
    let raw = Box::into_raw(Box::new(s.to_owned()));
    let slot = alloc_symbol_slot(id as usize);
    debug_assert!(slot.ptr.load(Ordering::Relaxed).is_null());
    let generation = slot.generation.load(Ordering::Acquire);
    debug_assert!(generation <= SLOT_MAX_GENERATION);
    slot.ptr.store(raw, Ordering::Release);
    // SAFETY: the allocation lives for the rest of the process.
    let key: &'static str = unsafe { (*raw).as_str() };
    it.map.insert(key, id);
    it.refs[id as usize] = 0;
    Symbol::from_slot(id, generation)
}

impl Default for Symbol {
    fn default() -> Self {
        Self::intern("")
    }
}

impl Deref for Symbol {
    type Target = str;
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl std::hash::Hash for Symbol {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        // Must agree with `str`'s hash so `HashMap<Symbol, _>::get(&str)` works.
        self.as_str().hash(state);
    }
}

impl Borrow<str> for Symbol {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<str> for Symbol {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for Symbol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Debug for Symbol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl PartialEq for Symbol {
    fn eq(&self, other: &Self) -> bool {
        if self.0 == other.0 {
            return true;
        }
        // Different generations can still denote the same string (a stale handle versus a
        // freshly interned one), and `Hash` is defined over the string, so compare the text.
        self.as_str() == other.as_str()
    }
}

impl Eq for Symbol {}

impl PartialEq<str> for Symbol {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for Symbol {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<String> for Symbol {
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other.as_str()
    }
}

impl PartialEq<Symbol> for str {
    fn eq(&self, other: &Symbol) -> bool {
        self == other.as_str()
    }
}

impl PartialEq<Symbol> for &str {
    fn eq(&self, other: &Symbol) -> bool {
        *self == other.as_str()
    }
}

impl PartialEq<Symbol> for String {
    fn eq(&self, other: &Symbol) -> bool {
        self.as_str() == other.as_str()
    }
}

impl PartialOrd for Symbol {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Symbol {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.as_str().cmp(other.as_str())
    }
}

impl From<&str> for Symbol {
    fn from(s: &str) -> Self {
        Self::intern(s)
    }
}

impl From<String> for Symbol {
    fn from(s: String) -> Self {
        Self::intern(&s)
    }
}

impl Serialize for Symbol {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Symbol {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Ok(Symbol::intern(&s))
    }
}

/// Number of identifier strings currently held by the process-global interner.
#[doc(hidden)]
pub fn interned_symbol_count() -> usize {
    string_interner()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .map
        .len()
}

/// Number of identifier strings starting with `prefix` that are still owned by at least
/// one index file. Unlike [`interned_symbol_count_with_prefix`] this ignores entries whose
/// reclamation is deferred behind an in-flight parse, so it is deterministic.
#[doc(hidden)]
pub fn file_owned_symbol_count_with_prefix(prefix: &str) -> usize {
    let guard = string_interner().read().unwrap_or_else(|e| e.into_inner());
    guard
        .map
        .iter()
        .filter(|(k, id)| {
            k.starts_with(prefix) && guard.refs.get(**id as usize).copied().unwrap_or(0) > 0
        })
        .count()
}

/// Number of identifier strings starting with `prefix` currently held by the interner.
/// Tests use a unique prefix so they measure only their own entries even when the suite
/// runs in parallel.
#[doc(hidden)]
pub fn interned_symbol_count_with_prefix(prefix: &str) -> usize {
    string_interner()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .map
        .keys()
        .filter(|k| k.starts_with(prefix))
        .count()
}

// ---------------------------------------------------------------------------
// Interned qualifier chains
// ---------------------------------------------------------------------------

/// Interned qualifier chain for an occurrence (`["a", "b"]` for `c` in `a.b.c`).
/// Most chains are empty, so the empty value costs 4 bytes and non-empty chains share
/// one allocation per distinct chain.
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct QualifierChain(Option<NonZeroU32>);

static CHAIN_SLOTS: [OnceLock<Box<[InternSlot<Vec<String>>]>>; SYMBOL_MAX_CHUNKS] =
    [const { OnceLock::new() }; SYMBOL_MAX_CHUNKS];

fn alloc_chain_slot(id: usize) -> &'static InternSlot<Vec<String>> {
    debug_assert!(id < SYMBOL_CAPACITY);
    let chunk = CHAIN_SLOTS[id >> SYMBOL_CHUNK_BITS].get_or_init(|| {
        (0..SYMBOL_CHUNK_SIZE)
            .map(|_| InternSlot::new())
            .collect::<Vec<_>>()
            .into_boxed_slice()
    });
    &chunk[id & SYMBOL_CHUNK_MASK]
}

fn chain_slot(id: usize) -> Option<&'static InternSlot<Vec<String>>> {
    let chunk = CHAIN_SLOTS.get(id >> SYMBOL_CHUNK_BITS)?.get()?;
    Some(&chunk[id & SYMBOL_CHUNK_MASK])
}

struct ChainInterner {
    map: HashMap<&'static [String], u32>,
    refs: Vec<u32>,
    free: Vec<u32>,
    pending: Vec<u32>,
}

static CHAIN_INTERNER: OnceLock<RwLock<ChainInterner>> = OnceLock::new();

fn chain_interner() -> &'static RwLock<ChainInterner> {
    CHAIN_INTERNER.get_or_init(|| {
        RwLock::new(ChainInterner {
            map: HashMap::new(),
            refs: Vec::new(),
            free: Vec::new(),
            pending: Vec::new(),
        })
    })
}

fn reclaim_chain_locked(it: &mut ChainInterner, id: u32) {
    let Some(slot) = chain_slot(id as usize) else {
        return;
    };
    let generation = slot.generation.load(Ordering::Acquire);
    let raw = slot.ptr.load(Ordering::Acquire);
    if raw.is_null() {
        return;
    }
    // See `reclaim_symbol_locked`: retire before clearing so stale handles stay resolvable.
    let key: &'static [String] = unsafe { (*raw).as_slice() };
    retired_chains()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            retired_key(id, generation),
            RetiredAlloc {
                ptr: raw as usize,
                pinned: false,
            },
        );
    slot.ptr.store(ptr::null_mut(), Ordering::Release);
    it.map.remove(key);
    if generation < SLOT_MAX_GENERATION {
        slot.generation.store(generation + 1, Ordering::Release);
        it.free.push(id);
    } else {
        slot.generation
            .store(SLOT_RETIRED_GENERATION, Ordering::Release);
    }
}

fn retired_chains() -> &'static Mutex<HashMap<u64, RetiredAlloc>> {
    RETIRED_CHAINS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn retired_chain(id: u32, generation: u32) -> Option<&'static [String]> {
    let ptr = {
        let mut retired = retired_chains().lock().unwrap_or_else(|e| e.into_inner());
        let entry = retired.get_mut(&retired_key(id, generation))?;
        // See `retired_symbol`: pin under the lock before exposing the reference.
        entry.pinned = true;
        entry.ptr
    };
    // SAFETY: pinned entries are never freed by `reclaim_retired_if_quiescent`.
    Some(unsafe { &*(ptr as *const Vec<String>) }.as_slice())
}

fn drain_pending_chains() {
    let mut guard = chain_interner().write().unwrap_or_else(|e| e.into_inner());
    let pending = std::mem::take(&mut guard.pending);
    for id in pending {
        if guard.refs.get(id as usize).copied() == Some(0) {
            reclaim_chain_locked(&mut guard, id);
        }
    }
}

impl QualifierChain {
    fn from_slot(id: u32, generation: u32) -> Self {
        Self(Some(pack_slot(id, generation)))
    }

    fn current(id: u32) -> Self {
        let generation = chain_slot(id as usize)
            .map(|slot| slot.generation.load(Ordering::Acquire))
            .unwrap_or(1);
        if generation > SLOT_MAX_GENERATION {
            return Self(None);
        }
        Self::from_slot(id, generation)
    }
}

fn intern_chain(mut chain: Vec<String>) -> QualifierChain {
    if chain.is_empty() {
        return QualifierChain(None);
    }
    {
        let guard = chain_interner().read().unwrap_or_else(|e| e.into_inner());
        if let Some(&id) = guard.map.get(chain.as_slice()) {
            return QualifierChain::current(id);
        }
    }
    let mut guard = chain_interner().write().unwrap_or_else(|e| e.into_inner());
    if let Some(&id) = guard.map.get(chain.as_slice()) {
        return QualifierChain::current(id);
    }
    let id = if let Some(id) = guard.free.pop() {
        id
    } else {
        if guard.refs.len() >= SYMBOL_CAPACITY {
            return QualifierChain(None);
        }
        guard.refs.push(0);
        (guard.refs.len() - 1) as u32
    };
    // The chain is immutable once built and the slot is read through a thin `AtomicPtr`,
    // so a `Box<[String]>` fat pointer cannot be stored. Exact capacity is the equivalent
    // memory win: `Vec` growth leaves up to 2x slack on short chains (#490).
    chain.shrink_to_fit();
    let raw = Box::into_raw(Box::new(chain));
    let slot = alloc_chain_slot(id as usize);
    debug_assert!(slot.ptr.load(Ordering::Relaxed).is_null());
    let generation = slot.generation.load(Ordering::Acquire);
    debug_assert!(generation <= SLOT_MAX_GENERATION);
    slot.ptr.store(raw, Ordering::Release);
    // SAFETY: the allocation lives for the rest of the process.
    let key: &'static [String] = unsafe { (*raw).as_slice() };
    guard.map.insert(key, id);
    guard.refs[id as usize] = 0;
    QualifierChain::from_slot(id, generation)
}

impl QualifierChain {
    fn id(self) -> Option<u32> {
        self.0.map(|raw| unpack_slot(raw.get()).0)
    }

    pub fn as_slice(&self) -> &'static [String] {
        let Some(raw_handle) = self.0 else {
            return &[];
        };
        let (id, generation) = unpack_slot(raw_handle.get());
        let Some(slot) = chain_slot(id as usize) else {
            return &[];
        };
        loop {
            let before = slot.generation.load(Ordering::Acquire);
            let raw = slot.ptr.load(Ordering::Acquire);
            let after = slot.generation.load(Ordering::Acquire);
            if before != after {
                continue;
            }
            if before == generation {
                if !raw.is_null() {
                    // SAFETY: published allocations are never freed.
                    return unsafe { (*raw).as_slice() };
                }
            }
            break;
        }
        retired_chain(id, generation).unwrap_or(&[])
    }

    /// Append a segment, re-interning the resulting chain (used by inference helpers).
    pub fn push(&mut self, name: Symbol) {
        let mut v = self.as_slice().to_vec();
        v.push(name.to_string());
        *self = v.into();
    }
}

impl Deref for QualifierChain {
    type Target = [String];
    fn deref(&self) -> &[String] {
        self.as_slice()
    }
}

impl From<Vec<String>> for QualifierChain {
    fn from(v: Vec<String>) -> Self {
        intern_chain(v)
    }
}

impl From<&[String]> for QualifierChain {
    fn from(v: &[String]) -> Self {
        intern_chain(v.to_vec())
    }
}

impl fmt::Debug for QualifierChain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_slice(), f)
    }
}

impl PartialEq<Vec<&str>> for QualifierChain {
    fn eq(&self, other: &Vec<&str>) -> bool {
        self.len() == other.len() && self.iter().zip(other).all(|(a, b)| a == b)
    }
}

impl PartialEq<Vec<String>> for QualifierChain {
    fn eq(&self, other: &Vec<String>) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl Serialize for QualifierChain {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.as_slice().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for QualifierChain {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let v = Vec::<String>::deserialize(deserializer)?;
        Ok(v.into())
    }
}

/// Number of qualifier chains currently held by the process-global interner.
#[doc(hidden)]
pub fn interned_chain_count() -> usize {
    chain_interner()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .map
        .len()
}

/// Number of qualifier chains whose first segment starts with `prefix` and that are still
/// owned by at least one index file (see [`file_owned_symbol_count_with_prefix`]).
#[doc(hidden)]
pub fn file_owned_chain_count_with_prefix(prefix: &str) -> usize {
    let guard = chain_interner().read().unwrap_or_else(|e| e.into_inner());
    guard
        .map
        .iter()
        .filter(|(c, id)| {
            c.first().is_some_and(|s| s.starts_with(prefix))
                && guard.refs.get(**id as usize).copied().unwrap_or(0) > 0
        })
        .count()
}

/// Number of interned qualifier chains whose first segment starts with `prefix`.
#[doc(hidden)]
pub fn interned_chain_count_with_prefix(prefix: &str) -> usize {
    chain_interner()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .map
        .keys()
        .filter(|c| c.first().is_some_and(|s| s.starts_with(prefix)))
        .count()
}

/// Number of retired (recycled) symbol allocations still kept for stale handles.
#[doc(hidden)]
pub fn retired_symbol_count() -> usize {
    RETIRED_SYMBOLS
        .get()
        .map(|m| m.lock().unwrap_or_else(|e| e.into_inner()).len())
        .unwrap_or(0)
}

/// Number of retired (recycled) qualifier-chain allocations still kept for stale handles.
#[doc(hidden)]
pub fn retired_chain_count() -> usize {
    RETIRED_CHAINS
        .get()
        .map(|m| m.lock().unwrap_or_else(|e| e.into_inner()).len())
        .unwrap_or(0)
}

/// Number of retired symbol allocations pinned by a reader and therefore never freed.
#[doc(hidden)]
pub fn pinned_symbol_count() -> usize {
    RETIRED_SYMBOLS
        .get()
        .map(|m| {
            m.lock()
                .unwrap_or_else(|e| e.into_inner())
                .values()
                .filter(|e| e.pinned)
                .count()
        })
        .unwrap_or(0)
}

/// Number of retired qualifier-chain allocations pinned by a reader and never freed.
#[doc(hidden)]
pub fn pinned_chain_count() -> usize {
    RETIRED_CHAINS
        .get()
        .map(|m| {
            m.lock()
                .unwrap_or_else(|e| e.into_inner())
                .values()
                .filter(|e| e.pinned)
                .count()
        })
        .unwrap_or(0)
}

/// Free the heap allocations of recycled symbol and qualifier-chain slots and return how
/// many were freed. Returns `0` while a parse/deserialize is in flight.
///
/// # Caller contract
///
/// `Symbol`/`QualifierChain` handles are `Copy` and untracked, so a retired allocation can
/// never be *proven* unreachable. Call this only at a quiescent point where
/// - no [`InternGuard`] is held by any thread (`IN_FLIGHT == 0`), and
/// - no transient handle that outlived its file's index entry is still held anywhere
///   outside a retained `WorkspaceIndex` summary.
///
/// Handles owned by retained summaries are never affected: their slots have a non-zero
/// file reference count and were never retired. Retired entries that a stale handle has
/// already resolved are pinned by the reader and are deliberately kept forever, so the
/// returned reference stays valid; a stale handle that was never resolved afterwards
/// returns `""` (it never observes another occupant's string). The LSP calls this between
/// synchronous message-loop turns, never during a request.
pub fn reclaim_retired_if_quiescent() -> usize {
    if IN_FLIGHT.load(Ordering::Acquire) != 0 {
        return 0;
    }
    let mut freed = 0;
    if let Some(retired) = RETIRED_SYMBOLS.get() {
        let mut retired = retired.lock().unwrap_or_else(|e| e.into_inner());
        retired.retain(|_, entry| {
            if entry.pinned {
                return true;
            }
            // SAFETY: an unpinned entry has never been handed to a reader (readers pin
            // under this same lock before returning a reference), and the caller
            // guarantees no transient handle can still resolve it.
            drop(unsafe { Box::from_raw(entry.ptr as *mut String) });
            freed += 1;
            false
        });
    }
    if let Some(retired) = RETIRED_CHAINS.get() {
        let mut retired = retired.lock().unwrap_or_else(|e| e.into_inner());
        retired.retain(|_, entry| {
            if entry.pinned {
                return true;
            }
            // SAFETY: see `RETIRED_SYMBOLS` above.
            drop(unsafe { Box::from_raw(entry.ptr as *mut Vec<String>) });
            freed += 1;
            false
        });
    }
    freed
}

// ---------------------------------------------------------------------------
// Per-file interner ownership
// ---------------------------------------------------------------------------

fn visit_init_hint_symbols(hint: &InitExprHint, f: &mut impl FnMut(Symbol)) {
    match hint {
        InitExprHint::LambdaParam { arg_name, .. } => {
            if let Some(name) = arg_name {
                f(*name);
            }
        }
        InitExprHint::Delegated { inner }
        | InitExprHint::DelegatedValue { inner }
        | InitExprHint::DestructuredComponent { inner, .. } => {
            visit_init_hint_symbols(inner, f);
        }
        _ => {}
    }
}

fn visit_summary(
    summary: &ParsedFileSummary,
    on_symbol: &mut impl FnMut(Symbol),
    on_chain: &mut impl FnMut(QualifierChain),
) {
    for occ in &summary.occurrences {
        on_symbol(occ.name);
        on_chain(occ.qualifier_chain);
        if let Some(callee) = occ.callee_hint {
            on_symbol(callee);
        }
    }
    for decl in &summary.decls {
        if let Some(hint) = &decl.init_hint {
            visit_init_hint_symbols(hint, on_symbol);
        }
    }
    for local in &summary.locals {
        if let Some(hint) = &local.init_hint {
            visit_init_hint_symbols(hint, on_symbol);
        }
    }
}

/// Register one file's ownership of the symbols and qualifier chains in `summary`.
/// Called exactly once per summary when it enters a `WorkspaceIndex`.
pub fn retain_summary_symbols(summary: &ParsedFileSummary) {
    let mut symbols = string_interner().write().unwrap_or_else(|e| e.into_inner());
    let mut chains = chain_interner().write().unwrap_or_else(|e| e.into_inner());
    visit_summary(
        summary,
        &mut |sym| {
            if let Some(id) = sym.slot_id() {
                if let Some(r) = symbols.refs.get_mut(id as usize) {
                    *r = r.saturating_add(1);
                }
            }
        },
        &mut |chain| {
            if let Some(id) = chain.id() {
                if let Some(r) = chains.refs.get_mut(id as usize) {
                    *r = r.saturating_add(1);
                }
            }
        },
    );
}

/// Drop one file's ownership of the symbols and qualifier chains in `summary`, recycling
/// slots whose count reaches zero. Called exactly once when the summary leaves the index.
pub fn release_summary_symbols(summary: &ParsedFileSummary) {
    let mut symbols = string_interner().write().unwrap_or_else(|e| e.into_inner());
    let mut chains = chain_interner().write().unwrap_or_else(|e| e.into_inner());
    let mut dead_symbols: Vec<u32> = Vec::new();
    let mut dead_chains: Vec<u32> = Vec::new();
    visit_summary(
        summary,
        &mut |sym| {
            if let Some(id) = sym.slot_id() {
                if let Some(r) = symbols.refs.get_mut(id as usize) {
                    *r = r.saturating_sub(1);
                    if *r == 0 {
                        dead_symbols.push(id);
                    }
                }
            }
        },
        &mut |chain| {
            if let Some(id) = chain.id() {
                if let Some(r) = chains.refs.get_mut(id as usize) {
                    *r = r.saturating_sub(1);
                    if *r == 0 {
                        dead_chains.push(id);
                    }
                }
            }
        },
    );
    let defer = IN_FLIGHT.load(Ordering::Acquire) > 0;
    for id in dead_symbols {
        if defer {
            symbols.pending.push(id);
        } else {
            reclaim_symbol_locked(&mut symbols, id);
        }
    }
    for id in dead_chains {
        if defer {
            chains.pending.push(id);
        } else {
            reclaim_chain_locked(&mut chains, id);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SourceLanguage {
    Kotlin,
    Java,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct TextSpan {
    pub start_byte: u32,
    pub end_byte: u32,
    /// 0-based line & UTF-8 byte/char column (ASCII fast path; UTF-16 adjusted at LSP layer)
    pub start_line: u32,
    pub start_col: u32,
    pub end_line: u32,
    pub end_col: u32,
}

impl TextSpan {
    pub fn contains_pos(&self, line: u32, col: u32) -> bool {
        if line < self.start_line || line > self.end_line {
            return false;
        }
        if line == self.start_line && col < self.start_col {
            return false;
        }
        if line == self.end_line && col > self.end_col {
            return false;
        }
        true
    }

    pub fn contains_byte(&self, byte: u32) -> bool {
        byte >= self.start_byte && byte <= self.end_byte
    }

    pub fn len(&self) -> u32 {
        self.end_byte.saturating_sub(self.start_byte)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportDecl {
    /// Full imported path without trailing `.*` (e.g. `com.example.Foo` or `com.example`)
    pub path: String,
    pub alias: Option<String>,
    pub is_wildcard: bool,
    pub is_static: bool,
    pub span: TextSpan,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DeclKind {
    Class,
    Interface,
    Object,
    CompanionObject,
    EnumClass,
    EnumEntry,
    AnnotationClass,
    TypeAlias,
    Function,
    Property,
    Field,
    Constructor,
}

impl DeclKind {
    pub fn is_type(self) -> bool {
        matches!(
            self,
            Self::Class
                | Self::Interface
                | Self::Object
                | Self::CompanionObject
                | Self::EnumClass
                | Self::AnnotationClass
                | Self::TypeAlias
        )
    }

    pub fn is_callable(self) -> bool {
        matches!(self, Self::Function | Self::Constructor)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum Visibility {
    #[default]
    Public,
    Internal,
    Protected,
    Private,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParamSummary {
    pub name: String,
    pub type_ref: Option<String>,
    pub has_default: bool,
    pub is_vararg: bool,
    pub span: TextSpan,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DeclModifiers {
    pub is_sealed: bool,
    pub is_data: bool,
    pub is_abstract: bool,
    pub is_override: bool,
    pub is_suspend: bool,
    pub is_composable: bool,
    pub is_static: bool,
    pub is_extension: bool,
    pub is_mutable: bool,
    pub is_inner: bool,
    pub is_deprecated: bool,
    #[serde(default)]
    pub is_expect: bool,
    #[serde(default)]
    pub is_actual: bool,
    /// `operator fun plus(...)`: convention call sites (`a + b`) are not tracked by rename.
    #[serde(default)]
    pub is_operator: bool,
    /// `const val`: a public static JVM field, so Java sees the field name, not an accessor.
    #[serde(default)]
    pub is_const: bool,
    /// `@JvmField`: exposes the backing field to Java under the property name.
    #[serde(default)]
    pub is_jvm_field: bool,
    /// `@JvmOverloads`: the JVM sees one overload per trailing default parameter.
    #[serde(default)]
    pub is_jvm_overloads: bool,
    /// `fun interface`: a SAM interface that also accepts a lambda.
    #[serde(default)]
    pub is_fun_interface: bool,
    /// Explicit `get() = ...` / `get { ... }` accessor (never a default synthetic getter).
    #[serde(default)]
    pub has_custom_getter: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeclSummary {
    pub name: String,
    pub fqn: String,
    pub kind: DeclKind,
    pub visibility: Visibility,
    pub modifiers: DeclModifiers,
    pub parent_idx: Option<u32>,
    pub receiver_type: Option<String>,
    pub type_params: Vec<String>,
    #[serde(default)]
    pub type_param_spans: Vec<(String, TextSpan)>,
    pub params: Vec<ParamSummary>,
    pub return_type: Option<String>,
    /// Explicit `context(...)` receiver types (`context(A, B) fun foo()`), in source order.
    #[serde(default)]
    pub context_receivers: Vec<String>,
    /// Initializer expression hint for unannotated top-level/member properties (e.g. `val x = repo.flow.stateIn(...)`)
    pub init_hint: Option<InitExprHint>,
    pub supertypes: Vec<String>,
    pub doc: Option<String>,
    pub name_span: TextSpan,
    pub full_span: TextSpan,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OccKind {
    DeclName,
    TypeRef,
    SupertypeRef,
    AnnotationRef,
    ImportRef,
    Call,
    MemberCall,
    MemberAccess,
    CallableRef,
    SimpleRef,
    NamedArg,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IdentOccurrence {
    pub name: Symbol,
    pub span: TextSpan,
    pub kind: OccKind,
    /// For `a.b.c`, the occurrence at `c` has qualifier_chain = `["a", "b"]`.
    pub qualifier_chain: QualifierChain,
    /// Index into `ParsedFileSummary.decls` for the innermost enclosing declaration.
    pub enclosing_decl: Option<u32>,
    /// For calls: argument count (for overload disambiguation).
    pub arg_count: Option<u16>,
    /// For `NamedArg` (e.g. `Foo(title = "x")`): callee name if statically visible.
    pub callee_hint: Option<Symbol>,
    /// True for a non-terminal package/qualifier segment of a dotted type name
    /// (`com`/`probe` in `com.probe.Dog`). The kind stays `TypeRef` so resolution and
    /// sampling are unchanged; the benchmark does not score it (#234).
    #[serde(default)]
    pub qualifier_segment: bool,
}

/// Lightweight static type of a call argument expression, used only to rank same-arity
/// overloads. `Unknown` never affects ordering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ArgTypeHint {
    /// Simple type name (`Int`, `Long`, `String`, `Foo`), possibly fully qualified.
    Type(String),
    /// The `null` literal: only compatible with nullable parameters.
    Null,
    /// Receiver chain of a navigation or call argument expression (`h.name`, `nameOf()`),
    /// resolved against the workspace index by `knav-resolve`. `at_byte` is the expression end.
    Chain { segments: Vec<String>, at_byte: u32 },
    /// Unrecognized expression (arbitrary call, receiver chain, ...).
    Unknown,
    /// Lambda literal (`{ ... }` / `x -> ...`): applicable only to function-typed parameters.
    /// `arity` is the explicit parameter count when the syntax declares one. `trailing` is
    /// true only for the call's syntactically trailing lambda (a direct child of the call
    /// suffix), so overload scoring never has to re-read the caller's source text (#381).
    Lambda {
        arity: Option<usize>,
        trailing: bool,
        /// Type hint of the lambda's last expression (its implicit return value).
        #[serde(default)]
        return_hint: Option<Box<ArgTypeHint>>,
    },
    /// Named argument `name = expr`: the hint belongs to the parameter called `name`,
    /// never to the next positional slot.
    Named(String, Box<ArgTypeHint>),
}

impl ArgTypeHint {
    /// Parameter name for a named argument, if this hint came from one.
    pub fn name(&self) -> Option<&str> {
        match self {
            ArgTypeHint::Named(name, _) => Some(name.as_str()),
            _ => None,
        }
    }

    /// The underlying value hint, stripping a named-argument wrapper.
    pub fn value(&self) -> &ArgTypeHint {
        match self {
            ArgTypeHint::Named(_, inner) => inner.value(),
            other => other,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum InitExprHint {
    /// Direct type annotation or literal type
    KnownType(String),
    /// Chain of identifiers/calls: e.g. `["repo", "getUser"]` or `["User"]`
    Chain {
        segments: Vec<String>,
        last_is_call: bool,
        /// Explicit type arguments on the root call (`viewModel<Vm>()`, `listOf<Item>()`),
        /// bound to the callee's leading type parameters during resolution (#237).
        #[serde(default)]
        type_args: Vec<String>,
    },
    /// Receiver of a lambda passed to a call, e.g. `items.map { it -> ... }`
    LambdaParam {
        callee_chain: Vec<String>,
        /// Index of the lambda's own parameter (`{ x, y -> }`), used to pick the function type's
        /// parameter at the same position.
        param_index: usize,
        /// Positional index of the lambda among the call's parenthesized arguments.
        #[serde(default)]
        arg_index: Option<usize>,
        /// Named-argument label the lambda is bound to (`first = { ... }`).
        #[serde(default)]
        arg_name: Option<Symbol>,
    },
    /// A lambda literal whose receiver comes from the declared function type of the property
    /// or parameter it initializes (`val content: Scope.() -> Unit = { ... }`). Registered as a
    /// non-referenceable implicit binding so `enclosing_implicit_receiver_types` can find the
    /// lambda scope without inventing an `it` parameter.
    LambdaReceiver { type_text: String },
    /// Delegated property `val x by expr` (unwraps State/Lazy/ReadOnlyProperty value type)
    Delegated {
        inner: Box<InitExprHint>,
    },
    /// Delegated property whose value type is already the inner hint's type
    /// (`val s by mutableStateOf(List<Int>())` -> `List<Int>`, never its element type).
    DelegatedValue {
        inner: Box<InitExprHint>,
    },
    /// For-loop element over an iterable expression chain
    ForLoopElement {
        iterable_chain: Vec<String>,
        destructured_index: Option<usize>,
    },
    /// Destructured component `val (a, b) = expr` (0-based component index)
    DestructuredComponent {
        inner: Box<InitExprHint>,
        index: usize,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalBinding {
    pub name: String,
    pub decl_span: TextSpan,
    pub scope_span: TextSpan,
    /// Byte offset after which this binding is visible (prevents `val x = x + 1` self-shadowing)
    pub visible_from_byte: u32,
    pub declared_type: Option<String>,
    pub init_hint: Option<InitExprHint>,
    pub is_param: bool,
    /// True for compiler-synthesized implicit bindings like lambda `it` (cannot be renamed).
    pub is_implicit: bool,
    /// True for mutable `var` bindings (used for Kotlin/IntelliJ-style semantic underline).
    pub is_mutable: bool,
    /// Optional whitelist of sub-spans inside `scope_span` where this binding is visible
    /// (used for Kotlin primary-constructor non-`val`/`var` params: only delegation specifiers,
    /// `init` blocks, property initializers/delegates, and the primary constructor itself).
    #[serde(default)]
    pub allowed_spans: Vec<TextSpan>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SmartCast {
    pub var_name: String,
    pub cast_type: String,
    pub scope_span: TextSpan,
}

/// A Kotlin label (`foo@`) recorded while parsing.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LabelSummary {
    pub name: String,
    /// Span of the label token itself.
    pub span: TextSpan,
    /// Span of the construct the label names: the labeled lambda / loop / expression for a
    /// declaration label, or just `span` for a `return@foo` / `break@foo` / `continue@foo` use.
    /// Shadowing checks must test containment in this span, not mere byte order (#226).
    pub scope_span: TextSpan,
    /// False for jump labels (`return@foo`), which are uses of an existing label, not bindings.
    pub is_declaration: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedFileSummary {
    pub language: SourceLanguage,
    pub package: String,
    pub imports: Vec<ImportDecl>,
    pub decls: Vec<DeclSummary>,
    pub occurrences: Vec<IdentOccurrence>,
    pub locals: Vec<LocalBinding>,
    pub smart_casts: Vec<SmartCast>,
    /// False for pure-ASCII files, enabling O(1) zero-disk-read LSP UTF-16 <-> UTF-8 mapping.
    pub has_non_ascii: bool,
    /// `@JvmName(...)` annotations with their span, pinned JVM name and owning declaration,
    /// recorded while parsing so rename safety never has to rescan the file (or read stale
    /// disk text).
    #[serde(default)]
    pub jvm_name_annotations: Vec<(TextSpan, String, Option<u32>)>,
    /// Lambda / loop / `return@` labels (`foo@`) with their name and span, recorded while
    /// parsing so rename safety can detect a label that would be captured or retargeted.
    #[serde(default)]
    pub labels: Vec<LabelSummary>,
    /// Argument-expression type hints for calls, keyed by the callee occurrence span and
    /// sorted by `(start_byte, end_byte)` for O(log n) lookup during overload selection.
    #[serde(default)]
    pub call_arg_type_hints: Vec<(TextSpan, Vec<ArgTypeHint>)>,
    /// Spans of `TypeRef` occurrences inside `where`-clause type constraints. Supertype
    /// argument recovery must not mistake these for arguments of the supertype.
    #[serde(default)]
    pub where_bound_spans: Vec<TextSpan>,
}

impl ParsedFileSummary {
    /// Argument type hints recorded for a call occurrence (empty when none were inferred).
    pub fn call_arg_hints(&self, span: TextSpan) -> &[ArgTypeHint] {
        let key = (span.start_byte, span.end_byte);
        self.call_arg_type_hints
            .binary_search_by_key(&key, |(s, _)| (s.start_byte, s.end_byte))
            .ok()
            .map(|i| self.call_arg_type_hints[i].1.as_slice())
            .unwrap_or(&[])
    }

    /// Find the innermost occurrence covering `(line, col)` (0-based).
    pub fn occurrence_at(&self, line: u32, col: u32) -> Option<(usize, &IdentOccurrence)> {
        let mut best: Option<(usize, &IdentOccurrence)> = None;
        for (i, occ) in self.occurrences.iter().enumerate() {
            if occ.span.contains_pos(line, col) {
                if best.map_or(true, |(_, b)| occ.span.len() < b.span.len()) {
                    best = Some((i, occ));
                }
            }
        }
        best
    }

    pub fn decl_at_name(&self, line: u32, col: u32) -> Option<(u32, &DeclSummary)> {
        for (i, d) in self.decls.iter().enumerate() {
            if d.name_span.contains_pos(line, col) {
                return Some((i as u32, d));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A handle whose slot/generation has no live or retired allocation must read as `""`
    /// instead of panicking or dereferencing a null pointer.
    #[test]
    fn unbacked_handles_are_safe() {
        let raw = (SLOT_RETIRED_GENERATION << SLOT_INDEX_BITS) | 7;
        let sym = Symbol(NonZeroU32::new(raw).unwrap());
        assert_eq!(sym.as_str(), "");
        assert_eq!(Symbol::overflow().as_str(), "");

        let chain = QualifierChain(NonZeroU32::new(raw));
        assert_eq!(chain.as_slice(), &[] as &[String]);
    }
}
