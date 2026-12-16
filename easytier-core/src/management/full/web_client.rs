use std::collections::HashSet;
use std::sync::{
    Arc, Weak,
    atomic::{AtomicBool, AtomicU8, Ordering},
};

use async_trait::async_trait;
use easytier_proto::{
    rpc_types::controller::BaseController,
    web::{
        DeviceOsInfo, GetFeatureRequest, GetFeatureResponse, HeartbeatAuthState, HeartbeatRequest,
        HeartbeatResponse, RuntimeControl, WebServerServiceClientFactory,
    },
};
use tokio::{sync::Mutex, task::JoinSet};
use tokio_util::task::AbortOnDropHandle;
use url::Url;

use crate::{
    connectivity::protocol::raw::TunnelDialer,
    foundation::time,
    instance::{CoreInstance, CoreInstanceHost, manager::InstanceFactory},
    rpc::{bidirect::BidirectRpcManager, service_registry::ServiceRegistry},
    tunnel::{Tunnel, web_security},
};

#[cfg(not(feature = "management"))]
use super::register_web_client_rpc;
use super::{ConfigFileStorage, DaemonGuard, InstanceManager, InstanceMutationHooks};
#[cfg(feature = "management")]
use super::{LoggerControl, register_management_rpc};

const RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);
const AUTH_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
// Keep retry ownership in this loop when transport or protocol handshakes stall.
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);
const FEATURE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
const PROTOCOL_STAGGER_DELAY: std::time::Duration = std::time::Duration::from_millis(600);
const MAX_CONCURRENT_PROTOCOL_DIALS: usize = 4;
const DEFAULT_HEARTBEAT_INTERVAL_MS: u32 = 3_500;
const DEFAULT_HEARTBEAT_TIMEOUT_MS: u32 = 15_000;
const MIN_HEARTBEAT_INTERVAL_MS: u32 = 1_000;
const MAX_HEARTBEAT_INTERVAL_MS: u32 = 60_000;
const MIN_HEARTBEAT_TIMEOUT_MS: u32 = 5_000;
const MAX_HEARTBEAT_TIMEOUT_MS: u32 = 120_000;
const MIN_HEARTBEAT_TIMEOUT_MARGIN_MS: u32 = 5_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HeartbeatPolicy {
    interval: std::time::Duration,
    timeout_ms: i32,
}

impl Default for HeartbeatPolicy {
    fn default() -> Self {
        Self {
            interval: std::time::Duration::from_millis(DEFAULT_HEARTBEAT_INTERVAL_MS.into()),
            timeout_ms: DEFAULT_HEARTBEAT_TIMEOUT_MS as i32,
        }
    }
}

impl HeartbeatPolicy {
    fn from_response(response: &HeartbeatResponse) -> (Self, bool) {
        let requested_interval = response
            .heartbeat_interval_ms
            .unwrap_or(DEFAULT_HEARTBEAT_INTERVAL_MS);
        let requested_timeout = response
            .heartbeat_timeout_ms
            .unwrap_or(DEFAULT_HEARTBEAT_TIMEOUT_MS);
        let interval_ms =
            requested_interval.clamp(MIN_HEARTBEAT_INTERVAL_MS, MAX_HEARTBEAT_INTERVAL_MS);
        let timeout_ms = requested_timeout
            .clamp(MIN_HEARTBEAT_TIMEOUT_MS, MAX_HEARTBEAT_TIMEOUT_MS)
            .max(interval_ms.saturating_add(MIN_HEARTBEAT_TIMEOUT_MARGIN_MS));
        (
            Self {
                interval: std::time::Duration::from_millis(interval_ms.into()),
                timeout_ms: timeout_ms as i32,
            },
            interval_ms != requested_interval || timeout_ms != requested_timeout,
        )
    }

    fn controller(self) -> BaseController {
        BaseController {
            timeout_ms: self.timeout_ms,
            ..Default::default()
        }
    }

    fn remaining_interval(self, elapsed: std::time::Duration) -> Option<std::time::Duration> {
        self.interval
            .checked_sub(elapsed)
            .filter(|delay| !delay.is_zero())
    }
}

async fn connect_config_server(
    connector: &dyn TunnelDialer,
    timeout: std::time::Duration,
) -> anyhow::Result<Box<dyn Tunnel>> {
    time::timeout(timeout, connector.connect())
        .await
        .map_err(|_| anyhow::anyhow!("config-server connection timed out after {timeout:?}"))?
}

fn redact_url_for_log(url: &Url) -> Url {
    let mut sanitized = url.clone();
    sanitized.set_query(None);
    sanitized.set_fragment(None);
    let _ = sanitized.set_password(None);
    let _ = sanitized.set_username("");
    sanitized
}

fn strip_ws_trailing_token_segment(url: &mut Url) {
    let prefix = {
        let path = url.path().trim_end_matches('/');
        match path.rfind('/') {
            Some(0) | None => "/".to_owned(),
            Some(pos) => path[..pos].to_owned(),
        }
    };
    url.set_path(&prefix);
}

fn decode_last_path_segment(url: &Url) -> anyhow::Result<Option<String>> {
    let Some(segment) = url.path_segments().and_then(|mut segments| segments.next_back()) else {
        return Ok(None);
    };
    if segment.is_empty() {
        return Ok(None);
    }
    let decoded = percent_encoding::percent_decode_str(segment)
        .decode_utf8()
        .map_err(|error| anyhow::anyhow!("failed to decode config server token: {error}"))?;
    Ok(Some(decoded.into_owned()))
}

fn parse_single_endpoint(
    raw: &str,
    explicit_token: Option<&str>,
    supports_scheme: impl FnOnce(&Url) -> bool,
) -> anyhow::Result<ConfigServerEndpoint> {
    let endpoint = Url::parse(raw.trim())
        .map_err(|error| anyhow::anyhow!("failed to parse config server URL: {error}"))?;
    if !supports_scheme(&endpoint) {
        anyhow::bail!("unsupported config server scheme: {}", endpoint.scheme());
    }
    if endpoint.host_str().is_none() {
        anyhow::bail!("config server URL must contain a host");
    }
    if !endpoint.username().is_empty() || endpoint.password().is_some() {
        anyhow::bail!("config server URL must not contain userinfo");
    }
    if endpoint.fragment().is_some() {
        anyhow::bail!("config server URL must not contain a fragment");
    }

    let is_ws = matches!(endpoint.scheme(), "ws" | "wss");
    let mut connect_url = endpoint;
    let token = if let Some(explicit) = explicit_token {
        let explicit = explicit.trim();
        if explicit.is_empty() {
            anyhow::bail!("empty token");
        }
        if is_ws {
            if decode_last_path_segment(&connect_url)?.as_deref() == Some(explicit) {
                strip_ws_trailing_token_segment(&mut connect_url);
            }
        } else {
            let embedded = decode_last_path_segment(&connect_url)?;
            if let Some(embedded) = embedded {
                if embedded != explicit {
                    anyhow::bail!(
                        "config server URL embeds a different token than explicit config server token"
                    );
                }
            } else if !matches!(connect_url.path(), "" | "/") {
                anyhow::bail!("config server URL must not contain trailing path segments");
            }
            connect_url.set_path("");
        }
        explicit.to_owned()
    } else {
        let token = decode_last_path_segment(&connect_url)?.unwrap_or_default();
        if token.is_empty() {
            anyhow::bail!("empty token");
        }
        if is_ws {
            strip_ws_trailing_token_segment(&mut connect_url);
        } else {
            connect_url.set_path("");
        }
        token
    };

    Ok(ConfigServerEndpoint { connect_url, token })
}

/// Normalized config-server endpoint and authentication token.
#[derive(Clone, PartialEq, Eq)]
pub struct ConfigServerEndpoint {
    connect_url: Url,
    token: String,
}

impl std::fmt::Debug for ConfigServerEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConfigServerEndpoint")
            .field("connect_url", &redact_url_for_log(&self.connect_url))
            .field("token", &"<redacted>")
            .finish()
    }
}

impl ConfigServerEndpoint {
    pub fn parse(input: &str, supports_scheme: impl FnOnce(&Url) -> bool) -> anyhow::Result<Self> {
        parse_single_endpoint(input, None, supports_scheme)
    }

