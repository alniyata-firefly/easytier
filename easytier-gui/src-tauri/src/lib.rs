// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(target_os = "android")]
mod android_management;
#[cfg(target_os = "android")]
mod android_tun_lease;
mod elevate;
#[cfg(target_os = "android")]
mod local_client_lifecycle;

#[cfg(target_os = "linux")]
mod linux_tray;

use anyhow::Context;
use easytier::common::config::ConfigSource;
#[cfg(target_os = "android")]
use easytier::instance::factory::{NativeCoreInstance, subscribe_native_instance_event};
use easytier::proto::api::config::{
    ConfigPatchAction, ConfigRpc, ConfigRpcClientFactory, VpnPortalClientPatch,
};
use easytier::proto::api::instance::{
    GetVpnPortalInfoRequest, InstanceIdentifier, VpnPortalInfo, VpnPortalRpc,
    VpnPortalRpcClientFactory, instance_identifier,
};
use easytier::proto::api::manage::{
    CollectNetworkInfoResponse, GetNetworkInterfacesResponse, ValidateConfigResponse,
    VpnPortalClientConfig, WebClientService, WebClientServiceClientFactory,
};
use easytier::proto::rpc_types::controller::BaseController;
use easytier::web_client::{self, WebClient};
use easytier::{
    common::config::{NetworkConfig, NetworkConfigExt},
    common::{
        config::{ConfigLoader, FileLoggerConfig, LoggingConfig, TomlConfigLoader},
        log,
    },
    instance::factory::{MobileTunConfig, NativeInstanceManager, native_instance_manager},
    proto::rpc::standalone::{runtime_rpc_dialer, runtime_rpc_listener},
    rpc_service::ApiRpcServer,
    utils::panic::setup_panic_handler,
};
use easytier_core::management::application_client::{ManagementStatus, OperationOutcome};
use easytier_core::management::remote_client::{
    GetNetworkMetasResponse, ListNetworkInstanceIdsJsonResp, ListNetworkProps, RemoteClientError,
    RemoteClientManager, Storage,
};
use easytier_core::process_runtime::CoreProcessRuntime;
use easytier_core::{
    connectivity::protocol::raw::TunnelDialer as _, socket::SocketListener, tunnel::Tunnel,
};
use std::ops::Deref;
use std::sync::Arc;
use tokio::sync::{Mutex, RwLock, RwLockReadGuard};
use uuid::Uuid;

use tauri::{AppHandle, Emitter, Manager as _};

#[cfg(not(target_os = "android"))]
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

static INSTANCE_MANAGER: once_cell::sync::Lazy<RwLock<Option<Arc<NativeInstanceManager>>>> =
    once_cell::sync::Lazy::new(|| RwLock::new(None));

static RPC_RING_UUID: once_cell::sync::Lazy<uuid::Uuid> =
    once_cell::sync::Lazy::new(uuid::Uuid::new_v4);

static CLIENT_MANAGER: once_cell::sync::Lazy<RwLock<Option<manager::GUIClientManager>>> =
    once_cell::sync::Lazy::new(|| RwLock::new(None));

type BoxedTunnelListener = Box<dyn SocketListener<Accepted = Box<dyn Tunnel>>>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum RpcServerKind {
    Ring,
    Tcp,
}

struct RpcServer {
    kind: RpcServerKind,
    _server: ApiRpcServer<BoxedTunnelListener>,
    bind_url: Option<url::Url>,
}
static RPC_SERVER: once_cell::sync::Lazy<Mutex<Option<RpcServer>>> =
    once_cell::sync::Lazy::new(|| Mutex::new(None));

static WEB_CLIENT: once_cell::sync::Lazy<RwLock<Option<WebClient>>> =
    once_cell::sync::Lazy::new(|| RwLock::new(None));

#[cfg(target_os = "android")]
static LOCAL_CLIENT_LIFECYCLE: local_client_lifecycle::LocalClientLifecycle =
    local_client_lifecycle::LocalClientLifecycle::new();

#[cfg(target_os = "android")]
async fn stop_current_android_networks() -> Result<(), String> {
    if let Some(lease) = ANDROID_TUN_LEASES.current() {
        ANDROID_TUN_LEASES.cancel_matching(lease.instance_id, &lease.request_id);
    }
    let manager = INSTANCE_MANAGER.read().await.clone();
    if let Some(manager) = manager {
        let _mutation = manager.mutation_lock().lock_owned().await;
        if let Some(lease) = ANDROID_TUN_LEASES.current() {
            ANDROID_TUN_LEASES.cancel_matching(lease.instance_id, &lease.request_id);
            detach_android_tun_locked(&lease).await?;
        }
        // Closing the OS interface alone leaves peer sessions and forwarding
        // alive. Stop every local data-plane instance, retaining GUI configs
        // and the independent management connection.
        manager
            .retain_network_instances(&[])
            .await
            .map_err(|error| error.to_string())?;
        if !manager.instance_ids().is_empty() {
            return Err("local VPN instances are still stopping".to_owned());
        }
    } else if let Some(lease) = ANDROID_TUN_LEASES.current() {
        ANDROID_TUN_LEASES.cancel_matching(lease.instance_id, &lease.request_id);
        detach_android_tun_locked(&lease).await?;
    }
    if ANDROID_TUN_LEASES.current().is_some() {
        return Err("Android VPN TUN cleanup is incomplete".to_owned());
    }
    Ok(())
}

#[tauri::command]
async fn stop_local_client() -> Result<(), String> {
    #[cfg(target_os = "android")]
    {
        LOCAL_CLIENT_LIFECYCLE
            .stop(
                std::time::Duration::from_secs(15),
                stop_current_android_networks(),
            )
            .await
    }
    #[cfg(not(target_os = "android"))]
    Err("local client suspension is only supported on Android".to_owned())
}

#[tauri::command]
async fn resume_local_client() -> Result<(), String> {
    #[cfg(target_os = "android")]
    {
        LOCAL_CLIENT_LIFECYCLE.resume().await
    }
    #[cfg(not(target_os = "android"))]
    Err("local client suspension is only supported on Android".to_owned())
}

#[tauri::command]
fn is_local_client_enabled() -> bool {
    #[cfg(target_os = "android")]
    {
        LOCAL_CLIENT_LIFECYCLE.is_enabled()
    }
    #[cfg(not(target_os = "android"))]
    {
        false
    }
}

async fn validated_local_vpn_status(
    app: AppHandle,
) -> Result<Option<tauri_plugin_vpnservice::VpnStatus>, String> {
    #[cfg(target_os = "android")]
    {
        use tauri_plugin_vpnservice::VpnserviceExt;

        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            if LOCAL_CLIENT_LIFECYCLE.is_paused() {
                return Ok(None);
            }
            let Some(manager) = INSTANCE_MANAGER.read().await.clone() else {
                return Ok(None);
            };
            let _mutation = manager.mutation_lock().lock_owned().await;
            let Some(lease) = ANDROID_TUN_LEASES.current() else {
                return Ok(None);
            };
            let has_running_member = || {
                let mut members = lease.bound_members::<NativeCoreInstance>();
                if members.is_empty() {
                    members.extend(lease.bound_instance::<NativeCoreInstance>());
                }
                members.into_iter().any(|bound| {
                    bound.state() == easytier_core::instance::CoreInstanceState::Running
                        && manager
                            .instance(bound.instance_id())
                            .is_some_and(|current| Arc::ptr_eq(&current, &bound))
                })
            };
            if LOCAL_CLIENT_LIFECYCLE.is_paused() || lease.is_cancelled() || !has_running_member() {
                return Ok(None);
            }
            let snapshot = tokio::task::spawn_blocking(move || {
                app.vpnservice()
                    .get_vpn_status(tauri_plugin_vpnservice::VoidRequest {})
            })
            .await
            .map_err(|_| "local VPN status query task failed".to_owned())?
            .map_err(|_| "local VPN status is unavailable".to_owned())?;
            let valid = snapshot.running
                && snapshot.established == Some(true)
                && snapshot.state.as_deref() == Some("established")
                && snapshot.request_id.as_deref() == Some(lease.request_id.as_str())
                && snapshot
                    .instance_id
                    .as_deref()
                    .and_then(|id| id.parse::<Uuid>().ok())
                    == Some(lease.instance_id)
                && ANDROID_TUN_LEASES.is_current(&lease)
                && !lease.is_cancelled()
                && !LOCAL_CLIENT_LIFECYCLE.is_paused()
                && has_running_member();
            Ok(valid.then_some(snapshot))
        })
        .await
        .map_err(|_| "local VPN status query timed out".to_owned())?
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        Ok(None)
    }
}

