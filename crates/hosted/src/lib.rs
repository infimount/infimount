//! Explicitly enabled, stateless, identity-scoped artifact data plane.
//! The desktop sidecar and its default loopback transport are independent.
pub mod audit;
pub mod auth;
pub mod config;
pub mod delegation;
pub mod error;
pub mod events;
pub mod mcp;
pub mod metrics;
mod portable_transfers;
pub mod presign;
mod provider_probe;
pub(crate) mod shared_io;
mod shared_transfers;
pub mod state;
pub mod storage;
pub mod telemetry;
pub mod transfers;
pub mod transport;
mod workspace;
pub mod workspace_auth;

pub fn now_epoch_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
