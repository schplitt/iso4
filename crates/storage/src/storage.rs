//! The data directory: creating, claiming, opening and deleting stores.

use std::collections::HashMap;
use std::fs::TryLockError;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};

use crate::disk;
use crate::error::{Error, Refusal};
use crate::format::{Ids, Owner};
use crate::save::{Incoming, Save, SaveHead};
use crate::store::{self, Store};
use crate::{Page, StoreId, WorkerId};

/// What the sessions of one store share.
#[derive(Debug, Default)]
pub struct Shared {
    state: Mutex<State>,
    /// `arriving` became free, or the store has another owner.
    pub changed: Condvar,
}

#[derive(Debug, Default)]
pub struct State {
    /// `None` until the store is opened, and again after a failed write.
    pub store: Option<Store>,
    /// Whose pieces lie behind the last save in the log: one save at a time.
    pub arriving: Option<u64>,
    turns: u64,
}

impl Shared {
    pub fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| self.after_panic(poisoned))
    }

    pub fn wait_while<'a>(
        &self,
        state: MutexGuard<'a, State>,
        busy: impl Fn(&State) -> bool,
    ) -> MutexGuard<'a, State> {
        self.changed
            .wait_while(state, |s| busy(s))
            .unwrap_or_else(|poisoned| self.after_panic(poisoned))
    }

    /// The panic may have cut a save in half.
    fn after_panic<'a>(
        &self,
        poisoned: PoisonError<MutexGuard<'a, State>>,
    ) -> MutexGuard<'a, State> {
        self.state.clear_poison();
        let mut state = poisoned.into_inner();
        state.store = None;
        state
    }
}

impl State {
    pub fn take_turn(&mut self) -> u64 {
        self.turns += 1;
        self.arriving = Some(self.turns);
        self.turns
    }

    /// Ends an unfinished save.
    pub fn end_turn(&mut self) {
        self.arriving = None;
        if self
            .store
            .as_ref()
            .is_some_and(|s| s.drop_pieces().is_err())
        {
            self.store = None;
        }
    }
}

/// All stores of one data directory.
#[derive(Debug)]
pub struct Storage {
    data: PathBuf,
    /// The locks of `data` and of the directory above it keep a second `Storage`
    /// out while this one or a session of it is there; the kernel drops them with
    /// the process.
    lock: Arc<[std::fs::File; 2]>,
    /// The stores with open sessions.
    open: Mutex<HashMap<StoreId, Weak<Shared>>>,
}

