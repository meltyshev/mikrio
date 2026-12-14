//! Private temporary storage for one listener. Only explicit cleanup removes it.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::sync::watch;

use super::{Connection, ConnectionError, DirectoryIdentity, OpenError, OpenFailure, shutdown};

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as platform;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as platform;

#[cfg(test)]
mod tests;

/// One exclusively created test directory. Keep it until native shutdown
/// settles, even when opening failed before returning a connection.
pub struct FixtureDirectory {
    root: Option<Arc<Root>>,
    store: Option<Arc<Root>>,
    pub(super) worker: Option<watch::Receiver<Option<Result<(), ConnectionError>>>>,
}

struct Root {
    path: PathBuf,
    directory: File,
    identity: DirectoryIdentity,
    parent: File,
}

impl FixtureDirectory {
    /// Create a private directory in the OS temporary location.
    ///
    /// # Errors
    /// Refuses unsafe roots and failures to obtain private, local storage.
    pub async fn create() -> io::Result<Self> {
        let root = tokio::task::spawn_blocking(|| Root::create(&std::env::temp_dir())).await??;

        Ok(Self {
            root: Some(Arc::new(root)),
            store: None,
            worker: None,
        })
    }

    /// Initialize the fresh store through normal recovery and admission.
    ///
    /// # Errors
    /// Preserves open failures and refuses a removed or substituted directory.
    pub async fn open(&mut self) -> Result<Connection, ConnectionError> {
        let root = self.root.clone().ok_or(ConnectionError::StoreClosed)?;

        let store = tokio::task::spawn_blocking(move || root.create_store())
            .await
            .map_err(|_| shutdown("fixture preparation task failed"))?
            .map_err(OpenError::from)?;

        let path = store.path.clone();
        self.store = Some(Arc::new(store));

        Connection::open_inner(
            path,
            Some("us-east-1".into()),
            crate::OpenMode::CreateIfMissing,
            crate::initialize::Target::Local(&crate::metadata::migration::LOCAL_REGISTRY),
            Some(self),
        )
        .await
    }

    pub(super) fn check_identity(&self, identity: DirectoryIdentity) -> Result<(), OpenError> {
        if self
            .store
            .as_ref()
            .is_none_or(|store| store.identity != identity)
        {
            return Err(OpenError::new(OpenFailure::StoreCorrupt));
        }

        Ok(())
    }

    /// Wait for the worker and remove only the original directory.
    /// Repeated calls after successful removal do nothing.
    ///
    /// # Errors
    /// Unconfirmed settlement or removal leaves ownership with the caller.
    pub async fn remove(&mut self) -> Result<(), ConnectionError> {
        let Some(root) = &self.root else {
            return Ok(());
        };

        // A failed recheck can return its reply before the worker closes SQLite.
        // Observe the terminal result without retaining a queue sender.
        if let Some(worker) = &mut self.worker {
            let result = worker
                .wait_for(Option::is_some)
                .await
                .map_err(|_| shutdown("fixture worker result unavailable"))?;

            if let Some(Err(error)) = &*result {
                return Err(error.clone());
            }
        }

        if let Some(store) = &self.store {
            let root = Arc::clone(root);
            let store = Arc::clone(store);

            tokio::task::spawn_blocking(move || {
                root.check()?;
                store.check()?;
                store.clear()?;
                store.remove()
            })
            .await
            .map_err(|_| shutdown("fixture cleanup task failed"))?
            .map_err(|_| shutdown("fixture store cleanup failed"))?;

            self.store = None;
        }

        let root = Arc::clone(root);

        tokio::task::spawn_blocking(move || root.remove())
            .await
            .map_err(|_| shutdown("fixture cleanup task failed"))?
            .map_err(|_| shutdown("fixture directory cleanup failed"))?;

        // Windows removes the name when the deleting handle closes.
        self.root = None;
        Ok(())
    }
}

impl Root {
    fn create(parent: &Path) -> io::Result<Self> {
        if !parent.is_absolute() {
            return Err(invalid_directory());
        }

        let parent = parent.canonicalize()?;

        if parent.to_str().is_none() {
            return Err(invalid_directory());
        }

        let mut random = [0; 16];
        getrandom::fill(&mut random).map_err(io::Error::other)?;
        let name = format!("mikrio-{:032x}", u128::from_be_bytes(random));

        let directory = platform::open_parent(&parent)?;
        platform::create(&parent, directory, &name)
    }

    fn create_store(&self) -> io::Result<Self> {
        self.check()?;
        platform::create(&self.path, self.directory.try_clone()?, "store")
    }
}

fn invalid_directory() -> io::Error {
    io::Error::other("unsafe or replaced fixture directory")
}