#[tauri::command]
async fn is_local_vpn_connected(app: AppHandle) -> Result<bool, String> {
    Ok(validated_local_vpn_status(app).await?.is_some())
}

#[tauri::command]
async fn get_local_vpn_status(
    app: AppHandle,
) -> Result<Option<tauri_plugin_vpnservice::VpnStatus>, String> {
    validated_local_vpn_status(app).await
}

#[cfg(not(target_os = "android"))]
static GUI_EXITING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(not(target_os = "android"))]
static GUI_EXIT_READY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(not(target_os = "android"))]
async fn stop_local_instances() -> anyhow::Result<()> {
    let manager = INSTANCE_MANAGER.write().await.take();
    drop(RPC_SERVER.lock().await.take());
    drop(WEB_CLIENT.write().await.take());
    if let Some(manager) = manager {
        let _mutation = manager.mutation_lock().lock_owned().await;
        let stopped = manager.retain_network_instances(&[]).await;
        manager.wait().await;
        stopped?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn listen_for_exit_signals(app: AppHandle) -> std::io::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};

    let (mut terminate, mut interrupt) = tauri::async_runtime::block_on(async {
        Ok::<_, std::io::Error>((
            signal(SignalKind::terminate())?,
            signal(SignalKind::interrupt())?,
        ))
    })?;
    tauri::async_runtime::spawn(async move {
        tokio::select! {
            _ = terminate.recv() => {},
            _ = interrupt.recv() => {},
        }
        app.exit(0);
    });
    Ok(())
}

static GUI_CONFIG_MUTATION: once_cell::sync::Lazy<Mutex<()>> =
    once_cell::sync::Lazy::new(|| Mutex::new(()));

macro_rules! get_client_manager {
    () => {{
        let guard = CLIENT_MANAGER
            .try_read()
            .map_err(|_| "Failed to acquire read lock for client manager")?;
        RwLockReadGuard::try_map(guard, |cm| cm.as_ref())
            .map_err(|_| "RPC connection not initialized".to_string())
    }};
}

#[tauri::command]
fn easytier_version() -> Result<String, String> {
    Ok(easytier::VERSION.to_string())
}

#[tauri::command]
fn set_dock_visibility(app: tauri::AppHandle, visible: bool) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        use tauri::ActivationPolicy;
        app.set_activation_policy(if visible {
            ActivationPolicy::Regular
        } else {
            ActivationPolicy::Accessory
        })
        .map_err(|e| e.to_string())?;
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (app, visible);
    Ok(())
}

#[tauri::command]
fn parse_network_config(cfg: NetworkConfig) -> Result<String, String> {
    let toml = cfg.gen_config().map_err(|e| e.to_string())?;
    Ok(toml.dump())
}

#[tauri::command]
fn generate_network_config(toml_config: String) -> Result<NetworkConfig, String> {
    let config = TomlConfigLoader::new_from_str(&toml_config).map_err(|e| e.to_string())?;
    let cfg = NetworkConfig::new_from_config(&config).map_err(|e| e.to_string())?;
    Ok(cfg)
}

#[tauri::command]
async fn run_network_instance(
    app: AppHandle,
    cfg: NetworkConfig,
    save: bool,
) -> Result<OperationOutcome, String> {
    let client_manager = get_client_manager!()?;
    let toml_config = cfg.gen_config().map_err(|e| e.to_string())?;
    let _mutation = GUI_CONFIG_MUTATION.lock().await;
    let source = match client_manager
        .handle_get_network_config_with_source(manager::GuiHost(app.clone()), toml_config.get_id())
        .await
    {
        Ok((_, source)) => source,
        Err(RemoteClientError::NotFound(_)) => ConfigSource::User,
        Err(error) => return Err(error.to_string()),
    };
    if source == ConfigSource::Web {
        return Err("managed network lifecycle is controlled by its controller".to_owned());
    }
    let _ = save;
    client_manager
        .run_network(
            &manager::GuiHost(app),
            cfg,
            manager::PersistedConfigSource::from_runtime_source(source),
        )
        .await
}

#[tauri::command]
fn get_management_status() -> Result<ManagementStatus, String> {
    Ok(get_client_manager!()?.management_status())
}