    pub fn parse_with_token(
        input: &str,
        explicit_token: Option<&str>,
        supports_scheme: impl FnOnce(&Url) -> bool,
    ) -> anyhow::Result<Self> {
        parse_single_endpoint(input, explicit_token, supports_scheme)
    }

    pub fn connect_url(&self) -> &Url {
        &self.connect_url
    }

    pub fn token(&self) -> &str {
        &self.token
    }
}

/// Ordered list of normalized config-server endpoints sharing one authentication token.
#[derive(Clone, PartialEq, Eq)]
pub struct ConfigServerEndpoints {
    connect_urls: Vec<Url>,
    token: String,
}

impl std::fmt::Debug for ConfigServerEndpoints {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let urls: Vec<Url> = self.connect_urls.iter().map(redact_url_for_log).collect();
        f.debug_struct("ConfigServerEndpoints")
            .field("connect_urls", &urls)
            .field("token", &"<redacted>")
            .finish()
    }
}

impl ConfigServerEndpoints {
    pub fn parse_str(
        input: &str,
        explicit_token: Option<&str>,
        mut supports_scheme: impl FnMut(&Url) -> bool,
    ) -> anyhow::Result<Self> {
        let items: Vec<&str> = input
            .split([',', '\r', '\n'])
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .collect();
        Self::parse_many(&items, explicit_token, &mut supports_scheme)
    }

    pub fn parse_many<S: AsRef<str>>(
        inputs: &[S],
        explicit_token: Option<&str>,
        mut supports_scheme: impl FnMut(&Url) -> bool,
    ) -> anyhow::Result<Self> {
        let mut connect_urls = Vec::new();
        let mut resolved_token: Option<String> = None;

        for raw_group in inputs {
            for raw in raw_group
                .as_ref()
                .split([',', '\r', '\n'])
                .map(str::trim)
                .filter(|part| !part.is_empty())
            {
                let parsed = parse_single_endpoint(raw, explicit_token, &mut supports_scheme)?;
                if let Some(existing) = &resolved_token {
                    if existing != parsed.token() {
                        anyhow::bail!(
                            "all config server URLs must share the same authentication token"
                        );
                    }
                } else {
                    resolved_token = Some(parsed.token().to_owned());
                }
                if !connect_urls.contains(parsed.connect_url()) {
                    connect_urls.push(parsed.connect_url().clone());
                }
            }
        }

        let Some(token) = resolved_token else {
            anyhow::bail!("at least one config server URL is required");
        };
        Ok(Self {
            connect_urls,
            token,
        })
    }

    pub fn connect_urls(&self) -> &[Url] {
        &self.connect_urls
    }

    pub fn primary_connect_url(&self) -> &Url {
        &self.connect_urls[0]
    }

    pub fn token(&self) -> &str {
        &self.token
    }
}

pub struct WebClientConfig {
    pub token: String,
    pub machine_id: uuid::Uuid,
    pub hostname: String,
    pub device_os: DeviceOsInfo,
    pub easytier_version: String,
    pub secure_mode: bool,
    pub server_public_key: Option<[u8; 32]>,
    pub direct_secure_handshake: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum WebClientConnectionState {
    Disconnected = 0,
    Connecting = 1,
    Authenticating = 2,
    Authorized = 3,
    Rejected = 4,
    PendingApproval = 5,
    Unknown = 6,
}

struct ConnectionState(AtomicU8);

impl ConnectionState {
    fn new() -> Self {
        Self(AtomicU8::new(WebClientConnectionState::Connecting as u8))
    }

    fn get(&self) -> WebClientConnectionState {
        match self.0.load(Ordering::Acquire) {
            1 => WebClientConnectionState::Connecting,
            2 => WebClientConnectionState::Authenticating,
            3 => WebClientConnectionState::Authorized,
            4 => WebClientConnectionState::Rejected,
            5 => WebClientConnectionState::PendingApproval,
            6 => WebClientConnectionState::Unknown,
            _ => WebClientConnectionState::Disconnected,
        }
    }

    fn set(&self, state: WebClientConnectionState) {
        self.0.store(state as u8, Ordering::Release);
    }

    fn has_auth_decision(&self) -> bool {
        matches!(
            self.get(),
            WebClientConnectionState::Rejected | WebClientConnectionState::PendingApproval
        )
    }

    fn transport_state(&self, state: WebClientConnectionState) {
        // A redial must not hide a known authentication failure from a polling UI.
        if !self.has_auth_decision() {
            self.set(state);
        }
    }

    fn heartbeat_response(&self, response: &HeartbeatResponse) -> bool {
        let state = match response
            .auth_state
            .and_then(|value| HeartbeatAuthState::try_from(value).ok())
        {
            Some(HeartbeatAuthState::Authenticating) => {
                self.transport_state(WebClientConnectionState::Authenticating);
                return true;
            }
            Some(HeartbeatAuthState::Authorized) => WebClientConnectionState::Authorized,
            Some(HeartbeatAuthState::Rejected) => WebClientConnectionState::Rejected,
            Some(HeartbeatAuthState::PendingApproval) => WebClientConnectionState::PendingApproval,
            _ => {
                // Older servers acknowledge heartbeats before asynchronous validation.
                // An acknowledgement without an auth result cannot prove authorization.
                self.set(WebClientConnectionState::Unknown);
                return true;
            }
        };
        self.set(state);
        !self.has_auth_decision()
    }

    fn retry_interval(&self) -> std::time::Duration {
        if self.has_auth_decision() {
            AUTH_RETRY_INTERVAL
        } else {
            RETRY_INTERVAL
        }
    }
}

#[async_trait]
pub(crate) trait WebClientBackend: Send + Sync + 'static {
    fn register(&self, registry: &ServiceRegistry);

    async fn instance_ids(&self) -> anyhow::Result<Vec<uuid::Uuid>>;

    fn failed_instance_ids(&self) -> Vec<uuid::Uuid>;

    fn runtime_control(&self) -> Option<RuntimeControl> {
        None
    }

    fn instance_state_generation(&self) -> usize {
        0
    }

    async fn wait_for_instance_state_change(&self, _generation: usize) -> usize {
        std::future::pending().await
    }
}

struct NativeWebClientBackend<F>
where
    F: InstanceFactory,
{
    instances: Arc<InstanceManager<F>>,
    hooks: Arc<dyn InstanceMutationHooks>,
    storage: Arc<dyn ConfigFileStorage>,
    #[cfg(feature = "management")]
    logger: Arc<dyn LoggerControl>,
}

#[async_trait]
impl<F, H> WebClientBackend for NativeWebClientBackend<F>
where
    F: InstanceFactory<Instance = CoreInstance<H>, CreateContext = ()>,
    F::Error: std::fmt::Debug + std::fmt::Display + Send + Sync + 'static,
    H: CoreInstanceHost,
{
    fn register(&self, registry: &ServiceRegistry) {
        #[cfg(feature = "management")]
        register_management_rpc(
            self.instances.clone(),
            registry,
            self.hooks.clone(),
            self.storage.clone(),
            self.logger.clone(),
        );
        #[cfg(not(feature = "management"))]
        register_web_client_rpc(
            self.instances.clone(),
            registry,
            self.hooks.clone(),
            self.storage.clone(),
        );
    }

    async fn instance_ids(&self) -> anyhow::Result<Vec<uuid::Uuid>> {
        Ok(self.instances.instance_ids())
    }

    fn failed_instance_ids(&self) -> Vec<uuid::Uuid> {
        self.instances.failed_instance_ids()
    }

    fn runtime_control(&self) -> Option<RuntimeControl> {
        self.hooks.runtime_control()
    }

    fn instance_state_generation(&self) -> usize {
        self.instances.instance_state_generation()
    }

    async fn wait_for_instance_state_change(&self, generation: usize) -> usize {
        self.instances
            .wait_for_instance_state_change(generation)
            .await
    }
}

struct WebClientController {
    config: WebClientConfig,
    backend: Arc<dyn WebClientBackend>,
    runtime_id: uuid::Uuid,
    connection_state: ConnectionState,
}

