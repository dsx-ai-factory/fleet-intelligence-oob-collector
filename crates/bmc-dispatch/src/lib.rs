// Copyright (c) 2025-2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.
//
// SPDX-License-Identifier: Apache-2.0

//! Collector-owned admission control for BMC HTTP requests.

pub mod proxy;

use std::collections::{HashMap, HashSet, VecDeque};
use std::convert::Infallible;
use std::error::Error as StdError;
use std::fmt;
use std::future::Future;
use std::hash::BuildHasher;
use std::num::{NonZeroU32, NonZeroUsize};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use http::HeaderMap;
/// Credentials whose rejection [`RequestGate::execute_classified`] records.
pub use nv_redfish::bmc_http::BmcCredentials;
use nv_redfish::bmc_http::{
    CacheableError, HttpClient, HttpPushUriUpdateRequest, MultipartUpdateRequest,
    RejectedUriReferenceError, RequestError,
};
use nv_redfish::core::{
    AdditionalProperties as Json, BmcError, BmcErrorClass, BoxTryStream, DecodeError,
    ModificationResponse, ODataETag, Repair, SessionCreateResponse, UploadReader,
};
use nv_redfish_dispatcher::{
    BoundedConcurrency, ClockConfig, Completion, CostUnits, FixedCost, FutureWork, Readiness,
    RoundRobin, Runtime, RuntimeConfig, RuntimeHandle, RuntimeOutput, ScheduledWork, Scheduler,
    TokenBucket, TokenBucketConfig, WithCost,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::sync::oneshot;
use url::Url;

type Work = FutureWork<(), Infallible>;
type Queue = Arc<Mutex<VecDeque<ScheduledWork<Work, ()>>>>;
type WorkflowQueues = RoundRobin<Work, ()>;
type CostedWorkflows = FixedCost<Work, WorkflowQueues>;
type RateLimitedEndpoint = TokenBucket<Work, CostedWorkflows>;
type Endpoint = BoundedConcurrency<Work, RateLimitedEndpoint>;
type Root = RoundRobin<Work, WithCost<()>>;
type Handle = RuntimeHandle<(), Infallible, WithCost<()>>;

/// Dispatcher limits applied to every configured BMC endpoint.
#[derive(Clone, Copy, Debug)]
pub struct DispatcherConfig {
    /// Maximum requests executing across all BMCs.
    pub global_max_in_flight: usize,
    /// Maximum requests executing against one BMC.
    pub bmc_max_in_flight: u32,
    /// Sustained requests admitted per second for one BMC.
    pub bmc_requests_per_second: u64,
    /// Initial and maximum token-bucket capacity for one BMC.
    pub bmc_burst: u64,
    /// Maximum queued requests for each workflow on each BMC.
    pub workflow_queue_capacity: usize,
}

/// Invalid dispatcher configuration or endpoint set.
#[derive(Debug)]
pub struct ConfigError(String);

impl fmt::Display for ConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl StdError for ConfigError {}

/// A running dispatcher and its per-endpoint admission gates.
pub struct Dispatcher {
    registry: Mutex<EndpointRegistry>,
    endpoint_config: EndpointConfig,
    lifecycle: Arc<DispatcherLifecycle>,
}

struct EndpointRegistry {
    gates: HashMap<String, EndpointGates>,
    child_ids: HashMap<String, u32>,
}

#[derive(Clone, Copy)]
struct EndpointConfig {
    max_in_flight: NonZeroU32,
    requests_per_second: u64,
    burst: u64,
    queue_capacity: usize,
}

struct DispatcherLifecycle {
    handle: Handle,
}

impl Drop for DispatcherLifecycle {
    fn drop(&mut self) {
        self.handle.graceful_shutdown();
    }
}

impl Dispatcher {
    /// Start one dispatcher runtime for the supplied endpoint identifiers.
    pub fn start(
        config: DispatcherConfig,
        endpoint_ids: impl IntoIterator<Item = String>,
    ) -> Result<Self, ConfigError> {
        let global_max_in_flight = NonZeroUsize::new(config.global_max_in_flight)
            .ok_or_else(|| ConfigError("global_max_in_flight must be greater than zero".into()))?;
        let bmc_max_in_flight = NonZeroU32::new(config.bmc_max_in_flight)
            .ok_or_else(|| ConfigError("bmc_max_in_flight must be greater than zero".into()))?;
        if config.bmc_requests_per_second == 0 {
            return Err(ConfigError(
                "bmc_requests_per_second must be greater than zero".into(),
            ));
        }
        if config.bmc_burst == 0 {
            return Err(ConfigError("bmc_burst must be greater than zero".into()));
        }
        if config.workflow_queue_capacity == 0 {
            return Err(ConfigError(
                "workflow_queue_capacity must be greater than zero".into(),
            ));
        }
        let endpoint_config = EndpointConfig {
            max_in_flight: bmc_max_in_flight,
            requests_per_second: config.bmc_requests_per_second,
            burst: config.bmc_burst,
            queue_capacity: config.workflow_queue_capacity,
        };

        let mut root = Root::new();
        let mut pending_gates = HashMap::new();
        let mut child_ids = HashMap::new();
        for endpoint_id in endpoint_ids {
            if pending_gates.contains_key(&endpoint_id) {
                return Err(ConfigError(format!(
                    "duplicate dispatcher endpoint identifier {endpoint_id:?}"
                )));
            }

            let (endpoint, queues) = build_endpoint(endpoint_config);
            let child_id = root.add_child(endpoint);
            child_ids.insert(endpoint_id.clone(), child_id);
            pending_gates.insert(endpoint_id, queues);
        }

        let mut runtime = Runtime::new(
            RuntimeConfig {
                global_max_in_flight,
                clock: ClockConfig::Wallclock,
            },
            root,
        );
        let handle = runtime.handle();
        tokio::spawn(async move {
            // The runtime emits each deadline once and then parks, so the
            // driver must keep the timer armed while it keeps polling. Queue
            // changes and shutdown wake `runtime.next()` directly.
            let timer = tokio::time::sleep(Duration::ZERO);
            tokio::pin!(timer);
            let mut armed = false;
            loop {
                let output = tokio::select! {
                    output = runtime.next() => output,
                    () = &mut timer, if armed => {
                        armed = false;
                        continue;
                    }
                };
                match output {
                    RuntimeOutput::Work { .. } => {}
                    RuntimeOutput::SleepUntil(when) => {
                        // The runtime emits only a deadline earlier than the
                        // one it retains, or a new one after its previous
                        // deadline passed, so the latest emission is current.
                        timer.as_mut().reset(when.into());
                        armed = true;
                    }
                    RuntimeOutput::Shutdown => break,
                    RuntimeOutput::Runtime(event) => match event {},
                }
            }
        });
        let lifecycle = Arc::new(DispatcherLifecycle { handle });

        let gates = pending_gates
            .into_iter()
            .map(|(id, queues)| {
                let gates =
                    EndpointGates::new(&id, queues, endpoint_config.queue_capacity, &lifecycle);
                (id, gates)
            })
            .collect();

        Ok(Self {
            registry: Mutex::new(EndpointRegistry { gates, child_ids }),
            endpoint_config,
            lifecycle,
        })
    }

    /// Return the inventory admission gate for an endpoint.
    #[must_use]
    pub fn inventory_gate(&self, endpoint_id: &str) -> Option<RequestGate> {
        self.registry
            .lock()
            .ok()?
            .gates
            .get(endpoint_id)
            .filter(|gates| gates.active)
            .map(|gates| gates.inventory.clone())
    }

    /// Return the attestation admission gate for an endpoint.
    #[must_use]
    pub fn attestation_gate(&self, endpoint_id: &str) -> Option<RequestGate> {
        self.registry
            .lock()
            .ok()?
            .gates
            .get(endpoint_id)
            .filter(|gates| gates.active)
            .map(|gates| gates.attestation.clone())
    }

    /// Hold the session queue while an endpoint is published or logging out.
    #[must_use]
    pub fn session_gate(&self, endpoint_id: &str) -> Option<Arc<RequestGate>> {
        self.registry
            .lock()
            .ok()?
            .gates
            .get(endpoint_id)
            .filter(|gates| gates.active)
            .map(|gates| gates.session.clone())
    }

    /// Synchronize between collection cycles. A removed endpoint stays scheduled
    /// for outstanding session clients only, until the next sync after logout.
    pub fn sync_endpoints(
        &self,
        endpoint_ids: impl IntoIterator<Item = String>,
    ) -> Result<(), ConfigError> {
        let mut desired = HashSet::new();
        for endpoint_id in endpoint_ids {
            if !desired.insert(endpoint_id.clone()) {
                return Err(ConfigError(format!(
                    "duplicate dispatcher endpoint identifier {endpoint_id:?}"
                )));
            }
        }

        let mut registry = self
            .registry
            .lock()
            .map_err(|_| ConfigError("dispatcher endpoint registry is unavailable".into()))?;
        let removals = registry
            .child_ids
            .iter()
            .filter(|(id, _)| {
                !desired.contains(*id) && Arc::strong_count(&registry.gates[*id].session) == 1
            })
            .map(|(id, child_id)| (id.clone(), *child_id))
            .collect::<Vec<_>>();
        let additions = desired
            .iter()
            .filter(|id| !registry.child_ids.contains_key(*id))
            .cloned()
            .map(|id| {
                let (endpoint, queues) = build_endpoint(self.endpoint_config);
                (id, endpoint, queues)
            })
            .collect::<Vec<_>>();

        let changes = self
            .lifecycle
            .handle
            .with_root_mut::<Root, _>(|mut root| {
                for (_, child_id) in &removals {
                    if root.remove_child(*child_id).is_none() {
                        return Err(ConfigError(
                            "dispatcher endpoint scheduler is inconsistent".into(),
                        ));
                    }
                }
                Ok(additions
                    .into_iter()
                    .map(|(id, endpoint, queues)| {
                        let child_id = root.add_child(endpoint);
                        (id, child_id, queues)
                    })
                    .collect::<Vec<_>>())
            })
            .ok_or_else(|| ConfigError("dispatcher runtime root is unavailable".into()))??;

        for (id, _) in removals {
            registry.child_ids.remove(&id);
            registry.gates.remove(&id);
        }
        for (id, gates) in &mut registry.gates {
            gates.active = desired.contains(id);
        }
        for (id, child_id, queues) in changes {
            let gates = EndpointGates::new(
                &id,
                queues,
                self.endpoint_config.queue_capacity,
                &self.lifecycle,
            );
            registry.child_ids.insert(id.clone(), child_id);
            registry.gates.insert(id, gates);
        }
        Ok(())
    }

    /// Let every endpoint try its credentials again.
    ///
    /// Call this once at the start of each collection cycle. Credentials are
    /// reloaded per cycle, so each cycle costs a BMC with rejected credentials
    /// at most one failed login per in-flight slot.
    pub fn clear_credential_rejections(&self) {
        let Ok(registry) = self.registry.lock() else {
            return;
        };
        for gates in registry.gates.values() {
            gates.credentials.clear();
        }
    }

    /// Whether the endpoint rejected its credentials since the last
    /// [`Self::clear_credential_rejections`].
    #[must_use]
    pub fn credentials_rejected(&self, endpoint_id: &str) -> bool {
        self.registry.lock().is_ok_and(|registry| {
            registry
                .gates
                .get(endpoint_id)
                .is_some_and(|gates| gates.credentials.is_set())
        })
    }
}

struct EndpointGates {
    active: bool,
    session: Arc<RequestGate>,
    inventory: RequestGate,
    attestation: RequestGate,
    credentials: Arc<CredentialLatch>,
}

impl EndpointGates {
    fn new(
        endpoint_id: &str,
        [inventory, attestation, session]: [Queue; 3],
        capacity: usize,
        lifecycle: &Arc<DispatcherLifecycle>,
    ) -> Self {
        let credentials = Arc::new(CredentialLatch {
            endpoint_id: endpoint_id.to_string(),
            hasher: std::hash::RandomState::new(),
            rejected: Mutex::new(HashSet::new()),
        });
        let make_gate = |queue| RequestGate {
            queue,
            capacity,
            lifecycle: Arc::clone(lifecycle),
            credentials: Arc::clone(&credentials),
        };
        Self {
            active: true,
            session: Arc::new(make_gate(session)),
            inventory: make_gate(inventory),
            attestation: make_gate(attestation),
            credentials,
        }
    }
}

/// Records that a BMC rejected the collector's credentials.
///
/// Every request with rejected credentials is a failed login, and BMCs lock the
/// account after a few of them, which also locks out other clients sharing it.
/// Once set, requests to that BMC with the rejected credentials fail locally
/// until the next cycle; requests with reloaded credentials still try them.
/// All workflow gates of one endpoint share the latch.
struct CredentialLatch {
    endpoint_id: String,
    hasher: std::hash::RandomState,
    /// Fingerprints of rejected credentials, never the credentials themselves.
    rejected: Mutex<HashSet<u64>>,
}

impl CredentialLatch {
    fn rejects(&self, credentials: &BmcCredentials) -> bool {
        let fingerprint = self.hasher.hash_one(credentials);
        self.rejected
            .lock()
            .map_or(true, |rejected| rejected.contains(&fingerprint))
    }

    fn is_set(&self) -> bool {
        self.rejected
            .lock()
            .map_or(true, |rejected| !rejected.is_empty())
    }

    fn reject(&self, credentials: &BmcCredentials) {
        let fingerprint = self.hasher.hash_one(credentials);
        if self
            .rejected
            .lock()
            .is_ok_and(|mut rejected| rejected.insert(fingerprint))
        {
            tracing::warn!(
                endpoint = %self.endpoint_id,
                "BMC rejected credentials; skipping its remaining requests with them until the next cycle"
            );
        }
    }

    fn clear(&self) {
        if let Ok(mut rejected) = self.rejected.lock() {
            rejected.clear();
        }
    }
}

/// Cloneable admission handle for one BMC workflow queue.
#[derive(Clone)]
pub struct RequestGate {
    queue: Queue,
    capacity: usize,
    lifecycle: Arc<DispatcherLifecycle>,
    credentials: Arc<CredentialLatch>,
}

impl RequestGate {
    /// Admit an operation, hold its concurrency slot until completion, and
    /// return the operation's original typed result.
    ///
    /// The credential latch does not apply: use [`Self::execute_classified`]
    /// for operations that authenticate.
    pub async fn execute<T, E>(
        &self,
        operation: impl Future<Output = Result<T, E>>,
    ) -> Result<T, DispatchError<E>> {
        self.admit(operation, None, |_| FailureKind::Permanent)
            .await
    }

    /// [`Self::execute`] for an operation that authenticates with
    /// `credentials`. When `classify` reports
    /// [`FailureKind::CredentialsRejected`], later requests to this endpoint
    /// with the same credentials fail locally until the latch is cleared.
    pub async fn execute_classified<T, E>(
        &self,
        credentials: &BmcCredentials,
        operation: impl Future<Output = Result<T, E>>,
        classify: impl FnOnce(&E) -> FailureKind,
    ) -> Result<T, DispatchError<E>> {
        self.admit(operation, Some(credentials), classify).await
    }

    async fn admit<T, E>(
        &self,
        operation: impl Future<Output = Result<T, E>>,
        credentials: Option<&BmcCredentials>,
        classify: impl FnOnce(&E) -> FailureKind,
    ) -> Result<T, DispatchError<E>> {
        let rejected =
            || credentials.is_some_and(|credentials| self.credentials.rejects(credentials));
        if rejected() {
            return Err(DispatchError::CredentialsRejected);
        }
        let (started_tx, started_rx) = oneshot::channel();
        let (completed_tx, completed_rx) = oneshot::channel::<()>();
        let work: Work = Box::pin(async move {
            if started_tx.send(()).is_ok() {
                let _ = completed_rx.await;
            }
            Ok(Vec::new())
        });

        {
            let mut queue = self.queue.lock().map_err(|_| DispatchError::Unavailable)?;
            if queue.len() >= self.capacity {
                return Err(DispatchError::QueueFull);
            }
            queue.push_back(ScheduledWork::new((), work));
        }
        // Waking the runtime lets the driver admit the queued request.
        let _ = self.lifecycle.handle.with_root_mut::<Root, _>(|_| ());

        started_rx.await.map_err(|_| DispatchError::Unavailable)?;
        // A request queued before another one was rejected must not reach the
        // BMC; dropping `completed_tx` releases its slot.
        if rejected() {
            return Err(DispatchError::CredentialsRejected);
        }
        let result = operation.await;
        if let (Err(error), Some(credentials)) = (&result, credentials)
            && classify(error) == FailureKind::CredentialsRejected
        {
            self.credentials.reject(credentials);
        }
        let _ = completed_tx.send(());
        result.map_err(DispatchError::Transport)
    }

    /// [`Self::execute_classified`] for an idempotent request, which is sent
    /// again after a short backoff when it fails transiently.
    ///
    /// Each attempt is admitted through the gate, so retries respect the
    /// endpoint's rate and concurrency limits, release the slot while waiting,
    /// and stop once its credentials are rejected. Never use this for a
    /// request with side effects.
    pub async fn execute_idempotent<T, E, Fut>(
        &self,
        credentials: &BmcCredentials,
        operation: impl FnMut() -> Fut,
        classify: impl Fn(&E) -> FailureKind,
    ) -> Result<T, DispatchError<E>>
    where
        Fut: Future<Output = Result<T, E>>,
    {
        self.execute_with_retries(credentials, &RETRY_DELAYS, operation, classify)
            .await
    }

    async fn execute_with_retries<T, E, Fut>(
        &self,
        credentials: &BmcCredentials,
        delays: &[Duration],
        mut operation: impl FnMut() -> Fut,
        classify: impl Fn(&E) -> FailureKind,
    ) -> Result<T, DispatchError<E>>
    where
        Fut: Future<Output = Result<T, E>>,
    {
        let mut delays = delays.iter();
        loop {
            let result = self
                .execute_classified(credentials, operation(), &classify)
                .await;
            if let Err(DispatchError::Transport(error)) = &result
                && classify(error) == FailureKind::Transient
                && let Some(delay) = delays.next()
            {
                tokio::time::sleep(with_jitter(*delay)).await;
                continue;
            }
            return result;
        }
    }
}

/// Backoff before each retry of a transiently failed idempotent request.
///
/// Rides out a BMC that briefly times out or sheds load. A longer outage is
/// left to the caller's next collection attempt.
const RETRY_DELAYS: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(2)];

