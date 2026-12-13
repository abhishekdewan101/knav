//! Regression tests for #212/#490 interner reclamation.
//!
//! `Symbol`/`QualifierChain` are `Copy` handles, so a caller can keep one alive without
//! taking part in the per-file reference count. Recycling a slot must therefore never let
//! such a handle observe freed memory or a later occupant's string. A retired allocation is
//! pinned forever by the first stale read, so `reclaim_retired_if_quiescent()` can only free
//! entries no reader has ever resolved. The tests that hold stale handles or free retired
//! slots must not overlap inside this binary.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;

use knav_syntax::{
    parse_file, pinned_chain_count, pinned_symbol_count, reclaim_retired_if_quiescent,
    release_summary_symbols, retain_summary_symbols, retired_chain_count, retired_symbol_count,
    QualifierChain, Symbol,
};

/// The interner is process-global: serialize the tests in this binary so one test's
/// reclamation can never free a retired allocation another test still holds.
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

#[test]
fn stale_handles_survive_reclamation_and_slot_reuse() {
    let _serial = serial();
    let prefix = "zq_reclaim_guard";
    let old_symbol = format!("{prefix}OldSymbol");
    let old_segment = format!("{prefix}OldSegment");
    let hold_symbol = Symbol::intern(&old_symbol);
    let hold_chain = QualifierChain::from(vec![old_segment.clone()]);

    let src =
        format!("package p\nclass {old_symbol} {{\n    fun f() {{ {old_segment}.member() }}\n}}\n");
    let summary = parse_file(Path::new("A.kt"), &src).expect("Kotlin summary");

    // The file owns the same symbol and qualifier chain as the ad-hoc handles above.
    retain_summary_symbols(&summary);
    release_summary_symbols(&summary);

    // Enough fresh interns to drain the free list several times over, so the reclaimed
    // slots are guaranteed to have been reused by the end of the loop.
    for round in 0..4096 {
        let new_symbol = format!("{prefix}NewSymbol{round}");
        assert_eq!(Symbol::intern(&new_symbol).as_str(), new_symbol);

        let new_segment = format!("{prefix}NewSegment{round}");
        let new_chain = QualifierChain::from(vec![new_segment.clone()]);
        assert_eq!(new_chain.as_slice(), std::slice::from_ref(&new_segment));
    }

    assert_eq!(
        hold_symbol.as_str(),
        old_symbol,
        "stale symbol handle observed a recycled slot"
    );
    assert_eq!(
        hold_chain.as_slice(),
        std::slice::from_ref(&old_segment),
        "stale qualifier-chain handle observed a recycled slot"
    );
}

#[test]
fn quiescent_reclamation_frees_retired_slots_but_keeps_live_handles() {
    let _serial = serial();
    let prefix = "zq_reclaim_quiescent";

    // A retained summary owns live slots: reclamation must never free them.
    let live_src = format!(
        "package p\nclass {prefix}Live {{\n    fun f() {{ {prefix}Qual.segment() }}\n}}\n"
    );
    let live = parse_file(Path::new("Live.kt"), &live_src).expect("Kotlin summary");
    retain_summary_symbols(&live);
    let live_handles: Vec<(String, Vec<String>)> = live
        .occurrences
        .iter()
        .map(|o| (o.name.to_string(), o.qualifier_chain.as_slice().to_vec()))
        .collect();
    assert!(live_handles.iter().any(|(_, chain)| !chain.is_empty()));

    // 2,000 identifier-mutating parse/retain/release cycles retire slots every round.
    for round in 0..2000 {
        let src = format!(
            "package p\nclass {prefix}Old{round} {{\n    fun f() {{ {prefix}Qual{round}.member() }}\n}}\n"
        );
        let summary = parse_file(Path::new("Churn.kt"), &src).expect("Kotlin summary");
        retain_summary_symbols(&summary);
        release_summary_symbols(&summary);
    }

    assert!(
        retired_symbol_count() > 0,
        "churn retired no symbol allocations"
    );
    assert!(
        retired_chain_count() > 0,
        "churn retired no qualifier-chain allocations"
    );

    let freed = reclaim_retired_if_quiescent();
    assert!(freed > 0, "quiescent reclamation freed nothing");
    // Entries resolved by an earlier test's stale handles are pinned and stay forever;
    // everything else must be gone.
    assert_eq!(retired_symbol_count(), pinned_symbol_count());
    assert_eq!(retired_chain_count(), pinned_chain_count());

    // No use-after-free of live slots: every retained handle still resolves.
    for (occ, (name, chain)) in live.occurrences.iter().zip(&live_handles) {
        assert_eq!(occ.name.as_str(), name.as_str());
        assert_eq!(occ.qualifier_chain.as_slice(), chain.as_slice());
    }

    release_summary_symbols(&live);
}

