//! Exercise the application's GCS builder and real service-account signer without
//! cloud credentials. Only the HTTP destinations are redirected to a loopback
//! fixture. The token endpoint verifies the actual assertion before issuing a
//! bearer token, and the storage endpoint requires that issued token.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::{OriginalUri, State};
use axum::http::{header, HeaderMap, Method, Request, Response, StatusCode};
use axum::response::{IntoResponse, Response as AxumResponse};
use axum::routing::{get, post};
use axum::{Form, Json, Router};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use infimount_core::{registry::build_operator, Source, SourceKind};
use jsonwebtoken::{decode, Algorithm, DecodingKey, Validation};
use opendal::{
    Buffer, Error, ErrorKind, HttpBody, HttpTransport, HttpTransporter, OperationContext,
};
use serde_json::{json, Value};
use tokio::task::JoinHandle;

const TOKEN_ENDPOINT: &str = "https://oauth2.googleapis.com/token";
const STORAGE_ENDPOINT: &str = "https://gcs.signing.test";
const STORAGE_PATH: &str = "/storage/v1/b/signing-lab/o/proof.txt";
const SERVICE_ACCOUNT: &str = "fixture@infimount-signing-test.iam.gserviceaccount.com";
const STORAGE_SCOPE: &str = "https://www.googleapis.com/auth/devstorage.read_write";
const OBJECT_BYTES: &[u8] = b"verified GCS service-account signing";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rejection {
    Signature,
    Claims,
    Grant,
}

#[derive(Default, Debug)]
struct Evidence {
    token_requests: usize,
    accepted_assertions: usize,
    rejected_assertions: Vec<Rejection>,
    storage_requests: usize,
    rejected_storage_requests: usize,
    tampered_assertions: usize,
    unexpected_destinations: usize,
}

struct FixtureState {
    verification_key: DecodingKey,
    access_token: String,
    evidence: Mutex<Evidence>,
}

fn verify_assertion(state: &FixtureState, assertion: &str) -> Result<(), Rejection> {
    let mut validation = Validation::new(Algorithm::RS256);
    validation.set_audience(&[TOKEN_ENDPOINT]);
    validation.set_issuer(&[SERVICE_ACCOUNT]);
    validation.set_required_spec_claims(&["iss", "aud", "exp", "iat"]);
    validation.leeway = 0;
    let verified =
        decode::<Value>(assertion, &state.verification_key, &validation).map_err(|err| {
            if matches!(
                err.kind(),
                jsonwebtoken::errors::ErrorKind::InvalidSignature
            ) {
                Rejection::Signature
            } else {
                Rejection::Claims
            }
        })?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock must follow Unix epoch")
        .as_secs();
    let issued = verified.claims["iat"].as_u64().ok_or(Rejection::Claims)?;
    let expires = verified.claims["exp"].as_u64().ok_or(Rejection::Claims)?;
    if verified.header.typ.as_deref() != Some("JWT")
        || verified.claims["scope"] != STORAGE_SCOPE
        // This path authenticates the service account itself, without delegation.
        || verified.claims.get("sub").is_some()
        || issued.abs_diff(now) > 60
        || expires.checked_sub(issued) != Some(3600)
        || expires <= now
    {
        return Err(Rejection::Claims);
    }
    Ok(())
}

async fn exchange_token(
    State(state): State<Arc<FixtureState>>,
    Form(fields): Form<HashMap<String, String>>,
) -> AxumResponse {
    state.evidence.lock().unwrap().token_requests += 1;
    let verified = if fields.get("grant_type").map(String::as_str)
        != Some("urn:ietf:params:oauth:grant-type:jwt-bearer")
    {
        Err(Rejection::Grant)
    } else {
        fields
            .get("assertion")
            .ok_or(Rejection::Grant)
            .and_then(|assertion| verify_assertion(&state, assertion))
    };
    match verified {
        Ok(()) => {
            state.evidence.lock().unwrap().accepted_assertions += 1;
            Json(json!({
                "access_token": state.access_token,
                "token_type": "Bearer",
                "expires_in": 3600
            }))
            .into_response()
        }
        Err(reason) => {
            state
                .evidence
                .lock()
                .unwrap()
                .rejected_assertions
                .push(reason);
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "invalid_grant"})),
            )
                .into_response()
        }
    }
}

