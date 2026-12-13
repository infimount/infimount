//! Durable immutable content in a service-owned Linux filesystem namespace.
//!
//! SQL owns logical paths, authorization, publication phases and quota. This
//! module owns only never-reused physical revision keys. File bytes pass through
//! OpenDAL. Descriptor-relative namespace operations add confinement, atomic
//! no-replace installation and directory durability that ordinary FS writers
//! cannot supply together.
//!
//! This root has no lifetime process lock and never sweeps staging at startup.
//! Independent service instances may open it. That does not qualify arbitrary
//! network filesystems: a deployment must test its actual filesystem semantics.

use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use futures::io::AsyncReadExt;
use sha2::{Digest, Sha256};

use crate::hosted_io::{
    platform, validate_relative_path, PinnedFile, StagedFile, STAGING_SEGMENT, STREAM_BUFFER_BYTES,
};
use crate::{CoreError, Result};

const REFERENCE_KIND: &str = "ifile1";
const TERMINAL_MARKER: &str = "terminal";

type Retention = Option<Arc<dyn Send + Sync>>;

/// A portable provider reference binds a never-reused key and its contents.
/// Host-specific device and inode numbers are deliberately not persisted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManagedFileRevision {
    pub size: u64,
    pub sha256: String,
    pub provider_ref: String,
}

#[derive(Clone)]
pub struct ManagedFileRoot {
    directory: Arc<File>,
    sweep: Arc<Mutex<SweepCursor>>,
}

impl ManagedFileRoot {
    /// Open an existing absolute directory through pinned, no-follow ancestors.
    /// The managed root must belong to the service UID and have mode 0700.
    /// Callers do not need an operating-system account for each application user.
    pub fn open(path: &Path) -> Result<Self> {
        let directory = platform::open_root(path)?;
        platform::require_private_directory(&directory)?;
        Ok(Self {
            directory: Arc::new(directory),
            sweep: Arc::new(Mutex::new(SweepCursor::default())),
        })
    }

    /// Readiness checks only the pinned root's metadata, never all revisions.
    pub async fn check(&self) -> Result<()> {
        self.check_with_retention(None).await
    }

    pub async fn check_with_retention(&self, retention: Retention) -> Result<()> {
        let root = self.clone();
        let pinned = namespace(retention.clone(), move || {
            platform::require_private_directory(&root.directory)?;
            PinnedFile::from_file(root.directory.try_clone()?)
        })
        .await?;
        if !pinned.metadata_with_retention(retention).await?.is_dir() {
            return Err(invalid("managed root is not a directory"));
        }
        Ok(())
    }

    fn directory(&self, relative: &str, create: bool) -> io::Result<File> {
        validate_relative_path(relative, true)?;
        let mut current = self.directory.try_clone()?;
        for segment in relative.split('/').filter(|segment| !segment.is_empty()) {
            let child = platform::open_directory(&current, segment, create)?;
            platform::require_private_directory(&child)?;
            if create {
                // Persist a new directory before accepting a revision beneath
                // it, including its entry in every ancestor we create or reuse.
                child.sync_all()?;
                current.sync_all()?;
            }
            current = child;
        }
        Ok(current)
    }

    pub fn ensure_directory(&self, relative: &str) -> Result<()> {
        self.directory(relative, true)?;
        Ok(())
    }

    /// Used only when binding a previously unmanaged prefix to an empty ledger.
    /// Private temporary names are not live revisions. Fences still count as
    /// entries, so a new ledger cannot silently reuse a retired namespace.
    pub async fn has_entries(&self, relative: &str) -> Result<bool> {
        self.has_entries_with_retention(relative, None).await
    }

    pub async fn has_entries_with_retention(
        &self,
        relative: &str,
        retention: Retention,
    ) -> Result<bool> {
        let root = self.clone();
        let relative = relative.to_owned();
        namespace(retention, move || {
            let directory = match root.directory(&relative, false) {
                Ok(directory) => directory,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(error) => return Err(error.into()),
            };
            for entry in directory_entries(&directory)? {
                if entry?.file_name() != STAGING_SEGMENT {
                    return Ok(true);
                }
            }
            Ok(false)
        })
        .await
    }

    fn parent(&self, key: &str, create: bool) -> Result<(File, String)> {
        validate_relative_path(key, false)?;
        let (parent, leaf) = key.rsplit_once('/').unwrap_or(("", key));
        Ok((self.directory(parent, create)?, leaf.to_owned()))
    }

    fn stage_directory(&self, parent: &File, key: &str) -> Result<File> {
        let staging = private_directory(parent, STAGING_SEGMENT)?;
        // The SQL terminal-key reconciler can reclaim only this key's orphaned
        // temporary files. Opening another root never cleans another writer.
        Ok(private_directory(&staging, &key_digest(key))?)
    }

    fn pin_unchecked(&self, key: &str, allow_terminal: bool) -> Result<PinnedFile> {
        let (parent, leaf) = self.parent(key, false)?;
        if !allow_terminal && self.key_is_terminal(&parent, key)? {
            return Err(conflict("managed revision is retired"));
        }
        let file = platform::open_managed_regular(&parent, &leaf)?;
        if platform::link_count(&file)? == 2 {
            self.recover_stage_link(&parent, key, &file)?;
            file.sync_all()?;
            let (durable_parent, _) = self.parent(key, true)?;
            durable_parent.sync_all()?;
        }
        // Never admit an arbitrary hardlinked file. A two-link inode is only
        // recoverable when the other link is proven inside its private key's
        // stage directory. No byte access occurs before that link is removed.
        platform::identity(&file)?;
        PinnedFile::from_file(file)
    }

