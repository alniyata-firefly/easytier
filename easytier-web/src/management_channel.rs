//! 控制台管理通道（`-w` / 配置服务器监听器与对外通告地址）运行期热管理与持久化。

use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
};

use easytier::tunnel::IpScheme;
use tokio::sync::{Mutex, RwLock};

use crate::{
    central_network::gateway::{
        NetworkInstanceManager, listener::GatewayListener, shared_udp::SharedUdpControlEndpoints,
    },
    client_manager::ClientManager,
    db::Db,
    get_listener_by_url,
};

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ManagementChannelStatus {
    pub listeners: Vec<String>,
    pub advertised_urls: Vec<String>,
    pub active_listeners: Vec<String>,
    pub default_listeners: Vec<String>,
    pub default_advertised_urls: Vec<String>,
    pub customized: bool,
}

#[derive(Debug, Clone)]
pub struct ManagementChannelConsoleSnapshot {
    pub primary_protocol: String,
    pub protocols: Vec<String>,
    pub port: u16,
    pub advertised_urls: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum ManagementChannelError {
    #[error("{0}")]
    Invalid(String),
    #[error("failed to bind management channel listener: {0}")]
    Bind(String),
    #[error("database error: {0}")]
    Database(String),
}

#[derive(Debug, Clone)]
struct ParsedListener {
    canonical: String,
    scheme: IpScheme,
    bind_addr: SocketAddr,
    url: url::Url,
}

fn scheme_name(scheme: IpScheme) -> &'static str {
    match scheme {
        IpScheme::Tcp => "tcp",
        IpScheme::Udp => "udp",
        IpScheme::Ws => "ws",
        IpScheme::Wss => "wss",
        _ => "unknown",
    }
}

fn parse_listener(raw: &str) -> Result<ParsedListener, String> {
    let trimmed = raw.trim();
    let url = url::Url::parse(trimmed)
        .map_err(|_| format!("invalid management listener URL: {trimmed}"))?;
    let scheme: IpScheme = url
        .scheme()
        .parse()
        .map_err(|_| format!("unsupported management listener protocol: {}", url.scheme()))?;
    if !matches!(
        scheme,
        IpScheme::Tcp | IpScheme::Udp | IpScheme::Ws | IpScheme::Wss
    ) {
        return Err(format!(
            "unsupported management listener protocol '{}': only udp/tcp/ws/wss are supported",
            url.scheme()
        ));
    }
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || (!url.path().is_empty() && url.path() != "/")
    {
        return Err(format!(
            "management listener URL must contain only scheme, literal IP and explicit port: {trimmed}"
        ));
    }
    let host = url
        .host_str()
        .ok_or_else(|| format!("management listener missing bind IP: {trimmed}"))?
        .trim_matches(|c| c == '[' || c == ']');
    let ip: IpAddr = host
        .parse()
        .map_err(|_| format!("management listener host must be a literal IP address: {trimmed}"))?;
    let port = url
        .port()
        .ok_or_else(|| format!("management listener must specify an explicit port: {trimmed}"))?;
    if port == 0 {
        return Err(format!(
            "management listener port must be non-zero: {trimmed}"
        ));
    }
    Ok(ParsedListener {
        canonical: url.to_string(),
        scheme,
        bind_addr: SocketAddr::new(ip, port),
        url,
    })
}

fn listeners_conflict(left: &ParsedListener, right: &ParsedListener) -> bool {
    let left_udp = left.scheme == IpScheme::Udp;
    let right_udp = right.scheme == IpScheme::Udp;
    if left_udp != right_udp {
        return false;
    }
    if left.bind_addr.port() != right.bind_addr.port() {
        return false;
    }
    if left.bind_addr.is_ipv4() != right.bind_addr.is_ipv4() {
        return false;
    }
    left.bind_addr.ip() == right.bind_addr.ip()
        || left.bind_addr.ip().is_unspecified()
        || right.bind_addr.ip().is_unspecified()
}