async fn read_object(
    State(state): State<Arc<FixtureState>>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
) -> AxumResponse {
    let mut evidence = state.evidence.lock().unwrap();
    evidence.storage_requests += 1;
    let authorization = format!("Bearer {}", state.access_token);
    if evidence.accepted_assertions == 0
        || headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            != Some(authorization.as_str())
        || uri.query() != Some("alt=media")
    {
        evidence.rejected_storage_requests += 1;
        return (StatusCode::UNAUTHORIZED, "verified token required").into_response();
    }
    (
        [(header::CONTENT_TYPE, "application/octet-stream")],
        OBJECT_BYTES,
    )
        .into_response()
}

#[derive(Clone, Copy)]
enum Mutation {
    None,
    AssertionPayload,
}

#[derive(Clone)]
struct LoopbackTransport {
    client: reqwest::Client,
    endpoint: String,
    state: Arc<FixtureState>,
    mutation: Mutation,
}

fn transport_error(message: &'static str) -> Error {
    Error::new(ErrorKind::Unexpected, message)
}

fn tamper_assertion(body: &[u8]) -> opendal::Result<Vec<u8>> {
    let mut fields: Vec<(String, String)> =
        url::form_urlencoded::parse(body).into_owned().collect();
    let (_, assertion) = fields
        .iter_mut()
        .find(|(name, _)| name == "assertion")
        .ok_or_else(|| transport_error("fixture expected a signed assertion"))?;
    let parts: Vec<_> = assertion.split('.').collect();
    if parts.len() != 3 {
        return Err(transport_error("fixture expected three JWT segments"));
    }
    let payload = URL_SAFE_NO_PAD
        .decode(parts[1])
        .map_err(|_| transport_error("fixture could not decode assertion payload"))?;
    let mut claims: Value = serde_json::from_slice(&payload)
        .map_err(|_| transport_error("fixture expected JSON assertion claims"))?;
    claims["scope"] = json!("tampered-without-resigning");
    let payload = serde_json::to_vec(&claims)
        .map_err(|_| transport_error("fixture could not encode assertion claims"))?;
    *assertion = format!(
        "{}.{}.{}",
        parts[0],
        URL_SAFE_NO_PAD.encode(payload),
        parts[2]
    );
    let mut encoded = url::form_urlencoded::Serializer::new(String::new());
    for (name, value) in fields {
        encoded.append_pair(&name, &value);
    }
    Ok(encoded.finish().into_bytes())
}

impl HttpTransport for LoopbackTransport {
    async fn fetch(&self, request: Request<Buffer>) -> opendal::Result<Response<HttpBody>> {
        let (mut parts, body) = request.into_parts();
        let token_request = parts.uri.to_string() == TOKEN_ENDPOINT && parts.method == Method::POST;
        let object_request = parts.uri.to_string()
            == format!("{STORAGE_ENDPOINT}{STORAGE_PATH}?alt=media")
            && parts.method == Method::GET;
        let target = if token_request {
            format!("{}/token", self.endpoint)
        } else if object_request {
            format!("{}{STORAGE_PATH}?alt=media", self.endpoint)
        } else {
            self.state.evidence.lock().unwrap().unexpected_destinations += 1;
            return Err(transport_error("fixture refused an unrelated destination"));
        };
        let mut body = body.to_vec();
        if token_request && matches!(self.mutation, Mutation::AssertionPayload) {
            body = tamper_assertion(&body)?;
            self.state.evidence.lock().unwrap().tampered_assertions += 1;
        }
        // The fixture chooses the loopback Host and recalculates the body length.
        // The original OAuth destination and signed audience remain verified above.
        parts.headers.remove(header::HOST);
        parts.headers.remove(header::CONTENT_LENGTH);
        let response = self
            .client
            .request(parts.method, target)
            .headers(parts.headers)
            .body(body)
            .send()
            .await
            .map_err(|err| transport_error("loopback request failed").set_source(err))?;
        let status = response.status();
        let headers = response.headers().clone();
        let body = response
            .bytes()
            .await
            .map_err(|err| transport_error("loopback response failed").set_source(err))?;
        let body = Buffer::from(body);
        let length = body.len() as u64;
        let mut response = Response::new(HttpBody::new(
            futures::stream::iter([Ok(body)]),
            Some(length),
        ));
        *response.status_mut() = status;
        *response.headers_mut() = headers;
        Ok(response)
    }
}

struct Fixture {
    state: Arc<FixtureState>,
    endpoint: String,
    server: JoinHandle<()>,
}

