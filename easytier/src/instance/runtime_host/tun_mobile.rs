use std::{
    os::fd::{AsRawFd, OwnedFd},
    sync::{Arc, OnceLock},
};

use anyhow::Context as _;
use easytier_core::{
    gateway::dhcp::DhcpHost, host::packet::HostPacketReceiver, instance::CorePacketPlane,
};
use tokio::sync::{Mutex, Notify, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::{
    MagicDnsRuntime,
    tun_common::{NativeDhcpHost, TunNicState},
};
use crate::{
    common::global_ctx::ArcGlobalCtx,
    instance::{shared_virtual_nic::ArcSharedVirtualNicRegistry, virtual_nic::NicCtx},
};

struct MobileTunAttachment {
    fd: i32,
    replace_tun_fd: bool,
    completion: Option<oneshot::Sender<anyhow::Result<()>>>,
    claims: Option<crate::instance::shared_virtual_nic::SharedIfConfigClaims>,
}

pub(super) struct NativeTunRuntime {
    global_ctx: ArcGlobalCtx,
    cancel: CancellationToken,
    nic: TunNicState,
    tun_fd: mpsc::Sender<MobileTunAttachment>,
    tun_fd_receiver: Mutex<Option<mpsc::Receiver<MobileTunAttachment>>>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    shared_virtual_nic_registry: ArcSharedVirtualNicRegistry,
    packet_plane: OnceLock<Arc<CorePacketPlane>>,
    installation: Arc<Mutex<()>>,
}

impl NativeTunRuntime {
    pub(super) fn new(
        global_ctx: ArcGlobalCtx,
        cancel: CancellationToken,
        shared_virtual_nic_registry: ArcSharedVirtualNicRegistry,
    ) -> Self {
        let (tun_fd, tun_fd_receiver) = mpsc::channel(16);
        Self {
            global_ctx,
            cancel,
            nic: TunNicState::empty(),
            tun_fd,
            tun_fd_receiver: Mutex::new(Some(tun_fd_receiver)),
            task: Mutex::new(None),
            shared_virtual_nic_registry,
            packet_plane: OnceLock::new(),
            installation: Arc::new(Mutex::new(())),
        }
    }

    pub(super) fn install_packet_receiver(
        &self,
        receiver: HostPacketReceiver,
    ) -> anyhow::Result<()> {
        self.nic.install_receiver(receiver)
    }

    async fn install_mobile_tun(
        nic_state: TunNicState,
        global_ctx: ArcGlobalCtx,
        packet_plane: Arc<CorePacketPlane>,
        fd: i32,
        replace_tun_fd: bool,
        shared_virtual_nic_registry: ArcSharedVirtualNicRegistry,
        claims: Option<crate::instance::shared_virtual_nic::SharedIfConfigClaims>,
    ) -> anyhow::Result<()> {
        nic_state.drain().await;
        if fd <= 0 {
            return Ok(());
        }
        let closed = Arc::new(Notify::new());
        let mut nic = NicCtx::new(
            global_ctx.clone(),
            packet_plane.clone(),
            nic_state.receiver(),
            closed,
            shared_virtual_nic_registry,
        )
        .await;
        let claims = match claims {
            Some(claims) => claims,
            None => NicCtx::mobile_tun_claims(&global_ctx, &packet_plane).await,
        };
        nic.run_for_mobile(fd, replace_tun_fd, claims)
            .await
            .context("attach mobile TUN failed")?;
        let magic_dns = if let Some(ip) = global_ctx.get_ipv4() {
            let shared_route_backend = nic.shared_route_backend_for_dns();
            MagicDnsRuntime::start(global_ctx, packet_plane, None, ip, shared_route_backend)
        } else {
            MagicDnsRuntime::default()
        };
        nic_state.install(nic, magic_dns).await;
        Ok(())
    }

    pub(super) async fn prepare(&self, packet_plane: Arc<CorePacketPlane>) -> anyhow::Result<()> {
        let _ = self.packet_plane.set(packet_plane.clone());
        self.nic.drain().await;
        let Some(mut tun_fds) = self.tun_fd_receiver.lock().await.take() else {
            return Ok(());
        };
        let nic_state = self.nic.clone();
        let global_ctx = self.global_ctx.clone();
        let cancel = self.cancel.clone();
        let shared_virtual_nic_registry = self.shared_virtual_nic_registry.clone();
        let installation = self.installation.clone();
        self.task.lock().await.replace(tokio::spawn(async move {
            loop {
                let attachment = tokio::select! {
                    _ = cancel.cancelled() => return,
                    attachment = tun_fds.recv() => match attachment {
                        Some(attachment) => attachment,
                        None => return,
                    },
                };
                let _guard = installation.lock().await;
                let result = Self::install_mobile_tun(
                    nic_state.clone(),
                    global_ctx.clone(),
                    packet_plane.clone(),
                    attachment.fd,
                    attachment.replace_tun_fd,
                    shared_virtual_nic_registry.clone(),
                    attachment.claims,
                )
                .await;
                if let Err(error) = &result {
                    tracing::error!(?error, "failed to attach mobile TUN fd");
                }
                if let Some(completion) = attachment.completion {
                    let _ = completion.send(result);
                }
            }
        }));
        Ok(())
    }

    pub(super) async fn shutdown(&self) {
        self.cancel.cancel();
        if let Some(task) = self.task.lock().await.take() {
            let _ = task.await;
        }
        let _guard = self.installation.lock().await;
        self.nic.stop().await;
    }

    pub(super) fn attach_fd(&self, fd: i32) -> anyhow::Result<()> {
        self.tun_fd
            .try_send(MobileTunAttachment {
                fd,
                replace_tun_fd: true,
                completion: None,
                claims: None,
            })
            .map_err(|error| anyhow::anyhow!("failed to send TUN fd: {error}"))
    }

    pub(super) async fn attach_mobile_fd(
        &self,
        fd: i32,
        replace_tun_fd: bool,
        claims: Option<crate::instance::shared_virtual_nic::SharedIfConfigClaims>,
    ) -> anyhow::Result<()> {
        use std::os::fd::BorrowedFd;
        let owner = if fd > 0 {
            Some(unsafe { BorrowedFd::borrow_raw(fd) }.try_clone_to_owned()?)
        } else {
            None
        };
        let plane = self
            .packet_plane
            .get()
            .context("mobile TUN runtime is not prepared")?
            .clone();
        let guard = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => anyhow::bail!("instance is closing; TUN attachment cancelled"),
            guard = self.installation.clone().lock_owned() => guard,
        };
        let nic = self.nic.clone();
        let ctx = self.global_ctx.clone();
        let registry = self.shared_virtual_nic_registry.clone();
        let cancel = self.cancel.clone();
        // The worker owns the duplicated fd and install lock. Cancellation of
        // its caller cannot make cleanup overtake a pending native mutation.
        tokio::spawn(async move {
            let _guard = guard;
            if cancel.is_cancelled() {
                anyhow::bail!("instance is closing; TUN attachment cancelled");
            }
            let fd = owner.as_ref().map(AsRawFd::as_raw_fd).unwrap_or(0);
            Self::install_mobile_tun(nic, ctx, plane, fd, replace_tun_fd, registry, claims).await
        })
        .await
        .context("mobile TUN install worker failed")?
    }

    pub(super) fn dhcp_host(
        &self,
        operation: Arc<Mutex<()>>,
        _packet_plane: Arc<CorePacketPlane>,
    ) -> Arc<dyn DhcpHost> {
        Arc::new(NativeDhcpHost {
            global_ctx: self.global_ctx.clone(),
            operation,
            cancel: self.cancel.clone(),
            nic: self.nic.clone(),
        })
    }

    pub(super) async fn current_mobile_tun_claims(
        &self,
    ) -> Option<crate::instance::shared_virtual_nic::SharedIfConfigClaims> {
        self.nic.mobile_tun_claims().await
    }
    pub(super) async fn attach_fd_confirmed(&self, fd: OwnedFd) -> anyhow::Result<()> {
        self.attach_mobile_fd(fd.as_raw_fd(), true, None).await
    }
    pub(super) async fn detach_fd_confirmed(&self) -> anyhow::Result<()> {
        let _guard = self.installation.lock().await;
        self.nic.stop().await;
        Ok(())
    }
}
