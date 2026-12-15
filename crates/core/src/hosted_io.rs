//! Linux descriptor confinement for the optional hosted artifact service.
//!
//! File data still passes exclusively through OpenDAL. A private read service
//! supplies bounded positioned reads from retained, validated descriptors.
//! The FS service handles writes and metadata. The OS boundary also pins paths
//! without following symlinks and publishes a completed staging inode with an
//! atomic create-only hard link. Reopening a pathname after pinning would lose
//! that guarantee, especially after retirement on another NFS client.
mod pinned_read;

use std::fs::File;
use std::future::Future;
use std::io;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};

use futures::io::AsyncReadExt;
use opendal::Operator;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::models::{CoreError, Entry, Result, Source, SourceKind};

pub const STAGING_SEGMENT: &str = ".infimount-hosted-staging";
pub const STREAM_BUFFER_BYTES: usize = 64 * 1024;

fn invalid_path() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, "invalid confined path")
}

/// Hosted paths have one canonical spelling. No URL decoding is performed.
pub fn validate_relative_path(path: &str, allow_empty: bool) -> io::Result<()> {
    if path.len() > 4096
        || (!allow_empty && path.is_empty())
        || path.starts_with('/')
        || path.ends_with('/')
        || path.contains(['\\', '%'])
        || path.chars().any(char::is_control)
        || (!path.is_empty()
            && path.split('/').any(|part| {
                part.is_empty() || matches!(part, "." | ".." | STAGING_SEGMENT) || part.len() > 255
            }))
    {
        return Err(invalid_path());
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileIdentity {
    pub device: u64,
    pub inode: u64,
    pub size: u64,
    pub modified_seconds: i64,
    pub modified_nanos: i64,
    pub changed_seconds: i64,
    pub changed_nanos: i64,
}

#[derive(Clone)]
pub struct ConfinedRoot {
    directory: Arc<File>,
    _lease: Arc<File>,
}

pub struct PinnedFile {
    file: Arc<File>,
    operator: Operator,
    key: String,
}

impl PinnedFile {
    pub(crate) fn from_file(file: File) -> Result<Self> {
        let (operator, key) = descriptor_operator(&file)?;
        Ok(Self {
            file: Arc::new(file),
            operator,
            key,
        })
    }

    pub fn operator(&self) -> &Operator {
        &self.operator
    }

    pub fn key(&self) -> &str {
        &self.key
    }

    pub fn identity(&self) -> io::Result<FileIdentity> {
        platform::identity(&self.file)
    }

    pub(crate) fn sync_all(&self) -> io::Result<()> {
        self.file.sync_all()
    }

    pub async fn metadata_with_retention(
        &self,
        retention: Option<Arc<dyn Send + Sync>>,
    ) -> Result<opendal::Metadata> {
        descriptor_metadata(
            self.operator.clone(),
            self.key.clone(),
            self.file.clone(),
            retention,
        )
        .await
    }

    pub fn reader_with_retention(
        &self,
        offset: u64,
        end: u64,
        retention: Option<Arc<dyn Send + Sync>>,
    ) -> Result<PinnedReader> {
        PinnedReader::new(self.file.clone(), offset, end, retention)
    }
}

/// Tokio filesystem operations cannot be cancelled after their blocking work
/// starts. A separate owner keeps the exact /proc descriptor and request
/// resources alive until OpenDAL actually finishes, without occupying the
/// Tokio blocking pool needed by OpenDAL's underlying filesystem jobs.
async fn descriptor_metadata(
    operator: Operator,
    key: String,
    file: Arc<File>,
    retention: Option<Arc<dyn Send + Sync>>,
) -> Result<opendal::Metadata> {
    let runtime = tokio::runtime::Handle::try_current()
        .map_err(|_| io::Error::other("metadata requires an async runtime"))?;
    let (reply, result) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("infimount-file-metadata".into())
        .spawn(move || {
            let result = runtime.block_on(async { operator.stat(&key).await });
            drop(file);
            drop(retention);
            let _ = reply.send(result);
        })?;
    result
        .await
        .map_err(|_| io::Error::other("metadata worker stopped"))?
        .map_err(CoreError::from)
}

struct ReadCommand {
    size: usize,
    reply: tokio::sync::oneshot::Sender<io::Result<Vec<u8>>>,
}

/// One bounded read can finish after cancellation. Its owner retains the
/// pinned descriptor, quota and request permits until that read settles.
/// No next chunk is scheduled unless the caller polls again. The owner has a
/// separate thread so even a single-thread Tokio filesystem pool can progress.
pub struct PinnedReader {
    commands: tokio::sync::mpsc::Sender<ReadCommand>,
    pending: Option<tokio::sync::oneshot::Receiver<io::Result<Vec<u8>>>>,
    buffer: Vec<u8>,
    position: usize,
    eof: bool,
    remaining: u64,
}

impl PinnedReader {
    fn new(
        file: Arc<File>,
        offset: u64,
        end: u64,
        retention: Option<Arc<dyn Send + Sync>>,
    ) -> Result<Self> {
        if offset > end {
            return Err(CoreError::Config("invalid read range".into()));
        }
        let runtime = tokio::runtime::Handle::try_current()
            .map_err(|_| io::Error::other("read requires an async runtime"))?;
        // The read service owns the descriptor and its resource lease together.
        // Unlike the pathname FS service, it never reopens or stats the inode
        // after a managed revision has been retired on another NFS client.
        let operator = pinned_read::operator(file, retention);
        let (commands, mut receiver) = tokio::sync::mpsc::channel::<ReadCommand>(1);
        std::thread::Builder::new()
            .name("infimount-file-read".into())
            .spawn(move || {
                let mut operator = Some(operator);
                runtime.block_on(async {
                    let mut reader: Option<opendal::FuturesAsyncReader> = None;
                    let mut remaining = end - offset;
                    if remaining == 0 {
                        return;
                    }
                    while let Some(command) = receiver.recv().await {
                        let mut result: io::Result<Vec<u8>> = async {
                            if reader.is_none() {
                                reader = Some(
                                    operator
                                        .as_ref()
                                        .expect("read service retained")
                                        .reader_with(pinned_read::KEY)
                                        .concurrent(1)
                                        .chunk(STREAM_BUFFER_BYTES)
                                        .prefetch(0)
                                        .await?
                                        .into_futures_async_read(offset..end)
                                        .await?,
                                );
                            }
                            let mut bytes = vec![0_u8; command.size.min(STREAM_BUFFER_BYTES)];
                            let count = reader
                                .as_mut()
                                .expect("reader initialized")
                                .read(&mut bytes)
                                .await?;
                            bytes.truncate(count);
                            Ok(bytes)
                        }
                        .await;
                        if let Ok(bytes) = &result {
                            match remaining.checked_sub(bytes.len() as u64) {
                                Some(left) => remaining = left,
                                None => result = Err(io::Error::other("read exceeded range")),
                            }
                        }
                        let finished = remaining == 0
                            || match &result {
                                Ok(bytes) => bytes.is_empty(),
                                Err(_) => true,
                            };
                        if finished {
                            drop(reader.take());
                            drop(operator.take());
                            let _ = command.reply.send(result);
                            break;
                        }
                        if command.reply.send(result).is_err() {
                            break;
                        }
                    }
                });
                drop(operator);
            })?;
        Ok(Self {
            commands,
            pending: None,
            buffer: Vec::new(),
            position: 0,
            eof: offset == end,
            remaining: end - offset,
        })
    }
}

impl futures::io::AsyncRead for PinnedReader {
    fn poll_read(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        output: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if output.is_empty() {
            return Poll::Ready(Ok(0));
        }
        loop {
            if this.position < this.buffer.len() {
                let count = output.len().min(this.buffer.len() - this.position);
                output[..count].copy_from_slice(&this.buffer[this.position..this.position + count]);
                this.position += count;
                return Poll::Ready(Ok(count));
            }
            if this.eof {
                return Poll::Ready(Ok(0));
            }
            if this.pending.is_none() {
                let (reply, result) = tokio::sync::oneshot::channel();
                if this
                    .commands
                    .try_send(ReadCommand {
                        size: output.len().min(STREAM_BUFFER_BYTES),
                        reply,
                    })
                    .is_err()
                {
                    this.eof = true;
                    return Poll::Ready(Err(io::Error::other("read worker stopped")));
                }
                this.pending = Some(result);
            }
            let result = std::task::ready!(Pin::new(
                this.pending.as_mut().expect("read worker started")
            )
            .poll(context));
            this.pending = None;
            match result {
                Ok(Ok(bytes)) => {
                    this.position = 0;
                    this.remaining = this.remaining.saturating_sub(bytes.len() as u64);
                    this.eof = bytes.is_empty() || this.remaining == 0;
                    this.buffer = bytes;
                }
                Ok(Err(error)) => {
                    this.eof = true;
                    return Poll::Ready(Err(error));
                }
                Err(_) => {
                    this.eof = true;
                    return Poll::Ready(Err(io::Error::other("read worker stopped")));
                }
            }
        }
    }
}

impl ConfinedRoot {
    /// Existing absolute root only. Each component, including ancestors, is
    /// opened with O_NOFOLLOW. A later rename does not move this authority.
    pub fn open(path: &Path) -> Result<Self> {
        let directory = platform::open_root(path)?;
        let staging = platform::open_directory(&directory, STAGING_SEGMENT, true)?;
        platform::require_private_directory(&staging)?;
        let lease = platform::lock_and_cleanup(&staging)?;
        Ok(Self {
            directory: Arc::new(directory),
            _lease: Arc::new(lease),
        })
    }

    fn directory(&self, relative: &str, create: bool) -> io::Result<File> {
        validate_relative_path(relative, true)?;
        let mut current = self.directory.try_clone()?;
        for segment in relative.split('/').filter(|segment| !segment.is_empty()) {
            current = platform::open_directory(&current, segment, create)?;
        }
        Ok(current)
    }

    pub fn ensure_directory(&self, relative: &str) -> Result<()> {
        self.directory(relative, true)?;
        Ok(())
    }

    pub fn pin_file(&self, relative: &str) -> Result<PinnedFile> {
        validate_relative_path(relative, false)?;
        let (parent, leaf) = relative.rsplit_once('/').unwrap_or(("", relative));
        let parent = self.directory(parent, false)?;
        let file = platform::open_regular(&parent, leaf)?;
        let (operator, key) = descriptor_operator(&file)?;
        Ok(PinnedFile {
            file: Arc::new(file),
            operator,
            key,
        })
    }

    pub async fn stat(&self, relative: &str) -> Result<Entry> {
        self.stat_with_retention(relative, None).await
    }

    pub async fn stat_with_retention(
        &self,
        relative: &str,
        retention: Option<Arc<dyn Send + Sync>>,
    ) -> Result<Entry> {
        validate_relative_path(relative, true)?;
        let (file, is_dir) = if relative.is_empty() {
            (self.directory.try_clone()?, true)
        } else {
            let (parent, leaf) = relative.rsplit_once('/').unwrap_or(("", relative));
            platform::open_entry(&self.directory(parent, false)?, leaf)?
        };
        let (op, key) = descriptor_operator(&file)?;
        let metadata = descriptor_metadata(op, key, Arc::new(file), retention).await?;
        Ok(Entry {
            path: relative.to_owned(),
            name: relative.rsplit('/').next().unwrap_or_default().to_owned(),
            is_dir,
            size: if is_dir { 0 } else { metadata.content_length() },
            modified_at: metadata.last_modified().map(|time| time.to_string()),
            etag: None,
        })
    }

    /// Enumerate names through the held directory, then authorize and pin each
    /// child before OpenDAL metadata access. OpenDAL's FS lister probes child
    /// metadata eagerly, so it cannot enforce this boundary itself.
    pub async fn list_page(
        &self,
        relative: &str,
        offset: usize,
        limit: usize,
    ) -> Result<(Vec<Entry>, Option<usize>)> {
        self.list_page_with_filter(relative, offset, limit, |_| true)
            .await
    }

    /// Apply child policy before opening the child or probing its metadata.
    /// Offsets count denied names without disclosing them in the result or
    /// cursor. Sparse scans cooperate with the async runtime and have no
    /// directory-size ceiling.
    pub async fn list_page_with_filter<F>(
        &self,
        relative: &str,
        offset: usize,
        limit: usize,
        include: F,
    ) -> Result<(Vec<Entry>, Option<usize>)>
    where
        F: FnMut(&str) -> bool,
    {
        self.list_page_with_filter_and_retention(relative, offset, limit, include, None)
            .await
    }

    pub async fn list_page_with_filter_and_retention<F>(
        &self,
        relative: &str,
        offset: usize,
        limit: usize,
        mut include: F,
        retention: Option<Arc<dyn Send + Sync>>,
    ) -> Result<(Vec<Entry>, Option<usize>)>
    where
        F: FnMut(&str) -> bool,
    {
        let directory = self.directory(relative, false)?;
        // file_name() reads only the directory entry. Never call DirEntry's
        // metadata or file_type helpers before the policy callback.
        let names = std::fs::read_dir(format!(
            "/proc/self/fd/{}",
            platform::descriptor(&directory)?
        ))?;
        let mut examined = 0usize;
        let mut entries = Vec::new();
        for entry in names {
            let entry = entry?;
            examined = examined
                .checked_add(1)
                .ok_or_else(|| CoreError::Config("listing offset is not representable".into()))?;
            // Also yield during offset skips and sparse policy-filtered scans.
            // The page limit bounds results, not the size of the directory.
            tokio::task::consume_budget().await;
            if examined <= offset {
                continue;
            }
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if validate_relative_path(name, false).is_err() {
                continue;
            }
            let child_path = if relative.is_empty() {
                name.to_owned()
            } else {
                format!("{relative}/{name}")
            };
            if !include(&child_path) {
                continue;
            }
            if entries.len() == limit {
                return Ok((entries, Some(examined - 1)));
            }
            // Read relative to the already pinned listing directory. Reopening
            // via the root could list a different directory after a rename.
            let (child, is_dir) = match platform::open_entry(&directory, name) {
                Ok(entry) => entry,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                    ) =>
                {
                    continue
                }
                Err(error) => return Err(error.into()),
            };
            let (child_op, key) = descriptor_operator(&child)?;
            let metadata =
                descriptor_metadata(child_op, key, Arc::new(child), retention.clone()).await?;
            entries.push(Entry {
                path: child_path,
                name: name.to_owned(),
                is_dir,
                size: if is_dir { 0 } else { metadata.content_length() },
                modified_at: metadata.last_modified().map(|time| time.to_string()),
                etag: None,
            });
        }
        Ok((entries, None))
    }

    pub fn new_stage(&self, expected_bytes: u64) -> Result<StagedFile> {
        let directory = platform::open_directory(&self.directory, STAGING_SEGMENT, true)?;
        platform::require_private_directory(&directory)?;
        StagedFile::in_directory(directory, expected_bytes, None)
    }

    /// No pathname-derived byte access occurs here. linkat links the completed
    /// inode into a pinned destination directory and fails if the name exists.
    pub fn publish(&self, stage: &mut StagedFile, relative: &str) -> Result<()> {
        validate_relative_path(relative, false)?;
        if !stage.finished {
            return Err(CoreError::Config("staging file is not complete".into()));
        }
        let (parent, leaf) = relative.rsplit_once('/').unwrap_or(("", relative));
        let parent = self.directory(parent, false)?;
        let name = stage.name.as_deref().ok_or_else(invalid_path)?;
        platform::publish(&stage.directory, name, &stage.file, &parent, leaf)?;
        platform::unlink(&stage.directory, name)?;
        stage.name = None;
        Ok(())
    }
}

/// A bounded private file, addressed through its held descriptor by OpenDAL.
/// Local-destination uploads use the destination filesystem so commit is an
/// atomic link. Other stages use a private temporary directory.
pub struct StagedFile {
    directory: File,
    file: Arc<File>,
    name: Option<String>,
    operator: Operator,
    key: String,
    writer: Option<StageWriter>,
    retention: Option<Arc<dyn Send + Sync>>,
    expected_bytes: u64,
    written_bytes: u64,
    digest: Sha256,
    sha256: Option<String>,
    finished: bool,
    _temporary: Option<tempfile::TempDir>,
}

enum StageCommand {
    Write(Vec<u8>, tokio::sync::oneshot::Sender<Result<()>>),
    Close(tokio::sync::oneshot::Sender<Result<()>>),
}

/// A dropped request must not release a descriptor while Tokio still has an
/// OS open queued for its /proc path. This worker owns the exact descriptor,
/// not a dup with another number, and all request resources until its accepted
/// chunk and final close complete. The one-command queue bounds detached work.
struct StageWriter {
    commands: tokio::sync::mpsc::Sender<StageCommand>,
    worker: tokio::sync::oneshot::Receiver<()>,
}

impl StageWriter {
    fn new(
        operator: Operator,
        key: String,
        file: Arc<File>,
        retention: Option<Arc<dyn Send + Sync>>,
    ) -> Result<Self> {
        let runtime = tokio::runtime::Handle::try_current()
            .map_err(|_| io::Error::other("staging requires an async runtime"))?;
        let (commands, mut receiver) = tokio::sync::mpsc::channel(1);
        let (finished, worker) = tokio::sync::oneshot::channel();
        // The owner must not consume a Tokio blocking-pool slot while waiting
        // for OpenDAL's own filesystem jobs on that pool. Its separate thread
        // also survives cancellation of the async request that created it.
        std::thread::Builder::new()
            .name("infimount-file-write".into())
            .spawn(move || {
                runtime.block_on(async {
                    let mut writer: Option<opendal::Writer> = None;
                    while let Some(command) = receiver.recv().await {
                        match command {
                            StageCommand::Write(bytes, reply) => {
                                let result = async {
                                    if writer.is_none() {
                                        writer =
                                            Some(operator.writer_with(&key).concurrent(1).await?);
                                    }
                                    writer
                                        .as_mut()
                                        .expect("writer initialized")
                                        .write(bytes)
                                        .await?;
                                    Ok(())
                                }
                                .await;
                                let failed = result.is_err();
                                if reply.send(result).is_err() || failed {
                                    break;
                                }
                            }
                            StageCommand::Close(reply) => {
                                let result = match writer.take() {
                                    Some(mut writer) => {
                                        writer.close().await.map(|_| ()).map_err(CoreError::from)
                                    }
                                    None => Ok(()),
                                };
                                let _ = reply.send(result);
                                return;
                            }
                        }
                    }
                    // OpenDAL FS can buffer one chunk. Drain it before releasing
                    // the descriptor and reservation even when the caller left.
                    if let Some(mut writer) = writer {
                        let _ = writer.close().await;
                    }
                });
                drop(file);
                drop(retention);
                let _ = finished.send(());
            })?;
        Ok(Self { commands, worker })
    }

    async fn write(&self, bytes: Vec<u8>) -> Result<()> {
        let (reply, result) = tokio::sync::oneshot::channel();
        self.commands
            .send(StageCommand::Write(bytes, reply))
            .await
            .map_err(|_| io::Error::other("staging writer stopped"))?;
        result
            .await
            .map_err(|_| io::Error::other("staging writer stopped"))?
    }

    async fn close(self) -> Result<()> {
        let (reply, result) = tokio::sync::oneshot::channel();
        self.commands
            .send(StageCommand::Close(reply))
            .await
            .map_err(|_| io::Error::other("staging writer stopped"))?;
        let result = result
            .await
            .map_err(|_| io::Error::other("staging writer stopped"))?;
        self.worker
            .await
            .map_err(|_| io::Error::other("staging writer stopped"))?;
        result
    }
}

impl StagedFile {
    pub fn temporary(expected_bytes: u64) -> Result<Self> {
        let mut builder = tempfile::Builder::new();
        builder.prefix("infimount-hosted-");
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let temporary = builder.tempdir()?;
        let directory = platform::open_root(temporary.path())?;
        platform::require_private_directory(&directory)?;
        let mut stage = Self::in_directory(directory, expected_bytes, Some(temporary))?;
        // Remote uploads and download snapshots never need a named commit.
        // Unlink now so process death cannot orphan their data on disk.
        if let Some(name) = stage.name.take() {
            platform::unlink(&stage.directory, &name)?;
        }
        Ok(stage)
    }

    pub(crate) fn in_directory(
        directory: File,
        expected_bytes: u64,
        temporary: Option<tempfile::TempDir>,
    ) -> Result<Self> {
        let name = uuid::Uuid::new_v4().to_string();
        let file = platform::create_file(&directory, &name)?;
        let (operator, key) = descriptor_operator(&file)?;
        Ok(Self {
            directory,
            file: Arc::new(file),
            name: Some(name),
            operator,
            key,
            writer: None,
            retention: None,
            expected_bytes,
            written_bytes: 0,
            digest: Sha256::new(),
            sha256: None,
            finished: false,
            _temporary: temporary,
        })
    }

    pub fn operator(&self) -> &Operator {
        &self.operator
    }
    pub fn key(&self) -> &str {
        &self.key
    }
    pub fn size(&self) -> u64 {
        self.written_bytes
    }
    pub fn sha256(&self) -> Option<&str> {
        self.sha256.as_deref()
    }

    pub(crate) fn resource_retention(&self) -> Option<Arc<dyn Send + Sync>> {
        self.retention.clone()
    }

    /// A newly created inode already represents an empty completed file. No
    /// data write is needed, but install_named still explicitly syncs it.
    pub(crate) fn empty_in_directory(directory: File) -> Result<Self> {
        let mut stage = Self::in_directory(directory, 0, None)?;
        stage.sha256 = Some(format!("{:x}", Sha256::digest([])));
        stage.finished = true;
        Ok(stage)
    }

    /// Durable namespace boundary for immutable managed files. A create-only
    /// link is followed by removal of its private staging name. Managed-file
    /// recovery can finish that removal after a crash between the operations.
    /// An ambiguous fsync result never causes deletion of the destination.
    pub(crate) fn install_named(mut self, parent: &File, leaf: &str, replace: bool) -> Result<()> {
        if !self.finished {
            return Err(CoreError::Config("staging file is not complete".into()));
        }
        let name = self.name.as_deref().ok_or_else(invalid_path)?;
        // Includes zero-byte stages, which never open an OpenDAL writer.
        self.file.sync_all()?;
        let directory = self.directory.try_clone()?;
        let name = name.to_owned();
        // Keep resources and any temporary directory until the namespace
        // operation settles, even after closing the staging inode below.
        let _retention = self.retention.clone();
        let _temporary = self._temporary.take();
        platform::validate_staging_file(&directory, &name, &self.file)?;
        self.name = None;
        // An NFS unlink of an open staging dentry is a .nfs sillyrename, which
        // can retain the second link after the call returns. Close our source
        // before the destination becomes visible, including to another
        // verifier that could recover the link before this publisher unlinks.
        // Private random stage names are never reused. Concurrent terminal
        // cleanup can remove this name, but cannot replace its contents.
        drop(self);
        let installed = platform::install_closed_stage(&directory, &name, parent, leaf, replace);
        let cleanup = if !replace || installed.is_err() {
            match platform::unlink(&directory, &name) {
                Ok(()) => Ok(()),
                // A concurrent verifier can finish this exact stage removal.
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error),
            }
        } else {
            Ok(())
        };
        installed?;
        cleanup?;
        parent.sync_all()?;
        directory.sync_all()?;
        Ok(())
    }

    /// Resource ownership only. Idle grants retain their quota, and active
    /// operations additionally retain their bounded request permits.
    pub fn set_resource_retention(&mut self, retention: Option<Arc<dyn Send + Sync>>) {
        self.retention = retention;
    }

    pub fn reader_with_retention(
        &self,
        offset: u64,
        end: u64,
        retention: Option<Arc<dyn Send + Sync>>,
    ) -> Result<PinnedReader> {
        PinnedReader::new(
            self.file.clone(),
            offset,
            end,
            Some(Arc::new((self.retention.clone(), retention))),
        )
    }

    pub async fn write_chunk(&mut self, bytes: &[u8]) -> Result<()> {
        if self.finished
            || self.written_bytes.saturating_add(bytes.len() as u64) > self.expected_bytes
        {
            return Err(CoreError::Config("staging byte limit exceeded".into()));
        }
        if self.writer.is_none() {
            self.writer = Some(StageWriter::new(
                self.operator.clone(),
                self.key.clone(),
                self.file.clone(),
                self.retention.clone(),
            )?);
        }
        // OpenDAL's FS writer writes bounded chunks to the pinned staging file.
        for chunk in bytes.chunks(STREAM_BUFFER_BYTES) {
            self.writer
                .as_mut()
                .expect("writer initialized")
                .write(chunk.to_vec())
                .await?;
            self.digest.update(chunk);
            self.written_bytes += chunk.len() as u64;
        }
        Ok(())
    }

    pub async fn finish(&mut self, expected_sha256: Option<&str>) -> Result<()> {
        if self.finished || self.written_bytes != self.expected_bytes {
            return Err(CoreError::Config("staging size mismatch".into()));
        }
        let digest = format!("{:x}", self.digest.clone().finalize());
        if expected_sha256.is_some_and(|expected| expected != digest) {
            return Err(CoreError::Config("staging checksum mismatch".into()));
        }
        if let Some(writer) = self.writer.take() {
            writer.close().await?;
        }
        let metadata = descriptor_metadata(
            self.operator.clone(),
            self.key.clone(),
            self.file.clone(),
            self.retention.clone(),
        )
        .await?;
        if metadata.content_length() != self.expected_bytes {
            return Err(CoreError::Config("staging size mismatch".into()));
        }
        self.sha256 = Some(digest);
        self.finished = true;
        Ok(())
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        // The only unlink target is our random file in a held private stage
        // directory. Never delete a destination after an ambiguous write.
        if let Some(name) = &self.name {
            let _ = platform::unlink(&self.directory, name);
        }
    }
}

