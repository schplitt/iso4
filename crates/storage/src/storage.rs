//! The data directory: creating, claiming, opening and deleting stores.

use std::collections::HashMap;
use std::fs::TryLockError;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use crate::disk;
use crate::error::{Error, Refusal};
use crate::format::{Ids, Owner};
use crate::store::{self, Save, Store};
use crate::{Page, StoreId, WorkerId};

/// `None` until the store is opened, and again after a failed write.
type Shared = Mutex<Option<Store>>;

fn lock(shared: &Shared) -> MutexGuard<'_, Option<Store>> {
    shared.lock().unwrap_or_else(|poisoned| {
        // A panic may have cut a save in half.
        shared.clear_poison();
        let mut store = poisoned.into_inner();
        *store = None;
        store
    })
}

/// All stores of one data directory.
#[derive(Debug)]
pub struct Storage {
    data: PathBuf,
    /// Its lock keeps a second `Storage` out while this one or a session of it
    /// is there; the kernel drops it with the process.
    lock: Arc<std::fs::File>,
    /// The stores with open sessions.
    open: Mutex<HashMap<StoreId, Weak<Shared>>>,
}

impl Storage {
    /// Uses `root/data`, which is created if it is missing; `root` must exist.
    /// [`Error::InUse`] while another `Storage`, or a session of one, uses it.
    pub fn open(root: &Path) -> Result<Self, Error> {
        let data = root.join("data");
        match disk::create_dir(&data) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e.into()),
            _ => disk::flush_dir(root)?,
        }
        let dir = std::fs::File::open(&data)?;
        dir.try_lock().map_err(|e| match e {
            TryLockError::WouldBlock => Error::InUse,
            TryLockError::Error(e) => Error::Io(e),
        })?;
        Ok(Self {
            data,
            lock: Arc::new(dir),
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
        let mut loaded = lock(&shared);
        let owner = live(store::read_owner(&dir, ids)?)?;
        store::open_files(&dir, ids)?;
        let owner = Owner {
            number: owner.number + 1,
            deleted,
        };
        if let Err(e) = store::write_owner(&dir, ids, owner) {
            *loaded = None;
            return Err(e);
        }
        if let Some(store) = loaded.as_mut() {
            store.owner = owner;
        }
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
        let mut loaded = lock(&shared);
        let current = live(store::read_owner(&dir, ids)?)?;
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
        let opened = match &mut *loaded {
            Some(opened) => opened,
            none => none.insert(Store::load(&dir, ids, current)?),
        };
        let (last, size) = (opened.last, opened.size);
        drop(loaded);
        Ok(Session {
            _lock: Arc::clone(&self.lock),
            shared,
            store,
            owner,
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
    _lock: Arc<std::fs::File>,
    shared: Arc<Shared>,
    store: StoreId,
    owner: u64,
    last: u64,
    size: u32,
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
        let store = lock(&self.shared);
        let store = store.as_ref().ok_or(Error::Broken)?;
        self.check(store, self.owner, self.last)?;
        store.read(page, out)
    }

    /// Returns the number of this save once it is flushed to disk. The save
    /// has to name the store, the owner and the last save itself; what it names
    /// and what the session was opened with must both be right.
    pub fn save(&mut self, save: &Save<'_>) -> Result<u64, Error> {
        let mut shared = lock(&self.shared);
        if save.store != self.store {
            return Err(Refusal::WrongStore {
                session: self.store,
                save: save.store,
            }
            .into());
        }
        let store = shared.as_mut().ok_or(Error::Broken)?;
        self.check(store, save.owner, save.last)?;
        for (page, _) in &save.pages {
            if *page == 0 || *page > save.size {
                return Err(Refusal::PageOutOfRange {
                    page: *page,
                    size: save.size,
                }
                .into());
            }
        }
        if let Err(e) = store.save(save) {
            *shared = None;
            return Err(e.into());
        }
        self.last = store.last;
        self.size = store.size;
        Ok(self.last)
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
