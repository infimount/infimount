//! Bounded, cancellation-safe I/O for named shared staging files.
//!
//! Tokio's filesystem operations can continue after their awaiter is dropped.
//! Every blocking worker here owns both the request's resource lease and a
//! duplicate of the transfer's locked staging descriptor until the OS call
//! finishes. A reaper or replacement replica cannot release quota underneath
//! an outstanding write to an unlinked inode.
use std::fs::File;
use std::io::{Read, Seek, Write};
use std::sync::{Arc, Mutex};

use infimount_core::hosted_io::STREAM_BUFFER_BYTES;

use crate::error::{HostedError, Result};
use crate::state::SharedState;

pub(crate) struct SharedFile {
    file: Arc<Mutex<File>>,
    state: Arc<SharedState>,
}

impl SharedFile {
    pub(crate) fn new(file: File, state: SharedState) -> Self {
        Self {
            file: Arc::new(Mutex::new(file)),
            state: Arc::new(state),
        }
    }

    pub(crate) async fn read(&self, stage_lock: &File, capacity: usize) -> Result<Vec<u8>> {
        if capacity == 0 || capacity > STREAM_BUFFER_BYTES {
            return Err(HostedError::Limit);
        }
        self.run(stage_lock, move |file| {
            let mut buffer = vec![0; capacity];
            let count = file
                .read(&mut buffer)
                .map_err(|_| HostedError::Unavailable)?;
            buffer.truncate(count);
            Ok(buffer)
        })
        .await
    }

    pub(crate) async fn write_all(&self, stage_lock: &File, bytes: &[u8]) -> Result<()> {
        if bytes.len() > STREAM_BUFFER_BYTES {
            return Err(HostedError::Limit);
        }
        let bytes = bytes.to_vec();
        self.run(stage_lock, move |file| {
            file.write_all(&bytes).map_err(|_| HostedError::Unavailable)
        })
        .await
    }

    pub(crate) async fn sync_all(&self, stage_lock: &File) -> Result<()> {
        self.run(stage_lock, |file| {
            file.sync_all().map_err(|_| HostedError::Unavailable)
        })
        .await
    }

    pub(crate) async fn truncate(&self, stage_lock: &File) -> Result<()> {
        self.run(stage_lock, |file| {
            file.set_len(0)
                .and_then(|()| file.rewind())
                .map_err(|_| HostedError::Unavailable)
        })
        .await
    }

    async fn run<T, F>(&self, stage_lock: &File, operation: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut File) -> Result<T> + Send + 'static,
    {
        self.run_with_retention(
            stage_lock,
            crate::transport::current_resource_lease(),
            operation,
        )
        .await
    }

    async fn run_with_retention<T, F>(
        &self,
        stage_lock: &File,
        retention: Option<Arc<dyn Send + Sync>>,
        operation: F,
    ) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut File) -> Result<T> + Send + 'static,
    {
        let lock = stage_lock
            .try_clone()
            .map_err(|_| HostedError::Unavailable)?;
        let file = self.file.clone();
        let state = self.state.clone();
        tokio::task::spawn_blocking(move || {
            // A cancelled request may drop its entire storage plane while this
            // OS operation is running. Retain the PostgreSQL local-root owner
            // as well as the individual inode lease until that work drains.
            let _state_owner = state;
            let _io_lock = lock;
            let _resource_lease = retention;
            let mut file = file.lock().map_err(|_| HostedError::Unavailable)?;
            operation(&mut file)
        })
        .await
        .map_err(|_| HostedError::Unavailable)?
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::state::StateConfig;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn detached_worker_keeps_local_state_owner_after_request_and_plane_drop() {
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let state = SharedState::open(&StateConfig::SharedFilesystem {
            root: root.path().into(),
            quotas: vec![],
            retention: vec![],
        })
        .unwrap()
        .unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        let stage_lock = state.create_stage(&id).unwrap();
        stage_lock.try_lock().unwrap();
        let contender = state.open_stage(&id).unwrap();
        let file = SharedFile::new(state.open_stage(&id).unwrap(), state.clone());
        let owner = Arc::downgrade(&file.state);
        drop(state);
        let (started, ready) = tokio::sync::oneshot::channel();
        let (finish, permission) = std::sync::mpsc::channel();
        let task = tokio::spawn(async move {
            file.run_with_retention(&stage_lock, None, move |file| {
                let _ = started.send(());
                permission.recv().map_err(|_| HostedError::Unavailable)?;
                file.write_all(b"drained")
                    .map_err(|_| HostedError::Unavailable)
            })
            .await
        });
        ready.await.unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(
            owner.upgrade().is_some(),
            "detached I/O must retain the state root owner"
        );
        assert!(matches!(
            contender.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        finish.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while owner.upgrade().is_some() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        contender.try_lock().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancellation_retains_stage_lock_and_resource_lease_without_blocking_state() {
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let store = SharedState::open(&StateConfig::SharedFilesystem {
            root: root.path().into(),
            quotas: vec![],
            retention: vec![],
        })
        .unwrap()
        .unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        let stage_lock = store.create_stage(&id).unwrap();
        stage_lock.try_lock().unwrap();
        let file = SharedFile::new(store.open_stage(&id).unwrap(), store.clone());
        let retention = Arc::new(());
        let retained = Arc::downgrade(&retention);
        let (started, ready) = tokio::sync::oneshot::channel();
        let (finish, permission) = std::sync::mpsc::channel();
        let task = tokio::spawn(async move {
            file.run_with_retention(&stage_lock, Some(retention), move |file| {
                let _ = started.send(());
                permission.recv().map_err(|_| HostedError::Unavailable)?;
                file.write_all(b"completed despite caller cancellation")
                    .map_err(|_| HostedError::Unavailable)
            })
            .await
        });
        ready.await.unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        // A canceled worker retains only this transfer's inode and quota.
        // Unrelated metadata operations can acquire the global lock at once.
        let transaction = tokio::time::timeout(Duration::from_millis(200), store.lock())
            .await
            .unwrap()
            .unwrap();
        drop(transaction);
        let contender = store.open_stage(&id).unwrap();
        assert!(matches!(
            contender.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        assert!(retained.upgrade().is_some());
        finish.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while contender.try_lock().is_err() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(retained.upgrade().is_none());
        let mut bytes = Vec::new();
        store
            .open_stage(&id)
            .unwrap()
            .read_to_end(&mut bytes)
            .unwrap();
        assert_eq!(bytes, b"completed despite caller cancellation");
    }
}
