#![allow(unused_imports, reason = "each case uses part of the adapter")]
pub use iso4_storage::faults::set_hook;
use iso4_storage::{Error, SaveHead, StoreId, WorkerId};
pub use iso4_storage::{Session, Storage};

/// A save of 20 pages whose sender goes away after 15.
#[allow(dead_code, reason = "only used by fault injection")]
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
    drop(incoming);
    // Dropping the partial save can itself encounter an injected truncate failure.
    if matches!(
        session.read(1, &mut [0; iso4_storage::PAGE_SIZE]),
        Err(Error::Broken)
    ) {
        return Err(std::io::Error::other("injected fault").into());
    }
    Ok(())
}
