#![allow(dead_code)]

#[macro_use]
extern crate rust_i18n;

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use central_network::gateway;

use clap::Parser;
use easytier::tunnel::websocket::WsTunnelListener;
use easytier::{
    common::{
        config::{ConsoleLoggerConfig, FileLoggerConfig, LoggingConfigLoader},
        constants::EASYTIER_VERSION,
        error::Error,
        log,
    },
    proto::rpc::standalone::{
        runtime_rpc_listener_with_context, runtime_udp_tunnel_listener_with_context,
    },
    utils::panic::setup_panic_handler,
};
use easytier_core::{
    socket::{SocketContext, SocketListener},
    tunnel::Tunnel,
};

use easytier::tunnel::IpScheme;
use mimalloc::MiMalloc;

mod central_network;
mod client_manager;
#[cfg(test)]
mod config_server_listener_tests;
mod db;
mod migrator;
mod restful;
mod server_logs;
mod webhook;

#[cfg(feature = "embed")]
mod web;

#[global_allocator]
static GLOBAL_MIMALLOC: MiMalloc = MiMalloc;

rust_i18n::i18n!("locales", fallback = "en");

#[derive(Parser, Debug)]
#[command(name = "easytier-web", author, version = EASYTIER_VERSION , about, long_about = None)]
struct Cli {
    #[arg(
        short,
        long,
        env = "ET_WEB_DB",
        default_value = "et.db",
        help = t!("cli.db").to_string()
    )]
    db: String,

    #[arg(
        long,
        env = "ET_WEB_CONSOLE_LOG_LEVEL",
        help = t!("cli.console_log_level").to_string(),
    )]
    console_log_level: Option<String>,

    #[arg(
        long,
        env = "ET_WEB_FILE_LOG_LEVEL",
        help = t!("cli.file_log_level").to_string(),
    )]
    file_log_level: Option<String>,

    #[arg(
        long,
        env = "ET_WEB_FILE_LOG_DIR",
        help = t!("cli.file_log_dir").to_string(),
    )]
    file_log_dir: Option<String>,

    #[arg(
        long,
        short='c',
        env = "ET_CONFIG_SERVER_PORT",
        default_value = "22020",
        help = t!("cli.config_server_port").to_string(),
    )]
    config_server_port: u16,

    /// Bind the configuration server to this IP; defaults to IPv4 and IPv6 wildcard listeners.
    #[arg(long, env = "ET_CONFIG_SERVER_ADDR")]
    config_server_addr: Option<IpAddr>,

    #[arg(
        long,
        short='p',
        env = "ET_CONFIG_SERVER_PROTOCOL",
        default_value = "udp",
        help = t!("cli.config_server_protocol").to_string(),
    )]
    config_server_protocol: String,

    /// Additional explicit configuration-server listener URLs (repeatable or comma-separated), e.g. ws://127.0.0.1:22021,wss://[::]:22022.
    #[arg(
        long = "config-server-listener",
        env = "ET_CONFIG_SERVER_LISTENERS",
        value_delimiter = ',',
        value_parser = parse_config_server_listener_url,
    )]
    config_server_listeners: Vec<url::Url>,

    /// Public configuration-server URLs, without the device token (repeatable or comma-separated). A path prefix is allowed.
    #[arg(
        long,
        env = "ET_ADVERTISED_CONFIG_SERVER_URL",
        value_delimiter = ',',
        value_parser = parse_advertised_config_server_url,
    )]
    advertised_config_server_url: Vec<String>,

    #[arg(
        long,
        env = "ET_CONFIG_SERVER_HOST",
        help = t!("cli.config_server_host").to_string(),
    )]
    config_server_host: Option<String>,

    /// Optional static X25519 private key (base64 or hex) for Noise_NK controller authentication; auto-generated and persisted in DB if omitted.
    #[arg(long, env = "ET_CONFIG_SERVER_PRIVATE_KEY", hide_env_values = true)]
    config_server_private_key: Option<String>,

    #[arg(
        long,
        short='a',
        env = "ET_API_SERVER_PORT",
        default_value = "11211",
        help = t!("cli.api_server_port").to_string(),
    )]
    api_server_port: u16,

    #[arg(
        long,
        env = "ET_API_SERVER_ADDR",
        default_value = "0.0.0.0",
        help = t!("cli.api_server_addr").to_string(),
    )]
    api_server_addr: IpAddr,

    #[arg(
        long,
        env = "ET_GEOIP_DB",
        help = t!("cli.geoip_db").to_string(),
    )]
    geoip_db: Option<String>,

    #[arg(
        long,
        env = "ET_HEARTBEAT_MIN_RESPONSE_MS",
        default_value = "3500",
        help = t!("cli.heartbeat_min_response_ms").to_string(),
    )]
    heartbeat_min_response_ms: u64,

    #[arg(
        long,
        env = "ET_HEARTBEAT_TIMEOUT_MS",
        default_value = "15000",
        help = t!("cli.heartbeat_timeout_ms").to_string(),
    )]
    heartbeat_timeout_ms: u64,

    #[arg(long, env = "ET_GATEWAY_PEER_URL")]
    gateway_peer_url: Option<url::Url>,

    #[arg(long, env = "ET_GATEWAY_RELAY_DATA", default_value = "false")]
    gateway_relay_data: bool,

    #[cfg(feature = "embed")]
    #[arg(
        long,
        short='l',
        env = "ET_WEB_SERVER_PORT",
        help = t!("cli.web_server_port").to_string(),
    )]
    web_server_port: Option<u16>,

    #[cfg(feature = "embed")]
    #[arg(
        long,
        env = "ET_WEB_SERVER_ADDR",
        default_value = "0.0.0.0",
        help = t!("cli.web_server_addr").to_string(),
    )]
    web_server_addr: IpAddr,

    #[cfg(feature = "embed")]
    #[arg(
        long,
        env = "ET_NO_WEB",
        help = t!("cli.no_web").to_string(),
        default_value = "false"
    )]
    no_web: bool,

    #[cfg(feature = "embed")]
    #[arg(
        long,
        env = "ET_API_HOST",
        help = t!("cli.api_host").to_string()
    )]
    api_host: Option<url::Url>,

    #[command(flatten)]
    feature_flags: FeatureFlags,

    #[command(flatten)]
    oidc: restful::oidc::OidcOptions,

    #[command(flatten)]
    webhook: WebhookOptions,

    #[command(flatten)]
    metrics: restful::observability::MetricsOptions,
}