fn parse_and_validate_listeners(raw_list: &[String]) -> Result<Vec<ParsedListener>, String> {
    let mut parsed = Vec::new();
    for raw in raw_list {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let item = parse_listener(trimmed)?;
        if parsed
            .iter()
            .any(|existing: &ParsedListener| existing.canonical == item.canonical)
        {
            continue;
        }
        for existing in &parsed {
            if listeners_conflict(existing, &item) {
                return Err(format!(
                    "management listener conflict between {} and {} on port {}",
                    existing.canonical,
                    item.canonical,
                    item.bind_addr.port()
                ));
            }
        }
        parsed.push(item);
    }
    if parsed.is_empty() {
        return Err("at least one management channel listener is required".to_owned());
    }
    Ok(parsed)
}

fn parse_and_validate_advertised_urls(raw_list: &[String]) -> Result<Vec<String>, String> {
    let mut normalized = Vec::new();
    for raw in raw_list {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let url = url::Url::parse(trimmed)
            .map_err(|_| format!("invalid advertised management URL: {trimmed}"))?;
        if !matches!(url.scheme(), "udp" | "tcp" | "ws" | "wss")
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(format!(
                "advertised management URL must use udp/tcp/ws/wss with host and optional path only: {trimmed}"
            ));
        }
        let canonical = url.to_string();
        if !normalized.contains(&canonical) {
            normalized.push(canonical);
        }
    }
    Ok(normalized)
}

#[derive(Debug, Clone)]
struct RuntimeState {
    configured_listeners: Vec<String>,
    active_listeners: Vec<ParsedListener>,
    advertised_urls: Vec<String>,
    customized: bool,
}

pub struct ManagementChannelController {
    db: Db,
    client_manager: Arc<ClientManager>,
    network_instances: Option<Arc<NetworkInstanceManager>>,
    shared_udp_control: Arc<SharedUdpControlEndpoints>,
    default_listeners: Vec<String>,
    default_advertised_urls: Vec<String>,
    default_port: u16,
    state: RwLock<RuntimeState>,
    mutation_lock: Mutex<()>,
}

impl ManagementChannelController {
    pub fn new(
        db: Db,
        client_manager: Arc<ClientManager>,
        network_instances: Option<Arc<NetworkInstanceManager>>,
        shared_udp_control: Arc<SharedUdpControlEndpoints>,
        default_listeners: Vec<String>,
        default_advertised_urls: Vec<String>,
        default_port: u16,
    ) -> Self {
        let initial_state = RuntimeState {
            configured_listeners: default_listeners.clone(),
            active_listeners: Vec::new(),
            advertised_urls: default_advertised_urls.clone(),
            customized: false,
        };
        Self {
            db,
            client_manager,
            network_instances,
            shared_udp_control,
            default_listeners,
            default_advertised_urls,
            default_port,
            state: RwLock::new(initial_state),
            mutation_lock: Mutex::new(()),
        }
    }

    async fn bind_single(&self, spec: &ParsedListener) -> Result<(), String> {
        let Some(listener) = get_listener_by_url(spec.scheme, &spec.url) else {
            return Err(format!("unsupported listener URL: {}", spec.canonical));
        };
        let key = spec.canonical.clone();
        if let Some(instances) = self.network_instances.as_ref() {
            let endpoints = self.shared_udp_control.clone();
            self.client_manager
                .spawn_managed_listener(
                    key,
                    GatewayListener::new(listener, instances.clone()),
                    move |actual_url| endpoints.register(actual_url),
                )
                .await
                .map(|_| ())
                .map_err(|error| format!("{}: {error}", spec.canonical))
        } else {
            self.client_manager
                .spawn_managed_listener(key, listener, |_| ())
                .await
                .map(|_| ())
                .map_err(|error| format!("{}: {error}", spec.canonical))
        }
    }

    fn sync_gateway_shared_listeners(&self, active: &[ParsedListener]) {
        if let Some(instances) = self.network_instances.as_ref() {
            instances
                .config()
                .set_shared_listeners(active.iter().map(|item| item.canonical.clone()).collect());
        }
    }

