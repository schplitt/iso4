//! Kills a process while it saves. That shows what a killed process leaves
//! behind; a power loss is tested in `iso4-storage`.

#![expect(clippy::unwrap_used, clippy::print_stdout, reason = "test helpers")]

#[path = "../../sqlite/tests/common/mod.rs"]
mod common;

mod side;
const FULL_SIZE: bool = false;
include!("../../sqlite/tests/cases/kill.rs");

// The killed process cannot clean up the sockets of its storage program.
struct ChildSockets {
    dir: std::path::PathBuf,
    locks: [fs::File; 2],
}

impl ChildSockets {
    fn new(command: &mut Command, root: &Path) -> Self {
        let locks = [
            fs::File::open(root).unwrap(),
            fs::File::open(root.join("data")).unwrap(),
        ];
        let dir = side::socket_dir();
        command.env(side::KILL_SOCKETS, &dir);
        Self { dir, locks }
    }

    fn kill(child: &mut Child) -> std::io::Result<()> {
        // SAFETY: the unreaped child leads its own process group.
        if unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) } == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
}

impl Drop for ChildSockets {
    fn drop(&mut self) {
        // The storage program is a grandchild. Wait for both locks in storage order.
        let until = Instant::now() + SILENT;
        for lock in &self.locks {
            loop {
                match lock.try_lock() {
                    Ok(()) => break,
                    Err(fs::TryLockError::WouldBlock) if Instant::now() < until => {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Err(_) if std::thread::panicking() => return,
                    Err(e) => panic!("waiting for the storage lock: {e}"),
                }
            }
        }
        let removed = fs::remove_dir_all(&self.dir);
        if !std::thread::panicking() {
            removed.unwrap();
        }
    }
}