impl Storage {
    /// Uses `root/data`, which is created if it is missing. `root` must exist,
    /// also after a power loss: its own name is not flushed here. Nobody may move it
    /// or `data` while this is in use.
    /// [`Error::InUse`] while another `Storage`, or a session of one, uses it.
    pub fn open(root: &Path) -> Result<Self, Error> {
        // The process may change its working directory later, and a link may be
        // pointed elsewhere.
        let mut data = root.canonicalize()?.join("data");
        // `data` can be a link, and another root can have one to the same place.
        if let Ok(target) = data.canonicalize() {
            data = target;
        }
        // `/` itself, by a link.
        let root = data
            .parent()
            .ok_or(io::ErrorKind::InvalidInput)
            .map_err(io::Error::from)?;
        // `data` is only made, flushed and removed under this lock: one on a removed
        // directory keeps nobody out.
        let above = lock_dir(root)?;
        let created = match disk::create_dir(&data) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e.into()),
            created => created.is_ok(),
        };
        let own = lock_and_flush(&data, root).inspect_err(|_| {
            // The next try has to create it again: a flush after a failed one does
            // not show that it is on disk.
            if created {
                let _ = disk::remove_dir(&data);
            }
        })?;
        Ok(Self {
            data,
            lock: Arc::new([above, own]),
            open: Mutex::default(),
        })
    }

    pub fn create_worker(&self) -> Result<WorkerId, Error> {
        let id = WorkerId::random()?;
        disk::create_dir(&self.data.join(id.to_string()))?;
        disk::flush_dir(&self.data)?;
        Ok(id)
    }

    /// Creates an empty store. It has to be claimed before it can be opened.
    pub fn create_store(&self, worker: WorkerId) -> Result<StoreId, Error> {
        let dir = self.data.join(worker.to_string());
        if !dir.try_exists()? {
            return Err(Error::NoSuchWorker);
        }
        let store = StoreId::random()?;
        store::create(&dir.join(store.to_string()), Ids { worker, store })?;
        disk::flush_dir(&dir)?;
        Ok(store)
    }

    /// Raises the owner number by one and returns it. Every session of an
    /// earlier number is refused from then on. Who may claim is up to the
    /// caller.
    pub fn claim(&self, worker: WorkerId, store: StoreId) -> Result<u64, Error> {
        self.change_owner(worker, store, false)
    }

    /// Marks the store deleted and raises its owner number in one step. It can
    /// never be claimed or opened again. Its data stays on disk.
    pub fn delete_store(&self, worker: WorkerId, store: StoreId) -> Result<(), Error> {
        self.change_owner(worker, store, true).map(drop)
    }

    fn change_owner(&self, worker: WorkerId, store: StoreId, deleted: bool) -> Result<u64, Error> {
        let ids = Ids { worker, store };
        let dir = self.dir(ids);
        let shared = self.shared(store);
        let mut state = shared.lock();
        let owner = current_owner(&dir, ids, &mut state)?;
        // Deleting needs nothing from them, so it works whatever they hold.
        if !deleted {
            store::open_files(&dir, ids)?;
        }
        let owner = Owner {
            number: owner.number + 1,
            deleted,
        };
        if let Err(e) = store::write_owner(&dir, ids, owner) {
            state.store = None;
            return Err(e);
        }
        if let Some(store) = state.store.as_mut() {
            store.owner = owner;
        }
        // A save of the owner before can no longer finish.
        if state.arriving.is_some() {
            state.end_turn();
        }
        shared.changed.notify_all();
        Ok(owner.number)
    }

    /// Opens a store for `owner`, the number its last claim returned. The same
    /// owner may open it again.
    pub fn open_store(
        &self,
        worker: WorkerId,
        store: StoreId,
        owner: u64,
    ) -> Result<Session, Error> {
        let ids = Ids { worker, store };
        let dir = self.dir(ids);
        let shared = self.shared(store);
        let mut state = shared.lock();
        let current = current_owner(&dir, ids, &mut state)?;
        if current.number == 0 {
            return Err(Refusal::NeverClaimed.into());
        }
        if owner != current.number {
            return Err(Refusal::OldOwner {
                given: owner,
                current: current.number,
            }
            .into());
        }
        let opened = match &mut state.store {
            Some(opened) => opened,
            none => none.insert(Store::load(&dir, ids, current)?),
        };
        let (loading, last, size) = (opened.loading, opened.last, opened.size);
        drop(state);
        Ok(Session {
            _lock: Arc::clone(&self.lock),
            shared,
            store,
            owner,
            loading,
            last,
            size,
        })
    }

    fn dir(&self, ids: Ids) -> PathBuf {
        self.data
            .join(ids.worker.to_string())
            .join(ids.store.to_string())
    }

    fn shared(&self, store: StoreId) -> Arc<Shared> {
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(shared) = open.get(&store).and_then(Weak::upgrade) {
            return shared;
        }
        open.retain(|_, shared| shared.strong_count() > 0);
        let shared = Arc::default();
        open.insert(store, Arc::downgrade(&shared));
        shared
    }
}

/// Locks `data`, which is there and whose parent is locked, and flushes its name.
fn lock_and_flush(data: &Path, parent: &Path) -> Result<std::fs::File, Error> {
    // A link whose target was only made since: the lock is not the one above it.
    if data.canonicalize()? != data {
        return Err(Error::InUse);
    }
    // The same directory can be mounted in two places.
    let own = lock_dir(data)?;
    disk::flush_dir(parent)?;
    Ok(own)
}