/// Copy a verified private stage through OpenDAL's conditional writer. Reject
/// a backend lacking atomic create-only support before opening any writer.
pub async fn publish_stage(stage: &StagedFile, destination: &Operator, path: &str) -> Result<()> {
    publish_stage_checked(stage, destination, path, None, None, || Ok(())).await
}

/// Opaque request resources are held through asynchronous cancellation cleanup.
/// This contains no identity or authorization. The caller still checks those
/// explicitly before every write and commit.
pub struct PublishCleanup {
    pub retention: Option<Arc<dyn Send + Sync>>,
    pub failed: Arc<AtomicBool>,
}

struct AbortOnDrop {
    writer: Option<opendal::Writer>,
    cleanup: Option<PublishCleanup>,
}

impl AbortOnDrop {
    fn writer(&mut self) -> &mut opendal::Writer {
        self.writer.as_mut().expect("active writer")
    }
    fn disarm(&mut self) {
        self.writer.take();
        self.cleanup.take();
    }
    async fn abort(&mut self) -> bool {
        let result =
            tokio::time::timeout(std::time::Duration::from_secs(5), self.writer().abort()).await;
        let success = matches!(result, Ok(Ok(())));
        if !success {
            if let Some(cleanup) = &self.cleanup {
                cleanup.failed.store(true, Ordering::Release);
            }
        }
        self.disarm();
        success
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        let Some(mut writer) = self.writer.take() else {
            return;
        };
        let cleanup = self.cleanup.take();
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(async move {
                    let success = matches!(
                        tokio::time::timeout(std::time::Duration::from_secs(5), writer.abort())
                            .await,
                        Ok(Ok(()))
                    );
                    if !success {
                        if let Some(cleanup) = &cleanup {
                            cleanup.failed.store(true, Ordering::Release);
                        }
                    }
                    // Dropping cleanup after abort releases staging quota and
                    // request permits. Never delete an ambiguous destination.
                    drop(cleanup);
                });
            }
            Err(_) => {
                if let Some(cleanup) = cleanup {
                    cleanup.failed.store(true, Ordering::Release);
                }
            }
        }
    }
}