    /// 服务启动时加载数据库中的自定义管理通道配置；若未配置或全部绑定失败，则回退至启动默认参数。
    pub async fn start_initial(&self) -> Result<(), String> {
        let _guard = self.mutation_lock.lock().await;
        let stored = match self.db.load_management_channel_config().await {
            Ok(value) => value,
            Err(error) => {
                tracing::warn!(%error, "failed to load stored management channel config; using startup defaults");
                None
            }
        };

        if let Some((stored_listeners, stored_advertised)) = stored {
            match (
                parse_and_validate_listeners(&stored_listeners),
                parse_and_validate_advertised_urls(&stored_advertised),
            ) {
                (Ok(parsed_listeners), Ok(parsed_advertised)) => {
                    let mut bound = Vec::new();
                    for spec in &parsed_listeners {
                        match self.bind_single(spec).await {
                            Ok(()) => bound.push(spec.clone()),
                            Err(error) => {
                                tracing::warn!(%error, "stored management listener unavailable during startup");
                            }
                        }
                    }
                    if !bound.is_empty() {
                        self.sync_gateway_shared_listeners(&bound);
                        let mut state = self.state.write().await;
                        state.configured_listeners = parsed_listeners
                            .into_iter()
                            .map(|item| item.canonical)
                            .collect();
                        state.active_listeners = bound;
                        state.advertised_urls = parsed_advertised;
                        state.customized = true;
                        return Ok(());
                    }
                    tracing::warn!(
                        "all stored management channel listeners failed to bind; falling back to startup defaults"
                    );
                }
                (Err(error), _) | (_, Err(error)) => {
                    tracing::warn!(%error, "stored management channel config invalid; falling back to startup defaults");
                }
            }
        }

        let parsed_defaults = parse_and_validate_listeners(&self.default_listeners)?;
        let mut bound = Vec::new();
        for spec in &parsed_defaults {
            match self.bind_single(spec).await {
                Ok(()) => bound.push(spec.clone()),
                Err(error) => {
                    tracing::warn!(%error, "configuration listener address family unavailable");
                }
            }
        }
        if bound.is_empty() {
            return Err("cannot bind any configuration-server listener".to_owned());
        }
        self.sync_gateway_shared_listeners(&bound);
        let mut state = self.state.write().await;
        state.configured_listeners = parsed_defaults
            .into_iter()
            .map(|item| item.canonical)
            .collect();
        state.active_listeners = bound;
        state.advertised_urls = self.default_advertised_urls.clone();
        state.customized = false;
        Ok(())
    }

    pub async fn status(&self) -> ManagementChannelStatus {
        let state = self.state.read().await;
        ManagementChannelStatus {
            listeners: state.configured_listeners.clone(),
            advertised_urls: state.advertised_urls.clone(),
            active_listeners: state
                .active_listeners
                .iter()
                .map(|item| item.canonical.clone())
                .collect(),
            default_listeners: self.default_listeners.clone(),
            default_advertised_urls: self.default_advertised_urls.clone(),
            customized: state.customized,
        }
    }

    pub async fn console_snapshot(&self) -> ManagementChannelConsoleSnapshot {
        let state = self.state.read().await;
        let mut protocols = Vec::new();
        for listener in &state.active_listeners {
            let name = scheme_name(listener.scheme).to_owned();
            if !protocols.contains(&name) {
                protocols.push(name);
            }
        }
        if protocols.is_empty() {
            protocols.push("udp".to_owned());
        }
        let primary_protocol = protocols[0].clone();
        let port = state
            .active_listeners
            .first()
            .map(|item| item.bind_addr.port())
            .unwrap_or(self.default_port);
        ManagementChannelConsoleSnapshot {
            primary_protocol,
            protocols,
            port,
            advertised_urls: state.advertised_urls.clone(),
        }
    }

    /// 运行期热更新管理通道监听列表与对外通告地址；不中断未变更监听器与已建立的客户端会话。
    pub async fn apply(
        &self,
        listeners: Vec<String>,
        advertised_urls: Vec<String>,
    ) -> Result<ManagementChannelStatus, ManagementChannelError> {
        self.apply_inner(listeners, advertised_urls, true).await
    }

    /// 恢复为服务启动参数（`web.env` / CLI）指定的默认管理通道配置并清除数据库覆盖。
    pub async fn reset_to_defaults(
        &self,
    ) -> Result<ManagementChannelStatus, ManagementChannelError> {
        self.apply_inner(
            self.default_listeners.clone(),
            self.default_advertised_urls.clone(),
            false,
        )
        .await
    }

