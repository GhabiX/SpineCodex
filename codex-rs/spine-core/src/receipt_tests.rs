use super::*;
use crate::AdmissionOrdinal;
use crate::ExecutedSpineFact;
use crate::ExecutionId;
use crate::ExecutionOrigin;
use crate::RawBoundary;
use crate::RawSpan;
use crate::RolloutEvent;
use crate::SpawnOutcome;
use crate::SpawnResult;
use crate::SpawnTask;
use crate::ThreadNamespace;
use crate::reducer::SpineReducer;
use pretty_assertions::assert_eq;

struct Tree {
    reducer: SpineReducer,
    boundary: u64,
}

impl Tree {
    fn new() -> Self {
        Self {
            reducer: SpineReducer::new(),
            boundary: 0,
        }
    }

    /// Words the receipt first, then commits, and checks that they agree.
    fn apply(&mut self, operation: SpineOperationFact) -> Option<String> {
        let receipt = control_receipt(&self.reducer.projection(), &operation);
        self.boundary += 1;
        let boundary = RawBoundary(self.boundary);
        let fact = ExecutedSpineFact {
            execution_id: ExecutionId::parse(
                ThreadNamespace::parse("thread").unwrap(),
                format!("execution-{}", self.boundary),
            )
            .unwrap(),
            ordinal: AdmissionOrdinal::new(0),
            origin: ExecutionOrigin::Direct {
                execution_ref: "call".to_string(),
            },
            operation,
        };
        let committed = self
            .reducer
            .apply_sampling(
                RawSpan {
                    start: boundary,
                    end: boundary,
                },
                &[&fact],
                None,
            )
            .unwrap();
        if let Some(receipt) = &receipt {
            let current = receipt
                .lines()
                .find_map(|line| line.strip_prefix(CURRENT))
                .unwrap();
            assert_eq!(
                current.split(' ').next().unwrap(),
                committed.cursor.to_string()
            );
        }
        receipt
    }

    fn open(&mut self, goal: &str) -> String {
        self.apply(SpineOperationFact::Open {
            summary: goal.to_string(),
        })
        .unwrap()
    }

    fn close(&mut self) -> String {
        self.apply(SpineOperationFact::Close {
            memory: "memory text".to_string(),
        })
        .unwrap()
    }

    fn next(&mut self, goal: &str) -> String {
        self.apply(SpineOperationFact::Next {
            closed_memory: "memory text".to_string(),
            next_summary: goal.to_string(),
        })
        .unwrap()
    }

    fn compact(&mut self) {
        self.boundary += 1;
        self.reducer.apply(RolloutEvent::Compact {
            boundary: RawBoundary(self.boundary),
            replacement_history: Vec::new(),
        });
    }
}

#[test]
fn receipts_follow_the_tree_through_open_next_and_close() {
    let mut tree = Tree::new();
    assert_eq!(
        tree.open("Annotate cells"),
        "Spine open accepted.\nNow in: 1.1 Annotate cells"
    );
    assert_eq!(
        tree.open("Merge labels"),
        "Spine open accepted.\nNow in: 1.1.1 Merge labels"
    );
    assert_eq!(
        tree.next("Check CSV"),
        "Spine next accepted.\nClosed: 1.1.1 Merge labels\nNow in: 1.1.2 Check CSV"
    );
    assert_eq!(
        tree.close(),
        "Spine close accepted.\nClosed: 1.1.2 Check CSV\nNow in: 1.1 Annotate cells\nClosed earlier in 1.1: 1.1.1 Merge labels"
    );
    assert_eq!(
        tree.open("Write report"),
        "Spine open accepted.\nNow in: 1.1.3 Write report\nClosed earlier in 1.1: 1.1.1 Merge labels; 1.1.2 Check CSV"
    );
    tree.close();
    assert_eq!(
        tree.close(),
        "Spine close accepted.\nClosed: 1.1 Annotate cells\nNow in: 1 (root)"
    );
    assert_eq!(
        tree.open("Deliver"),
        "Spine open accepted.\nNow in: 1.2 Deliver\nClosed earlier in 1: 1.1 Annotate cells"
    );
}

