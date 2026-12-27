#[test]
fn sometimes() {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    assert!(now.subsec_micros() % 3 != 0, "planted");
}

#[test]
fn neighbour() {
    assert_eq!(1 + 1, 2);
}
