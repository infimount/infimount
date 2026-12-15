use serde_json::json;

pub fn schema_list_dir() -> serde_json::Value {
    json!({
      "type": "object",
      "properties": {
        "path": { "type": "string", "description": "Absolute path, e.g. '/' or '/PhotosS3/trips'." },
        "recursive": { "type": "boolean", "default": false },
        "limit": { "type": "integer", "default": 200, "minimum": 1, "maximum": 1000 },
        "cursor": { "type": "string" },
        "session_id": { "type": "string", "description": "Session ID for scoped access." }
      },
      "required": ["path"],
      "additionalProperties": false
    })
}

pub fn schema_stat_path() -> serde_json::Value {
    json!({
      "type": "object",
      "properties": {
        "path": { "type": "string", "description": "Absolute path, e.g. '/' or '/PhotosS3/trips/a.txt'." },
        "session_id": { "type": "string", "description": "Session ID for scoped access." }
      },
      "required": ["path"],
      "additionalProperties": false
    })
}

pub fn schema_read_file() -> serde_json::Value {
    schema_read_file_with_limit(crate::settings::MAX_MCP_READ_BYTES)
}

pub fn schema_read_file_with_limit(max_bytes: u32) -> serde_json::Value {
    let max_bytes = max_bytes.clamp(1, crate::settings::MAX_MCP_READ_BYTES);
    json!({
      "type": "object",
      "properties": {
        "path": { "type": "string", "description": "Absolute file path." },
        "offset_bytes": { "type": "integer", "default": 0, "minimum": 0 },
        "max_bytes": { "type": "integer", "default": 262144_u32.min(max_bytes), "minimum": 1, "maximum": max_bytes },
        "as_text": { "type": "boolean", "default": true },
        "encoding": { "type": "string", "default": "utf-8", "description": "Text encoding. Only utf-8 is supported in v1." },
        "session_id": { "type": "string", "description": "Session ID for scoped access." }
      },
      "required": ["path"],
      "additionalProperties": false
    })
}

pub fn schema_mkdir() -> serde_json::Value {
    json!({
      "type": "object",
      "properties": {
        "path": { "type": "string", "description": "Absolute directory path." },
        "parents": { "type": "boolean", "default": true },
        "exist_ok": { "type": "boolean", "default": true },
        "session_id": { "type": "string", "description": "Session ID for scoped access." },
        "confirmation_id": { "type": "string", "description": "Approved operation ID for risky MCP operations." }
      },
      "required": ["path"],
      "additionalProperties": false
    })
}

pub fn schema_write_file() -> serde_json::Value {
    schema_write_file_with_limit(crate::settings::MAX_MCP_WRITE_BYTES)
}

pub fn schema_write_file_with_limit(max_bytes: u32) -> serde_json::Value {
    let max_bytes = max_bytes.clamp(1, crate::settings::MAX_MCP_WRITE_BYTES);
    json!({
      "type": "object",
      "properties": {
        "path": { "type": "string", "description": "Absolute file path." },
        "content": { "type": "string", "description": format!("File content: UTF-8 text when encoding is utf-8, or standard padded base64 of the raw bytes when encoding is base64. At most {max_bytes} bytes after decoding."), "maxLength": max_bytes.div_ceil(3) * 4 },
        "encoding": { "type": "string", "enum": ["utf-8", "base64"], "default": "utf-8", "description": "How content is encoded. Use base64 for binary files (images, spreadsheets, archives)." },
        "overwrite": { "type": "boolean", "default": true },
        "create_parents": { "type": "boolean", "default": false },
        "content_type": { "type": "string", "maxLength": 255, "description": "Optional ASCII media-type hint, such as image/png. Backends may omit or replace it. Use stat_path to check the stored value when it is required." },
        "user_metadata": {
          "type": "object",
          "description": "Optional user metadata to attach during writes when the backend advertises write_with_user_metadata.",
          "additionalProperties": { "type": "string" }
        },
        "session_id": { "type": "string", "description": "Session ID for scoped access." },
        "confirmation_id": { "type": "string", "description": "Approved operation ID for risky MCP operations." }
      },
      "required": ["path", "content"],
      "additionalProperties": false
    })
}