/// Add up to 25% random delay, so requests that failed together do not all
/// retry at the same instant.
fn with_jitter(delay: Duration) -> Duration {
    let random = std::collections::hash_map::RandomState::new().hash_one(());
    delay + delay.mul_f64((random % 1000) as f64 / 4000.0)
}

/// How a failed BMC request affects later requests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureKind {
    /// The BMC rejected the credentials (HTTP 401). Later requests to that BMC
    /// fail locally until the latch is cleared.
    CredentialsRejected,
    /// A timeout, a dropped connection, or an overload response (HTTP 429,
    /// 502, 503 or 504). An idempotent request may be sent again.
    Transient,
    /// Anything else, such as a 403, a 404 or an undecodable body.
    Permanent,
}

/// Classify an nv-redfish transport error.
fn classify_bmc_error<E: BmcError>(error: &E) -> FailureKind {
    match error.error_class() {
        BmcErrorClass::HttpResponse { status: 401 } => FailureKind::CredentialsRejected,
        BmcErrorClass::Transport
        | BmcErrorClass::HttpResponse {
            status: 429 | 502 | 503 | 504,
        } => FailureKind::Transient,
        _ => FailureKind::Permanent,
    }
}

fn build_endpoint(config: EndpointConfig) -> (Endpoint, [Queue; 3]) {
    let queues: [Queue; 3] = Default::default();
    let mut workflows = WorkflowQueues::new();
    for queue in &queues {
        workflows.add_child(QueueLeaf::new(Arc::clone(queue)));
    }

    let costed = FixedCost::new(CostUnits::new(1), workflows);
    let rate_limited = TokenBucket::new(
        Instant::now(),
        TokenBucketConfig {
            capacity: CostUnits::new(config.burst),
            refill_amount: CostUnits::new(config.requests_per_second),
            refill_interval: Duration::from_secs(1),
        },
        costed,
    );
    (
        BoundedConcurrency::new(config.max_in_flight, rate_limited),
        queues,
    )
}

