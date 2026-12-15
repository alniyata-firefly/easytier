use std::sync::Arc;

#[cfg(feature = "tun")]
use tokio::sync::Mutex;

#[cfg(any(feature = "management-rpc", test))]
use easytier_core::instance::manager::InstanceManager;
#[cfg(feature = "management-rpc")]
use easytier_core::management::ProcessRuntimeProvider;
use easytier_core::{
    config::toml::{ConfigLoader as _, TomlConfig},
    instance::{CoreInstance, manager::InstanceFactory},
    process_runtime::CoreProcessRuntime,
};

use crate::common::global_ctx::EventBusSubscriber;

#[cfg(feature = "tun")]
use super::shared_virtual_nic::{ArcSharedVirtualNicRegistry, SharedVirtualNicRegistry};
use super::{
    composition::compose_native_core_instance, host::NativeInstanceHost,
    runtime_executor::NativeInstanceExecutor, runtime_host::NativeInstanceRuntimeHost,
};

pub type NativeCoreInstance = CoreInstance<NativeInstanceHost>;
#[cfg(all(feature = "management-rpc", feature = "tun"))]
mod mobile_tun;
#[cfg(all(feature = "management-rpc", feature = "tun"))]
pub use mobile_tun::MobileTunConfig;
#[cfg(all(feature = "management-rpc", feature = "tun", mobile))]
pub use mobile_tun::{attach_mobile_tun_fd, get_mobile_tun_config};
#[cfg(feature = "management-rpc")]
pub type NativeInstanceManager = InstanceManager<NativeInstanceFactory>;
#[cfg(feature = "management")]
pub type NativeProcessManagement =
    easytier_core::management::ProcessManagement<NativeInstanceFactory>;

#[cfg(feature = "management-rpc")]
pub fn native_instance_manager() -> NativeInstanceManager {
    native_instance_manager_with_optional_runtime(None)
}

#[cfg(feature = "management")]
pub fn native_cli_instance_manager(
    shared_runtime: bool,
    thread_count: u32,
) -> anyhow::Result<NativeInstanceManager> {
    let process_runtime = CoreProcessRuntime::new();
    let mut factory = NativeInstanceFactory::new(process_runtime).with_cli_event_logging();
    if shared_runtime {
        factory.shared_executor = Some(Arc::new(NativeInstanceExecutor::new(true, thread_count)?));
    }
    Ok(InstanceManager::new(factory, None))
}

pub fn create_native_instance(config: TomlConfig) -> anyhow::Result<Arc<NativeCoreInstance>> {
    NativeInstanceFactory::new(CoreProcessRuntime::new()).create(config, ())
}

/// Subscribes to native presentation events owned by this instance's runtime.
pub fn subscribe_native_instance_event(
    instance: &NativeCoreInstance,
) -> Option<EventBusSubscriber> {
    instance
        .runtime_host::<NativeInstanceRuntimeHost>()
        .map(NativeInstanceRuntimeHost::subscribe_event)
}

/// Installs an owned mobile TUN descriptor and waits for actual NIC setup.
///
/// Cancelling this future cancels its installation; no request is left queued.
/// The caller should use a bounded timeout and serialize instance mutations.
#[cfg(all(feature = "tun", mobile))]
pub async fn attach_native_tun_fd_confirmed(
    instance: &NativeCoreInstance,
    fd: std::os::fd::OwnedFd,
) -> anyhow::Result<()> {
    let runtime = instance
        .runtime_host::<NativeInstanceRuntimeHost>()
        .ok_or_else(|| anyhow::anyhow!("native instance runtime host is unavailable"))?;
    runtime.attach_runtime_tun_fd_confirmed(fd).await
}

/// Releases the mobile NIC and its owned TUN descriptor without stopping peers.
///
/// The caller must serialize instance mutations and reject stale VPN owners
/// before calling, so an old stop cannot detach a newer session's interface.
#[cfg(all(feature = "tun", mobile))]
pub async fn detach_native_tun_fd_confirmed(instance: &NativeCoreInstance) -> anyhow::Result<()> {
    let runtime = instance
        .runtime_host::<NativeInstanceRuntimeHost>()
        .ok_or_else(|| anyhow::anyhow!("native instance runtime host is unavailable"))?;
    runtime.detach_runtime_tun_fd_confirmed().await
}

