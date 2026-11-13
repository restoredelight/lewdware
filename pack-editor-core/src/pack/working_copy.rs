//! Keep the working directory and its lock alive until every SQLite handle is closed.

use std::ops::{Deref, DerefMut};

use super::*;

pub(super) struct WorkingCopy {
    dir: PathBuf,
    pub delete: AtomicBool,
    _lock: Option<Lock>,
}

impl WorkingCopy {
    pub fn new(dir: PathBuf, lock: Option<Lock>) -> Self {
        Self {
            dir,
            delete: AtomicBool::new(false),
            _lock: lock,
        }
    }
}

impl Drop for WorkingCopy {
    fn drop(&mut self) {
        if self.delete.load(Ordering::SeqCst) {
            if let Err(error) = fs::remove_dir_all(&self.dir) {
                if error.kind() != io::ErrorKind::NotFound {
                    tracing::error!(dir = %self.dir.display(), %error, "working-copy cleanup failed");
                }
            }
        }
    }
}

/// A SQLite pool manager whose connections retain ownership of their working copy.
pub struct SqliteConnectionManager {
    inner: r2d2_sqlite::SqliteConnectionManager,
    working_copy: Option<Arc<WorkingCopy>>,
}

impl SqliteConnectionManager {
    pub(super) fn file(path: &Path) -> Self {
        Self {
            inner: r2d2_sqlite::SqliteConnectionManager::file(path),
            working_copy: None,
        }
    }

    pub(super) fn with_init<F>(mut self, init: F) -> Self
    where
        F: Fn(&mut rusqlite::Connection) -> rusqlite::Result<()> + Send + Sync + 'static,
    {
        self.inner = self.inner.with_init(init);
        self
    }

    pub(super) fn with_working_copy(mut self, working_copy: Arc<WorkingCopy>) -> Self {
        self.working_copy = Some(working_copy);
        self
    }
}

pub struct Connection {
    // Field order matters: close SQLite before releasing the directory and lock.
    inner: rusqlite::Connection,
    _working_copy: Option<Arc<WorkingCopy>>,
}

impl Deref for Connection {
    type Target = rusqlite::Connection;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl DerefMut for Connection {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

impl r2d2::ManageConnection for SqliteConnectionManager {
    type Connection = Connection;
    type Error = rusqlite::Error;

    fn connect(&self) -> rusqlite::Result<Connection> {
        Ok(Connection {
            inner: self.inner.connect()?,
            _working_copy: self.working_copy.clone(),
        })
    }

    fn is_valid(&self, connection: &mut Connection) -> rusqlite::Result<()> {
        self.inner.is_valid(&mut connection.inner)
    }

    fn has_broken(&self, connection: &mut Connection) -> bool {
        self.inner.has_broken(&mut connection.inner)
    }
}