/// Error returned by the admission layer or wrapped HTTP transport.
#[derive(Debug)]
pub enum DispatchError<E> {
    /// The workflow queue reached its configured bound.
    QueueFull,
    /// The dispatcher stopped or its queue became unavailable.
    Unavailable,
    /// The MVP adapter does not support this streaming operation.
    Unsupported,
    /// The BMC rejected the credentials earlier in this cycle, so the request
    /// was not sent.
    CredentialsRejected,
    /// The underlying HTTP client returned an error.
    Transport(E),
}

impl<E: fmt::Display> fmt::Display for DispatchError<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::QueueFull => formatter.write_str("BMC dispatcher queue is full"),
            Self::Unavailable => formatter.write_str("BMC dispatcher is unavailable"),
            Self::Unsupported => formatter.write_str("BMC dispatcher does not support SSE streams"),
            Self::CredentialsRejected => formatter
                .write_str("BMC rejected credentials earlier in this cycle; request was not sent"),
            Self::Transport(error) => error.fmt(formatter),
        }
    }
}

impl<E: StdError + 'static> StdError for DispatchError<E> {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Transport(error) => Some(error),
            Self::QueueFull | Self::Unavailable | Self::Unsupported | Self::CredentialsRejected => {
                None
            }
        }
    }
}

