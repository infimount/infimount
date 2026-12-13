# Pi Infimount Extension Starter

This Pi extension exposes read-first Infimount MCP tools inside Pi while keeping Infimount as the storage policy boundary. It is structured as a Pi package and can be loaded directly, installed from a local path, or packed for npm publishing.

## Tools

- `infimount_list_dir` (use `/` to discover exposed storages)
- `infimount_read_file`
- `infimount_search_paths`
- `infimount_generate_download_link`

The extension does not read cloud credentials directly and does not bypass Infimount MCP exposure, path policy, confirmations, sessions, or audit logging. Storage administration remains in the Infimount desktop control plane.

Enable Agent Access in Infimount and explicitly expose the intended storage with
a readable path policy before connecting. Starting a stdio child does not enable
Agent Access or broaden the storage policy.

## Install for local testing

```bash
npm install
pi -e ./index.ts
```

Or install the package into Pi from this directory:

```bash
pi install .
```

By default the extension starts:

```bash
infimount_mcp serve --transport stdio
```

Override the binary path when needed:

```bash
INFIMOUNT_MCP_COMMAND=/absolute/path/to/infimount_mcp pi -e ./index.ts
```

Override args with a JSON array or simple whitespace-separated string:

```bash
INFIMOUNT_MCP_ARGS='["serve","--transport","stdio"]' pi -e ./index.ts
```

Use a separate Infimount config home for tests or sandboxes:

```bash
INFIMOUNT_MCP_HOME=/tmp/infimount-fixture pi -e ./index.ts
```

This selects the child process's configuration base, using `HOME` on Unix and
`APPDATA` on Windows. It does not change the parent shell's configuration.

Set `INFIMOUNT_MCP_STDERR=inherit` if you need to debug the child MCP server. Stderr is hidden by default to keep Pi answers clean.

## Smoke test

From this directory:

```bash
npm run smoke
```

The smoke test creates temporary local storage and explicit read-only Agent
Access settings, starts `infimount_mcp serve --transport stdio`, and verifies
list/read/search calls through the locked MCP SDK. It also checks that mutating
tools are absent. CI runs this against the freshly built sidecar. This is MCP
transport qualification, not a live model or full Pi runtime qualification.

## Package dry run

```bash
npm pack --dry-run
```

The package manifest exposes `index.ts` through the `pi.extensions` field and includes only runtime package files in the tarball.
