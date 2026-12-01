//! Opt-in, durable, bounded at-least-once publication notifications.
//!
//! The destination and credential belong to operator configuration, never to a
//! request. An event ID is committed with the artifact receipt before delivery.
//! Receivers deduplicate by that ID because a response lost after acceptance
//! can cause another attempt. Terminal results remain in the outbox for 24 hours.
use std::time::Duration;

use futures::StreamExt;
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_TYPE};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::config::{https_url, SecretRef};
use crate::error::{HostedError, Result};
use crate::state::{PublishEvent, SharedState};

const MAX_RESPONSE_BYTES: usize = 16 * 1024;
const MAX_REQUEST_BYTES: usize = 8192;
const MAX_AUTHORIZATION_BYTES: usize = 8192;

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum EventsConfig {
    #[default]
    Disabled,
    Webhook {
        endpoint: String,
        #[serde(default)]
        bearer_token: Option<SecretRef>,
        #[serde(default = "default_interval")]
        interval_seconds: u64,
        #[serde(default = "default_attempts")]
        max_attempts: u32,
        #[serde(default = "default_retry")]
        retry_seconds: u64,
        #[serde(default = "default_timeout")]
        timeout_milliseconds: u64,
    },
}

fn default_interval() -> u64 {
    2
}
fn default_attempts() -> u32 {
    8
}
fn default_retry() -> u64 {
    2
}
fn default_timeout() -> u64 {
    2000
}

impl EventsConfig {
    pub fn enabled(&self) -> bool {
        matches!(self, Self::Webhook { .. })
    }

    pub fn validate(&self) -> Result<()> {
        let Self::Webhook {
            endpoint,
            bearer_token,
            interval_seconds,
            max_attempts,
            retry_seconds,
            timeout_milliseconds,
        } = self
        else {
            return Ok(());
        };
        https_url(endpoint)?;
        if !(1..=60).contains(interval_seconds)
            || !(1..=16).contains(max_attempts)
            || !(1..=300).contains(retry_seconds)
            || !(100..=5000).contains(timeout_milliseconds)
        {
            return Err(HostedError::Config("event delivery limits are invalid"));
        }
        if let Some(secret) = bearer_token {
            secret.validate()?;
        }
        Ok(())
    }
}

pub struct EventDispatcher {
    state: SharedState,
    client: reqwest::Client,
    endpoint: url::Url,
    interval: Duration,
    timeout: Duration,
    max_attempts: u32,
    retry_seconds: u64,
    pending_acknowledgement: tokio::sync::Mutex<Option<EventAcknowledgement>>,
}

struct EventAcknowledgement {
    event_id: String,
    lease_id: String,
    delivered: bool,
    observed_at: u64,
}

impl EventDispatcher {
    pub fn from_config(config: &EventsConfig, state: SharedState) -> Result<Option<Self>> {
        config.validate()?;
        let EventsConfig::Webhook {
            endpoint,
            bearer_token,
            interval_seconds,
            max_attempts,
            retry_seconds,
            timeout_milliseconds,
        } = config
        else {
            return Ok(None);
        };
        let token = bearer_token.as_ref().map(SecretRef::resolve).transpose()?;
        Self::build(
            state,
            https_url(endpoint)?,
            token.as_deref(),
            Duration::from_secs(*interval_seconds),
            Duration::from_millis(*timeout_milliseconds),
            *max_attempts,
            *retry_seconds,
        )
        .map(Some)
    }

