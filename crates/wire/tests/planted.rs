//! Fails only the 20th time it runs.
#[test]
fn fails_the_20th_time() {
    let path = std::env::temp_dir().join("planted-rust");
    let runs = std::fs::read_to_string(&path).map_or(1, |s| s.len() + 1);
    std::fs::write(&path, "x".repeat(runs)).unwrap();
    assert_ne!(runs, 20);
}