#[derive(Debug, Clone, Default, clap::Args)]
pub struct WebhookOptions {
    /// Base URL of the webhook endpoint for token validation and event delivery.
    /// When set, incoming tokens are validated via this webhook before local fallback.
    #[arg(long, env = "ET_WEBHOOK_URL")]
    pub webhook_url: Option<String>,

    /// Shared secret used to authenticate outbound webhook calls.
    #[arg(long, env = "ET_WEBHOOK_SECRET", hide_env_values = true)]
    pub webhook_secret: Option<String>,

    /// Token for X-Internal-Auth header. When set, API requests with this header
    /// bypass session authentication.
    #[arg(long, env = "ET_INTERNAL_AUTH_TOKEN", hide_env_values = true)]
    pub internal_auth_token: Option<String>,

    /// Stable identifier for this easytier-web instance when routing webhook callbacks.
    #[arg(long, env = "ET_WEB_INSTANCE_ID")]
    pub web_instance_id: Option<String>,

    /// Reachable base URL for this easytier-web instance's internal REST API.
    #[arg(long, env = "ET_WEB_INSTANCE_API_BASE_URL")]
    pub web_instance_api_base_url: Option<String>,
}

#[derive(Debug, Clone, Default, clap::Args)]
pub struct FeatureFlags {
    /// Whether user registration via the web UI is disabled.
    #[arg(
        long,
        env = "ET_DISABLE_REGISTRATION",
        default_value = "false",
        help = t!("cli.disable_registration").to_string()
    )]
    pub disable_registration: bool,

    /// Whether to auto-create users when they connect via heartbeat with an unknown token.
    #[arg(
        long,
        env = "ET_ALLOW_AUTO_CREATE_USER",
        default_value = "false",
        help = t!("cli.allow_auto_create_user").to_string()
    )]
    pub allow_auto_create_user: bool,
}

