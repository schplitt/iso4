//! Lets every single change on disk fail once, then opens the store again.

#![expect(clippy::unwrap_used, clippy::print_stdout, reason = "test helpers")]

mod common;

use std::cell::Cell;
use std::rc::Rc;

use common::{check, in_four_parts, life, Known, TempDir};
use iso4_storage::faults::{set_hook, Answer, Op};
use iso4_storage::Storage;

/// Runs a store's life in which change `at` gets `answer`. Returns for every
/// change whether it is a write.
fn run(at: usize, answer: Answer) -> Vec<bool> {
    let dir = TempDir::new("faults");
    let ops = Rc::new(Cell::new(Vec::new()));
    let seen = Rc::clone(&ops);
    set_hook(Some(Box::new(move |op| {
        let mut ops = seen.take();
        ops.push(matches!(op, Op::Write { .. }));
        let now = ops.len() - 1 == at;
        seen.set(ops);
        if now {
            answer
        } else {
            // A real flush takes time and shows nothing here.
            Answer::Skip
        }
    })));
    let mut known = Known::default();
    let mut storage = None;
    let result = Storage::open(&dir.0)
        .map_err(|e| e.to_string())
        .and_then(|s| life(storage.insert(s), &mut known, &mut |_| ()));
    set_hook(None);
    let ops = ops.take();
    assert_eq!(
        result.is_err(),
        at < ops.len(),
        "change {at}, {answer:?}: {result:?}"
    );
    // Half of the time the store is opened again by the same process.
    if at.is_multiple_of(2) {
        storage = None;
    }
    let storage = storage.unwrap_or_else(|| Storage::open(&dir.0).unwrap());
    println!("change {at}, {answer:?}: {known:?}");
    check(&storage, &mut known, &mut |_| ());
    ops
}

#[test]
fn any_failing_change_loses_nothing_confirmed() {
    let ops = run(usize::MAX, Answer::Go);
    println!("{} changes", ops.len());
    in_four_parts(|part| {
        for at in (part..ops.len()).step_by(4) {
            run(at, Answer::Fail);
            if ops[at] {
                run(at, Answer::Half);
            }
        }
    });
}
