//! The pool supervisor without V8: its children and their records on disk.

mod decider;
mod layout;
mod slot;

pub use decider::{ChildStats, Decider, Decision, PodReading};
pub use layout::{ChildId, Incarnation, Layout};
pub use slot::{ChildEvent, ChildGone, ChildSlot, CrashFile, Culprit, GoneCause};