impl<E: BmcError + 'static> BmcError for DispatchError<E> {
    fn response_body(&self) -> Option<&str> {
        match self {
            Self::Transport(error) => error.response_body(),
            _ => None,
        }
    }

    fn into_decode_error(self) -> Result<DecodeError, Self> {
        match self {
            Self::Transport(error) => error.into_decode_error().map_err(Self::Transport),
            other => Err(other),
        }
    }

    fn error_class(&self) -> BmcErrorClass {
        match self {
            Self::Transport(error) => error.error_class(),
            // A rejected admission failed before any response was received.
            // `Other` would let callers treat it as skippable resource data.
            Self::QueueFull | Self::Unavailable => BmcErrorClass::Transport,
            Self::Unsupported => BmcErrorClass::Other,
            // Classify like the 401 that set the latch, so callers treat it as
            // an authentication failure rather than missing resource data.
            Self::CredentialsRejected => BmcErrorClass::HttpResponse { status: 401 },
        }
    }
}

impl<E: CacheableError> CacheableError for DispatchError<E> {
    fn is_cached(&self) -> bool {
        matches!(self, Self::Transport(error) if error.is_cached())
    }

    fn cache_miss() -> Self {
        Self::Transport(E::cache_miss())
    }

    fn cache_error(reason: String) -> Self {
        Self::Transport(E::cache_error(reason))
    }
}

impl<E: RequestError> RequestError for DispatchError<E> {
    fn rejected_uri_reference(error: RejectedUriReferenceError) -> Self {
        Self::Transport(E::rejected_uri_reference(error))
    }
}

/// An `nv-redfish` HTTP client adapter that dispatches every request through
/// one [`RequestGate`].
pub struct DispatchingHttpClient<C> {
    inner: C,
    gate: RequestGate,
    proxy_url: Option<Url>,
    observer: Option<Arc<dyn RequestObserver>>,
}

/// Sees every GET attempt a [`DispatchingHttpClient`] sends, for diagnostics.
/// Each retry is a separate attempt. A read refused before it was sent, for
/// example by the credential latch, is not an attempt.
pub trait RequestObserver: Send + Sync {
    fn observe(&self, request: ObservedRequest);
}

/// One GET attempt and how it ended.
#[derive(Debug)]
pub struct ObservedRequest {
    /// The path and query of the request, without the BMC or proxy host.
    pub path: String,
    /// From sending the request to reading its response, without the time
    /// spent waiting for admission.
    pub elapsed: Duration,
    /// nv-redfish reports the status only of a response it treats as an error.
    pub status: Option<u16>,
    pub outcome: RequestOutcome,
    /// Why the attempt failed, unless the BMC answered with an error status.
    pub error: Option<String>,
    pub body: Option<ObservedBody>,
}

/// A response body.
#[derive(Debug)]
pub enum ObservedBody {
    /// The JSON document of a successful response, before nv-redfish repairs
    /// it. A successful response that isn't JSON fails to decode before the
    /// client can see it, so it has no body.
    Json(Json),
    /// The body of an error response.
    Text(String),
}

/// How a request attempt ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum RequestOutcome {
    Ok,
    HttpError,
    TransportError,
    DecodeError,
    /// An error nv-redfish doesn't classify.
    OtherError,
}

