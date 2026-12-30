use crate::ContextEpoch;
use crate::MAX_VISIBLE_CONTEXT_ITEMS;
use crate::RawBoundary;
use crate::SourceLedger;
use crate::SpineChar;
use crate::ThreadNamespace;

fn ledger() -> SourceLedger {
    SourceLedger::new(
        ThreadNamespace::parse("thread").expect("valid namespace"),
        ContextEpoch::ZERO,
    )
    .expect("source ledger")
}

#[test]
fn source_ledger_accepts_more_cells_than_one_turn_visible_item_cap() {
    let mut source = ledger();
    let count = MAX_VISIBLE_CONTEXT_ITEMS.saturating_add(1);
    let characters = (1..=count as u64).map(|ordinal| SpineChar::Opaque {
        boundary: RawBoundary(ordinal),
    });
    let inserted = source
        .append(characters)
        .expect("append-only source history is not capped at visible context items");
    assert_eq!(inserted.len(), count);
    assert_eq!(source.snapshot().cells().len(), count);
}

#[test]
fn raw_only_positions_never_reach_the_visible_item_limit() {
    let mut runtime = crate::SamplingRuntime::new(
        ThreadNamespace::parse("raw-history").unwrap(),
        ContextEpoch::ZERO,
        crate::SpineConfig::v1()
            .with_feature(crate::Feature::Jit)
            .unwrap(),
    )
    .unwrap();
    let count = MAX_VISIBLE_CONTEXT_ITEMS as u64 + 1;
    runtime
        .observe_source((0..count).map(|n| crate::SourceInput::RawOnly(RawBoundary(n))))
        .unwrap();
    runtime
        .observe_source([SpineChar::Opaque {
            boundary: RawBoundary(count),
        }])
        .unwrap();
    assert_eq!(runtime.preview_context_plan().unwrap().cells.len(), 1);
    let handle = runtime.begin_sampling().unwrap();
    runtime.sampling_started_record(&handle).unwrap();
    let crate::SamplingFinish::Prepared(commit) = runtime
        .finish_sampling(handle, crate::SamplingTerminal::Completed)
        .unwrap()
    else {
        panic!("expected a prepared sampling");
    };
    assert_eq!(commit.projection().visible_context.len(), 1);
    assert_eq!(commit.context_plan().cells.len(), 1);
}