#[cfg(feature = "management-rpc")]
pub fn native_instance_manager_with_runtime(
    runtime_handle: tokio::runtime::Handle,
) -> NativeInstanceManager {
    native_instance_manager_with_optional_runtime(Some(runtime_handle))
}

#[cfg(feature = "management-rpc")]
pub fn native_compact_instance_manager_with_runtime(
    runtime_handle: tokio::runtime::Handle,
) -> NativeInstanceManager {
    let process_runtime = CoreProcessRuntime::new();
    let factory = NativeInstanceFactory::new(process_runtime)
        .with_runtime_handle(Some(runtime_handle.clone()))
        .with_compact_runtime();
    #[cfg(feature = "logging")]
    let factory = factory.with_cli_event_logging();
    InstanceManager::new(factory, Some(runtime_handle))
}

#[cfg(feature = "management")]
pub fn native_process_management(
    instances: Arc<NativeInstanceManager>,
    hooks: Arc<dyn easytier_core::management::InstanceMutationHooks>,
) -> NativeProcessManagement {
    NativeProcessManagement::new(
        instances,
        hooks,
        Arc::new(easytier_core::management::UnsupportedConfigFileStorage),
    )
}

#[cfg(feature = "management-rpc")]
fn native_instance_manager_with_optional_runtime(
    runtime_handle: Option<tokio::runtime::Handle>,
) -> NativeInstanceManager {
    let process_runtime = CoreProcessRuntime::new();
    InstanceManager::new(
        NativeInstanceFactory::new(process_runtime).with_runtime_handle(runtime_handle.clone()),
        runtime_handle,
    )
}

/// Native construction Adapter for the canonical core InstanceManager.
pub struct NativeInstanceFactory {
    process_runtime: Arc<CoreProcessRuntime>,
    #[cfg(feature = "tun")]
    shared_virtual_nic_registry: ArcSharedVirtualNicRegistry,
    runtime_handle: Option<tokio::runtime::Handle>,
    shared_executor: Option<Arc<NativeInstanceExecutor>>,
    compact_runtime: bool,
    #[cfg(feature = "logging")]
    log_cli_events: bool,
}

impl NativeInstanceFactory {
    pub fn new(process_runtime: Arc<CoreProcessRuntime>) -> Self {
        Self {
            process_runtime,
            #[cfg(feature = "tun")]
            shared_virtual_nic_registry: Arc::new(Mutex::new(SharedVirtualNicRegistry::new())),
            runtime_handle: None,
            shared_executor: None,
            compact_runtime: false,
            #[cfg(feature = "logging")]
            log_cli_events: false,
        }
    }

    #[cfg(feature = "logging")]
    fn with_cli_event_logging(mut self) -> Self {
        self.log_cli_events = true;
        self
    }

    #[cfg(feature = "management-rpc")]
    fn with_runtime_handle(mut self, runtime_handle: Option<tokio::runtime::Handle>) -> Self {
        self.runtime_handle = runtime_handle;
        self
    }

    #[cfg(feature = "management-rpc")]
    fn with_compact_runtime(mut self) -> Self {
        self.compact_runtime = true;
        self
    }
}

impl InstanceFactory for NativeInstanceFactory {
    type Instance = NativeCoreInstance;
    type CreateContext = ();
    type Error = anyhow::Error;

    fn supports_manual_uplink_config(&self) -> bool {
        let host = if self.compact_runtime {
            super::config::compact_runtime_core_host_config()
        } else {
            super::config::runtime_core_host_config()
        };
        host.uplink_policy_supported
            || host.ignore_unsupported_uplink_policy
            || host.ignore_unsupported_config
    }

