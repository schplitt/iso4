use std::path::{Path, PathBuf};

use iso4_storage::{Error, LinkError, StoreId, WorkerId};

use crate::message::{Answer, Attach, ControlRequest, VERSION};
use crate::{endpoint, time, Deadline};

/// Tells the storage program what to create and which process may use what.
/// Each call is a connection of its own, so calls do not wait for each other.
#[derive(Clone, Debug)]
pub struct Control {
    socket: PathBuf,
    pub deadline: Deadline,
}

impl Control {
    /// `socket` is where the storage program listens. Connects nothing yet.
    pub fn new(socket: &Path, deadline: Deadline) -> Self {
        Self {
            socket: socket.into(),
            deadline,
        }
    }

    pub fn create_worker(&self) -> Result<WorkerId, Error> {
        match self.ask(&ControlRequest::CreateWorker)? {
            Answer::Worker(worker) => Ok(worker),
            _ => Err(LinkError::Lost.into()),
        }
    }

    /// Creates an empty store. It has to be claimed before it can be opened.
    pub fn create_store(&self, worker: WorkerId) -> Result<StoreId, Error> {
        match self.ask(&ControlRequest::CreateStore(worker))? {
            Answer::Store(store) => Ok(store),
            _ => Err(LinkError::Lost.into()),
        }
    }

    /// Raises the owner number by one and returns it. Every session of an
    /// earlier number is refused from then on.
    pub fn claim(&self, worker: WorkerId, store: StoreId) -> Result<u64, Error> {
        match self.ask(&ControlRequest::Claim(worker, store))? {
            Answer::Owner(owner) => Ok(owner),
            _ => Err(LinkError::Lost.into()),
        }
    }

    /// Marks the store deleted for good.
    pub fn delete_store(&self, worker: WorkerId, store: StoreId) -> Result<(), Error> {
        self.done(&ControlRequest::DeleteStore(worker, store))
    }

    /// Lets a process that has bound its [`Endpoint`](crate::Endpoint) use its
    /// workers. The storage program forgets this when it or the process ends.
    pub fn attach(&self, attach: Attach) -> Result<(), Error> {
        self.done(&ControlRequest::Attach(attach))
    }

    fn done(&self, request: &ControlRequest) -> Result<(), Error> {
        match self.ask(request)? {
            Answer::Done => Ok(()),
            _ => Err(LinkError::Lost.into()),
        }
    }

    fn ask(&self, request: &ControlRequest) -> Result<Answer, Error> {
        let stream = time::connect(&self.socket, &self.deadline)?;
        let mut message = VERSION.to_vec();
        request.encode(&mut message);
        time::send(&stream, &message, &self.deadline)?;
        endpoint::answer(&stream, &mut message, &self.deadline)
    }
}
