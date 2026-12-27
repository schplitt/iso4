//! The process's one activity table, if its embedder gave one.

use std::sync::OnceLock;

use crate::types::activity::Activity;

static ACTIVITY: OnceLock<Activity> = OnceLock::new();

pub(crate) fn set(activity: Activity) {
    let _ = ACTIVITY.set(activity);
}

pub(crate) fn get() -> Option<Activity> {
    ACTIVITY.get().copied()
}