    fn network_interfaces(
        &self,
        namespace: Option<String>,
    ) -> futures::future::BoxFuture<
        'static,
        anyhow::Result<easytier_core::host_inventory::NetworkInterfaceInventory>,
    > {
        if self.compact_runtime {
            return Box::pin(async {
                Ok(easytier_core::host_inventory::NetworkInterfaceInventory::default())
            });
        }
        Box::pin(crate::common::uplink::network_interface_inventory(
            namespace,
        ))
    }

    fn create(
        &self,
        config: TomlConfig,
        (): Self::CreateContext,
    ) -> Result<Arc<Self::Instance>, Self::Error> {
        let executor = if self.compact_runtime {
            None
        } else if let Some(executor) = &self.shared_executor {
            Some(executor.clone())
        } else {
            let flags = config.get_flags();
            Some(Arc::new(NativeInstanceExecutor::new(
                flags.multi_thread,
                flags.multi_thread_count.max(2),
            )?))
        };
        let runtime_handle = executor
            .as_ref()
            .map(|executor| executor.handle())
            .or_else(|| self.runtime_handle.clone());
        let _runtime = runtime_handle.as_ref().map(tokio::runtime::Handle::enter);
        let instance = compose_native_core_instance(
            config,
            self.process_runtime.clone(),
            #[cfg(feature = "tun")]
            self.shared_virtual_nic_registry.clone(),
            self.compact_runtime,
            executor,
        )?;
        #[cfg(feature = "logging")]
        if self.log_cli_events {
            let events = subscribe_native_instance_event(&instance)
                .ok_or_else(|| anyhow::anyhow!("native instance runtime host is unavailable"))?;
            super::cli_event_logger::spawn(instance.instance_id(), events);
        }
        Ok(instance)
    }
}

#[cfg(feature = "management-rpc")]
impl ProcessRuntimeProvider for NativeInstanceFactory {
    fn process_runtime(&self) -> Arc<CoreProcessRuntime> {
        self.process_runtime.clone()
    }
}

#[cfg(test)]
mod tests {
    use std::{future::pending, time::Duration};

    use easytier_core::instance::{CoreInstanceState, manager::ConfigFileControl};
    use tokio::runtime::RuntimeFlavor;

    use super::*;

    #[test]
    fn manual_uplink_capability_follows_effective_host_policy() {
        let host = super::super::config::runtime_core_host_config();
        let factory = NativeInstanceFactory::new(CoreProcessRuntime::new());
        assert_eq!(
            factory.supports_manual_uplink_config(),
            host.uplink_policy_supported
                || host.ignore_unsupported_uplink_policy
                || host.ignore_unsupported_config
        );
        assert!(
            factory
                .with_compact_runtime()
                .supports_manual_uplink_config()
        );
    }

    #[cfg(feature = "management")]
    struct InventoryTestFactory {
        native: NativeInstanceFactory,
        namespaces: Arc<std::sync::Mutex<Vec<Option<String>>>>,
    }

    #[cfg(feature = "management")]
    impl InstanceFactory for InventoryTestFactory {
        type Instance = NativeCoreInstance;
        type CreateContext = ();
        type Error = anyhow::Error;

        fn supports_manual_uplink_config(&self) -> bool {
            self.native.supports_manual_uplink_config()
        }

        fn create(
            &self,
            config: TomlConfig,
            context: (),
        ) -> anyhow::Result<Arc<NativeCoreInstance>> {
            self.native.create(config, context)
        }

        fn network_interfaces(
            &self,
            namespace: Option<String>,
        ) -> futures::future::BoxFuture<
            'static,
            anyhow::Result<easytier_core::host_inventory::NetworkInterfaceInventory>,
        > {
            self.namespaces.lock().unwrap().push(namespace.clone());
            Box::pin(async move {
                Ok(easytier_core::host_inventory::NetworkInterfaceInventory {
                    supported: true,
                    sampled_at_unix_ms: 1234,
                    namespace,
                    interfaces: Vec::new(),
                })
            })
        }
    }

