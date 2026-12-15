use std::collections::{HashMap, HashSet};

use anyhow::Context as _;
use easytier::proto::{
    api::manage::{
        DeleteNetworkInstanceRequest, DeleteNetworkInstanceResponse,
        ListNetworkInstanceMetaRequest, ListNetworkInstanceRequest, NetworkConfig, NetworkMeta,
        RunNetworkInstanceRequest,
    },
    rpc_types::controller::BaseController,
    web::HeartbeatRequest,
};
use easytier_core::management::remote_client::{ListNetworkProps, Storage as _};
use tokio::sync::{RwLock, broadcast};

use super::{
    ManagedConfigReconcileHint, SessionConfigClient, SessionData, SessionPeerClient,
    SessionRpcClient, SessionRpcService,
};
use crate::client_manager::{
    managed_config::{self, PersistedConfigSource},
    runtime_reconcile,
    storage::{StorageInner, WeakRefStorage},
};

async fn recv_latest_heartbeat(
    session_data: &std::sync::Weak<RwLock<SessionData>>,
    heartbeat_waiter: &mut broadcast::Receiver<()>,
) -> Option<HeartbeatRequest> {
    loop {
        match heartbeat_waiter.recv().await {
            Ok(()) => break,
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                tracing::warn!(
                    skipped,
                    "heartbeat reconcile worker lagged, waiting for latest request"
                );
            }
            Err(broadcast::error::RecvError::Closed) => {
                tracing::error!("Failed to receive heartbeat request: channel closed");
                return None;
            }
        }
    }

    // Drop any heartbeat backlog accumulated while the previous reconcile
    // round was doing DB/RPC IO. The newest heartbeat has the freshest
    // runtime instance list, which is all this task needs.
    loop {
        match heartbeat_waiter.try_recv() {
            Ok(()) => {}
            Err(broadcast::error::TryRecvError::Empty) => break,
            Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
            Err(broadcast::error::TryRecvError::Closed) => return None,
        }
    }

    // Notifications can be delayed by validation or publication IO. Read the
    // current heartbeat instead of replaying the snapshot taken before that IO.
    session_data.upgrade()?.read().await.req()
}

struct SessionClients {
    rpc: SessionRpcClient,
    config: SessionConfigClient,
    peer: SessionPeerClient,
}

pub(super) async fn reconcile_network_configs_on_heartbeat(
    session_data: std::sync::Weak<RwLock<SessionData>>,
    mut heartbeat_waiter: broadcast::Receiver<()>,
    storage: WeakRefStorage,
    rpc_client: SessionRpcClient,
    config_client: SessionConfigClient,
    peer_client: SessionPeerClient,
) {
    let mut clients = SessionClients {
        rpc: rpc_client,
        config: config_client,
        peer: peer_client,
    };
    let mut cache = ReconcileCache::default();
    loop {
        let Some(req) = recv_latest_heartbeat(&session_data, &mut heartbeat_waiter).await else {
            return;
        };
        let Some(storage) = storage.upgrade() else {
            tracing::error!("Failed to get storage");
            return;
        };

        let mut round =
            match prepare_reconcile_round(&session_data, &storage, &mut clients.rpc, req).await {
                RoundStatus::Ready(round) => round,
                RoundStatus::Skip => continue,
                RoundStatus::Stop => return,
            };
        cache.reset_if_runtime_config_cache_epoch_changed(round.runtime_config_cache_epoch);
        let running_metas =
            match sync_running_sources_for_round(&mut clients.rpc, &storage, &mut round).await {
                RoundStatus::Ready(running_metas) => running_metas,
                RoundStatus::Skip => continue,
                RoundStatus::Stop => return,
            };
        let context = ReconcileRoundContext {
            session_data: &session_data,
            round: &round,
        };
        match cleanup_direct_run_failures_for_round(&context).await {
            RoundStatus::Ready(()) => {}
            RoundStatus::Skip => continue,
            RoundStatus::Stop => return,
        }
        let mut mutation_fence = RuntimeMutationFence::default();

        let mut outcome = match &round.scope {
            ReconcileScope::Full => {
                let desired_web_inst_ids =
                    managed_config::desired_web_source_instance_ids(&round.local_configs);
                cache.runtime_configs.retain_desired(&desired_web_inst_ids);
                match cleanup_stale_web_source_instances(
                    &context,
                    &storage,
                    &mut clients.rpc,
                    running_metas.as_deref(),
                    &desired_web_inst_ids,
                    &mut cache,
                    &mut mutation_fence,
                )
                .await
                {
                    RoundStatus::Ready(outcome) => outcome,
                    RoundStatus::Skip => continue,
                    RoundStatus::Stop => return,
                }
            }
            ReconcileScope::Patch { .. } => {
                match cleanup_patch_deleted_instances(
                    &session_data,
                    &mut clients.rpc,
                    &round,
                    running_metas.as_deref(),
                    &round.delete_instance_ids,
                    &mut cache,
                    &mut mutation_fence,
                )
                .await
                {
                    RoundStatus::Ready(outcome) => outcome,
                    RoundStatus::Skip => continue,
                    RoundStatus::Stop => return,
                }
            }
        };

        outcome.merge(
            reconcile_desired_runtime_configs(
                &context,
                &mut clients,
                &mut cache,
                &mut mutation_fence,
            )
            .await,
        );

        if !outcome.has_failed {
            match &round.scope {
                ReconcileScope::Full => {
                    cache.last_desired_web_inst_ids = Some(
                        managed_config::desired_web_source_instance_ids(&round.local_configs),
                    );
                }
                ReconcileScope::Patch { dirty_instance_ids } => {
                    if let Some(last) = &mut cache.last_desired_web_inst_ids {
                        last.retain(|id| !dirty_instance_ids.contains(id));
                        last.extend(
                            round
                                .local_configs
                                .iter()
                                .map(|config| config.network_instance_id.clone()),
                        );
                    }
                }
            }
        }

        match mark_config_revision_applied_if_current(
            &session_data,
            &storage,
            &round,
            &outcome,
            &mutation_fence,
        )
        .await
        {
            RoundStatus::Ready(()) | RoundStatus::Skip => {}
            RoundStatus::Stop => return,
        }
    }
}

enum RoundStatus<T> {
    Ready(T),
    Skip,
    Stop,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConfigActionResult {
    Success,
    DeferredByClient,
    Failed,
    UnsupportedIpv6Preference,
    UnsupportedUplinkPolicy,
    UnsupportedExtendedConfig,
    StopRound,
}

#[derive(Default)]
struct ReconcileCache {
    runtime_config_cache_epoch: u64,
    cleaned_web_source_instances: bool,
    last_desired_web_inst_ids: Option<HashSet<String>>,
    runtime_configs: SessionRuntimeConfigCache,
}

impl ReconcileCache {
    fn reset_if_runtime_config_cache_epoch_changed(&mut self, current_epoch: u64) {
        if self.runtime_config_cache_epoch == current_epoch {
            return;
        }
        *self = Self {
            runtime_config_cache_epoch: current_epoch,
            ..Default::default()
        };
    }
}

#[derive(Default)]
struct SessionRuntimeConfigCache {
    entries: HashMap<String, NetworkConfig>,
}

impl SessionRuntimeConfigCache {
    fn plan(
        &self,
        inst_id: &str,
        desired_config: NetworkConfig,
        support_manual_routes_patch: bool,
        support_dns_config_patch: bool,
    ) -> anyhow::Result<Option<runtime_reconcile::RuntimeReconcileAction>> {
        let Some(observed_config) = self.entries.get(inst_id) else {
            return Ok(None);
        };

        runtime_reconcile::prepare_web_source_runtime_reconcile_from_current(
            observed_config,
            desired_config,
            support_manual_routes_patch,
            support_dns_config_patch,
        )
        .map(Some)
    }

    fn remember(&mut self, inst_id: &str, observed_config: NetworkConfig) {
        self.entries.insert(inst_id.to_string(), observed_config);
    }

    fn forget(&mut self, inst_id: &str) {
        self.entries.remove(inst_id);
    }

    fn forget_many<'a>(&mut self, inst_ids: impl IntoIterator<Item = &'a String>) {
        for inst_id in inst_ids {
            self.entries.remove(inst_id);
        }
    }

    fn retain_desired(&mut self, desired_web_inst_ids: &HashSet<String>) {
        self.entries
            .retain(|inst_id, _| desired_web_inst_ids.contains(inst_id));
    }
}

#[derive(Default)]
struct ReconcileOutcome {
    has_failed: bool,
    managed_revision_failed: bool,
    unsupported_ipv6_preference: bool,
    unsupported_uplink_policy: bool,
    unsupported_extended_config: bool,
    deferred_by_client: bool,
}

#[derive(Default)]
struct RuntimeMutationFence {
    started: bool,
}

impl ReconcileOutcome {
    fn record_failure(&mut self, managed_revision_failed: bool) {
        self.has_failed = true;
        self.managed_revision_failed |= managed_revision_failed;
    }

    fn merge(&mut self, other: Self) {
        self.has_failed |= other.has_failed;
        self.managed_revision_failed |= other.managed_revision_failed;
        self.unsupported_ipv6_preference |= other.unsupported_ipv6_preference;
        self.unsupported_uplink_policy |= other.unsupported_uplink_policy;
        self.unsupported_extended_config |= other.unsupported_extended_config;
        self.deferred_by_client |= other.deferred_by_client;
    }
}

struct ReconcileRound {
    req: HeartbeatRequest,
    machine_id: uuid::Uuid,
    user_id: i32,
    // Failed instances may still own a Core object and resources. Preserve the
    // actual presence snapshot for metadata/deletion; only desired-instance
    // restart planning treats those objects as not running.
    present_inst_ids: HashSet<String>,
    running_inst_ids: HashSet<String>,
    local_configs: Vec<crate::db::entity::user_running_network_configs::Model>,
    delete_instance_ids: HashSet<String>,
    target_config_revision: Option<String>,
    should_apply_runtime_revision: bool,
    scope: ReconcileScope,
    runtime_config_epoch: u64,
    runtime_config_cache_epoch: u64,
}

struct ReconcileRoundContext<'a> {
    session_data: &'a std::sync::Weak<RwLock<SessionData>>,
    round: &'a ReconcileRound,
}

fn client_runtime_paused(req: &HeartbeatRequest) -> bool {
    req.runtime_control
        .as_ref()
        .is_some_and(|control| control.paused)
}