fn lock_dir(path: &Path) -> Result<std::fs::File, Error> {
    // A plain file can be locked too, but has no ".".
    let dir = std::fs::File::open(path.join("."))?;
    match dir.try_lock() {
        Ok(()) => Ok(dir),
        Err(TryLockError::WouldBlock) => Err(Error::InUse),
        Err(TryLockError::Error(e)) => Err(e.into()),
    }
}

/// The owner of a store that is not deleted, as it is on disk.
fn current_owner(dir: &Path, ids: Ids, state: &mut State) -> Result<Owner, Error> {
    let owner = store::read_owner(dir, ids)?;
    if let Err(e) = store::flush_owner(dir) {
        state.store = None;
        return Err(e.into());
    }
    Ok(live(owner)?)
}

fn live(owner: Owner) -> Result<Owner, Refusal> {
    if owner.deleted {
        return Err(Refusal::Deleted);
    }
    Ok(owner)
}

/// A store opened by one owner.
#[derive(Debug)]
pub struct Session {
    /// It may outlive its `Storage`, and saves are only safe under the lock.
    _lock: Arc<[std::fs::File; 2]>,
    pub(crate) shared: Arc<Shared>,
    store: StoreId,
    owner: u64,
    loading: u64,
    pub(crate) last: u64,
    pub(crate) size: u32,
}

impl Session {
    pub fn store(&self) -> StoreId {
        self.store
    }

    pub fn owner(&self) -> u64 {
        self.owner
    }

    /// The number of the last save this session knows.
    pub fn last(&self) -> u64 {
        self.last
    }

    /// The size of the database after that save, in pages.
    pub fn size(&self) -> u32 {
        self.size
    }

    /// Refused once the store has another owner or a save this session does
    /// not know.
    pub fn read(&self, page: u32, out: &mut Page) -> Result<(), Error> {
        let state = self.shared.lock();
        let store = self.loaded(&state)?;
        self.check(store, self.owner, self.last)?;
        store.read(page, out)
    }

    /// Returns the number of this save once it is flushed to disk. The save
    /// has to name the store, the owner and the save it follows; it and the
    /// session must both have the current ones.
    pub fn save(&mut self, save: &Save<'_>) -> Result<u64, Error> {
        let mut incoming = self.begin_save(save.head()?)?;
        let mut at = 0;
        loop {
            let len = save.copy(at, incoming.space());
            if len == 0 {
                return incoming.finish();
            }
            if incoming.filled(len)? {
                incoming.wait_turn()?;
                incoming.write()?;
            }
            at += len as u64;
        }
    }

    /// The same for a save that arrives piece by piece.
    pub fn begin_save(&mut self, head: SaveHead) -> Result<Incoming<'_>, Error> {
        Incoming::new(self, head)
    }

    pub(crate) fn check_save<'a>(
        &self,
        state: &'a State,
        head: &SaveHead,
    ) -> Result<&'a Store, Error> {
        if head.store != self.store {
            return Err(Refusal::WrongStore {
                session: self.store,
                save: head.store,
            }
            .into());
        }
        let store = self.loaded(state)?;
        self.check(store, head.owner, head.last)?;
        Ok(store)
    }

    fn loaded<'a>(&self, state: &'a State) -> Result<&'a Store, Error> {
        state
            .store
            .as_ref()
            .filter(|store| store.loading == self.loading)
            .ok_or(Error::Broken)
    }

    fn check(&self, store: &Store, owner: u64, last: u64) -> Result<(), Refusal> {
        live(store.owner)?;
        for given in [self.owner, owner] {
            if given != store.owner.number {
                return Err(Refusal::OldOwner {
                    given,
                    current: store.owner.number,
                });
            }
        }
        for given in [self.last, last] {
            if given != store.last {
                return Err(Refusal::WrongLast {
                    given,
                    current: store.last,
                });
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_stores_are_forgotten() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../target/tmp/forgotten-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let storage = Storage::open(&root).unwrap();
        let worker = storage.create_worker().unwrap();
        for _ in 0..3 {
            let store = storage.create_store(worker).unwrap();
            storage.claim(worker, store).unwrap();
            drop(storage.open_store(worker, store, 1).unwrap());
            assert_eq!(storage.open.lock().unwrap().len(), 1);
        }
        drop(storage);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