/// Portable config-server client. Hosts only supply identity and adapters.
pub struct WebClient<F> {
    _controller: Arc<WebClientController>,
    _tasks: AbortOnDropHandle<()>,
    _manager_guard: Option<DaemonGuard>,
    _factory: std::marker::PhantomData<F>,
}

impl<F, H> WebClient<F>
where
    F: InstanceFactory<Instance = CoreInstance<H>, CreateContext = ()>,
    F::Error: std::fmt::Debug + std::fmt::Display + Send + Sync + 'static,
    H: CoreInstanceHost,
{
    pub fn new<T: TunnelDialer + 'static>(
        connector: T,
        config: WebClientConfig,
        instances: Arc<InstanceManager<F>>,
        hooks: Arc<dyn InstanceMutationHooks>,
        storage: Arc<dyn ConfigFileStorage>,
        #[cfg(feature = "management")] logger: Arc<dyn LoggerControl>,
    ) -> Self {
        Self::new_multi(
            vec![Arc::new(connector)],
            config,
            instances,
            hooks,
            storage,
            #[cfg(feature = "management")]
            logger,
        )
    }

    pub fn new_multi(
        connectors: Vec<Arc<dyn TunnelDialer>>,
        config: WebClientConfig,
        instances: Arc<InstanceManager<F>>,
        hooks: Arc<dyn InstanceMutationHooks>,
        storage: Arc<dyn ConfigFileStorage>,
        #[cfg(feature = "management")] logger: Arc<dyn LoggerControl>,
    ) -> Self {
        let manager_guard = instances.register_daemon();
        let backend = Arc::new(NativeWebClientBackend {
            instances,
            hooks,
            storage,
            #[cfg(feature = "management")]
            logger,
        });
        Self::start_multi(connectors, config, backend, Some(manager_guard))
    }
}

#[cfg(target_os = "wasi")]
impl WebClient<()> {
    pub(crate) fn with_backend<T: TunnelDialer + 'static>(
        connector: T,
        config: WebClientConfig,
        backend: Arc<dyn WebClientBackend>,
    ) -> Self {
        Self::start_multi(vec![Arc::new(connector)], config, backend, None)
    }
}

impl<F> WebClient<F> {
    fn start_multi(
        connectors: Vec<Arc<dyn TunnelDialer>>,
        config: WebClientConfig,
        backend: Arc<dyn WebClientBackend>,
        manager_guard: Option<DaemonGuard>,
    ) -> Self {
        let controller = Arc::new(WebClientController {
            config,
            backend,
            runtime_id: uuid::Uuid::new_v4(),
            connection_state: ConnectionState::new(),
        });
        let tasks = AbortOnDropHandle::new(tokio::spawn(web_client_routine(
            controller.clone(),
            connectors,
        )));

        Self {
            _controller: controller,
            _tasks: tasks,
            _manager_guard: manager_guard,
            _factory: std::marker::PhantomData,
        }
    }

    /// Legacy liveness check. Older servers do not report authorization, so callers
    /// that display authentication status must inspect `connection_state` instead.
    pub fn is_connected(&self) -> bool {
        matches!(
            self.connection_state(),
            WebClientConnectionState::Authorized | WebClientConnectionState::Unknown
        )
    }

    pub fn connection_state(&self) -> WebClientConnectionState {
        self._controller.connection_state.get()
    }
}

async fn establish_session_on_connector(
    connector: Arc<dyn TunnelDialer>,
    controller: Arc<WebClientController>,
) -> anyhow::Result<WebClientSession> {
    let scheme = connector.remote_url().scheme().to_owned();
    let connection = connect_config_server(connector.as_ref(), CONNECT_TIMEOUT).await?;

    // Fast single-connection Noise_NK authenticated handshake when a controller
    // static public key is pinned: 1 RTT, zero GetFeature probe, zero downgrade.
    if let Some(server_pubkey) = controller.config.server_public_key {
        anyhow::ensure!(
            web_security::web_secure_tunnel_supported(),
            "pinned controller public key requires web secure-tunnel support in the local build"
        );
        let connection = time::timeout(
            CONNECT_TIMEOUT,
            web_security::upgrade_client_tunnel_nk(connection, &server_pubkey),
        )
        .await
        .map_err(|_| anyhow::anyhow!("config-server Noise_NK handshake timed out on {scheme}"))?
        .map_err(|error| {
            anyhow::anyhow!("config-server Noise_NK authentication failed on {scheme}: {error}")
        })?;
        return Ok(WebClientSession::new(connection, controller));
    }

    // Single-connection direct Noise_NN handshake: eliminates the 2-RTT
    // GetFeature plaintext probe and zombie probe session on modern easytier-web.
    if controller.config.direct_secure_handshake && web_security::web_secure_tunnel_supported() {
        let connection = time::timeout(
            CONNECT_TIMEOUT,
            web_security::upgrade_client_tunnel(connection),
        )
        .await
        .map_err(|_| {
            anyhow::anyhow!("config-server direct secure handshake timed out on {scheme}")
        })?
        .map_err(|error| {
            anyhow::anyhow!("config-server direct secure handshake failed on {scheme}: {error}")
        })?;
        return Ok(WebClientSession::new(connection, controller));
    }

    let session = WebClientSession::new(connection, controller.clone());
    let support_encryption = match time::timeout(FEATURE_TIMEOUT, session.get_feature()).await {
        Ok(Ok(feature)) => feature.support_encryption,
        Ok(Err(easytier_proto::rpc_types::error::Error::InvalidMethodIndex(_, _)))
            if !controller.config.secure_mode =>
        {
            tracing::warn!(
                scheme = %scheme,
                "config server does not implement GetFeature; using legacy tunnel"
            );
            false
        }
        Ok(Err(error)) => {
            drop(session);
            anyhow::bail!("GetFeature RPC failed on {scheme}: {error}");
        }
        Err(_) => {
            drop(session);
            anyhow::bail!("GetFeature RPC timed out on {scheme} after {FEATURE_TIMEOUT:?}");
        }
    };

    if support_encryption && web_security::web_secure_tunnel_supported() {
        drop(session);
        let connection = connect_config_server(connector.as_ref(), CONNECT_TIMEOUT).await?;
        let connection = time::timeout(CONNECT_TIMEOUT, web_security::upgrade_client_tunnel(connection))
            .await
            .map_err(|_| anyhow::anyhow!("config-server secure handshake timed out on {scheme}"))?
            .map_err(|error| anyhow::anyhow!("config-server secure handshake failed on {scheme}: {error}"))?;
        return Ok(WebClientSession::new(connection, controller));
    }

    if support_encryption {
        if controller.config.secure_mode {
            drop(session);
            anyhow::bail!("secure mode requires web secure-tunnel support in the local build");
        }
        tracing::warn!(
            scheme = %scheme,
            "server supports encryption but the local build is using a legacy tunnel"
        );
    }
    if controller.config.secure_mode {
        drop(session);
        anyhow::bail!("secure mode requires config-server encryption support");
    }

    Ok(session)
}