fn observe_read<T, E: BmcError>(
    path: String,
    elapsed: Duration,
    result: &Result<T, E>,
    document: Option<Json>,
) -> ObservedRequest {
    let (outcome, status, error) = match result {
        Ok(_) => (RequestOutcome::Ok, None, None),
        Err(error) => match error.error_class() {
            // The answer to a conditional read; nv-redfish returns its cached
            // copy.
            BmcErrorClass::HttpResponse { status: 304 } => (RequestOutcome::Ok, Some(304), None),
            // The error text only repeats the body, with the BMC's address.
            BmcErrorClass::HttpResponse { status } => {
                (RequestOutcome::HttpError, Some(status), None)
            }
            BmcErrorClass::ResponseParse => {
                (RequestOutcome::DecodeError, None, Some(error.to_string()))
            }
            BmcErrorClass::Transport => (
                RequestOutcome::TransportError,
                None,
                Some(error.to_string()),
            ),
            _ => (RequestOutcome::OtherError, None, Some(error.to_string())),
        },
    };
    let body = match result
        .as_ref()
        .err()
        .and_then(|error| error.response_body())
    {
        Some(text) if !text.is_empty() => Some(ObservedBody::Text(text.to_owned())),
        _ => document.map(ObservedBody::Json),
    };
    ObservedRequest {
        path,
        elapsed,
        status,
        outcome,
        error,
        body,
    }
}

/// Keeps a copy of the document a read receives, before `repair` changes it.
struct CapturingRepair<'a, R> {
    repair: &'a R,
    document: OnceLock<Json>,
}

impl<R: Repair> Repair for CapturingRepair<'_, R> {
    fn repair(&self, document: &mut Json) {
        self.document.get_or_init(|| document.clone());
        self.repair.repair(document);
    }
}

impl<C> DispatchingHttpClient<C> {
    /// Wrap an existing HTTP client with dispatcher admission.
    #[must_use]
    pub const fn new(inner: C, gate: RequestGate) -> Self {
        Self {
            inner,
            gate,
            proxy_url: None,
            observer: None,
        }
    }

    /// Report every GET attempt to `observer`, with its response body.
    #[must_use]
    pub fn with_observer(mut self, observer: Option<Arc<dyn RequestObserver>>) -> Self {
        self.observer = observer;
        self
    }

    /// Route HTTP traffic through this proxy while keeping the logical BMC
    /// origin for Redfish reference validation. Callers supply anonymous BMC
    /// credentials, the Forwarded header, and an mTLS-authenticated inner client.
    #[must_use]
    pub fn with_proxy_url(mut self, proxy_url: Option<Url>) -> Self {
        self.proxy_url = proxy_url;
        self
    }

    fn transport_url(&self, url: Url) -> Url {
        match &self.proxy_url {
            Some(proxy) => {
                let mut routed = proxy.clone();
                routed.set_path(url.path());
                routed.set_query(url.query());
                routed
            }
            None => url,
        }
    }
}

impl<C: HttpClient> DispatchingHttpClient<C> {
    /// A 401 to a request carrying `credentials` sets the endpoint's
    /// credential latch for them.
    async fn dispatch<T>(
        &self,
        credentials: Option<&BmcCredentials>,
        request: impl Future<Output = Result<T, C::Error>>,
    ) -> Result<T, DispatchError<C::Error>> {
        self.gate
            .admit(request, credentials, |error| {
                classify_transport_error(error, credentials)
            })
            .await
    }

    /// [`Self::dispatch`] for a read, which is retried after a transient
    /// failure.
    async fn dispatch_read<T, Fut>(
        &self,
        credentials: &BmcCredentials,
        request: impl FnMut() -> Fut,
    ) -> Result<T, DispatchError<C::Error>>
    where
        Fut: Future<Output = Result<T, C::Error>>,
    {
        self.gate
            .execute_idempotent(credentials, request, |error| {
                classify_transport_error(error, Some(credentials))
            })
            .await
    }
}

// Anonymous Redfish requests authenticate at the proxy with mTLS. An HTTP 401
// from that hop must not latch or reload local BMC passwords.
fn classify_transport_error<E: BmcError>(
    error: &E,
    credentials: Option<&BmcCredentials>,
) -> FailureKind {
    match classify_bmc_error(error) {
        FailureKind::CredentialsRejected
            if matches!(credentials, Some(BmcCredentials::Anonymous)) =>
        {
            FailureKind::Permanent
        }
        kind => kind,
    }
}

