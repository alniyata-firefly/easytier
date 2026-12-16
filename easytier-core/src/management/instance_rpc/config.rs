use easytier_proto::{
    api::config::{
        ConfigRpc, GetConfigRequest, GetConfigResponse, PatchConfigRequest, PatchConfigResponse,
    },
    rpc_types::{self, controller::BaseController},
};

use crate::{
    config::{api::network_config_from_toml, toml::ConfigLoader as _},
    management::apply_config_patch,
};

use super::{ReadOnlyInstanceResolver, ResolvedInstanceManagementRpc};

#[async_trait::async_trait]
impl<R> ConfigRpc for ResolvedInstanceManagementRpc<R>
where
    R: ReadOnlyInstanceResolver,
{
    type Controller = BaseController;

    async fn patch_config(
        &self,
        _: BaseController,
        request: PatchConfigRequest,
    ) -> rpc_types::error::Result<PatchConfigResponse> {
        let rpc = self.clone();
        // A native atomic file write may outlive its caller's cancellation.
        // Keep the whole resolve/persist/commit transaction alive with the
        // manager lock, so overwrite cannot install a new Arc in that gap.
        tokio::spawn(async move {
            let _mutation = match rpc.resolver.mutation_lock() {
                Some(lock) => Some(lock.lock_owned().await),
                None => None,
            };
            let instance = rpc.instance(request.instance.as_ref())?;
            if rpc.resolver.has_pending_config_save(instance.instance_id()) {
                return Err(anyhow::anyhow!(
                    "instance has unapplied saved configuration; apply or discard the saved configuration before applying a live patch"
                ).into());
            }
            if let Some(patch) = request.patch {
                // Lock order: manager mutation, then Instance operation.
                apply_config_patch(&instance, patch, rpc.config_patch_persistence.as_deref())
                    .await?;
            }
            Ok(PatchConfigResponse::default())
        })
        .await
        .map_err(|error| anyhow::anyhow!("config patch transaction failed: {error}"))?
    }

    async fn get_config(
        &self,
        _: BaseController,
        request: GetConfigRequest,
    ) -> rpc_types::error::Result<GetConfigResponse> {
        let instance = self.instance(request.instance.as_ref())?;
        let config = instance
            .toml_config()
            .ok_or_else(|| anyhow::anyhow!("shared TOML configuration is not available"))?;
        let read_only = self.resolver.is_read_only(instance.instance_id());
        let mut network_config = network_config_from_toml(&config);
        let toml_config = if read_only {
            network_config.network_secret = None;
            if let Some(secure_mode) = network_config.secure_mode.as_mut() {
                secure_mode.local_private_key = None;
            }
            network_config.managed_credentials.clear();
            if let Some(portal) = network_config.vpn_portal_config.as_mut() {
                portal.wireguard_private_key = None;
            }
            config.dump_redacted()
        } else {
            config.dump()
        };
        Ok(GetConfigResponse {
            config: Some(network_config),
            toml_config,
        })
    }
}
