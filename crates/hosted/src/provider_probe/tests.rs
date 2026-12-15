#![cfg(target_os = "linux")]

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};

use axum::body::{to_bytes, Body};
use axum::extract::State;
use axum::http::{header, Method, Request, Response, StatusCode};
use opendal::Operator;
use serde_json::json;

use super::cleanup_probe;
use crate::config::{HostedConfig, SecretRef};
use crate::error::HostedError;
use crate::state::StateConfig;
use crate::storage::StoragePlane;

const BUCKET: &str = "infimount-test-create-probe";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Versioning {
    Unversioned,
    Enabled,
    Suspended,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConditionalWrite {
    Enforced,
    Ignored,
    MutateThenReject,
    OperationConflict,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cleanup {
    Normal,
    DeleteDenied,
    DeleteIgnored,
    ListDenied,
    HideAfterDelete,
}

#[derive(Clone, Debug)]
struct Object {
    key: String,
    version: Option<String>,
    body: Vec<u8>,
    delete_marker: bool,
}

#[derive(Debug)]
struct ObservedRequest {
    method: Method,
    key: String,
    query: BTreeMap<String, String>,
    if_none_match: Option<String>,
}

struct Provider {
    versioning: Versioning,
    conditional: ConditionalWrite,
    rejected_body: Option<Vec<u8>>,
    cleanup: Cleanup,
    add_neighbor: bool,
    sequence: usize,
    objects: Vec<Object>,
    requests: Vec<ObservedRequest>,
}

impl Provider {
    fn new(versioning: Versioning) -> Self {
        Self {
            versioning,
            conditional: ConditionalWrite::Enforced,
            rejected_body: None,
            cleanup: Cleanup::Normal,
            add_neighbor: false,
            sequence: 0,
            objects: Vec::new(),
            requests: Vec::new(),
        }
    }

    fn put(&mut self, key: &str, body: Vec<u8>) -> Option<String> {
        self.sequence += 1;
        let version = match self.versioning {
            Versioning::Unversioned => {
                self.objects.retain(|object| object.key != key);
                None
            }
            Versioning::Enabled => Some(format!("version-{}", self.sequence)),
            Versioning::Suspended => {
                self.objects.retain(|object| {
                    object.key != key || object.version.as_deref() != Some("null")
                });
                Some("null".into())
            }
        };
        self.objects.push(Object {
            key: key.into(),
            version: version.clone(),
            body,
            delete_marker: false,
        });
        version
    }

    fn current(&self, key: &str) -> Option<&Object> {
        self.objects
            .iter()
            .rev()
            .find(|object| object.key == key)
            .filter(|object| !object.delete_marker)
    }

    fn delete(&mut self, key: &str, version: Option<&str>) {
        if let Some(version) = version {
            self.objects.retain(|object| {
                object.key != key || object.version.as_deref().unwrap_or("null") != version
            });
        } else if self.versioning == Versioning::Unversioned {
            self.objects.retain(|object| object.key != key);
        } else {
            // Model S3 accurately: a bare delete does not remove stored
            // versions. Suspended versioning additionally removes the null one.
            if self.versioning == Versioning::Suspended {
                self.objects.retain(|object| {
                    object.key != key || object.version.as_deref() != Some("null")
                });
            }
            self.sequence += 1;
            self.objects.push(Object {
                key: key.into(),
                version: Some(format!("marker-{}", self.sequence)),
                body: Vec::new(),
                delete_marker: true,
            });
        }
    }

    fn version_listing(&self, prefix: &str) -> String {
        let mut xml = format!(
            "<ListVersionsResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
             <Name>{BUCKET}</Name><IsTruncated>false</IsTruncated>"
        );
        let hide = self.cleanup == Cleanup::HideAfterDelete
            && self
                .requests
                .iter()
                .any(|request| request.method == Method::DELETE);
        if !hide {
            for (index, object) in self.objects.iter().enumerate() {
                if !object.key.starts_with(prefix) {
                    continue;
                }
                let tag = if object.delete_marker {
                    "DeleteMarker"
                } else {
                    "Version"
                };
                let latest = !self.objects[index + 1..]
                    .iter()
                    .any(|later| later.key == object.key);
                // S3 lists objects from never-versioned buckets with the null
                // version even though PUT and HEAD omit a version header.
                let version = object.version.as_deref().unwrap_or("null");
                xml.push_str(&format!(
                    "<{tag}><Key>{}</Key><VersionId>{version}</VersionId>\
                     <IsLatest>{latest}</IsLatest>\
                     <LastModified>2026-01-01T00:00:00Z</LastModified>",
                    object.key
                ));
                if !object.delete_marker {
                    xml.push_str(&format!(
                        "<ETag>\"fixture\"</ETag><Size>{}</Size>",
                        object.body.len()
                    ));
                }
                xml.push_str(&format!("</{tag}>"));
            }
        }
        xml.push_str("</ListVersionsResult>");
        xml
    }
}

struct Fixture {
    endpoint: String,
    provider: Arc<Mutex<Provider>>,
    server: tokio::task::JoinHandle<()>,
}

impl Fixture {
    async fn start(provider: Provider) -> Self {
        let provider = Arc::new(Mutex::new(provider));
        let app = axum::Router::new()
            .fallback(s3_request)
            .with_state(provider.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            endpoint,
            provider,
            server,
        }
    }

    fn operator(&self) -> Operator {
        Operator::new(
            opendal::services::S3::default()
                .bucket(BUCKET)
                .region("us-east-1")
                .endpoint(&self.endpoint)
                .access_key_id("synthetic-access-key")
                .secret_access_key("synthetic-secret-key")
                .disable_config_load()
                .disable_ec2_metadata(),
        )
        .unwrap()
    }

    fn config(&self, directory: &Path, shared: bool) -> HostedConfig {
        let example = if shared {
            include_str!("../../../../deploy/hosted/example-shared-s3.json")
        } else {
            include_str!("../../../../deploy/hosted/example-s3.json")
        };
        let mut config: HostedConfig = serde_json::from_str(example).unwrap();
        config.storages[0].record.config = json!({
            "bucket": BUCKET,
            "region": "us-east-1",
            "endpoint": self.endpoint,
        });
        for (field, value) in [
            ("accessKeyId", "synthetic-access-key"),
            ("secretAccessKey", "synthetic-secret-key"),
        ] {
            let path = directory.join(field);
            std::fs::write(&path, value).unwrap();
            config.storages[0]
                .credentials
                .insert(field.into(), SecretRef::File { path });
        }
        if let StateConfig::SharedFilesystem { root, .. } = &mut config.state {
            *root = directory.join("state");
            std::fs::create_dir(root.as_path()).unwrap();
            std::fs::set_permissions(root.as_path(), std::fs::Permissions::from_mode(0o700))
                .unwrap();
        }
        config
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

fn s3_error(status: StatusCode, code: &str) -> Response<Body> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/xml")
        .body(Body::from(format!("<Error><Code>{code}</Code></Error>")))
        .unwrap()
}

async fn s3_request(
    State(provider): State<Arc<Mutex<Provider>>>,
    request: Request<Body>,
) -> Response<Body> {
    let (parts, body) = request.into_parts();
    let body = to_bytes(body, 16 * 1024).await.unwrap();
    let key = parts
        .uri
        .path()
        .strip_prefix(&format!("/{BUCKET}/"))
        .unwrap_or_default()
        .to_owned();
    let query = url::form_urlencoded::parse(parts.uri.query().unwrap_or_default().as_bytes())
        .into_owned()
        .collect::<BTreeMap<_, _>>();
    let if_none_match = parts
        .headers
        .get(header::IF_NONE_MATCH)
        .map(|value| value.to_str().unwrap().to_owned());
    let mut provider = provider.lock().unwrap();
    provider.requests.push(ObservedRequest {
        method: parts.method.clone(),
        key: key.clone(),
        query: query.clone(),
        if_none_match: if_none_match.clone(),
    });
    if parts.method == Method::GET && query.contains_key("versions") {
        if provider.cleanup == Cleanup::ListDenied {
            return s3_error(StatusCode::FORBIDDEN, "AccessDenied");
        }
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/xml")
            .body(Body::from(provider.version_listing(
                query.get("prefix").map(String::as_str).unwrap_or_default(),
            )))
            .unwrap();
    }
    match parts.method {
        Method::PUT => {
            let exists = provider.current(&key).is_some();
            let rejected = exists
                && if_none_match.as_deref() == Some("*")
                && provider.conditional != ConditionalWrite::Ignored;
            if rejected && provider.conditional == ConditionalWrite::Enforced {
                return s3_error(StatusCode::PRECONDITION_FAILED, "PreconditionFailed");
            }
            if rejected && provider.conditional == ConditionalWrite::OperationConflict {
                return s3_error(StatusCode::CONFLICT, "OperationAborted");
            }
            let stored = if rejected {
                provider
                    .rejected_body
                    .clone()
                    .unwrap_or_else(|| body.to_vec())
            } else {
                body.to_vec()
            };
            let version = provider.put(&key, stored);
            if !exists && provider.add_neighbor {
                provider.objects.push(Object {
                    key: format!("{key}-neighbor"),
                    version: Some("neighbor-version".into()),
                    body: b"keep this neighboring object".to_vec(),
                    delete_marker: false,
                });
            }
            if rejected {
                return s3_error(StatusCode::PRECONDITION_FAILED, "PreconditionFailed");
            }
            let mut response = Response::builder()
                .status(StatusCode::OK)
                .header(header::ETAG, "\"fixture\"");
            if let Some(version) = version {
                response = response.header("x-amz-version-id", version);
            }
            response.body(Body::empty()).unwrap()
        }
        Method::GET | Method::HEAD => {
            let Some(object) = provider.current(&key) else {
                return s3_error(StatusCode::NOT_FOUND, "NoSuchKey");
            };
            let mut response = Response::builder()
                .status(StatusCode::OK)
                .header(header::ETAG, "\"fixture\"")
                .header(header::LAST_MODIFIED, "Thu, 01 Jan 2026 00:00:00 GMT");
            if let Some(version) = &object.version {
                response = response.header("x-amz-version-id", version);
            }
            if parts.method == Method::HEAD {
                return response
                    .header(header::CONTENT_LENGTH, object.body.len())
                    .body(Body::empty())
                    .unwrap();
            }
            let mut bytes = object.body.clone();
            if let Some(range) = parts.headers.get(header::RANGE) {
                let (start, end) = range
                    .to_str()
                    .unwrap()
                    .strip_prefix("bytes=")
                    .unwrap()
                    .split_once('-')
                    .unwrap();
                let start = start.parse::<usize>().unwrap();
                let end = end
                    .parse::<usize>()
                    .unwrap()
                    .saturating_add(1)
                    .min(bytes.len());
                response = response.status(StatusCode::PARTIAL_CONTENT).header(
                    header::CONTENT_RANGE,
                    format!("bytes {start}-{}/{length}", end - 1, length = bytes.len()),
                );
                bytes = bytes[start..end].to_vec();
            }
            response
                .header(header::CONTENT_LENGTH, bytes.len())
                .body(Body::from(bytes))
                .unwrap()
        }
        Method::DELETE => {
            if provider.cleanup == Cleanup::DeleteDenied {
                return s3_error(StatusCode::FORBIDDEN, "AccessDenied");
            }
            if !matches!(
                provider.cleanup,
                Cleanup::DeleteIgnored | Cleanup::HideAfterDelete
            ) {
                provider.delete(&key, query.get("versionId").map(String::as_str));
            }
            Response::builder()
                .status(StatusCode::NO_CONTENT)
                .body(Body::empty())
                .unwrap()
        }
        _ => s3_error(StatusCode::METHOD_NOT_ALLOWED, "MethodNotAllowed"),
    }
}

#[tokio::test]
async fn compliant_buckets_preserve_original_bytes_and_remove_exact_probe_versions() {
    for versioning in [
        Versioning::Unversioned,
        Versioning::Enabled,
        Versioning::Suspended,
    ] {
        let fixture = Fixture::start(Provider::new(versioning)).await;
        let directory = tempfile::tempdir().unwrap();
        let storage = StoragePlane::new(Arc::new(fixture.config(directory.path(), false))).unwrap();
        storage.qualify_create_backends().await.unwrap();
        let provider = fixture.provider.lock().unwrap();
        assert!(
            provider.objects.is_empty(),
            "{versioning:?} probe leaked objects"
        );
        let puts = provider
            .requests
            .iter()
            .filter(|request| request.method == Method::PUT)
            .collect::<Vec<_>>();
        assert_eq!(puts.len(), 2, "one storage must be probed only once");
        assert!(puts
            .iter()
            .all(|request| request.if_none_match.as_deref() == Some("*")));
        assert_eq!(puts[0].key, puts[1].key);
        assert!(crate::presign::staging_expiry(&puts[0].key).is_ok());
        let deletes = provider
            .requests
            .iter()
            .filter(|request| request.method == Method::DELETE)
            .collect::<Vec<_>>();
        assert_eq!(deletes.len(), 1);
        let expected = if versioning == Versioning::Enabled {
            "version-1"
        } else {
            "null"
        };
        assert_eq!(
            deletes[0].query.get("versionId").map(String::as_str),
            Some(expected)
        );
    }
}

#[tokio::test]
async fn ignoring_conditional_create_is_rejected_with_or_without_shared_state() {
    for shared in [false, true] {
        let mut provider = Provider::new(Versioning::Enabled);
        provider.conditional = ConditionalWrite::Ignored;
        let fixture = Fixture::start(provider).await;
        let directory = tempfile::tempdir().unwrap();
        let storage =
            StoragePlane::new(Arc::new(fixture.config(directory.path(), shared))).unwrap();
        assert_eq!(storage.shared().is_some(), shared);
        assert!(matches!(
            storage.qualify_create_backends().await,
            Err(HostedError::Config(_))
        ));
        let provider = fixture.provider.lock().unwrap();
        assert!(
            provider.objects.is_empty(),
            "both overwritten versions must be removed"
        );
        let deleted = provider
            .requests
            .iter()
            .filter(|request| request.method == Method::DELETE)
            .map(|request| request.query.get("versionId").unwrap().as_str())
            .collect::<BTreeSet<_>>();
        assert_eq!(deleted, BTreeSet::from(["version-1", "version-2"]));
    }
}

#[tokio::test]
async fn an_unrelated_service_conflict_does_not_qualify_conditional_create() {
    let mut provider = Provider::new(Versioning::Enabled);
    provider.conditional = ConditionalWrite::OperationConflict;
    let fixture = Fixture::start(provider).await;
    let directory = tempfile::tempdir().unwrap();
    let storage = StoragePlane::new(Arc::new(fixture.config(directory.path(), false))).unwrap();
    assert_eq!(
        storage.qualify_create_backends().await,
        Err(HostedError::Conflict),
        "an unrelated HTTP 409 is not evidence that If-None-Match was enforced"
    );
    assert!(fixture.provider.lock().unwrap().objects.is_empty());
}

#[tokio::test]
async fn a_conflict_response_that_changed_the_object_is_rejected_and_cleaned() {
    for size in [
        super::PROBE_BYTES.len() - 1,
        super::PROBE_BYTES.len(),
        super::PROBE_BYTES.len() + 1,
    ] {
        let mut provider = Provider::new(Versioning::Enabled);
        provider.conditional = ConditionalWrite::MutateThenReject;
        provider.rejected_body = Some(vec![b'x'; size]);
        let fixture = Fixture::start(provider).await;
        let directory = tempfile::tempdir().unwrap();
        let storage = StoragePlane::new(Arc::new(fixture.config(directory.path(), false))).unwrap();
        assert_eq!(
            storage.qualify_create_backends().await,
            Err(HostedError::Config(
                "S3 conditional create changed an existing object"
            )),
            "accepted mutated payload of size {size}"
        );
        assert!(fixture.provider.lock().unwrap().objects.is_empty());
    }
}

#[tokio::test]
async fn failed_or_ineffective_cleanup_refuses_startup() {
    for cleanup in [
        Cleanup::DeleteDenied,
        Cleanup::DeleteIgnored,
        Cleanup::HideAfterDelete,
    ] {
        let mut provider = Provider::new(Versioning::Enabled);
        provider.cleanup = cleanup;
        let fixture = Fixture::start(provider).await;
        let directory = tempfile::tempdir().unwrap();
        let storage = StoragePlane::new(Arc::new(fixture.config(directory.path(), false))).unwrap();
        assert!(
            storage.qualify_create_backends().await.is_err(),
            "cleanup {cleanup:?} was accepted"
        );
        let provider = fixture.provider.lock().unwrap();
        assert_eq!(provider.objects.len(), 1);
        assert!(provider
            .requests
            .iter()
            .any(|request| request.method == Method::DELETE));
        if cleanup == Cleanup::HideAfterDelete {
            assert!(provider
                .requests
                .iter()
                .any(|request| request.method == Method::HEAD));
        }
    }
}

#[tokio::test]
async fn denied_version_listing_never_falls_back_to_a_bare_delete() {
    let mut provider = Provider::new(Versioning::Enabled);
    provider.cleanup = Cleanup::ListDenied;
    let fixture = Fixture::start(provider).await;
    let directory = tempfile::tempdir().unwrap();
    let storage = StoragePlane::new(Arc::new(fixture.config(directory.path(), false))).unwrap();
    assert!(storage.qualify_create_backends().await.is_err());
    let provider = fixture.provider.lock().unwrap();
    assert_eq!(provider.objects.len(), 1);
    assert!(!provider
        .requests
        .iter()
        .any(|request| request.method == Method::DELETE));
}

#[tokio::test]
async fn non_writable_storages_make_no_probe_requests() {
    for reason in ["no-create-grants", "read-only", "disabled", "not-exposed"] {
        let fixture = Fixture::start(Provider::new(Versioning::Enabled)).await;
        let directory = tempfile::tempdir().unwrap();
        let mut config = fixture.config(directory.path(), false);
        match reason {
            "no-create-grants" => config
                .grants
                .iter_mut()
                .for_each(|grant| grant.create = false),
            "read-only" => config.storages[0].record.read_only = true,
            "disabled" => config.storages[0].record.enabled = false,
            "not-exposed" => config.storages[0].record.mcp_exposed = false,
            _ => unreachable!(),
        }
        let storage = StoragePlane::new(Arc::new(config)).unwrap();
        storage.qualify_create_backends().await.unwrap();
        assert!(
            fixture.provider.lock().unwrap().requests.is_empty(),
            "unexpected request for {reason}"
        );
    }
}

#[tokio::test]
async fn multiple_create_grants_for_one_storage_run_only_one_probe() {
    let fixture = Fixture::start(Provider::new(Versioning::Enabled)).await;
    let directory = tempfile::tempdir().unwrap();
    let mut config = fixture.config(directory.path(), false);
    let mut third = config.grants[0].clone();
    third.subject = "charlie".into();
    config.grants.push(third);
    assert_eq!(config.grants.iter().filter(|grant| grant.create).count(), 3);
    let storage = StoragePlane::new(Arc::new(config)).unwrap();
    storage.qualify_create_backends().await.unwrap();
    let provider = fixture.provider.lock().unwrap();
    let puts = provider
        .requests
        .iter()
        .filter(|request| request.method == Method::PUT)
        .collect::<Vec<_>>();
    assert_eq!(puts.len(), 2);
    assert_eq!(puts[0].key, puts[1].key);
    assert!(provider.objects.is_empty());
}

#[tokio::test]
async fn cleanup_preserves_neighboring_keys_even_when_the_listing_returns_them() {
    let mut provider = Provider::new(Versioning::Enabled);
    provider.add_neighbor = true;
    let fixture = Fixture::start(provider).await;
    let directory = tempfile::tempdir().unwrap();
    let storage = StoragePlane::new(Arc::new(fixture.config(directory.path(), false))).unwrap();
    storage.qualify_create_backends().await.unwrap();
    let provider = fixture.provider.lock().unwrap();
    assert_eq!(provider.objects.len(), 1);
    let neighbor = &provider.objects[0];
    assert!(neighbor.key.ends_with("-neighbor"));
    assert_eq!(neighbor.version.as_deref(), Some("neighbor-version"));
    assert_eq!(neighbor.body, b"keep this neighboring object");
    assert!(!provider
        .requests
        .iter()
        .any(|request| request.method == Method::DELETE && request.key == neighbor.key));
}

#[tokio::test]
async fn cleanup_removes_exact_old_versions_and_delete_markers() {
    let key = crate::presign::staging_key(1, &uuid::Uuid::new_v4().to_string()).unwrap();
    let mut provider = Provider::new(Versioning::Enabled);
    provider.put(&key, b"old probe bytes".to_vec());
    provider.put(&key, b"new probe bytes".to_vec());
    provider.delete(&key, None);
    assert!(provider.current(&key).is_none());
    let fixture = Fixture::start(provider).await;
    cleanup_probe(&fixture.operator(), &key).await.unwrap();
    let provider = fixture.provider.lock().unwrap();
    assert!(provider.objects.is_empty());
    let deleted = provider
        .requests
        .iter()
        .filter(|request| request.method == Method::DELETE)
        .map(|request| request.query.get("versionId").unwrap().as_str())
        .collect::<BTreeSet<_>>();
    assert_eq!(
        deleted,
        BTreeSet::from(["version-1", "version-2", "marker-3"])
    );
}
