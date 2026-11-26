/// The binary's version, built in the same cargo run as these tests.
pub const VERSION: &str = match option_env!("ISO4_VERSION") {
    Some(v) => v,
    None => "0.0.0-dev",
};
