//! The child's wire without V8 or sockets: bytes in, bytes out.

pub mod frame;

#[cfg(test)]
#[path = "../../lost_panics.rs"]
mod lost_panics;