async fn client_runtime_is_paused(
    session_data: &std::sync::Weak<RwLock<SessionData>>,
    round: &ReconcileRound,
) -> bool {
    if client_runtime_paused(&round.req) {
        return true;
    }
    let Some(session) = session_data.upgrade() else {
        return false;
    };
    let data = session.read().await;
    // A paused heartbeat can arrive while an older round is doing RPC/DB IO.
    // Do not dispatch another mutation from that stale runtime snapshot.
    SessionRpcService::runtime_heartbeat_is_current_locked(&data, &round.req)
        && data.req.as_ref().is_some_and(client_runtime_paused)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ReconcileScope {
    Full,
    Patch { dirty_instance_ids: HashSet<String> },
}

fn select_reconcile_scope(
    pending: Option<&ManagedConfigReconcileHint>,
    known_runtime_base_revision: Option<&str>,
    target_revision: Option<&str>,
) -> ReconcileScope {
    match pending {
        Some(ManagedConfigReconcileHint::Dirty {
            expected_revision,
            target_revision: dirty_target,
            instance_ids,
        }) if known_runtime_base_revision == Some(expected_revision.as_str())
            && target_revision == Some(dirty_target.as_str()) =>
        {
            ReconcileScope::Patch {
                dirty_instance_ids: instance_ids.clone(),
            }
        }
        _ => ReconcileScope::Full,
    }
}

async fn prepare_reconcile_round(
    session_data: &std::sync::Weak<RwLock<SessionData>>,
    storage: &StorageInner,
    rpc_client: &mut SessionRpcClient,
    req: HeartbeatRequest,
) -> RoundStatus<ReconcileRound> {
    let Some(machine_id) = req.machine_id.map(uuid::Uuid::from) else {
        tracing::warn!("Machine id is not set, ignore");
        return RoundStatus::Skip;
    };
    if !SessionRpcService::runtime_heartbeat_is_current(session_data, &req).await {
        tracing::debug!(?machine_id, "skip stale heartbeat reconcile request");
        return RoundStatus::Skip;
    }

    let Some(session) = session_data.upgrade() else {
        return RoundStatus::Stop;
    };
    let user_id = {
        let data = session.read().await;
        let Some(token) = data.storage_token.as_ref() else {
            return RoundStatus::Skip;
        };
        token.user_id
    };

    let (
        applied_config_revision,
        known_runtime_base_revision,
        pending_reconcile,
        runtime_config_epoch,
        runtime_config_cache_epoch,
        failed_instance_ids,
    ) = {
        let Some(data) = session_data.upgrade() else {
            return RoundStatus::Stop;
        };
        let data = data.read().await;
        let runtime = data.managed_runtime();
        (
            runtime.applied_config_revision.clone(),
            runtime.known_runtime_base_revision.clone(),
            runtime.pending_managed_config_reconcile.clone(),
            runtime.runtime_config_epoch,
            runtime.runtime_config_cache_epoch,
            SessionRpcService::failed_instance_ids_locked(&data),
        )
    };
    let target_config_revision =
        match read_managed_config_revision(storage, user_id, machine_id).await {
            RoundStatus::Ready(revision) => revision,
            RoundStatus::Skip => return RoundStatus::Skip,
            RoundStatus::Stop => return RoundStatus::Stop,
        };
    {
        let Some(data) = session_data.upgrade() else {
            return RoundStatus::Stop;
        };
        let data = data.read().await;
        if !data.runtime_config_is_ready(target_config_revision.as_deref()) {
            return RoundStatus::Skip;
        }
    }
    let should_apply_runtime_revision =
        target_config_revision.is_some() && target_config_revision != applied_config_revision;
    let mut scope = if should_apply_runtime_revision {
        select_reconcile_scope(
            pending_reconcile.as_ref(),
            known_runtime_base_revision.as_deref(),
            target_config_revision.as_deref(),
        )
    } else {
        ReconcileScope::Full
    };
    let present_inst_ids = match present_instance_ids_for_round(
        rpc_client,
        &req,
        user_id,
        machine_id,
        should_apply_runtime_revision,
    )
    .await
    {
        RoundStatus::Ready(ids) => ids,
        RoundStatus::Skip => return RoundStatus::Skip,
        RoundStatus::Stop => return RoundStatus::Stop,
    };
    let running_inst_ids = present_inst_ids
        .difference(&failed_instance_ids)
        .cloned()
        .collect();

    let (local_configs, delete_instance_ids) = match load_round_configs(
        storage, user_id, machine_id, &scope,
    )
    .await
    {
        Ok(Some(configs)) => configs,
        Ok(None) => {
            tracing::warn!(
                ?user_id,
                ?machine_id,
                "Managed config dirty instance is no longer a web-owned row; using Full reconcile"
            );
            scope = ReconcileScope::Full;
            match storage
                .db
                .list_network_configs((user_id, machine_id), ListNetworkProps::EnabledOnly)
                .await
            {
                Ok(configs) => (configs, HashSet::new()),
                Err(e) => {
                    tracing::error!("Failed to list network configs, error: {:?}", e);
                    return RoundStatus::Skip;
                }
            }
        }
        Err(e) => {
            tracing::error!("Failed to load managed config Patch rows, error: {:?}", e);
            return RoundStatus::Skip;
        }
    };

    RoundStatus::Ready(ReconcileRound {
        req,
        machine_id,
        user_id,
        present_inst_ids,
        running_inst_ids,
        local_configs,
        delete_instance_ids,
        target_config_revision,
        should_apply_runtime_revision,
        scope,
        runtime_config_epoch,
        runtime_config_cache_epoch,
    })
}

async fn update_direct_run_failures_if_current(
    session_data: &std::sync::Weak<RwLock<SessionData>>,
    round: &ReconcileRound,
    update: impl FnOnce(&mut SessionData) -> Option<std::sync::Arc<tokio::sync::Notify>>,
) -> RoundStatus<()> {
    let Some(data) = session_data.upgrade() else {
        return RoundStatus::Stop;
    };
    let notify = {
        let mut data = data.write().await;
        if !SessionRpcService::runtime_heartbeat_is_current_locked(&data, &round.req) {
            return RoundStatus::Skip;
        }
        if data.managed_runtime().runtime_config_epoch != round.runtime_config_epoch {
            return RoundStatus::Skip;
        }
        update(&mut data)
    };
    if let Some(notify) = notify {
        notify.notify_one();
    }
    RoundStatus::Ready(())
}

async fn cleanup_direct_run_failures_for_round(
    context: &ReconcileRoundContext<'_>,
) -> RoundStatus<()> {
    let desired_instance_ids =
        managed_config::desired_web_source_instance_ids(&context.round.local_configs);
    update_direct_run_failures_if_current(
        context.session_data,
        context.round,
        |data| match &context.round.scope {
            ReconcileScope::Full => {
                SessionRpcService::retain_direct_run_failures_locked(data, &desired_instance_ids)
            }
            ReconcileScope::Patch { .. } => SessionRpcService::remove_direct_run_failures_locked(
                data,
                &context.round.delete_instance_ids,
            ),
        },
    )
    .await
}

async fn read_managed_config_revision(
    storage: &StorageInner,
    user_id: i32,
    machine_id: uuid::Uuid,
) -> RoundStatus<Option<String>> {
    match storage
        .db
        .get_managed_config_revision((user_id, machine_id))
        .await
    {
        Ok(revision) => RoundStatus::Ready(revision),
        Err(e) => {
            tracing::error!("Failed to read managed config revision, error: {:?}", e);
            RoundStatus::Skip
        }
    }
}

async fn load_round_configs(
    storage: &StorageInner,
    user_id: i32,
    machine_id: uuid::Uuid,
    scope: &ReconcileScope,
) -> Result<
    Option<(
        Vec<crate::db::entity::user_running_network_configs::Model>,
        HashSet<String>,
    )>,
    sea_orm::DbErr,
> {
    let ReconcileScope::Patch { dirty_instance_ids } = scope else {
        return storage
            .db
            .list_network_configs((user_id, machine_id), ListNetworkProps::EnabledOnly)
            .await
            .map(|configs| Some((configs, HashSet::new())));
    };

    let mut instance_ids = dirty_instance_ids.iter().collect::<Vec<_>>();
    instance_ids.sort_unstable();
    let mut configs = Vec::with_capacity(instance_ids.len());
    let mut delete_instance_ids = HashSet::new();
    for instance_id in instance_ids {
        let config = storage
            .db
            .get_network_config((user_id, machine_id), instance_id)
            .await?;
        match config {
            Some(config)
                if !config.disabled
                    && PersistedConfigSource::from_db(&config.source)
                        == PersistedConfigSource::Web =>
            {
                configs.push(config);
            }
            None => {
                delete_instance_ids.insert(instance_id.clone());
            }
            Some(_) => return Ok(None),
        }
    }
    Ok(Some((configs, delete_instance_ids)))
}

async fn present_instance_ids_for_round(
    rpc_client: &mut SessionRpcClient,
    req: &HeartbeatRequest,
    user_id: i32,
    machine_id: uuid::Uuid,
    should_apply_runtime_revision: bool,
) -> RoundStatus<HashSet<String>> {
    // Cleanup must see every object returned by Core, including failed ones.
    // Healthy-running filtering happens only after preserving this snapshot.
    let ids = if !should_apply_runtime_revision {
        req.running_network_instances
            .iter()
            .chain(&req.failed_network_instances)
            .map(|x| x.to_string())
            .collect::<HashSet<_>>()
    } else {
        match rpc_client
            .list_network_instance(BaseController::default(), ListNetworkInstanceRequest {})
            .await
        {
            Ok(resp) => resp.inst_ids.iter().map(|x| x.to_string()).collect(),
            Err(error) => {
                tracing::warn!(
                    ?user_id,
                    ?machine_id,
                    ?error,
                    "Failed to refresh running instances for managed config revision"
                );
                return RoundStatus::Skip;
            }
        }
    };
    RoundStatus::Ready(ids)
}

async fn sync_running_sources_for_round(
    rpc_client: &mut SessionRpcClient,
    storage: &StorageInner,
    round: &mut ReconcileRound,
) -> RoundStatus<Option<Vec<NetworkMeta>>> {
    if !round.req.support_config_source {
        return RoundStatus::Ready(None);
    }

    let operation_started_at = std::time::Instant::now();
    let ret = if round.present_inst_ids.is_empty() {
        Ok(Vec::new())
    } else {
        rpc_client
            .list_network_instance_meta(
                BaseController::default(),
                ListNetworkInstanceMetaRequest {
                    inst_ids: managed_config::parse_instance_ids(
                        round.present_inst_ids.iter().cloned(),
                    ),
                },
            )
            .await
            .map(|resp| resp.metas)
    };

    match ret {
        Ok(metas) => {
            if let Err(e) = managed_config::sync_running_config_sources(
                &storage.db,
                round.user_id,
                round.machine_id,
                &round.local_configs,
                &metas,
            )
            .await
            {
                tracing::warn!(
                    user_id = ?round.user_id,
                    machine_id = ?round.machine_id,
                    %e,
                    "Failed to sync running network config sources"
                );
            } else if !metas.is_empty() && matches!(round.scope, ReconcileScope::Full) {
                round.local_configs = match storage
                    .db
                    .list_network_configs(
                        (round.user_id, round.machine_id),
                        ListNetworkProps::EnabledOnly,
                    )
                    .await
                {
                    Ok(configs) => configs,
                    Err(e) => {
                        tracing::error!(
                            "Failed to reload network configs after source sync, error: {:?}",
                            e
                        );
                        return RoundStatus::Skip;
                    }
                };
            }
            RoundStatus::Ready(Some(metas))
        }
        Err(e) => {
            tracing::warn!(
                user_id = ?round.user_id,
                %e,
                machine_id = ?round.machine_id,
                instance_ids = ?round.present_inst_ids,
                stage = "list_instance_metadata",
                elapsed_ms = operation_started_at.elapsed().as_millis(),
                "Failed to list running network instance metadata"
            );
            RoundStatus::Ready(None)
        }
    }
}

async fn cleanup_stale_web_source_instances(
    context: &ReconcileRoundContext<'_>,
    storage: &StorageInner,
    rpc_client: &mut SessionRpcClient,
    running_metas: Option<&[NetworkMeta]>,
    desired_web_inst_ids: &HashSet<String>,
    cache: &mut ReconcileCache,
    mutation_fence: &mut RuntimeMutationFence,
) -> RoundStatus<ReconcileOutcome> {
    let session_data = context.session_data;
    let round = context.round;
    let desired_changed = cache
        .last_desired_web_inst_ids
        .as_ref()
        .is_none_or(|last| last != desired_web_inst_ids);
    if cache.cleaned_web_source_instances && !desired_changed {
        return RoundStatus::Ready(ReconcileOutcome::default());
    }

    let db_web_inst_ids = match storage
        .db
        .list_network_configs((round.user_id, round.machine_id), ListNetworkProps::All)
        .await
    {
        Ok(configs) => managed_config::desired_web_source_instance_ids(&configs),
        Err(e) => {
            tracing::error!("Failed to list all network configs, error: {:?}", e);
            return RoundStatus::Skip;
        }
    };

    let running_web_inst_ids = managed_config::running_web_source_instance_ids(
        &round.present_inst_ids,
        &db_web_inst_ids,
        running_metas,
    );
    let should_delete_inst_ids = running_web_inst_ids
        .difference(desired_web_inst_ids)
        .cloned()
        .collect::<HashSet<_>>();
    let should_delete_ids =
        managed_config::parse_instance_ids(should_delete_inst_ids.iter().cloned());

    let mut outcome = ReconcileOutcome::default();
    if !should_delete_ids.is_empty() {
        if !begin_managed_runtime_mutation(session_data, round, mutation_fence).await {
            tracing::debug!(
                machine_id = ?round.machine_id,
                "skip stale cleanup because the managed runtime fence is no longer current"
            );
            return RoundStatus::Skip;
        }
        let operation_started_at = std::time::Instant::now();
        let ret = rpc_client
            .delete_network_instance(
                runtime_reconcile::managed_mutation_controller(),
                DeleteNetworkInstanceRequest {
                    inst_ids: should_delete_ids,
                },
            )
            .await;
        if let Err(error) = &ret {
            tracing::warn!(
                user_id = ?round.user_id,
                machine_id = ?round.machine_id,
                instance_ids = ?should_delete_inst_ids,
                stage = "cleanup_stale",
                elapsed_ms = operation_started_at.elapsed().as_millis(),
                error = %error,
                "Managed network operation failed; retry pending"
            );
        }
        tracing::info!(
            user_id = ?round.user_id,
            machine_id = ?round.machine_id,
            elapsed_ms = operation_started_at.elapsed().as_millis(),
            success = ret.is_ok(),
            "Clean stale web-source network instances on heartbeat: {:?}",
            ret
        );
        match ret {
            Err(_) => outcome.record_failure(true),
            Ok(response) => {
                let undeleted_instance_ids =
                    retained_requested_instance_ids(response, &should_delete_inst_ids);
                if undeleted_instance_ids.is_empty() {
                    cache.runtime_configs.forget_many(&should_delete_inst_ids);
                } else {
                    tracing::warn!(
                        user_id = ?round.user_id,
                        machine_id = ?round.machine_id,
                        instance_ids = ?undeleted_instance_ids,
                        "Stale managed instances were retained by the runtime"
                    );
                    outcome.record_failure(true);
                }
            }
        }
    }

    if !outcome.has_failed {
        cache.cleaned_web_source_instances = true;
        cache.last_desired_web_inst_ids = Some(desired_web_inst_ids.clone());
    }

    RoundStatus::Ready(outcome)
}

async fn cleanup_patch_deleted_instances(
    session_data: &std::sync::Weak<RwLock<SessionData>>,
    rpc_client: &mut SessionRpcClient,
    round: &ReconcileRound,
    running_metas: Option<&[NetworkMeta]>,
    delete_instance_ids: &HashSet<String>,
    cache: &mut ReconcileCache,
    mutation_fence: &mut RuntimeMutationFence,
) -> RoundStatus<ReconcileOutcome> {
    let running_web_instance_ids: HashSet<String> = match running_metas {
        Some(metas) => managed_config::running_web_source_instance_ids(
            &round.present_inst_ids,
            delete_instance_ids,
            Some(metas),
        )
        .intersection(delete_instance_ids)
        .cloned()
        .collect(),
        None => round
            .present_inst_ids
            .intersection(delete_instance_ids)
            .cloned()
            .collect(),
    };
    if running_web_instance_ids.is_empty() {
        cache
            .runtime_configs
            .forget_many(delete_instance_ids.iter());
        return RoundStatus::Ready(ReconcileOutcome::default());
    }
    if !begin_managed_runtime_mutation(session_data, round, mutation_fence).await {
        tracing::debug!(
            machine_id = ?round.machine_id,
            "skip managed config Patch cleanup because the runtime fence is no longer current"
        );
        return RoundStatus::Skip;
    }

    let operation_started_at = std::time::Instant::now();
    let ret = rpc_client
        .delete_network_instance(
            runtime_reconcile::managed_mutation_controller(),
            DeleteNetworkInstanceRequest {
                inst_ids: managed_config::parse_instance_ids(
                    running_web_instance_ids.iter().cloned(),
                ),
            },
        )
        .await;
    if let Err(error) = &ret {
        tracing::warn!(
            user_id = ?round.user_id,
            machine_id = ?round.machine_id,
            instance_ids = ?running_web_instance_ids,
            stage = "delete_managed",
            elapsed_ms = operation_started_at.elapsed().as_millis(),
            error = %format!("{error:#}"),
            "Managed network operation failed; retry pending"
        );
    }
    tracing::info!(
        user_id = ?round.user_id,
        machine_id = ?round.machine_id,
        elapsed_ms = operation_started_at.elapsed().as_millis(),
        success = ret.is_ok(),
        deleted_instance_ids = ?running_web_instance_ids,
        "Apply managed config Patch deletions at runtime: {:?}",
        ret
    );

    let mut outcome = ReconcileOutcome::default();
    match ret {
        Err(_) => outcome.record_failure(true),
        Ok(response) => {
            let undeleted_instance_ids =
                retained_requested_instance_ids(response, &running_web_instance_ids);
            if undeleted_instance_ids.is_empty() {
                cache
                    .runtime_configs
                    .forget_many(delete_instance_ids.iter());
            } else {
                tracing::warn!(
                    user_id = ?round.user_id,
                    machine_id = ?round.machine_id,
                    instance_ids = ?undeleted_instance_ids,
                    "Managed config Patch deletion was retained by the runtime"
                );
                outcome.record_failure(true);
            }
        }
    }
    RoundStatus::Ready(outcome)
}

async fn begin_managed_runtime_mutation(
    session_data: &std::sync::Weak<RwLock<SessionData>>,
    round: &ReconcileRound,
    mutation_fence: &mut RuntimeMutationFence,
) -> bool {
    let Some(_auth_guard) =
        SessionRpcService::runtime_authentication_guard(session_data, &round.req).await
    else {
        return false;
    };
    let Some(data) = session_data.upgrade() else {
        return false;
    };
    let data = data.write().await;
    if !SessionRpcService::runtime_heartbeat_is_current_locked(&data, &round.req)
        || !data.runtime_config_is_ready(round.target_config_revision.as_deref())
    {
        return false;
    }
    let managed_runtime = data.managed_runtime.clone();
    let mut runtime = managed_runtime
        .lock()
        .expect("managed runtime state lock poisoned");
    if runtime.runtime_config_epoch != round.runtime_config_epoch {
        return false;
    }
    if !mutation_fence.started {
        runtime.applied_config_revision = None;
        runtime.applied_config_revision_known = true;
        if matches!(round.scope, ReconcileScope::Full) {
            runtime.known_runtime_base_revision = None;
        }
        mutation_fence.started = true;
    }
    true
}

fn retained_requested_instance_ids(
    response: DeleteNetworkInstanceResponse,
    requested_instance_ids: &HashSet<String>,
) -> HashSet<String> {
    response
        .remain_inst_ids
        .into_iter()
        .map(|instance_id| uuid::Uuid::from(instance_id).to_string())
        .filter(|instance_id| requested_instance_ids.contains(instance_id))
        .collect()
}

fn should_reconcile_running_web_config(
    is_running: bool,
    source: PersistedConfigSource,
    round: &ReconcileRound,
) -> bool {
    is_running
        && source == PersistedConfigSource::Web
        // Legacy consoles update web configs without a revision. With no
        // revision to compare against, running web configs are checked
        // every round so unrevisioned changes still converge.
        && (round.should_apply_runtime_revision || round.target_config_revision.is_none())
}

async fn reconcile_desired_runtime_configs(
    context: &ReconcileRoundContext<'_>,
    clients: &mut SessionClients,
    cache: &mut ReconcileCache,
    mutation_fence: &mut RuntimeMutationFence,
) -> ReconcileOutcome {
    let session_data = context.session_data;
    let round = context.round;
    let mut outcome = ReconcileOutcome::default();

    // After stale web-owned instances are removed, start every enabled
    // config that the latest heartbeat did not report as running. When
    // a managed config revision is pending, also reconcile running
    // web-owned configs before reporting that revision as applied.
    for config in &round.local_configs {
        let source = PersistedConfigSource::from_db(&config.source);
        let is_running = round.running_inst_ids.contains(&config.network_instance_id);
        let should_reconcile_running_web_config =
            should_reconcile_running_web_config(is_running, source, round);
        if is_running && !should_reconcile_running_web_config {
            continue;
        }
        if client_runtime_is_paused(session_data, round).await {
            cache.runtime_configs.forget(&config.network_instance_id);
            outcome.deferred_by_client = true;
            continue;
        }

        let desired_config = match serde_json::from_str::<NetworkConfig>(&config.network_config) {
            Ok(cfg) => cfg,
            Err(e) => {
                tracing::error!(
                    user_id = ?round.user_id,
                    machine_id = ?round.machine_id,
                    instance_id = %config.network_instance_id,
                    "Failed to deserialize network config, skipping: {:?}",
                    e
                );
                if source == PersistedConfigSource::Web {
                    cache.runtime_configs.forget(&config.network_instance_id);
                }
                outcome.record_failure(source == PersistedConfigSource::Web);
                continue;
            }
        };

        let desired_config = config_for_core(desired_config, &round.req);
        let action_result = if should_reconcile_running_web_config {
            reconcile_running_web_config(
                context,
                clients,
                config,
                desired_config,
                &mut cache.runtime_configs,
                mutation_fence,
            )
            .await
        } else {
            if source == PersistedConfigSource::Web {
                cache.runtime_configs.forget(&config.network_instance_id);
            }
            let action_result = run_missing_network_config(
                session_data,
                &mut clients.rpc,
                round,
                config,
                desired_config.clone(),
                mutation_fence,
            )
            .await;
            if matches!(action_result, ConfigActionResult::Success)
                && source == PersistedConfigSource::Web
            {
                if let Err(e) = remember_web_runtime_config_after_run(
                    clients,
                    &config.network_instance_id,
                    &desired_config,
                    &mut cache.runtime_configs,
                    round.req.support_manual_routes_patch,
                    round.req.support_dns_config_patch == Some(true),
                )
                .await
                {
                    tracing::error!(
                        user_id = ?round.user_id,
                        machine_id = ?round.machine_id,
                        instance_id = %config.network_instance_id,
                        "Failed to cache runtime config after run: {:?}",
                        e
                    );
                    if client_runtime_is_paused(session_data, round).await {
                        ConfigActionResult::DeferredByClient
                    } else if e.is::<runtime_reconcile::UnsupportedExtendedConfig>() {
                        ConfigActionResult::UnsupportedExtendedConfig
                    } else if e.is::<runtime_reconcile::UnsupportedIpv6Preference>() {
                        ConfigActionResult::UnsupportedIpv6Preference
                    } else if e.is::<runtime_reconcile::UnsupportedUplinkPolicy>() {
                        ConfigActionResult::UnsupportedUplinkPolicy
                    } else {
                        ConfigActionResult::Failed
                    }
                } else {
                    action_result
                }
            } else {
                action_result
            }
        };

        match action_result {
            ConfigActionResult::Success => {}
            ConfigActionResult::DeferredByClient => {
                cache.runtime_configs.forget(&config.network_instance_id);
                outcome.deferred_by_client = true;
            }
            ConfigActionResult::Failed => {
                if source == PersistedConfigSource::Web {
                    cache.runtime_configs.forget(&config.network_instance_id);
                }
                outcome.record_failure(source == PersistedConfigSource::Web)
            }
            ConfigActionResult::UnsupportedIpv6Preference => {
                cache.runtime_configs.forget(&config.network_instance_id);
                outcome.unsupported_ipv6_preference = true;
                outcome.record_failure(true);
            }
            ConfigActionResult::UnsupportedUplinkPolicy => {
                cache.runtime_configs.forget(&config.network_instance_id);
                outcome.unsupported_uplink_policy = true;
                outcome.record_failure(true);
            }
            ConfigActionResult::UnsupportedExtendedConfig => {
                cache.runtime_configs.forget(&config.network_instance_id);
                outcome.unsupported_extended_config = true;
                outcome.record_failure(source == PersistedConfigSource::Web);
            }
            ConfigActionResult::StopRound => {
                if source == PersistedConfigSource::Web {
                    cache.runtime_configs.forget(&config.network_instance_id);
                }
                outcome.record_failure(source == PersistedConfigSource::Web);
                break;
            }
        }
    }

    outcome
}

// Only project the runtime copy. The stored Web config retains comments for
// the editor and for the first reconcile after a core upgrade.
fn config_for_core(mut config: NetworkConfig, heartbeat: &HeartbeatRequest) -> NetworkConfig {
    if !heartbeat.support_port_forward_comments {
        for forward in &mut config.port_forwards {
            forward.comment = None;
        }
    }
    config
}

async fn reconcile_running_web_config(
    context: &ReconcileRoundContext<'_>,
    clients: &mut SessionClients,
    config: &crate::db::entity::user_running_network_configs::Model,
    desired_config: NetworkConfig,
    runtime_config_cache: &mut SessionRuntimeConfigCache,
    mutation_fence: &mut RuntimeMutationFence,
) -> ConfigActionResult {
    let session_data = context.session_data;
    let round = context.round;
    if !SessionRpcService::runtime_heartbeat_is_current(session_data, &round.req).await {
        tracing::debug!(
            machine_id = ?round.machine_id,
            instance_id = %config.network_instance_id,
            "skip runtime reconcile because webhook session is no longer current"
        );
        return ConfigActionResult::StopRound;
    }
    if client_runtime_is_paused(session_data, round).await {
        return ConfigActionResult::DeferredByClient;
    }

    let operation_started_at = std::time::Instant::now();
    let ret = async {
        let action = match runtime_config_cache.plan(
            &config.network_instance_id,
            desired_config.clone(),
            round.req.support_manual_routes_patch,
            round.req.support_dns_config_patch == Some(true),
        )? {
            Some(action) => action,
            None => {
                runtime_reconcile::prepare_web_source_runtime_reconcile(
                    &mut clients.rpc,
                    &mut clients.config,
                    &mut clients.peer,
                    &config.network_instance_id,
                    desired_config.clone(),
                    true,
                    Some(round.req.easytier_version.as_str()),
                    &round.req,
                )
                .await?
            }
        };
        if !SessionRpcService::runtime_heartbeat_is_current(session_data, &round.req).await {
            anyhow::bail!("webhook session is no longer current before runtime reconcile apply");
        }
        if client_runtime_is_paused(session_data, round).await {
            return Ok::<bool, anyhow::Error>(false);
        }
        if !matches!(
            action,
            runtime_reconcile::RuntimeReconcileAction::Unchanged(_)
        ) && !begin_managed_runtime_mutation(session_data, round, mutation_fence).await
        {
            anyhow::bail!("managed runtime mutation fence is no longer current");
        }
        let observed_config = runtime_reconcile::apply_web_source_runtime_reconcile(
            &mut clients.rpc,
            &mut clients.config,
            &mut clients.peer,
            &config.network_instance_id,
            desired_config.clone(),
            action,
            &round.req,
        )
        .await?;
        runtime_config_cache.remember(&config.network_instance_id, observed_config);
        Ok::<bool, anyhow::Error>(true)
    }
    .await;
    if let Err(error) = &ret {
        tracing::warn!(
            user_id = ?round.user_id,
            machine_id = ?round.machine_id,
            instance_ids = ?config.network_instance_id,
            stage = "reconcile_running",
            error_code = runtime_reconcile::reconcile_error_code(Some(error)),
            elapsed_ms = operation_started_at.elapsed().as_millis(),
            error = %format!("{error:#}"),
            "Managed network operation failed; retry pending"
        );
    }
    tracing::info!(
        user_id = ?round.user_id,
        machine_id = ?round.machine_id,
        instance_id = %config.network_instance_id,
        elapsed_ms = operation_started_at.elapsed().as_millis(),
        success = ret.is_ok(),
        error_code = runtime_reconcile::reconcile_error_code(ret.as_ref().err()),
        "Reconcile running web-source network instance: {:?}",
        ret
    );

    if matches!(ret, Ok(true)) {
        ConfigActionResult::Success
    } else if matches!(ret, Ok(false))
        || ret.as_ref().is_err_and(|error| {
            error
                .downcast_ref::<easytier::proto::rpc_types::error::Error>()
                .is_some_and(runtime_reconcile::is_client_runtime_paused_error)
        })
        || client_runtime_is_paused(session_data, round).await
    {
        runtime_config_cache.forget(&config.network_instance_id);
        ConfigActionResult::DeferredByClient
    } else {
        runtime_config_cache.forget(&config.network_instance_id);
        if ret
            .as_ref()
            .is_err_and(|error| error.is::<runtime_reconcile::UnsupportedExtendedConfig>())
        {
            ConfigActionResult::UnsupportedExtendedConfig
        } else if ret
            .as_ref()
            .is_err_and(|error| error.is::<runtime_reconcile::UnsupportedIpv6Preference>())
        {
            ConfigActionResult::UnsupportedIpv6Preference
        } else if ret.is_err_and(|error| error.is::<runtime_reconcile::UnsupportedUplinkPolicy>()) {
            ConfigActionResult::UnsupportedUplinkPolicy
        } else {
            ConfigActionResult::Failed
        }
    }
}

async fn run_missing_network_config(
    session_data: &std::sync::Weak<RwLock<SessionData>>,
    rpc_client: &mut SessionRpcClient,
    round: &ReconcileRound,
    config: &crate::db::entity::user_running_network_configs::Model,
    desired_config: NetworkConfig,
    mutation_fence: &mut RuntimeMutationFence,
) -> ConfigActionResult {
    if !SessionRpcService::runtime_heartbeat_is_current(session_data, &round.req).await {
        tracing::debug!(
            machine_id = ?round.machine_id,
            instance_id = %config.network_instance_id,
            "skip run network instance because webhook session is no longer current"
        );
        return ConfigActionResult::StopRound;
    }
    if client_runtime_is_paused(session_data, round).await {
        return ConfigActionResult::DeferredByClient;
    }

    let source = PersistedConfigSource::from_db(&config.source);
    if runtime_reconcile::ensure_extended_config_supported(
        &desired_config,
        None,
        Some(&round.req.easytier_version),
    )
    .is_err()
    {
        return ConfigActionResult::UnsupportedExtendedConfig;
    }
    let uplink_capability =
        runtime_reconcile::ensure_manual_uplink_supported_before_run(rpc_client, &desired_config)
            .await;
    if !SessionRpcService::runtime_heartbeat_is_current(session_data, &round.req).await {
        return ConfigActionResult::StopRound;
    }
    if client_runtime_is_paused(session_data, round).await {
        return ConfigActionResult::DeferredByClient;
    }
    if uplink_capability.is_err() {
        return ConfigActionResult::UnsupportedUplinkPolicy;
    }
    if source == PersistedConfigSource::Web
        && !begin_managed_runtime_mutation(session_data, round, mutation_fence).await
    {
        tracing::debug!(
            machine_id = ?round.machine_id,
            instance_id = %config.network_instance_id,
            "skip run network instance because the managed runtime fence is no longer current"
        );
        return ConfigActionResult::StopRound;
    }

    let operation_started_at = std::time::Instant::now();
    let ret = rpc_client
        .run_network_instance(
            runtime_reconcile::managed_mutation_controller(),
            RunNetworkInstanceRequest {
                inst_id: Some(config.network_instance_id.clone().into()),
                config: Some(desired_config),
                overwrite: false,
                source: source.auto_run_rpc_source() as i32,
            },
        )
        .await;
    if let Err(error) = &ret {
        tracing::warn!(
            user_id = ?round.user_id,
            machine_id = ?round.machine_id,
            instance_ids = ?config.network_instance_id,
            stage = "start_instance",
            elapsed_ms = operation_started_at.elapsed().as_millis(),
            error = %format!("{error:#}"),
            "Managed network operation failed; retry pending"
        );
    }
    tracing::info!(
        user_id = ?round.user_id,
        machine_id = ?round.machine_id,
        instance_id = %config.network_instance_id,
        elapsed_ms = operation_started_at.elapsed().as_millis(),
        success = ret.is_ok(),
        error_code = ret.as_ref().err().map(runtime_reconcile::rpc_error_code).unwrap_or("none"),
        "Run network instance: {:?}",
        ret
    );

    let action_result = if ret.is_ok() {
        ConfigActionResult::Success
    } else if ret
        .as_ref()
        .is_err_and(runtime_reconcile::is_client_runtime_paused_error)
        || client_runtime_is_paused(session_data, round).await
    {
        ConfigActionResult::DeferredByClient
    } else {
        ConfigActionResult::Failed
    };
    if source == PersistedConfigSource::Web {
        record_direct_run_result(
            session_data,
            round,
            &config.network_instance_id,
            matches!(action_result, ConfigActionResult::Failed),
        )
        .await;
    }
    action_result
}

async fn record_direct_run_result(
    session_data: &std::sync::Weak<RwLock<SessionData>>,
    round: &ReconcileRound,
    instance_id: &str,
    failed: bool,
) {
    let _ = update_direct_run_failures_if_current(session_data, round, |data| {
        SessionRpcService::update_direct_run_failure_locked(data, instance_id, failed)
    })
    .await;
}

async fn remember_web_runtime_config_after_run(
    clients: &mut SessionClients,
    inst_id: &str,
    desired_config: &NetworkConfig,
    runtime_config_cache: &mut SessionRuntimeConfigCache,
    support_manual_routes_patch: bool,
    support_dns_config_patch: bool,
) -> anyhow::Result<()> {
    let observed_config = runtime_reconcile::get_runtime_config(
        &mut clients.config,
        &mut clients.peer,
        inst_id,
        support_manual_routes_patch,
    )
    .await?;
    remember_if_runtime_matches_desired(
        inst_id,
        desired_config,
        observed_config,
        runtime_config_cache,
        support_dns_config_patch,
    )
}

fn remember_if_runtime_matches_desired(
    inst_id: &str,
    desired_config: &NetworkConfig,
    observed_config: NetworkConfig,
    runtime_config_cache: &mut SessionRuntimeConfigCache,
    support_dns_config_patch: bool,
) -> anyhow::Result<()> {
    runtime_reconcile::ensure_runtime_config_converged(
        &observed_config,
        desired_config,
        false,
        support_dns_config_patch,
    )
    .context("runtime config still differs after managed run")?;
    runtime_config_cache.remember(inst_id, observed_config);
    Ok(())
}

async fn mark_config_revision_applied_if_current(
    session_data: &std::sync::Weak<RwLock<SessionData>>,
    storage: &StorageInner,
    round: &ReconcileRound,
    outcome: &ReconcileOutcome,
    mutation_fence: &RuntimeMutationFence,
) -> RoundStatus<()> {
    let Some(_auth_guard) =
        SessionRpcService::runtime_authentication_guard(session_data, &round.req).await
    else {
        return RoundStatus::Skip;
    };
    if let Some(session) = session_data.upgrade() {
        let data = session.read().await;
        if SessionRpcService::runtime_heartbeat_is_current_locked(&data, &round.req) {
            let mut runtime = data.managed_runtime();
            if runtime.runtime_config_epoch == round.runtime_config_epoch {
                runtime.last_reconciliation_error = outcome.has_failed.then(|| {
                    if outcome.unsupported_extended_config {
                        runtime_reconcile::UnsupportedExtendedConfig.to_string()
                    } else if outcome.unsupported_ipv6_preference {
                        runtime_reconcile::UnsupportedIpv6Preference.to_string()
                    } else if outcome.unsupported_uplink_policy {
                        runtime_reconcile::UnsupportedUplinkPolicy.to_string()
                    } else {
                        "One or more managed network operations failed; retry pending".to_owned()
                    }
                });
            }
        }
    }
    if outcome.managed_revision_failed
        || outcome.deferred_by_client
        || (!round.should_apply_runtime_revision && !mutation_fence.started)
    {
        return RoundStatus::Ready(());
    }

    let current_target_config_revision =
        match read_managed_config_revision(storage, round.user_id, round.machine_id).await {
            RoundStatus::Ready(revision) => revision,
            RoundStatus::Skip => return RoundStatus::Skip,
            RoundStatus::Stop => return RoundStatus::Stop,
        };
    if current_target_config_revision != round.target_config_revision {
        return RoundStatus::Ready(());
    }
    let Some(data) = session_data.upgrade() else {
        return RoundStatus::Stop;
    };
    let notify = {
        let mut data = data.write().await;
        if !SessionRpcService::runtime_heartbeat_is_current_locked(&data, &round.req)
            || !data.runtime_config_is_ready(round.target_config_revision.as_deref())
        {
            return RoundStatus::Ready(());
        }
        if !round.local_configs.is_empty()
            && (client_runtime_paused(&round.req)
                || data.req.as_ref().is_some_and(client_runtime_paused))
        {
            // Pause may have arrived after the final readback completed. Do
            // not commit a running revision against a now-suspended client.
            return RoundStatus::Ready(());
        }
        record_applied_config_revision(
            &mut data,
            Some(round.runtime_config_epoch),
            round.target_config_revision.clone(),
        )
    };
    if let Some(notify) = notify {
        notify.notify_one();
    }

    RoundStatus::Ready(())
}

fn record_applied_config_revision(
    data: &mut SessionData,
    expected_runtime_config_epoch: Option<u64>,
    revision: Option<String>,
) -> Option<std::sync::Arc<tokio::sync::Notify>> {
    let managed_runtime = data.managed_runtime.clone();
    let mut runtime = managed_runtime
        .lock()
        .expect("managed runtime state lock poisoned");
    if expected_runtime_config_epoch
        .is_some_and(|expected| runtime.runtime_config_epoch != expected)
    {
        return None;
    }
    let changed =
        !runtime.applied_config_revision_known || runtime.applied_config_revision != revision;
    if changed {
        tracing::info!(
            machine_id = ?data.req.as_ref().and_then(|req| req.machine_id),
            previous_revision = ?runtime.applied_config_revision,
            applied_revision = ?revision,
            "managed config revision applied"
        );
    }
    runtime.known_runtime_base_revision = revision.clone();
    runtime.applied_config_revision = revision;
    runtime.applied_config_revision_known = true;
    runtime.pending_managed_config_reconcile = None;
    drop(runtime);
    changed.then(|| SessionRpcService::mark_webhook_validation_state_changed_locked(data))
}

#[cfg(test)]
mod tests {
    use easytier::proto::api::manage::{NetworkingMethod, PortForwardConfig};

    use super::*;

    #[tokio::test]
    async fn local_pause_defers_runtime_revision_without_revoking_management_or_changing_desired() {
        use easytier::proto::web::RuntimeControl;

        let db = crate::db::Db::memory_db().await;
        let owner = db.auto_create_user("local-pause-owner").await.unwrap().id;
        let storage = crate::client_manager::storage::Storage::new(db.clone());
        let machine_id = uuid::Uuid::new_v4();
        let req = HeartbeatRequest {
            user_token: "local-pause-fixture-token".into(),
            machine_id: Some(machine_id.into()),
            ..Default::default()
        };
        assert!(!client_runtime_paused(&req));
        let client_url: url::Url = "ring://local-pause-fixture".parse().unwrap();
        let mut data = SessionData::new(
            storage.weak_ref(),
            client_url.clone(),
            None,
            std::sync::Arc::new(crate::FeatureFlags::default()),
            std::sync::Arc::new(crate::webhook::WebhookConfig::new(
                None, None, None, None, None,
            )),
        );
        let token = crate::client_manager::storage::StorageToken {
            token: req.user_token.clone(),
            client_url,
            machine_id,
            user_id: owner,
        };
        storage.update_session_client(token.clone(), 1, true, 0);
        data.storage_token = Some(token);
        data.req = Some(req.clone());
        data.auth_state = super::super::SessionAuthState::Authorized;
        {
            let mut runtime = data.managed_runtime();
            runtime.applied_config_revision = Some("applied-before-local-pause".into());
            runtime.applied_config_revision_known = true;
        }
        db.set_managed_config_revision((owner, machine_id), "current-controller-desired")
            .await
            .unwrap();
        let session = std::sync::Arc::new(RwLock::new(data));
        let weak = std::sync::Arc::downgrade(&session);
        let mut round = ReconcileRound {
            req,
            machine_id,
            user_id: owner,
            present_inst_ids: HashSet::new(),
            running_inst_ids: HashSet::new(),
            local_configs: Vec::new(),
            delete_instance_ids: HashSet::new(),
            target_config_revision: Some("current-controller-desired".into()),
            should_apply_runtime_revision: true,
            scope: ReconcileScope::Full,
            runtime_config_epoch: 0,
            runtime_config_cache_epoch: 0,
        };
        assert!(!client_runtime_is_paused(&weak, &round).await);
        // The next heartbeat must fence a round dispatched before the pause.
        session.write().await.req.as_mut().unwrap().runtime_control =
            Some(RuntimeControl { paused: true });
        assert!(client_runtime_is_paused(&weak, &round).await);
        let mut outcome = ReconcileOutcome::default();
        outcome.merge(ReconcileOutcome {
            deferred_by_client: true,
            ..Default::default()
        });
        assert!(!outcome.has_failed);
        let storage_inner = storage.weak_ref().upgrade().unwrap();
        assert!(matches!(
            mark_config_revision_applied_if_current(
                &weak,
                &storage_inner,
                &round,
                &outcome,
                &RuntimeMutationFence::default(),
            )
            .await,
            RoundStatus::Ready(())
        ));
        let data = session.read().await;
        assert!(data.auth_state.is_authorized());
        assert!(data.storage_token.is_some());
        assert_eq!(
            data.managed_runtime().applied_config_revision.as_deref(),
            Some("applied-before-local-pause")
        );
        assert!(data.managed_runtime().last_reconciliation_error.is_none());
        drop(data);
        assert_eq!(
            db.get_managed_config_revision((owner, machine_id))
                .await
                .unwrap()
                .as_deref(),
            Some("current-controller-desired")
        );
        // Conversely, an older paused round waits for a fresh active heartbeat.
        round.req.runtime_control = Some(RuntimeControl { paused: true });
        session.write().await.req.as_mut().unwrap().runtime_control =
            Some(RuntimeControl { paused: false });
        assert!(client_runtime_is_paused(&weak, &round).await);
    }

    #[tokio::test]
    async fn credential_mutation_fences_old_runtime_rounds_before_session_stop() {
        for rotate in [false, true] {
            let db = crate::db::Db::memory_db().await;
            let owner = db.auto_create_user("runtime-owner").await.unwrap().id;
            let machine_id = uuid::Uuid::new_v4();
            let issued = db
                .create_device_access_token(owner, "device", None, None)
                .await
                .unwrap();
            let identity = db
                .authenticate_device_access_token(
                    &issued.token,
                    crate::db::DeviceHeartbeatRecord {
                        user_id: owner,
                        machine_id,
                        hostname: "device".into(),
                        easytier_version: "2.7".into(),
                        device_os: "{}".into(),
                        client_url: String::new(),
                    },
                )
                .await
                .unwrap()
                .unwrap();
            let storage = crate::client_manager::storage::Storage::new(db.clone());
            let req = HeartbeatRequest {
                user_token: issued.token.clone(),
                machine_id: Some(machine_id.into()),
                ..Default::default()
            };
            let client_url: url::Url = "udp://127.0.0.1:10000".parse().unwrap();
            let mut data = SessionData::new(
                storage.weak_ref(),
                client_url.clone(),
                None,
                std::sync::Arc::new(crate::FeatureFlags::default()),
                std::sync::Arc::new(
                    crate::webhook::WebhookConfig::new(None, None, None, None, None).with_handler(
                        std::sync::Arc::new(crate::central_network::device_auth::DeviceAuth::new(
                            db.clone(),
                            false,
                        )),
                    ),
                ),
            );
            let token = crate::client_manager::storage::StorageToken {
                token: issued.token.clone(),
                client_url,
                machine_id,
                user_id: owner,
            };
            storage.update_session_client(token.clone(), 1, true, 0);
            data.storage_token = Some(token);
            data.req = Some(req.clone());
            data.device_token_identity = Some(identity);
            data.auth_state = super::super::SessionAuthState::Authorized;
            data.managed_runtime().applied_config_revision = Some("old-applied".into());
            let session = std::sync::Arc::new(RwLock::new(data));
            let weak = std::sync::Arc::downgrade(&session);
            db.set_managed_config_revision((owner, machine_id), "new-target")
                .await
                .unwrap();
            let round = ReconcileRound {
                req,
                machine_id,
                user_id: owner,
                present_inst_ids: HashSet::new(),
                running_inst_ids: HashSet::new(),
                local_configs: Vec::new(),
                delete_instance_ids: HashSet::new(),
                target_config_revision: Some("new-target".into()),
                should_apply_runtime_revision: true,
                scope: ReconcileScope::Full,
                runtime_config_epoch: 0,
                runtime_config_cache_epoch: 0,
            };
            if rotate {
                db.rotate_device_access_token(owner, &issued.info.id)
                    .await
                    .unwrap()
                    .unwrap();
            } else {
                db.revoke_device_access_token(owner, &issued.info.id)
                    .await
                    .unwrap()
                    .unwrap();
            }
            // Deliberately leave the cached session authorized to reproduce the
            // interval between DB commit and stopping its management transport.
            let mut fence = RuntimeMutationFence::default();
            assert!(!begin_managed_runtime_mutation(&weak, &round, &mut fence).await);
            assert!(matches!(
                mark_config_revision_applied_if_current(
                    &weak,
                    &storage.weak_ref().upgrade().unwrap(),
                    &round,
                    &ReconcileOutcome::default(),
                    &fence
                )
                .await,
                RoundStatus::Skip
            ));
            let data = session.read().await;
            assert_eq!(
                data.managed_runtime().applied_config_revision.as_deref(),
                Some("old-applied")
            );
            assert!(data.managed_runtime().last_reconciliation_error.is_none());
        }
    }

    fn config_with_port_forwards(port_forwards: Vec<PortForwardConfig>) -> NetworkConfig {
        NetworkConfig {
            instance_id: Some("11111111-1111-1111-1111-111111111111".to_string()),
            dhcp: Some(true),
            network_name: Some("managed".to_string()),
            network_secret: Some("secret".to_string()),
            networking_method: Some(NetworkingMethod::Manual as i32),
            port_forwards,
            ..Default::default()
        }
    }

    fn port_forward(bind_port: u32, dst_port: u32) -> PortForwardConfig {
        PortForwardConfig {
            comment: None,
            bind_ip: "127.0.0.1".to_string(),
            bind_port,
            dst_ip: "10.144.0.1".to_string(),
            dst_port,
            proto: "tcp".to_string(),
        }
    }

    #[tokio::test]
    async fn full_and_patch_deletes_cleanup_direct_run_failures() {
        let storage =
            crate::client_manager::storage::Storage::new(crate::db::Db::memory_db().await);
        let mut data = SessionData::new(
            storage.weak_ref(),
            url::Url::parse("http://127.0.0.1").unwrap(),
            None,
            std::sync::Arc::new(crate::FeatureFlags::default()),
            std::sync::Arc::new(crate::webhook::WebhookConfig::new(
                None, None, None, None, None,
            )),
        );
        let retained = uuid::Uuid::new_v4().to_string();
        let removed_by_full = uuid::Uuid::new_v4().to_string();
        let removed_by_patch = uuid::Uuid::new_v4().to_string();
        data.direct_run_failed_instance_ids =
            HashSet::from([retained.clone(), removed_by_full, removed_by_patch.clone()]);

        SessionRpcService::retain_direct_run_failures_locked(
            &mut data,
            &HashSet::from([retained.clone(), removed_by_patch.clone()]),
        );
        assert_eq!(
            data.direct_run_failed_instance_ids,
            HashSet::from([retained.clone(), removed_by_patch.clone()])
        );

        SessionRpcService::remove_direct_run_failures_locked(
            &mut data,
            &HashSet::from([removed_by_patch]),
        );
        assert_eq!(
            data.direct_run_failed_instance_ids,
            HashSet::from([retained])
        );
    }

    #[tokio::test]
    async fn managed_revision_read_failure_retries_on_a_later_round() {
        let storage =
            crate::client_manager::storage::Storage::new(crate::db::Db::memory_db().await);
        let user_id = storage.db().auto_create_user("token").await.unwrap().id;
        let machine_id = uuid::Uuid::new_v4();
        let pool = storage.db().inner();
        sqlx::query("DROP TABLE managed_config_revisions")
            .execute(&pool)
            .await
            .unwrap();
        let storage_inner = storage.weak_ref().upgrade().unwrap();

        assert!(matches!(
            read_managed_config_revision(&storage_inner, user_id, machine_id).await,
            RoundStatus::Skip
        ));

        sqlx::query(
            r#"
            CREATE TABLE managed_config_revisions (
                id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL,
                user_id INTEGER NOT NULL,
                device_id TEXT NOT NULL,
                config_revision TEXT NOT NULL,
                create_time TEXT NOT NULL,
                update_time TEXT NOT NULL,
                CONSTRAINT fk_managed_config_revisions_user_id_to_users_id
                    FOREIGN KEY (user_id) REFERENCES users(id)
                    ON DELETE CASCADE
                    ON UPDATE CASCADE
            )
            "#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE UNIQUE INDEX idx_managed_config_revisions_scope \
             ON managed_config_revisions(user_id, device_id)",
        )
        .execute(&pool)
        .await
        .unwrap();
        storage
            .db()
            .set_managed_config_revision((user_id, machine_id), "rev-recovered")
            .await
            .unwrap();

        assert!(matches!(
            read_managed_config_revision(&storage_inner, user_id, machine_id).await,
            RoundStatus::Ready(Some(revision)) if revision == "rev-recovered"
        ));
    }

    #[tokio::test]
    async fn newly_applied_revision_wakes_webhook_validation() {
        let storage =
            crate::client_manager::storage::Storage::new(crate::db::Db::memory_db().await);
        let mut data = SessionData::new(
            storage.weak_ref(),
            url::Url::parse("http://127.0.0.1").unwrap(),
            None,
            std::sync::Arc::new(crate::FeatureFlags::default()),
            std::sync::Arc::new(crate::webhook::WebhookConfig::new(
                None, None, None, None, None,
            )),
        );
        data.managed_runtime().pending_managed_config_reconcile =
            Some(ManagedConfigReconcileHint::Dirty {
                expected_revision: "rev-a".to_string(),
                target_revision: "rev-b".to_string(),
                instance_ids: HashSet::from(["managed".to_string()]),
            });

        let notify =
            record_applied_config_revision(&mut data, None, Some("rev-applied".to_string()))
                .expect("new applied revision should wake validation");
        {
            let runtime = data.managed_runtime();
            assert_eq!(
                runtime.applied_config_revision.as_deref(),
                Some("rev-applied")
            );
            assert!(runtime.applied_config_revision_known);
            assert_eq!(
                runtime.known_runtime_base_revision.as_deref(),
                Some("rev-applied")
            );
            assert_eq!(runtime.pending_managed_config_reconcile, None);
        }
        assert!(data.webhook_validation_dirty);
        assert_eq!(data.webhook_validation_change_epoch, 1);

        notify.notify_one();
        tokio::time::timeout(std::time::Duration::from_millis(100), notify.notified())
            .await
            .expect("validation worker was not notified");
    }

    #[tokio::test]
    async fn unchanged_applied_revision_does_not_add_validation_work() {
        let storage =
            crate::client_manager::storage::Storage::new(crate::db::Db::memory_db().await);
        let mut data = SessionData::new(
            storage.weak_ref(),
            url::Url::parse("http://127.0.0.1").unwrap(),
            None,
            std::sync::Arc::new(crate::FeatureFlags::default()),
            std::sync::Arc::new(crate::webhook::WebhookConfig::new(
                None, None, None, None, None,
            )),
        );
        {
            let mut runtime = data.managed_runtime();
            runtime.applied_config_revision = Some("rev-applied".to_string());
            runtime.applied_config_revision_known = true;
        }

        assert!(
            record_applied_config_revision(&mut data, None, Some("rev-applied".to_string()))
                .is_none()
        );
        assert_eq!(
            data.managed_runtime()
                .known_runtime_base_revision
                .as_deref(),
            Some("rev-applied")
        );
        assert!(!data.webhook_validation_dirty);
    }

    #[tokio::test]
    async fn stale_round_cannot_record_applied_revision() {
        let storage =
            crate::client_manager::storage::Storage::new(crate::db::Db::memory_db().await);
        let mut data = SessionData::new(
            storage.weak_ref(),
            url::Url::parse("http://127.0.0.1").unwrap(),
            None,
            std::sync::Arc::new(crate::FeatureFlags::default()),
            std::sync::Arc::new(crate::webhook::WebhookConfig::new(
                None, None, None, None, None,
            )),
        );
        {
            let mut runtime = data.managed_runtime();
            runtime.applied_config_revision = Some("rev-a".to_string());
            runtime.applied_config_revision_known = true;
            runtime.runtime_config_epoch = 2;
        }

        assert!(
            record_applied_config_revision(&mut data, Some(1), Some("rev-b".to_string())).is_none()
        );
        let runtime = data.managed_runtime();
        assert_eq!(runtime.applied_config_revision.as_deref(), Some("rev-a"));
        assert_eq!(runtime.runtime_config_epoch, 2);
    }

    #[test]
    fn patch_delete_requires_runtime_to_remove_every_requested_instance() {
        let deleted_id = uuid::Uuid::new_v4();
        let requested = HashSet::from([deleted_id.to_string()]);

        assert_eq!(
            retained_requested_instance_ids(
                DeleteNetworkInstanceResponse {
                    remain_inst_ids: vec![deleted_id.into()],
                },
                &requested,
            ),
            requested
        );
        assert!(
            retained_requested_instance_ids(
                DeleteNetworkInstanceResponse {
                    remain_inst_ids: Vec::new(),
                },
                &requested,
            )
            .is_empty()
        );
    }

    #[tokio::test]
    async fn managed_runtime_mutation_preserves_base_only_for_patch_scope() {
        let machine_id = uuid::Uuid::new_v4();
        let req = HeartbeatRequest {
            user_token: "token".to_string(),
            machine_id: Some(machine_id.into()),
            ..Default::default()
        };
        let storage =
            crate::client_manager::storage::Storage::new(crate::db::Db::memory_db().await);
        let client_url = url::Url::parse("http://127.0.0.1").unwrap();
        let mut data = SessionData::new(
            storage.weak_ref(),
            client_url.clone(),
            None,
            std::sync::Arc::new(crate::FeatureFlags::default()),
            std::sync::Arc::new(crate::webhook::WebhookConfig::new(
                None, None, None, None, None,
            )),
        );
        let storage_token = crate::client_manager::storage::StorageToken {
            token: req.user_token.clone(),
            client_url,
            machine_id,
            user_id: 7,
        };
        storage.update_session_client(storage_token.clone(), 1, true, 0);
        data.storage_token = Some(storage_token);
        data.req = Some(req.clone());
        data.auth_state = super::super::SessionAuthState::Authorized;
        {
            let mut runtime = data.managed_runtime();
            runtime.applied_config_revision = Some("rev-a".to_string());
            runtime.known_runtime_base_revision = Some("rev-a".to_string());
            runtime.pending_managed_config_reconcile = Some(ManagedConfigReconcileHint::Dirty {
                expected_revision: "rev-a".to_string(),
                target_revision: "rev-b".to_string(),
                instance_ids: HashSet::from(["managed".to_string()]),
            });
            runtime.runtime_config_epoch = 11;
        }
        let session_data = std::sync::Arc::new(RwLock::new(data));
        let mut round = ReconcileRound {
            req,
            machine_id,
            user_id: 7,
            present_inst_ids: HashSet::new(),
            running_inst_ids: HashSet::new(),
            local_configs: Vec::new(),
            delete_instance_ids: HashSet::new(),
            target_config_revision: Some("rev-b".to_string()),
            should_apply_runtime_revision: true,
            scope: ReconcileScope::Patch {
                dirty_instance_ids: HashSet::from(["managed".to_string()]),
            },
            runtime_config_epoch: 11,
            runtime_config_cache_epoch: 0,
        };
        let mut mutation_fence = RuntimeMutationFence::default();

        assert!(
            begin_managed_runtime_mutation(
                &std::sync::Arc::downgrade(&session_data),
                &round,
                &mut mutation_fence,
            )
            .await
        );

        {
            let data = session_data.read().await;
            let runtime = data.managed_runtime();
            assert!(mutation_fence.started);
            assert_eq!(runtime.applied_config_revision, None);
            assert!(runtime.applied_config_revision_known);
            assert_eq!(
                runtime.known_runtime_base_revision.as_deref(),
                Some("rev-a")
            );
            assert_eq!(
                runtime.pending_managed_config_reconcile,
                Some(ManagedConfigReconcileHint::Dirty {
                    expected_revision: "rev-a".to_string(),
                    target_revision: "rev-b".to_string(),
                    instance_ids: HashSet::from(["managed".to_string()]),
                })
            );
            assert_eq!(runtime.runtime_config_epoch, 11);
            assert_eq!(
                select_reconcile_scope(
                    runtime.pending_managed_config_reconcile.as_ref(),
                    runtime.known_runtime_base_revision.as_deref(),
                    Some("rev-b"),
                ),
                ReconcileScope::Patch {
                    dirty_instance_ids: HashSet::from(["managed".to_string()]),
                }
            );
        }

        {
            let data = session_data.write().await;
            data.managed_runtime().applied_config_revision = Some("rev-a".to_string());
        }
        round.scope = ReconcileScope::Full;
        let mut mutation_fence = RuntimeMutationFence::default();
        assert!(
            begin_managed_runtime_mutation(
                &std::sync::Arc::downgrade(&session_data),
                &round,
                &mut mutation_fence,
            )
            .await
        );

        {
            let data = session_data.read().await;
            let runtime = data.managed_runtime();
            assert_eq!(runtime.applied_config_revision, None);
            assert!(runtime.applied_config_revision_known);
            assert_eq!(runtime.known_runtime_base_revision, None);
        }
    }

    #[test]
    fn dirty_hint_without_known_runtime_base_uses_full_reconcile() {
        assert_eq!(
            select_reconcile_scope(
                Some(&ManagedConfigReconcileHint::Dirty {
                    expected_revision: "rev-a".to_string(),
                    target_revision: "rev-b".to_string(),
                    instance_ids: HashSet::from(["upsert".to_string(), "delete".to_string(),]),
                }),
                None,
                Some("rev-b"),
            ),
            ReconcileScope::Full
        );
    }

    #[test]
    fn matching_known_runtime_base_and_target_select_dirty_instances() {
        assert_eq!(
            select_reconcile_scope(
                Some(&ManagedConfigReconcileHint::Dirty {
                    expected_revision: "rev-a".to_string(),
                    target_revision: "rev-b".to_string(),
                    instance_ids: HashSet::from(["upsert".to_string(), "delete".to_string(),]),
                }),
                Some("rev-a"),
                Some("rev-b"),
            ),
            ReconcileScope::Patch {
                dirty_instance_ids: HashSet::from(["upsert".to_string(), "delete".to_string()]),
            }
        );
    }

    #[test]
    fn mismatched_known_runtime_base_uses_full_reconcile() {
        let hint = ManagedConfigReconcileHint::Dirty {
            expected_revision: "rev-b".to_string(),
            target_revision: "rev-c".to_string(),
            instance_ids: HashSet::from(["managed".to_string()]),
        };

        assert_eq!(
            select_reconcile_scope(Some(&hint), Some("rev-a"), Some("rev-c")),
            ReconcileScope::Full
        );
    }

    #[test]
    fn missing_or_full_hint_uses_full_reconcile() {
        assert_eq!(
            select_reconcile_scope(
                Some(&ManagedConfigReconcileHint::Full),
                Some("rev-a"),
                Some("rev-b"),
            ),
            ReconcileScope::Full
        );
        assert_eq!(
            select_reconcile_scope(None, Some("rev-a"), Some("rev-b")),
            ReconcileScope::Full
        );
    }

    #[test]
    fn dirty_hint_for_older_target_uses_full_reconcile() {
        let hint = ManagedConfigReconcileHint::Dirty {
            expected_revision: "rev-0".to_string(),
            target_revision: "rev-a".to_string(),
            instance_ids: HashSet::from(["managed".to_string()]),
        };

        assert_eq!(
            select_reconcile_scope(Some(&hint), Some("rev-0"), Some("rev-b")),
            ReconcileScope::Full
        );
    }

    #[test]
    fn managed_revision_change_preserves_runtime_config_cache() {
        let mut cache = ReconcileCache::default();
        cache.runtime_configs.remember(
            "managed",
            config_with_port_forwards(vec![port_forward(23000, 5174)]),
        );

        cache.reset_if_runtime_config_cache_epoch_changed(0);

        assert!(cache.runtime_configs.entries.contains_key("managed"));
    }

    #[test]
    fn direct_runtime_mutation_invalidates_runtime_config_cache() {
        let mut cache = ReconcileCache::default();
        cache.runtime_configs.remember(
            "managed",
            config_with_port_forwards(vec![port_forward(23000, 5174)]),
        );

        cache.reset_if_runtime_config_cache_epoch_changed(1);

        assert!(!cache.runtime_configs.entries.contains_key("managed"));
        assert_eq!(cache.runtime_config_cache_epoch, 1);
    }

    #[tokio::test]
    async fn patch_scope_reads_latest_persisted_state_for_dirty_instances() {
        let storage =
            crate::client_manager::storage::Storage::new(crate::db::Db::memory_db().await);
        let user_id = storage.db().auto_create_user("token").await.unwrap().id;
        let machine_id = uuid::Uuid::new_v4();
        let persisted_id = uuid::Uuid::new_v4();
        let missing_id = uuid::Uuid::new_v4();
        crate::client_manager::managed_config::reconcile_web_source_configs(
            &storage,
            user_id,
            machine_id,
            vec![crate::webhook::ManagedNetworkConfig {
                instance_id: persisted_id.to_string(),
                network_config: serde_json::to_value(config_with_port_forwards(Vec::new()))
                    .unwrap(),
            }],
            Some("rev-1"),
            crate::client_manager::managed_config::ExpectedConfigRevision::Any,
        )
        .await
        .unwrap();
        let scope = ReconcileScope::Patch {
            dirty_instance_ids: HashSet::from([persisted_id.to_string(), missing_id.to_string()]),
        };

        let storage_inner = storage.weak_ref().upgrade().unwrap();
        let (configs, deleted) = load_round_configs(&storage_inner, user_id, machine_id, &scope)
            .await
            .unwrap()
            .unwrap();

        assert_eq!(configs.len(), 1);
        assert_eq!(configs[0].network_instance_id, persisted_id.to_string());
        assert_eq!(deleted, HashSet::from([missing_id.to_string()]));

        crate::client_manager::managed_config::patch_web_source_configs(
            &storage,
            user_id,
            machine_id,
            Vec::new(),
            vec![persisted_id],
            "rev-2",
            "rev-1",
        )
        .await
        .unwrap();

        let (configs, deleted) = load_round_configs(&storage_inner, user_id, machine_id, &scope)
            .await
            .unwrap()
            .unwrap();

        assert!(configs.is_empty());
        assert_eq!(
            deleted,
            HashSet::from([persisted_id.to_string(), missing_id.to_string()])
        );
    }

    #[test]
    fn session_runtime_config_cache_misses_unknown_instance() {
        let cache = SessionRuntimeConfigCache::default();
        let action = cache
            .plan(
                "missing",
                config_with_port_forwards(Vec::new()),
                false,
                true,
            )
            .expect("prepare action");

        assert!(action.is_none());
    }

    #[test]
    fn legacy_port_forward_readback_converges_until_core_upgrade() {
        let observed = config_with_port_forwards(vec![port_forward(8000, 80)]);
        let mut saved = observed.clone();
        saved.port_forwards[0].comment = Some("Admin".into());
        let mut cache = SessionRuntimeConfigCache::default();
        let legacy = config_for_core(saved.clone(), &HeartbeatRequest::default());
        remember_if_runtime_matches_desired("managed", &legacy, observed, &mut cache, true)
            .unwrap();
        assert!(matches!(
            cache.plan("managed", legacy, true, true).unwrap(),
            Some(runtime_reconcile::RuntimeReconcileAction::Unchanged(_))
        ));
        let upgraded = config_for_core(
            saved,
            &HeartbeatRequest {
                support_port_forward_comments: true,
                ..Default::default()
            },
        );
        assert!(matches!(
            cache.plan("managed", upgraded, true, true).unwrap(),
            Some(runtime_reconcile::RuntimeReconcileAction::Patch(_))
        ));
    }

    #[test]
    fn dns_cache_uses_current_capability_without_losing_pending_config() {
        let current = config_with_port_forwards(Vec::new());
        let mut desired = current.clone();
        desired.dns = Some(easytier::proto::core_config::DnsConfigRaw {
            domain: Some("pending.test".to_owned()),
            ..Default::default()
        });
        let mut cache = SessionRuntimeConfigCache::default();
        remember_if_runtime_matches_desired("managed", &desired, current, &mut cache, false)
            .unwrap();
        for supported in [false, true, false] {
            let action = cache
                .plan("managed", desired.clone(), true, supported)
                .unwrap()
                .unwrap();
            match action {
                runtime_reconcile::RuntimeReconcileAction::Unchanged(observed) => {
                    assert!(!supported);
                    assert!(observed.dns.is_none());
                }
                runtime_reconcile::RuntimeReconcileAction::Patch(patch) => {
                    assert!(supported);
                    assert_eq!(
                        patch.dns.unwrap().domain,
                        desired.dns.as_ref().unwrap().domain
                    );
                }
                runtime_reconcile::RuntimeReconcileAction::Run { .. } => {
                    panic!("DNS-only changes must not recreate the instance");
                }
            }
        }
        assert!(cache.entries["managed"].dns.is_none());
    }

    #[test]
    fn session_runtime_config_cache_uses_current_heartbeat_route_support() {
        let automatic = config_with_port_forwards(Vec::new());
        let mut manual = automatic.clone();
        manual.enable_manual_routes = Some(true);
        let mut cache = SessionRuntimeConfigCache::default();
        cache.remember("managed", automatic);
        for supported in [false, true, false] {
            let heartbeat = HeartbeatRequest {
                support_manual_routes_patch: supported,
                ..Default::default()
            };
            let action = cache
                .plan(
                    "managed",
                    manual.clone(),
                    heartbeat.support_manual_routes_patch,
                    true,
                )
                .unwrap()
                .unwrap();
            assert_eq!(
                matches!(action, runtime_reconcile::RuntimeReconcileAction::Patch(_)),
                supported
            );
            assert_eq!(
                matches!(
                    action,
                    runtime_reconcile::RuntimeReconcileAction::Run { .. }
                ),
                !supported
            );
        }
    }

    #[test]
    fn session_runtime_config_cache_skips_matching_observed_config() {
        let mut cache = SessionRuntimeConfigCache::default();
        let config = config_with_port_forwards(vec![port_forward(23000, 5174)]);

        cache.remember("managed", config.clone());
        let action = cache
            .plan("managed", config, false, true)
            .expect("prepare action")
            .expect("cached action");

        assert!(matches!(
            action,
            runtime_reconcile::RuntimeReconcileAction::Unchanged(_)
        ));
    }

    #[test]
    fn cache_preserves_ignored_runtime_hostname_for_later_explicit_clear() {
        let mut cache = SessionRuntimeConfigCache::default();
        let mut observed = config_with_port_forwards(Vec::new());
        observed.hostname = Some("runtime-host".to_string());
        cache.remember("managed", observed);

        let unmanaged_desired = config_with_port_forwards(Vec::new());
        let action = cache
            .plan("managed", unmanaged_desired, false, true)
            .expect("prepare unmanaged hostname action")
            .expect("cached action");
        let runtime_reconcile::RuntimeReconcileAction::Unchanged(observed) = action else {
            panic!("unmanaged hostname should preserve the observed config");
        };
        assert_eq!(observed.hostname.as_deref(), Some("runtime-host"));
        cache.remember("managed", *observed);

        let mut explicit_clear = config_with_port_forwards(Vec::new());
        explicit_clear.hostname = Some(String::new());
        let action = cache
            .plan("managed", explicit_clear, false, true)
            .expect("prepare explicit clear action")
            .expect("cached action");
        let runtime_reconcile::RuntimeReconcileAction::Patch(patch) = action else {
            panic!("explicit clear should patch the observed runtime hostname");
        };

        assert_eq!(patch.hostname.as_deref(), Some(""));
    }

    #[test]
    fn session_runtime_config_cache_plans_patch_from_observed_config() {
        let mut cache = SessionRuntimeConfigCache::default();
        let current = config_with_port_forwards(vec![port_forward(23000, 5174)]);
        let desired =
            config_with_port_forwards(vec![port_forward(23000, 5174), port_forward(23007, 3389)]);

        cache.remember("managed", current);
        let action = cache
            .plan("managed", desired, false, true)
            .expect("prepare action")
            .expect("cached action");

        let runtime_reconcile::RuntimeReconcileAction::Patch(patch) = action else {
            panic!("expected cached runtime config to produce hot patch");
        };
        assert_eq!(patch.port_forwards.len(), 1);
    }

    #[test]
    fn session_runtime_config_cache_retain_desired_removes_stale_entries() {
        let mut cache = SessionRuntimeConfigCache::default();
        let config = config_with_port_forwards(Vec::new());
        cache.remember("keep", config.clone());
        cache.remember("drop", config);

        cache.retain_desired(&HashSet::from(["keep".to_string()]));

        assert!(cache.entries.contains_key("keep"));
        assert!(!cache.entries.contains_key("drop"));
    }

    #[test]
    fn session_runtime_config_cache_forget_removes_observed_config() {
        let mut cache = SessionRuntimeConfigCache::default();
        let config = config_with_port_forwards(Vec::new());
        cache.remember("managed", config.clone());

        cache.forget("managed");

        let action = cache
            .plan("managed", config, false, true)
            .expect("prepare action after remove");
        assert!(action.is_none());
    }

    #[test]
    fn missing_run_remembers_observed_config_when_it_matches_desired() {
        let mut cache = SessionRuntimeConfigCache::default();
        let config = config_with_port_forwards(vec![port_forward(23000, 5174)]);

        remember_if_runtime_matches_desired("managed", &config, config.clone(), &mut cache, true)
            .expect("remember observed config after run");
        let action = cache
            .plan("managed", config, false, true)
            .expect("prepare action after run")
            .expect("cached action");

        assert!(matches!(
            action,
            runtime_reconcile::RuntimeReconcileAction::Unchanged(_)
        ));
    }

    #[test]
    fn missing_run_does_not_remember_observed_config_that_still_differs() {
        let mut cache = SessionRuntimeConfigCache::default();
        let current = config_with_port_forwards(vec![port_forward(23000, 5174)]);
        let desired =
            config_with_port_forwards(vec![port_forward(23000, 5174), port_forward(23007, 3389)]);

        let err =
            remember_if_runtime_matches_desired("managed", &desired, current, &mut cache, true)
                .expect_err("expected stale run result not to be cached");

        assert!(
            err.to_string()
                .contains("runtime config still differs after managed run")
        );
        let action = cache
            .plan("managed", desired, false, true)
            .expect("prepare action after stale run result");
        assert!(action.is_none());
    }

    #[test]
    fn missing_run_does_not_accept_omitted_hostname() {
        let mut cache = SessionRuntimeConfigCache::default();
        let observed = config_with_port_forwards(Vec::new());
        let mut desired = observed.clone();
        desired.hostname = Some("device-host".to_string());

        let err =
            remember_if_runtime_matches_desired("managed", &desired, observed, &mut cache, true)
                .expect_err("missing run must not trust an omitted hostname");

        assert!(
            err.to_string()
                .contains("runtime config still differs after managed run")
        );
        assert!(!cache.entries.contains_key("managed"));
    }

    #[test]
    fn restored_omitted_hostname_prevents_repeated_hostname_patch() {
        let mut desired = config_with_port_forwards(Vec::new());
        desired.hostname = Some("device-host".to_string());
        let mut observed = desired.clone();
        observed.hostname = None;

        runtime_reconcile::restore_omitted_hostname(&mut observed, &desired, true);
        assert_eq!(observed.hostname.as_deref(), Some("device-host"));

        let mut cache = SessionRuntimeConfigCache::default();
        cache.remember("managed", observed);
        let action = cache
            .plan("managed", desired, false, true)
            .expect("prepare action after restore")
            .expect("cached action");

        assert!(matches!(
            action,
            runtime_reconcile::RuntimeReconcileAction::Unchanged(_)
        ));
    }

    fn round_with_revision_state(
        target_config_revision: Option<&str>,
        should_apply_runtime_revision: bool,
    ) -> ReconcileRound {
        ReconcileRound {
            req: HeartbeatRequest::default(),
            machine_id: uuid::Uuid::new_v4(),
            user_id: 1,
            present_inst_ids: HashSet::new(),
            running_inst_ids: HashSet::new(),
            local_configs: Vec::new(),
            delete_instance_ids: HashSet::new(),
            target_config_revision: target_config_revision.map(str::to_string),
            should_apply_runtime_revision,
            scope: ReconcileScope::Full,
            runtime_config_epoch: 0,
            runtime_config_cache_epoch: 0,
        }
    }

    #[test]
    fn running_web_configs_reconcile_without_tracked_revision() {
        use crate::client_manager::managed_config::PersistedConfigSource;

        assert!(should_reconcile_running_web_config(
            true,
            PersistedConfigSource::Web,
            &round_with_revision_state(None, false),
        ));
        assert!(!should_reconcile_running_web_config(
            true,
            PersistedConfigSource::Web,
            &round_with_revision_state(Some("rev-a"), false),
        ));
        assert!(should_reconcile_running_web_config(
            true,
            PersistedConfigSource::Web,
            &round_with_revision_state(Some("rev-a"), true),
        ));
        assert!(!should_reconcile_running_web_config(
            true,
            PersistedConfigSource::User,
            &round_with_revision_state(None, false),
        ));
        assert!(!should_reconcile_running_web_config(
            false,
            PersistedConfigSource::Web,
            &round_with_revision_state(None, false),
        ));
    }
}