impl LoggingConfigLoader for &Cli {
    fn get_console_logger_config(&self) -> ConsoleLoggerConfig {
        ConsoleLoggerConfig {
            level: self.console_log_level.clone(),
        }
    }

    fn get_file_logger_config(&self) -> FileLoggerConfig {
        FileLoggerConfig {
            dir: self.file_log_dir.clone(),
            level: self.file_log_level.clone(),
            file: None,
            size_mb: None,
            count: None,
        }
    }
}

fn underlay_listener_context(addr: std::net::SocketAddr) -> SocketContext {
    let supported = cfg!(any(
        all(target_os = "linux", not(target_env = "ohos")),
        target_os = "windows",
        target_os = "macos",
        target_os = "ios"
    ));
    SocketContext::default()
        .with_uplink((supported && !addr.ip().is_loopback()).then(Default::default))
}

pub fn get_listener_by_url(
    scheme: IpScheme,
    l: &url::Url,
) -> Option<Box<dyn SocketListener<Accepted = Box<dyn Tunnel>>>> {
    Some(match scheme {
        IpScheme::Tcp => {
            let addr = l.socket_addrs(|| Some(11010)).ok()?.into_iter().next()?;
            let context = underlay_listener_context(addr);
            Box::new(runtime_rpc_listener_with_context(addr, context))
        }
        IpScheme::Udp => {
            let addr = l.socket_addrs(|| Some(11010)).ok()?.into_iter().next()?;
            let context = underlay_listener_context(addr);
            Box::new(runtime_udp_tunnel_listener_with_context(
                l.clone(),
                addr,
                context,
            ))
        }
        IpScheme::Ws | IpScheme::Wss => Box::new(WsTunnelListener::new(l.clone())),
        _ => return None,
    })
}

fn parse_config_server_protocols(raw: &str) -> Result<Vec<IpScheme>, Error> {
    let mut schemes = Vec::new();
    for item in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let lower = item.to_ascii_lowercase();
        let scheme: IpScheme = lower
            .parse()
            .map_err(|_| Error::InvalidUrl(item.to_owned()))?;
        if !matches!(
            scheme,
            IpScheme::Tcp | IpScheme::Udp | IpScheme::Ws | IpScheme::Wss
        ) {
            return Err(Error::InvalidUrl(item.to_owned()));
        }
        if !schemes.contains(&scheme) {
            schemes.push(scheme);
        }
    }
    if schemes.is_empty() {
        return Err(Error::InvalidUrl(raw.to_owned()));
    }
    Ok(schemes)
}

fn parse_config_server_listener_url(value: &str) -> Result<url::Url, String> {
    let url = url::Url::parse(value.trim())
        .map_err(|_| "Expected a complete listener URL like ws://127.0.0.1:22021".to_string())?;
    if !matches!(url.scheme(), "udp" | "tcp" | "ws" | "wss")
        || url.host_str().is_none()
        || url.port().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(
            "Use udp/tcp/ws/wss with a literal bind IP and explicit port, without credentials, query or fragment"
                .into(),
        );
    }
    let host = url.host_str().unwrap().trim_matches(|c| c == '[' || c == ']');
    host.parse::<IpAddr>()
        .map_err(|_| format!("Listener host must be a literal IP address, got '{host}'"))?;
    Ok(url)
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

#[derive(Debug, Clone, PartialEq)]
struct ListenerSpec {
    scheme: IpScheme,
    bind_addr: SocketAddr,
    url: url::Url,
}

