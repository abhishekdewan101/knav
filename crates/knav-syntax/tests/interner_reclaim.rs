//! Regression tests for #212/#490 interner reclamation.
//!
//! `Symbol`/`QualifierChain` are `Copy` handles, so a caller can keep one alive without
//! taking part in the per-file reference count. Recycling a slot must therefore never let
//! such a handle observe freed memory or a later occupant's string. Retired allocations are
//! only freed by an explicit `reclaim_retired_if_quiescent()` call, and the tests that hold
//! stale handles or free retired slots must not overlap inside this binary.

use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use knav_syntax::{
    parse_file, reclaim_retired_if_quiescent, release_summary_symbols, retain_summary_symbols,
    retired_chain_count, retired_symbol_count, QualifierChain, Symbol,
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
    assert_eq!(retired_symbol_count(), 0);
    assert_eq!(retired_chain_count(), 0);

    // No use-after-free of live slots: every retained handle still resolves.
    for (occ, (name, chain)) in live.occurrences.iter().zip(&live_handles) {
        assert_eq!(occ.name.as_str(), name.as_str());
        assert_eq!(occ.qualifier_chain.as_slice(), chain.as_slice());
    }

    release_summary_symbols(&live);
}
