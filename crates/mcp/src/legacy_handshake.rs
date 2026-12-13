//! Preserve the legacy handshake when a modern client probes first.
//!
//! rmcp 1.8 closes stdio on a pre-initialize `server/discover` request. Current
//! clients can fall back to `initialize` after a JSON-RPC error, but cannot
//! recover once the process has closed the transport. Answer only that probe
//! with method-not-found. Do not advertise a modern protocol we do not serve.

use std::future::Future;

use rmcp::model::{
    ClientJsonRpcMessage, ClientRequest, ErrorCode, ErrorData, ServerJsonRpcMessage,
};
use rmcp::service::RoleServer;
use rmcp::transport::Transport;

pub(crate) struct LegacyHandshakeTransport<T> {
    inner: T,
    initialize_received: bool,
}

impl<T> LegacyHandshakeTransport<T> {
    pub(crate) fn new(inner: T) -> Self {
        Self {
            inner,
            initialize_received: false,
        }
    }
}

impl<T: Transport<RoleServer>> Transport<RoleServer> for LegacyHandshakeTransport<T> {
    type Error = T::Error;

    fn send(
        &mut self,
        item: ServerJsonRpcMessage,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        self.inner.send(item)
    }

    async fn receive(&mut self) -> Option<ClientJsonRpcMessage> {
        loop {
            let message = self.inner.receive().await?;
            if !self.initialize_received {
                if let ClientJsonRpcMessage::Request(request) = &message {
                    match &request.request {
                        ClientRequest::CustomRequest(probe)
                            if probe.method == "server/discover" =>
                        {
                            let error = ErrorData::new(
                                ErrorCode::METHOD_NOT_FOUND,
                                "Use the initialize handshake for this server",
                                None,
                            );
                            if self
                                .inner
                                .send(ServerJsonRpcMessage::error(error, Some(request.id.clone())))
                                .await
                                .is_err()
                            {
                                return None;
                            }
                            continue;
                        }
                        ClientRequest::InitializeRequest(_) => self.initialize_received = true,
                        _ => {}
                    }
                }
            }
            return Some(message);
        }
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        self.inner.close().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::transport::async_rw::AsyncRwTransport;
    use rmcp::ServiceExt;
    use serde_json::{json, Value};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};

    #[derive(Clone)]
    struct HandshakeServer;
    impl rmcp::ServerHandler for HandshakeServer {}

    async fn exchange(stream: &mut BufReader<DuplexStream>, message: Value) -> Value {
        let mut bytes = serde_json::to_vec(&message).unwrap();
        bytes.push(b'\n');
        stream.get_mut().write_all(&bytes).await.unwrap();
        let mut line = String::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            stream.read_line(&mut line),
        )
        .await
        .expect("server replied")
        .unwrap();
        serde_json::from_str(&line).unwrap()
    }

    #[tokio::test]
    async fn discovery_probe_preserves_legacy_initialize_and_ping() {
        let (client, server) = tokio::io::duplex(4096);
        let (read, write) = tokio::io::split(server);
        let task = tokio::spawn(async move {
            let running = HandshakeServer
                .serve(LegacyHandshakeTransport::new(AsyncRwTransport::new_server(
                    read, write,
                )))
                .await
                .unwrap();
            running.waiting().await.unwrap();
        });
        let mut client = BufReader::new(client);
        for id in [json!(1), json!("probe-again")] {
            let response = exchange(
                &mut client,
                json!({"jsonrpc":"2.0","id":id,"method":"server/discover","params":{}}),
            )
            .await;
            assert_eq!(response["id"], id);
            assert_eq!(response["error"]["code"], -32601);
            assert!(response.get("result").is_none());
        }
        let initialized = exchange(
            &mut client,
            json!({"jsonrpc":"2.0","id":3,"method":"initialize","params":{
                "protocolVersion":"2025-11-25","capabilities":{},
                "clientInfo":{"name":"modern-client-fallback","version":"1"}
            }}),
        )
        .await;
        assert_eq!(initialized["result"]["protocolVersion"], "2025-11-25");
        client
            .get_mut()
            .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
            .await
            .unwrap();
        let ping = exchange(
            &mut client,
            json!({"jsonrpc":"2.0","id":4,"method":"ping","params":{}}),
        )
        .await;
        assert_eq!(ping["result"], json!({}));
        drop(client);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn discovery_compatibility_does_not_allow_tools_before_initialize() {
        let (client, server) = tokio::io::duplex(4096);
        let (read, write) = tokio::io::split(server);
        let task = tokio::spawn(async move {
            HandshakeServer
                .serve(LegacyHandshakeTransport::new(AsyncRwTransport::new_server(
                    read, write,
                )))
                .await
                .is_err()
        });
        let mut client = BufReader::new(client);
        let probe = exchange(
            &mut client,
            json!({"jsonrpc":"2.0","id":1,"method":"server/discover","params":{}}),
        )
        .await;
        assert_eq!(probe["error"]["code"], -32601);
        client
            .get_mut()
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\",\"params\":{}}\n")
            .await
            .unwrap();
        assert!(task.await.unwrap());
    }
}