pub async fn publish_stage_checked<F>(
    stage: &StagedFile,
    destination: &Operator,
    path: &str,
    content_type: Option<&str>,
    cleanup: Option<PublishCleanup>,
    check: F,
) -> Result<()>
where
    F: Fn() -> Result<()>,
{
    if !stage.finished || !destination.info().capability().write_with_if_not_exists() {
        return Err(CoreError::Config(
            "safe create-only writes are unsupported".into(),
        ));
    }
    crate::operations::validate_write_options(destination, false, content_type, false)?;
    check()?;
    let mut reader = stage.reader_with_retention(
        0,
        stage.written_bytes,
        cleanup
            .as_ref()
            .and_then(|cleanup| cleanup.retention.clone()),
    )?;
    let request = destination.writer_with(path).if_not_exists(true);
    let request = match content_type {
        Some(value) => request.content_type(value),
        None => request,
    };
    let mut writer = AbortOnDrop {
        writer: Some(request.await?),
        cleanup,
    };
    let result = async {
        let mut digest = Sha256::new();
        let mut total = 0_u64;
        let mut buffer = vec![0_u8; STREAM_BUFFER_BYTES];
        loop {
            check()?;
            let count = reader.read(&mut buffer).await?;
            if count == 0 {
                break;
            }
            total = total.saturating_add(count as u64);
            if total > stage.written_bytes {
                return Err(CoreError::Config("staging changed".into()));
            }
            digest.update(&buffer[..count]);
            writer.writer().write(buffer[..count].to_vec()).await?;
        }
        if total != stage.written_bytes || Some(format!("{:x}", digest.finalize())) != stage.sha256
        {
            return Err(CoreError::Config("staging changed".into()));
        }
        check()?;
        writer.writer().close().await?;
        Ok(())
    }
    .await;
    if result.is_err() {
        if !writer.abort().await {
            return Err(CoreError::TransferCleanupRequired);
        }
    } else {
        writer.disarm();
    }
    result
}