    fn key_is_terminal(&self, parent: &File, key: &str) -> Result<bool> {
        let staging = match platform::open_directory(parent, STAGING_SEGMENT, false) {
            Ok(directory) => directory,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        platform::require_private_directory(&staging)?;
        let stages = match platform::open_directory(&staging, &key_digest(key), false) {
            Ok(directory) => directory,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        platform::require_private_directory(&stages)?;
        terminal_marker_exists(&stages)
    }

    fn recover_stage_link(&self, parent: &File, key: &str, file: &File) -> Result<()> {
        let staging = platform::open_directory(parent, STAGING_SEGMENT, false)
            .map_err(missing_stage_is_unproven_link)?;
        platform::require_private_directory(&staging)?;
        let stages = platform::open_directory(&staging, &key_digest(key), false)
            .map_err(missing_stage_is_unproven_link)?;
        platform::require_private_directory(&stages)?;
        for entry in directory_entries(&stages)? {
            if platform::link_count(file)? == 1 {
                break;
            }
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str().filter(|name| private_stage_name(name)) else {
                continue;
            };
            let matches = match platform::stage_link_matches(&stages, name, file) {
                Ok(matches) => matches,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                    ) =>
                {
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            if matches {
                match platform::unlink(&stages, name) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
        if platform::link_count(file)? != 1 {
            return Err(invalid("managed revision has an unproven hardlink"));
        }
        // Persist both sides of a crash-interrupted link installation before
        // handing a usable revision to recovery, a reader or the SQL ledger.
        stages.sync_all()?;
        staging.sync_all()?;
        parent.sync_all()?;
        Ok(())
    }

    /// Pin an immutable revision selected by the authoritative SQL record.
    /// A caller must reject terminal SQL phases before using this method.
    pub fn pin(&self, key: &str, provider_ref: &str) -> Result<PinnedFile> {
        validate_relative_path(key, false)?;
        let (expected_size, _) = parse_reference(key, provider_ref)?;
        let pinned = self.pin_unchecked(key, false)?;
        if pinned.identity()?.size != expected_size {
            return Err(conflict("managed revision changed"));
        }
        Ok(pinned)
    }

    /// Hash a pinned revision for recovery. No caller-controlled pathname is
    /// opened for byte access, and concurrent inode changes fail verification.
    pub async fn inspect(&self, key: &str) -> Result<Option<ManagedFileRevision>> {
        self.inspect_with_retention(key, None).await
    }

    pub async fn inspect_with_retention(
        &self,
        key: &str,
        retention: Retention,
    ) -> Result<Option<ManagedFileRevision>> {
        let root = self.clone();
        let owned_key = key.to_owned();
        let prepared = namespace(retention.clone(), move || {
            let pinned = root.pin_unchecked(&owned_key, false)?;
            let identity = pinned.identity()?;
            Ok((pinned, identity))
        })
        .await;
        let (pinned, before) = match prepared {
            Ok(prepared) => prepared,
            Err(CoreError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let mut reader = pinned.reader_with_retention(0, before.size, retention.clone())?;
        let mut digest = Sha256::new();
        let mut size = 0_u64;
        let mut buffer = vec![0_u8; STREAM_BUFFER_BYTES];
        loop {
            let count = reader.read(&mut buffer).await?;
            if count == 0 {
                break;
            }
            size = size
                .checked_add(count as u64)
                .ok_or_else(|| conflict("managed revision size overflow"))?;
            digest.update(&buffer[..count]);
        }
        let root = self.clone();
        let key = key.to_owned();
        namespace(retention, move || {
            if size != before.size || pinned.identity()? != before {
                return Err(conflict("managed revision changed"));
            }
            // Another publisher may have crashed after link installation but
            // before directory fsync. Verification must establish durability.
            pinned.sync_all()?;
            let (parent, _) = root.parent(&key, true)?;
            parent.sync_all()?;
            if pinned.identity()? != before || root.key_is_terminal(&parent, &key)? {
                return Err(conflict("managed revision changed"));
            }
            Ok(Some(revision(
                &key,
                size,
                format!("{:x}", digest.finalize()),
            )))
        })
        .await
    }

    pub async fn verify(
        &self,
        key: &str,
        expected_size: u64,
        expected_sha256: &str,
    ) -> Result<Option<ManagedFileRevision>> {
        self.verify_with_retention(key, expected_size, expected_sha256, None)
            .await
    }

    pub async fn verify_with_retention(
        &self,
        key: &str,
        expected_size: u64,
        expected_sha256: &str,
        retention: Retention,
    ) -> Result<Option<ManagedFileRevision>> {
        if !valid_digest(expected_sha256) {
            return Err(invalid("invalid managed revision checksum"));
        }
        let found = self.inspect_with_retention(key, retention).await?;
        if found
            .as_ref()
            .is_some_and(|found| found.size != expected_size || found.sha256 != expected_sha256)
        {
            return Err(conflict(
                "managed revision key already contains different bytes",
            ));
        }
        Ok(found)
    }

    /// Publish verified bytes under a never-reused physical key. Repeating a
    /// still-live SQL operation with identical bytes returns the same reference.
    /// A changed payload cannot replace an existing revision.
    ///
    /// The caller must condition its later SQL Ready transition on the same
    /// live operation. In particular a zero-byte retirement fence has the same
    /// hash as an empty live file, so bytes alone never authorize that transition.
    pub async fn publish(&self, stage: &StagedFile, key: &str) -> Result<ManagedFileRevision> {
        self.publish_with_retention(stage, key, None).await
    }

    pub async fn publish_with_retention(
        &self,
        stage: &StagedFile,
        key: &str,
        retention: Retention,
    ) -> Result<ManagedFileRevision> {
        let retention: Retention = Some(Arc::new((stage.resource_retention(), retention)));
        let sha256 = stage
            .sha256()
            .ok_or_else(|| invalid("staging file is not complete"))?;
        if let Some(found) = self
            .verify_with_retention(key, stage.size(), sha256, retention.clone())
            .await?
        {
            return Ok(found);
        }
        let root = self.clone();
        let owned_key = key.to_owned();
        let expected_size = stage.size();
        let stage_retention = retention.clone();
        let (parent, leaf, mut destination) = namespace(retention.clone(), move || {
            let (parent, leaf) = root.parent(&owned_key, true)?;
            let staging = root.stage_directory(&parent, &owned_key)?;
            if terminal_marker_exists(&staging)? {
                return Err(conflict("managed revision is retired"));
            }
            let mut destination = StagedFile::in_directory(staging, expected_size, None)?;
            destination.set_resource_retention(stage_retention);
            Ok((parent, leaf, DetachedStage::new(destination)))
        })
        .await?;
        let mut reader = stage.reader_with_retention(0, stage.size(), retention.clone())?;
        let mut buffer = vec![0_u8; STREAM_BUFFER_BYTES];
        loop {
            let count = reader.read(&mut buffer).await?;
            if count == 0 {
                break;
            }
            destination.write_chunk(&buffer[..count]).await?;
        }
        destination.finish(Some(sha256)).await?;
        // A cancelled request may leave this final filesystem operation running.
        // Its owner keeps the stage and resource retention until it settles.
        // The SQL terminal fence prevents such a late writer from resurrecting
        // a retired revision, regardless of which service finishes first.
        let installed = namespace(retention.clone(), move || {
            destination
                .into_inner()
                .install_named(&parent, &leaf, false)
        })
        .await;
        match installed {
            Ok(()) => Ok(revision(key, stage.size(), sha256.to_owned())),
            Err(CoreError::Io(error)) if error.kind() == io::ErrorKind::AlreadyExists => self
                .verify_with_retention(key, stage.size(), sha256, retention)
                .await?
                .ok_or_else(|| conflict("managed revision disappeared during publication")),
            Err(error) => Err(error),
        }
    }

    /// After SQL has durably made this exact key terminal, atomically replace
    /// its content with a durable empty fence. There is never an absent-name
    /// window, including when retirement wins before a late writer publishes.
    ///
    /// Keep the fence permanently. Deleting it would let an old create-only
    /// writer resurrect the key after quota was released. This is not an
    /// ordinary filesystem delete API and must not target mutable logical paths.
    pub fn retire(&self, key: &str) -> Result<()> {
        let (parent, leaf) = self.parent(key, true)?;
        match self.pin_unchecked(key, true) {
            Ok(_) => {}
            Err(CoreError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let staging = self.stage_directory(&parent, key)?;
        let fence = StagedFile::empty_in_directory(staging.try_clone()?)?;
        fence.install_named(&parent, &leaf, true)?;
        persist_terminal_marker(&staging)?;
        cleanup_terminal_stages(&staging)?;
        Ok(())
    }

    /// Qualify the namespace and durability primitives on this configured root.
    /// This catches missing atomic no-replace or directory-fsync support. It is
    /// not a substitute for independent-client and server-loss NFS testing.
    pub async fn qualify(&self) -> Result<()> {
        self.qualify_with_retention(None).await
    }

    pub async fn qualify_with_retention(&self, retention: Retention) -> Result<()> {
        let root = self.clone();
        let stage_retention = retention.clone();
        let (staging, probe_name, mut probe) = namespace(retention.clone(), move || {
            let staging = private_directory(&root.directory, STAGING_SEGMENT)?;
            let probe_name = format!("qualify-{}", uuid::Uuid::new_v4());
            let mut probe = StagedFile::in_directory(staging.try_clone()?, 5, None)?;
            probe.set_resource_retention(stage_retention);
            Ok((staging, probe_name, DetachedStage::new(probe)))
        })
        .await?;
        probe.write_chunk(b"probe").await?;
        probe.finish(None).await?;
        let (staging, probe_name, pinned) = namespace(retention.clone(), move || {
            let probe = probe.into_inner();
            probe.install_named(&staging, &probe_name, false)?;
            let pinned = PinnedFile::from_file(platform::open_regular(&staging, &probe_name)?)?;
            Ok((staging, probe_name, pinned))
        })
        .await?;
        let mut reader = pinned.reader_with_retention(0, 5, retention.clone())?;
        let mut bytes = Vec::new();
        let read_result = reader.read_to_end(&mut bytes).await;
        namespace(retention, move || {
            drop(pinned);
            let result = (|| -> Result<()> {
                read_result?;
                if bytes != b"probe" {
                    return Err(conflict("managed filesystem probe read changed"));
                }
                let collision = StagedFile::empty_in_directory(staging.try_clone()?)?;
                match collision.install_named(&staging, &probe_name, false) {
                    Err(CoreError::Io(error)) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error),
                    Ok(()) => return Err(conflict("managed filesystem replaced an immutable key")),
                }
                let fence = StagedFile::empty_in_directory(staging.try_clone()?)?;
                fence.install_named(&staging, &probe_name, true)?;
                if platform::identity(&platform::open_regular(&staging, &probe_name)?)?.size != 0 {
                    return Err(conflict("managed filesystem fence was not installed"));
                }
                let collision = StagedFile::empty_in_directory(staging.try_clone()?)?;
                match collision.install_named(&staging, &probe_name, false) {
                    Err(CoreError::Io(error)) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error),
                    Ok(()) => return Err(conflict("managed filesystem fence was overwritten")),
                }
                Ok(())
            })();
            // Only this random unreferenced probe is removed. Real revision
            // fences and terminal markers are never removed at startup.
            let cleanup = platform::unlink(&staging, &probe_name)
                .and_then(|()| staging.sync_all())
                .map_err(CoreError::from);
            result.and(cleanup)
        })
        .await
    }

    /// Reclaim abandoned temporary files only where retirement left a durable
    /// terminal marker. The cursor resumes between time-bounded passes so a
    /// large namespace does not starve its later entries. There is no object
    /// count ceiling. A stalled syscall retains its worker lease after timeout.
    pub async fn sweep_terminal_stages(
        &self,
        deadline: Instant,
        retention: Retention,
    ) -> Result<u64> {
        let root = self.clone();
        namespace(retention, move || {
            root.sweep_terminal_stages_blocking(deadline)
        })
        .await
    }
}

async fn namespace<T, F>(retention: Retention, operation: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T> + Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        let _retention = retention;
        operation()
    })
    .await
    .map_err(|_| io::Error::other("managed filesystem worker stopped"))?
}

/// A cancelled copy must not run a network-filesystem unlink on a Tokio worker.
/// The stage's resource retention also keeps the caller's worker permit alive
/// until the detached close/unlink actually finishes.
struct DetachedStage(Option<StagedFile>);

impl DetachedStage {
    fn new(stage: StagedFile) -> Self {
        Self(Some(stage))
    }
    fn into_inner(mut self) -> StagedFile {
        self.0.take().expect("active managed stage")
    }
}

impl std::ops::Deref for DetachedStage {
    type Target = StagedFile;
    fn deref(&self) -> &Self::Target {
        self.0.as_ref().expect("active managed stage")
    }
}

impl std::ops::DerefMut for DetachedStage {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0.as_mut().expect("active managed stage")
    }
}

impl Drop for DetachedStage {
    fn drop(&mut self) {
        if let Some(stage) = self.0.take() {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn_blocking(move || drop(stage));
            } else {
                drop(stage);
            }
        }
    }
}

fn private_directory(parent: &File, name: &str) -> io::Result<File> {
    let child = platform::open_directory(parent, name, true)?;
    platform::require_private_directory(&child)?;
    child.sync_all()?;
    parent.sync_all()?;
    Ok(child)
}

fn descriptor_path(directory: &File) -> io::Result<String> {
    Ok(format!(
        "/proc/self/fd/{}",
        platform::descriptor(directory)?
    ))
}

fn directory_entries(directory: &File) -> io::Result<std::fs::ReadDir> {
    platform::refresh_metadata(directory)?;
    std::fs::read_dir(descriptor_path(directory)?)
}

fn missing_stage_is_unproven_link(error: io::Error) -> io::Error {
    if error.kind() == io::ErrorKind::NotFound {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "managed revision has an unproven hardlink",
        )
    } else {
        error
    }
}

fn terminal_marker_exists(directory: &File) -> Result<bool> {
    match platform::open_regular(directory, TERMINAL_MARKER) {
        Ok(marker) => {
            if platform::identity(&marker)?.size != 0 {
                return Err(invalid("invalid managed terminal marker"));
            }
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn persist_terminal_marker(directory: &File) -> Result<()> {
    let marker = match platform::create_file(directory, TERMINAL_MARKER) {
        Ok(marker) => marker,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            platform::open_regular(directory, TERMINAL_MARKER)?
        }
        Err(error) => return Err(error.into()),
    };
    if platform::identity(&marker)?.size != 0 {
        return Err(invalid("invalid managed terminal marker"));
    }
    marker.sync_all()?;
    directory.sync_all()?;
    Ok(())
}

fn delete_terminal_stage(directory: &File, name: &str) -> Result<bool> {
    if name == TERMINAL_MARKER {
        return Ok(false);
    }
    if !private_stage_name(name) {
        return Err(invalid("invalid stage name"));
    }
    match platform::open_regular(directory, name) {
        Ok(file) => {
            drop(file);
            match platform::unlink(directory, name) {
                Ok(()) => Ok(true),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
                Err(error) => Err(error.into()),
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn cleanup_terminal_stages(directory: &File) -> Result<()> {
    let mut first_error = None;
    for entry in directory_entries(directory)? {
        let result = (|| -> Result<()> {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_str().ok_or_else(|| invalid("invalid stage name"))?;
            delete_terminal_stage(directory, name)?;
            Ok(())
        })();
        if let Err(error) = result {
            first_error.get_or_insert(error);
        }
    }
    directory.sync_all()?;
    first_error.map_or(Ok(()), Err)
}

#[derive(Clone, Copy)]
enum SweepKind {
    Content,
    KeyGroups,
    TerminalStages,
}

struct SweepFrame {
    directory: Arc<File>,
    entries: std::fs::ReadDir,
    kind: SweepKind,
    dirty: bool,
}

impl SweepFrame {
    fn new(directory: File, kind: SweepKind) -> Result<Self> {
        platform::require_private_directory(&directory)?;
        let entries = directory_entries(&directory)?;
        Ok(Self {
            directory: Arc::new(directory),
            entries,
            kind,
            dirty: false,
        })
    }
}

#[derive(Default)]
struct SweepCursor {
    frames: Vec<SweepFrame>,
}

impl ManagedFileRoot {
    fn sweep_terminal_stages_blocking(&self, deadline: Instant) -> Result<u64> {
        if Instant::now() >= deadline {
            return Ok(0);
        }
        let mut cursor = self
            .sweep
            .lock()
            .map_err(|_| io::Error::other("managed sweep cursor poisoned"))?;
        if cursor.frames.is_empty() {
            cursor.frames.push(SweepFrame::new(
                self.directory.try_clone()?,
                SweepKind::Content,
            )?);
        }
        let mut deleted = 0_u64;
        let mut first_error = None;
        while Instant::now() < deadline {
            let Some(frame) = cursor.frames.last_mut() else {
                break;
            };
            let directory = frame.directory.clone();
            let kind = frame.kind;
            let Some(entry) = frame.entries.next() else {
                if frame.dirty {
                    if let Err(error) = directory.sync_all() {
                        first_error.get_or_insert(CoreError::from(error));
                    }
                }
                cursor.frames.pop();
                continue;
            };
            let result = (|| -> Result<()> {
                let entry = entry?;
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    return Ok(());
                };
                match kind {
                    SweepKind::TerminalStages => {
                        if delete_terminal_stage(&directory, name)? {
                            deleted = deleted.saturating_add(1);
                            cursor
                                .frames
                                .last_mut()
                                .expect("active sweep directory")
                                .dirty = true;
                        }
                    }
                    SweepKind::Content | SweepKind::KeyGroups => {
                        let child_kind = match kind {
                            SweepKind::Content if name == STAGING_SEGMENT => SweepKind::KeyGroups,
                            SweepKind::Content => {
                                if validate_relative_path(name, false).is_err() {
                                    return Ok(());
                                }
                                SweepKind::Content
                            }
                            SweepKind::KeyGroups if valid_digest(name) => SweepKind::TerminalStages,
                            _ => return Ok(()),
                        };
                        let child = match platform::open_directory(&directory, name, false) {
                            Ok(child) => child,
                            Err(error)
                                if matches!(
                                    error.kind(),
                                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                                ) =>
                            {
                                return Ok(())
                            }
                            Err(error) => return Err(error.into()),
                        };
                        platform::require_private_directory(&child)?;
                        if matches!(child_kind, SweepKind::TerminalStages)
                            && !terminal_marker_exists(&child)?
                        {
                            return Ok(());
                        }
                        cursor.frames.push(SweepFrame::new(child, child_kind)?);
                    }
                }
                Ok(())
            })();
            if let Err(error) = result {
                first_error.get_or_insert(error);
            }
        }
        // Preserve cursor position across a budget boundary, but persist every
        // unlink already performed before acknowledging this maintenance pass.
        for frame in &mut cursor.frames {
            if frame.dirty {
                match frame.directory.sync_all() {
                    Ok(()) => frame.dirty = false,
                    Err(error) => {
                        first_error.get_or_insert(CoreError::from(error));
                    }
                }
            }
        }
        first_error.map_or(Ok(deleted), Err)
    }
}

fn private_stage_name(name: &str) -> bool {
    if let Ok(id) = uuid::Uuid::parse_str(name) {
        return id.get_version() == Some(uuid::Version::Random) && id.to_string() == name;
    }
    // Linux NFS can temporarily rename an unlinked, still-open staging file.
    // This remains inside the same private per-key directory and recovery still
    // requires an exact inode match and exactly two links before unlinking it.
    name.strip_prefix(".nfs").is_some_and(|suffix| {
        !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
}

fn key_digest(key: &str) -> String {
    format!("{:x}", Sha256::digest(key.as_bytes()))
}

fn valid_digest(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn revision(key: &str, size: u64, sha256: String) -> ManagedFileRevision {
    let provider_ref = format!("{REFERENCE_KIND}:{size}:{sha256}:{}", key_digest(key));
    ManagedFileRevision {
        size,
        sha256,
        provider_ref,
    }
}

fn parse_reference<'a>(key: &str, provider_ref: &'a str) -> Result<(u64, &'a str)> {
    let fields: Vec<_> = provider_ref.split(':').collect();
    if fields.len() != 4
        || fields[0] != REFERENCE_KIND
        || !valid_digest(fields[2])
        || fields[3] != key_digest(key)
    {
        return Err(invalid("invalid managed revision reference"));
    }
    let size = fields[1]
        .parse::<u64>()
        .map_err(|_| invalid("invalid managed revision size"))?;
    if fields[1] != size.to_string() {
        return Err(invalid("noncanonical managed revision reference"));
    }
    Ok((size, fields[2]))
}

fn invalid(message: &str) -> CoreError {
    io::Error::new(io::ErrorKind::PermissionDenied, message).into()
}

fn conflict(message: &str) -> CoreError {
    io::Error::new(io::ErrorKind::AlreadyExists, message).into()
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    fn private_root() -> tempfile::TempDir {
        let primary = std::env::var_os("INFIMOUNT_TEST_MANAGED_FILE_ROOT");
        if let Some(peer) = std::env::var_os("INFIMOUNT_TEST_MANAGED_FILE_PEER") {
            assert!(
                primary.is_some(),
                "peer mount requires a primary test mount"
            );
            assert!(
                Path::new(&peer).is_absolute() && Path::new(&peer).is_dir(),
                "configured peer mount is invalid"
            );
        }
        let mut builder = tempfile::Builder::new();
        builder
            .prefix("infimount-managed-test-")
            .permissions(std::fs::Permissions::from_mode(0o700));
        match primary {
            Some(primary) => {
                let primary = Path::new(&primary);
                assert!(
                    primary.is_absolute() && primary.is_dir(),
                    "configured primary mount is invalid"
                );
                builder.tempdir_in(primary).unwrap()
            }
            None => builder.tempdir().unwrap(),
        }
    }

    fn peer_path(temporary: &tempfile::TempDir) -> std::path::PathBuf {
        match std::env::var_os("INFIMOUNT_TEST_MANAGED_FILE_PEER") {
            Some(peer) => {
                let path = Path::new(&peer).join(temporary.path().file_name().unwrap());
                assert!(path.is_dir(), "peer mount does not expose the same export");
                path
            }
            None => temporary.path().to_path_buf(),
        }
    }

    async fn stage(bytes: &[u8]) -> StagedFile {
        let mut stage = StagedFile::temporary(bytes.len() as u64).unwrap();
        if !bytes.is_empty() {
            stage.write_chunk(bytes).await.unwrap();
        }
        stage.finish(None).await.unwrap();
        stage
    }

    async fn read(pinned: &PinnedFile, size: u64) -> Vec<u8> {
        let mut reader = pinned.reader_with_retention(0, size, None).unwrap();
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).await.unwrap();
        bytes
    }

    async fn orphan_stage(directory: &File, bytes: &[u8]) -> String {
        let name = uuid::Uuid::new_v4().to_string();
        let file = platform::create_file(directory, &name).unwrap();
        let pinned = PinnedFile::from_file(file).unwrap();
        pinned
            .operator()
            .write(pinned.key(), bytes.to_vec())
            .await
            .unwrap();
        pinned.sync_all().unwrap();
        drop(pinned);
        directory.sync_all().unwrap();
        name
    }

    #[tokio::test]
    async fn independent_roots_publish_one_immutable_revision_and_replay_identical_bytes() {
        let temporary = private_root();
        let first = ManagedFileRoot::open(temporary.path()).unwrap();
        let second = ManagedFileRoot::open(&peer_path(&temporary)).unwrap();
        let first_stage = stage(b"first").await;
        let second_stage = stage(b"other").await;
        let key = "owner/agent/revisions/object";
        let (one, two) = tokio::join!(
            first.publish(&first_stage, key),
            second.publish(&second_stage, key)
        );
        assert_ne!(one.is_ok(), two.is_ok());
        let (winner, bytes) = match (one, two) {
            (Ok(winner), Err(_)) => (winner, b"first".as_slice()),
            (Err(_), Ok(winner)) => (winner, b"other".as_slice()),
            _ => unreachable!(),
        };
        let pinned = second.pin(key, &winner.provider_ref).unwrap();
        assert_eq!(read(&pinned, winner.size).await, bytes);
        let replay = stage(bytes).await;
        assert_eq!(first.publish(&replay, key).await.unwrap(), winner);
        assert!(first
            .pin("owner/other/revisions/object", &winner.provider_ref)
            .is_err());
        assert!(first.verify(key, 5, &"0".repeat(64)).await.is_err());
    }

    #[tokio::test]
    async fn same_payload_race_returns_one_portable_reference() {
        // Repeated fresh namespaces exercise independent-client publication,
        // including creation of the shared staging directories and recovery
        // while the other publisher is still completing its namespace work.
        for attempt in 0..64 {
            let temporary = private_root();
            let first = ManagedFileRoot::open(temporary.path()).unwrap();
            let second = ManagedFileRoot::open(&peer_path(&temporary)).unwrap();
            let one = stage(b"same contents").await;
            let two = stage(b"same contents").await;
            let (one, two) = tokio::join!(
                first.publish(&one, "revision"),
                second.publish(&two, "revision")
            );
            assert!(
                one.is_ok() && two.is_ok(),
                "same-payload race {attempt}: first={one:?}, second={two:?}"
            );
            assert_eq!(one.unwrap(), two.unwrap());
        }
    }

    #[tokio::test]
    async fn peer_refreshes_cached_absence_publication_and_retirement() {
        let temporary = private_root();
        let writer = ManagedFileRoot::open(temporary.path()).unwrap();
        let reader = ManagedFileRoot::open(&peer_path(&temporary)).unwrap();
        let key = "nested/revision";
        writer.ensure_directory("nested").unwrap();
        // Warm the peer's negative dentries and directory attributes before
        // publication changes them through another independently cached mount.
        assert!(!reader.has_entries("nested").await.unwrap());
        assert!(reader.inspect(key).await.unwrap().is_none());
        let revision = writer
            .publish(&stage(b"published").await, key)
            .await
            .unwrap();
        assert!(reader.has_entries("nested").await.unwrap());
        assert_eq!(reader.inspect(key).await.unwrap(), Some(revision.clone()));
        assert_eq!(
            read(
                &reader.pin(key, &revision.provider_ref).unwrap(),
                revision.size
            )
            .await,
            b"published"
        );
        // The peer has also cached a missing terminal marker. The next pin
        // must observe retirement without an attribute-timeout sleep.
        writer.retire(key).unwrap();
        assert!(reader.pin(key, &revision.provider_ref).is_err());
        assert!(reader
            .publish(&stage(b"published").await, key)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn empty_revisions_and_durable_fences_survive_root_reopen() {
        let temporary = private_root();
        let root = ManagedFileRoot::open(temporary.path()).unwrap();
        root.qualify().await.unwrap();
        root.check().await.unwrap();
        assert!(!root.has_entries("").await.unwrap());
        let empty = stage(b"").await;
        let revision = root.publish(&empty, "nested/empty").await.unwrap();
        drop(root);
        let reopened = ManagedFileRoot::open(&peer_path(&temporary)).unwrap();
        let pinned = reopened
            .pin("nested/empty", &revision.provider_ref)
            .unwrap();
        assert!(read(&pinned, 0).await.is_empty());
        assert_eq!(
            reopened
                .verify("nested/empty", 0, &revision.sha256)
                .await
                .unwrap(),
            Some(revision)
        );
        reopened.retire("nested/empty").unwrap();
        assert!(reopened.publish(&empty, "nested/empty").await.is_err());
        // An empty fence and a valid empty revision cannot be distinguished by
        // hash. SQL phase is authoritative, while no-replace still bars writes.
        let (parent, leaf) = reopened.parent("nested/empty", false).unwrap();
        let staging = reopened.stage_directory(&parent, "nested/empty").unwrap();
        let late = StagedFile::empty_in_directory(staging).unwrap();
        assert!(
            matches!(late.install_named(&parent, &leaf, false), Err(CoreError::Io(error)) if error.kind() == io::ErrorKind::AlreadyExists)
        );
        drop(reopened);
        let reopened = ManagedFileRoot::open(temporary.path()).unwrap();
        assert!(reopened.has_entries("nested").await.unwrap());
        assert_eq!(
            std::fs::metadata(temporary.path().join("nested/empty"))
                .unwrap()
                .len(),
            0
        );
    }

    #[tokio::test]
    async fn retirement_fences_late_writers_and_preserves_an_already_pinned_reader() {
        let temporary = private_root();
        let first = ManagedFileRoot::open(temporary.path()).unwrap();
        let second = ManagedFileRoot::open(&peer_path(&temporary)).unwrap();
        let bytes = stage(b"before retirement").await;
        let revision = first.publish(&bytes, "revision").await.unwrap();
        let pinned = second.pin("revision", &revision.provider_ref).unwrap();
        first.retire("revision").unwrap();
        assert!(second.publish(&bytes, "revision").await.is_err());
        assert!(second.pin("revision", &revision.provider_ref).is_err());
        assert_eq!(read(&pinned, revision.size).await, b"before retirement");
        second.retire("never-published/revision").unwrap();
        assert!(first
            .publish(&bytes, "never-published/revision")
            .await
            .is_err());
        first.retire("revision").unwrap();
        assert_eq!(
            std::fs::metadata(temporary.path().join("revision"))
                .unwrap()
                .len(),
            0
        );
    }

    #[tokio::test]
    async fn terminal_cleanup_is_key_scoped_and_open_never_sweeps_live_staging() {
        let temporary = private_root();
        let first = ManagedFileRoot::open(temporary.path()).unwrap();
        let (parent, _) = first.parent("live", true).unwrap();
        let live_directory = first.stage_directory(&parent, "live").unwrap();
        let mut live =
            StagedFile::in_directory(live_directory.try_clone().unwrap(), 4, None).unwrap();
        live.write_chunk(b"live").await.unwrap();
        live.finish(None).await.unwrap();
        let dead_directory = first.stage_directory(&parent, "dead").unwrap();
        let mut dead =
            StagedFile::in_directory(dead_directory.try_clone().unwrap(), 4, None).unwrap();
        dead.write_chunk(b"dead").await.unwrap();
        dead.finish(None).await.unwrap();
        let second = ManagedFileRoot::open(&peer_path(&temporary)).unwrap();
        assert_eq!(directory_entries(&live_directory).unwrap().count(), 1);
        second.retire("dead").unwrap();
        assert!(dead.install_named(&parent, "dead", false).is_err());
        assert_eq!(directory_entries(&dead_directory).unwrap().count(), 1);
        assert_eq!(directory_entries(&live_directory).unwrap().count(), 1);
        live.install_named(&parent, "live", false).unwrap();
        assert_eq!(second.inspect("live").await.unwrap().unwrap().size, 4);
    }

    #[tokio::test]
    async fn recovers_crash_between_create_only_link_and_private_stage_unlink() {
        let temporary = private_root();
        let first = ManagedFileRoot::open(temporary.path()).unwrap();
        let key = "nested/revision";
        let (parent, leaf) = first.parent(key, true).unwrap();
        let staging = first.stage_directory(&parent, key).unwrap();
        let source_name = orphan_stage(&staging, b"crash").await;
        let file = platform::open_regular(&staging, &source_name).unwrap();
        file.sync_all().unwrap();
        // Deliberate fault boundary: install the destination but omit the
        // stage unlink and both directory syncs performed by normal publish.
        platform::publish(&staging, &source_name, &file, &parent, &leaf).unwrap();
        assert_eq!(platform::link_count(&file).unwrap(), 2);
        assert!(platform::open_regular(&parent, &leaf).is_err());
        // A crashed writer no longer holds the original staging descriptor.
        // This also avoids modeling a live client's NFS silly-rename as a crash.
        drop(file);
        let second = ManagedFileRoot::open(&peer_path(&temporary)).unwrap();
        let checksum = format!("{:x}", Sha256::digest(b"crash"));
        // Two recoverers must not hold one another's staging dentry open
        // during unlink, or an NFS sillyrename can preserve the second link.
        let (one, two) = tokio::join!(
            first.verify(key, 5, &checksum),
            second.verify(key, 5, &checksum)
        );
        let recovered = one.unwrap().unwrap();
        assert_eq!(two.unwrap(), Some(recovered.clone()));
        assert_eq!(
            platform::link_count(&platform::open_regular(&parent, &leaf).unwrap()).unwrap(),
            1
        );
        assert_eq!(directory_entries(&staging).unwrap().count(), 0);
        assert_eq!(
            read(&second.pin(key, &recovered.provider_ref).unwrap(), 5).await,
            b"crash"
        );

        // A real extra link outside the exact per-key staging directory still
        // fails closed, including for terminal retirement.
        std::fs::hard_link(
            temporary.path().join(key),
            temporary.path().join("foreign-link"),
        )
        .unwrap();
        assert!(second.pin(key, &recovered.provider_ref).is_err());
        assert!(second.retire(key).is_err());
        std::fs::remove_file(temporary.path().join("foreign-link")).unwrap();
        second.retire(key).unwrap();
        assert!(first.publish(&stage(b"crash").await, key).await.is_err());
    }

    #[tokio::test]
    async fn terminal_sweep_reclaims_late_crash_stages_but_preserves_live_stages_and_fences() {
        let temporary = private_root();
        let first = ManagedFileRoot::open(temporary.path()).unwrap();
        first.retire("nested/dead").unwrap();
        let (parent, _) = first.parent("nested/dead", false).unwrap();
        let terminal = first.stage_directory(&parent, "nested/dead").unwrap();
        let live = first.stage_directory(&parent, "nested/live").unwrap();
        // This is the late-writer race: SQL cleanup and provider retirement
        // finished before an already-started writer creates its temporary file.
        // Closing its descriptors without removing the name simulates a crash.
        let late_name = orphan_stage(&terminal, b"abandoned after terminal SQL").await;
        let live_name = orphan_stage(&live, b"still owned by live SQL").await;
        let reopened = ManagedFileRoot::open(&peer_path(&temporary)).unwrap();
        assert!(platform::open_regular(&terminal, &late_name).is_ok());
        assert_eq!(
            reopened
                .sweep_terminal_stages(Instant::now(), None)
                .await
                .unwrap(),
            0
        );
        assert!(platform::open_regular(&terminal, &late_name).is_ok());
        assert_eq!(
            reopened
                .sweep_terminal_stages(Instant::now() + std::time::Duration::from_secs(5), None)
                .await
                .unwrap(),
            1
        );
        assert!(platform::open_regular(&terminal, &late_name).is_err());
        assert!(platform::open_regular(&live, &live_name).is_ok());
        assert!(terminal_marker_exists(&terminal).unwrap());
        assert_eq!(
            std::fs::metadata(temporary.path().join("nested/dead"))
                .unwrap()
                .len(),
            0
        );
        assert!(reopened
            .publish(&stage(b"").await, "nested/dead")
            .await
            .is_err());
    }

    #[tokio::test]
    async fn namespace_cancellation_retains_worker_permit_without_blocking_async_runtime() {
        let semaphore = Arc::new(tokio::sync::Semaphore::new(1));
        let permit = semaphore.clone().acquire_owned().await.unwrap();
        let retention: Retention = Some(Arc::new(permit));
        let (started, started_receiver) = tokio::sync::oneshot::channel();
        let (release, release_receiver) = std::sync::mpsc::channel();
        let worker = tokio::spawn(namespace(retention, move || {
            let _ = started.send(());
            release_receiver
                .recv_timeout(std::time::Duration::from_secs(2))
                .map_err(|_| io::Error::other("test worker was not released"))?;
            Ok(())
        }));
        started_receiver.await.unwrap();
        worker.abort();
        assert!(worker.await.unwrap_err().is_cancelled());
        assert_eq!(semaphore.available_permits(), 0);
        // This timer runs on the same single-thread runtime while the OS worker
        // remains blocked. Cancellation has not freed its bounded worker slot.
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        assert_eq!(semaphore.available_permits(), 0);
        release.send(()).unwrap();
        let _released =
            tokio::time::timeout(std::time::Duration::from_secs(2), semaphore.acquire())
                .await
                .unwrap()
                .unwrap();
    }

    #[tokio::test]
    async fn confinement_rejects_symlink_hardlink_and_nonprivate_roots() {
        let temporary = private_root();
        let root_path = temporary.path().join("root");
        std::fs::create_dir(&root_path).unwrap();
        std::fs::set_permissions(&root_path, std::fs::Permissions::from_mode(0o700)).unwrap();
        let root = ManagedFileRoot::open(&root_path).unwrap();
        let outside = temporary.path().join("outside");
        std::fs::write(&outside, b"outside").unwrap();
        symlink(&outside, root_path.join("link")).unwrap();
        std::fs::hard_link(&outside, root_path.join("hard")).unwrap();
        symlink(temporary.path(), root_path.join("escape")).unwrap();
        let bytes = stage(b"outside").await;
        for key in ["link", "hard", "escape/outside", "../outside", "/outside"] {
            assert!(root.publish(&bytes, key).await.is_err(), "accepted {key}");
            assert!(root.retire(key).is_err(), "retired {key}");
        }
        assert_eq!(std::fs::read(&outside).unwrap(), b"outside");
        symlink(&root_path, temporary.path().join("root-link")).unwrap();
        assert!(ManagedFileRoot::open(&temporary.path().join("root-link")).is_err());
        std::fs::set_permissions(&root_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(ManagedFileRoot::open(&root_path).is_err());
    }
}
