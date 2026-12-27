//! Fixture for the mutation report.

fn why() -> &'static str {
    "nobody needs it any more"
}

#[expect(clippy::print_stderr, reason = "fixture")]
pub fn tell() {
    eprintln!("fixture closed: {}", why());
}
