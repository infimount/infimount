# Managed-file NFS qualification

`scripts/qualify-managed-nfs.sh` is a reproducible Linux NFS acceptance gate for
the managed-file content provider. It creates one temporary export on an Ubuntu
VM, mounts it twice with independent client caches, runs the managed-file core
tests through both mounts, and runs the replicated workspace harness with two
hosted processes and PostgreSQL against the mounted content directory.

This fixture exercises the Linux NFS protocol and client cache behavior. A pass
does not certify a storage appliance, separate client machines, server outages,
failover, throughput, or production capacity. Qualify those properties against
the actual storage deployment before making the corresponding claim.

## Run the gate

The VM must already have `nfs-kernel-server`, `nfs-common`, `strace`, Rust 1.95.0,
the hosted Python fixture dependencies, and the built
`target/debug/infimount-hosted` executable.
Provide the PostgreSQL qualification URL in `INFIMOUNT_TEST_POSTGRES_URL`, or one
of the admin URL/DSN aliases accepted by the replicated harness. The database
identity must be allowed to create and remove isolated test databases. The
script does not install packages. A non-root runner needs passwordless `sudo`
for the temporary export, mounts, and NFS service startup.

```sh
bash scripts/qualify-managed-nfs.sh \
  --binary target/debug/infimount-hosted \
  --report test-results/managed-nfs.json
```

Use `--python /path/to/venv/bin/python` when the fixture packages are installed
in a virtual environment. The script fails if it cannot create real NFS mounts
or if both mounts unexpectedly share one cached superblock. It does not replace
NFS with a local directory when mounting is unavailable.

## Fixture profile

| Property | Configuration |
| --- | --- |
| Server | Ubuntu Linux kernel NFS server, loopback client only |
| Export | A fresh private `0700` directory owned by the test service UID |
| Export options | `rw,sync,no_subtree_check,no_root_squash,insecure` |
| Client mounts | Two separate `mount -t nfs` calls |
| Mount options | `vers=4.2,proto=tcp,hard,nosharecache` |
| Core test roots | `INFIMOUNT_TEST_MANAGED_FILE_ROOT` and `INFIMOUNT_TEST_MANAGED_FILE_PEER` |
| Metadata | Real PostgreSQL with isolated test databases |
| Hosted content | A unique test subdirectory within the first NFS mount |

`nosharecache` deliberately prevents the two mounts from sharing the client's
data and attribute caches. This makes cross-mount visibility and recovery tests
meaningful on one VM. It is a qualification setting, not a blanket production
recommendation. The Linux NFS manual describes consistency risks when multiple
independent caches operate on mutable files. Infimount's managed content uses
immutable revisions and its own publication and retirement protocol.

## Required NFS client behavior