impl Fixture {
    async fn start() -> Self {
        let state = Arc::new(FixtureState {
            verification_key: DecodingKey::from_rsa_components(SYNTHETIC_PUBLIC_MODULUS, "AQAB")
                .unwrap(),
            access_token: format!("synthetic-gcs-token-{}", uuid::Uuid::new_v4()),
            evidence: Mutex::new(Evidence::default()),
        });
        let app = Router::new()
            .route("/token", post(exchange_token))
            .route(STORAGE_PATH, get(read_object))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            state,
            endpoint,
            server,
        }
    }

    fn operator(&self, private_key: &str, mutation: Mutation) -> opendal::Operator {
        let service_account = json!({
            "type": "service_account",
            "project_id": "infimount-signing-test",
            "private_key": private_key,
            "client_email": SERVICE_ACCOUNT,
            "token_uri": TOKEN_ENDPOINT
        });
        // Exercise the application's normalization and credential-present branch.
        // A mistakenly unsigned emulator connection must fail this qualification.
        let operator = build_operator(&Source {
            id: "gcs-signing-fixture".into(),
            name: "Synthetic GCS signing fixture".into(),
            kind: SourceKind::Gcs,
            root: String::new(),
            config: json!({
                "bucket": "signing-lab",
                "endpoint": STORAGE_ENDPOINT,
                "serviceAccountJson": service_account.to_string()
            }),
        })
        .unwrap();
        let transport = LoopbackTransport {
            client: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(REQUEST_TIMEOUT)
                .build()
                .unwrap(),
            endpoint: self.endpoint.clone(),
            state: self.state.clone(),
            mutation,
        };
        operator.with_context(
            OperationContext::new().with_http_transport(HttpTransporter::new(transport)),
        )
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

fn synthetic_private_pem(encoded_pkcs8: &str) -> String {
    let lines = encoded_pkcs8
        .as_bytes()
        .chunks(64)
        .map(|line| std::str::from_utf8(line).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    format!("-----BEGIN PRIVATE KEY-----\n{lines}\n-----END PRIVATE KEY-----\n")
}

#[tokio::test]
async fn gcs_service_account_signature_authorizes_storage_and_reuses_token() {
    let fixture = Fixture::start().await;
    let operator = fixture.operator(
        &synthetic_private_pem(SYNTHETIC_PRIVATE_PKCS8),
        Mutation::None,
    );
    for _ in 0..2 {
        let result = tokio::time::timeout(REQUEST_TIMEOUT, operator.read("proof.txt"))
            .await
            .expect("signed GCS read must finish within fixture timeout")
            .expect("GCS read must use a cryptographically verified token");
        assert_eq!(result.to_vec(), OBJECT_BYTES);
    }
    let evidence = fixture.state.evidence.lock().unwrap();
    assert_eq!(evidence.token_requests, 1, "valid token must be reused");
    assert_eq!(evidence.accepted_assertions, 1);
    assert!(evidence.rejected_assertions.is_empty(), "{evidence:?}");
    assert_eq!(evidence.storage_requests, 2);
    assert_eq!(evidence.rejected_storage_requests, 0);
    assert_eq!(evidence.unexpected_destinations, 0);
}

async fn expect_signature_rejection(private_key: &str, mutation: Mutation) {
    let fixture = Fixture::start().await;
    let operator = fixture.operator(private_key, mutation);
    let result = tokio::time::timeout(REQUEST_TIMEOUT, operator.read("proof.txt"))
        .await
        .expect("rejected GCS assertion must finish within fixture timeout");
    assert!(
        result.is_err(),
        "invalid assertion must not authorize storage"
    );
    let evidence = fixture.state.evidence.lock().unwrap();
    assert_eq!(evidence.token_requests, 1);
    assert_eq!(evidence.accepted_assertions, 0);
    assert_eq!(evidence.rejected_assertions, vec![Rejection::Signature]);
    assert_eq!(evidence.storage_requests, 0);
    assert_eq!(evidence.unexpected_destinations, 0);
    assert_eq!(
        evidence.tampered_assertions,
        usize::from(matches!(mutation, Mutation::AssertionPayload))
    );
}

#[tokio::test]
async fn gcs_wrong_private_key_is_rejected_before_storage() {
    expect_signature_rejection(
        &synthetic_private_pem(SYNTHETIC_WRONG_PRIVATE_PKCS8),
        Mutation::None,
    )
    .await;
}

#[tokio::test]
async fn gcs_tampered_assertion_is_rejected_before_storage() {
    expect_signature_rejection(
        &synthetic_private_pem(SYNTHETIC_PRIVATE_PKCS8),
        Mutation::AssertionPayload,
    )
    .await;
}

// Public, synthetic 2048-bit test keys generated only for this fixture. They
// identify no cloud account and must never be used as real credentials. Keeping
// PKCS8 bytes in base64 avoids requiring OpenSSL or key generation during tests.
const SYNTHETIC_PRIVATE_PKCS8: &str = "MIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQDYmvVvVkLOp25x20tMgvLBa92/9fnn5vQLOAqg3uMrT5O0wdgw0lxVkZagytXPuTLtuShndWkwNIMbcKRwPm8+fzW39qdypmWkRNlfbIkBsI+gq+6yqcdY6zg63tKRb5p3zkg4IC1g0AVom49KVJ3r4RkwCe/niWB5WNTokgYx6yPJpm2nTSaLo3Ki+Vdc93Au4DwluTxvM/CxsWAIR+vG9YMXzl+Uow0/sscK6IAV5Z0QrFJqdsC+TcB+qvjzCZTClR8qN1k3OjBa37CN8JCdu6lW6oNGLHoJed4IubQjC1CKcm82pWcy26ipsnPhD8wtrzKpZNlrJddiTO3SaiTdAgMBAAECggEACvHdh/gsXQPRzVf+2IlfWc2pAUudCo49c5mr09AfW29kb8RBt8nRV5OJMGu/XQUnISLzezLQE1r76vWIoZFODrLf1IFWmbD1vtSpxSwXSioRP9WgNI/mnkQYbcUXj7i7beVS+d8KW/N26n+9wExBRIt1udsur5zd7pPCAlRqkrgOpSdxvGChq9UP+oqr8IuN0f/w7JEuHIQDioQmlFNPKQ3UmtmdLQ6stehfgDDGJ9pUzUiUQvPCGu33iTC87D+IksuwPmDw87mXtsjWkLOSnH08R+u5Ell8HLU0VC6qxsNAkuMhnFc2pv4kZhExdoK7McVBpK1azyLgIpnEV/6zwQKBgQDsw2DVMcWlsxc5q/wgo//SoYbYCFUC4w1kF8B9RujAj1PBqJ8RR7UH5TDA5r5e3FyPNL1qL3l9VJF61jB5PjjsOIxJIVFo7KHfo50q2Sl5XEpsq7HVXA7YTe9wlAviEVIfC7ZmwXRJ0e66J5OAn+ksJBO9yA4aXa2JIic4OLKJ4QKBgQDqNE0GhLryaWbcCNXT3p2uDYqkH7PgDNsh6o6Bi2HCek8uHPPa8jjo+cqLX7U3P0uzF7NDBjnn3ic6ZdugIyxbhEFERLgSBdPYjXjDqgV91h1C6ydJN6ZP91n0Idh1TpmWckW3P+cYLuKybNDeU84rut/hHUBd/sR4WIGhhOsSfQKBgQDF5e07ZjXZcZ95IitFMS905HSsgBJmrlgUENJhJHMJ+QM+PO5waCqF5elhY7091x06yg+FARegTZ6oOP4daYf00rNXsRS2CgynvL9zAD9tZFoFCWJEf4UdAc+gnu5r0KR+tLCKpSrJRUMwsEHXYlJpBeLGX8CCA0k49aYolSOOoQKBgHg6LwxYmMuWdhogYvxnfFR8WR6Vs7Yhg2Bu04cG8UFvnjQS4tATpkla6bIQiKt6z7Z5RSn0CUfRUBv3a/5R8BRu2T5ddIyz9yNkxIjVQApwHwdaRgmdCsBkPwZHVaIqnkeQE9/VayGL+A4WNEbdiKoEPaeHZ6KZBWyuKqWq4S3VAoGBAMk1tu67aG+luI0k0mqF12J1HGPGrKd9wNMC8tNgQhWEt/TYviZOmLszhHjQzzHJWk0gyOBL3yh23iuGEyvhKNVv9mNaVYgZgiS4bUoFEt3Xw16IRXquyWdDqhILD7GGgpJ28C1LGZ4hjSoKF18747M7RhcY2uc32S2XVAvMvqNs";
const SYNTHETIC_PUBLIC_MODULUS: &str = "2Jr1b1ZCzqducdtLTILywWvdv_X55-b0CzgKoN7jK0-TtMHYMNJcVZGWoMrVz7ky7bkoZ3VpMDSDG3CkcD5vPn81t_ancqZlpETZX2yJAbCPoKvusqnHWOs4Ot7SkW-ad85IOCAtYNAFaJuPSlSd6-EZMAnv54lgeVjU6JIGMesjyaZtp00mi6NyovlXXPdwLuA8Jbk8bzPwsbFgCEfrxvWDF85flKMNP7LHCuiAFeWdEKxSanbAvk3Afqr48wmUwpUfKjdZNzowWt-wjfCQnbupVuqDRix6CXneCLm0IwtQinJvNqVnMtuoqbJz4Q_MLa8yqWTZayXXYkzt0mok3Q";
const SYNTHETIC_WRONG_PRIVATE_PKCS8: &str = "MIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQDVcXHhKlsvTXC+4tGiU+72VDyK3g56Bv8nkdPA8z89nR2Op8U2xS4DpRXeDjrJyyiPzGnSQ9QUFs1lBMouHsyqus2AgTUTUETmCuEuYXn858yEaotTkWA+aI1EpQcFkWMg58eE6+D14XBvk1z5gjo7AFNtPpsbtnSabRyFZDuiPFzyT4AHlEeVMhrSTZc/5bOylchhOp7k8DEhOU1APSEkw0J/yovaaJ2M3+Q+xK2WV8+f4jRXfu7s0mrMm+tKdMD3qIHFy5/tufZlRU9iMoZO7bQxnOTFgBN3CmO2PCuUs8ostFXC+ZfEGdp1GZCFPQqRXXmM76FRAqpXmXGRmvTtAgMBAAECggEAXvCiJfSwMJ8ymkXL13ecIEeh0mcpa0/3aMNtvDK2m5JqVkz75PvaFtb0nhwYPDA4r5XOMC/pgrIN1HRH9jHO+dYzmIhgcmHO88A9H2NOXpdAmlnF9XsBo2DgDXuWXvynajiOv+on21bWq1qSDY3Glv3zHfGuDqqevR3xhMfr2qJNAe4nWYFSRSC6DHe0hUoZrCYC6Oht9Wy7AdZkOhMiDYxi1xewbfl7amXBC7ShqmG0u//aHwrqShofIOLORRdPmhZXqSR/y7Y4aRfG2il/2sa7Jnoc47zkDfQ8Wz0+gYtLPBd7OAhBN/6Mo3uUJNQLu0E8S+2tOo+imXcPgBYf5QKBgQDskBHWZCPQjZOP4v26ZwzyMzmnC1KEM2PiEC2CK+X5UifqISvU1BXpxpDNSBjIah3ze94o7nc87C8qFWE4hhsDbn3HcPMrn9qDarfnFNhpQdYJf0VkQIlsV33ezd35Yt24z+wcMH4jMMxHdFU7jMdnVpmc8HjLzEHYuM9liaijAwKBgQDm+xH2LyKf4Qgm3SK7mVbxVsFd8tyi5scVATV4rxdarmU13InV+9RarMmRAEObe+sKrahTZWcf+AKjq2+SkJgM5NvZ9Z0W6EH/gxdReEiO8w7QuGPj1/H5UqOjmtqepMrhtWuA11zta56tjN7tOhNvFsk9fcEXktlqWD9feZiNTwKBgHbaf4vGrlPW/d+Z/T7NDa0WXY3221N+el2XITY4lgfo5hL07Y+1qvjUgeYRphnzbu7pOho4jYH3bE7phPogLqxPtDQjJJmza9cBJDqet4hSwpXs8tFGt4TOhHgP2Mm2iY2UMZ2MI6PMnaX85eHQflMGKJG4JAjIrACWAeWS/z4/AoGBAK46D9BcuYdTXKzD/OD4xyX/xJezC04tOVnUsZq4p6sVBO7dzXKFJCbJUrl3M4firuY9G0zcni71Cjiepegt/SMstdDwfW+7/ZxYK4yeaEy7dh9mFqLUToc8GIbd1a34q7gY+mATEttbZDOQoM7cEbCnxWAGrVG0yR54NkU0GSftAoGBAIysIsyMNrKi/Fb91ZcHHcKUzfr44fzJC7lzKVtlKWK8vU1hTecUjD4OG62rdYNIFD1JNUC9ehByYpt/sDhyc/mjuA2kNJ8qvUvKmLyyKqSLexo2Kxou9TIYlnzqdCQVMMyVaBFc5elvhOOyqOllodFLRvXwhpGdZ6f64/tYLVYa";
