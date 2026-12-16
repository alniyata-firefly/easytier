use std::sync::Arc;

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use easytier_core::{
    config::toml::ConfigLoader as _,
    connectivity::{manual::ManualTunnelConnector, protocol::raw::TunnelDialer},
    management::{ConfigServerEndpoint, ConfigServerEndpoints, WebClientConfig},
    socket::IpVersion,
    tunnel::Tunnel,
};
use url::Url;

#[cfg(feature = "management")]
use crate::{
    common::os_info::collect_device_os_info, instance::config_storage::NativeConfigFileStorage,
    rpc_service::logger::NativeLoggerControl,
};
use crate::{
    common::{
        MachineIdOptions, config::TomlConfigLoader, constants::EASYTIER_VERSION,
        global_ctx::GlobalCtx, resolve_machine_id,
    },
    instance::{
        composition::runtime_one_shot_manual_connector,
        factory::{NativeInstanceFactory, NativeInstanceManager},
        host::NativeInstanceHost,
    },
    tunnel::TunnelScheme,
};

pub use easytier_core::management::InstanceMutationHooks as WebClientHooks;
pub use easytier_core::management::WebClientConnectionState;

pub struct WebClient {
    inner: easytier_core::management::WebClient<NativeInstanceFactory>,
}

impl WebClient {
    pub fn new<T, S, H>(
        connector: T,
        token: S,
        machine_id: uuid::Uuid,
        hostname: H,
        secure_mode: bool,
        manager: Arc<NativeInstanceManager>,
        hooks: Option<Arc<dyn WebClientHooks>>,
    ) -> Self
    where
        T: TunnelDialer + 'static,
        S: ToString,
        H: ToString,
    {
        Self::new_multi(
            vec![Arc::new(connector)],
            token,
            machine_id,
            hostname,
            secure_mode,
            manager,
            hooks,
        )
    }