    async fn apply_inner(
        &self,
        listeners: Vec<String>,
        advertised_urls: Vec<String>,
        persist_custom: bool,
    ) -> Result<ManagementChannelStatus, ManagementChannelError> {
        let desired_listeners =
            parse_and_validate_listeners(&listeners).map_err(ManagementChannelError::Invalid)?;
        let desired_advertised = parse_and_validate_advertised_urls(&advertised_urls)
            .map_err(ManagementChannelError::Invalid)?;

        let _guard = self.mutation_lock.lock().await;
        let current_active = self.state.read().await.active_listeners.clone();

        let kept: Vec<ParsedListener> = current_active
            .iter()
            .filter(|cur| {
                desired_listeners
                    .iter()
                    .any(|des| des.canonical == cur.canonical)
            })
            .cloned()
            .collect();
        let to_stop: Vec<ParsedListener> = current_active
            .iter()
            .filter(|cur| {
                !desired_listeners
                    .iter()
                    .any(|des| des.canonical == cur.canonical)
            })
            .cloned()
            .collect();
        let to_start: Vec<ParsedListener> = desired_listeners
            .iter()
            .filter(|des| {
                !current_active
                    .iter()
                    .any(|cur| cur.canonical == des.canonical)
            })
            .cloned()
            .collect();

        // 先尝试绑定与待停止旧监听无端口重叠的新监听器，减少潜在端口切换中断。
        let (overlapping_start, non_overlapping_start): (Vec<_>, Vec<_>) = to_start
            .into_iter()
            .partition(|new_spec| to_stop.iter().any(|old| listeners_conflict(old, new_spec)));

        let mut newly_bound: Vec<ParsedListener> = Vec::new();
        let mut stopped_old: Vec<ParsedListener> = Vec::new();

        for spec in &non_overlapping_start {
            if let Err(error) = self.bind_single(spec).await {
                for bound in &newly_bound {
                    self.client_manager
                        .stop_managed_listener(&bound.canonical)
                        .await;
                }
                return Err(ManagementChannelError::Bind(error));
            }
            newly_bound.push(spec.clone());
        }

        // 若新监听与待移除旧监听重叠（例如同端口切换协议），先停掉对应旧监听释放端口再绑定新监听。
        let overlapping_old: Vec<ParsedListener> = to_stop
            .iter()
            .filter(|old| {
                overlapping_start
                    .iter()
                    .any(|new_spec| listeners_conflict(old, new_spec))
            })
            .cloned()
            .collect();
        for old in &overlapping_old {
            self.client_manager
                .stop_managed_listener(&old.canonical)
                .await;
            stopped_old.push(old.clone());
        }

        for spec in &overlapping_start {
            if let Err(error) = self.bind_single(spec).await {
                for bound in &newly_bound {
                    self.client_manager
                        .stop_managed_listener(&bound.canonical)
                        .await;
                }
                for old in &stopped_old {
                    let _ = self.bind_single(old).await;
                }
                return Err(ManagementChannelError::Bind(error));
            }
            newly_bound.push(spec.clone());
        }

        // 所有新监听器绑定成功后，停止剩余已移除的旧监听器。
        for old in &to_stop {
            if !stopped_old
                .iter()
                .any(|item| item.canonical == old.canonical)
            {
                self.client_manager
                    .stop_managed_listener(&old.canonical)
                    .await;
                stopped_old.push(old.clone());
            }
        }

        let mut final_active = Vec::with_capacity(desired_listeners.len());
        for des in &desired_listeners {
            if kept.iter().any(|k| k.canonical == des.canonical)
                || newly_bound.iter().any(|b| b.canonical == des.canonical)
            {
                final_active.push(des.clone());
            }
        }
        if final_active.is_empty() {
            for old in &stopped_old {
                let _ = self.bind_single(old).await;
            }
            return Err(ManagementChannelError::Bind(
                "at least one management channel listener must remain active".to_owned(),
            ));
        }

        let configured_urls: Vec<String> = desired_listeners
            .iter()
            .map(|item| item.canonical.clone())
            .collect();
        let db_result = if persist_custom {
            self.db
                .save_management_channel_config(&configured_urls, &desired_advertised)
                .await
        } else {
            self.db.clear_management_channel_config().await
        };
        if let Err(error) = db_result {
            // 数据库持久化失败时回滚监听变更，保持运行态与持久化态一致。
            for bound in &newly_bound {
                self.client_manager
                    .stop_managed_listener(&bound.canonical)
                    .await;
            }
            for old in &stopped_old {
                let _ = self.bind_single(old).await;
            }
            return Err(ManagementChannelError::Database(error.to_string()));
        }

        self.sync_gateway_shared_listeners(&final_active);
        {
            let mut state = self.state.write().await;
            state.configured_listeners = configured_urls;
            state.active_listeners = final_active;
            state.advertised_urls = desired_advertised;
            state.customized = persist_custom;
        }
        Ok(self.status().await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        FeatureFlags, central_network::gateway::GatewayConfig, client_manager::HeartbeatPolicy,
        webhook::WebhookConfig,
    };

    fn free_tcp_port() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    }

