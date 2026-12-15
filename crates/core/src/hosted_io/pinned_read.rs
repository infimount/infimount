//! OpenDAL reads from an already validated, confined descriptor.
//!
//! The FS service is a pathname service. Reopening `/proc/self/fd` and looking
//! up metadata after cross-client NFS retirement can fail even while the held
//! descriptor remains readable. This private service binds one internal key to
//! that descriptor and leaves range validation and streaming to OpenDAL.

use std::fs::File;
use std::io;
use std::sync::Arc;

use opendal::raw::{oio, *};
use opendal::{Buffer, Capability, Error, ErrorKind, Hints, OperationContext, Operator};

use super::STREAM_BUFFER_BYTES;

pub(super) const KEY: &str = "content";

// Fields drop in declaration order. The descriptor must be released before
// its request lease, including when a queued blocking read outlives its future.
struct ReadHandle {
    file: Arc<File>,
    _retention: Option<Arc<dyn Send + Sync>>,
}

pub(super) fn operator(file: Arc<File>, retention: Option<Arc<dyn Send + Sync>>) -> Operator {
    Operator::from_parts(
        OperationContext::new(),
        Arc::new(PinnedReadService(Arc::new(ReadHandle {
            file,
            _retention: retention,
        }))),
    )
}

struct PinnedReadService(Arc<ReadHandle>);

impl std::fmt::Debug for PinnedReadService {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("PinnedReadService")
    }
}

impl Service for PinnedReadService {
    type Reader = oio::PositionReader<PinnedPositionReader>;
    type Writer = ();
    type Lister = ();
    type Deleter = ();
    type Copier = ();
    type Composer = ();

    fn info(&self) -> ServiceInfo {
        ServiceInfo::with_scheme("infimount-pinned")
    }

    fn capability(&self) -> Capability {
        Capability::new().with_read(true)
    }

    fn hints(&self) -> Hints {
        Hints::new()
    }

    fn read(
        &self,
        _: &OperationContext,
        path: &str,
        args: OpRead,
    ) -> opendal::Result<Self::Reader> {
        args.check(&self.capability())?;
        if path != KEY {
            return Err(Error::new(ErrorKind::NotFound, "unknown pinned read key"));
        }
        Ok(
            oio::PositionReader::new(PinnedPositionReader(self.0.clone()))
                .with_max_buf_size(STREAM_BUFFER_BYTES),
        )
    }

    async fn create_dir(
        &self,
        ctx: &OperationContext,
        path: &str,
        args: OpCreateDir,
    ) -> opendal::Result<RpCreateDir> {
        ().create_dir(ctx, path, args).await
    }

    async fn stat(
        &self,
        ctx: &OperationContext,
        path: &str,
        args: OpStat,
    ) -> opendal::Result<RpStat> {
        ().stat(ctx, path, args).await
    }

    fn write(&self, ctx: &OperationContext, path: &str, args: OpWrite) -> opendal::Result<()> {
        ().write(ctx, path, args)
    }

    fn delete(&self, ctx: &OperationContext) -> opendal::Result<()> {
        ().delete(ctx)
    }

    fn list(&self, ctx: &OperationContext, path: &str, args: OpList) -> opendal::Result<()> {
        ().list(ctx, path, args)
    }

    fn copy(
        &self,
        ctx: &OperationContext,
        from: &str,
        to: &str,
        args: OpCopy,
    ) -> opendal::Result<()> {
        ().copy(ctx, from, to, args)
    }

    async fn rename(
        &self,
        ctx: &OperationContext,
        from: &str,
        to: &str,
        args: OpRename,
    ) -> opendal::Result<RpRename> {
        ().rename(ctx, from, to, args).await
    }

    async fn presign(
        &self,
        ctx: &OperationContext,
        path: &str,
        args: OpPresign,
    ) -> opendal::Result<RpPresign> {
        ().presign(ctx, path, args).await
    }
}

struct PinnedPositionReader(Arc<ReadHandle>);

impl oio::PositionRead for PinnedPositionReader {
    type Handle = Arc<ReadHandle>;

    async fn open(&self) -> opendal::Result<Self::Handle> {
        Ok(self.0.clone())
    }

    async fn read_at(handle: &Self::Handle, offset: u64, size: usize) -> opendal::Result<Buffer> {
        if size == 0 {
            return Ok(Buffer::new());
        }
        let handle = handle.clone();
        tokio::task::spawn_blocking(move || {
            let mut bytes = vec![0_u8; size.min(STREAM_BUFFER_BYTES)];
            let read =
                positioned_read(&handle.file, &mut bytes, offset).map_err(new_std_io_error)?;
            bytes.truncate(read);
            Ok(Buffer::from(bytes))
        })
        .await
        .map_err(new_task_join_error)?
    }
}

#[cfg(target_os = "linux")]
fn positioned_read(file: &File, bytes: &mut [u8], offset: u64) -> io::Result<usize> {
    use std::os::unix::fs::FileExt;

    file.read_at(bytes, offset)
}

#[cfg(not(target_os = "linux"))]
fn positioned_read(_: &File, _: &mut [u8], _: u64) -> io::Result<usize> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "hosted descriptor confinement requires Linux",
    ))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn service_accepts_only_bound_reads_and_rejects_short_exact_ranges() {
        let temporary = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(temporary.path(), b"abcdef").unwrap();
        let operator = operator(Arc::new(File::open(temporary.path()).unwrap()), None);
        let capability = operator.info().capability();
        assert!(capability.read());
        assert!(!capability.stat());
        assert!(!capability.write());
        assert!(!capability.delete());
        assert_eq!(
            operator.read_with(KEY).range(2..5).await.unwrap().to_vec(),
            b"cde"
        );
        assert!(operator
            .read_with(KEY)
            .range(2..2)
            .await
            .unwrap()
            .is_empty());
        let short_range = operator.read_with(KEY).range(4..9).await.unwrap_err();
        // The public reader rejects a bounded stream that ends before its
        // promised length, rather than treating the partial bytes as success.
        assert_eq!(short_range.kind(), ErrorKind::Unexpected, "{short_range:?}");
        assert!(!short_range.is_temporary());
        assert_eq!(
            operator
                .read_with("other")
                .range(0..1)
                .await
                .unwrap_err()
                .kind(),
            ErrorKind::NotFound
        );
        assert_eq!(
            operator.stat(KEY).await.unwrap_err().kind(),
            ErrorKind::Unsupported
        );
        assert_eq!(
            operator.write(KEY, "replacement").await.unwrap_err().kind(),
            ErrorKind::Unsupported
        );
        assert_eq!(
            operator
                .read_with(KEY)
                .range(0..1)
                .if_match("unvalidated-condition")
                .await
                .unwrap_err()
                .kind(),
            ErrorKind::Unsupported
        );
        assert_eq!(std::fs::read(temporary.path()).unwrap(), b"abcdef");
    }
}
