//! Regression tests for #212 interner reclamation.
//!
//! `Symbol`/`QualifierChain` are `Copy` handles, so a caller can keep one alive without
//! taking part in the per-file reference count. Recycling a slot must therefore never let
//! such a handle observe freed memory or a later occupant's string.

use std::path::Path;

use knav_syntax::{
    parse_file, release_summary_symbols, retain_summary_symbols, QualifierChain, Symbol,
};

/// This file deliberately contains a single test: the interner is process-global, and a
/// single-test binary gives the free-list reuse below a deterministic, single-threaded order.
#[test]
fn stale_handles_survive_reclamation_and_slot_reuse() {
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