impl<C: HttpClient> HttpClient for DispatchingHttpClient<C>
where
    C::Error: Send + Sync + 'static,
{
    type Error = DispatchError<C::Error>;

    async fn get<T>(
        &self,
        url: Url,
        credentials: &BmcCredentials,
        etag: Option<ODataETag>,
        custom_headers: &HeaderMap,
        repair: &impl Repair,
    ) -> Result<T, Self::Error>
    where
        T: DeserializeOwned + Send + Sync,
    {
        let Some(observer) = self.observer.as_deref() else {
            let url = self.transport_url(url);
            return self
                .dispatch_read(credentials, || {
                    self.inner.get(
                        url.clone(),
                        credentials,
                        etag.clone(),
                        custom_headers,
                        repair,
                    )
                })
                .await;
        };
        let path = match url.query() {
            Some(query) => format!("{}?{query}", url.path()),
            None => url.path().to_owned(),
        };
        let url = self.transport_url(url);
        let (url, etag, path) = (&url, &etag, &path);
        self.dispatch_read(credentials, || async move {
            let capture = CapturingRepair {
                repair,
                document: OnceLock::new(),
            };
            let started = Instant::now();
            let result = self
                .inner
                .get(
                    url.clone(),
                    credentials,
                    etag.clone(),
                    custom_headers,
                    &capture,
                )
                .await;
            let document = capture.document.into_inner();
            observer.observe(observe_read(
                path.clone(),
                started.elapsed(),
                &result,
                document,
            ));
            result
        })
        .await
    }

    async fn poll<T>(
        &self,
        url: Url,
        credentials: &BmcCredentials,
        custom_headers: &HeaderMap,
    ) -> Result<ModificationResponse<T>, Self::Error>
    where
        T: DeserializeOwned + Send + Sync,
    {
        let url = self.transport_url(url);
        self.dispatch_read(credentials, || {
            self.inner.poll(url.clone(), credentials, custom_headers)
        })
        .await
    }

    async fn post<B, T>(
        &self,
        url: Url,
        body: &B,
        credentials: &BmcCredentials,
        custom_headers: &HeaderMap,
    ) -> Result<ModificationResponse<T>, Self::Error>
    where
        B: Serialize + Send + Sync,
        T: DeserializeOwned + Send + Sync,
    {
        let url = self.transport_url(url);
        self.dispatch(
            Some(credentials),
            self.inner.post(url, body, credentials, custom_headers),
        )
        .await
    }

    async fn post_session<B, T>(
        &self,
        url: Url,
        body: &B,
        custom_headers: &HeaderMap,
    ) -> Result<SessionCreateResponse<T>, Self::Error>
    where
        B: Serialize + Send + Sync,
        T: DeserializeOwned + Send + Sync,
    {
        let url = self.transport_url(url);
        self.dispatch(None, self.inner.post_session(url, body, custom_headers))
            .await
    }

    async fn post_multipart_update<U, V, T>(
        &self,
        url: Url,
        request: MultipartUpdateRequest<'_, U, V>,
        credentials: &BmcCredentials,
        custom_headers: &HeaderMap,
    ) -> Result<ModificationResponse<T>, Self::Error>
    where
        U: UploadReader,
        T: DeserializeOwned + Send + Sync,
        V: Serialize + Send + Sync,
    {
        let url = self.transport_url(url);
        self.dispatch(
            Some(credentials),
            self.inner
                .post_multipart_update(url, request, credentials, custom_headers),
        )
        .await
    }

    async fn post_http_push_uri_update<U, T>(
        &self,
        url: Url,
        request: HttpPushUriUpdateRequest<U>,
        credentials: &BmcCredentials,
        custom_headers: &HeaderMap,
    ) -> Result<ModificationResponse<T>, Self::Error>
    where
        U: UploadReader,
        T: DeserializeOwned + Send + Sync,
    {
        let url = self.transport_url(url);
        self.dispatch(
            Some(credentials),
            self.inner
                .post_http_push_uri_update(url, request, credentials, custom_headers),
        )
        .await
    }

    async fn patch<B, T>(
        &self,
        url: Url,
        etag: ODataETag,
        body: &B,
        credentials: &BmcCredentials,
        custom_headers: &HeaderMap,
    ) -> Result<ModificationResponse<T>, Self::Error>
    where
        B: Serialize + Send + Sync,
        T: DeserializeOwned + Send + Sync,
    {
        let url = self.transport_url(url);
        self.dispatch(
            Some(credentials),
            self.inner
                .patch(url, etag, body, credentials, custom_headers),
        )
        .await
    }

    async fn delete<T>(
        &self,
        url: Url,
        credentials: &BmcCredentials,
        custom_headers: &HeaderMap,
    ) -> Result<ModificationResponse<T>, Self::Error>
    where
        T: DeserializeOwned + Send + Sync,
    {
        let url = self.transport_url(url);
        self.dispatch(
            Some(credentials),
            self.inner.delete(url, credentials, custom_headers),
        )
        .await
    }

    async fn sse<T: Sized + for<'de> Deserialize<'de> + Send>(
        &self,
        _url: Url,
        _credentials: &BmcCredentials,
        _custom_headers: &HeaderMap,
    ) -> Result<BoxTryStream<T, Self::Error>, Self::Error> {
        Err(DispatchError::Unsupported)
    }
}

struct QueueLeaf {
    queue: Queue,
}

impl QueueLeaf {
    const fn new(queue: Queue) -> Self {
        Self { queue }
    }
}

impl Scheduler<Work> for QueueLeaf {
    type Meta = ();

    fn update_ready(&mut self, _now: Instant) -> Readiness {
        match self.queue.lock() {
            Ok(queue) if !queue.is_empty() => Readiness::ready(None),
            Ok(_) | Err(_) => Readiness::not_ready(None),
        }
    }

    fn take_next(&mut self) -> Option<ScheduledWork<Work, Self::Meta>> {
        self.queue.lock().ok()?.pop_front()
    }

    fn on_complete(&mut self, _completion: Completion<Self::Meta>) {}

    fn register_queue_event_sink(&mut self, _sink: nv_redfish_dispatcher::QueueEventSink) {}
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use nv_redfish::bmc_http::BmcCredentials;
    use nv_redfish::core::{BmcError, BmcErrorClass};

    use super::{DispatchError, Dispatcher, DispatcherConfig};

    #[derive(Debug)]
    struct UnavailableResponse;

