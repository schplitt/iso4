//! Throwaway fixture of a mutation time measurement. With the single argument
//! `--measurement-fixture` the program prints three numbers and waits for the end
//! of its input, so a test can look at the running process.

use std::io::{Read, Write};

fn step(value: u32, width: u32) -> u32 {
    if value < width {
        value + 1
    } else {
        width
    }
}

/// True when the program was started for the fixture and is done.
pub fn answered() -> bool {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() != Some("--measurement-fixture") || args.next().is_some() {
        return false;
    }
    let mut out = std::io::stdout();
    let _ = writeln!(out, "{} {} {}", step(2, 4), step(4, 4), step(9, 4));
    let _ = out.flush();
    let _ = std::io::stdin().read_to_end(&mut Vec::new());
    true
}