async fn race_config_server_connectors(
    connectors: &[Arc<dyn TunnelDialer>],
    order: &[usize],
    controller: Arc<WebClientController>,
) -> anyhow::Result<(usize, WebClientSession)> {
    if order.is_empty() {
        anyhow::bail!("no config-server connectors configured");
    }
    if order.len() == 1 {
        let idx = order[0];
        let session = establish_session_on_connector(connectors[idx].clone(), controller).await?;
        return Ok((idx, session));
    }

    let mut next_pos = 0usize;
    let mut race_set: JoinSet<anyhow::Result<(usize, WebClientSession)>> = JoinSet::new();
    let mut last_error: Option<anyhow::Error> = None;

    let spawn_branch =
        |race_set: &mut JoinSet<anyhow::Result<(usize, WebClientSession)>>, idx: usize| {
            let connector = connectors[idx].clone();
            let controller = controller.clone();
            race_set.spawn(async move {
                let session = establish_session_on_connector(connector, controller).await?;
                Ok((idx, session))
            });
        };

    spawn_branch(&mut race_set, order[next_pos]);
    next_pos += 1;

    let winner = loop {
        let can_stagger =
            next_pos < order.len() && race_set.len() < MAX_CONCURRENT_PROTOCOL_DIALS;
        if can_stagger {
            tokio::select! {
                _ = time::sleep(PROTOCOL_STAGGER_DELAY) => {
                    spawn_branch(&mut race_set, order[next_pos]);
                    next_pos += 1;
                }
                joined = race_set.join_next() => {
                    match joined {
                        Some(Ok(Ok(result))) => break Ok(result),
                        Some(Ok(Err(error))) => {
                            tracing::debug!(%error, "config-server protocol candidate failed");
                            last_error = Some(error);
                            if next_pos < order.len() {
                                spawn_branch(&mut race_set, order[next_pos]);
                                next_pos += 1;
                            }
                        }
                        Some(Err(join_error)) => {
                            last_error = Some(anyhow::anyhow!("config-server dial task failed: {join_error}"));
                        }
                        None => {
                            if next_pos < order.len() {
                                spawn_branch(&mut race_set, order[next_pos]);
                                next_pos += 1;
                            } else {
                                break Err(last_error.unwrap_or_else(|| {
                                    anyhow::anyhow!("all config-server endpoints failed")
                                }));
                            }
                        }
                    }
                }
            }
        } else if let Some(joined) = race_set.join_next().await {
            match joined {
                Ok(Ok(result)) => break Ok(result),
                Ok(Err(error)) => {
                    tracing::debug!(%error, "config-server protocol candidate failed");
                    last_error = Some(error);
                    if next_pos < order.len() && race_set.len() < MAX_CONCURRENT_PROTOCOL_DIALS {
                        spawn_branch(&mut race_set, order[next_pos]);
                        next_pos += 1;
                    }
                }
                Err(join_error) => {
                    last_error = Some(anyhow::anyhow!(
                        "config-server dial task failed: {join_error}"
                    ));
                }
            }
        } else {
            break Err(last_error
                .unwrap_or_else(|| anyhow::anyhow!("all config-server endpoints failed")));
        }
    };

    // Lifecycle barrier: ensure all losing tunnels and probe RPC managers are
    // fully aborted and closed before the single winner sends its first Heartbeat.
    race_set.abort_all();
    while race_set.join_next().await.is_some() {}
    winner
}

async fn web_client_routine(
    controller: Arc<WebClientController>,
    connectors: Vec<Arc<dyn TunnelDialer>>,
) {
    if connectors.is_empty() {
        tracing::error!("web client started without any config-server endpoints");
        return;
    }

    let mut sticky_index = 0usize;
    loop {
        controller
            .connection_state
            .transport_state(WebClientConnectionState::Connecting);

        // When the controller explicitly denied auth (Rejected / PendingApproval),
        // retry only the sticky endpoint first so we do not hammer every backup
        // protocol with a revoked or unapproved token; fall back to full race only
        // if that sticky endpoint is no longer reachable.
        let established = if controller.connection_state.has_auth_decision() && connectors.len() > 1
        {
            match establish_session_on_connector(connectors[sticky_index].clone(), controller.clone())
                .await
            {
                Ok(session) => Ok((sticky_index, session)),
                Err(sticky_error) => {
                    tracing::debug!(
                        %sticky_error,
                        "sticky config-server endpoint unreachable during auth retry; racing all endpoints"
                    );
                    let mut order = Vec::with_capacity(connectors.len());
                    for idx in 0..connectors.len() {
                        if idx != sticky_index {
                            order.push(idx);
                        }
                    }
                    race_config_server_connectors(&connectors, &order, controller.clone()).await
                }
            }
        } else {
            let mut order = Vec::with_capacity(connectors.len());
            order.push(sticky_index);
            for idx in 0..connectors.len() {
                if idx != sticky_index {
                    order.push(idx);
                }
            }
            race_config_server_connectors(&connectors, &order, controller.clone()).await
        };

        let (winner_idx, mut session) = match established {
            Ok(result) => result,
            Err(error) => {
                controller
                    .connection_state
                    .transport_state(WebClientConnectionState::Disconnected);
                tracing::warn!(%error, "failed to connect to config server; retrying");
                time::sleep(controller.connection_state.retry_interval()).await;
                continue;
            }
        };

        sticky_index = winner_idx;
        controller
            .connection_state
            .transport_state(WebClientConnectionState::Authenticating);
        tracing::info!(
            scheme = %connectors[winner_idx].remote_url().scheme(),
            "connected to config server"
        );
        session.start_heartbeat().await;
        session.wait().await;
        drop(session);
        controller
            .connection_state
            .transport_state(WebClientConnectionState::Disconnected);
        time::sleep(controller.connection_state.retry_interval()).await;
    }
}

struct WebClientSession {
    rpc: BidirectRpcManager,
    controller: Arc<WebClientController>,
    heartbeat_started: AtomicBool,
    tasks: Mutex<JoinSet<()>>,
}

fn running_instances_for_heartbeat(
    instance_ids: Vec<uuid::Uuid>,
    failed_instance_ids: &[uuid::Uuid],
) -> Vec<uuid::Uuid> {
    let failed_instance_ids: HashSet<_> = failed_instance_ids.iter().copied().collect();
    instance_ids
        .into_iter()
        .filter(|instance_id| !failed_instance_ids.contains(instance_id))
        .collect()
}

fn build_heartbeat_request(
    config: &WebClientConfig,
    runtime_id: uuid::Uuid,
    running_network_instances: Vec<uuid::Uuid>,
    failed_network_instances: Vec<uuid::Uuid>,
    runtime_control: Option<RuntimeControl>,
) -> HeartbeatRequest {
    HeartbeatRequest {
        machine_id: Some(config.machine_id.into()),
        inst_id: Some(runtime_id.into()),
        user_token: config.token.clone(),
        easytier_version: config.easytier_version.clone(),
        hostname: config.hostname.clone(),
        report_time: chrono::Local::now().to_rfc3339(),
        device_os: Some(config.device_os.clone()),
        support_config_source: true,
        running_network_instances: running_network_instances
            .into_iter()
            .map(Into::into)
            .collect(),
        failed_network_instances: failed_network_instances
            .into_iter()
            .map(Into::into)
            .collect(),
        support_heartbeat_policy: true,
        support_auth_state: true,
        runtime_control,
        support_manual_routes_patch: true,
        support_dns_config_patch: Some(true),
        support_port_forward_comments: true,
    }
}

async fn wait_for_next_heartbeat(
    backend: &dyn WebClientBackend,
    observed_generation: usize,
    policy: HeartbeatPolicy,
    elapsed: std::time::Duration,
) {
    let Some(delay) = policy.remaining_interval(elapsed) else {
        return;
    };
    tokio::select! {
        _ = time::sleep(delay) => {}
        _ = backend.wait_for_instance_state_change(observed_generation) => {}
    }
}

impl WebClientSession {
    fn new(tunnel: Box<dyn Tunnel>, controller: Arc<WebClientController>) -> Self {
        let rpc = BidirectRpcManager::new();
        rpc.run_with_tunnel(tunnel);
        controller.backend.register(rpc.rpc_server().registry());
        Self {
            rpc,
            controller,
            heartbeat_started: AtomicBool::new(false),
            tasks: Mutex::new(JoinSet::new()),
        }
    }

    pub async fn start_heartbeat(&self) {
        if self.heartbeat_started.swap(true, Ordering::AcqRel) {
            return;
        }
        let mut tasks = self.tasks.lock().await;
        Self::heartbeat_routine(&self.rpc, Arc::downgrade(&self.controller), &mut tasks);
    }