#[test]
fn close_and_next_at_root_have_no_receipt() {
    let root = SpineReducer::new().projection();
    for operation in [
        SpineOperationFact::Close {
            memory: "memory".to_string(),
        },
        SpineOperationFact::Next {
            closed_memory: "memory".to_string(),
            next_summary: "next".to_string(),
        },
    ] {
        assert_eq!(control_receipt(&root, &operation), None);
    }
}

#[test]
fn a_new_epoch_starts_numbering_and_siblings_afresh() {
    let mut tree = Tree::new();
    tree.open("before compaction");
    tree.close();
    tree.open("interrupted by compaction");
    tree.compact();
    assert_eq!(
        tree.open("after compaction"),
        "Spine open accepted.\nNow in: 2.1 after compaction"
    );
}

#[test]
fn spawned_children_count_as_closed_siblings() {
    let mut tree = Tree::new();
    tree.open("parent");
    let receipt = tree.apply(SpineOperationFact::Spawn {
        tasks: ["left", "right"]
            .map(|summary| SpawnTask {
                summary: summary.to_string(),
                prompt: "prompt".to_string(),
            })
            .to_vec(),
        terminal_results: [0, 1]
            .map(|ordinal| SpawnResult {
                ordinal,
                outcome: SpawnOutcome::Completed,
                memory_body: "done".to_string(),
                diagnostic: None,
                execution_ref: None,
            })
            .to_vec(),
    });
    assert_eq!(receipt, None);
    assert_eq!(
        tree.open("combine"),
        "Spine open accepted.\nNow in: 1.1.3 combine\nClosed earlier in 1.1: 1.1.1 left; 1.1.2 right"
    );
}

#[test]
fn goals_stay_on_one_line_and_keep_their_punctuation() {
    let mut tree = Tree::new();
    let receipt = tree.open("check \"a < b\"\n\n  && <done>");
    assert_eq!(
        receipt,
        "Spine open accepted.\nNow in: 1.1 check \"a < b\" && <done>"
    );
    assert!(is_position_receipt(SpineTool::Open, &receipt));
}

#[test]
fn many_siblings_and_long_goals_stay_bounded() {
    let long = "界".repeat(1_300);
    let mut tree = Tree::new();
    tree.open(&long);
    tree.open(&long);
    for _ in 0..40 {
        tree.next(&long);
    }
    let receipt = tree.close();
    assert!(receipt.contains("\nClosed earlier in 1.1 (last 8 of 40): 1.1.33 "));
    assert!(receipt.contains("; 1.1.40 "));
    assert!(!receipt.contains("1.1.32 "));
    let current = receipt
        .lines()
        .find_map(|line| line.strip_prefix("Now in: 1.1 "))
        .unwrap();
    assert_eq!(current.chars().count(), MAX_SHOWN_GOAL_CHARS);
    assert!(current.ends_with('…'));
    assert!(receipt.len() < 4_000, "{} bytes", receipt.len());
    assert!(is_position_receipt(SpineTool::Close, &receipt));
}

#[test]
fn success_receipts_are_recognized_in_both_forms() {
    let mut tree = Tree::new();
    let receipts = [
        (SpineTool::Open, tree.open("one")),
        (SpineTool::Next, tree.next("two")),
        (SpineTool::Close, tree.close()),
    ];
    for (tool, receipt) in &receipts {
        let carrier = success_carrier(*tool).unwrap();
        assert!(is_success_receipt(*tool, receipt));
        assert!(is_position_receipt(*tool, receipt));
        assert!(is_success_receipt(*tool, carrier));
        assert!(!is_position_receipt(*tool, carrier));
        for near_miss in [
            format!(" {carrier}"),
            format!("{carrier}\n"),
            format!("{carrier} {receipt}"),
            format!("{receipt}\n"),
            format!("{receipt}\nextra"),
        ] {
            assert!(!is_success_receipt(*tool, &near_miss), "{near_miss:?}");
        }
    }
    assert!(!is_success_receipt(SpineTool::Close, &receipts[0].1));
    assert!(!is_success_receipt(
        SpineTool::Spawn,
        "Spine spawn accepted."
    ));
}
