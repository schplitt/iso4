//! The pool supervisor without V8: its children and their records on disk.

pub mod trial;
mod decider;
mod layout;

pub use decider::{ChildStats, Decider, Decision, PodReading};
pub use layout::{ChildId, Incarnation, Layout};