The 2026-12-13 audit reproduced a Linux client defect during concurrent directory
creation. One mount cached a missing directory, another created it, and the
first received `EEXIST` from `mkdirat` followed by `ENOENT` from `openat` for that
same directory. Refreshing the pinned parent with `statx` did not invalidate the
incorrect negative entry. The upstream fix is
[NFS: Fix stale negative cache on failed nfs_mkdir](https://github.com/torvalds/linux/commit/211cda4fdf33011cee39f8970c4625b207142d6b).
It repairs the error path introduced in Linux 6.15 by dropping the stale dentry.

The failure was reproduced on the Ubuntu 24.04 Actions image
`20261129.29`. Its published Azure kernel is `7.0.0-1020-azure`. NFS qualification
therefore has a separate Ubuntu 22.04 job, whose maintained image uses the
pre-regression Linux 6.8 client. Other hosted and container gates remain on
Ubuntu 24.04. The NFS job keeps the same independent caches, mount options and
race assertions. It records the actual running kernel rather than treating the
runner label as proof.

This runner choice is a qualification profile, not a requirement to deploy
Ubuntu 22.04. Move the job to a newer runner after its client carries the fix
and the identical cached-mount gate passes.

Use an unaffected client kernel or a kernel carrying that fix, and qualify the
actual deployment's mounts. The fix is present in upstream stable Linux
`v6.18.61`. A numerically newer kernel is not sufficient evidence because other
stable branches and vendor backports differ. Infimount does not work around a
broken namespace by weakening descriptor confinement, disabling lookup caches,
sleeping or hiding a failed race behind a test retry.

For an existing deployment, reserve a disposable service-owned test directory
visible through two independent mounts of the same export, and run the core
gate with `INFIMOUNT_TEST_MANAGED_FILE_ROOT` and
`INFIMOUNT_TEST_MANAGED_FILE_PEER` pointing to those mounts. These variables
must never point to content that another system may concurrently mutate. The
tests create and remove their own unique child directories. Follow with the
replicated process harness against the chosen test content root and disposable
PostgreSQL database. The loopback fixture alone does not replace that test.

## Cache and open-file semantics

The gate keeps ordinary NFS attribute and lookup caching enabled. The managed
namespace refreshes pinned directory and inode metadata with Linux
`statx(AT_EMPTY_PATH | AT_STATX_FORCE_SYNC)` before inspecting namespace entries
or link counts. On qualified clients, a directory refresh makes a peer's changes
visible before a cached lookup is used. It cannot repair the failed-mkdir kernel
defect described above. A regular-file refresh prevents an old link count from
being mistaken for an unauthorized hard link. Linux and the mounted filesystem
must implement this synchronized metadata operation. Failure is returned to the
caller, without substituting stale cached metadata.

Create-only publication validates and closes the finished staging descriptor
before creating the destination link. This also prevents a concurrent verifier
from removing a source dentry that the publisher still holds open. Recovery
proves the exact second link with synchronized, no-follow metadata through its
pinned private directory, without opening the staging entry. Otherwise Linux
NFS may rename the still-open staging entry to `.nfs...` and defer its removal,
leaving two links after the namespace operation appears to have completed.
Private random stage names are never reused. The published descriptor remains
pinned during recovery, and arbitrary external hard links remain rejected.
Content reads use a private read-only OpenDAL service for the already validated
descriptor. Its positioned reads run on Tokio's blocking pool, while OpenDAL
plans ranges and streams bounded buffers. It does not reopen the retired
inode's procfs path or request fresh metadata before the first byte. This
preserves an admitted reader when another mount retires the revision. The
ordinary OpenDAL FS service continues to handle writes and metadata operations.
See [ADR 0018](adr/0018-storage-signing-rsa-migration.md#already-admitted-file-readers)
for the OpenDAL 0.60 migration decision.

The core gate includes a peer that caches missing revision and terminal-marker
lookups before another client publishes and retires the revision. Visibility
is required on the next operation, with no cache-expiry sleeps, disabled caches,
or retry loop used to hide stale metadata.

The export's `no_root_squash` and `insecure` options simplify this isolated
loopback fixture. They are not a deployment security recipe. Production storage
must preserve the service identity and required namespace/durability semantics
under its own authenticated export and network policy.

## Evidence and cleanup

The core tests cover confined paths, independent provider instances, immutable
publication, pinned reads, interrupted hard-link installation, and retirement.
The identical-payload publication race repeats across 64 fresh namespaces. The
NFS fixture also captures namespace, metadata and positioned-read syscalls for
the core tests. It prints their tail and available stale-handle context on
failure, so an error can be traced without accepting a successful retry as a
fix. Kernel and mount details are printed before the tests.
The replicated harness covers cross-process completion, head comparisons,
process loss, delayed writes, cancellation, expiry, original user uploads, and
database binding. Test cases create and remove only their own subdirectories.

After success, the JSON report records the requested export and mount options,
the observed mounts, the kernel, and the replicated scenario results. Keep that
report with the CI run. Passing on local disk alone is not an NFS qualification.

Cleanup unmounts only the two fixture mounts, removes only its own runtime
export, and deletes only its own temporary fixture. It does not rewrite
`/etc/exports`, unexport other directories, or stop a previously running NFS
service. If a mount cannot be removed, the fixture is retained for diagnosis
and the script fails instead of deleting through the live mount.

Primary references:

- [Linux NFS mount and cache behavior](https://man7.org/linux/man-pages/man5/nfs.5.html)
- [Synchronized descriptor metadata with statx](https://man7.org/linux/man-pages/man2/statx.2.html)
- [Linux NFS unlink and deferred sillyrename behavior](https://git.kernel.org/pub/scm/linux/kernel/git/torvalds/linux.git/tree/fs/nfs/dir.c)
- [Failed-mkdir negative-cache fix in Linux 6.18.61](https://github.com/gregkh/linux/blob/v6.18.61/fs/nfs/dir.c)
- [Ubuntu 24.04 runner image used by the failing diagnostic](https://github.com/actions/runner-images/blob/ubuntu24/20261129.29/images/ubuntu/Ubuntu2404-Readme.md)
- [Ubuntu 22.04 runner image and maintained kernel profile](https://github.com/actions/runner-images/blob/ubuntu22/20261207.385/images/ubuntu/Ubuntu2204-Readme.md)
- [Linux export options](https://man7.org/linux/man-pages/man5/exports.5.html)
- [Adding and removing an explicit runtime export](https://man7.org/linux/man-pages/man8/exportfs.8.html)
