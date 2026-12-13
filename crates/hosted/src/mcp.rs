//! The hosted MCP surface has no ambient session or desktop authority.
//! Identity is copied only from the authenticated HTTP request extension.
use std::sync::Arc;

use axum::http::request::Parts;
use rmcp::model::{
    CacheScope, CallToolRequestMethod, CallToolRequestParams, CallToolResponse, CallToolResult,
    ContentBlock, DiscoverResult, ErrorData, Implementation, InitializeRequestParams,
    InitializeResult, ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig,
    Tool, ToolAnnotations,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::ServerHandler;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::audit::{ActingFor, Context as AuditContext, MAX_ACTING_FOR_BYTES};
use crate::auth::Principal;
use crate::error::{HostedError, Result};
use crate::storage::StoragePlane;
use crate::transfers::TransferManager;
use crate::transport::RequestLifetime;

pub const READ_SCOPE: &str = "infimount:read";
pub const CREATE_SCOPE: &str = "infimount:create";
pub const DOWNLOAD_SCOPE: &str = "infimount:download";

#[derive(Clone)]
pub struct HostedMcpServer {
    storage: Arc<StoragePlane>,
    transfers: Arc<TransferManager>,
}

impl HostedMcpServer {
    pub fn new(storage: Arc<StoragePlane>, transfers: Arc<TransferManager>) -> Self {
        Self { storage, transfers }
    }

    async fn dispatch(
        &self,
        principal: &Principal,
        name: &str,
        arguments: Option<Map<String, Value>>,
        requested_attribution: Option<&ActingFor>,
        acting_for: &mut Option<ActingFor>,
    ) -> Result<Value> {
        principal.ensure_live()?;
        if !allowed(principal, name) {
            return Err(HostedError::Forbidden);
        }
        let input = Value::Object(arguments.unwrap_or_default());
        match name {
            "list_dir" => {
                let input: ListInput = decode(input)?;
                self.storage
                    .list(principal, &input.path, input.limit, input.cursor)
                    .await
            }
            "stat_path" => {
                let input: PathInput = decode(input)?;
                self.storage.stat(principal, &input.path).await
            }
            "read_file" => {
                let input: ReadInput = decode(input)?;
                self.storage
                    .read(
                        principal,
                        &input.path,
                        input.offset,
                        input
                            .max_bytes
                            .unwrap_or(self.storage.config().limits.inline_bytes as u64),
                    )
                    .await
            }
            "write_file" => {
                let input: WriteInput = decode(input)?;
                self.transfers
                    .write_file_attributed(
                        AuditContext::new(principal, acting_for.as_ref()),
                        &input.path,
                        &input.content,
                        &input.encoding,
                        input.content_type.as_deref(),
                    )
                    .await
            }
            "create_download" => {
                let input: DownloadInput = decode(input)?;
                self.transfers
                    .create_download_mode(
                        AuditContext::new(principal, acting_for.as_ref()),
                        &input.path,
                        input.ttl_seconds,
                        input.mode.as_deref(),
                    )
                    .await
            }
            "create_upload" => {
                let input: UploadInput = decode(input)?;
                self.transfers
                    .create_upload_mode(
                        AuditContext::new(principal, acting_for.as_ref()),
                        &input.path,
                        input.size,
                        &input.sha256,
                        input.content_type.as_deref(),
                        input.ttl_seconds,
                        input.mode.as_deref(),
                    )
                    .await
            }
            "complete_upload" => {
                let input: TransferInput = decode(input)?;
                self.transfers
                    .resolve_attribution(principal, &input.id, requested_attribution, acting_for)
                    .await?;
                self.transfers.complete_upload(principal, &input.id).await
            }
            "abort_upload" => {
                let input: TransferInput = decode(input)?;
                self.transfers
                    .resolve_attribution(principal, &input.id, requested_attribution, acting_for)
                    .await?;
                self.transfers.abort_upload(principal, &input.id).await
            }
            _ => Err(HostedError::Unsupported),
        }
    }

    fn tools(&self) -> Vec<Tool> {
        let path = json!({"type":"string","minLength":1,"maxLength":4096});
        let ttl = json!({
            "type":"integer","minimum":1,
            "maximum":self.storage.config().limits.grant_ttl_seconds
        });
        let id = json!({"type":"string","minLength":1,"maxLength":128});
        let content_type = json!({"type":"string","minLength":1,"maxLength":128});
        let inline = self.storage.config().limits.inline_bytes;
        vec![
            tool(
                "list_dir",
                "List only authorized paths. Continuation cursors are bound to the authenticated principal and policy.",
                json!({"path":path,"limit":{"type":"integer","minimum":1,"maximum":200,"default":200},"cursor":{"type":"string","maxLength":4096}}),
                &["path"],
                true,
            ),
            tool(
                "stat_path",
                "Inspect one authorized storage path.",
                json!({"path":path}),
                &["path"],
                true,
            ),
            tool(
                "read_file",
                "Read bounded bytes as base64 in structuredContent.content. Use create_download for larger artifacts.",
                json!({"path":path,"offset":{"type":"integer","minimum":0,"default":0},"max_bytes":{"type":"integer","minimum":1,"maximum":inline}}),
                &["path"],
                true,
            ),
            tool(
                "write_file",
                "Create a new artifact from UTF-8 or standard base64. Existing objects are never overwritten.",
                json!({"path":path,"content":{"type":"string","maxLength":inline.div_ceil(3)*4},"encoding":{"type":"string","enum":["utf-8","base64"],"default":"utf-8"},"content_type":content_type}),
                &["path", "content"],
                false,
            ),
            tool(
                "create_download",
                "Create an exact-object download. Proxy grants require OAuth and are single-use. Operator-enabled presigned URLs are reusable bearer capabilities and need no Infimount token. presigned_headers requires every returned header and is unsuitable for a browser redirect. Unsupported browser binding falls back to proxy. A delegated URL uses the platform's own login and redeem_url is the Infimount endpoint. Keep bearer URLs out of stored chat and model context.",
                json!({"path":path,"ttl_seconds":ttl,"mode":{"type":"string","enum":["proxy","presigned","presigned_headers"]}}),
                &["path"],
                true,
            ),
            tool(
                "create_upload",
                "Create an upload bound to exact length and SHA-256. Proxy requires OAuth. Operator-enabled presigned mode writes only private staging and requires every returned signed header. Complete server-side verification and create-only publication with complete_upload. Never send an Infimount token to S3.",
                json!({"path":path,"size":{"type":"integer","minimum":0,"maximum":self.storage.config().limits.transfer_bytes},"sha256":{"type":"string","pattern":"^[0-9a-f]{64}$"},"content_type":content_type,"ttl_seconds":ttl,"mode":{"type":"string","enum":["proxy","presigned"]}}),
                &["path", "size", "sha256"],
                false,
            ),
            tool(
                "complete_upload",
                "Verify and commit a staged upload without overwriting an existing object.",
                json!({"id":id}),
                &["id"],
                false,
            ),
            tool(
                "abort_upload",
                "Cancel an owned upload and remove its private staging data.",
                json!({"id":id}),
                &["id"],
                false,
            ),
        ]
    }
}

impl ServerHandler for HostedMcpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
        .with_server_info(
            Implementation::new("infimount-hosted", env!("CARGO_PKG_VERSION"))
                .with_title("Infimount hosted storage"),
        )
        .with_instructions(
            "Every tool request requires an audience-bound OAuth access token. Paths use configured storage names and publication is create-only. Proxy transfers require the same authenticated identity. Explicitly enabled presigned S3 URLs are bearer capabilities, never token destinations, and must not be stored in chat or model context. A delegated platform URL uses its own login. There are no administrative tools or approval bypasses.",
        )
    }

    async fn initialize(
        &self,
        request: InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<InitializeResult, ErrorData> {
        request_principal(&context)?;
        context.peer.set_peer_info(request.clone());
        self.negotiate_initialize(&request)
    }

    async fn discover(
        &self,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<DiscoverResult, ErrorData> {
        request_principal(&context)?;
        Ok(DiscoverResult::from_server_info(
            self.supported_protocol_versions().into_owned(),
            self.get_info(),
        )
        .with_ttl_ms(0)
        .with_cache_scope(CacheScope::Private))
    }

    async fn ping(
        &self,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<(), ErrorData> {
        request_principal(&context)?;
        Ok(())
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<ListToolsResult, ErrorData> {
        let principal = request_principal(&context)?;
        if request.is_some_and(|request| request.cursor.is_some()) {
            return Err(ErrorData::invalid_params("invalid cursor", None));
        }
        Ok(ListToolsResult::with_all_items(
            self.tools()
                .into_iter()
                .filter(|tool| allowed(&principal, &tool.name))
                .collect(),
        )
        .with_ttl_ms(0)
        .with_cache_scope(CacheScope::Private))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.tools().into_iter().find(|tool| tool.name == name)
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<CallToolResponse, ErrorData> {
        let principal = request_principal(&context).inspect_err(|_| {
            crate::audit::record(None, "mcp_request", Err(HostedError::Unauthorized), None, 0);
        })?;
        let Some(operation) = audit_operation(&request.name) else {
            crate::audit::record(
                Some(&principal),
                "unsupported_tool",
                Err(HostedError::Unsupported),
                None,
                0,
            );
            return Err(ErrorData::method_not_found::<CallToolRequestMethod>());
        };
        let lifetime = context
            .extensions
            .get::<Parts>()
            .and_then(|parts| parts.extensions.get::<Arc<RequestLifetime>>())
            .ok_or_else(|| ErrorData::invalid_request("request boundary is missing", None))?;
        let path = request
            .arguments
            .as_ref()
            .and_then(|arguments| arguments.get("path"))
            .and_then(Value::as_str)
            .filter(|path| path.len() <= 4096)
            .map(str::to_owned);
        let mut arguments = request.arguments.unwrap_or_default();
        let mut acting_for = None;
        let grant_bound = matches!(request.name.as_ref(), "complete_upload" | "abort_upload");
        let attribution = if grant_bound {
            // Repeating immutable issuance metadata is not a new assertion.
            // Dispatch still checks scope, ownership and the exact stored value.
            ActingFor::extract_requested(&mut arguments)
        } else {
            self.storage
                .config()
                .audit
                .extract(&principal, &mut arguments)
        };
        let result = match attribution {
            Ok(attribution) => {
                // Grant-bound calls may carry a replacement assertion. Do not
                // emit it even if scope, argument decoding or request lifetime
                // fails before lookup. Only an owned grant supplies their audit
                // attribution, including an invalid replacement attempt.
                if !grant_bound {
                    acting_for = attribution.clone();
                }
                lifetime
                    .run(self.dispatch(
                        &principal,
                        &request.name,
                        Some(arguments),
                        attribution.as_ref(),
                        &mut acting_for,
                    ))
                    .await
            }
            Err(error) => Err(error),
        };
        AuditContext::new(&principal, acting_for.as_ref()).record(
            operation,
            result.as_ref().map(|_| ()).map_err(|error| *error),
            path.as_deref(),
            0,
        );
        match result {
            Ok(result) if operation == "read_file" => {
                // The SDK's structured() convenience constructor repeats the
                // entire JSON in text content. Keep one bounded binary payload
                // and give clients a useful text summary without duplicating it.
                let summary = json!({
                    "path":result["path"],
                    "encoding":result["encoding"],
                    "read_bytes":result["read_bytes"],
                    "truncated":result["truncated"],
                    "data":"Base64 bytes are in structuredContent.content."
                });
                let mut response =
                    CallToolResult::success(vec![ContentBlock::text(summary.to_string())]);
                response.structured_content = Some(result);
                Ok(response.into())
            }
            Ok(result) => Ok(CallToolResult::structured(result).into()),
            Err(error) => {
                Ok(CallToolResult::structured_error(json!({"error":error.code()})).into())
            }
        }
    }
}

fn audit_operation(name: &str) -> Option<&'static str> {
    Some(match name {
        "list_dir" => "list_dir",
        "stat_path" => "stat_path",
        "read_file" => "read_file",
        "write_file" => "write_file",
        "create_download" => "create_download",
        "create_upload" => "create_upload",
        "complete_upload" => "complete_upload",
        "abort_upload" => "abort_upload",
        _ => return None,
    })
}

fn request_principal(
    context: &RequestContext<RoleServer>,
) -> std::result::Result<Principal, ErrorData> {
    let principal = context
        .extensions
        .get::<Parts>()
        .and_then(|parts| parts.extensions.get::<Principal>())
        .ok_or_else(|| ErrorData::invalid_request("authentication required", None))?;
    principal
        .ensure_live()
        .map_err(|_| ErrorData::invalid_request("authentication required", None))?;
    Ok(principal.clone())
}

fn allowed(principal: &Principal, name: &str) -> bool {
    match name {
        "list_dir" | "stat_path" | "read_file" => principal.has_scope(READ_SCOPE),
        "create_download" => principal.has_scope(READ_SCOPE) && principal.has_scope(DOWNLOAD_SCOPE),
        "write_file" | "create_upload" | "complete_upload" | "abort_upload" => {
            principal.has_scope(CREATE_SCOPE)
        }
        _ => false,
    }
}

fn tool(
    name: &'static str,
    description: &'static str,
    mut properties: Value,
    required: &[&str],
    read_only: bool,
) -> Tool {
    properties["acting_for"] = json!({
        "type":"string", "minLength":1, "maxLength":MAX_ACTING_FOR_BYTES,
        "pattern":"^[A-Za-z0-9_-]+(?![\\s\\S])",
        "description":"Opaque audit attribution from an operator-listed service identity. It never changes authorization."
    });
    let mut schema = Map::new();
    schema.insert("type".into(), json!("object"));
    schema.insert("properties".into(), properties);
    schema.insert("required".into(), json!(required));
    schema.insert("additionalProperties".into(), json!(false));
    Tool::new(name, description, Arc::new(schema)).with_annotations(
        ToolAnnotations::new()
            .read_only(read_only)
            .destructive(false)
            .idempotent(read_only && name != "create_download")
            .open_world(false),
    )
}

fn decode<T: DeserializeOwned>(input: Value) -> Result<T> {
    serde_json::from_value(input).map_err(|_| HostedError::InvalidRequest)
}

fn default_limit() -> u32 {
    200
}

fn default_encoding() -> String {
    "utf-8".into()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PathInput {
    path: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    path: String,
    #[serde(default = "default_limit")]
    limit: u32,
    cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadInput {
    path: String,
    #[serde(default)]
    offset: u64,
    max_bytes: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteInput {
    path: String,
    content: String,
    #[serde(default = "default_encoding")]
    encoding: String,
    content_type: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DownloadInput {
    path: String,
    ttl_seconds: Option<u64>,
    mode: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UploadInput {
    path: String,
    size: u64,
    sha256: String,
    content_type: Option<String>,
    ttl_seconds: Option<u64>,
    mode: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TransferInput {
    id: String,
}

#[cfg(test)]
mod delegation_tests {
    use super::*;

    #[test]
    fn caller_cannot_choose_an_issuer_or_override_delivery_authority() {
        for extra in [
            "issuer_url",
            "delivery",
            "returned_url_origin",
            "access_token",
            "subject",
        ] {
            let mut input = json!({"path":"/artifacts/users/alice/report.bin"});
            input[extra] = json!("caller controlled");
            assert!(matches!(
                decode::<DownloadInput>(input),
                Err(HostedError::InvalidRequest)
            ));
        }
    }
}