#[tauri::command]
async fn collect_network_info(
    app: AppHandle,
    instance_id: Option<String>,
) -> Result<CollectNetworkInfoResponse, String> {
    let instance_id = instance_id
        .map(|id| id.parse::<Uuid>())
        .transpose()
        .map_err(|e: uuid::Error| e.to_string())?;
    get_client_manager!()?
        .handle_collect_network_info(manager::GuiHost(app), instance_id.map(|id| vec![id]))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn get_network_interfaces(
    app: AppHandle,
    instance_id: Option<String>,
) -> Result<GetNetworkInterfacesResponse, String> {
    let instance_id = instance_id
        .map(|id| id.parse::<uuid::Uuid>())
        .transpose()
        .map_err(|error| error.to_string())?;
    get_client_manager!()?
        .handle_get_network_interfaces(manager::GuiHost(app), instance_id)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn get_vpn_portal_info(instance_id: String) -> Result<Option<VpnPortalInfo>, String> {
    let instance_id = instance_id
        .parse::<uuid::Uuid>()
        .map_err(|e| e.to_string())?;
    let client_manager = get_client_manager!()?;
    let client = client_manager
        .rpc_manager
        .rpc_client()
        .scoped_client::<VpnPortalRpcClientFactory<BaseController>>(1, 1, "".to_string());
    let response = client
        .get_vpn_portal_info(
            BaseController::default(),
            GetVpnPortalInfoRequest {
                instance: Some(InstanceIdentifier {
                    selector: Some(instance_identifier::Selector::Id(instance_id.into())),
                }),
            },
        )
        .await
        .map_err(|e| e.to_string())?;
    Ok(response.vpn_portal_info)
}

#[tauri::command]
async fn patch_vpn_portal_clients(
    app: AppHandle,
    instance_id: String,
    action: String,
    name: Option<String>,
    virtual_ip: Option<String>,
    groups: Option<Vec<String>>,
) -> Result<(), String> {
    let instance_id = instance_id
        .parse::<uuid::Uuid>()
        .map_err(|e| e.to_string())?;
    let action = match action.as_str() {
        "add" => ConfigPatchAction::Add,
        "remove" => ConfigPatchAction::Remove,
        "clear" => ConfigPatchAction::Clear,
        other => return Err(format!("invalid vpn portal client patch action: {other}")),
    };
    let client = if action == ConfigPatchAction::Clear {
        None
    } else {
        Some(VpnPortalClientConfig {
            name: name.unwrap_or_default(),
            virtual_ip: virtual_ip.unwrap_or_default(),
            groups: groups.unwrap_or_default(),
        })
    };

    let client_manager = get_client_manager!()?;
    client_manager
        .patch_vpn_portal_clients(
            manager::GuiHost(app),
            instance_id,
            vec![VpnPortalClientPatch {
                action: action as i32,
                client,
            }],
        )
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn set_logging_level(level: String) -> Result<(), String> {
    get_client_manager!()?
        .set_logging_level(level.clone())
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(target_os = "android")]
static ANDROID_TUN_LEASES: android_tun_lease::AndroidTunLeases =
    android_tun_lease::AndroidTunLeases::new();

#[cfg(target_os = "android")]
struct NativeTunStopListener {
    ready: bool,
    registering: Option<tokio::task::JoinHandle<Result<(), String>>>,
}

#[cfg(target_os = "android")]
static NATIVE_TUN_STOP_LISTENER: Mutex<NativeTunStopListener> =
    Mutex::const_new(NativeTunStopListener {
        ready: false,
        registering: None,
    });

#[cfg(target_os = "android")]
async fn ensure_native_tun_stop_listener(app: &AppHandle) -> Result<(), String> {
    use tauri_plugin_vpnservice::VpnserviceExt;

    let mut listener = NATIVE_TUN_STOP_LISTENER.lock().await;
    if listener.ready {
        return Ok(());
    }
    if listener.registering.is_none() {
        let app = app.clone();
        listener.registering = Some(tokio::task::spawn_blocking(move || {
            app.vpnservice()
                .register_native_stop_listener(|status| {
                    let system_revoked = status.stop_reason.as_deref() == Some("system_revoked");
                    let Some(instance_id) =
                        status.instance_id.and_then(|id| id.parse::<Uuid>().ok())
                    else {
                        return;
                    };
                    let Some(request_id) = status.request_id else {
                        return;
                    };
                    let Some(lease) = ANDROID_TUN_LEASES.cancel_matching(instance_id, &request_id)
                    else {
                        return;
                    };
                    let pause_for_revocation =
                        system_revoked && LOCAL_CLIENT_LIFECYCLE.pause_for_native_stop();
                    // Cancel synchronously, then leave Android's main thread free.
                    // Cleanup works even when the WebView receives no JS events.
                    tauri::async_runtime::spawn(async move {
                        let result = if pause_for_revocation {
                            LOCAL_CLIENT_LIFECYCLE
                                .stop(
                                    std::time::Duration::from_secs(15),
                                    stop_current_android_networks(),
                                )
                                .await
                        } else {
                            cleanup_android_tun(lease).await
                        };
                        if let Err(error) = result {
                            eprintln!("Native VPN TUN cleanup failed: {error}");
                        }
                    });
                })
                .map_err(|_| "native VPN stop listener registration failed".to_owned())
        }));
    }
    let registration = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        listener
            .registering
            .as_mut()
            .expect("registration is initialized"),
    )
    .await;
    match registration {
        Ok(result) => {
            listener.registering.take();
            result.map_err(|_| "native VPN stop listener task failed")??;
            listener.ready = true;
            Ok(())
        }
        Err(_) => Err("native VPN stop listener is still registering".to_owned()),
    }
}

#[cfg(target_os = "android")]
async fn detach_android_tun_locked(
    lease: &Arc<android_tun_lease::AndroidTunLease>,
) -> Result<(), String> {
    if !ANDROID_TUN_LEASES.is_current(lease) {
        return Ok(());
    }
    // UUID reuse does not grant ownership of a replacement Core's NIC. Keep a
    // weak identity for exactly the instance which received this attachment.
    let mut members = lease.bound_members::<NativeCoreInstance>();
    if members.is_empty() {
        members.extend(lease.bound_instance::<NativeCoreInstance>());
    }
    for instance in members {
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            easytier::instance::factory::detach_native_tun_fd_confirmed(&instance),
        )
        .await
        .map_err(|_| "Core TUN cleanup timed out")?
        .map_err(|_| "Core TUN cleanup failed")?;
    }
    ANDROID_TUN_LEASES.finish_if_current(lease);
    Ok(())
}

#[cfg(target_os = "android")]
async fn cleanup_android_tun(lease: Arc<android_tun_lease::AndroidTunLease>) -> Result<(), String> {
    // A caller can stop waiting while a different mutation is still finishing.
    // Keep cleanup alive: dropping a JoinHandle does not cancel its task.
    let cleanup = tauri::async_runtime::spawn(async move {
        let manager = INSTANCE_MANAGER.read().await.clone();
        if let Some(manager) = manager {
            let _mutation = manager.mutation_lock().lock_owned().await;
            detach_android_tun_locked(&lease).await
        } else {
            detach_android_tun_locked(&lease).await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(10), cleanup)
        .await
        .map_err(|_| "Core TUN cleanup is still pending")?
        .map_err(|_| "Core TUN cleanup task failed")?
}

#[tauri::command]
async fn clear_tun_fd(instance_id: String, request_id: String) -> Result<(), String> {
    #[cfg(target_os = "android")]
    {
        let instance_id = instance_id
            .parse::<Uuid>()
            .map_err(|_| "invalid TUN instance id")?;
        if let Some(lease) = ANDROID_TUN_LEASES.cancel_matching(instance_id, &request_id) {
            cleanup_android_tun(lease).await?;
        }
        Ok(())
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = (instance_id, request_id);
        Err("mobile TUN cleanup is only supported on Android".to_owned())
    }
}

#[tauri::command]
async fn set_tun_fd(
    app: AppHandle,
    fd: i32,
    instance_id: Option<String>,
    request_id: Option<String>,
) -> Result<(), String> {
    if fd <= 0 {
        return Err("invalid TUN file descriptor".to_owned());
    }
    #[cfg(target_os = "android")]
    {
        if instance_id.is_none() || request_id.as_deref().is_none_or(str::is_empty) {
            return Err("Android TUN attachment requires instance and request ids".to_owned());
        }
        ensure_native_tun_stop_listener(&app).await?;
    }
    let Some(instance_manager) = INSTANCE_MANAGER.read().await.clone() else {
        return Err("set_tun_fd is not supported in remote mode".to_string());
    };
    let _mutation = instance_manager.mutation_lock().lock_owned().await;
    #[cfg(target_os = "android")]
    if LOCAL_CLIENT_LIFECYCLE.is_paused() {
        return Err("local client is paused".to_owned());
    }
    let target = {
        let client_manager = get_client_manager!()?;
        let mut enabled = client_manager.get_enabled_instances_with_tun_ids();
        match instance_id {
            Some(value) => {
                let requested = value
                    .parse::<Uuid>()
                    .map_err(|_| "invalid TUN instance id")?;
                enabled
                    .find(|id| *id == requested)
                    .ok_or("requested TUN instance is not enabled")?
            }
            None => enabled.next().ok_or("no enabled TUN instance")?,
        }
    };
    #[cfg(target_os = "android")]
    {
        use std::os::fd::FromRawFd;
        use tauri_plugin_vpnservice::VpnserviceExt;

        // A replacement must release its predecessor before changing identity.
        if let Some(previous) = ANDROID_TUN_LEASES.current() {
            ANDROID_TUN_LEASES.cancel_matching(previous.instance_id, &previous.request_id);
            detach_android_tun_locked(&previous).await?;
        }
        let instance = instance_manager
            .instance(target)
            .ok_or("requested TUN instance is no longer available")?;
        let lease = ANDROID_TUN_LEASES.begin(target, request_id.expect("request id validated"));
        if !lease.bind_instance(&instance) {
            ANDROID_TUN_LEASES.cancel_matching(lease.instance_id, &lease.request_id);
            ANDROID_TUN_LEASES.finish_if_current(&lease);
            return Err("TUN instance identity is already bound".to_owned());
        }
        let result: Result<(), String> = async {
            // fcntl safely handles a descriptor closed concurrently by Android.
            let duplicate = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 1) };
            if duplicate < 0 {
                return Err("TUN descriptor is no longer available".to_owned());
            }
            // The successful duplication creates an exclusively owned fd.
            let owned_fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(duplicate) };
            let handle = app.clone();
            let snapshot = tokio::time::timeout(
                std::time::Duration::from_secs(3),
                tokio::task::spawn_blocking(move || {
                    handle.vpnservice().get_vpn_status(tauri_plugin_vpnservice::VoidRequest {})
                }),
            )
            .await
            .map_err(|_| "VPN status query timed out")?
            .map_err(|_| "VPN status query task failed")?
            .map_err(|_| "VPN status is unavailable")?;
            if !snapshot.running
                || snapshot.established != Some(true)
                || snapshot.state.as_deref() != Some("established")
                || snapshot.request_id.as_deref() != Some(lease.request_id.as_str())
                || snapshot.instance_id.as_deref().and_then(|id| id.parse::<Uuid>().ok()) != Some(target)
                || snapshot.fd != Some(fd)
                || lease.is_cancelled()
                || LOCAL_CLIENT_LIFECYCLE.is_paused()
            {
                return Err("TUN request is no longer current".to_owned());
            }
            if !instance_manager.instance(target)
                .is_some_and(|current| Arc::ptr_eq(&instance, &current) && lease.matches_instance(&current)) {
                return Err("TUN Core instance was replaced".to_owned());
            }
            tokio::select! {
                biased;
                _ = lease.cancelled() => Err("TUN request was canceled".to_owned()),
                result = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    async {
                        use std::os::fd::AsRawFd;
                        let ids = { get_client_manager!()?.get_enabled_instances_with_tun_ids().collect::<Vec<_>>() };
                        // Bind exact instances before sending any member operation,
                        // so cancellation cleans all completed and pending members.
                        for id in &ids { if let Some(member) = instance_manager.instance(*id) { lease.bind_member(&member); } }
                        let attached = easytier::instance::factory::attach_mobile_tun_fd(instance_manager.as_ref(), owned_fd.as_raw_fd(), Some(&ids)).await.map_err(|error| error.to_string())?;
                        if !attached.instance_ids.contains(&target) { return Err("requested network conflicts with the shared TUN configuration".to_owned()); }
                        Ok::<(), String>(())
                    },
                ) => result
                    .map_err(|_| "Core TUN installation timed out")?
                    .map_err(|_| "Core TUN installation failed".to_owned()),
            }
        }.await;
        if result.is_err()
            || lease.is_cancelled()
            || LOCAL_CLIENT_LIFECYCLE.is_paused()
            || !instance_manager
                .instance(target)
                .is_some_and(|current| lease.matches_instance(&current))
        {
            ANDROID_TUN_LEASES.cancel_matching(lease.instance_id, &lease.request_id);
            detach_android_tun_locked(&lease).await?;
            return Err(result
                .err()
                .unwrap_or_else(|| "TUN request was canceled".to_owned()));
        }
        Ok(())
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = (&app, &request_id);
        instance_manager
            .attach_tun_fd(target, fd)
            .map_err(|error| error.to_string())
    }
}

