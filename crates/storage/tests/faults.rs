//! Lets each change of one store's life on disk fail once, then opens the store again
//! without further errors.

#![expect(clippy::unwrap_used, clippy::print_stdout, reason = "test helpers")]

mod common;

use std::cell::Cell;
use std::path::Path;
use std::rc::Rc;

use common::{check, in_four_parts, life, Known, TempDir};
use iso4_storage::faults::{set_hook, Answer, Op};
use iso4_storage::Storage;

/// What a change does, without the names that are different in each run.
fn describe(op: &Op<'_>) -> String {
    let name = |path: &Path| {
        let name = path.file_name().unwrap().to_str().unwrap();
        // The ids of workers and stores.
        let known = ["data", "owner", "log", "log.new", "pages"].contains(&name);
        if known { name } else { "?" }.to_string()
    };
    match *op {
        Op::CreateDir(path) => format!("create folder {}", name(path)),
        Op::Create(path) => format!("create {}", name(path)),
        Op::Remove(path) => format!("remove {}", name(path)),
        Op::Write { path, at, data } => format!("write {} {at} {}", name(path), data.len()),
        Op::SetLen { path, len } => format!("length {} {len}", name(path)),
        Op::Flush(path) => format!("flush {}", name(path)),
        Op::Rename { from, to } => format!("rename {} {}", name(from), name(to)),
        Op::FlushDir(path) => format!("flush folder {}", name(path)),
    }
}

/// Runs a store's life in which change `at` gets `answer`. Returns every change.
fn run(at: usize, answer: Answer) -> Vec<String> {
    let dir = TempDir::new("faults");
    let ops = Rc::new(Cell::new(Vec::new()));
    let seen = Rc::clone(&ops);
    set_hook(Some(Box::new(move |op| {
        let mut ops = seen.take();
        ops.push(describe(op));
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
    let result =
        Storage::open(&dir.0).and_then(|s| life(storage.insert(s), &mut known, &mut |_| ()));
    set_hook(None);
    let ops = ops.take();
    assert_eq!(
        result.is_err(),
        at < ops.len(),
        "change {at}, {answer:?}: {result:?}"
    );
    if let Err(e) = &result {
        assert!(
            e.to_string().contains("injected fault"),
            "change {at}, {answer:?}: {e}"
        );
    }
    // Half of the time the store is opened again by the same `Storage`.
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
    assert!(!ops.is_empty());
    in_four_parts(|part| {
        for at in (part..ops.len()).step_by(4) {
            // The same changes up to there, so none is left out.
            assert_eq!(run(at, Answer::Fail)[..=at], ops[..=at]);
            if ops[at].starts_with("write") {
                assert_eq!(run(at, Answer::Half)[..=at], ops[..=at]);
            }
        }
    });
}
