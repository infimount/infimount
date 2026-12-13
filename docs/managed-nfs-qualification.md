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

The VM must already have `nfs-kernel-server`, `nfs-common`, Rust, the hosted Python
fixture dependencies, and the built `target/debug/infimount-hosted` executable.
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

## Cache and open-file semantics

The gate keeps ordinary NFS attribute and lookup caching enabled. The managed
namespace refreshes pinned directory and inode metadata with Linux
`statx(AT_EMPTY_PATH | AT_STATX_FORCE_SYNC)` before inspecting namespace entries
or link counts. A directory refresh makes a peer's changes visible before a
cached lookup is used. A regular-file refresh prevents an old link count from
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
OpenDAL still owns all file-content reads and writes.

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
- [Linux export options](https://man7.org/linux/man-pages/man5/exports.5.html)
- [Adding and removing an explicit runtime export](https://man7.org/linux/man-pages/man8/exportfs.8.html)