fn build_listener_specs(
    protocols: &[IpScheme],
    port: u16,
    bind_addr: Option<IpAddr>,
    extra_listeners: &[url::Url],
) -> Result<Vec<ListenerSpec>, String> {
    let mut specs = Vec::new();
    for &scheme in protocols {
        let proto = scheme_name(scheme);
        let addrs: Vec<SocketAddr> = match bind_addr {
            Some(ip) => vec![SocketAddr::new(ip, port)],
            None => vec![
                SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), port),
                SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port),
            ],
        };
        for addr in addrs {
            let url = format!("{proto}://{addr}")
                .parse::<url::Url>()
                .map_err(|e| e.to_string())?;
            specs.push(ListenerSpec {
                scheme,
                bind_addr: addr,
                url,
            });
        }
    }
    for extra in extra_listeners {
        let scheme: IpScheme = extra
            .scheme()
            .parse()
            .map_err(|_| format!("unsupported listener scheme: {}", extra.scheme()))?;
        let host = extra
            .host_str()
            .ok_or_else(|| format!("missing host in listener URL: {extra}"))?
            .trim_matches(|c| c == '[' || c == ']');
        let ip: IpAddr = host
            .parse()
            .map_err(|_| format!("listener host must be a literal IP: {extra}"))?;
        let port = extra
            .port()
            .ok_or_else(|| format!("listener URL must specify a port: {extra}"))?;
        let spec = ListenerSpec {
            scheme,
            bind_addr: SocketAddr::new(ip, port),
            url: extra.clone(),
        };
        if !specs.iter().any(|existing| {
            existing.scheme == spec.scheme && existing.bind_addr == spec.bind_addr
        }) {
            specs.push(spec);
        }
    }

    // Validate L4 transport collisions: UDP and TCP may share a port,
    // while TCP/WS/WSS all bind TCP and cannot share the same IP+port.
    for i in 0..specs.len() {
        for j in (i + 1)..specs.len() {
            let a = &specs[i];
            let b = &specs[j];
            let a_is_udp = a.scheme == IpScheme::Udp;
            let b_is_udp = b.scheme == IpScheme::Udp;
            if a_is_udp != b_is_udp {
                continue;
            }
            if a.bind_addr.port() == 0 || b.bind_addr.port() == 0 {
                continue;
            }
            if a.bind_addr.port() != b.bind_addr.port() {
                continue;
            }
            if a.bind_addr.is_ipv4() != b.bind_addr.is_ipv4() {
                continue;
            }
            let overlaps = a.bind_addr.ip() == b.bind_addr.ip()
                || a.bind_addr.ip().is_unspecified()
                || b.bind_addr.ip().is_unspecified();
            if overlaps {
                return Err(format!(
                    "listener conflict between {} and {} on the same transport port {}",
                    a.url,
                    b.url,
                    a.bind_addr.port()
                ));
            }
        }
    }
    Ok(specs)
}

fn get_dual_stack_listener(
    protocol: &str,
    port: u16,
    bind_addr: Option<IpAddr>,
) -> Result<
    (
        Option<Box<dyn SocketListener<Accepted = Box<dyn Tunnel>>>>,
        Option<Box<dyn SocketListener<Accepted = Box<dyn Tunnel>>>>,
    ),
    Error,
> {
    let scheme = protocol
        .parse()
        .map_err(|_| Error::InvalidUrl(protocol.to_string()))?;
    if !matches!(
        scheme,
        IpScheme::Tcp | IpScheme::Udp | IpScheme::Ws | IpScheme::Wss
    ) {
        return Err(Error::InvalidUrl(protocol.to_string()));
    }
    if let Some(bind_addr) = bind_addr {
        let local = std::net::SocketAddr::new(bind_addr, port);
        let listener =
            get_listener_by_url(scheme, &format!("{protocol}://{local}").parse().unwrap());
        return Ok(if bind_addr.is_ipv6() {
            (listener, None)
        } else {
            (None, listener)
        });
    }
    // Wildcard binding does not require an Internet route (or even a
    // configured global address). Let the actual bind report support for
    // each address family instead of probing an external destination.
    let v6_listener = get_listener_by_url(
        scheme,
        &format!("{protocol}://[::]:{port}").parse().unwrap(),
    );
    let v4_listener = get_listener_by_url(
        scheme,
        &format!("{protocol}://0.0.0.0:{port}").parse().unwrap(),
    );
    Ok((v6_listener, v4_listener))
}

#[cfg(test)]
fn get_config_server_listeners(
    protocol: &str,
    port: u16,
) -> Result<Vec<Box<dyn SocketListener<Accepted = Box<dyn Tunnel>>>>, Error> {
    let protocols = parse_config_server_protocols(protocol)?;
    let specs = build_listener_specs(&protocols, port, None, &[])
        .map_err(|_| Error::InvalidUrl(protocol.to_owned()))?;
    let listeners = specs
        .into_iter()
        .filter_map(|spec| get_listener_by_url(spec.scheme, &spec.url))
        .collect::<Vec<_>>();
    if listeners.is_empty() {
        return Err(Error::InvalidUrl(protocol.to_owned()));
    }
    Ok(listeners)
}

