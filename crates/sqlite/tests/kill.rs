//! Kills a process while it saves. That shows what a killed process leaves
//! behind; a power loss is tested in `iso4-storage`.

#![expect(clippy::unwrap_used, clippy::print_stdout, reason = "test helpers")]

mod common;

mod side;
include!("cases/kill.rs");

struct ChildSockets;

impl ChildSockets {
    fn new(_command: &mut Command, _root: &Path) -> Self {
        Self
    }

    fn kill(child: &mut Child) -> std::io::Result<()> {
        child.kill()
    }
}