#[tauri::command]
async fn get_mobile_tun_config(instance_ids: Vec<Uuid>) -> Result<MobileTunConfig, String> {
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        let manager = INSTANCE_MANAGER
            .read()
            .await
            .clone()
            .ok_or("mobile TUN requires local mode")?;
        Ok(
            easytier::instance::factory::get_mobile_tun_config(manager.as_ref(), &instance_ids)
                .await,
        )
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let _ = instance_ids;
        Err("mobile TUN configuration is unavailable".to_owned())
    }
}

#[tauri::command]
async fn list_network_instance_ids(
    app: AppHandle,
) -> Result<ListNetworkInstanceIdsJsonResp, String> {
    get_client_manager!()?
        .handle_list_network_instance_ids(manager::GuiHost(app))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn remove_network_instance(
    app: AppHandle,
    instance_id: String,
) -> Result<OperationOutcome, String> {
    let instance_id = instance_id
        .parse()
        .map_err(|e: uuid::Error| e.to_string())?;
    let client_manager = get_client_manager!()?;
    let _mutation = GUI_CONFIG_MUTATION.lock().await;
    ensure_user_owned_config(&client_manager, &app, instance_id).await?;
    client_manager
        .stop_network(&manager::GuiHost(app), instance_id, true)
        .await
}

async fn ensure_user_owned_config(
    client_manager: &manager::GUIClientManager,
    app: &AppHandle,
    instance_id: Uuid,
) -> Result<(), String> {
    match client_manager
        .handle_get_network_config_with_source(manager::GuiHost(app.clone()), instance_id)
        .await
    {
        Ok((_, ConfigSource::Web)) => {
            Err("managed configuration is controlled by its controller".to_owned())
        }
        Ok(_) | Err(RemoteClientError::NotFound(_)) => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

#[tauri::command]
async fn update_network_config_state(
    app: AppHandle,
    instance_id: String,
    disabled: bool,
) -> Result<OperationOutcome, String> {
    let instance_id = instance_id
        .parse()
        .map_err(|e: uuid::Error| e.to_string())?;
    let client_manager = get_client_manager!()?;
    let _mutation = GUI_CONFIG_MUTATION.lock().await;
    let (cfg, source) = client_manager
        .handle_get_network_config_with_source(manager::GuiHost(app.clone()), instance_id)
        .await
        .map_err(|e| e.to_string())?;
    if source == ConfigSource::Web {
        return Err("managed network lifecycle is controlled by its controller".to_owned());
    }
    if disabled {
        client_manager
            .stop_network(&manager::GuiHost(app), instance_id, false)
            .await
    } else {
        client_manager
            .enable_network(&manager::GuiHost(app), instance_id)
            .await
    }
}

#[tauri::command]
async fn save_network_config(app: AppHandle, cfg: NetworkConfig) -> Result<(), String> {
    let instance_id = cfg
        .instance_id()
        .parse()
        .map_err(|e: uuid::Error| e.to_string())?;
    let client_manager = get_client_manager!()?;
    let _mutation = GUI_CONFIG_MUTATION.lock().await;
    ensure_user_owned_config(&client_manager, &app, instance_id).await?;
    client_manager
        .handle_save_network_config(manager::GuiHost(app), instance_id, cfg)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn save_remote_network_config(
    app: AppHandle,
    cfg: NetworkConfig,
) -> Result<NetworkConfig, String> {
    if INSTANCE_MANAGER.read().await.is_some() {
        return Err("remote persistence requires service or remote mode".to_owned());
    }
    let instance_id = cfg
        .instance_id()
        .parse()
        .map_err(|e: uuid::Error| e.to_string())?;
    let client_manager = get_client_manager!()?;
    let _mutation = GUI_CONFIG_MUTATION.lock().await;
    client_manager
        .handle_save_remote_network_config(manager::GuiHost(app), instance_id, cfg)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn get_saved_remote_config(
    app: AppHandle,
    instance_id: String,
) -> Result<NetworkConfig, String> {
    if INSTANCE_MANAGER.read().await.is_some() {
        return Err("remote persistence requires service or remote mode".to_owned());
    }
    let instance_id = instance_id
        .parse()
        .map_err(|e: uuid::Error| e.to_string())?;
    get_client_manager!()?
        .handle_get_saved_remote_network_config(manager::GuiHost(app), instance_id)
        .await
        .map(|(config, _)| config)
        .map_err(remote_persistence_error)
}

fn remote_persistence_error(error: RemoteClientError<anyhow::Error>) -> String {
    use easytier::proto::rpc_types::error::Error as RpcError;
    let unsupported = match &error {
        RemoteClientError::Other(message) => {
            message
                == "remote process does not support reading persisted configuration; upgrade the remote Core"
        }
        RemoteClientError::RpcError(RpcError::ExecutionError(error)) => {
            error.to_string().lines().next()
                == Some("durable configuration is unsupported for this instance")
        }
        _ => false,
    };
    if unsupported {
        "REMOTE_PERSISTENCE_UNSUPPORTED".to_owned()
    } else {
        error.to_string()
    }
}

#[cfg(test)]
mod remote_persistence_error_tests {
    use super::*;
    use easytier::proto::rpc_types::error::Error as RpcError;

    #[test]
    fn only_explicit_old_or_pathless_capabilities_allow_live_fallback() {
        let old = RemoteClientError::Other("remote process does not support reading persisted configuration; upgrade the remote Core".to_owned());
        assert_eq!(
            remote_persistence_error(old),
            "REMOTE_PERSISTENCE_UNSUPPORTED"
        );
        let pathless = RemoteClientError::RpcError(RpcError::ExecutionError(anyhow::anyhow!(
            "durable configuration is unsupported for this instance"
        )));
        assert_eq!(
            remote_persistence_error(pathless),
            "REMOTE_PERSISTENCE_UNSUPPORTED"
        );
        for message in [
            "persisted instance configuration not found",
            "persisted configuration is unavailable or read-only",
            "persisted instance configuration is invalid",
            "durable read timed out",
            "unrelated error: durable configuration is unsupported for this instance",
        ] {
            let error =
                RemoteClientError::RpcError(RpcError::ExecutionError(anyhow::anyhow!(message)));
            assert_ne!(
                remote_persistence_error(error),
                "REMOTE_PERSISTENCE_UNSUPPORTED"
            );
        }
    }
}

#[tauri::command]
async fn validate_config(
    app: AppHandle,
    config: NetworkConfig,
) -> Result<ValidateConfigResponse, String> {
    get_client_manager!()?
        .handle_validate_config(manager::GuiHost(app), config)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn get_config(app: AppHandle, instance_id: String) -> Result<NetworkConfig, String> {
    let instance_id = instance_id
        .parse()
        .map_err(|e: uuid::Error| e.to_string())?;
    let cfg = get_client_manager!()?
        .handle_get_network_config(manager::GuiHost(app), instance_id)
        .await
        .map_err(|e| e.to_string())?;
    Ok(cfg)
}

#[tauri::command]
async fn load_configs(
    app: AppHandle,
    configs: Vec<manager::StoredGuiConfig>,
    enabled_networks: Vec<String>,
) -> Result<(), String> {
    get_client_manager!()?
        .load_configs(manager::GuiHost(app), configs, enabled_networks)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
async fn get_network_metas(
    app: AppHandle,
    instance_ids: Vec<uuid::Uuid>,
) -> Result<GetNetworkMetasResponse, String> {
    get_client_manager!()?
        .handle_get_network_metas(manager::GuiHost(app), instance_ids)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(target_os = "android")]
#[tauri::command]
fn init_service() -> Result<(), String> {
    Ok(())
}

#[cfg(not(target_os = "android"))]
#[tauri::command]
fn init_service(app: AppHandle, opts: Option<service::ServiceOptions>) -> Result<(), String> {
    match opts {
        Some(args) => {
            let path = std::path::Path::new(&args.config_dir);
            if !path.exists() {
                std::fs::create_dir_all(&args.config_dir).map_err(|e| e.to_string())?;
            } else if !path.is_dir() {
                return Err("config_dir exists but is not a directory".to_string());
            }
            let path = std::path::Path::new(&args.file_log_dir);
            if !path.exists() {
                std::fs::create_dir_all(&args.file_log_dir).map_err(|e| e.to_string())?;
            } else if !path.is_dir() {
                return Err("file_log_dir exists but is not a directory".to_string());
            }

            let machine_id = easytier::common::resolve_machine_id(
                &gui_machine_id_options(&app).map_err(|e| format!("{:#}", e))?,
            )
            .map_err(|e| format!("{:#}", e))?;
            service::install(args, machine_id).map_err(|e| format!("{:#}", e))?;
        }
        None => {
            service::uninstall().map_err(|e| format!("{:#}", e))?;
        }
    }
    Ok(())
}

#[tauri::command]
fn set_service_status(_enable: bool) -> Result<(), String> {
    #[cfg(not(target_os = "android"))]
    {
        service::set_status(_enable).map_err(|e| format!("{:#}", e))?;
    }
    Ok(())
}

#[tauri::command]
fn get_service_status() -> Result<&'static str, String> {
    #[cfg(not(target_os = "android"))]
    {
        use easytier::service_manager::ServiceStatus;
        let status = service::status().map_err(|e| format!("{:#}", e))?;
        match status {
            ServiceStatus::NotInstalled => Ok("NotInstalled"),
            ServiceStatus::Stopped(_) => Ok("Stopped"),
            ServiceStatus::Running => Ok("Running"),
        }
    }
    #[cfg(target_os = "android")]
    {
        Ok("NotInstalled")
    }
}

fn normalize_normal_mode_rpc_portal(portal: &str) -> Result<(url::Url, url::Url), String> {
    let portal_url: url::Url = portal
        .parse()
        .map_err(|e| format!("invalid rpc portal: {:#}", e))?;
    let bind_url = portal_url.clone();
    let mut connect_url = portal_url.clone();
    // if bind addr is 0.0.0.0, should convert to 127.0.0.1
    if connect_url.host_str() == Some("0.0.0.0") {
        connect_url.set_host(Some("127.0.0.1")).unwrap();
    }
    Ok((bind_url, connect_url))
}

async fn resolve_rpc_bind_url(url: &url::Url) -> Result<std::net::SocketAddr, String> {
    if url.scheme() != "tcp" {
        return Err(format!("RPC portal requires tcp URL: {url}"));
    }
    let host = url
        .host_str()
        .ok_or_else(|| format!("RPC portal has no host: {url}"))?;
    let port = url.port().unwrap_or(11010);
    tokio::net::lookup_host((host, port))
        .await
        .map_err(|error| format!("failed to resolve RPC portal {url}: {error}"))?
        .next()
        .ok_or_else(|| format!("RPC portal has no resolved address: {url}"))
}

#[tauri::command]
async fn init_rpc_connection(
    _app: AppHandle,
    is_normal_mode: bool,
    url: Option<String>,
) -> Result<(), String> {
    #[cfg(target_os = "android")]
    let repository: Option<
        Arc<dyn easytier_core::management::application_client::ConfigRepository>,
    > = {
        let repository = _app
            .try_state::<Arc<android_management::Repository>>()
            .ok_or("Android management storage is not initialized")?
            .inner()
            .clone();
        Some(repository)
    };
    #[cfg(not(target_os = "android"))]
    let repository = None;
    let mut client_manager_guard =
        tokio::time::timeout(std::time::Duration::from_secs(5), CLIENT_MANAGER.write())
            .await
            .map_err(|_| "Failed to acquire write lock for client manager")?;
    let mut instance_manager_guard = INSTANCE_MANAGER
        .try_write()
        .map_err(|_| "Failed to acquire write lock for instance manager")?;
    #[cfg(target_os = "linux")]
    if GUI_EXITING.load(std::sync::atomic::Ordering::Acquire) {
        return Err("EasyTier is shutting down".to_string());
    }
    let mut rpc_server_guard = RPC_SERVER
        .try_lock()
        .map_err(|_| "Failed to acquire lock for rpc server")?;

    let mut client_url = url.clone();
    let mut local_process_runtime = None;
    if is_normal_mode {
        let instance_manager = if let Some(im) = instance_manager_guard.as_ref().cloned() {
            im
        } else {
            Arc::new(native_instance_manager())
        };

        let portal = url.and_then(|s| {
            let trimmed = s.trim().to_string();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        });

        let (desired_kind, bind_url, connect_url) = if let Some(portal) = portal {
            let (bind_url, connect_url) = normalize_normal_mode_rpc_portal(&portal)?;
            (RpcServerKind::Tcp, Some(bind_url), Some(connect_url))
        } else {
            (RpcServerKind::Ring, None, None)
        };

        let need_restart = rpc_server_guard
            .as_ref()
            .map(|x| x.kind != desired_kind || x.bind_url != bind_url)
            .unwrap_or(true);

        if need_restart {
            *rpc_server_guard = None;

            let tunnel: BoxedTunnelListener = match desired_kind {
                RpcServerKind::Ring => instance_manager
                    .process_runtime()
                    .bind_ring_tunnel(*RPC_RING_UUID.deref())
                    .map_err(|error| error.to_string())?,
                RpcServerKind::Tcp => {
                    let bind_url = bind_url.as_ref().expect("tcp rpc must have bind url");
                    Box::new(runtime_rpc_listener(resolve_rpc_bind_url(bind_url).await?))
                }
            };

            #[cfg(target_os = "android")]
            let rpc_server = ApiRpcServer::from_tunnel_with_hooks(
                tunnel,
                instance_manager.clone(),
                Arc::new(manager::LocalRunGate),
            );
            #[cfg(not(target_os = "android"))]
            let rpc_server = ApiRpcServer::from_tunnel(tunnel, instance_manager.clone());
            let rpc_server = rpc_server
                .with_rx_timeout(None)
                .serve()
                .await
                .map_err(|e| e.to_string())?;
            *rpc_server_guard = Some(RpcServer {
                kind: desired_kind,
                _server: rpc_server,
                bind_url,
            });
        }

        local_process_runtime = Some(instance_manager.process_runtime());
        *instance_manager_guard = Some(instance_manager);
        client_url = connect_url.map(|u| u.to_string());
    }

    let tunnel = tokio::time::timeout(std::time::Duration::from_millis(1000), async {
        let tunnel = if let Some(url) = client_url {
            runtime_rpc_dialer(url.parse()?).connect().await?
        } else {
            local_process_runtime
                .context("local RPC requires a core process runtime")?
                .connect_ring_tunnel(*RPC_RING_UUID.deref())?
        };
        Ok::<_, anyhow::Error>(tunnel)
    })
    .await
    .map_err(|_| "connect remote rpc timed out".to_string())?
    .with_context(|| "Failed to connect remote rpc")
    .map_err(|e| format!("{:#}", e))?;
    manager::GUIClientManager::connect_or_reconnect(&mut client_manager_guard, tunnel, repository)
        .map_err(|e| format!("{:#}", e))?;

    if !is_normal_mode {
        *rpc_server_guard = None;
        drop(WEB_CLIENT.write().await.take());
        if let Some(instance_manager) = instance_manager_guard.take() {
            instance_manager
                .retain_network_instances(&[])
                .await
                .map_err(|e| e.to_string())?;
            drop(instance_manager);
        }
    }

    Ok(())
}

#[tauri::command]
async fn is_client_running() -> Result<bool, String> {
    Ok(get_client_manager!()?.rpc_manager.is_running())
}

fn gui_machine_id_options(app: &AppHandle) -> anyhow::Result<easytier::common::MachineIdOptions> {
    Ok(easytier::common::MachineIdOptions {
        explicit_machine_id: None,
        state_dir: Some(
            app.path()
                .app_data_dir()
                .with_context(|| "Failed to resolve machine id state directory")?,
        ),
    })
}

#[tauri::command]
async fn get_management_device_id(app: AppHandle) -> Result<String, String> {
    let options =
        gui_machine_id_options(&app).map_err(|_| "management_device_id_unavailable".to_owned())?;
    tokio::task::spawn_blocking(move || {
        easytier::common::resolve_machine_id(&options)
            .map(|machine_id| machine_id.to_string())
            .map_err(|_| "management_device_id_unavailable".to_owned())
    })
    .await
    .map_err(|_| "management_device_id_unavailable".to_owned())?
}

#[tauri::command]
async fn init_web_client(
    app: AppHandle,
    url: Option<String>,
    public_key: Option<String>,
) -> Result<(), String> {
    let mut web_client_guard = WEB_CLIENT.write().await;
    let Some(url) = url else {
        *web_client_guard = None;
        return Ok(());
    };
    let instance_manager = INSTANCE_MANAGER
        .try_read()
        .map_err(|_| "Failed to acquire read lock for instance manager")?
        .clone()
        .ok_or_else(|| "Instance manager is not available".to_string())?;

    let hooks = Arc::new(manager::GuiHooks { app: app.clone() });
    let machine_id_options = gui_machine_id_options(&app).map_err(|e| format!("{:#}", e))?;

    let web_client = web_client::run_web_client_with_options(
        &[url.as_str()],
        None,
        public_key.as_deref(),
        machine_id_options,
        None,
        false,
        instance_manager,
        Some(hooks),
    )
    .await
    .with_context(|| "Failed to initialize web client")
    .map_err(|e| format!("{:#}", e))?;
    *web_client_guard = Some(web_client);
    Ok(())
}

#[tauri::command]
async fn is_web_client_connected() -> Result<bool, String> {
    let web_client_guard = WEB_CLIENT.read().await;
    if let Some(web_client) = web_client_guard.as_ref() {
        Ok(web_client.is_connected())
    } else {
        Ok(false)
    }
}

#[tauri::command]
async fn get_web_client_status() -> web_client::WebClientConnectionState {
    WEB_CLIENT
        .read()
        .await
        .as_ref()
        .map(|client| client.connection_state())
        .unwrap_or(web_client::WebClientConnectionState::Disconnected)
}

// 获取日志目录的辅助函数
fn get_log_dir(app: &tauri::AppHandle) -> Result<std::path::PathBuf, tauri::Error> {
    if cfg!(target_os = "android") {
        // Android: cache_dir + logs 子目录
        app.path().cache_dir().map(|p| p.join("logs"))
    } else {
        // 其他平台: 默认日志目录
        app.path().app_log_dir()
    }
}

#[tauri::command]
async fn get_log_dir_path(app: tauri::AppHandle) -> Result<String, String> {
    match get_log_dir(&app) {
        Ok(log_dir) => {
            std::fs::create_dir_all(&log_dir).ok();
            Ok(log_dir.to_string_lossy().to_string())
        }
        Err(e) => Err(format!("Failed to get log directory: {}", e)),
    }
}

#[cfg(not(target_os = "android"))]
fn toggle_window_visibility(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let visible = window.is_visible().unwrap_or_default();
        let minimized = window.is_minimized().unwrap_or_default();
        let focused = window.is_focused().unwrap_or_default();

        let should_show = !visible || minimized || !focused;
        if should_show {
            if !visible {
                let _ = window.show();
            }
            if minimized {
                let _ = window.unminimize();
            }
            if !focused {
                let _ = window.set_focus();
            }
            let _ = set_dock_visibility(app.clone(), true);
        } else {
            let _ = window.hide();
            let _ = set_dock_visibility(app.clone(), false);
        }
    }
}

fn get_exe_path() -> String {
    if let Ok(appimage_path) = std::env::var("APPIMAGE")
        && !appimage_path.is_empty()
    {
        return appimage_path;
    }
    std::env::current_exe()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default()
}

#[cfg(not(target_os = "android"))]
fn check_sudo() -> bool {
    let is_elevated = elevate::Command::is_elevated();
    if !is_elevated {
        let exe_path = get_exe_path();
        let stdcmd = std::process::Command::new(&exe_path);
        elevate::Command::new(stdcmd)
            .output()
            .expect("Failed to run elevated command");
    }
    is_elevated
}

mod manager {
    use super::*;
    use async_trait::async_trait;
    use easytier::web_client::WebClientHooks;
    use easytier_core::management::application_client::{ApplicationClient, ManagementHost};
    pub(super) use easytier_core::management::application_client::{
        PersistedConfigSource, StoredConfig as StoredGuiConfig,
    };
    pub(super) type GUIClientManager = ApplicationClient<GuiHost>;

    #[derive(Clone)]
    pub(super) struct GuiHost(pub(super) AppHandle);

    #[async_trait]
    impl ManagementHost for GuiHost {
        fn emit<S: serde::Serialize + Clone>(&self, event: &str, payload: S) -> anyhow::Result<()> {
            Emitter::emit(&self.0, event, payload)?;
            Ok(())
        }
        fn shared_tun(&self) -> bool {
            cfg!(target_os = "android")
        }
        async fn observe_instance(&self, instance_id: Uuid) {
            #[cfg(not(target_os = "android"))]
            let _ = instance_id;
            #[cfg(target_os = "android")]
            let app = &self.0;
            #[cfg(target_os = "android")]
            let instance_id = &instance_id;
            #[cfg(target_os = "android")]
            if let Some(instance_manager) = super::INSTANCE_MANAGER.read().await.as_ref() {
                let instance_uuid = *instance_id;
                if let Some(instance) = instance_manager.instance(instance_uuid) {
                    if let Some(mut event_receiver) = subscribe_native_instance_event(&instance) {
                        let app_clone = app.clone();
                        let instance_id_clone = *instance_id;
                        tokio::spawn(async move {
                            use easytier::common::global_ctx::GlobalCtxEvent;
                            use tokio::sync::broadcast::error::RecvError;
                            let instance_id_str = instance_id_clone.to_string();
                            loop {
                                match event_receiver.recv().await {
                                    Ok(
                                        GlobalCtxEvent::DhcpIpv4Changed(_, _)
                                        | GlobalCtxEvent::DhcpIpv4Conflicted(_)
                                        | GlobalCtxEvent::DhcpIpv6Changed(_, _)
                                        | GlobalCtxEvent::DhcpIpv6Conflicted(_),
                                    ) => {
                                        let _ = app_clone.emit("dhcp_ip_changed", &instance_id_str);
                                    }
                                    Ok(
                                        GlobalCtxEvent::ProxyCidrsUpdated(_, _)
                                        | GlobalCtxEvent::PublicIpv6Changed(_, _)
                                        | GlobalCtxEvent::PublicIpv6RoutesUpdated(_, _),
                                    ) => {
                                        let _ =
                                            app_clone.emit("proxy_cidrs_updated", &instance_id_str);
                                    }
                                    Ok(_) => {}
                                    Err(RecvError::Closed) => break,
                                    Err(RecvError::Lagged(_)) => {
                                        let _ = app_clone.emit("event_lagged", &instance_id_str);
                                        event_receiver = event_receiver.resubscribe();
                                    }
                                }
                            }
                        });
                    }
                }
            }
        }
    }
    pub(super) struct GuiHooks {
        pub(super) app: AppHandle,
    }

    #[cfg(target_os = "android")]
    pub(super) struct LocalRunGate;

    #[cfg(target_os = "android")]
    #[async_trait]
    impl WebClientHooks for LocalRunGate {
        async fn pre_run_network_instance(
            &self,
            _cfg: &easytier::common::config::TomlConfigLoader,
        ) -> Result<(), String> {
            if super::LOCAL_CLIENT_LIFECYCLE.is_paused() {
                return Err("CLIENT_RUNTIME_PAUSED".to_owned());
            }
            Ok(())
        }
    }

    #[async_trait]
    impl WebClientHooks for GuiHooks {
        fn runtime_control(&self) -> Option<easytier::proto::web::RuntimeControl> {
            Some(easytier::proto::web::RuntimeControl {
                paused: cfg!(target_os = "android") && local_runtime_paused(),
                ..Default::default()
            })
        }

        async fn pre_run_network_instance(
            &self,
            cfg: &easytier::common::config::TomlConfigLoader,
        ) -> Result<(), String> {
            if local_runtime_paused() {
                return Err("CLIENT_RUNTIME_PAUSED".to_owned());
            }
            let client_manager = get_client_manager!()?;
            client_manager
                .pre_run_network_instance_hook(
                    &manager::GuiHost(self.app.clone()),
                    cfg,
                    PersistedConfigSource::from_runtime_source(cfg.get_network_config_source()),
                )
                .await
        }

        async fn post_run_network_instance(&self, instance_id: &uuid::Uuid) -> Result<(), String> {
            let client_manager = get_client_manager!()?;
            client_manager
                .post_run_network_instance_hook(&manager::GuiHost(self.app.clone()), instance_id)
                .await
                .map(|_| ())
        }

        async fn post_remove_network_instances(&self, ids: &[uuid::Uuid]) -> Result<(), String> {
            let client_manager = get_client_manager!()?;
            client_manager
                .post_remote_remove_network_instances_hook(&manager::GuiHost(self.app.clone()), ids)
                .await
        }

        async fn post_stop_network_instances(&self, ids: &[uuid::Uuid]) -> Result<(), String> {
            let client_manager = get_client_manager!()?;
            client_manager
                .post_stop_network_instances_hook(&manager::GuiHost(self.app.clone()), ids)
                .await
        }
    }

    fn local_runtime_paused() -> bool {
        #[cfg(target_os = "android")]
        {
            super::LOCAL_CLIENT_LIFECYCLE.is_paused()
        }
        #[cfg(not(target_os = "android"))]
        {
            false
        }
    }
}

#[cfg(not(target_os = "android"))]
mod service {
    use anyhow::Context;
    use easytier_core::process_runtime::CoreProcessRuntime;

    #[derive(Clone, serde::Serialize, serde::Deserialize)]
    pub struct ServiceOptions {
        pub(super) config_dir: String,
        pub(super) rpc_portal: String,
        pub(super) file_log_level: String,
        pub(super) file_log_dir: String,
        pub(super) config_server: Option<String>,
        #[serde(default)]
        pub(super) config_server_pubkey: Option<String>,
    }
    impl ServiceOptions {
        fn to_args_vec(&self, machine_id: uuid::Uuid) -> Vec<std::ffi::OsString> {
            let mut args = vec![
                "--config-dir".into(),
                self.config_dir.clone().into(),
                "--rpc-portal".into(),
                self.rpc_portal.clone().into(),
                "--file-log-level".into(),
                self.file_log_level.clone().into(),
                "--file-log-dir".into(),
                self.file_log_dir.clone().into(),
                "--daemon".into(),
                // A Windows service can run under a different account and
                // state directory. Use the GUI's persistent identity so the
                // same management token stays bound across mode switches.
                "--machine-id".into(),
                machine_id.to_string().into(),
            ];

            if let Some(config_server) = &self.config_server {
                args.push("--config-server".into());
                args.push(config_server.clone().into());
                if let Some(pubkey) = self
                    .config_server_pubkey
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    args.push("--config-server-pubkey".into());
                    args.push(pubkey.into());
                }
            }

            args
        }
    }

    #[cfg(target_os = "macos")]
    fn service_environment() -> Option<Vec<(String, String)>> {
        // System LaunchDaemons run as root but launchd does not provide HOME.
        Some(vec![("HOME".to_string(), "/var/root".to_string())])
    }

    #[cfg(not(target_os = "macos"))]
    fn service_environment() -> Option<Vec<(String, String)>> {
        None
    }

    pub fn install(opts: ServiceOptions, machine_id: uuid::Uuid) -> anyhow::Result<()> {
        let service = easytier::service_manager::Service::new(env!("CARGO_PKG_NAME").to_string())?;
        let options = easytier::service_manager::ServiceInstallOptions {
            program: super::get_exe_path().into(),
            args: opts.to_args_vec(machine_id),
            work_directory: std::env::current_dir()?,
            environment: service_environment(),
            disable_autostart: false,
            description: Some("EasyTier Gui Service".to_string()),
            display_name: Some("EasyTier Gui Service".to_string()),
            disable_restart_on_failure: false,
        };
        service
            .install(&options)
            .with_context(|| "Failed to install service")?;
        Ok(())
    }

    pub fn uninstall() -> anyhow::Result<()> {
        let service = easytier::service_manager::Service::new(env!("CARGO_PKG_NAME").to_string())?;
        service.uninstall()?;
        Ok(())
    }

    pub fn set_status(enable: bool) -> anyhow::Result<()> {
        use easytier::service_manager::*;
        let service = Service::new(env!("CARGO_PKG_NAME").to_string())?;
        let status = service.status()?;
        if enable && status != ServiceStatus::Running {
            service.start().with_context(|| "Failed to start service")?;
        } else if !enable && status == ServiceStatus::Running {
            service.stop().with_context(|| "Failed to stop service")?;
        } else if status == ServiceStatus::NotInstalled {
            return Err(anyhow::anyhow!("Service not installed"));
        }
        Ok(())
    }

    pub fn status() -> anyhow::Result<easytier::service_manager::ServiceStatus> {
        let service = easytier::service_manager::Service::new(env!("CARGO_PKG_NAME").to_string())?;
        service.status()
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn service_arguments_use_the_existing_gui_identity_for_core() {
            let machine_id = uuid::Uuid::new_v4();
            let options = super::ServiceOptions {
                config_dir: "configs".to_owned(),
                rpc_portal: "127.0.0.1:15888".to_owned(),
                file_log_level: "warn".to_owned(),
                file_log_dir: "logs".to_owned(),
                config_server: Some("udp://vpn.example.test:22020/fixture-token".to_owned()),
                config_server_pubkey: None,
            };
            let arguments = options.to_args_vec(machine_id);
            let positions: Vec<_> = arguments
                .iter()
                .enumerate()
                .filter(|(_, value)| *value == "--machine-id")
                .map(|(index, _)| index)
                .collect();
            assert_eq!(positions.len(), 1);
            assert_eq!(arguments[positions[0] + 1], machine_id.to_string().as_str());
        }

        #[test]
        fn service_environment_matches_platform() {
            #[cfg(target_os = "macos")]
            assert_eq!(
                super::service_environment(),
                Some(vec![("HOME".to_string(), "/var/root".to_string())])
            );

            #[cfg(not(target_os = "macos"))]
            assert_eq!(super::service_environment(), None);
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum UserTrayUpdate {
    Menu { show: String, quit: String },
    RunState { running: bool },
    Tooltip { tooltip: String },
}

#[tauri::command]
fn update_user_tray(update: UserTrayUpdate) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        linux_tray::update(update).map_err(|error| error.to_string())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = update;
        Err("The tray is managed by this GUI process".to_string())
    }
}

#[tauri::command]
fn uses_user_tray() -> bool {
    #[cfg(target_os = "linux")]
    {
        linux_tray::is_controlled()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run_gui() -> std::process::ExitCode {
    #[cfg(target_os = "linux")]
    if !elevate::Command::is_elevated() {
        return linux_tray::run();
    }

    #[cfg(not(target_os = "android"))]
    if !check_sudo() {
        use std::process;
        process::exit(0);
    }

    setup_panic_handler();
    easytier::utils::init_crypto_provider();

    #[cfg(target_os = "linux")]
    if let Err(error) = easytier::instance::dns_server::recover_system_dns_at_startup() {
        eprintln!("Could not restore system DNS before startup: {error}");
    }

    let mut builder = tauri::Builder::default();

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        // The user-session tray already enforces a single GUI instance.
        // Its elevated child must not compete for the same D-Bus name.
        if !uses_user_tray() {
            builder = builder.plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
                if let Some(window) = app.webview_windows().values().next() {
                    let _ = window.unminimize();
                    let _ = window.show();
                    let _ = window.set_focus();
                }
            }));
        }
    }

    builder = builder
        .plugin(tauri_plugin_os::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_vpnservice::init());

    let app = builder
        .setup(|app| {
            #[cfg(target_os = "linux")]
            {
                listen_for_exit_signals(app.handle().clone())?;
                if linux_tray::is_controlled() {
                    linux_tray::listen(app.handle().clone())?;
                }
            }

            // for logging config
            let Ok(log_dir) = get_log_dir(app.app_handle()) else {
                return Ok(());
            };
            let config = LoggingConfig::builder()
                .file_logger(FileLoggerConfig {
                    dir: Some(log_dir.to_string_lossy().to_string()),
                    level: None,
                    file: None,
                    size_mb: None,
                    count: None,
                })
                .build();
            let Ok(_) = log::init(&config, true) else {
                return Ok(());
            };

            // for tray icon, menu need to be built in js
            #[cfg(not(target_os = "android"))]
            if !uses_user_tray() {
                let _tray_menu = TrayIconBuilder::with_id("main")
                    .show_menu_on_left_click(false)
                    .on_tray_icon_event(|tray, event| {
                        if let TrayIconEvent::Click {
                            button: MouseButton::Left,
                            button_state: MouseButtonState::Up,
                            ..
                        } = event
                        {
                            let app = tray.app_handle();
                            toggle_window_visibility(app);
                        }
                    })
                    .icon(tauri::image::Image::from_bytes(include_bytes!(
                        "../icons/icon.png"
                    ))?)
                    .icon_as_template(true)
                    .build(app)?;
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            #[cfg(target_os = "android")]
            android_management::bootstrap_android_management,
            #[cfg(target_os = "android")]
            android_management::save_android_management_preferences,
            parse_network_config,
            generate_network_config,
            run_network_instance,
            collect_network_info,
            get_network_interfaces,
            get_vpn_portal_info,
            patch_vpn_portal_clients,
            set_logging_level,
            set_tun_fd,
            clear_tun_fd,
            get_mobile_tun_config,
            easytier_version,
            set_dock_visibility,
            list_network_instance_ids,
            remove_network_instance,
            update_network_config_state,
            stop_local_client,
            resume_local_client,
            is_local_client_enabled,
            is_local_vpn_connected,
            get_local_vpn_status,
            save_network_config,
            save_remote_network_config,
            get_saved_remote_config,
            validate_config,
            get_config,
            load_configs,
            get_network_metas,
            get_management_status,
            init_service,
            set_service_status,
            get_service_status,
            init_rpc_connection,
            is_client_running,
            init_web_client,
            is_web_client_connected,
            get_web_client_status,
            get_management_device_id,
            get_log_dir_path,
            uses_user_tray,
            update_user_tray,
        ])
        .on_window_event(|_win, event| match event {
            #[cfg(not(target_os = "android"))]
            tauri::WindowEvent::CloseRequested { api, .. } => {
                let _ = _win.hide();
                let _ = set_dock_visibility(_win.app_handle().clone(), false);
                api.prevent_close();
            }
            _ => {}
        })
        .build(tauri::generate_context!())
        .unwrap();

    app.run(|_app, _event| {
        #[cfg(not(target_os = "android"))]
        if let tauri::RunEvent::ExitRequested { api, code, .. } = _event {
            use std::sync::atomic::Ordering;

            if GUI_EXIT_READY.load(Ordering::Acquire) {
                return;
            }
            api.prevent_exit();
            if GUI_EXITING.swap(true, Ordering::AcqRel) {
                return;
            }
            let app = _app.clone();
            tauri::async_runtime::spawn(async move {
                let code = match stop_local_instances().await {
                    Ok(()) => code.unwrap_or(0),
                    Err(error) => {
                        eprintln!("Failed to stop EasyTier networks: {error:#}");
                        1
                    }
                };
                GUI_EXIT_READY.store(true, Ordering::Release);
                app.exit(code);
            });
        }
    });

    std::process::ExitCode::SUCCESS
}

pub fn run_cli() -> std::process::ExitCode {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("Failed to create EasyTier runtime: {error}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let exit = runtime.block_on(easytier::core::main());
    runtime.shutdown_timeout(std::time::Duration::from_secs(2));
    exit
}
