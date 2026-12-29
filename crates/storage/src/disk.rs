//! Every change this crate makes on disk goes through here.

use std::fs::{self, DirBuilder, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt as _, FileExt as _};
use std::path::Path;

use crate::format::BLOCK;

/// Tells the test's hook about a change and returns early if it says so.
macro_rules! fault_point {
    ($($op:tt)*) => {
        #[cfg(feature = "faults")]
        crate::faults::ask(&crate::faults::Op::$($op)*)?;
    };
}

/// The same for a flush, which the hook can also skip.
macro_rules! flush_point {
    ($($op:tt)*) => {
        #[cfg(feature = "faults")]
        if crate::faults::ask(&crate::faults::Op::$($op)*)? == crate::faults::Answer::Skip {
            return Ok(());
        }
    };
}

/// An open file. Only the hook of a test needs its path.
#[derive(Debug)]
pub struct File {
    file: fs::File,
    #[cfg(feature = "faults")]
    path: std::path::PathBuf,
}

impl File {
    fn new(file: fs::File, _path: &Path) -> Self {
        Self {
            file,
            #[cfg(feature = "faults")]
            path: _path.into(),
        }
    }

    /// A new file. Fails if there is one: that could be another name of a file that
    /// is still needed.
    pub fn create(path: &Path) -> io::Result<Self> {
        fault_point!(Create(path));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)?;
        Ok(Self::new(file, path))
    }

    pub fn open(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        Ok(Self::new(file, path))
    }

    /// Gives the file, which is at `from`, the name `to`.
    pub fn rename(self, from: &Path, to: &Path) -> io::Result<Self> {
        fault_point!(Rename { from, to });
        fs::rename(from, to)?;
        Ok(Self::new(self.file, to))
    }

    pub fn len(&self) -> io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }

    pub fn read(&self, out: &mut [u8], at: u64) -> io::Result<()> {
        self.file.read_exact_at(out, at)
    }

    pub fn write(&self, data: &[u8], at: u64) -> io::Result<()> {
        #[cfg(feature = "faults")]
        if crate::faults::ask(&crate::faults::Op::Write {
            path: &self.path,
            at,
            data,
        })? == crate::faults::Answer::Half
        {
            self.file.write_all_at(&data[..data.len() / 2], at)?;
            return Err(crate::faults::injected());
        }
        self.file.write_all_at(data, at)
    }

    pub fn set_len(&self, len: u64) -> io::Result<()> {
        fault_point!(SetLen {
            path: &self.path,
            len
        });
        self.file.set_len(len)
    }

    /// Sets the length for certain, also when the present one only looks right after
    /// a failed flush: the system may skip a change to the same length.
    pub fn set_len_anew(&self, len: u64) -> io::Result<()> {
        self.set_len(len + BLOCK as u64)?;
        self.set_len(len)
    }

    /// Flushes contents and length to disk.
    pub fn flush(&self) -> io::Result<()> {
        flush_point!(Flush(&self.path));
        self.file.sync_data()
    }
}

pub fn create_dir(path: &Path) -> io::Result<()> {
    fault_point!(CreateDir(path));
    DirBuilder::new().mode(0o700).create(path)
}

/// Removes a file if it is there.
pub fn remove_file(path: &Path) -> io::Result<()> {
    fault_point!(Remove(path));
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Removes an empty directory.
pub fn remove_dir(path: &Path) -> io::Result<()> {
    fault_point!(Remove(path));
    fs::remove_dir(path)
}

/// Flushes the entries of a directory: files created in it, renames.
pub fn flush_dir(path: &Path) -> io::Result<()> {
    flush_point!(FlushDir(path));
    fs::File::open(path)?.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_missing_file_counts_as_removed() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../target/tmp/remove-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        remove_file(&dir.join("missing")).unwrap();
        remove_file(&dir).unwrap_err();
        fs::remove_dir(&dir).unwrap();
    }
}