/// Intern a symbol/chain, then parse a summary that owns the same names and release it, so
/// the slot is recycled and the returned ad-hoc handles become stale (retired) handles.
fn retire_handles(prefix: &str) -> (Symbol, QualifierChain, String, String) {
    let old_symbol = format!("{prefix}OldSymbol");
    let old_segment = format!("{prefix}OldSegment");
    let hold_symbol = Symbol::intern(&old_symbol);
    let hold_chain = QualifierChain::from(vec![old_segment.clone()]);

    let src = format!(
        "package p\nclass {old_symbol} {{\n    fun f() {{ {old_segment}.member() }}\n}}\n"
    );
    let summary = parse_file(Path::new("Retire.kt"), &src).expect("Kotlin summary");
    retain_summary_symbols(&summary);
    release_summary_symbols(&summary);

    (hold_symbol, hold_chain, old_symbol, old_segment)
}

#[test]
fn stale_reads_pin_retired_allocations_against_reclamation() {
    let _serial = serial();
    let (hold_symbol, hold_chain, old_symbol, old_segment) =
        retire_handles("zq_reclaim_pinned");

    let symbol_pins = pinned_symbol_count();
    assert_eq!(hold_symbol.as_str(), old_symbol);
    assert_eq!(
        pinned_symbol_count(),
        symbol_pins + 1,
        "resolving a retired symbol must pin it"
    );

    let chain_pins = pinned_chain_count();
    assert_eq!(hold_chain.as_slice(), std::slice::from_ref(&old_segment));
    assert_eq!(
        pinned_chain_count(),
        chain_pins + 1,
        "resolving a retired chain must pin it"
    );

    reclaim_retired_if_quiescent();

    // Pinned allocations survive reclamation: the references handed out above are still
    // valid and still denote the handle's own generation.
    assert_eq!(hold_symbol.as_str(), old_symbol);
    assert_eq!(hold_chain.as_slice(), std::slice::from_ref(&old_segment));
}

#[test]
fn concurrent_reclamation_never_frees_a_resolved_retired_handle() {
    let _serial = serial();
    let (hold_symbol, _, old_symbol, _) = retire_handles("zq_reclaim_threaded");
    // Resolve once so the entry is protected before the race starts.
    assert_eq!(hold_symbol.as_str(), old_symbol);

    let stop = Arc::new(AtomicBool::new(false));
    let reader_stop = Arc::clone(&stop);
    let expected = old_symbol.clone();
    let reader = thread::spawn(move || {
        let mut reads = 0usize;
        while !reader_stop.load(Ordering::Acquire) {
            assert_eq!(hold_symbol.as_str(), expected);
            reads += 1;
        }
        reads
    });

    for _ in 0..512 {
        reclaim_retired_if_quiescent();
        thread::yield_now();
    }
    stop.store(true, Ordering::Release);
    let reads = reader.join().expect("reader thread");
    assert!(reads > 0, "reader never observed the retired handle");
    assert_eq!(hold_symbol.as_str(), old_symbol);
}