fn parse_advertised_config_server_url(value: &str) -> Result<String, String> {
    let url = url::Url::parse(value)
        .map_err(|_| "Expected a complete configuration-server URL".to_string())?;
    if !matches!(url.scheme(), "udp" | "tcp" | "ws" | "wss")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("Use udp/tcp/ws/wss with a host and optional path prefix, without credentials, query or fragment".into());
    }
    Ok(url.to_string())
}

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() {
    let locale = sys_locale::get_locale().unwrap_or_else(|| String::from("en-US"));
    rust_i18n::set_locale(&locale);
    setup_panic_handler();
    easytier::utils::init_crypto_provider();

    let cli = Cli::parse();
    let server_logs = Arc::new(server_logs::ServerLogs::new());
    log::init_with_event_observer(&cli, false, &["CORE", "easytier_web"], server_logs.clone())
        .unwrap();
    let metrics = restful::observability::Observability::from_options(cli.metrics.clone())
        .unwrap_or_else(|error| {
            eprintln!("Invalid metrics configuration: {error}");
            std::process::exit(2);
        });
    tracing::info!(
        version = EASYTIER_VERSION,
        web_instance_id = ?cli.webhook.web_instance_id,
        api_address = %cli.api_server_addr,
        api_port = cli.api_server_port,
        config_protocol = %cli.config_server_protocol,
        config_port = cli.config_server_port,
        config_address = ?cli.config_server_addr,
        heartbeat_min_response_ms = cli.heartbeat_min_response_ms,
        heartbeat_timeout_ms = cli.heartbeat_timeout_ms,
        webhook_enabled = cli.webhook.webhook_url.as_deref().is_some_and(|url| !url.trim().is_empty()),
        rust_log_override = std::env::var_os("RUST_LOG").is_some(),
        console_log_override = cli.console_log_level.is_some(),
        "easytier-web starting"
    );

    // Validate OIDC configuration: check split-deploy specific requirements
    // Basic OIDC parameter validation is handled in OidcConfig::from_params
    if cli.oidc.any_param_provided() {
        let is_split_deploy = {
            #[cfg(feature = "embed")]
            {
                let embed_split_by_port = cli.web_server_port.is_some()
                    && cli.web_server_port != Some(cli.api_server_port);
                cli.no_web || embed_split_by_port
            }
            #[cfg(not(feature = "embed"))]
            {
                true
            }
        };

        if is_split_deploy && cli.oidc.oidc_frontend_base_url.is_none() {
            eprintln!("Error: --oidc-frontend-base-url is required in split-deploy mode");
            eprintln!(
                "When frontend and API are deployed separately, you must specify the frontend URL"
            );
            eprintln!("Example: --oidc-frontend-base-url http://your-frontend-domain.com");
            std::process::exit(1);
        }
    }

    // let db = db::Db::new(":memory:").await.unwrap();
    let db = db::Db::new(cli.db).await.unwrap();
    let feature_flags = Arc::new(cli.feature_flags);
    let mut webhook_config = webhook::WebhookConfig::new(
        cli.webhook.webhook_url,
        cli.webhook.webhook_secret,
        cli.webhook.internal_auth_token,
        cli.webhook.web_instance_id,
        cli.webhook.web_instance_api_base_url,
    );
    let central_mode = !webhook_config.has_external_endpoint();
    if central_mode {
        webhook_config =
            webhook_config.with_handler(Arc::new(central_network::device_auth::DeviceAuth::new(
                db.clone(),
                feature_flags.allow_auto_create_user,
            )));
    } else if cli.gateway_peer_url.is_some() {
        eprintln!("Gateway requires central network mode; remove --webhook-url");
        std::process::exit(2);
    }
    let webhook_config = Arc::new(webhook_config);
    let heartbeat_policy = client_manager::HeartbeatPolicy::from_millis(
        cli.heartbeat_min_response_ms,
        cli.heartbeat_timeout_ms,
    )
    .unwrap_or_else(|error| {
        eprintln!("Invalid heartbeat configuration: {error}");
        std::process::exit(2);
    });

    let config_protocols = parse_config_server_protocols(&cli.config_server_protocol)
        .unwrap_or_else(|error| {
            eprintln!("Invalid config-server protocol configuration: {error}");
            std::process::exit(2);
        });
    let listener_specs = build_listener_specs(
        &config_protocols,
        cli.config_server_port,
        cli.config_server_addr,
        &cli.config_server_listeners,
    )
    .unwrap_or_else(|error| {
        eprintln!("Invalid config-server listener configuration: {error}");
        std::process::exit(2);
    });
    let mut enabled_schemes = Vec::new();
    for spec in &listener_specs {
        if !enabled_schemes.contains(&spec.scheme) {
            enabled_schemes.push(spec.scheme);
        }
    }

    let shared_udp_control = Arc::new(gateway::shared_udp::SharedUdpControlEndpoints::default());
    let network_instances = cli.gateway_peer_url.as_ref().map(|peer_url| {
        let config = gateway::GatewayConfig {
            peer_url: peer_url.to_string(),
            relay_data: cli.gateway_relay_data,
        };
        config
            .validate_against_schemes(&enabled_schemes)
            .unwrap_or_else(|error| {
                eprintln!("Invalid Gateway configuration: {error}");
                std::process::exit(2);
            });
        Arc::new(gateway::NetworkInstanceManager::with_shared_udp_control(
            config,
            shared_udp_control.clone(),
        ))
    });

    let controller_keypair = Arc::new(
        db.load_or_create_controller_keypair(cli.config_server_private_key.as_deref())
            .await
            .unwrap_or_else(|error| {
                eprintln!("Invalid controller static key configuration: {error}");
                std::process::exit(2);
            }),
    );
    let controller_public_key_b64 = controller_keypair.public_key_b64();
    tracing::info!(
        config_server_public_key = %controller_public_key_b64,
        "controller Noise_NK identity ready"
    );

    let mut mgr = client_manager::ClientManager::new(
        db.clone(),
        cli.geoip_db,
        heartbeat_policy,
        feature_flags.clone(),
        webhook_config.clone(),
    )
    .with_static_keypair(controller_keypair);
    for spec in &listener_specs {
        let Some(listener) = get_listener_by_url(spec.scheme, &spec.url) else {
            tracing::warn!(url = %spec.url, "unsupported configuration listener skipped");
            continue;
        };
        // add_listener owns listen(). A family that is unavailable must not
        // prevent the other family from serving LAN-only clients.
        let result = if let Some(instances) = network_instances.as_ref() {
            let endpoints = shared_udp_control.clone();
            mgr.add_listener_with_lifetime(
                gateway::listener::GatewayListener::new(listener, instances.clone()),
                move |actual_url| endpoints.register(actual_url),
            )
            .await
        } else {
            mgr.add_listener(listener).await
        };
        if let Err(error) = result {
            tracing::warn!(%error, url = %spec.url, "configuration listener address family unavailable");
        }
    }
    if !mgr.is_running() {
        eprintln!(
            "Cannot bind a configuration-server listener; check protocol, port and address-family support"
        );
        std::process::exit(2);
    }

    let mgr = Arc::new(mgr);
    let central_service = Arc::new(
        central_network::service::CentralNetworkService::with_gateway(
            db.clone(),
            mgr.clone(),
            network_instances,
        ),
    );
    if central_mode {
        central_service.start_reconciler();
    }

    #[cfg(feature = "embed")]
    let (web_router_restful, web_router_static) = if cli.no_web {
        (None, None)
    } else {
        let web_router = web::build_router(cli.api_host.clone());
        if cli.web_server_port.is_none()
            || (cli.web_server_port == Some(cli.api_server_port)
                && cli.web_server_addr == cli.api_server_addr)
        {
            (Some(web_router), None)
        } else {
            (None, Some(web_router))
        }
    };
    #[cfg(not(feature = "embed"))]
    let web_router_restful = None;

    let oidc_config = if cli.oidc.oidc_issuer_url.is_some() {
        match restful::oidc::OidcConfig::from_params(cli.oidc).await {
            Ok(config) => config,
            Err(e) => {
                eprintln!("Failed to initialize OIDC: {:?}", e);
                eprintln!("Please check your OIDC configuration (issuer URL, client ID, etc.)");
                std::process::exit(1);
            }
        }
    } else {
        restful::oidc::OidcConfig::disabled()
    };

    let mut advertised_urls = Vec::new();
    for url in cli.advertised_config_server_url {
        if !advertised_urls.contains(&url) {
            advertised_urls.push(url);
        }
    }
    let primary_protocol = scheme_name(config_protocols[0]).to_owned();
    let advertised_protocols: Vec<String> = config_protocols
        .iter()
        .map(|&s| scheme_name(s).to_owned())
        .collect();

    let _restful_server_tasks = restful::RestfulServer::new(
        std::net::SocketAddr::new(cli.api_server_addr, cli.api_server_port),
        mgr.clone(),
        central_service,
        db,
        web_router_restful,
        feature_flags,
        oidc_config,
        webhook_config,
        primary_protocol,
        advertised_protocols,
        cli.config_server_port,
        cli.config_server_host,
        advertised_urls,
        Some(controller_public_key_b64),
        Arc::new(metrics),
        server_logs,
    )
    .await
    .unwrap()
    .start()
    .await
    .unwrap();

    #[cfg(feature = "embed")]
    let _web_server_task = if let Some(web_router) = web_router_static {
        Some(
            web::WebServer::new(
                std::net::SocketAddr::new(cli.web_server_addr, cli.web_server_port.unwrap_or(0)),
                web_router,
            )
            .await
            .unwrap()
            .start()
            .await
            .unwrap(),
        )
    } else {
        None
    };

    tracing::info!("easytier-web ready");
    tokio::signal::ctrl_c().await.unwrap();
    tracing::info!("easytier-web stopping");
}