    #[tokio::test]
    async fn management_channel_hot_reloads_persists_and_resets_listeners() {
        let port_a = free_tcp_port();
        let port_b = free_tcp_port();
        let db = Db::memory_db().await;
        let client_manager = Arc::new(ClientManager::new(
            db.clone(),
            None,
            HeartbeatPolicy::default(),
            Arc::new(FeatureFlags::default()),
            Arc::new(WebhookConfig::new(None, None, None, None, None)),
        ));
        let shared_udp = Arc::new(SharedUdpControlEndpoints::default());
        let gateway_instances = Arc::new(NetworkInstanceManager::with_shared_udp_control(
            GatewayConfig::with_shared_listeners(
                vec![format!("tcp://127.0.0.1:{port_a}")],
                vec![format!("tcp://127.0.0.1:{port_a}")],
                true,
            ),
            shared_udp.clone(),
        ));

        let controller = ManagementChannelController::new(
            db.clone(),
            client_manager.clone(),
            Some(gateway_instances.clone()),
            shared_udp,
            vec![format!("tcp://127.0.0.1:{port_a}")],
            vec![format!("tcp://198.51.100.1:{port_a}")],
            port_a,
        );
        controller.start_initial().await.unwrap();
        tokio::net::TcpStream::connect(("127.0.0.1", port_a))
            .await
            .expect("initial TCP listener must accept connections");

        // 热切换到新端口，同时更新对外通告地址与共享网关监听视图。
        let updated = controller
            .apply(
                vec![format!("tcp://127.0.0.1:{port_b}")],
                vec![format!("tcp://198.51.100.2:{port_b}")],
            )
            .await
            .unwrap();
        assert!(updated.customized);
        assert_eq!(
            updated.active_listeners,
            vec![format!("tcp://127.0.0.1:{port_b}")]
        );
        assert_eq!(
            gateway_instances.config().shared_listeners(),
            vec![format!("tcp://127.0.0.1:{port_b}")]
        );
        tokio::net::TcpStream::connect(("127.0.0.1", port_b))
            .await
            .expect("hot-added TCP listener must accept connections");
        assert!(
            tokio::net::TcpStream::connect(("127.0.0.1", port_a))
                .await
                .is_err(),
            "removed listener must release its TCP port"
        );

        // 冲突配置应被拒绝，现有监听不受影响。
        assert!(
            controller
                .apply(
                    vec![
                        format!("tcp://127.0.0.1:{port_b}"),
                        format!("ws://127.0.0.1:{port_b}"),
                    ],
                    vec![],
                )
                .await
                .is_err()
        );
        tokio::net::TcpStream::connect(("127.0.0.1", port_b))
            .await
            .expect("rejected update must not disturb existing listener");

        // 恢复默认并清除持久化覆盖。
        let reset = controller.reset_to_defaults().await.unwrap();
        assert!(!reset.customized);
        assert_eq!(
            reset.active_listeners,
            vec![format!("tcp://127.0.0.1:{port_a}")]
        );
        assert!(db.load_management_channel_config().await.unwrap().is_none());
        tokio::net::TcpStream::connect(("127.0.0.1", port_a))
            .await
            .expect("default listener must be restored");
    }
}