    fn build(
        state: SharedState,
        endpoint: url::Url,
        bearer_token: Option<&str>,
        interval: Duration,
        timeout: Duration,
        max_attempts: u32,
        retry_seconds: u64,
    ) -> Result<Self> {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        if let Some(token) = bearer_token {
            if token.is_empty()
                || token.len() > MAX_AUTHORIZATION_BYTES
                || token
                    .bytes()
                    .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
            {
                return Err(HostedError::Config("event delivery credential is invalid"));
            }
            let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
                .map_err(|_| HostedError::Config("event delivery credential is invalid"))?;
            value.set_sensitive(true);
            headers.insert(AUTHORIZATION, value);
        }
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .https_only(endpoint.scheme() == "https")
            .connect_timeout(timeout.min(Duration::from_secs(1)))
            .timeout(timeout)
            .default_headers(headers)
            .build()
            .map_err(|_| HostedError::Config("event delivery client is unavailable"))?;
        Ok(Self {
            state,
            client,
            endpoint,
            interval,
            timeout,
            max_attempts,
            retry_seconds,
            pending_acknowledgement: tokio::sync::Mutex::new(None),
        })
    }

    pub fn spawn(self) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(self.interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                ticker.tick().await;
                // Fixed messages only. A reqwest error includes URLs, and a
                // response body may contain arbitrary provider diagnostics.
                if self
                    .dispatch_once(crate::now_epoch_seconds())
                    .await
                    .is_err()
                {
                    tracing::warn!(
                        operation = "publish_notification",
                        result = "unavailable",
                        "event delivery deferred"
                    );
                }
            }
        })
    }

    /// Deliver at most one event. A durable lease is recorded before network
    /// I/O, so another replica cannot concurrently send the same attempt.
    pub async fn dispatch_once(&self, now: u64) -> Result<bool> {
        // Keep one known response until its result is durably recorded. Local
        // lock contention must not consume another delivery attempt or turn a
        // successful final attempt into an exhausted event. Process loss can
        // still cause a replay, so receivers continue to deduplicate by ID.
        let mut pending = self.pending_acknowledgement.lock().await;
        if let Some(acknowledgement) = pending.as_ref() {
            self.acknowledge(acknowledgement).await?;
            *pending = None;
            return Ok(true);
        }
        let lease_id = Uuid::new_v4().to_string();
        let payload = {
            let mut transaction = self.state.lock().await?;
            let mut changed = false;
            for event in transaction.document.events.values_mut() {
                if event.delivered_at.is_none()
                    && event.failed_at.is_none()
                    && event.leased_until <= now
                    && event.attempts >= self.max_attempts
                {
                    event.failed_at = Some(now);
                    event.lease_id = None;
                    tracing::warn!(operation = "publish_notification", event_id = %event.payload.event_id,
                        result = "exhausted", "notification attempts exhausted");
                    changed = true;
                }
            }
            let selected = transaction.document.events.values_mut().find(|event| {
                event.delivered_at.is_none()
                    && event.failed_at.is_none()
                    && event.leased_until <= now
                    && event.next_attempt_at <= now
                    && event.attempts < self.max_attempts
            });
            let Some(event) = selected else {
                if changed {
                    transaction.commit()?;
                }
                return Ok(false);
            };
            event.attempts += 1;
            event.lease_id = Some(lease_id.clone());
            event.leased_until = now.saturating_add(self.timeout.as_secs().saturating_add(6));
            let payload = event.payload.clone();
            transaction.commit()?;
            payload
        };
        let delivered = self.send(&payload).await;
        let acknowledgement = pending.insert(EventAcknowledgement {
            event_id: payload.event_id,
            lease_id,
            delivered,
            observed_at: now,
        });
        self.acknowledge(acknowledgement).await?;
        *pending = None;
        Ok(true)
    }

    async fn acknowledge(&self, acknowledgement: &EventAcknowledgement) -> Result<()> {
        let mut transaction = self.state.lock().await?;
        let Some(event) = transaction
            .document
            .events
            .get_mut(&acknowledgement.event_id)
        else {
            // A terminal record can have aged out while persistence was down.
            return Ok(());
        };
        if acknowledgement.delivered || event.delivered_at.is_some() {
            // A positive acknowledgement proves delivery of this stable event,
            // even if its lease expired before the state lock became available.
            event
                .delivered_at
                .get_or_insert(acknowledgement.observed_at);
            event.failed_at = None;
            event.lease_id = None;
            event.leased_until = 0;
            return transaction.commit();
        }
        // A stale failure cannot consume or fail a newer replica's attempt.
        if event.lease_id.as_deref() != Some(&acknowledgement.lease_id) {
            return Ok(());
        }
        event.lease_id = None;
        event.leased_until = 0;
        if event.attempts >= self.max_attempts {
            event.failed_at = Some(acknowledgement.observed_at);
            tracing::warn!(operation = "publish_notification", event_id = %event.payload.event_id,
                result = "exhausted", "notification attempts exhausted");
        } else {
            let multiplier = 1_u64
                .checked_shl(event.attempts.saturating_sub(1))
                .unwrap_or(u64::MAX);
            event.next_attempt_at = acknowledgement
                .observed_at
                .saturating_add(self.retry_seconds.saturating_mul(multiplier).min(300));
        }
        transaction.commit()
    }

    async fn send(&self, payload: &PublishEvent) -> bool {
        let Ok(bytes) = serde_json::to_vec(payload) else {
            return false;
        };
        if bytes.len() > MAX_REQUEST_BYTES {
            return false;
        }
        tokio::time::timeout(self.timeout, async {
            let response = self
                .client
                .post(self.endpoint.clone())
                .header("Idempotency-Key", &payload.event_id)
                .body(bytes)
                .send()
                .await
                .map_err(|_| ())?;
            if !response.status().is_success()
                || response
                    .content_length()
                    .is_some_and(|size| size > MAX_RESPONSE_BYTES as u64)
            {
                return Err(());
            }
            let mut total = 0_usize;
            let mut stream = response.bytes_stream();
            while let Some(chunk) = stream.next().await {
                total = total.checked_add(chunk.map_err(|_| ())?.len()).ok_or(())?;
                if total > MAX_RESPONSE_BYTES {
                    return Err(());
                }
            }
            Ok(())
        })
        .await
        .is_ok_and(|result| result.is_ok())
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use axum::http::{HeaderMap as AxumHeaders, StatusCode};
    use axum::routing::post;
    use axum::{Json, Router};
    use serde_json::Value;

    use crate::config::Limits;
    use crate::state::{ReservationKind, ReservationPhase, ReservationRecord, StateConfig};

    async fn published() -> (tempfile::TempDir, SharedState, String) {
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let config = StateConfig::SharedFilesystem {
            root: root.path().into(),
            quotas: vec![],
            retention: vec![],
        };
        let state = SharedState::open(&config).unwrap().unwrap();
        let mut transaction = state.lock().await.unwrap();
        transaction.document.initialized = true;
        transaction.document.fingerprint = "d".repeat(64);
        let id = Uuid::new_v4().to_string();
        transaction
            .reserve(
                &id,
                ReservationRecord {
                    kind: ReservationKind::Upload,
                    owner: "a".repeat(64),
                    storage_id: "storage".into(),
                    path: "tenants/one/runs/run/file".into(),
                    size_bytes: 3,
                    sha256: "f".repeat(64),
                    expires_at: 200,
                    phase: ReservationPhase::Reserved,
                },
                &Limits::default(),
            )
            .unwrap();
        transaction.begin_publication(&id).unwrap();
        transaction
            .complete_publication(&id, None, None, 100, true)
            .unwrap();
        let event_id = transaction.document.events.keys().next().unwrap().clone();
        transaction.commit().unwrap();
        drop(transaction);
        (root, state, event_id)
    }

    fn dispatcher(state: SharedState, endpoint: url::Url, attempts: u32) -> EventDispatcher {
        EventDispatcher::build(
            state,
            endpoint,
            None,
            Duration::from_secs(1),
            Duration::from_secs(1),
            attempts,
            1,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn lost_acknowledgement_retries_the_same_durable_event_id() {
        let (_root, state, event_id) = published().await;
        let received = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let captures = received.clone();
        let route = Router::new().route(
            "/hook",
            post(move |headers: AxumHeaders, Json(payload): Json<Value>| {
                let captures = captures.clone();
                async move {
                    let mut received = captures.lock().unwrap();
                    received.push((headers["Idempotency-Key"].to_str().unwrap().into(), payload));
                    if received.len() < 3 {
                        StatusCode::INTERNAL_SERVER_ERROR
                    } else {
                        StatusCode::NO_CONTENT
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint =
            url::Url::parse(&format!("http://{}/hook", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, route).await.unwrap();
        });
        let worker = dispatcher(state.clone(), endpoint.clone(), 4);
        assert!(worker.dispatch_once(100).await.unwrap());
        assert!(!worker.dispatch_once(100).await.unwrap());
        assert!(worker.dispatch_once(101).await.unwrap());
        assert!(!worker.dispatch_once(102).await.unwrap());
        // A replacement worker on another replica continues the same outbox.
        let replacement = dispatcher(state.clone(), endpoint, 4);
        assert!(replacement.dispatch_once(103).await.unwrap());
        assert!(!replacement.dispatch_once(104).await.unwrap());
        let transaction = state.lock().await.unwrap();
        let event = &transaction.document.events[&event_id];
        assert_eq!(event.attempts, 3);
        assert_eq!(event.delivered_at, Some(103));
        let received = received.lock().unwrap();
        assert_eq!(received.len(), 3);
        for (key, payload) in received.iter() {
            assert_eq!(key, &event_id);
            assert_eq!(payload["event_id"], event_id);
            assert_eq!(payload["event_type"], "artifact.published");
            assert!(payload.get("url").is_none());
        }
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_replicas_claim_one_notification_attempt() {
        let (_root, state, event_id) = published().await;
        let count = Arc::new(AtomicUsize::new(0));
        let captured = count.clone();
        let route = Router::new().route(
            "/hook",
            post(move || {
                let captured = captured.clone();
                async move {
                    captured.fetch_add(1, Ordering::AcqRel);
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    StatusCode::NO_CONTENT
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint =
            url::Url::parse(&format!("http://{}/hook", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, route).await.unwrap();
        });
        let a = dispatcher(state.clone(), endpoint.clone(), 3);
        let b = dispatcher(state.clone(), endpoint, 3);
        let (a, b) = tokio::join!(a.dispatch_once(100), b.dispatch_once(100));
        assert_eq!(usize::from(a.unwrap()) + usize::from(b.unwrap()), 1);
        assert_eq!(count.load(Ordering::Acquire), 1);
        let transaction = state.lock().await.unwrap();
        assert_eq!(transaction.document.events[&event_id].attempts, 1);
        assert!(transaction.document.events[&event_id]
            .delivered_at
            .is_some());
        server.abort();
    }

    #[tokio::test]
    async fn successful_final_attempt_survives_acknowledgement_lock_contention() {
        let (_root, state, event_id) = published().await;
        let count = Arc::new(AtomicUsize::new(0));
        let held = Arc::new(tokio::sync::Mutex::new(
            None::<crate::state::StateTransaction>,
        ));
        let count_for_route = count.clone();
        let held_for_route = held.clone();
        let state_for_route = state.clone();
        let route = Router::new().route(
            "/hook",
            post(move || {
                let count = count_for_route.clone();
                let held = held_for_route.clone();
                let state = state_for_route.clone();
                async move {
                    count.fetch_add(1, Ordering::AcqRel);
                    // Return a real successful response while another operation
                    // prevents the dispatcher from recording it for five seconds.
                    *held.lock().await = Some(state.lock().await.unwrap());
                    StatusCode::NO_CONTENT
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint =
            url::Url::parse(&format!("http://{}/hook", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, route).await.unwrap();
        });
        let worker = dispatcher(state.clone(), endpoint.clone(), 1);
        assert_eq!(
            worker.dispatch_once(100).await,
            Err(HostedError::Unavailable)
        );
        drop(held.lock().await.take());
        let other = dispatcher(state.clone(), endpoint, 1);
        // Another worker may have classified the expired final lease before
        // the original worker can persist its known successful response.
        assert!(!other.dispatch_once(1000).await.unwrap());
        assert!(worker.dispatch_once(1001).await.unwrap());
        assert!(!other.dispatch_once(1002).await.unwrap());
        assert_eq!(count.load(Ordering::Acquire), 1);
        let transaction = state.lock().await.unwrap();
        let event = &transaction.document.events[&event_id];
        assert_eq!(event.attempts, 1);
        assert_eq!(event.delivered_at, Some(100));
        assert_eq!(event.failed_at, None);
        assert_eq!(event.lease_id, None);
        server.abort();
    }

    #[tokio::test]
    async fn stale_failure_cannot_fail_a_new_delivery_attempt() {
        let (_root, state, event_id) = published().await;
        let old_lease = Uuid::new_v4().to_string();
        let new_lease = Uuid::new_v4().to_string();
        {
            let mut transaction = state.lock().await.unwrap();
            let event = transaction.document.events.get_mut(&event_id).unwrap();
            event.attempts = 2;
            event.lease_id = Some(new_lease.clone());
            event.leased_until = 200;
            transaction.commit().unwrap();
        }
        let worker = dispatcher(
            state.clone(),
            url::Url::parse("http://127.0.0.1/hook").unwrap(),
            2,
        );
        worker
            .acknowledge(&EventAcknowledgement {
                event_id: event_id.clone(),
                lease_id: old_lease,
                delivered: false,
                observed_at: 100,
            })
            .await
            .unwrap();
        let transaction = state.lock().await.unwrap();
        let event = &transaction.document.events[&event_id];
        assert_eq!(event.lease_id.as_deref(), Some(new_lease.as_str()));
        assert_eq!(event.leased_until, 200);
        assert_eq!(event.failed_at, None);
    }

    #[tokio::test]
    async fn redirect_is_not_followed_and_terminal_failures_age_out_after_restart() {
        let (_root, state, event_id) = published().await;
        let forwarded = Arc::new(AtomicUsize::new(0));
        let captured = forwarded.clone();
        let route = Router::new()
            .route(
                "/hook",
                post(|| async { (StatusCode::TEMPORARY_REDIRECT, [("Location", "/forward")]) }),
            )
            .route(
                "/forward",
                post(move || {
                    let captured = captured.clone();
                    async move {
                        captured.fetch_add(1, Ordering::AcqRel);
                        StatusCode::NO_CONTENT
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint =
            url::Url::parse(&format!("http://{}/hook", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, route).await.unwrap();
        });
        let worker = dispatcher(state.clone(), endpoint.clone(), 2);
        assert!(worker.dispatch_once(100).await.unwrap());
        assert!(worker.dispatch_once(101).await.unwrap());
        let replacement = dispatcher(state.clone(), endpoint, 2);
        assert!(!replacement.dispatch_once(1000).await.unwrap());
        assert_eq!(forwarded.load(Ordering::Acquire), 0);
        let mut transaction = state.lock().await.unwrap();
        assert_eq!(transaction.document.events[&event_id].failed_at, Some(101));
        transaction.prune(86_500);
        assert!(transaction.document.events.contains_key(&event_id));
        transaction.prune(86_501);
        assert!(!transaction.document.events.contains_key(&event_id));
        transaction.commit().unwrap();
        server.abort();
    }

    #[test]
    fn webhook_configuration_is_opt_in_https_and_bounded() {
        assert!(!EventsConfig::default().enabled());
        let mut config = EventsConfig::Webhook {
            endpoint: "http://127.0.0.1/callback".into(),
            bearer_token: None,
            interval_seconds: 2,
            max_attempts: 8,
            retry_seconds: 2,
            timeout_milliseconds: 2000,
        };
        assert!(config.validate().is_err());
        if let EventsConfig::Webhook { endpoint, .. } = &mut config {
            *endpoint = "https://events.internal/callback".into();
        }
        assert!(config.validate().is_ok());
        if let EventsConfig::Webhook { max_attempts, .. } = &mut config {
            *max_attempts = 17;
        }
        assert!(config.validate().is_err());
    }
}