#[cfg(test)]
mod entry_url_tests {
    use std::time::Duration;

    use clap::Parser;
    use easytier::proto::rpc::standalone::{runtime_rpc_dialer, runtime_udp_tunnel_dialer};
    use easytier_core::connectivity::protocol::raw::TunnelDialer;

    use super::{Cli, get_dual_stack_listener, parse_advertised_config_server_url};

    #[test]
    fn configuration_listener_address_is_optional_and_requires_an_ip() {
        assert!(
            Cli::try_parse_from(["easytier-web"])
                .unwrap()
                .config_server_addr
                .is_none()
        );
        for address in ["127.0.0.1", "::1", "192.0.2.1", "2001:db8::1"] {
            let cli =
                Cli::try_parse_from(["easytier-web", "--config-server-addr", address]).unwrap();
            assert_eq!(cli.config_server_addr, Some(address.parse().unwrap()));
        }
        for address in ["localhost", "127.0.0.1:22020", "invalid"] {
            assert!(
                Cli::try_parse_from(["easytier-web", "--config-server-addr", address,]).is_err()
            );
        }
    }

    #[test]
    #[cfg(any(
        all(target_os = "linux", not(target_env = "ohos")),
        target_os = "windows",
        target_os = "macos",
        target_os = "ios"
    ))]
    fn configuration_listener_keeps_non_loopback_uplink_restrictions() {
        for address in ["0.0.0.0:0", "[::]:0", "192.0.2.1:0", "[2001:db8::1]:0"] {
            let context = super::underlay_listener_context(address.parse().unwrap());
            assert!(context.uplink.is_some(), "{address}");
        }
        for address in ["127.0.0.1:0", "[::1]:0"] {
            let context = super::underlay_listener_context(address.parse().unwrap());
            assert!(context.uplink.is_none(), "{address}");
        }
    }

    async fn assert_loopback_configuration_sessions(bind_addr: std::net::IpAddr) {
        for protocol in ["tcp", "udp"] {
            let (v6, v4) = get_dual_stack_listener(protocol, 0, Some(bind_addr)).unwrap();
            assert_eq!(v6.is_some(), bind_addr.is_ipv6());
            assert_eq!(v4.is_some(), bind_addr.is_ipv4());
            let mut listener = v6.or(v4).unwrap();
            listener.listen().await.unwrap_or_else(|error| {
                panic!("{protocol} configuration listener on {bind_addr}: {error}")
            });
            let local_url = listener.local_url();
            assert_ne!(local_url.port().unwrap(), 0);
            let dialer: Box<dyn TunnelDialer> = match protocol {
                "tcp" => Box::new(runtime_rpc_dialer(local_url.clone())),
                "udp" => Box::new(runtime_udp_tunnel_dialer(local_url.clone())),
                _ => unreachable!(),
            };
            let (accepted, connected) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::try_join!(listener.accept(), dialer.connect())
            })
            .await
            .unwrap_or_else(|error| {
                panic!("{protocol} configuration session on {bind_addr}: {error}")
            })
            .unwrap();
            assert_eq!(
                accepted.info().unwrap().local_addr.unwrap().url,
                local_url.as_str()
            );
            assert_eq!(
                connected.info().unwrap().remote_addr.unwrap().url,
                local_url.as_str()
            );
        }
    }

    #[tokio::test]
    async fn loopback_configuration_listeners_accept_ipv4_sessions() {
        assert_loopback_configuration_sessions("127.0.0.1".parse().unwrap()).await;
    }

    #[tokio::test]
    async fn loopback_configuration_listeners_accept_ipv6_sessions() {
        assert_loopback_configuration_sessions("::1".parse().unwrap()).await;
    }

    #[tokio::test]
    async fn listener_candidates_do_not_require_external_routes() {
        for protocol in ["tcp", "udp", "ws", "wss"] {
            let (v6, v4) = get_dual_stack_listener(protocol, 0, None).unwrap();
            assert!(v6.is_some(), "{protocol} should provide IPv6 listener");
            assert!(v4.is_some(), "{protocol} should provide IPv4 listener");
        }
    }

    #[test]
    fn multi_protocol_listeners_allow_udp_tcp_same_port_and_reject_tcp_ws_collision() {
        let udp_tcp = super::parse_config_server_protocols("udp,tcp").unwrap();
        let specs = super::build_listener_specs(&udp_tcp, 22020, None, &[]).unwrap();
        assert_eq!(specs.len(), 4);

        let tcp_ws = super::parse_config_server_protocols("tcp,ws").unwrap();
        assert!(super::build_listener_specs(&tcp_ws, 22020, None, &[]).is_err());

        let extra = vec!["ws://127.0.0.1:22021".parse().unwrap()];
        let combined = super::build_listener_specs(&udp_tcp, 22020, None, &extra).unwrap();
        assert_eq!(combined.len(), 5);
    }

    #[test]
    fn cli_accepts_multiple_advertised_urls_and_extra_listeners() {
        let cli = Cli::try_parse_from([
            "easytier-web",
            "--config-server-protocol",
            "udp,tcp",
            "--config-server-listener",
            "ws://127.0.0.1:22021",
            "--advertised-config-server-url",
            "udp://vpn.example:22020,tcp://vpn.example:22020",
            "--advertised-config-server-url",
            "wss://vpn.example/ws",
        ])
        .unwrap();
        assert_eq!(cli.config_server_protocol, "udp,tcp");
        assert_eq!(cli.config_server_listeners.len(), 1);
        assert_eq!(
            cli.advertised_config_server_url,
            vec![
                "udp://vpn.example:22020",
                "tcp://vpn.example:22020",
                "wss://vpn.example/ws",
            ]
        );
    }

    #[test]
    fn advertised_entry_keeps_ipv6_and_websocket_path_prefix() {
        assert_eq!(
            parse_advertised_config_server_url("udp://[2001:db8::1]:22020").unwrap(),
            "udp://[2001:db8::1]:22020"
        );
        assert_eq!(
            parse_advertised_config_server_url("wss://vpn.example.com/config/managed/").unwrap(),
            "wss://vpn.example.com/config/managed/"
        );
        for invalid in [
            "vpn.example.com",
            "https://vpn.example.com",
            "udp://user:secret@vpn.example.com:22020",
            "udp://vpn.example.com:22020?secret=value",
            "ws://vpn.example.com/#secret",
        ] {
            assert!(
                parse_advertised_config_server_url(invalid).is_err(),
                "{invalid}"
            );
        }
    }
}