    fn heartbeat_routine(
        rpc: &BidirectRpcManager,
        controller: Weak<WebClientController>,
        tasks: &mut JoinSet<()>,
    ) {
        let controller = controller.upgrade().expect("web client controller");
        let controller = Arc::downgrade(&controller);
        let client = rpc
            .rpc_client()
            .scoped_client::<WebServerServiceClientFactory<BaseController>>(1, 1, String::new());

        tasks.spawn(async move {
            let mut heartbeat_policy = HeartbeatPolicy::default();
            loop {
                let heartbeat_started_at = std::time::Instant::now();
                let Some(controller) = controller.upgrade() else {
                    break;
                };
                let observed_generation = controller.backend.instance_state_generation();
                let failed_network_instances = controller.backend.failed_instance_ids();
                let running_network_instances = match controller.backend.instance_ids().await {
                    Ok(instance_ids) => {
                        running_instances_for_heartbeat(instance_ids, &failed_network_instances)
                    }
                    Err(error) => {
                        tracing::error!(%error, "failed to list config-server instances");
                        break;
                    }
                };
                let request = build_heartbeat_request(
                    &controller.config,
                    controller.runtime_id,
                    running_network_instances,
                    failed_network_instances,
                    controller.backend.runtime_control(),
                );

                match client
                    .heartbeat(heartbeat_policy.controller(), request)
                    .await
                {
                    Ok(response) => {
                        tracing::debug!(?response, "config-server heartbeat response");
                        if !controller.connection_state.heartbeat_response(&response) {
                            tracing::warn!(
                                state = ?controller.connection_state.get(),
                                "config-server authentication is not authorized; retrying after backoff"
                            );
                            break;
                        }
                        let (next_policy, adjusted) = HeartbeatPolicy::from_response(&response);
                        if adjusted {
                            tracing::warn!(
                                requested_interval_ms = ?response.heartbeat_interval_ms,
                                requested_timeout_ms = ?response.heartbeat_timeout_ms,
                                applied_interval_ms = next_policy.interval.as_millis(),
                                applied_timeout_ms = next_policy.timeout_ms,
                                "config-server heartbeat policy was outside safe bounds"
                            );
                        }
                        heartbeat_policy = next_policy;
                        wait_for_next_heartbeat(
                            controller.backend.as_ref(),
                            observed_generation,
                            heartbeat_policy,
                            heartbeat_started_at.elapsed(),
                        )
                        .await;
                    }
                    Err(error) => {
                        tracing::error!(?error, "config-server heartbeat failed");
                        break;
                    }
                }
            }
        });
    }

    async fn wait_routines(&self) {
        self.tasks.lock().await.join_next().await;
        self.tasks.lock().await.abort_all();
    }

    async fn wait(&mut self) {
        tokio::select! {
            _ = self.rpc.wait() => {}
            _ = self.wait_routines() => {}
        }
    }

    async fn get_feature(
        &self,
    ) -> Result<GetFeatureResponse, easytier_proto::rpc_types::error::Error> {
        let client = self
            .rpc
            .rpc_client()
            .scoped_client::<WebServerServiceClientFactory<BaseController>>(1, 1, String::new());
        client
            .get_feature(BaseController::default(), GetFeatureRequest {})
            .await
    }
}

