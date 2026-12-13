# Retired exception for RUSTSEC-2026-0462 (rmcp)

Status: **retired on 2026-12-14** by the migration to rmcp 3.13.0.

The former exception, issued 2026-11-09, covered rmcp 1.8.0 while Infimount
compiled only its unaffected server and stdio transports. A resolved-feature
guard rejected enabling the affected Streamable HTTP client features.

The [upstream advisory](https://rustsec.org/advisories/RUSTSEC-2026-0462.html)
identifies unbounded buffering of HTTP client responses and a fix in rmcp 3.9.0.
The current 3.13.0 dependency contains that fix. The dependency audit no longer
ignores this advisory, and the old 1.x-only exception guard has been removed.
This file remains as the historical destination for earlier links.

The same upgrade provides native MCP 2026-07-28 support while retaining legacy
clients. See [the client qualification matrix](agent-harness-compatibility.md)
and [tracking issue #231](https://github.com/infimount/infimount/issues/231).
The remaining scoped exceptions are documented in
[the dependency audit policy](security.md#dependency-audit-policy).