    pub fn new_multi<S, H>(
        connectors: Vec<Arc<dyn TunnelDialer>>,
        token: S,
        machine_id: uuid::Uuid,
        hostname: H,
        secure_mode: bool,
        manager: Arc<NativeInstanceManager>,
        hooks: Option<Arc<dyn WebClientHooks>>,
    ) -> Self
    where
        S: ToString,
        H: ToString,
    {
        Self::new_multi_with_security(
            connectors,
            token,
            machine_id,
            hostname,
            secure_mode,
            None,
            true,
            manager,
            hooks,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_multi_with_security<S, H>(
        connectors: Vec<Arc<dyn TunnelDialer>>,
        token: S,
        machine_id: uuid::Uuid,
        hostname: H,
        secure_mode: bool,
        server_public_key: Option<[u8; 32]>,
        direct_secure_handshake: bool,
        manager: Arc<NativeInstanceManager>,
        hooks: Option<Arc<dyn WebClientHooks>>,
    ) -> Self
    where
        S: ToString,
        H: ToString,
    {
        let config = WebClientConfig {
            token: token.to_string(),
            machine_id,
            hostname: hostname.to_string(),
            device_os: web_client_device_os_info(),
            easytier_version: EASYTIER_VERSION.to_owned(),
            secure_mode,
            server_public_key,
            direct_secure_handshake,
        };
        #[cfg(feature = "management")]
        let inner = easytier_core::management::WebClient::new_multi(
            connectors,
            config,
            manager,
            hooks.unwrap_or_else(|| Arc::new(DefaultHooks)),
            Arc::new(NativeConfigFileStorage),
            Arc::new(NativeLoggerControl),
        );
        #[cfg(not(feature = "management"))]
        let inner = easytier_core::management::WebClient::new_multi(
            connectors,
            config,
            manager,
            hooks.unwrap_or_else(|| Arc::new(DefaultHooks)),
            Arc::new(easytier_core::management::UnsupportedConfigFileStorage),
        );
        Self { inner }
    }

    pub fn is_connected(&self) -> bool {
        self.inner.is_connected()
    }

    pub fn connection_state(&self) -> WebClientConnectionState {
        self.inner.connection_state()
    }
}

#[cfg(feature = "management")]
fn web_client_device_os_info() -> easytier_proto::web::DeviceOsInfo {
    collect_device_os_info()
}

#[cfg(not(feature = "management"))]
fn web_client_device_os_info() -> easytier_proto::web::DeviceOsInfo {
    easytier_proto::web::DeviceOsInfo {
        os_type: std::env::consts::OS.to_owned(),
        version: String::new(),
        distribution: String::new(),
    }
}

pub struct DefaultHooks;

#[async_trait]
impl WebClientHooks for DefaultHooks {}

struct ConfigServerConnector {
    url: Url,
    connector: Arc<ManualTunnelConnector<NativeInstanceHost>>,
}

#[async_trait]
impl TunnelDialer for ConfigServerConnector {
    async fn connect(&self) -> anyhow::Result<Box<dyn Tunnel>> {
        self.connector
            .connect(self.url.clone(), IpVersion::Both)
            .await
    }

    fn remote_url(&self) -> Url {
        self.url.clone()
    }
}

pub fn parse_config_server_endpoint(input: &str) -> anyhow::Result<ConfigServerEndpoint> {
    ConfigServerEndpoint::parse(input, |url| TunnelScheme::try_from(url).is_ok())
}

pub fn parse_config_server_endpoints<S: AsRef<str>>(
    inputs: &[S],
    explicit_token: Option<&str>,
) -> anyhow::Result<ConfigServerEndpoints> {
    ConfigServerEndpoints::parse_many(inputs, explicit_token, |url| {
        TunnelScheme::try_from(url).is_ok()
    })
}

pub async fn run_web_client(
    config_server_url: &str,
    machine_id_options: MachineIdOptions,
    hostname: Option<String>,
    secure_mode: bool,
    manager: Arc<NativeInstanceManager>,
    hooks: Option<Arc<dyn WebClientHooks>>,
) -> Result<WebClient> {
    run_web_client_with_endpoints(
        &[config_server_url],
        None,
        machine_id_options,
        hostname,
        secure_mode,
        manager,
        hooks,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn run_web_client_with_endpoints<S: AsRef<str>>(
    config_server_urls: &[S],
    explicit_token: Option<&str>,
    machine_id_options: MachineIdOptions,
    hostname: Option<String>,
    secure_mode: bool,
    manager: Arc<NativeInstanceManager>,
    hooks: Option<Arc<dyn WebClientHooks>>,
) -> Result<WebClient> {
    run_web_client_with_options(
        config_server_urls,
        explicit_token,
        None,
        machine_id_options,
        hostname,
        secure_mode,
        manager,
        hooks,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn run_web_client_with_options<S: AsRef<str>>(
    config_server_urls: &[S],
    explicit_token: Option<&str>,
    server_public_key: Option<&str>,
    machine_id_options: MachineIdOptions,
    hostname: Option<String>,
    secure_mode: bool,
    manager: Arc<NativeInstanceManager>,
    hooks: Option<Arc<dyn WebClientHooks>>,
) -> Result<WebClient> {
    let machine_id = resolve_machine_id(&machine_id_options)
        .with_context(|| "failed to resolve machine id for web client")?;
    let endpoints = parse_config_server_endpoints(config_server_urls, explicit_token)?;
    let pinned_pubkey = server_public_key
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(easytier_core::tunnel::web_security::parse_key_32)
        .transpose()
        .with_context(|| "invalid --config-server-pubkey")?;

    let config = TomlConfigLoader::default();
    let global_ctx = Arc::new(GlobalCtx::new(config.clone()));
    let mut flags = global_ctx.get_flags();
    flags.bind_device = false;
    config.set_flags(flags.clone());
    global_ctx.set_flags(flags);
    let hostname =
        hostname.unwrap_or_else(|| gethostname::gethostname().to_string_lossy().to_string());
    let connector = Arc::new(runtime_one_shot_manual_connector(
        global_ctx,
        &config,
        manager.process_runtime(),
    )?);
    let connectors: Vec<Arc<dyn TunnelDialer>> = endpoints
        .connect_urls()
        .iter()
        .cloned()
        .map(|url| {
            Arc::new(ConfigServerConnector {
                url,
                connector: connector.clone(),
            }) as Arc<dyn TunnelDialer>
        })
        .collect();

    Ok(WebClient::new_multi_with_security(
        connectors,
        endpoints.token(),
        machine_id,
        hostname,
        secure_mode,
        pinned_pubkey,
        true,
        manager,
        hooks,
    ))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, atomic::AtomicBool};

    use crate::{common::MachineIdOptions, instance::factory::native_instance_manager};

    #[tokio::test]
    async fn test_manager_wait() {
        let manager = Arc::new(native_instance_manager());
        let temp_dir = tempfile::tempdir().unwrap();
        let client = super::run_web_client(
            format!("ring://{}/test", uuid::Uuid::new_v4()).as_str(),
            MachineIdOptions {
                explicit_machine_id: None,
                state_dir: Some(temp_dir.path().to_path_buf()),
            },
            None,
            false,
            manager.clone(),
            None,
        )
        .await
        .unwrap();
        let sleep_finish = Arc::new(AtomicBool::new(false));
        let sleep_finish_clone = sleep_finish.clone();

        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            sleep_finish_clone.store(true, std::sync::atomic::Ordering::Relaxed);
            drop(client);
        });

        manager.wait().await;
        assert!(sleep_finish.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[tokio::test]
    async fn test_run_web_client_with_unreachable_config_server() {
        let manager = Arc::new(native_instance_manager());
        let temp_dir = tempfile::tempdir().unwrap();
        let client = super::run_web_client(
            "udp://config-server.invalid:22020/test",
            MachineIdOptions {
                explicit_machine_id: None,
                state_dir: Some(temp_dir.path().to_path_buf()),
            },
            None,
            false,
            manager,
            None,
        )
        .await
        .unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!client.is_connected());
    }
}