#[cfg(test)]
mod tests {
    use std::{
        future::pending,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use async_trait::async_trait;
    use easytier_proto::web::{WebServerService, WebServerServiceServer};

    use super::*;
    use crate::tunnel::ring::create_ring_tunnel_pair;

    struct StalledThenReadyDialer {
        attempts: AtomicUsize,
    }

    struct ImmediateStateChangeBackend;

    #[derive(Clone)]
    struct AuthStateRpc {
        state: Arc<AtomicU8>,
        requests: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl WebServerService for AuthStateRpc {
        type Controller = BaseController;

        async fn heartbeat(
            &self,
            _: BaseController,
            request: HeartbeatRequest,
        ) -> easytier_proto::rpc_types::error::Result<HeartbeatResponse> {
            assert!(request.support_auth_state);
            self.requests.fetch_add(1, Ordering::AcqRel);
            Ok(HeartbeatResponse {
                auth_state: Some(self.state.load(Ordering::Acquire) as i32),
                ..Default::default()
            })
        }

        async fn get_feature(
            &self,
            _: BaseController,
            _: GetFeatureRequest,
        ) -> easytier_proto::rpc_types::error::Result<GetFeatureResponse> {
            Ok(GetFeatureResponse::default())
        }
    }

    #[async_trait]
    impl WebClientBackend for ImmediateStateChangeBackend {
        fn register(&self, _registry: &ServiceRegistry) {}

        async fn instance_ids(&self) -> anyhow::Result<Vec<uuid::Uuid>> {
            Ok(Vec::new())
        }

        fn failed_instance_ids(&self) -> Vec<uuid::Uuid> {
            Vec::new()
        }

        async fn wait_for_instance_state_change(&self, generation: usize) -> usize {
            generation.wrapping_add(1)
        }
    }

    #[async_trait]
    impl TunnelDialer for StalledThenReadyDialer {
        async fn connect(&self) -> anyhow::Result<Box<dyn Tunnel>> {
            if self.attempts.fetch_add(1, Ordering::Relaxed) == 0 {
                return pending().await;
            }

            let (tunnel, _peer) = create_ring_tunnel_pair();
            Ok(tunnel)
        }

        fn remote_url(&self) -> Url {
            "ring://config-server".parse().unwrap()
        }
    }

    #[test]
    fn heartbeat_hides_failed_instances_from_the_running_list() {
        let running = uuid::Uuid::new_v4();
        let failed = uuid::Uuid::new_v4();
        let stopped_clean = uuid::Uuid::new_v4();
        let instance_ids = vec![running, failed, stopped_clean];
        let failed_instance_ids = vec![failed];

        let reported = running_instances_for_heartbeat(instance_ids.clone(), &failed_instance_ids);

        assert_eq!(reported, vec![running, stopped_clean]);
        assert!(running_instances_for_heartbeat(instance_ids, &[]).len() == 3);
    }

    #[tokio::test]
    async fn stalled_connection_attempt_times_out_and_allows_redial() {
        let connector = StalledThenReadyDialer {
            attempts: AtomicUsize::new(0),
        };

        let error = connect_config_server(&connector, std::time::Duration::from_millis(10))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("connection timed out"));

        connect_config_server(&connector, std::time::Duration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(connector.attempts.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn heartbeat_rpc_keeps_pending_authentication_separate_from_a_live_transport() {
        let response_state = Arc::new(AtomicU8::new(HeartbeatAuthState::Authenticating as u8));
        let requests = Arc::new(AtomicUsize::new(0));
        let (client_tunnel, server_tunnel) = create_ring_tunnel_pair();
        let server = BidirectRpcManager::new();
        server.rpc_server().registry().register(
            WebServerServiceServer::new(AuthStateRpc {
                state: response_state.clone(),
                requests: requests.clone(),
            }),
            "",
        );
        server.run_with_tunnel(server_tunnel);
        let controller = Arc::new(WebClientController {
            config: WebClientConfig {
                token: "fixture-token".into(),
                machine_id: uuid::Uuid::new_v4(),
                hostname: "fixture-host".into(),
                device_os: DeviceOsInfo::default(),
                easytier_version: "fixture-version".into(),
                secure_mode: false,
                server_public_key: None,
                direct_secure_handshake: false,
            },
            backend: Arc::new(ImmediateStateChangeBackend),
            runtime_id: uuid::Uuid::new_v4(),
            connection_state: ConnectionState::new(),
        });
        let mut session = WebClientSession::new(client_tunnel, controller.clone());
        session.start_heartbeat().await;
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while requests.load(Ordering::Acquire) < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("live transport should deliver heartbeats while validation is pending");
        assert_eq!(
            controller.connection_state.get(),
            WebClientConnectionState::Authenticating
        );

        response_state.store(HeartbeatAuthState::Authorized as u8, Ordering::Release);
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while controller.connection_state.get() != WebClientConnectionState::Authorized {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("explicit successful validation should authorize the client");

        response_state.store(HeartbeatAuthState::PendingApproval as u8, Ordering::Release);
        tokio::time::timeout(std::time::Duration::from_secs(2), session.wait())
            .await
            .expect("pending approval should end this session before the retry backoff");
        assert_eq!(
            controller.connection_state.get(),
            WebClientConnectionState::PendingApproval
        );
    }

    #[tokio::test]
    async fn instance_state_change_interrupts_a_long_heartbeat_interval() {
        let policy = HeartbeatPolicy {
            interval: std::time::Duration::from_secs(60),
            timeout_ms: 65_000,
        };

        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            wait_for_next_heartbeat(
                &ImmediateStateChangeBackend,
                0,
                policy,
                std::time::Duration::ZERO,
            ),
        )
        .await
        .expect("instance state change must wake heartbeat before its interval");
    }

    #[test]
    fn endpoint_normalizes_non_websocket_paths() {
        let endpoint =
            ConfigServerEndpoint::parse("udp://example.com/team%2Ftoken", |_| true).unwrap();
        assert_eq!(endpoint.token(), "team/token");
        assert_eq!(endpoint.connect_url().as_str(), "udp://example.com");
    }

    #[test]
    fn endpoint_rejects_token_shorthand() {
        let error = ConfigServerEndpoint::parse("team%2Ftoken", |_| true).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("failed to parse config server URL")
        );
    }

    #[test]
    fn endpoint_preserves_websocket_path_and_strips_token() {
        let root_ws =
            ConfigServerEndpoint::parse("wss://example.com/team", |url| url.scheme() == "wss")
                .unwrap();
        assert_eq!(root_ws.token(), "team");
        assert_eq!(root_ws.connect_url().as_str(), "wss://example.com/");

        let prefixed_ws = ConfigServerEndpoint::parse("wss://example.com/ws/team", |url| {
            url.scheme() == "wss"
        })
        .unwrap();
        assert_eq!(prefixed_ws.token(), "team");
        assert_eq!(prefixed_ws.connect_url().as_str(), "wss://example.com/ws");

        let error =
            ConfigServerEndpoint::parse("unknown://example.com/team", |_| false).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("unsupported config server scheme")
        );
    }

    #[test]
    fn multi_endpoints_parse_dedup_and_validate_tokens() {
        let parsed = ConfigServerEndpoints::parse_str(
            "udp://a.example:22020/secret-tok, tcp://a.example:22020/secret-tok\nwss://a.example/ws/secret-tok,udp://a.example:22020/secret-tok",
            None,
            |url| matches!(url.scheme(), "udp" | "tcp" | "wss"),
        )
        .unwrap();
        assert_eq!(parsed.token(), "secret-tok");
        assert_eq!(
            parsed
                .connect_urls()
                .iter()
                .map(Url::as_str)
                .collect::<Vec<_>>(),
            vec![
                "udp://a.example:22020",
                "tcp://a.example:22020",
                "wss://a.example/ws",
            ]
        );
        let debug = format!("{parsed:?}");
        assert!(!debug.contains("secret-tok"));

        // Mismatched embedded tokens must fail.
        assert!(
            ConfigServerEndpoints::parse_str(
                "udp://a.example:22020/tok1,tcp://a.example:22020/tok2",
                None,
                |_| true
            )
            .is_err()
        );

        // Explicit token allows tokenless URLs and preserves WS route prefixes.
        let with_explicit = ConfigServerEndpoints::parse_many(
            &["udp://a.example:22020", "wss://a.example/ws"],
            Some("secret-tok"),
            |_| true,
        )
        .unwrap();
        assert_eq!(with_explicit.token(), "secret-tok");
        assert_eq!(
            with_explicit
                .connect_urls()
                .iter()
                .map(Url::as_str)
                .collect::<Vec<_>>(),
            vec!["udp://a.example:22020", "wss://a.example/ws"]
        );

        // Userinfo and fragment must be rejected.
        assert!(
            ConfigServerEndpoints::parse_str("tcp://user:pass@a.example:22020/tok", None, |_| true)
                .is_err()
        );
        assert!(
            ConfigServerEndpoints::parse_str("wss://a.example/ws/tok#frag", None, |_| true)
                .is_err()
        );
    }

    #[test]
    fn endpoint_rejects_an_empty_token() {
        assert!(ConfigServerEndpoint::parse("udp://example.com", |_| true).is_err());
    }

    #[test]
    fn endpoint_debug_never_contains_device_token() {
        let token = "device-secret-never-log";
        for scheme in ["udp", "wss"] {
            let input = format!("{scheme}://example.com/config/{token}");
            let endpoint = ConfigServerEndpoint::parse(&input, |_| true).unwrap();
            let debug = format!("{endpoint:?}");
            assert!(!debug.contains(token));
            assert!(debug.contains("redacted"));
        }
    }

    #[test]
    fn heartbeat_request_carries_registered_and_failed_instance_ids() {
        let runtime_id = uuid::Uuid::new_v4();
        let registered = uuid::Uuid::new_v4();
        let failed = uuid::Uuid::new_v4();
        let request = build_heartbeat_request(
            &WebClientConfig {
                token: "token".to_owned(),
                machine_id: uuid::Uuid::new_v4(),
                hostname: "host".to_owned(),
                device_os: DeviceOsInfo::default(),
                easytier_version: "test-version".to_owned(),
                secure_mode: false,
                server_public_key: None,
                direct_secure_handshake: false,
            },
            runtime_id,
            vec![registered],
            vec![failed],
            Some(RuntimeControl { paused: true }),
        );

        assert_eq!(request.inst_id.map(uuid::Uuid::from), Some(runtime_id));
        assert_eq!(
            request
                .running_network_instances
                .into_iter()
                .map(uuid::Uuid::from)
                .collect::<Vec<_>>(),
            vec![registered]
        );
        assert_eq!(
            request
                .failed_network_instances
                .into_iter()
                .map(uuid::Uuid::from)
                .collect::<Vec<_>>(),
            vec![failed]
        );
        assert!(request.support_heartbeat_policy);
        assert_eq!(
            request.runtime_control,
            Some(RuntimeControl { paused: true })
        );
    }

    #[test]
    fn heartbeat_policy_uses_safe_defaults_for_legacy_servers() {
        let (policy, adjusted) = HeartbeatPolicy::from_response(&HeartbeatResponse::default());

        assert!(!adjusted);
        assert_eq!(
            policy.interval,
            std::time::Duration::from_millis(DEFAULT_HEARTBEAT_INTERVAL_MS.into())
        );
        assert_eq!(policy.timeout_ms, DEFAULT_HEARTBEAT_TIMEOUT_MS as i32);
    }

    #[test]
    fn heartbeat_policy_clamps_server_values_and_preserves_timeout_margin() {
        let (minimum, adjusted) = HeartbeatPolicy::from_response(&HeartbeatResponse {
            heartbeat_interval_ms: Some(1),
            heartbeat_timeout_ms: Some(1),
            ..Default::default()
        });
        assert!(adjusted);
        assert_eq!(
            minimum.interval,
            std::time::Duration::from_millis(MIN_HEARTBEAT_INTERVAL_MS.into())
        );
        assert_eq!(minimum.timeout_ms, 6_000);

        let (maximum, adjusted) = HeartbeatPolicy::from_response(&HeartbeatResponse {
            heartbeat_interval_ms: Some(u32::MAX),
            heartbeat_timeout_ms: Some(u32::MAX),
            ..Default::default()
        });
        assert!(adjusted);
        assert_eq!(
            maximum.interval,
            std::time::Duration::from_millis(MAX_HEARTBEAT_INTERVAL_MS.into())
        );
        assert_eq!(maximum.timeout_ms, MAX_HEARTBEAT_TIMEOUT_MS as i32);

        let (margin, adjusted) = HeartbeatPolicy::from_response(&HeartbeatResponse {
            heartbeat_interval_ms: Some(60_000),
            heartbeat_timeout_ms: Some(5_000),
            ..Default::default()
        });
        assert!(adjusted);
        assert_eq!(margin.timeout_ms, 65_000);
    }

    #[test]
    fn heartbeat_authentication_requires_an_explicit_server_decision() {
        let state = ConnectionState::new();
        state.transport_state(WebClientConnectionState::Authenticating);
        assert_eq!(state.get(), WebClientConnectionState::Authenticating);
        assert!(state.heartbeat_response(&HeartbeatResponse::default()));
        assert_eq!(state.get(), WebClientConnectionState::Unknown);
        assert!(state.heartbeat_response(&HeartbeatResponse {
            auth_state: Some(HeartbeatAuthState::Authenticating as i32),
            ..Default::default()
        }));
        assert_eq!(state.get(), WebClientConnectionState::Authenticating);
        assert!(state.heartbeat_response(&HeartbeatResponse {
            auth_state: Some(HeartbeatAuthState::Authorized as i32),
            ..Default::default()
        }));
        assert_eq!(state.get(), WebClientConnectionState::Authorized);
        state.transport_state(WebClientConnectionState::Disconnected);
        assert_eq!(state.get(), WebClientConnectionState::Disconnected);
    }

    #[test]
    fn heartbeat_authentication_denial_remains_visible_during_redial() {
        for (response_state, expected_state) in [
            (
                HeartbeatAuthState::Rejected,
                WebClientConnectionState::Rejected,
            ),
            (
                HeartbeatAuthState::PendingApproval,
                WebClientConnectionState::PendingApproval,
            ),
        ] {
            let state = ConnectionState::new();
            assert!(!state.heartbeat_response(&HeartbeatResponse {
                auth_state: Some(response_state as i32),
                ..Default::default()
            }));
            assert_eq!(state.retry_interval(), AUTH_RETRY_INTERVAL);
            for transport_state in [
                WebClientConnectionState::Disconnected,
                WebClientConnectionState::Connecting,
                WebClientConnectionState::Authenticating,
            ] {
                state.transport_state(transport_state);
                assert_eq!(state.get(), expected_state);
            }
            assert!(state.heartbeat_response(&HeartbeatResponse {
                auth_state: Some(HeartbeatAuthState::Authenticating as i32),
                ..Default::default()
            }));
            assert_eq!(state.get(), expected_state);
            assert!(state.heartbeat_response(&HeartbeatResponse {
                auth_state: Some(HeartbeatAuthState::Authorized as i32),
                ..Default::default()
            }));
            assert_eq!(state.get(), WebClientConnectionState::Authorized);
            assert_eq!(state.retry_interval(), RETRY_INTERVAL);
        }
    }

    #[test]
    fn heartbeat_legacy_or_unknown_auth_response_replaces_an_obsolete_denial() {
        for previous in [
            HeartbeatAuthState::Rejected,
            HeartbeatAuthState::PendingApproval,
        ] {
            for response_state in [
                None,
                Some(HeartbeatAuthState::Unspecified as i32),
                Some(i32::MAX),
            ] {
                let state = ConnectionState::new();
                assert!(!state.heartbeat_response(&HeartbeatResponse {
                    auth_state: Some(previous as i32),
                    ..Default::default()
                }));
                assert!(state.heartbeat_response(&HeartbeatResponse {
                    auth_state: response_state,
                    ..Default::default()
                }));
                assert_eq!(state.get(), WebClientConnectionState::Unknown);
                assert_eq!(state.retry_interval(), RETRY_INTERVAL);
            }
        }
    }

    struct MockServerDialer {
        url: Url,
        dials: Arc<AtomicUsize>,
        mode: MockDialerMode,
    }

    #[derive(Clone)]
    enum MockDialerMode {
        HangConnect,
        StallGetFeature {
            heartbeats: Arc<AtomicUsize>,
        },
        Serve {
            auth_state: Arc<AtomicU8>,
            heartbeats: Arc<AtomicUsize>,
            delay: std::time::Duration,
        },
    }

    #[derive(Clone)]
    struct StallingGetFeatureRpc {
        heartbeats: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl WebServerService for StallingGetFeatureRpc {
        type Controller = BaseController;

        async fn heartbeat(
            &self,
            _: BaseController,
            _: HeartbeatRequest,
        ) -> easytier_proto::rpc_types::error::Result<HeartbeatResponse> {
            self.heartbeats.fetch_add(1, Ordering::AcqRel);
            Ok(HeartbeatResponse {
                auth_state: Some(HeartbeatAuthState::Authorized as i32),
                ..Default::default()
            })
        }

        async fn get_feature(
            &self,
            _: BaseController,
            _: GetFeatureRequest,
        ) -> easytier_proto::rpc_types::error::Result<GetFeatureResponse> {
            pending().await
        }
    }

    #[async_trait]
    impl TunnelDialer for MockServerDialer {
        async fn connect(&self) -> anyhow::Result<Box<dyn Tunnel>> {
            self.dials.fetch_add(1, Ordering::AcqRel);
            match &self.mode {
                MockDialerMode::HangConnect => pending().await,
                MockDialerMode::StallGetFeature { heartbeats } => {
                    let (client_tunnel, server_tunnel) = create_ring_tunnel_pair();
                    let rpc = BidirectRpcManager::new();
                    rpc.rpc_server().registry().register(
                        WebServerServiceServer::new(StallingGetFeatureRpc {
                            heartbeats: heartbeats.clone(),
                        }),
                        "",
                    );
                    rpc.run_with_tunnel(server_tunnel);
                    tokio::spawn(async move {
                        rpc.wait().await;
                    });
                    Ok(client_tunnel)
                }
                MockDialerMode::Serve {
                    auth_state,
                    heartbeats,
                    delay,
                } => {
                    if !delay.is_zero() {
                        tokio::time::sleep(*delay).await;
                    }
                    let (client_tunnel, server_tunnel) = create_ring_tunnel_pair();
                    let rpc = BidirectRpcManager::new();
                    rpc.rpc_server().registry().register(
                        WebServerServiceServer::new(AuthStateRpc {
                            state: auth_state.clone(),
                            requests: heartbeats.clone(),
                        }),
                        "",
                    );
                    rpc.run_with_tunnel(server_tunnel);
                    tokio::spawn(async move {
                        rpc.wait().await;
                    });
                    Ok(client_tunnel)
                }
            }
        }

        fn remote_url(&self) -> Url {
            self.url.clone()
        }
    }

    fn test_web_client_config() -> WebClientConfig {
        WebClientConfig {
            token: "test-token".to_owned(),
            machine_id: uuid::Uuid::new_v4(),
            hostname: "test-host".to_owned(),
            device_os: DeviceOsInfo::default(),
            easytier_version: "2.7.2".to_owned(),
            secure_mode: false,
            server_public_key: None,
            direct_secure_handshake: false,
        }
    }

    #[tokio::test]
    async fn staggered_race_fails_over_when_primary_stalls() {
        let primary_dials = Arc::new(AtomicUsize::new(0));
        let backup_dials = Arc::new(AtomicUsize::new(0));
        let backup_heartbeats = Arc::new(AtomicUsize::new(0));
        let connectors: Vec<Arc<dyn TunnelDialer>> = vec![
            Arc::new(MockServerDialer {
                url: "udp://primary.invalid:22020".parse().unwrap(),
                dials: primary_dials.clone(),
                mode: MockDialerMode::HangConnect,
            }),
            Arc::new(MockServerDialer {
                url: "tcp://backup.invalid:22020".parse().unwrap(),
                dials: backup_dials.clone(),
                mode: MockDialerMode::Serve {
                    auth_state: Arc::new(AtomicU8::new(HeartbeatAuthState::Authorized as u8)),
                    heartbeats: backup_heartbeats.clone(),
                    delay: std::time::Duration::ZERO,
                },
            }),
        ];
        let client = WebClient::<()>::start_multi(
            connectors,
            test_web_client_config(),
            Arc::new(ImmediateStateChangeBackend),
            None,
        );
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while client.connection_state() != WebClientConnectionState::Authorized {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("backup connector must win via staggered race when primary hangs");
        assert!(primary_dials.load(Ordering::Acquire) >= 1);
        assert!(backup_dials.load(Ordering::Acquire) >= 1);
        assert!(backup_heartbeats.load(Ordering::Acquire) >= 1);
    }

    #[tokio::test]
    async fn get_feature_timeout_fails_branch_without_plaintext_downgrade() {
        let primary_heartbeats = Arc::new(AtomicUsize::new(0));
        let backup_heartbeats = Arc::new(AtomicUsize::new(0));
        let connectors: Vec<Arc<dyn TunnelDialer>> = vec![
            Arc::new(MockServerDialer {
                url: "udp://primary.invalid:22020".parse().unwrap(),
                dials: Arc::new(AtomicUsize::new(0)),
                mode: MockDialerMode::StallGetFeature {
                    heartbeats: primary_heartbeats.clone(),
                },
            }),
            Arc::new(MockServerDialer {
                url: "tcp://backup.invalid:22020".parse().unwrap(),
                dials: Arc::new(AtomicUsize::new(0)),
                mode: MockDialerMode::Serve {
                    auth_state: Arc::new(AtomicU8::new(HeartbeatAuthState::Authorized as u8)),
                    heartbeats: backup_heartbeats.clone(),
                    delay: std::time::Duration::ZERO,
                },
            }),
        ];
        let client = WebClient::<()>::start_multi(
            connectors,
            test_web_client_config(),
            Arc::new(ImmediateStateChangeBackend),
            None,
        );
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while client.connection_state() != WebClientConnectionState::Authorized {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("backup must win while stalled GetFeature primary never downgrades");
        assert_eq!(primary_heartbeats.load(Ordering::Acquire), 0);
        assert!(backup_heartbeats.load(Ordering::Acquire) >= 1);
    }

    #[tokio::test]
    async fn simultaneous_protocol_winners_only_send_heartbeat_on_single_session() {
        let hb_a = Arc::new(AtomicUsize::new(0));
        let hb_b = Arc::new(AtomicUsize::new(0));
        let connectors: Vec<Arc<dyn TunnelDialer>> = vec![
            Arc::new(MockServerDialer {
                url: "udp://a.invalid:22020".parse().unwrap(),
                dials: Arc::new(AtomicUsize::new(0)),
                mode: MockDialerMode::Serve {
                    auth_state: Arc::new(AtomicU8::new(HeartbeatAuthState::Authorized as u8)),
                    heartbeats: hb_a.clone(),
                    delay: std::time::Duration::from_millis(650),
                },
            }),
            Arc::new(MockServerDialer {
                url: "tcp://b.invalid:22020".parse().unwrap(),
                dials: Arc::new(AtomicUsize::new(0)),
                mode: MockDialerMode::Serve {
                    auth_state: Arc::new(AtomicU8::new(HeartbeatAuthState::Authorized as u8)),
                    heartbeats: hb_b.clone(),
                    delay: std::time::Duration::from_millis(50),
                },
            }),
        ];
        let controller = Arc::new(WebClientController {
            config: test_web_client_config(),
            backend: Arc::new(ImmediateStateChangeBackend),
            runtime_id: uuid::Uuid::new_v4(),
            connection_state: ConnectionState::new(),
        });
        let (_winner_idx, winner) =
            race_config_server_connectors(&connectors, &[0, 1], controller.clone())
                .await
                .unwrap();
        // Before start_heartbeat(), neither protocol has received any Heartbeat.
        assert_eq!(hb_a.load(Ordering::Acquire), 0);
        assert_eq!(hb_b.load(Ordering::Acquire), 0);
        winner.start_heartbeat().await;
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while hb_a.load(Ordering::Acquire) + hb_b.load(Ordering::Acquire) == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        let servers_with_hb = usize::from(hb_a.load(Ordering::Acquire) > 0)
            + usize::from(hb_b.load(Ordering::Acquire) > 0);
        assert_eq!(servers_with_hb, 1);
    }

    #[tokio::test]
    async fn auth_rejection_short_circuits_other_protocols() {
        let backup_dials = Arc::new(AtomicUsize::new(0));
        let connectors: Vec<Arc<dyn TunnelDialer>> = vec![
            Arc::new(MockServerDialer {
                url: "udp://primary.invalid:22020".parse().unwrap(),
                dials: Arc::new(AtomicUsize::new(0)),
                mode: MockDialerMode::Serve {
                    auth_state: Arc::new(AtomicU8::new(HeartbeatAuthState::Rejected as u8)),
                    heartbeats: Arc::new(AtomicUsize::new(0)),
                    delay: std::time::Duration::ZERO,
                },
            }),
            Arc::new(MockServerDialer {
                url: "tcp://backup.invalid:22020".parse().unwrap(),
                dials: backup_dials.clone(),
                mode: MockDialerMode::Serve {
                    auth_state: Arc::new(AtomicU8::new(HeartbeatAuthState::Authorized as u8)),
                    heartbeats: Arc::new(AtomicUsize::new(0)),
                    delay: std::time::Duration::ZERO,
                },
            }),
        ];
        let client = WebClient::<()>::start_multi(
            connectors,
            test_web_client_config(),
            Arc::new(ImmediateStateChangeBackend),
            None,
        );
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while client.connection_state() != WebClientConnectionState::Rejected {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("primary rejection must surface immediately");
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(backup_dials.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn single_connection_noise_nk_succeeds_and_wrong_pubkey_blocks_heartbeat() {
        use crate::tunnel::web_security::{
            accept_or_upgrade_server_tunnel_with_key, WebServerStaticKeypair,
        };

        struct NoiseServerDialer {
            url: Url,
            dials: Arc<AtomicUsize>,
            heartbeats: Arc<AtomicUsize>,
            keypair: WebServerStaticKeypair,
        }

        #[async_trait]
        impl TunnelDialer for NoiseServerDialer {
            async fn connect(&self) -> anyhow::Result<Box<dyn Tunnel>> {
                self.dials.fetch_add(1, Ordering::AcqRel);
                let (client_tunnel, server_tunnel) = create_ring_tunnel_pair();
                let keypair = self.keypair.clone();
                let heartbeats = self.heartbeats.clone();
                tokio::spawn(async move {
                    if let Ok((tunnel, true)) = accept_or_upgrade_server_tunnel_with_key(
                        server_tunnel,
                        Some(keypair.private_key()),
                    )
                    .await
                    {
                        let rpc = BidirectRpcManager::new();
                        rpc.rpc_server().registry().register(
                            WebServerServiceServer::new(AuthStateRpc {
                                state: Arc::new(AtomicU8::new(
                                    HeartbeatAuthState::Authorized as u8,
                                )),
                                requests: heartbeats,
                            }),
                            "",
                        );
                        rpc.run_with_tunnel(tunnel);
                        rpc.wait().await;
                    }
                });
                Ok(client_tunnel)
            }

            fn remote_url(&self) -> Url {
                self.url.clone()
            }
        }

        let server_key = WebServerStaticKeypair::generate();
        let ok_dials = Arc::new(AtomicUsize::new(0));
        let ok_heartbeats = Arc::new(AtomicUsize::new(0));
        let mut ok_cfg = test_web_client_config();
        ok_cfg.direct_secure_handshake = true;
        ok_cfg.server_public_key = Some(*server_key.public_key());

        let client = WebClient::<()>::start_multi(
            vec![Arc::new(NoiseServerDialer {
                url: "tcp://controller.invalid:22020".parse().unwrap(),
                dials: ok_dials.clone(),
                heartbeats: ok_heartbeats.clone(),
                keypair: server_key.clone(),
            })],
            ok_cfg,
            Arc::new(ImmediateStateChangeBackend),
            None,
        );
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while client.connection_state() != WebClientConnectionState::Authorized {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("single-connection Noise_NK must authorize");
        assert_eq!(
            ok_dials.load(Ordering::Acquire),
            1,
            "Noise_NK must complete in exactly one connection without a probe dial"
        );
        assert!(ok_heartbeats.load(Ordering::Acquire) >= 1);

        // Wrong pinned public key must fail cryptographically before any Heartbeat is sent.
        let wrong_key = WebServerStaticKeypair::generate();
        let mitm_dials = Arc::new(AtomicUsize::new(0));
        let mitm_heartbeats = Arc::new(AtomicUsize::new(0));
        let mut mitm_cfg = test_web_client_config();
        mitm_cfg.direct_secure_handshake = true;
        mitm_cfg.server_public_key = Some(*wrong_key.public_key());
        let controller = Arc::new(WebClientController {
            config: mitm_cfg,
            backend: Arc::new(ImmediateStateChangeBackend),
            runtime_id: uuid::Uuid::new_v4(),
            connection_state: ConnectionState::new(),
        });
        let dialer: Arc<dyn TunnelDialer> = Arc::new(NoiseServerDialer {
            url: "tcp://controller.invalid:22020".parse().unwrap(),
            dials: mitm_dials.clone(),
            heartbeats: mitm_heartbeats.clone(),
            keypair: server_key,
        });
        let err = establish_session_on_connector(dialer, controller).await;
        assert!(err.is_err(), "mismatched pinned pubkey must fail handshake");
        assert_eq!(mitm_dials.load(Ordering::Acquire), 1);
        assert_eq!(mitm_heartbeats.load(Ordering::Acquire), 0);
    }
}