pub fn schema_delete_path() -> serde_json::Value {
    json!({
      "type": "object",
      "properties": {
        "path": { "type": "string", "description": "Absolute file or directory path." },
        "recursive": { "type": "boolean", "default": false },
        "session_id": { "type": "string", "description": "Session ID for scoped access." },
        "confirmation_id": { "type": "string", "description": "Approved operation ID for risky MCP operations." }
      },
      "required": ["path"],
      "additionalProperties": false
    })
}

pub fn schema_copy_path() -> serde_json::Value {
    json!({
      "type": "object",
      "properties": {
        "src": { "type": "string", "description": "Absolute source path." },
        "dst": { "type": "string", "description": "Absolute destination path." },
        "overwrite": { "type": "boolean", "default": false },
        "recursive": { "type": "boolean", "default": false },
        "session_id": { "type": "string", "description": "Session ID for scoped access." },
        "confirmation_id": { "type": "string", "description": "Approved operation ID for risky MCP operations." }
      },
      "required": ["src", "dst"],
      "additionalProperties": false
    })
}

pub fn schema_move_path() -> serde_json::Value {
    json!({
      "type": "object",
      "properties": {
        "src": { "type": "string", "description": "Absolute source file path." },
        "dst": { "type": "string", "description": "Absolute destination file path." },
        "overwrite": { "type": "boolean", "default": false },
        "session_id": { "type": "string", "description": "Session ID for scoped access." },
        "confirmation_id": { "type": "string", "description": "Approved operation ID for risky MCP operations." }
      },
      "required": ["src", "dst"],
      "additionalProperties": false
    })
}

pub fn schema_search_paths() -> serde_json::Value {
    json!({
      "type": "object",
      "properties": {
        "path": { "type": "string", "description": "Absolute directory path." },
        "pattern": { "type": "string", "description": "Case-sensitive substring match." },
        "max_results": { "type": "integer", "default": 200, "minimum": 1, "maximum": 2000 },
        "session_id": { "type": "string", "description": "Session ID for scoped access." }
      },
      "required": ["path", "pattern"],
      "additionalProperties": false
    })
}

pub fn schema_generate_download_link() -> serde_json::Value {
    json!({
      "type": "object",
      "properties": {
        "path": { "type": "string", "description": "Absolute file path." },
        "expires_seconds": { "type": "integer", "default": 900, "minimum": 60, "maximum": 86400 },
        "session_id": { "type": "string", "description": "Session ID for scoped access." },
        "confirmation_id": { "type": "string", "description": "Approved operation ID for risky MCP operations." }
      },
      "required": ["path"],
      "additionalProperties": false
    })
}

pub fn schema_list_storages() -> serde_json::Value {
    json!({
      "type": "object",
      "properties": {},
      "additionalProperties": false
    })
}

pub fn schema_add_storage() -> serde_json::Value {
    json!({
      "type": "object",
      "properties": {
        "name": { "type": "string", "maxLength": 64 },
        "backend": { "type": "string" },
        "config": { "type": "object" },
        "enabled": { "type": "boolean", "default": true },
        "mcp_exposed": { "type": "boolean", "default": false },
        "read_only": { "type": "boolean", "default": false }
      },
      "required": ["name", "backend", "config"],
      "additionalProperties": false
    })
}

pub fn schema_edit_storage() -> serde_json::Value {
    json!({
      "type": "object",
      "properties": {
        "name": { "type": "string" },
        "patch": {
          "type": "object",
          "properties": {
            "backend": { "type": "string" },
            "config": { "type": "object" },
            "enabled": { "type": "boolean" },
            "mcp_exposed": { "type": "boolean" },
            "read_only": { "type": "boolean" },
            "new_name": { "type": "string", "maxLength": 64 }
          },
          "additionalProperties": false
        }
      },
      "required": ["name", "patch"],
      "additionalProperties": false
    })
}