    #[cfg(feature = "management")]
    #[tokio::test]
    async fn interface_inventory_rpc_uses_instance_namespace_and_supports_new_instances() {
        use easytier_core::management::{ProcessManagementRpc, UnsupportedConfigFileStorage};
        use easytier_proto::{
            api::manage::{GetNetworkInterfacesRequest, WebClientService},
            rpc_types::controller::BaseController,
        };

        let namespaces = Arc::new(std::sync::Mutex::new(Vec::new()));
        let manager = Arc::new(InstanceManager::new(
            InventoryTestFactory {
                native: NativeInstanceFactory::new(CoreProcessRuntime::new()),
                namespaces: namespaces.clone(),
            },
            None,
        ));
        let rpc = ProcessManagementRpc::new(
            manager.clone(),
            Arc::new(()),
            Arc::new(UnsupportedConfigFileStorage),
        );
        // Neither an existing Instance nor a running tunnel is required.
        for inst_id in [None, Some(uuid::Uuid::new_v4().into())] {
            let response = rpc
                .get_network_interfaces(
                    BaseController::default(),
                    GetNetworkInterfacesRequest { inst_id },
                )
                .await
                .unwrap();
            assert!(response.supported);
            assert_eq!(
                response.supports_manual_uplink_config,
                Some(manager.supports_manual_uplink_config())
            );
            assert_eq!(response.namespace, None);
        }
        let config = TomlConfig::default();
        config.set_netns(Some("inventory-test-namespace".into()));
        config.set_listeners(Vec::new());
        let instance = manager.create(config, ()).unwrap();
        let response = rpc
            .get_network_interfaces(
                BaseController::default(),
                GetNetworkInterfacesRequest {
                    inst_id: Some(instance.instance_id().into()),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            response.namespace.as_deref(),
            Some("inventory-test-namespace")
        );
        assert_eq!(
            *namespaces.lock().unwrap(),
            vec![None, None, Some("inventory-test-namespace".into())]
        );
    }

    #[tokio::test]
    async fn compact_host_interface_inventory_reports_unsupported() {
        let inventory = NativeInstanceFactory::new(CoreProcessRuntime::new())
            .with_compact_runtime()
            .network_interfaces(None)
            .await
            .unwrap();
        assert!(!inventory.supported);
        assert!(inventory.interfaces.is_empty());
    }

    #[tokio::test]
    async fn core_manager_stores_and_runs_native_core_instance_directly() {
        let factory = NativeInstanceFactory::new(CoreProcessRuntime::new());
        let manager = InstanceManager::new(factory, None);
        let config = TomlConfig::default();
        let mut flags = config.get_flags();
        flags.no_tun = true;
        config.set_flags(flags);
        config.set_listeners(Vec::new());

        let instance = manager.create(config, ()).unwrap();
        instance.start().await.unwrap();
        assert_eq!(instance.state(), CoreInstanceState::Running);

        manager
            .delete_network_instances([instance.instance_id()])
            .await
            .unwrap();
        assert_eq!(instance.state(), CoreInstanceState::Stopped);
    }

    #[test]
    fn configured_runtime_supports_synchronous_instance_construction() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let factory = NativeInstanceFactory::new(CoreProcessRuntime::new())
            .with_runtime_handle(Some(runtime.handle().clone()));
        let manager = InstanceManager::new(factory, Some(runtime.handle().clone()));
        let config = TomlConfig::default();
        config.set_listeners(Vec::new());

        let instance = manager.create(config, ()).unwrap();

        drop(instance);
    }

    #[test]
    fn event_subscription_is_recovered_from_the_native_runtime() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let factory = NativeInstanceFactory::new(CoreProcessRuntime::new())
            .with_runtime_handle(Some(runtime.handle().clone()));
        let manager = InstanceManager::new(factory, Some(runtime.handle().clone()));
        let config = TomlConfig::default();
        config.set_listeners(Vec::new());

        let instance = manager.create(config, ()).unwrap();
        assert!(subscribe_native_instance_event(&instance).is_some());
    }
}