fn descriptor_operator(file: &File) -> Result<(Operator, String)> {
    let key = platform::descriptor(file)?.to_string();
    let source = Source {
        id: "hosted-pinned".into(),
        name: "hosted-pinned".into(),
        kind: SourceKind::Local,
        root: "/proc/self/fd".into(),
        config: serde_json::json!({"root":"/proc/self/fd"}),
    };
    Ok((crate::registry::build_operator(&source)?, key))
}

#[cfg(target_os = "linux")]
pub(crate) mod platform {
    use super::*;
    use std::ffi::{CStr, CString};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::fs::MetadataExt;

    fn name(value: &str) -> io::Result<CString> {
        if value.is_empty() || value.contains('/') || matches!(value, "." | "..") {
            return Err(invalid_path());
        }
        CString::new(value).map_err(|_| invalid_path())
    }
    fn opened(fd: libc::c_int) -> io::Result<File> {
        if fd < 0 {
            Err(io::Error::last_os_error())
        } else {
            // SAFETY: this fd was just returned by open/openat and is uniquely owned.
            Ok(unsafe { File::from_raw_fd(fd) })
        }
    }
    pub fn descriptor(file: &File) -> io::Result<i32> {
        Ok(file.as_raw_fd())
    }
    /// Namespace decisions cannot use an NFS client's cached link counts or
    /// directory change attributes. Refresh the pinned inode, without looking
    /// up any caller-provided path. Refreshing a directory also invalidates its
    /// stale LOOKUP results when another client changed that directory.
    fn synchronized_stat(file: &File, path: &CStr, flags: libc::c_int) -> io::Result<libc::statx> {
        let mut metadata = std::mem::MaybeUninit::<libc::statx>::uninit();
        // SAFETY: the fd stays alive, the path is NUL-terminated and
        // statx writes only to the correctly sized, writable output structure.
        let result = unsafe {
            libc::statx(
                file.as_raw_fd(),
                path.as_ptr(),
                flags | libc::AT_STATX_FORCE_SYNC,
                libc::STATX_BASIC_STATS,
                metadata.as_mut_ptr(),
            )
        };
        if result == 0 {
            // SAFETY: a successful statx initialized the entire output.
            Ok(unsafe { metadata.assume_init() })
        } else {
            Err(io::Error::last_os_error())
        }
    }
    pub fn refresh_metadata(file: &File) -> io::Result<()> {
        synchronized_stat(file, c"", libc::AT_EMPTY_PATH).map(|_| ())
    }
    pub fn open_root(path: &Path) -> io::Result<File> {
        if !path.is_absolute() {
            return Err(invalid_path());
        }
        // SAFETY: NUL-terminated static path, valid flags, returned fd is owned.
        let mut current = opened(unsafe {
            libc::open(
                c"/".as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        })?;
        for component in path.components() {
            match component {
                std::path::Component::RootDir => {}
                std::path::Component::Normal(segment) => {
                    current = open_directory(
                        &current,
                        segment.to_str().ok_or_else(invalid_path)?,
                        false,
                    )?;
                }
                _ => return Err(invalid_path()),
            }
        }
        Ok(current)
    }
    pub fn open_directory(parent: &File, segment: &str, create: bool) -> io::Result<File> {
        refresh_metadata(parent)?;
        let segment = name(segment)?;
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: descriptor and CString live throughout the syscall.
        let first = unsafe { libc::openat(parent.as_raw_fd(), segment.as_ptr(), flags) };
        if first >= 0 {
            return opened(first);
        }
        let error = io::Error::last_os_error();
        if !create || error.kind() != io::ErrorKind::NotFound {
            return Err(error);
        }
        // SAFETY: fd-relative mkdir, restrictive mode, no byte access.
        if unsafe { libc::mkdirat(parent.as_raw_fd(), segment.as_ptr(), 0o700) } != 0
            && io::Error::last_os_error().kind() != io::ErrorKind::AlreadyExists
        {
            return Err(io::Error::last_os_error());
        }
        refresh_metadata(parent)?;
        // SAFETY: reopening with O_NOFOLLOW rejects a concurrent symlink swap.
        opened(unsafe { libc::openat(parent.as_raw_fd(), segment.as_ptr(), flags) })
    }
    pub fn require_private_directory(file: &File) -> io::Result<()> {
        refresh_metadata(file)?;
        let metadata = file.metadata()?;
        // SAFETY: geteuid has no parameters or ownership effects.
        if !metadata.is_dir()
            || metadata.mode() & 0o077 != 0
            || metadata.uid() != unsafe { libc::geteuid() }
        {
            return Err(invalid_path());
        }
        Ok(())
    }
    pub fn open_entry(parent: &File, segment: &str) -> io::Result<(File, bool)> {
        open_entry_with_links(parent, segment, false)
    }
    fn open_entry_with_links(
        parent: &File,
        segment: &str,
        managed_link: bool,
    ) -> io::Result<(File, bool)> {
        refresh_metadata(parent)?;
        let segment = name(segment)?;
        // O_PATH does not open FIFOs or devices for I/O. Inspect the pinned
        // inode before obtaining a readable descriptor through procfs.
        // SAFETY: fd and name are valid and returned fd is uniquely owned.
        let pinned = opened(unsafe {
            libc::openat(
                parent.as_raw_fd(),
                segment.as_ptr(),
                libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        })?;
        refresh_metadata(&pinned)?;
        let metadata = pinned.metadata()?;
        let is_dir = metadata.is_dir();
        if !is_dir
            && (!metadata.is_file()
                || !(metadata.nlink() == 1 || (managed_link && metadata.nlink() == 2)))
        {
            return Err(invalid_path());
        }
        let proc_path = CString::new(format!("/proc/self/fd/{}", pinned.as_raw_fd()))
            .map_err(|_| invalid_path())?;
        let flags = libc::O_RDONLY | libc::O_CLOEXEC | if is_dir { libc::O_DIRECTORY } else { 0 };
        // SAFETY: procfs opens exactly the live pinned descriptor. It cannot
        // resolve a caller-controlled symlink because O_PATH already pinned it.
        let file = opened(unsafe { libc::open(proc_path.as_ptr(), flags) })?;
        Ok((file, is_dir))
    }
    pub fn open_regular(parent: &File, segment: &str) -> io::Result<File> {
        let (file, is_dir) = open_entry(parent, segment)?;
        if is_dir {
            return Err(invalid_path());
        }
        Ok(file)
    }
    /// This does not authorize a two-link inode for byte reads. The managed
    /// provider must prove and retire its exact private per-key stage first.
    pub fn open_managed_regular(parent: &File, segment: &str) -> io::Result<File> {
        let (file, is_dir) = open_entry_with_links(parent, segment, true)?;
        if is_dir {
            return Err(invalid_path());
        }
        Ok(file)
    }
    /// Prove the exact second link without opening its staging dentry. An
    /// open proof handle could make another verifier's unlink a sillyrename.
    pub fn stage_link_matches(parent: &File, value: &str, file: &File) -> io::Result<bool> {
        refresh_metadata(parent)?;
        let value = name(value)?;
        let candidate = synchronized_stat(parent, &value, libc::AT_SYMLINK_NOFOLLOW)?;
        let pinned = synchronized_stat(file, c"", libc::AT_EMPTY_PATH)?;
        Ok(
            u32::from(candidate.stx_mode) & libc::S_IFMT == libc::S_IFREG
                && u32::from(pinned.stx_mode) & libc::S_IFMT == libc::S_IFREG
                && candidate.stx_nlink == 2
                && pinned.stx_nlink == 2
                && candidate.stx_dev_major == pinned.stx_dev_major
                && candidate.stx_dev_minor == pinned.stx_dev_minor
                && candidate.stx_ino == pinned.stx_ino,
        )
    }
    pub fn link_count(file: &File) -> io::Result<u64> {
        refresh_metadata(file)?;
        Ok(file.metadata()?.nlink())
    }
    pub fn identity(file: &File) -> io::Result<FileIdentity> {
        refresh_metadata(file)?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.nlink() != 1 {
            return Err(invalid_path());
        }
        Ok(FileIdentity {
            device: meta.dev(),
            inode: meta.ino(),
            size: meta.len(),
            modified_seconds: meta.mtime(),
            modified_nanos: meta.mtime_nsec(),
            changed_seconds: meta.ctime(),
            changed_nanos: meta.ctime_nsec(),
        })
    }
    pub fn create_file(parent: &File, value: &str) -> io::Result<File> {
        let value = name(value)?;
        let flags =
            libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: unique file, restrictive mode, valid descriptor and CString.
        opened(unsafe {
            libc::openat(
                parent.as_raw_fd(),
                value.as_ptr(),
                flags,
                0o600 as libc::c_int,
            )
        })
    }
    pub fn lock_and_cleanup(directory: &File) -> io::Result<File> {
        use fs2::FileExt;
        let lock_name = c"instance.lock";
        // SAFETY: private directory, fixed single component, no symlink follow.
        let lease = opened(unsafe {
            libc::openat(
                directory.as_raw_fd(),
                lock_name.as_ptr(),
                libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_int,
            )
        })?;
        let metadata = lease.metadata()?;
        // SAFETY: geteuid has no ownership effects.
        if !metadata.is_file()
            || metadata.nlink() != 1
            || metadata.mode() & 0o077 != 0
            || metadata.uid() != unsafe { libc::geteuid() }
        {
            return Err(invalid_path());
        }
        lease.try_lock_exclusive()?;
        // Only metadata cleanup of our private staging namespace. A second
        // process cannot clean a live writer because it cannot acquire lease.
        for entry in std::fs::read_dir(format!("/proc/self/fd/{}", directory.as_raw_fd()))? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_str().ok_or_else(invalid_path)?;
            if name == "instance.lock" {
                continue;
            }
            let id = uuid::Uuid::parse_str(name).map_err(|_| invalid_path())?;
            if id.get_version() != Some(uuid::Version::Random) || id.to_string() != name {
                return Err(invalid_path());
            }
            let _file = open_regular(directory, name)?;
            unlink(directory, name)?;
        }
        Ok(lease)
    }
    pub fn unlink(parent: &File, value: &str) -> io::Result<()> {
        let value = name(value)?;
        // SAFETY: private staging directory and server-generated component.
        if unsafe { libc::unlinkat(parent.as_raw_fd(), value.as_ptr(), 0) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
    pub fn publish(
        stage: &File,
        value: &str,
        file: &File,
        parent: &File,
        leaf: &str,
    ) -> io::Result<()> {
        validate_staging_file(stage, value, file)?;
        link_entry(stage, value, parent, leaf)
    }

    pub fn validate_staging_file(stage: &File, value: &str, file: &File) -> io::Result<()> {
        // The private random name is never reused. Terminal cleanup may
        // remove it after validation, causing installation to fail safely.
        let (named, directory) = open_entry(stage, value)?;
        if directory || identity(&named)? != identity(file)? {
            return Err(invalid_path());
        }
        Ok(())
    }

    fn link_entry(stage: &File, value: &str, parent: &File, leaf: &str) -> io::Result<()> {
        let value = name(value)?;
        let leaf = name(leaf)?;
        // SAFETY: two pinned directories, valid names. flags=0 never follows
        // source symlinks, and linkat never replaces a destination entry.
        if unsafe {
            libc::linkat(
                stage.as_raw_fd(),
                value.as_ptr(),
                parent.as_raw_fd(),
                leaf.as_ptr(),
                0,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Only namespace operations bypass OpenDAL: its ordinary FS rename does
    /// not combine descriptor confinement with atomic no-replace semantics.
    /// The caller validated and closed the completed source before making the
    /// destination visible. No actor is permitted to reuse a private stage name.
    pub fn install_closed_stage(
        stage: &File,
        value: &str,
        parent: &File,
        leaf: &str,
        replace: bool,
    ) -> io::Result<()> {
        if !replace {
            // NFS does not implement RENAME_NOREPLACE. linkat supplies the same
            // atomic create-only destination decision without a lock lease.
            return link_entry(stage, value, parent, leaf);
        }
        let value = name(value)?;
        let leaf = name(leaf)?;
        // SAFETY: both directories are pinned and the single-component names
        // remain valid. The private source name was validated before its
        // completed descriptor was closed and is never reused.
        let result = unsafe {
            libc::renameat(
                stage.as_raw_fd(),
                value.as_ptr(),
                parent.as_raw_fd(),
                leaf.as_ptr(),
            )
        };
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) mod platform {
    use super::*;
    fn unsupported<T>() -> io::Result<T> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "hosted descriptor confinement requires Linux",
        ))
    }
    pub fn descriptor(_: &File) -> io::Result<i32> {
        unsupported()
    }
    pub fn refresh_metadata(_: &File) -> io::Result<()> {
        unsupported()
    }
    pub fn open_root(_: &Path) -> io::Result<File> {
        unsupported()
    }
    pub fn open_directory(_: &File, _: &str, _: bool) -> io::Result<File> {
        unsupported()
    }
    pub fn require_private_directory(_: &File) -> io::Result<()> {
        unsupported()
    }
    pub fn open_entry(_: &File, _: &str) -> io::Result<(File, bool)> {
        unsupported()
    }
    pub fn open_regular(_: &File, _: &str) -> io::Result<File> {
        unsupported()
    }
    pub fn open_managed_regular(_: &File, _: &str) -> io::Result<File> {
        unsupported()
    }
    pub fn stage_link_matches(_: &File, _: &str, _: &File) -> io::Result<bool> {
        unsupported()
    }
    pub fn link_count(_: &File) -> io::Result<u64> {
        unsupported()
    }
    pub fn identity(_: &File) -> io::Result<FileIdentity> {
        unsupported()
    }
    pub fn create_file(_: &File, _: &str) -> io::Result<File> {
        unsupported()
    }
    pub fn lock_and_cleanup(_: &File) -> io::Result<File> {
        unsupported()
    }
    pub fn unlink(_: &File, _: &str) -> io::Result<()> {
        unsupported()
    }
    pub fn publish(_: &File, _: &str, _: &File, _: &File, _: &str) -> io::Result<()> {
        unsupported()
    }
    pub fn validate_staging_file(_: &File, _: &str, _: &File) -> io::Result<()> {
        unsupported()
    }
    pub fn install_closed_stage(_: &File, _: &str, _: &File, _: &str, _: bool) -> io::Result<()> {
        unsupported()
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[tokio::test]
    async fn pinned_descriptor_survives_rename_and_rejects_symlinks_and_hardlinks() {
        let temporary = tempfile::tempdir().unwrap();
        let root_path = temporary.path().join("root");
        std::fs::create_dir(&root_path).unwrap();
        std::fs::create_dir(root_path.join("alice")).unwrap();
        std::fs::write(root_path.join("alice/report.bin"), b"alice bytes").unwrap();
        std::fs::write(temporary.path().join("outside.bin"), b"outside secret").unwrap();
        let root = ConfinedRoot::open(&root_path).unwrap();
        let pinned = root.pin_file("alice/report.bin").unwrap();
        std::fs::rename(root_path.join("alice"), root_path.join("old-alice")).unwrap();
        symlink(temporary.path(), root_path.join("alice")).unwrap();
        assert!(root.pin_file("alice/outside.bin").is_err());
        let bytes = pinned.operator().read(pinned.key()).await.unwrap().to_vec();
        assert_eq!(bytes, b"alice bytes");
        symlink(
            temporary.path().join("outside.bin"),
            root_path.join("link.bin"),
        )
        .unwrap();
        assert!(root.pin_file("link.bin").is_err());
        std::fs::hard_link(
            temporary.path().join("outside.bin"),
            root_path.join("hard.bin"),
        )
        .unwrap();
        assert!(root.pin_file("hard.bin").is_err());
        let (entries, _) = root.list_page("", 0, 100).await.unwrap();
        assert!(entries.iter().all(|entry| !matches!(
            entry.name.as_str(),
            "alice" | "link.bin" | "hard.bin" | STAGING_SEGMENT
        )));
    }

    #[tokio::test]
    async fn concurrent_pinned_ranges_survive_unlink_before_first_read() {
        let temporary = tempfile::tempdir().unwrap();
        let root = ConfinedRoot::open(temporary.path()).unwrap();
        let path = temporary.path().join("content.bin");
        let bytes: Vec<u8> = (0..STREAM_BUFFER_BYTES * 3 + 29)
            .map(|offset| (offset % 251) as u8)
            .collect();
        std::fs::write(&path, &bytes).unwrap();
        let pinned = root.pin_file("content.bin").unwrap();
        let left_range = 13..STREAM_BUFFER_BYTES * 2 + 17;
        let right_range = STREAM_BUFFER_BYTES - 3..bytes.len() - 7;
        let mut left = pinned
            .reader_with_retention(left_range.start as u64, left_range.end as u64, None)
            .unwrap();
        let mut right = pinned
            .reader_with_retention(right_range.start as u64, right_range.end as u64, None)
            .unwrap();
        // Neither reader has fetched a byte. Their shared descriptor must
        // survive removal, and positioned reads must not share a seek cursor.
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, b"replacement must never be read").unwrap();
        drop(pinned);
        let mut left_bytes = Vec::new();
        let mut right_bytes = Vec::new();
        let (left_result, right_result) = tokio::join!(
            left.read_to_end(&mut left_bytes),
            right.read_to_end(&mut right_bytes)
        );
        left_result.unwrap();
        right_result.unwrap();
        assert_eq!(left_bytes, bytes[left_range]);
        assert_eq!(right_bytes, bytes[right_range]);
    }

    #[tokio::test]
    async fn terminal_and_cancelled_readers_drop_descriptor_before_request_lease() {
        struct Lease {
            file: std::sync::Weak<File>,
            closed_first: Arc<AtomicBool>,
            _permit: tokio::sync::OwnedSemaphorePermit,
        }

        impl Drop for Lease {
            fn drop(&mut self) {
                self.closed_first
                    .store(self.file.upgrade().is_none(), Ordering::Release);
            }
        }

        for outcome in ["complete", "range_error", "empty", "cancel_idle"] {
            let temporary = tempfile::NamedTempFile::new().unwrap();
            std::fs::write(temporary.path(), b"abc").unwrap();
            let file = Arc::new(File::open(temporary.path()).unwrap());
            let closed_first = Arc::new(AtomicBool::new(false));
            let capacity = Arc::new(tokio::sync::Semaphore::new(1));
            let lease = Arc::new(Lease {
                file: Arc::downgrade(&file),
                closed_first: closed_first.clone(),
                _permit: capacity.clone().acquire_owned().await.unwrap(),
            });
            let end = match outcome {
                "range_error" => 4,
                "empty" => 0,
                _ => 3,
            };
            let mut reader = PinnedReader::new(file, 0, end, Some(lease)).unwrap();
            if outcome == "cancel_idle" {
                drop(reader);
            } else {
                let mut bytes = Vec::new();
                let result = reader.read_to_end(&mut bytes).await;
                if outcome == "range_error" {
                    assert!(
                        result.is_err(),
                        "short reads must not satisfy an exact range"
                    );
                } else {
                    result.unwrap();
                    assert_eq!(bytes, if outcome == "empty" { &b""[..] } else { b"abc" });
                }
                // Keep the terminal reader alive until the lease is released.
                let returned =
                    tokio::time::timeout(std::time::Duration::from_secs(2), capacity.acquire())
                        .await
                        .unwrap()
                        .unwrap();
                assert!(closed_first.load(Ordering::Acquire), "{outcome}");
                drop(returned);
                continue;
            }
            let _returned =
                tokio::time::timeout(std::time::Duration::from_secs(2), capacity.acquire())
                    .await
                    .unwrap()
                    .unwrap();
            assert!(closed_first.load(Ordering::Acquire), "{outcome}");
        }
    }

    #[tokio::test]
    async fn staged_binary_commit_is_exact_create_only_and_cleanup_is_private() {
        let temporary = tempfile::tempdir().unwrap();
        let root = ConfinedRoot::open(temporary.path()).unwrap();
        root.ensure_directory("alice/nested").unwrap();
        let bytes = [0, 255, 128, 1, 13, 10, 0];
        let mut stage = root.new_stage(bytes.len() as u64).unwrap();
        stage.write_chunk(&bytes[..3]).await.unwrap();
        stage.write_chunk(&bytes[3..]).await.unwrap();
        stage.finish(None).await.unwrap();
        root.publish(&mut stage, "alice/nested/report.bin").unwrap();
        assert_eq!(
            std::fs::read(temporary.path().join("alice/nested/report.bin")).unwrap(),
            bytes
        );
        let mut collision = root.new_stage(3).unwrap();
        collision.write_chunk(b"bad").await.unwrap();
        collision.finish(None).await.unwrap();
        let error = root
            .publish(&mut collision, "alice/nested/report.bin")
            .unwrap_err();
        assert!(matches!(error,CoreError::Io(error) if error.kind()==io::ErrorKind::AlreadyExists));
        drop(collision);
        assert_eq!(
            std::fs::read(temporary.path().join("alice/nested/report.bin")).unwrap(),
            bytes
        );
        let stage_names = std::fs::read_dir(temporary.path().join(STAGING_SEGMENT))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        assert_eq!(stage_names, vec![std::ffi::OsString::from("instance.lock")]);
    }

    #[tokio::test]
    async fn listing_denied_child_never_opens_it_for_metadata() {
        use std::ffi::CString;
        use std::io::Read;
        use std::os::fd::{AsRawFd, FromRawFd};
        use std::os::unix::ffi::OsStrExt;

        let temporary = tempfile::tempdir().unwrap();
        let root = ConfinedRoot::open(temporary.path()).unwrap();
        std::fs::write(temporary.path().join("allowed.bin"), b"allowed").unwrap();
        let denied_path = temporary.path().join("denied.bin");
        std::fs::write(&denied_path, b"denied metadata").unwrap();
        // IN_OPEN detects the readable descriptor needed by the OpenDAL stat
        // probe. The ordinary listing below verifies this watch is effective.
        // SAFETY: supported initialization flags, returned descriptor is owned.
        let descriptor = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        assert!(descriptor >= 0);
        // SAFETY: inotify_init1 returned this newly owned descriptor.
        let mut events = unsafe { File::from_raw_fd(descriptor) };
        let denied = CString::new(denied_path.as_os_str().as_bytes()).unwrap();
        // SAFETY: valid inotify fd, NUL-terminated path, supported event mask.
        assert!(
            unsafe { libc::inotify_add_watch(events.as_raw_fd(), denied.as_ptr(), libc::IN_OPEN) }
                >= 0
        );
        let (entries, next) = root
            .list_page_with_filter("", 0, 100, |path| path != "denied.bin")
            .await
            .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "allowed.bin");
        assert!(next.is_none());
        let mut buffer = [0_u8; 1024];
        assert_eq!(
            events.read(&mut buffer).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        root.list_page("", 0, 100).await.unwrap();
        assert!(events.read(&mut buffer).unwrap() > 0);
    }

    #[tokio::test]
    async fn sparse_listing_pages_beyond_ten_thousand_without_opening_denied_children() {
        use std::ffi::CString;
        use std::io::Read;
        use std::os::fd::{AsRawFd, FromRawFd};
        use std::os::unix::ffi::OsStrExt;

        let temporary = tempfile::tempdir().unwrap();
        let root = ConfinedRoot::open(temporary.path()).unwrap();
        for index in 0..10_016 {
            File::create(temporary.path().join(format!("entry-{index}.bin"))).unwrap();
        }
        // Native directory order is not sorted. Pick actual late entries from
        // this unchanged directory so both the sparse first page and resumed
        // pages must cross the former scan ceiling on every filesystem.
        let tail = std::fs::read_dir(temporary.path())
            .unwrap()
            .skip(10_000)
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name != STAGING_SEGMENT)
            .take(4)
            .collect::<Vec<_>>();
        assert_eq!(tail.len(), 4);
        let allowed = &tail[1..];
        let denied_path = temporary.path().join(&tail[0]);
        // A rejected child beyond the former ceiling must not be opened for
        // metadata, just as with a small directory.
        // SAFETY: supported flags, returned descriptor is newly owned.
        let descriptor = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        assert!(descriptor >= 0);
        // SAFETY: inotify_init1 returned this newly owned descriptor.
        let mut events = unsafe { File::from_raw_fd(descriptor) };
        let denied = CString::new(denied_path.as_os_str().as_bytes()).unwrap();
        // SAFETY: valid inotify fd, NUL-terminated path, supported event mask.
        assert!(
            unsafe { libc::inotify_add_watch(events.as_raw_fd(), denied.as_ptr(), libc::IN_OPEN) }
                >= 0
        );
        let mut offset = 0;
        let mut paths = Vec::new();
        loop {
            let (page, next) = root
                .list_page_with_filter("", offset, 1, |path| {
                    allowed.iter().any(|name| name == path)
                })
                .await
                .unwrap();
            assert_eq!(page.len(), 1);
            paths.push(page[0].path.clone());
            if let Some(next) = next {
                assert!(next > offset && next > 10_000);
                offset = next;
            } else {
                break;
            }
        }
        assert_eq!(paths.as_slice(), allowed);
        let mut buffer = [0_u8; 1024];
        assert_eq!(
            events.read(&mut buffer).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        drop(File::open(&denied_path).unwrap());
        assert!(events.read(&mut buffer).unwrap() > 0);
    }

    #[tokio::test]
    async fn unlinked_snapshot_is_readable_and_hash_mismatch_never_publishes() {
        let mut stage = StagedFile::temporary(4).unwrap();
        stage.write_chunk(&[1, 2, 3, 4]).await.unwrap();
        stage.finish(None).await.unwrap();
        assert_eq!(
            stage.operator().read(stage.key()).await.unwrap().to_vec(),
            [1, 2, 3, 4]
        );
        let temporary = tempfile::tempdir().unwrap();
        let root = ConfinedRoot::open(temporary.path()).unwrap();
        let mut invalid = root.new_stage(4).unwrap();
        invalid.write_chunk(&[1, 2, 3, 4]).await.unwrap();
        assert!(invalid.finish(Some(&"0".repeat(64))).await.is_err());
        assert!(root.publish(&mut invalid, "output.bin").is_err());
        assert!(!temporary.path().join("output.bin").exists());
    }

    #[test]
    fn exclusive_root_lease_reaps_only_our_orphans_and_refuses_unknown_files() {
        let temporary = tempfile::tempdir().unwrap();
        let root = ConfinedRoot::open(temporary.path()).unwrap();
        assert!(ConfinedRoot::open(temporary.path()).is_err());
        let orphan = temporary
            .path()
            .join(STAGING_SEGMENT)
            .join(uuid::Uuid::new_v4().to_string());
        std::fs::write(&orphan, b"orphaned transfer").unwrap();
        drop(root);
        let root = ConfinedRoot::open(temporary.path()).unwrap();
        assert!(!orphan.exists());
        let unknown = temporary.path().join(STAGING_SEGMENT).join("do-not-delete");
        std::fs::write(&unknown, b"unknown file").unwrap();
        drop(root);
        assert!(ConfinedRoot::open(temporary.path()).is_err());
        assert!(unknown.exists());
    }

    #[test]
    fn canonical_paths_reject_ambiguous_encoding_but_preserve_unicode() {
        for path in [
            "../alice",
            "alice/../bob",
            "alice//x",
            "alice/%2e%2e/x",
            "alice\\x",
            "alice/\0x",
            "alice/.infimount-hosted-staging/x",
        ] {
            assert!(validate_relative_path(path, false).is_err(), "{path:?}");
        }
        assert!(validate_relative_path("alice/报告.bin", false).is_ok());
    }

    #[derive(Debug, Default)]
    struct SlowWriteSignals {
        started: tokio::sync::Notify,
        release_write: tokio::sync::Notify,
        closed: tokio::sync::Notify,
        abort_started: tokio::sync::Notify,
        release_abort: tokio::sync::Notify,
        fail_abort: bool,
        stage_write: bool,
    }

    #[derive(Debug, Clone)]
    struct SlowWriteLayer(Arc<SlowWriteSignals>);
    impl opendal::raw::Layer for SlowWriteLayer {
        fn apply_service(&self, inner: opendal::raw::Servicer) -> opendal::raw::Servicer {
            Arc::new(SlowWriteService {
                inner,
                signals: self.0.clone(),
            })
        }
    }
    #[derive(Debug)]
    struct SlowWriteService {
        inner: opendal::raw::Servicer,
        signals: Arc<SlowWriteSignals>,
    }
    impl opendal::raw::Service for SlowWriteService {
        type Reader = opendal::raw::oio::Reader;
        type Writer = SlowWriter;
        type Lister = opendal::raw::oio::Lister;
        type Deleter = opendal::raw::oio::Deleter;
        type Copier = opendal::raw::oio::Copier;
        type Composer = opendal::raw::oio::Composer;
        fn info(&self) -> opendal::raw::ServiceInfo {
            self.inner.info()
        }
        fn capability(&self) -> opendal::Capability {
            self.inner.capability()
        }
        fn hints(&self) -> opendal::Hints {
            self.inner.hints()
        }
        async fn create_dir(
            &self,
            ctx: &opendal::OperationContext,
            path: &str,
            args: opendal::raw::OpCreateDir,
        ) -> opendal::Result<opendal::raw::RpCreateDir> {
            self.inner.create_dir(ctx, path, args).await
        }
        async fn stat(
            &self,
            ctx: &opendal::OperationContext,
            path: &str,
            args: opendal::raw::OpStat,
        ) -> opendal::Result<opendal::raw::RpStat> {
            self.inner.stat(ctx, path, args).await
        }
        fn read(
            &self,
            ctx: &opendal::OperationContext,
            path: &str,
            args: opendal::raw::OpRead,
        ) -> opendal::Result<Self::Reader> {
            self.inner.read(ctx, path, args)
        }
        fn write(
            &self,
            ctx: &opendal::OperationContext,
            path: &str,
            args: opendal::raw::OpWrite,
        ) -> opendal::Result<Self::Writer> {
            Ok(SlowWriter {
                inner: self.inner.write(ctx, path, args)?,
                signals: self.signals.clone(),
            })
        }
        fn delete(&self, ctx: &opendal::OperationContext) -> opendal::Result<Self::Deleter> {
            self.inner.delete(ctx)
        }
        fn list(
            &self,
            ctx: &opendal::OperationContext,
            path: &str,
            args: opendal::raw::OpList,
        ) -> opendal::Result<Self::Lister> {
            self.inner.list(ctx, path, args)
        }
        fn copy(
            &self,
            ctx: &opendal::OperationContext,
            from: &str,
            to: &str,
            args: opendal::raw::OpCopy,
        ) -> opendal::Result<Self::Copier> {
            self.inner.copy(ctx, from, to, args)
        }
        fn compose(
            &self,
            ctx: &opendal::OperationContext,
            to: &str,
            args: opendal::raw::OpCompose,
        ) -> opendal::Result<Self::Composer> {
            self.inner.compose(ctx, to, args)
        }
        async fn rename(
            &self,
            ctx: &opendal::OperationContext,
            from: &str,
            to: &str,
            args: opendal::raw::OpRename,
        ) -> opendal::Result<opendal::raw::RpRename> {
            self.inner.rename(ctx, from, to, args).await
        }
        async fn presign(
            &self,
            ctx: &opendal::OperationContext,
            path: &str,
            args: opendal::raw::OpPresign,
        ) -> opendal::Result<opendal::raw::RpPresign> {
            self.inner.presign(ctx, path, args).await
        }
    }
    struct SlowWriter {
        inner: opendal::raw::oio::Writer,
        signals: Arc<SlowWriteSignals>,
    }
    impl opendal::raw::oio::Write for SlowWriter {
        async fn write(&mut self, buffer: opendal::Buffer) -> opendal::Result<()> {
            if self.signals.stage_write {
                self.signals.started.notify_one();
                self.signals.release_write.notified().await;
                return self.inner.write(buffer).await;
            }
            self.inner.write(buffer).await?;
            self.signals.started.notify_one();
            futures::future::pending().await
        }
        async fn close(&mut self) -> opendal::Result<opendal::Metadata> {
            if self.signals.stage_write {
                let result = self.inner.close().await;
                self.signals.closed.notify_one();
                return result;
            }
            self.signals.started.notify_one();
            futures::future::pending().await
        }
        async fn abort(&mut self) -> opendal::Result<()> {
            self.signals.abort_started.notify_one();
            self.signals.release_abort.notified().await;
            self.inner.abort().await?;
            if self.signals.fail_abort {
                return Err(opendal::Error::new(
                    opendal::ErrorKind::Unexpected,
                    "synthetic abort failure",
                ));
            }
            Ok(())
        }
    }

    async fn cancellation_case(fail_abort: bool) {
        let mut stage = StagedFile::temporary(3).unwrap();
        stage.write_chunk(b"abc").await.unwrap();
        stage.finish(None).await.unwrap();
        let base = Operator::new(opendal::services::Memory::default()).unwrap();
        let signals = Arc::new(SlowWriteSignals {
            fail_abort,
            ..Default::default()
        });
        let destination = base.clone().layer(SlowWriteLayer(signals.clone()));
        let semaphore = Arc::new(tokio::sync::Semaphore::new(1));
        let lease = Arc::new(semaphore.clone().acquire_owned().await.unwrap());
        let weak = Arc::downgrade(&lease);
        let failed = Arc::new(AtomicBool::new(false));
        let cleanup = PublishCleanup {
            retention: Some(lease),
            failed: failed.clone(),
        };
        let task = tokio::spawn(async move {
            publish_stage_checked(
                &stage,
                &destination,
                "output.bin",
                None,
                Some(cleanup),
                || Ok(()),
            )
            .await
        });
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            signals.started.notified(),
        )
        .await
        .unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            signals.abort_started.notified(),
        )
        .await
        .unwrap();
        assert!(
            weak.upgrade().is_some(),
            "quota and request permits must remain held during abort"
        );
        assert_eq!(semaphore.available_permits(), 0);
        signals.release_abort.notify_one();
        // Arc's strong count reaches zero before its value's destructor
        // finishes. Wait for the actual permit release, not Weak::upgrade.
        let returned_permit =
            tokio::time::timeout(std::time::Duration::from_secs(2), semaphore.acquire())
                .await
                .unwrap()
                .unwrap();
        assert!(weak.upgrade().is_none());
        drop(returned_permit);
        assert_eq!(semaphore.available_permits(), 1);
        assert_eq!(failed.load(Ordering::Acquire), fail_abort);
        assert_eq!(
            base.stat("output.bin").await.unwrap_err().kind(),
            opendal::ErrorKind::NotFound
        );
    }

    #[tokio::test]
    async fn cancelled_conditional_write_aborts_and_retains_resources_until_cleanup() {
        cancellation_case(false).await;
    }

    #[tokio::test]
    async fn cancelled_staging_write_keeps_exact_descriptor_and_resources_until_close() {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::MetadataExt;

        let mut stage = StagedFile::temporary(3).unwrap();
        let descriptor = stage.file.as_raw_fd();
        let inode = stage.file.metadata().unwrap().ino();
        let signals = Arc::new(SlowWriteSignals {
            stage_write: true,
            ..Default::default()
        });
        stage.operator = stage
            .operator
            .clone()
            .layer(SlowWriteLayer(signals.clone()));
        let semaphore = Arc::new(tokio::sync::Semaphore::new(1));
        let lease = Arc::new(semaphore.clone().acquire_owned().await.unwrap());
        let weak = Arc::downgrade(&lease);
        stage.set_resource_retention(Some(lease));
        let task = tokio::spawn(async move { stage.write_chunk(b"abc").await });
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            signals.started.notified(),
        )
        .await
        .unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(weak.upgrade().is_some());
        assert_eq!(semaphore.available_permits(), 0);
        assert_eq!(
            std::fs::metadata(format!("/proc/self/fd/{descriptor}"))
                .unwrap()
                .ino(),
            inode
        );
        let another = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(another.path(), b"unrelated file").unwrap();
        assert_ne!(another.as_file().as_raw_fd(), descriptor);
        signals.release_write.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(2), signals.closed.notified())
            .await
            .unwrap();
        let returned_permit =
            tokio::time::timeout(std::time::Duration::from_secs(2), semaphore.acquire())
                .await
                .unwrap()
                .unwrap();
        assert!(weak.upgrade().is_none());
        drop(returned_permit);
        assert_eq!(semaphore.available_permits(), 1);
        assert_eq!(std::fs::read(another.path()).unwrap(), b"unrelated file");
    }
    #[tokio::test]
    async fn failed_cancellation_cleanup_marks_storage_unavailable() {
        cancellation_case(true).await;
    }

