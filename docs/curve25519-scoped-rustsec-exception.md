# Scoped exception for RUSTSEC-2026-0620 (curve25519-dalek)

The [primary RustSec advisory](https://github.com/RustSec/advisory-db/blob/main/crates/curve25519-dalek/RUSTSEC-2026-0620.md), issued on 2026-11-29, describes an arithmetic bug in the AVX-512 backend when multiplying attacker-chosen Edwards or Ristretto points. Versions `1.1.0` through `5.0.0` are affected. Version `5.1.0` is patched. The advisory explicitly states that x-only multiplication used in `x25519-dalek` is unaffected.

## Resolved dependency scopes

The lockfile upgrades the hosted JWT path from `curve25519-dalek 5.0.0` to `5.1.0`, through `ed25519-dalek 3.0.0` and `jsonwebtoken 12.0.0`. This path uses a patched version and receives no nonapplicability allowance from the guard.

The remaining `curve25519-dalek 4.1.3` instance is consumed only by registry `x25519-dalek 2.0.1`, which is itself consumed only by registry `age 0.11.5`. This is the advisory's explicitly unaffected x-only scope. Infimount uses age for passphrase-protected storage backup and restore. The [reviewed X25519 source](https://docs.rs/crate/x25519-dalek/2.0.1/source/src/x25519.rs) accepts peer points in Montgomery form. Its Edwards multiplication is fixed-base public-key generation, not multiplication of attacker-chosen Edwards or Ristretto points.

This is a nonapplicability exception for an exact resolved dependency path. It is not a claim that `curve25519-dalek 4.1.3` is patched, nor a general exception for age, Ed25519, SSH or other curve consumers. The decision does not depend on the build machine lacking AVX-512 or on nightly compiler features remaining disabled.

## Why the remaining instance cannot be upgraded in place

The published [x25519-dalek 2.0.1 manifest](https://docs.rs/crate/x25519-dalek/2.0.1/source/Cargo.toml) requires curve25519-dalek `^4`. The newest published 4.x version is `4.1.3`, with no patched 4.x release. The latest released [age 0.12.1 workspace manifest](https://github.com/str4d/rage/blob/v0.12.1/Cargo.toml) still requires x25519-dalek `^2`, so upgrading age to that release would retain the same curve major version. X25519 3.x can use curve 5.x, but it is outside the released age dependency requirement. These release facts were checked on 2026-11-29.

Infimount therefore retains its existing exact age `0.11.5` pin and backup compatibility rather than adopting an unreleased crypto stack or creating a local cryptographic backport. A supported age release that removes this dependency path is the preferred migration route.

## Blocking guard

Before `cargo audit` ignores this advisory ID, [the audit workflow](../.github/workflows/deps-audit.yml) runs the self-tests and live resolver checks in [check-curve25519-x25519-only.mjs](../scripts/check-curve25519-x25519-only.mjs). It invokes `cargo metadata --locked --all-features --format-version 1` from the virtual workspace root without `--filter-platform`. Cargo therefore includes dependency edges for every target, including Windows, macOS, build and development dependencies. The guard also requires every declared workspace-member feature to appear in the resolved feature set.

The guard rejects:

- Any affected curve version other than the single exact `4.1.3` instance. Other curve versions must be stable patched releases at least `5.1.0`.
- Any direct consumer of curve `4.1.3` other than the exact registry `x25519-dalek 2.0.1` package.
- Any direct consumer of that X25519 instance other than the exact registry `age 0.11.5` package.
- Alternate package sources, new direct Edwards/SSH consumers, dependency aliases that lead to another consumer, or consumers hidden behind target-specific, build, development or optional workspace dependencies.
- Missing or malformed metadata, incomplete or inconsistent graph edges, unresolved workspace features, or a graph not rooted in this repository's virtual workspace.

The self-tests include permitted pinned and patched graphs plus adversarial versions, package sources, extra Ed25519 and X25519 consumers, target-specific aliases and incomplete metadata. A missing exempt instance also fails, requiring removal of the obsolete exception rather than silently retaining it after migration.

## Removal and review conditions

Remove `--ignore RUSTSEC-2026-0620`, its guard and this active exception when the entire resolved graph uses patched curve versions. Until then, any change to the pinned age or X25519 versions, their source, their reverse dependencies or the advisory's scope requires a fresh review. The guard must pass before the advisory is ignored. Other RustSec findings remain blocking under the [dependency audit policy](security.md#dependency-audit-policy).
