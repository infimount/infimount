//! Exercise the production handler and bounded stdio framing in both MCP eras.

use rmcp::transport::async_rw::AsyncRwTransport;
use rmcp::ServiceExt;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};

use crate::policy::McpAccessMode;
use crate::registry::{StorageRecord, StorageRegistry};
use crate::runtime::BoundedStdioInput;
use crate::server::InfimountMcpServer;
use crate::session::SessionManager;
use crate::tools_fs::FsToolsContext;

const MODERN: &str = "2026-07-28";

struct Fixture {
    client: BufReader<DuplexStream>,
    task: tokio::task::JoinHandle<()>,
    _directory: TempDir,
}

fn fixture() -> Fixture {
    let directory = TempDir::new().unwrap();
    let root = directory.path().join("files");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("input.txt"), "persistent input").unwrap();
    let registry = StorageRegistry::new(Some(directory.path().join("storages.json")));
    let mut storage = StorageRecord::new("Local".into(), "local".into(), json!({"root": root}));
    storage.mcp_exposed = true;
    storage.mcp_policy.default_access = McpAccessMode::ReadOnly;
    registry.save_all_atomic(&[storage]).unwrap();
    let server = InfimountMcpServer::new(
        FsToolsContext {
            byte_limits: Default::default(),
            registry,
            sessions: SessionManager::new(),
            allow_insecure: true,
            auth_token: None,
        },
        vec!["list_dir".into(), "read_file".into()],
    );
    let (client, transport) = tokio::io::duplex(64 * 1024);
    let (read, write) = tokio::io::split(transport);
    let task = tokio::spawn(async move {
        let running = server
            .serve(AsyncRwTransport::new_server(
                BoundedStdioInput::new(read, 16 * 1024),
                write,
            ))
            .await
            .unwrap();
        running.waiting().await.unwrap();
    });
    Fixture {
        client: BufReader::new(client),
        task,
        _directory: directory,
    }
}

pub(crate) async fn exchange(stream: &mut BufReader<DuplexStream>, message: Value) -> Value {
    let mut bytes = serde_json::to_vec(&message).unwrap();
    bytes.push(b'\n');
    stream.get_mut().write_all(&bytes).await.unwrap();
    let mut line = String::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        stream.read_line(&mut line),
    )
    .await
    .expect("server replied")
    .unwrap();
    serde_json::from_str(&line).unwrap()
}

pub(crate) fn modern_request(id: Value, method: &str, mut params: Value) -> Value {
    params["_meta"] = json!({
        "io.modelcontextprotocol/protocolVersion": MODERN,
        "io.modelcontextprotocol/clientCapabilities": {},
        "io.modelcontextprotocol/clientInfo": {"name":"infimount-protocol-test","version":"1"}
    });
    json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
}

#[tokio::test]
async fn modern_stdio_supports_discovery_and_inline_calls_without_initialize() {
    // Discovery is optional. A first tools/list must work with the same policy.
    for opener in ["server/discover", "tools/list"] {
        let mut fixture = fixture();
        let opened = exchange(
            &mut fixture.client,
            modern_request(json!("open"), opener, json!({})),
        )
        .await;
        assert_eq!(opened["id"], "open");
        assert!(opened.get("error").is_none(), "{opened}");
        if opener == "server/discover" {
            let versions = opened["result"]["supportedVersions"].as_array().unwrap();
            assert!(versions.contains(&json!(MODERN)));
            assert!(versions.contains(&json!("2025-11-25")));
            assert_eq!(
                opened["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
                "infimount_mcp"
            );
        }
        let listed = exchange(
            &mut fixture.client,
            modern_request(json!(2), "tools/list", json!({})),
        )
        .await;
        assert_eq!(listed["result"]["resultType"], "complete");
        assert_eq!(listed["result"]["ttlMs"], 0);
        assert_eq!(listed["result"]["cacheScope"], "private");
        let names: Vec<_> = listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["list_dir", "read_file"]);
        let read = exchange(
            &mut fixture.client,
            modern_request(
                json!(3),
                "tools/call",
                json!({
                    "name":"read_file", "arguments":{"path":"/Local/input.txt"}
                }),
            ),
        )
        .await;
        assert_eq!(read["result"]["resultType"], "complete");
        assert_eq!(
            read["result"]["structuredContent"]["data"]["content"],
            "persistent input"
        );
        let disabled = exchange(
            &mut fixture.client,
            modern_request(
                json!(4),
                "tools/call",
                json!({
                    "name":"write_file", "arguments":{"path":"/Local/input.txt","content":"replace"}
                }),
            ),
        )
        .await;
        assert_eq!(disabled["error"]["code"], -32601);
        assert_eq!(
            std::fs::read(fixture._directory.path().join("files/input.txt")).unwrap(),
            b"persistent input"
        );
        drop(fixture.client);
        fixture.task.await.unwrap();
    }
}

#[tokio::test]
async fn modern_stdio_requires_metadata_on_each_request_and_reports_supported_versions() {
    let mut fixture = fixture();
    let opened = exchange(
        &mut fixture.client,
        modern_request(json!(1), "server/discover", json!({})),
    )
    .await;
    assert!(opened.get("error").is_none());
    let missing = exchange(
        &mut fixture.client,
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}),
    )
    .await;
    assert_eq!(missing["error"]["code"], -32602);
    let mut unsupported = modern_request(json!(3), "tools/list", json!({}));
    unsupported["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"] = json!("2099-01-01");
    let rejected = exchange(&mut fixture.client, unsupported).await;
    assert_eq!(rejected["error"]["code"], -32022);
    assert_eq!(rejected["error"]["data"]["requested"], "2099-01-01");
    assert!(rejected["error"]["data"]["supported"]
        .as_array()
        .unwrap()
        .contains(&json!(MODERN)));
    let recovered = exchange(
        &mut fixture.client,
        modern_request(json!(4), "tools/list", json!({})),
    )
    .await;
    assert_eq!(recovered["result"]["resultType"], "complete");
    drop(fixture.client);
    fixture.task.await.unwrap();
}

#[tokio::test]
async fn legacy_stdio_keeps_initialize_ping_and_the_legacy_result_shape() {
    let mut fixture = fixture();
    let initialized = exchange(
        &mut fixture.client,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2025-06-18", "capabilities":{},
            "clientInfo":{"name":"legacy-client","version":"1"}
        }}),
    )
    .await;
    assert_eq!(initialized["result"]["protocolVersion"], "2025-06-18");
    fixture
        .client
        .get_mut()
        .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
        .await
        .unwrap();
    let listed = exchange(
        &mut fixture.client,
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}),
    )
    .await;
    assert_eq!(listed["result"]["tools"].as_array().unwrap().len(), 2);
    for field in ["resultType", "ttlMs", "cacheScope"] {
        assert!(listed["result"].get(field).is_none(), "{listed}");
    }
    let ping = exchange(
        &mut fixture.client,
        json!({"jsonrpc":"2.0","id":3,"method":"ping","params":{}}),
    )
    .await;
    assert_eq!(ping["result"], json!({}));
    drop(fixture.client);
    fixture.task.await.unwrap();
}