    async fn cancelled_descriptor_io_keeps_resources(metadata: bool) {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::MetadataExt;

        let mut stage = StagedFile::temporary(if metadata { 0 } else { 3 }).unwrap();
        if !metadata {
            stage.write_chunk(b"abc").await.unwrap();
            stage.finish(None).await.unwrap();
        }
        let descriptor = stage.file.as_raw_fd();
        let inode = stage.file.metadata().unwrap().ino();
        let semaphore = Arc::new(tokio::sync::Semaphore::new(1));
        let lease = Arc::new(semaphore.clone().acquire_owned().await.unwrap());
        let weak = Arc::downgrade(&lease);
        stage.set_resource_retention(Some(lease));

        // Occupy the real Tokio filesystem pool. A queued /proc/self/fd open
        // or stat must retain its exact descriptor even when its caller leaves.
        let mut releases = Vec::new();
        let mut workers = Vec::new();
        for _ in 0..2 {
            let (release, wait) = std::sync::mpsc::channel();
            let (started, ready) = tokio::sync::oneshot::channel();
            workers.push(tokio::task::spawn_blocking(move || {
                let _ = started.send(());
                let _ = wait.recv();
            }));
            releases.push(release);
            ready.await.unwrap();
        }
        let mut pending = Box::pin(async move {
            if metadata {
                stage.finish(None).await
            } else {
                let destination = Operator::new(opendal::services::Memory::default()).unwrap();
                publish_stage(&stage, &destination, "output.bin").await
            }
        });
        assert!(futures::poll!(pending.as_mut()).is_pending());
        drop(pending);
        let retained = weak.upgrade().is_some();
        let permits = semaphore.available_permits();
        let pinned_inode = std::fs::metadata(format!("/proc/self/fd/{descriptor}"))
            .ok()
            .map(|metadata| metadata.ino());
        // Always unblock workers before asserting so a deliberately failing
        // regression does not strand the runtime during shutdown.
        for release in releases {
            release.send(()).unwrap();
        }
        for worker in workers {
            worker.await.unwrap();
        }
        let returned_permit =
            tokio::time::timeout(std::time::Duration::from_secs(2), semaphore.acquire())
                .await
                .unwrap()
                .unwrap();
        assert!(weak.upgrade().is_none());
        drop(returned_permit);
        assert!(
            retained,
            "queued filesystem work released its resource lease"
        );
        assert_eq!(permits, 0);
        assert_eq!(pinned_inode, Some(inode));
        assert_eq!(semaphore.available_permits(), 1);
    }