pub fn schema_remove_storage() -> serde_json::Value {
    json!({
      "type": "object",
      "properties": {
        "name": { "type": "string" }
      },
      "required": ["name"],
      "additionalProperties": false
    })
}

pub fn schema_import_config() -> serde_json::Value {
    json!({
      "type": "object",
      "properties": {
        "json": { "type": "string" },
        "mode": { "type": "string", "default": "merge" },
        "on_conflict": { "type": "string", "default": "error" }
      },
      "required": ["json"],
      "additionalProperties": false
    })
}

pub fn schema_export_config() -> serde_json::Value {
    json!({
      "type": "object",
      "properties": {},
      "additionalProperties": false
    })
}

pub fn schema_validate_storage() -> serde_json::Value {
    json!({
      "type": "object",
      "properties": {
        "name": { "type": "string" }
      },
      "required": ["name"],
      "additionalProperties": false
    })
}

pub fn schema_session_create() -> serde_json::Value {
    json!({
      "type": "object",
      "properties": {
        "allowed_storages": { "type": "array", "items": { "type": "string" }, "description": "List of storage names to allow." },
        "allowed_prefixes": { "type": "array", "items": { "type": "string" }, "description": "List of path prefixes to allow." },
        "read_only": { "type": "boolean", "default": false, "description": "If true, session cannot modify files." },
        "ttl_seconds": { "type": "integer", "default": 3600, "minimum": 1, "maximum": 86400, "description": "Session lifetime in seconds." }
      },
      "required": ["allowed_storages"],
      "additionalProperties": false
    })
}

pub fn schema_session_end() -> serde_json::Value {
    json!({
      "type": "object",
      "properties": {
        "session_id": { "type": "string", "description": "Session ID to terminate." }
      },
      "required": ["session_id"],
      "additionalProperties": false
    })
}

pub fn schema_list_versions() -> serde_json::Value {
    json!({
      "type": "object",
      "properties": {
        "path": { "type": "string", "description": "Absolute file path." },
        "limit": { "type": "integer", "default": 100, "minimum": 1, "maximum": 1000 },
        "cursor": { "type": "string", "description": "Pagination cursor." },
        "session_id": { "type": "string", "description": "Session ID for scoped access." }
      },
      "required": ["path"],
      "additionalProperties": false
    })
}

pub fn schema_read_file_version() -> serde_json::Value {
    schema_read_file_version_with_limit(crate::settings::MAX_MCP_READ_BYTES)
}

pub fn schema_read_file_version_with_limit(max_bytes: u32) -> serde_json::Value {
    let max_bytes = max_bytes.clamp(1, crate::settings::MAX_MCP_READ_BYTES);
    json!({
      "type": "object",
      "properties": {
        "path": { "type": "string", "description": "Absolute file path." },
        "version": { "type": "string", "description": "Version identifier to read." },
        "offset_bytes": { "type": "integer", "default": 0, "minimum": 0 },
        "max_bytes": { "type": "integer", "default": 262144_u32.min(max_bytes), "minimum": 1, "maximum": max_bytes },
        "as_text": { "type": "boolean", "default": true },
        "encoding": { "type": "string", "default": "utf-8", "description": "Text encoding. Only utf-8 is supported in v1." },
        "session_id": { "type": "string", "description": "Session ID for scoped access." }
      },
      "required": ["path", "version"],
      "additionalProperties": false
    })
}

pub fn schema_delete_version() -> serde_json::Value {
    json!({
      "type": "object",
      "properties": {
        "path": { "type": "string", "description": "Absolute file path." },
        "version": { "type": "string", "description": "Version identifier to delete." },
        "session_id": { "type": "string", "description": "Session ID for authorization." },
        "confirmation_id": { "type": "string", "description": "Approved operation ID for risky MCP operations." }
      },
      "required": ["path", "version"],
      "additionalProperties": false
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_storage_schema_defaults_to_not_mcp_exposed() {
        let schema = schema_add_storage();
        assert_eq!(
            schema["properties"]["mcp_exposed"]["default"],
            serde_json::Value::Bool(false)
        );
    }
}
