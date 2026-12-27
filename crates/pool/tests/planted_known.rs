// Moved up.
#[test]
fn neighbour() {
    assert_eq!(2 + 1, 3);
}

#[test]
fn fails_on_the_base_too() {
    let none: Option<u8> = None;
    assert_eq!(1 + 1, 2);
    none.unwrap();
}