    impl std::fmt::Display for UnavailableResponse {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("503 Service Unavailable")
        }
    }

    impl std::error::Error for UnavailableResponse {}

    impl BmcError for UnavailableResponse {
        fn error_class(&self) -> BmcErrorClass {
            BmcErrorClass::HttpResponse { status: 503 }
        }
    }

    #[test]
    fn admission_failures_classify_as_transport() {
        type Error = DispatchError<UnavailableResponse>;

        assert_eq!(
            Error::Transport(UnavailableResponse).error_class(),
            BmcErrorClass::HttpResponse { status: 503 }
        );
        assert_eq!(Error::QueueFull.error_class(), BmcErrorClass::Transport);
        assert_eq!(Error::Unavailable.error_class(), BmcErrorClass::Transport);
        assert_eq!(Error::Unsupported.error_class(), BmcErrorClass::Other);
        assert_eq!(
            Error::CredentialsRejected.error_class(),
            BmcErrorClass::HttpResponse { status: 401 },
            "a skipped request reports the authentication failure that caused it"
        );
    }

    #[derive(Debug)]
    struct StatusResponse(u16);

    impl std::fmt::Display for StatusResponse {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(formatter, "HTTP {}", self.0)
        }
    }

    impl std::error::Error for StatusResponse {}

    impl BmcError for StatusResponse {
        fn error_class(&self) -> BmcErrorClass {
            BmcErrorClass::HttpResponse { status: self.0 }
        }
    }

    #[test]
    fn classifies_bmc_failures() {
        use super::FailureKind::{CredentialsRejected, Permanent, Transient};

        for (status, expected) in [
            (401, CredentialsRejected),
            (403, Permanent),
            (404, Permanent),
            (500, Permanent),
            (429, Transient),
            (502, Transient),
            (503, Transient),
            (504, Transient),
        ] {
            assert_eq!(
                super::classify_bmc_error(&StatusResponse(status)),
                expected,
                "HTTP {status}"
            );
        }
    }

    #[tokio::test]
    async fn retries_only_transient_failures_within_budget() {
        use super::FailureKind::{CredentialsRejected, Permanent, Transient};

        let delays = [Duration::from_millis(1); 2];
        // Scenario, attempt outcomes, expected attempts, expected success.
        type Case<'a> = (&'a str, &'a [Result<(), super::FailureKind>], usize, bool);
        let cases: [Case<'_>; 5] = [
            ("succeeds first", &[Ok(())], 1, true),
            ("recovers after a blip", &[Err(Transient), Ok(())], 2, true),
            (
                "gives up after the budget",
                &[Err(Transient), Err(Transient), Err(Transient), Ok(())],
                3,
                false,
            ),
            (
                "does not retry a permanent failure",
                &[Err(Permanent), Ok(())],
                1,
                false,
            ),
            (
                "does not retry a 401",
                &[Err(CredentialsRejected), Ok(())],
                1,
                false,
            ),
        ];
        for (scenario, outcomes, expected_attempts, succeeds) in cases {
            let dispatcher =
                Dispatcher::start(config(), ["bmc-1".to_string()]).expect("dispatcher");
            let gate = dispatcher.inventory_gate("bmc-1").expect("gate");
            let attempts = AtomicUsize::new(0);
            let result = gate
                .execute_with_retries(
                    &BmcCredentials::new("user".into(), "password".into()),
                    &delays,
                    || {
                        let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                        std::future::ready(outcomes[attempt])
                    },
                    |kind: &super::FailureKind| *kind,
                )
                .await;
            assert_eq!(
                attempts.load(Ordering::SeqCst),
                expected_attempts,
                "{scenario}"
            );
            assert_eq!(result.is_ok(), succeeds, "{scenario}");
        }
    }

    #[tokio::test]
    async fn credential_rejection_stops_requests_with_those_credentials_until_cleared() {
        let old = BmcCredentials::new("user".into(), "old".into());
        let new = BmcCredentials::new("user".into(), "new".into());
        let dispatcher = Dispatcher::start(config(), ["bmc-1".to_string(), "bmc-2".to_string()])
            .expect("dispatcher");
        let inventory = dispatcher.inventory_gate("bmc-1").expect("inventory gate");
        let attestation = dispatcher
            .attestation_gate("bmc-1")
            .expect("attestation gate");
        let sent = Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();

        let rejected_gate = inventory.clone();
        let rejected = tokio::spawn(async move {
            rejected_gate
                .execute_classified(
                    &BmcCredentials::new("user".into(), "old".into()),
                    async move {
                        let _ = started_tx.send(());
                        let _ = release_rx.await;
                        Err::<(), _>(StatusResponse(401))
                    },
                    super::classify_bmc_error,
                )
                .await
        });
        started_rx.await.expect("rejected request started");

        // Queued behind the 401 on the other workflow, before the latch is set.
        let queued_sent = Arc::clone(&sent);
        let queued_gate = attestation.clone();
        let queued_credentials = old.clone();
        let queued = tokio::spawn(async move {
            queued_gate
                .execute_classified(
                    &queued_credentials,
                    async move {
                        queued_sent.fetch_add(1, Ordering::SeqCst);
                        Ok::<_, Infallible>(())
                    },
                    |_| super::FailureKind::Permanent,
                )
                .await
        });
        for _ in 0..100 {
            if attestation.queue.lock().expect("queue").len() == 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(attestation.queue.lock().expect("queue").len(), 1);

        let _ = release_tx.send(());
        assert!(matches!(
            rejected.await.expect("task"),
            Err(DispatchError::Transport(StatusResponse(401)))
        ));
        assert!(matches!(
            queued.await.expect("task"),
            Err(DispatchError::CredentialsRejected)
        ));
        let send = |credentials| {
            inventory.execute_classified(
                credentials,
                async {
                    sent.fetch_add(1, Ordering::SeqCst);
                    Ok::<_, Infallible>(())
                },
                |_| super::FailureKind::Permanent,
            )
        };
        assert!(matches!(
            send(&old).await,
            Err(DispatchError::CredentialsRejected)
        ));
        assert_eq!(sent.load(Ordering::SeqCst), 0, "no request reached bmc-1");
        send(&new).await.expect("reloaded credentials are tried");
        assert_eq!(sent.load(Ordering::SeqCst), 1);
        assert!(dispatcher.credentials_rejected("bmc-1"));

        dispatcher
            .inventory_gate("bmc-2")
            .expect("other endpoint")
            .execute(async { Ok::<_, Infallible>(()) })
            .await
            .expect("other endpoints are unaffected");

        dispatcher.clear_credential_rejections();
        assert!(!dispatcher.credentials_rejected("bmc-1"));
        send(&old)
            .await
            .expect("the next cycle tries the credentials again");
    }

    fn config() -> DispatcherConfig {
        DispatcherConfig {
            global_max_in_flight: 2,
            bmc_max_in_flight: 1,
            bmc_requests_per_second: 100,
            bmc_burst: 100,
            workflow_queue_capacity: 8,
        }
    }

    #[tokio::test]
    async fn resumes_queued_requests_after_burst_is_exhausted() {
        let dispatcher = Dispatcher::start(
            DispatcherConfig {
                bmc_requests_per_second: 20,
                bmc_burst: 1,
                ..config()
            },
            ["bmc-1".to_string()],
        )
        .expect("dispatcher");
        let gate = dispatcher.inventory_gate("bmc-1").expect("gate");

        tokio::time::timeout(Duration::from_secs(2), async {
            for _ in 0..6 {
                gate.execute(async { Ok::<_, Infallible>(()) })
                    .await
                    .expect("request");
            }
        })
        .await
        .expect("queue notifications must not discard token-refill deadlines");
    }

    #[tokio::test]
    async fn keeps_later_refill_deadline_after_earlier_one_expires() {
        // Each refill admits one request and immediately yields the next
        // refill deadline, racing the expired timer for the earlier one.
        let dispatcher = Dispatcher::start(
            DispatcherConfig {
                global_max_in_flight: 8,
                bmc_max_in_flight: 8,
                bmc_requests_per_second: 20,
                bmc_burst: 1,
                ..config()
            },
            ["bmc-1".to_string()],
        )
        .expect("dispatcher");
        let gate = dispatcher.inventory_gate("bmc-1").expect("gate");

        let requests = (0..8).map(|_| {
            let gate = gate.clone();
            tokio::spawn(async move { gate.execute(async { Ok::<_, Infallible>(()) }).await })
        });
        tokio::time::timeout(Duration::from_secs(3), futures::future::join_all(requests))
            .await
            .expect("each emitted refill deadline must be kept until it fires")
            .into_iter()
            .for_each(|result| {
                result.expect("task").expect("request");
            });
    }

    #[tokio::test]
    async fn serves_other_endpoints_while_waiting_for_token_refill() {
        let dispatcher = Dispatcher::start(
            DispatcherConfig {
                global_max_in_flight: 1,
                bmc_requests_per_second: 1,
                bmc_burst: 1,
                ..config()
            },
            ["bmc-1".to_string(), "bmc-2".to_string()],
        )
        .expect("dispatcher");
        let first = dispatcher.inventory_gate("bmc-1").expect("first gate");
        let second = dispatcher.inventory_gate("bmc-2").expect("second gate");

        first
            .execute(async { Ok::<_, Infallible>(()) })
            .await
            .expect("first request");
        let waiting_gate = first.clone();
        let waiting = tokio::spawn(async move {
            waiting_gate
                .execute(async { Ok::<_, Infallible>(()) })
                .await
        });
        for _ in 0..100 {
            if first.queue.lock().expect("queue").len() == 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(first.queue.lock().expect("queue").len(), 1);

        tokio::time::timeout(Duration::from_millis(500), async {
            second
                .execute(async { Ok::<_, Infallible>(()) })
                .await
                .expect("second endpoint must not wait for the first endpoint's refill");
        })
        .await
        .expect("other endpoints must make progress before token refill");
        tokio::time::timeout(Duration::from_secs(2), waiting)
            .await
            .expect("rate-limited request must resume")
            .expect("task")
            .expect("rate-limited request");
    }

    #[tokio::test]
    async fn enforces_per_endpoint_concurrency() {
        let dispatcher = Dispatcher::start(config(), ["bmc-1".to_string()]).expect("dispatcher");
        let gate = dispatcher.inventory_gate("bmc-1").expect("gate");
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));

        let operations = (0..3).map(|_| {
            let gate = gate.clone();
            let active = Arc::clone(&active);
            let peak = Arc::clone(&peak);
            tokio::spawn(async move {
                gate.execute(async {
                    let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    active.fetch_sub(1, Ordering::SeqCst);
                    Ok::<_, Infallible>(())
                })
                .await
            })
        });

        for operation in operations {
            operation.await.expect("task").expect("operation");
        }
        assert_eq!(peak.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn provides_gates_for_all_workflows() {
        let dispatcher = Dispatcher::start(config(), ["bmc-1".to_string()]).expect("dispatcher");
        assert!(dispatcher.inventory_gate("bmc-1").is_some());
        assert!(dispatcher.attestation_gate("bmc-1").is_some());
        assert!(dispatcher.session_gate("bmc-1").is_some());
        assert!(dispatcher.inventory_gate("missing").is_none());
    }

    #[tokio::test]
    async fn shares_endpoint_limit_across_workflows() {
        let dispatcher = Dispatcher::start(config(), ["bmc-1".to_string()]).expect("dispatcher");
        let inventory = dispatcher.inventory_gate("bmc-1").expect("inventory gate");
        let attestation = dispatcher
            .attestation_gate("bmc-1")
            .expect("attestation gate");
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));

        let run = |gate: super::RequestGate| {
            let active = Arc::clone(&active);
            let peak = Arc::clone(&peak);
            tokio::spawn(async move {
                gate.execute(async {
                    let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    active.fetch_sub(1, Ordering::SeqCst);
                    Ok::<_, Infallible>(())
                })
                .await
            })
        };

        let inventory_task = run(inventory);
        let attestation_task = run(attestation);
        let session_task = run((*dispatcher.session_gate("bmc-1").unwrap()).clone());
        inventory_task.await.expect("task").expect("inventory");
        attestation_task.await.expect("task").expect("attestation");
        session_task.await.expect("task").expect("session");
        assert_eq!(peak.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn cloned_gate_keeps_dispatcher_running() {
        let dispatcher = Dispatcher::start(config(), ["bmc-1".to_string()]).expect("dispatcher");
        let gate = dispatcher.inventory_gate("bmc-1").expect("gate");
        drop(dispatcher);

        tokio::time::timeout(
            Duration::from_millis(250),
            gate.execute(async { Ok::<_, Infallible>(()) }),
        )
        .await
        .expect("gate must not hang after its dispatcher owner is dropped")
        .expect("operation");
    }

    #[tokio::test]
    async fn rejects_work_when_workflow_queue_is_full() {
        let mut limited = config();
        limited.global_max_in_flight = 1;
        limited.workflow_queue_capacity = 1;
        let dispatcher = Dispatcher::start(limited, ["bmc-1".to_string()]).expect("dispatcher");
        let gate = dispatcher.inventory_gate("bmc-1").expect("gate");
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();

        let first_gate = gate.clone();
        let first = tokio::spawn(async move {
            first_gate
                .execute(async move {
                    let _ = started_tx.send(());
                    let _ = release_rx.await;
                    Ok::<_, Infallible>(())
                })
                .await
        });
        started_rx.await.expect("first request started");

        let second_gate = gate.clone();
        let second =
            tokio::spawn(
                async move { second_gate.execute(async { Ok::<_, Infallible>(()) }).await },
            );
        for _ in 0..100 {
            if gate.queue.lock().expect("queue").len() == 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(gate.queue.lock().expect("queue").len(), 1);

        let rejected = gate.execute(async { Ok::<_, Infallible>(()) }).await;
        assert!(matches!(rejected, Err(DispatchError::QueueFull)));

        let _ = release_tx.send(());
        first.await.expect("first task").expect("first request");
        second.await.expect("second task").expect("second request");
    }

    #[tokio::test]
    async fn retired_session_can_log_out_before_its_queue_is_pruned() {
        let dispatcher = Dispatcher::start(config(), []).unwrap();
        dispatcher.sync_endpoints(["bmc".into()]).unwrap();
        let session = dispatcher.session_gate("bmc").unwrap();
        dispatcher.sync_endpoints([]).unwrap();
        assert!(dispatcher.session_gate("bmc").is_none());
        assert!(dispatcher.inventory_gate("bmc").is_none());
        tokio::time::timeout(
            Duration::from_secs(1),
            session.execute(async { Ok::<_, Infallible>(()) }),
        )
        .await
        .unwrap()
        .unwrap();
        drop(session);
        dispatcher.sync_endpoints([]).unwrap();
        assert!(dispatcher.registry.lock().unwrap().child_ids.is_empty());
    }

    #[tokio::test]
    async fn synchronizes_endpoint_membership() {
        let dispatcher = Dispatcher::start(config(), ["bmc-1".to_string()]).expect("dispatcher");

        dispatcher
            .sync_endpoints(["bmc-2".to_string()])
            .expect("sync endpoints");

        assert!(dispatcher.inventory_gate("bmc-1").is_none());
        let gate = dispatcher.inventory_gate("bmc-2").expect("new endpoint");
        gate.execute(async { Ok::<_, Infallible>(()) })
            .await
            .expect("new endpoint request");
    }
}
