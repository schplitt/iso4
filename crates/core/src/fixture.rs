//! Fixture for the mutation report.

fn why() -> &'static str {
    "nobody needs it any more"
}

pub fn tell() {
    crate::log!("fixture closed: {}", why());
}

/// Tested only by `iso4-server`.
pub fn below(a: u32, b: u32) -> bool {
    a < b
}
