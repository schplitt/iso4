#![allow(
    unused_imports,
    dead_code,
    reason = "not every test file uses all of it"
)]

pub use iso4_storage::faults::set_hook;
pub use iso4_storage::Storage;

use std::path::Path;
use std::process::Child;

use iso4_storage::{Error, SaveHead, StoreId, WorkerId};

/// This process will never set a hook.
pub fn no_hook() {}

/// Storage in this process has them unless a test asks for the small ones.
pub fn use_real_sizes() {}

/// Kills a test process that has storage open.
pub fn kill(child: &mut Child, _root: &Path) {
    child.kill().unwrap();
    child.wait().unwrap();
}

/// A save of 20 pages whose sender goes away after 15.
pub fn unfinished_save(
    storage: &Storage,
    worker: WorkerId,
    store: StoreId,
    owner: u64,
) -> Result<(), Error> {
    let mut session = storage.open_store(worker, store, owner)?;
    let head = SaveHead {
        store,
        owner,
        last: session.last(),
        size: 20,
        count: 20,
    };
    let mut content: Vec<u8> = (1..=20u32).flat_map(u32::to_le_bytes).collect();
    content.resize(content.len() + 15 * iso4_storage::PAGE_SIZE, 0x5a);
    let mut content = &content[..];
    let mut incoming = session.begin_save(head)?;
    while !content.is_empty() {
        let space = incoming.space();
        let len = space.len().min(content.len());
        space[..len].copy_from_slice(&content[..len]);
        content = &content[len..];
        if incoming.filled(len)? {
            incoming.wait_turn()?;
            incoming.write()?;
        }
    }
    Ok(())
}
