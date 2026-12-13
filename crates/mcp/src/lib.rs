pub mod agent_task_server;
pub mod audit;
pub mod confirmation;
pub mod errors;
pub mod migration_cleanup;
pub mod opendal_adapter;
pub mod path;
pub mod policy;
pub mod prompts;
#[cfg(test)]
mod protocol_tests;
pub mod registry;
pub mod resources;
pub mod runtime;
pub mod schemas;
pub mod server;
pub mod session;
pub mod settings;
pub mod storage_namespace;
pub mod telemetry;
pub mod tools_fs;
pub mod tools_storage;

pub use agent_task_server::{serve_agent_task_stdio, AgentTaskScope};
pub use errors::{McpError, McpErrorCode, McpResult};
pub use path::{parse_mcp_path, FsOp, ParsedPath};
pub use policy::{
    evaluate_storage_policy, migrate_legacy_policy, normalize_policy_path, McpAccessMode,
    McpConfirmationRules, McpOperation, McpPathRule, McpRiskType, McpRuleSource, McpStoragePolicy,
    PolicyDecision, PolicyEvaluation, MCP_POLICY_VERSION,
};
pub use registry::{StorageRecord, StorageRegistry, STORAGE_RECORD_SCHEMA_VERSION};
pub use server::{
    admin_tool_names, all_tool_names, default_enabled_tool_names, tool_definitions,
    McpToolCategory, McpToolRisk, ToolDefinition,
};
pub use session::SessionManager;
pub use settings::{McpSettings, McpSettingsStore, McpTransport, SECURITY_BASELINE_VERSION};
pub use telemetry::{
    build_os_arch, init_telemetry, AuditEventSummary, DiagnosticsBundle, DiagnosticsSummary,
    ProductEvent, ProductEventName, ProductEventStore, ProductEventSummary, RedactionManifest,
    SanitizedError,
};
