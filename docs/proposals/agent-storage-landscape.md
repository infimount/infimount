# Agent storage landscape and release implications

Reviewed on 2026-12-13 using the projects' own repositories and documentation.
This is a comparison of documented contracts, not an independent qualification
of their durability, isolation, performance or production maturity. Infimount's
current readiness is tracked separately in
[the workspace matrix](agent-workspace-readiness.md) and
[the harness matrix](../agent-harness-compatibility.md).

## Positioning

A filesystem API and persistent agent files are established capabilities in
several projects. Broad storage support is also established in desktop clients
and command-line tools. These alone are weak differentiation.

Infimount's stronger product hypothesis is a consistent human-to-agent workflow
over existing storage: browse and select files, retain user-owned originals,
give an agent scoped working files, inspect its output, and accept the chosen
result. The desktop, OpenDAL storage reach and explicit handoff belong together.
This is a positioning inference. It still needs repeated external-user evidence,
as already required by the [product roadmap](../roadmaps/v0.8.2-governed-agent-data-plane.md).

## Closest overlaps

| Project | Documented overlap | Useful lesson for Infimount |
| --- | --- | --- |
| [Turso AgentFS](https://docs.turso.tech/agentfs/introduction) | Copy-on-write agent filesystem, portable SQLite state, SDK/CLI access and operation auditing. The project explicitly labels the software beta. | Make the first successful run small and inspectable. A portable run manifest/export could help reproducibility, but Infimount's current per-file revisions are not a whole-session snapshot. |
| [Nexus](https://github.com/nexi-lab/nexus) | Shared versioned filesystem, documented atomic multi-file snapshots, permissions, connectors, MCP and framework examples. Its scope also includes memory, search, workflows and federation. | Provide executable integration recipes. Evaluate a standard data interface such as its [fsspec adapter](https://nexi-lab.github.io/nexus/latest/integrations/fsspec/) when real data-tool users need it. Avoid adopting its broader scope without demand. |
| [Agent Backend / Agent Document Room](https://github.com/deepagents-ai/agent-backend) | Filesystem daemon and clients, MCP, session persistence, scoped access and a document workflow that checks a selected corpus into a sandbox and commits new versions. | A complete select, execute, review and commit demonstration explains the product better than API inventory. Its explicit distinction between path validation and process isolation is useful. |
| [DeepAgents backends](https://docs.langchain.com/oss/python/deepagents/backends) | Thread state, cross-thread persistent stores, local files, composite routing and sandbox/custom backend protocols already exist. | Keep ownership, storage reach and durable conflict handling as the added value. Qualify the actual backend protocol and preserve LangGraph's separate checkpoint responsibility. |

## Adjacent execution and memory systems

| Project | Documented responsibility | Integration implication |
| --- | --- | --- |
| [E2B](https://docs.e2b.dev/sandbox/persistence) | Sandbox pause/resume retains filesystem and memory. [Snapshots](https://docs.e2b.dev/sandbox/snapshots) support recreating execution environments with distinct persistence modes. | Execution persistence and Infimount's accepted file state have different lifetimes. Test materialize, execute, commit, destroy, recreate and retrieve against an actual provider. |
| [Daytona volumes](https://www.daytona.io/docs/en/volumes/) | The documented legacy volume interface uses S3-backed FUSE for shared files and tenant subpaths. The page points to a separate v2 volume contract. | A live shared mount differs from materialize/commit synchronization. Choose the actual provider version and wrapper before promising native API compatibility. |
| [Modal volumes](https://modal.com/docs/guide/volumes) | Persistent execution storage with commit/reload visibility. Concurrent access to the same file can have last-write-wins semantics, including in v2. | Explain Infimount's stale-revision rejection with a two-writer example. Measure independent-file throughput separately from same-file contention. Do not transfer older Modal v1 scale limits to v2. |
| [Letta MemFS](https://docs.letta.com/concepts/memfs) | Git-backed memory files projected into the execution environment, with conventions controlling what is loaded into context and what is discovered later. | Persistent bytes do not automatically create reliable model recall. Memory indexing, prompt placement and retrieval remain harness decisions. |

The existing storage category also matters.
[Cyberduck](https://cyberduck.io/) already provides broad storage browsing and
version-related workflows. Its [CLI](https://docs.cyberduck.io/cli/) also runs on
Linux. [rclone](https://rclone.org/rc/) exposes an HTTP control API and can
[serve storage](https://rclone.org/commands/rclone_serve/) through several
protocols. Infimount should not imply that provider reach alone is unique.

## Improvements that deserve priority

On 2026-12-14 the user selected an agent platform using LangGraph as the first
integration target. [ADR 0017](../adr/0017-current-mcp-and-studio-workspace-tools.md) accepts
native current MCP and a small shared workspace tool surface. The
[application integration guide](../studio-workspace-integration.md) applies the useful integration
lessons while retaining a narrow scope. This does not adopt the rest of any
competitor's platform.

[Apache OpenDAL YinYang](https://github.com/apache/opendal-yinyang) is also worth
tracking before a future mount or synchronization project. Its current managed
and direct volume work remains experimental and under active redesign. It is an
upstream candidate to evaluate when live mounts become necessary, not a new
Infimount dependency or release requirement.

| Priority | Work | Evidence of completion |
| --- | --- | --- |
| Current release | Fix reproduced correctness or client-protocol failures and make fresh audit gates mandatory for publication | Actual binary/client regression plus successful checks on the reviewed commit |
| Current release | Keep native storage, MCP, DeepAgents and sandbox compatibility claims separate | Versioned compatibility matrix and executable smoke tests |
| First deployment | Qualify one real application and sandbox flow with its actual identity, storage and restart behaviour | A user uploads, returns in a new session, selects the original for two agents, accepts output, replaces the sandbox and retrieves the committed file |
| Broader availability claims | Exercise the actual multi-node routing, database/content restore, storage interruption and credential rotation | Recorded deployment-specific recovery and denial outcomes, not only a local emulator result |

The first deployment should also reject a foreign owner, revoked membership and
a stale output revision. This validates the trusted application boundary that a
standalone storage fixture cannot establish.

## Useful options that are not release blockers by themselves

| Option | Trigger for adding it |
| --- | --- |
| Python fsspec or file-like integration | Repeated pandas, PyArrow or similar workflows otherwise need custom adapters |
| Portable run export with input/output revisions | Debugging, audit or reproducibility needs an inspectable run boundary |
| Atomic multi-file commit or snapshot | A real workload requires related files to change together |
| Live filesystem mount or continuous synchronization | Explicit materialize/commit blocks adoption for ordinary shell tools |
| TypeScript workspace client | A concrete Node or browser-serving application needs the mutable workspace contract |
| More sandbox providers | The first external provider workflow is qualified and used |

Do not make every competing feature a release requirement. Several of these
would change the storage consistency contract or add a new operational system.
The higher-value next step is proving the current end-to-end workflow.