    #[test]
    fn cancelled_descriptor_metadata_retains_exact_fd_and_capacity() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(2)
            .build()
            .unwrap()
            .block_on(cancelled_descriptor_io_keeps_resources(true));
    }

    #[test]
    fn cancelled_descriptor_read_retains_exact_fd_and_capacity() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(2)
            .build()
            .unwrap()
            .block_on(cancelled_descriptor_io_keeps_resources(false));
    }

    #[test]
    fn concurrent_descriptor_workers_progress_with_one_tokio_filesystem_thread() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let result = runtime.block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(3), async {
                let mut first = StagedFile::temporary(3).unwrap();
                let mut second = StagedFile::temporary(3).unwrap();
                let (left, right) =
                    tokio::join!(first.write_chunk(b"abc"), second.write_chunk(b"xyz"));
                left.unwrap();
                right.unwrap();
                let (left, right) = tokio::join!(first.finish(None), second.finish(None));
                left.unwrap();
                right.unwrap();
                let mut first_reader = first.reader_with_retention(0, 3, None).unwrap();
                let mut second_reader = second.reader_with_retention(0, 3, None).unwrap();
                let mut left = Vec::new();
                let mut right = Vec::new();
                let (first_read, second_read) = tokio::join!(
                    first_reader.read_to_end(&mut left),
                    second_reader.read_to_end(&mut right)
                );
                first_read.unwrap();
                second_read.unwrap();
                assert_eq!(left, b"abc");
                assert_eq!(right, b"xyz");
            })
            .await
        });
        // If a future regression reintroduces nested pool starvation, fail
        // promptly instead of hanging the entire test process during Drop.
        runtime.shutdown_timeout(std::time::Duration::from_millis(100));
        result.expect("descriptor owners must leave the Tokio filesystem worker available");
    }
}
