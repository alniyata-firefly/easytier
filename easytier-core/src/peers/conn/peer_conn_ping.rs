use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering},
    },
    time::Duration,
};

use rand::{Rng, thread_rng};
use tokio::{
    sync::{broadcast, mpsc::error::TrySendError},
    task::JoinSet,
};

use crate::{
    config::PeerId,
    foundation::time::{Instant, Interval, interval, sleep, timeout},
    packet::{PacketType, ZCPacket},
    peers::{
        conn::peer_conn_liveness::PeerConnLiveness,
        context::{ArcPeerContext, LocalPmtuProbeLease},
        error::Error,
    },
    tunnel::{
        mpsc::MpscTunnelSender,
        stats::{Throughput, WindowLatency},
    },
};

#[derive(Debug)]
enum PingResponse {
    Pong(u128),
    LivenessEcho,
}

const QUEUE_RTT_WINDOW: Duration = Duration::from_secs(5 * 60);
const QUEUE_RTT_MULTIPLIER: u32 = 2;
const MIN_QUEUE_DELAY_US: u32 = 50_000;

const PMTU_BASE_OUTER_MTU: u16 = 1280;
const PMTU_MAX_OUTER_MTU: u16 = 1500;
const PMTU_SAFE_FALLBACK: u16 = 1200;
const PMTU_MAX_ATTEMPTS_PER_STEP: u8 = 2;
const PMTU_PROBE_TIMEOUT: Duration = Duration::from_millis(800);
const PMTU_REPROBE_INTERVAL: Duration = Duration::from_secs(600);
const PMTU_STEP_PACING: Duration = Duration::from_millis(20);

#[derive(Debug, Clone, Copy)]
pub(super) struct PmtudConfig {
    pub is_ipv6: bool,
    pub encrypted: bool,
    pub fec_enabled: bool,
}

impl PmtudConfig {
    pub(super) fn new(is_ipv6: bool, encrypted: bool, fec_enabled: bool) -> Self {
        Self {
            is_ipv6,
            encrypted,
            fec_enabled,
        }
    }

    /// DPLPMTUD Ping 探测包实际线缆开销：外层 IP + UDP + UDPTunnelHeader(8B) + PeerManagerHeader(16B)。
    /// Ping 控制包在 PeerConn 层直接发出，不经过端到端加密与 FEC 封装。
    pub(super) fn ping_wire_overhead(self) -> u16 {
        let ip_udp: u16 = if self.is_ipv6 { 48 } else { 28 };
        let udp_tunnel_hdr: u16 = 8;
        let peer_hdr: u16 = 16;
        ip_udp + udp_tunnel_hdr + peer_hdr
    }

    /// 业务数据包实际线缆开销：外层 IP + UDP + UDPTunnelHeader(8B) + PeerManagerHeader(16B)
    /// + AEAD 加密尾部（32B，含 28B StandardAeadTail 与 4B 安全余量）+ FEC 最大封装开销（16B）。
    pub(super) fn data_wire_overhead(self) -> u16 {
        let crypto: u16 = if self.encrypted { 32 } else { 0 };
        let fec: u16 = if self.fec_enabled { 16 } else { 0 };
        self.ping_wire_overhead() + crypto + fec
    }

    /// 构造目标线缆 IP 报文总长为 `outer_mtu` 字节的 DPLPMTUD Ping 探测载荷长度。
    pub(super) fn ping_payload_len(self, outer_mtu: u16) -> usize {
        usize::from(outer_mtu.saturating_sub(self.ping_wire_overhead())).max(4)
    }

    /// 扣除底层 IP/UDP、隧道头、加密与 FEC 开销后的可用内层数据 MTU。
    pub(super) fn effective_data_mtu(self, outer_mtu: u16) -> u16 {
        outer_mtu.saturating_sub(self.data_wire_overhead()).max(576)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SearchPhase {
    /// 先验证 1280 字节基线，避免在极端窄链路上白跑二分。
    VerifyBaseline,
    /// 在 `[low, high]` 闭区间内执行精确到 1 字节的二分查找。
    BinarySearch { low: u16, high: u16 },
    /// 本轮搜索已收敛，等待复探周期到期后再重新评估。
    Complete { completed_at: Instant },
}

struct PathMtuProber {
    config: PmtudConfig,
    phase: SearchPhase,
    attempts_at_step: u8,
    published_data_mtu: Arc<AtomicU16>,
    node_lease: Option<LocalPmtuProbeLease>,
}

impl PathMtuProber {
    fn new(
        config: PmtudConfig,
        published_data_mtu: Arc<AtomicU16>,
        node_lease: Option<LocalPmtuProbeLease>,
    ) -> Self {
        Self {
            config,
            phase: SearchPhase::VerifyBaseline,
            attempts_at_step: 0,
            published_data_mtu,
            node_lease,
        }
    }

    fn publish_outer_mtu(&self, outer_mtu: u16) {
        let effective = self.config.effective_data_mtu(outer_mtu);
        self.published_data_mtu.store(effective, Ordering::Relaxed);
        if let Some(lease) = self.node_lease.as_ref() {
            lease.publish_effective_mtu(effective);
        }
        tracing::info!(
            outer_mtu,
            effective_data_mtu = effective,
            is_ipv6 = self.config.is_ipv6,
            "local egress DPLPMTUD converged"
        );
    }

    fn next_probe(&mut self, now: Instant) -> Option<u16> {
        match self.phase {
            SearchPhase::VerifyBaseline => Some(PMTU_BASE_OUTER_MTU),
            SearchPhase::BinarySearch { low, high } => {
                if low >= high {
                    self.phase = SearchPhase::Complete { completed_at: now };
                    self.publish_outer_mtu(low);
                    return None;
                }
                // 向上取中点，保证区间长度缩减直至 low == high 精确收敛到 1 字节。
                Some(low + (high - low).div_ceil(2))
            }
            SearchPhase::Complete { completed_at } => {
                if now.duration_since(completed_at) < PMTU_REPROBE_INTERVAL {
                    return None;
                }
                self.phase = SearchPhase::VerifyBaseline;
                self.attempts_at_step = 0;
                Some(PMTU_BASE_OUTER_MTU)
            }
        }
    }

    fn record_success(&mut self, probed_outer: u16, now: Instant) {
        self.attempts_at_step = 0;
        match self.phase {
            SearchPhase::VerifyBaseline => {
                self.phase = SearchPhase::BinarySearch {
                    low: probed_outer.max(PMTU_BASE_OUTER_MTU),
                    high: PMTU_MAX_OUTER_MTU,
                };
            }
            SearchPhase::BinarySearch { high, .. } => {
                let next_low = probed_outer.min(high);
                if next_low >= high {
                    self.phase = SearchPhase::Complete { completed_at: now };
                    self.publish_outer_mtu(next_low);
                } else {
                    self.phase = SearchPhase::BinarySearch {
                        low: next_low,
                        high,
                    };
                }
            }
            SearchPhase::Complete { .. } => {}
        }
    }

    fn record_failure(&mut self, probed_outer: u16, now: Instant) {
        self.attempts_at_step += 1;
        if self.attempts_at_step < PMTU_MAX_ATTEMPTS_PER_STEP {
            return;
        }
        self.attempts_at_step = 0;
        match self.phase {
            SearchPhase::VerifyBaseline => {
                // 常规小包保活正常但 1280 基线连续失败，判定存在路径黑洞并回退到安全 MTU 1200。
                self.phase = SearchPhase::Complete { completed_at: now };
                self.publish_outer_mtu(PMTU_SAFE_FALLBACK);
            }
            SearchPhase::BinarySearch { low, .. } => {
                let next_high = probed_outer.saturating_sub(1).max(low);
                if low >= next_high {
                    self.phase = SearchPhase::Complete { completed_at: now };
                    self.publish_outer_mtu(low);
                } else {
                    self.phase = SearchPhase::BinarySearch {
                        low,
                        high: next_high,
                    };
                }
            }
            SearchPhase::Complete { .. } => {}
        }
    }

    #[cfg(test)]
    fn effective_data_mtu(&self) -> u16 {
        self.published_data_mtu.load(Ordering::Relaxed)
    }
}

#[derive(Default)]
struct QueueDelayEstimate {
    samples: VecDeque<(Instant, u32)>,
    baseline_us: Option<u32>,
}

impl QueueDelayEstimate {
    fn record(&mut self, now: Instant, rtt_us: u32) -> u32 {
        while self
            .samples
            .front()
            .is_some_and(|(time, _)| now.duration_since(*time) >= QUEUE_RTT_WINDOW)
        {
            self.samples.pop_front();
        }
        self.samples.push_back((now, rtt_us));

        let minimum_us = self
            .samples
            .iter()
            .map(|(_, sample)| *sample)
            .min()
            .unwrap();
        let baseline_us = match self.baseline_us {
            Some(previous) if minimum_us > previous => {
                previous + (minimum_us - previous).div_ceil(8)
            }
            _ => minimum_us,
        };
        self.baseline_us = Some(baseline_us);
        baseline_us
            .saturating_mul(QUEUE_RTT_MULTIPLIER)
            .max(MIN_QUEUE_DELAY_US)
    }
}

struct PingIntervalController {
    throughput: Arc<Throughput>,
    loss_counter: Arc<AtomicU32>,

    interval: Interval,
    max_interval: Duration,

    logic_time: u64,
    last_send_logic_time: u64,

    backoff_idx: i32,
    max_backoff_idx: i32,

    last_throughput: Throughput,
}

impl std::fmt::Debug for PingIntervalController {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PingIntervalController")
            .field("throughput", &self.throughput)
            .field("loss_counter", &self.loss_counter)
            .field("logic_time", &self.logic_time)
            .field("last_send_logic_time", &self.last_send_logic_time)
            .field("backoff_idx", &self.backoff_idx)
            .field("max_backoff_idx", &self.max_backoff_idx)
            .field("max_interval", &self.max_interval)
            .field("last_throughput", &self.last_throughput)
            .finish()
    }
}

impl PingIntervalController {
    fn new(
        throughput: Arc<Throughput>,
        loss_counter: Arc<AtomicU32>,
        max_interval: Duration,
    ) -> Self {
        let last_throughput = (*throughput).clone();

        Self {
            throughput,
            loss_counter,
            interval: interval(Duration::from_secs(1)),
            max_interval,
            logic_time: 0,
            last_send_logic_time: 0,

            backoff_idx: 0,
            max_backoff_idx: 5,

            last_throughput,
        }
    }

    async fn tick(&mut self) {
        self.interval.tick().await;
        self.logic_time += 1;
    }

    fn tx_increase(&self) -> bool {
        self.throughput.tx_packets() > self.last_throughput.tx_packets()
    }

    fn rx_increase(&self) -> bool {
        self.throughput.rx_packets() > self.last_throughput.rx_packets()
    }

    fn should_send_ping(&mut self) -> bool {
        if self.loss_counter.load(Ordering::Relaxed) > 0 {
            self.backoff_idx = 0;
        } else if self.tx_increase() && !self.rx_increase() {
            // 仅发送增长而接收无增长时缩短探测间隔，尽快确认链路存活状态。
            self.backoff_idx = 0;
        }

        self.last_throughput = (*self.throughput).clone();

        let send_interval = Duration::from_secs(1 << self.backoff_idx).min(self.max_interval);
        if Duration::from_secs(self.logic_time - self.last_send_logic_time) < send_interval {
            return false;
        }

        self.backoff_idx = std::cmp::min(self.backoff_idx + 1, self.max_backoff_idx);

        // 随机回退一级退避步长，错开两端同步发起 Ping 的相位。
        if self.backoff_idx > self.max_backoff_idx - 2 && thread_rng().gen_bool(0.2) {
            self.backoff_idx -= 1;
        }

        self.last_send_logic_time = self.logic_time;
        true
    }
}

pub struct PeerConnPinger {
    pub(super) fast_ping: Arc<AtomicBool>,
    my_peer_id: PeerId,
    peer_id: PeerId,
    sink: MpscTunnelSender,
    ctrl_sender: broadcast::Sender<ZCPacket>,
    latency_stats: Arc<WindowLatency>,
    loss_rate_stats: Arc<AtomicU32>,
    throughput_stats: Arc<Throughput>,
    context: ArcPeerContext,
    network_name: String,
    liveness: PeerConnLiveness,
    max_interval: Duration,
    pmtud: Option<PathMtuProber>,
}

impl std::fmt::Debug for PeerConnPinger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerConnPinger")
            .field("my_peer_id", &self.my_peer_id)
            .field("peer_id", &self.peer_id)
            .finish()
    }
}

impl PeerConnPinger {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        my_peer_id: PeerId,
        peer_id: PeerId,
        sink: MpscTunnelSender,
        ctrl_sender: broadcast::Sender<ZCPacket>,
        latency_stats: Arc<WindowLatency>,
        loss_rate_stats: Arc<AtomicU32>,
        throughput_stats: Arc<Throughput>,
        context: ArcPeerContext,
        network_name: String,
        liveness: PeerConnLiveness,
        max_interval: Duration,
    ) -> Self {
        Self {
            my_peer_id,
            fast_ping: Arc::new(AtomicBool::new(false)),
            peer_id,
            sink,
            latency_stats,
            ctrl_sender,
            loss_rate_stats,
            throughput_stats,
            context,
            network_name,
            liveness,
            max_interval,
            pmtud: None,
        }
    }

    pub(super) fn with_pmtud(
        mut self,
        config: PmtudConfig,
        published_data_mtu: Arc<AtomicU16>,
        node_lease: Option<LocalPmtuProbeLease>,
    ) -> Self {
        self.pmtud = Some(PathMtuProber::new(config, published_data_mtu, node_lease));
        self
    }

    fn new_ping_packet(my_node_id: PeerId, peer_id: PeerId, seq: u32) -> ZCPacket {
        let mut packet = ZCPacket::new_with_payload(&seq.to_le_bytes());
        packet.fill_peer_manager_hdr(my_node_id, peer_id, PacketType::Ping as u8);
        packet
    }

    fn new_pmtu_probe_packet(
        my_node_id: PeerId,
        peer_id: PeerId,
        seq: u32,
        payload_len: usize,
    ) -> ZCPacket {
        let mut buf = vec![0u8; payload_len.max(4)];
        buf[0..4].copy_from_slice(&seq.to_le_bytes());
        let mut packet = ZCPacket::new_with_payload(&buf);
        packet.fill_peer_manager_hdr(my_node_id, peer_id, PacketType::Ping as u8);
        packet
    }

    async fn do_pmtu_probe_once(
        &self,
        receiver: &mut broadcast::Receiver<ZCPacket>,
        seq: u32,
        payload_len: usize,
    ) -> bool {
        let req = Self::new_pmtu_probe_packet(self.my_peer_id, self.peer_id, seq, payload_len);
        let req_len = req.buf_len() as u64;
        if self.sink.send(req).await.is_err() {
            return false;
        }
        self.context.record_control_tx(&self.network_name, req_len);
        let wait = async {
            loop {
                match receiver.recv().await {
                    Ok(p) => {
                        let payload = p.payload();
                        if payload.len() == payload_len && payload[0..4] == seq.to_le_bytes() {
                            return true;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => return false,
                }
            }
        };
        timeout(PMTU_PROBE_TIMEOUT, wait).await.unwrap_or(false)
    }

    async fn do_pingpong_once(
        &self,
        receiver: &mut broadcast::Receiver<ZCPacket>,
        seq: u32,
        liveness_token: Option<u8>,
    ) -> Result<PingResponse, Error> {
        let now = Instant::now();
        // 携带递增序号以严格匹配对应 Pong，避免乱序或滞后回包干扰 RTT 测量。
        let req = Self::new_ping_packet(self.my_peer_id, self.peer_id, seq);
        let req_len = req.buf_len() as u64;
        self.sink.send(req).await?;
        self.context.record_control_tx(&self.network_name, req_len);

        let wait_for_pong = async {
            loop {
                match receiver.recv().await {
                    Ok(p) => {
                        let payload = p.payload();
                        let Ok(seq_buf) = payload[0..4].try_into() else {
                            tracing::debug!("pingpong recv invalid packet, continue");
                            continue;
                        };
                        let resp_seq = u32::from_le_bytes(seq_buf);
                        if resp_seq == seq {
                            break;
                        }
                    }
                    Err(e) => {
                        return Err(Error::WaitRespError(format!(
                            "wait ping response error: {:?}",
                            e
                        )));
                    }
                }
            }
            Ok(())
        };
        let resp = timeout(Duration::from_secs(2), async {
            if let Some(token) = liveness_token {
                tokio::select! {
                    ret = wait_for_pong => ret.map(|()| PingResponse::Pong(now.elapsed().as_micros())),
                    () = self.liveness.wait_for_echo(token) => Ok(PingResponse::LivenessEcho),
                }
            } else {
                wait_for_pong
                    .await
                    .map(|()| PingResponse::Pong(now.elapsed().as_micros()))
            }
        })
        .await;

        tracing::trace!(?resp, "wait ping response done");

        if resp.is_err() {
            return Err(Error::WaitRespError(
                "wait ping response timeout".to_owned(),
            ));
        }

        resp.unwrap()
    }

    pub async fn pingpong(&mut self) {
        let my_node_id = self.my_peer_id;

        // 窗口大小为 100，提供 1% 精度的丢包率统计。
        let loss_rate_stats_1 = WindowLatency::new(100);
        // 连续 5 次 Ping 超时后主动断开连接。
        let loss_counter = Arc::new(AtomicU32::new(0));

        let (trigger_sender, mut trigger_receiver) = tokio::sync::mpsc::channel(1);
        let mut controller_tasks = JoinSet::new();
        let throughput = self.throughput_stats.clone();
        let controller_loss_counter = loss_counter.clone();
        let max_interval = self.max_interval;
        let fast_ping = self.fast_ping.clone();
        controller_tasks.spawn(async move {
            let mut controller =
                PingIntervalController::new(throughput, controller_loss_counter, max_interval);
            loop {
                controller.tick().await;
                controller.max_interval = if fast_ping.load(Ordering::Relaxed) {
                    Duration::from_secs(1)
                } else {
                    max_interval
                };
                if !controller.should_send_ping() {
                    continue;
                }
                match trigger_sender.try_send(()) {
                    Ok(()) | Err(TrySendError::Full(())) => {}
                    Err(TrySendError::Closed(())) => break,
                }
            }
        });

        let mut req_seq = 0u32;
        let mut queue_delay_estimate = QueueDelayEstimate::default();
        while trigger_receiver.recv().await.is_some() {
            tracing::debug!(
                "pingpong controller send pingpong task, seq: {}, node_id: {}",
                req_seq,
                my_node_id,
            );

            let liveness_token = (loss_counter.load(Ordering::Relaxed) > 0)
                .then(|| self.liveness.start_probe())
                .flatten();
            let mut receiver = self.ctrl_sender.subscribe();
            let ret = self
                .do_pingpong_once(&mut receiver, req_seq, liveness_token)
                .await;
            req_seq = req_seq.wrapping_add(1);

            if let Ok(response) = &ret {
                // 存活回显仅证明连接可达，不能反映排队延迟；仅由匹配的 Pong 更新 RTT 样本。
                if let PingResponse::Pong(lat) = response {
                    let rtt_us = *lat as u32;
                    self.latency_stats.record_latency(rtt_us);
                    let max_delay_us = queue_delay_estimate.record(Instant::now(), rtt_us);
                    self.sink.set_max_queue_delay_us(max_delay_us);
                    // 仅在常规小包保活正常时连续完成本轮二分探测，避免等待多个心跳周期。
                    let mut steps = 0u8;
                    while steps < 24 {
                        let Some(target_outer_mtu) = self
                            .pmtud
                            .as_mut()
                            .and_then(|p| p.next_probe(Instant::now()))
                        else {
                            break;
                        };
                        let payload_len = self
                            .pmtud
                            .as_ref()
                            .unwrap()
                            .config
                            .ping_payload_len(target_outer_mtu);
                        let probe_seq = req_seq;
                        req_seq = req_seq.wrapping_add(1);
                        let mut probe_rx = self.ctrl_sender.subscribe();
                        let ok = self
                            .do_pmtu_probe_once(&mut probe_rx, probe_seq, payload_len)
                            .await;
                        if let Some(prober) = self.pmtud.as_mut() {
                            if ok {
                                prober.record_success(target_outer_mtu, Instant::now());
                            } else {
                                prober.record_failure(target_outer_mtu, Instant::now());
                            }
                        }
                        steps += 1;
                        if self
                            .pmtud
                            .as_ref()
                            .is_some_and(|p| !matches!(p.phase, SearchPhase::Complete { .. }))
                        {
                            sleep(PMTU_STEP_PACING).await;
                        }
                    }
                }
                if let Some(token) = liveness_token {
                    self.liveness.finish_probe(token);
                }
                loss_rate_stats_1.record_latency(0);
                loss_counter.store(0, Ordering::Relaxed);
            } else {
                loss_rate_stats_1.record_latency(1);
                loss_counter.fetch_add(1, Ordering::Relaxed);
            }

            let loss_rate_1: f64 = loss_rate_stats_1.get_latency_us();

            tracing::trace!(
                ?ret,
                ?self,
                ?loss_rate_1,
                "pingpong task recv pingpong_once result"
            );

            tracing::debug!(
                "loss_counter: {:?}, loss_rate_1: {}, node_id: {}",
                loss_counter,
                loss_rate_1,
                my_node_id
            );

            if loss_counter.load(Ordering::Relaxed) >= 5 {
                tracing::warn!(
                    ?ret,
                    ?self,
                    ?loss_rate_1,
                    ?loss_counter,
                    "too many consecutive pingpong failures, closing the connection",
                );
                break;
            }

            self.loss_rate_stats
                .store((loss_rate_1 * 100.0) as u32, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use futures::{SinkExt, StreamExt};

    use super::*;
    use crate::{
        packet::PacketType,
        peers::conn::peer_conn_liveness::PeerConnLiveness,
        peers::test_support::NoopPeerContext,
        tunnel::{
            Tunnel, filter::TunnelWithFilter, mpsc::MpscTunnel, ring::create_ring_tunnel_pair,
        },
    };

    #[test]
    fn queue_delay_uses_recent_minimum_and_adapts_upward_gradually() {
        let start = Instant::now();
        let mut estimate = QueueDelayEstimate::default();
        assert_eq!(estimate.record(start, 90_000), 180_000);
        assert_eq!(
            estimate.record(start + Duration::from_secs(1), 400_000),
            180_000
        );
        assert_eq!(estimate.record(start + QUEUE_RTT_WINDOW, 400_000), 257_500);
        assert_eq!(
            estimate.record(start + QUEUE_RTT_WINDOW + Duration::from_secs(1), 10_000),
            MIN_QUEUE_DELAY_US
        );
    }
    #[tokio::test]
    async fn pong_latency_includes_waiting_for_send_queue_capacity() {
        use crate::tunnel::ring::{RingTunnel, create_ring_socket_pair};

        let (left, right) = create_ring_socket_pair(1);
        let tunnel = MpscTunnel::new(RingTunnel::new(left, None), None);
        let remote = RingTunnel::new(right, None);
        let (mut stream, _sink) = remote.split();
        let sender = tunnel.get_sink();
        // Fill both the underlying ring and the MPSC queue without draining.
        assert!(
            timeout(Duration::from_millis(10), async {
                loop {
                    sender
                        .send(ZCPacket::new_with_payload(b"queued business"))
                        .await
                        .unwrap();
                }
            })
            .await
            .is_err()
        );

        let (ctrl_sender, mut receiver) = broadcast::channel(16);
        let pinger = PeerConnPinger::new(
            1,
            2,
            sender,
            ctrl_sender.clone(),
            Arc::new(WindowLatency::new(15)),
            Arc::new(AtomicU32::new(0)),
            Arc::new(Throughput::new()),
            Arc::new(NoopPeerContext::default()),
            "test".to_owned(),
            PeerConnLiveness::new(),
            Duration::from_secs(1),
        );
        let probe = pinger.do_pingpong_once(&mut receiver, 1, None);
        tokio::pin!(probe);
        assert!(
            timeout(Duration::from_millis(50), &mut probe)
                .await
                .is_err()
        );
        let reply = tokio::spawn(async move {
            while let Some(Ok(packet)) = stream.next().await {
                if packet.peer_manager_header().unwrap().packet_type == PacketType::Ping as u8 {
                    ctrl_sender.send(packet).unwrap();
                    return;
                }
            }
            panic!("queued Ping was not delivered");
        });
        let PingResponse::Pong(rtt) = timeout(Duration::from_secs(1), probe)
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("expected a measured Pong");
        };
        assert!(rtt >= 50_000, "send queue wait was excluded: {rtt} us");
        reply.await.unwrap();
    }

    #[cfg(not(target_os = "wasi"))]
    #[tokio::test(start_paused = true)]
    async fn one_second_limit_disables_ping_backoff() {
        let mut controller = PingIntervalController::new(
            Arc::new(Throughput::new()),
            Arc::new(AtomicU32::new(0)),
            Duration::from_secs(1),
        );

        let started_at = tokio::time::Instant::now();
        for second in 0..100 {
            controller.tick().await;
            assert_eq!(started_at.elapsed(), Duration::from_secs(second));
            assert!(controller.should_send_ping());
            assert!(!controller.should_send_ping());
        }
    }

    #[cfg(not(target_os = "wasi"))]
    #[tokio::test(start_paused = true)]
    async fn ping_backoff_respects_non_power_of_two_limit() {
        let mut controller = PingIntervalController::new(
            Arc::new(Throughput::new()),
            Arc::new(AtomicU32::new(0)),
            Duration::from_secs(3),
        );

        for tick in 1..=100 {
            controller.tick().await;
            assert_eq!(controller.should_send_ping(), tick == 1 || tick % 3 == 0);
        }
    }

    #[cfg(not(target_os = "wasi"))]
    #[tokio::test(start_paused = true)]
    async fn default_limit_preserves_backoff_and_loss_retries() {
        let loss_counter = Arc::new(AtomicU32::new(0));
        let mut controller = PingIntervalController::new(
            Arc::new(Throughput::new()),
            loss_counter.clone(),
            Duration::from_secs(32),
        );

        for second in 1..=14 {
            controller.tick().await;
            assert_eq!(controller.should_send_ping(), matches!(second, 1 | 3 | 7));
        }

        loss_counter.store(1, Ordering::Relaxed);
        for _ in 0..3 {
            controller.tick().await;
            assert!(controller.should_send_ping());
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn ingress_traffic_does_not_mask_failed_round_trips() {
        let (local_tunnel, _remote_tunnel) = create_ring_tunnel_pair();
        let tunnel = MpscTunnel::new(local_tunnel, None);
        let (ctrl_sender, _) = broadcast::channel(16);
        let throughput = Arc::new(Throughput::new());
        let mut pinger = PeerConnPinger::new(
            1,
            2,
            tunnel.get_sink(),
            ctrl_sender,
            Arc::new(WindowLatency::new(15)),
            Arc::new(AtomicU32::new(0)),
            throughput.clone(),
            Arc::new(NoopPeerContext::default()),
            "test".to_owned(),
            PeerConnLiveness::new(),
            Duration::from_secs(32),
        );

        let ingress = tokio::spawn(async move {
            loop {
                crate::foundation::time::sleep(Duration::from_millis(100)).await;
                throughput.record_rx_bytes(1);
            }
        });

        let result = timeout(Duration::from_secs(12), pinger.pingpong()).await;
        ingress.abort();

        assert!(
            result.is_ok(),
            "unrelated ingress traffic kept a failed round-trip alive"
        );
    }

    #[cfg_attr(
        not(target_os = "wasi"),
        tokio::test(flavor = "multi_thread", worker_threads = 2)
    )]
    #[cfg_attr(target_os = "wasi", tokio::test)]
    async fn echoed_business_traffic_keeps_connection_alive_when_pongs_are_lost() {
        let local_liveness = PeerConnLiveness::new();
        let remote_liveness = PeerConnLiveness::new();
        local_liveness.set_enabled(true);
        remote_liveness.set_enabled(true);

        let (local_transport, remote_transport) = create_ring_tunnel_pair();
        let local_transport = TunnelWithFilter::new(local_transport, local_liveness.clone());
        let mut local_tunnel = MpscTunnel::new(local_transport, None);
        let mut local_stream = local_tunnel.get_stream();
        let local_reader =
            tokio::spawn(async move { while local_stream.next().await.is_some() {} });

        let remote_transport = TunnelWithFilter::new(remote_transport, remote_liveness);
        let (mut remote_stream, mut remote_sink) = remote_transport.split();
        let remote = tokio::spawn(async move {
            while let Some(Ok(_packet)) = remote_stream.next().await {
                let mut reply = ZCPacket::new_with_payload(b"business traffic");
                reply.fill_peer_manager_hdr(2, 1, PacketType::Data as u8);
                remote_sink.send(reply).await.unwrap();
            }
        });

        let (ctrl_sender, _) = broadcast::channel(16);
        let mut pinger = PeerConnPinger::new(
            1,
            2,
            local_tunnel.get_sink(),
            ctrl_sender,
            Arc::new(WindowLatency::new(15)),
            Arc::new(AtomicU32::new(0)),
            Arc::new(Throughput::new()),
            Arc::new(NoopPeerContext::default()),
            "test".to_owned(),
            local_liveness,
            Duration::from_secs(32),
        );

        let result = timeout(Duration::from_secs(12), pinger.pingpong()).await;
        remote.abort();
        local_reader.abort();

        assert!(
            result.is_err(),
            "matching business-packet echoes did not keep the connection alive"
        );
    }

    #[test]
    fn pmtud_binary_search_converges_to_exact_byte_and_falls_back_on_blackhole() {
        // Ping 探测包不经加密/FEC，线缆总长应精确等于 outer_mtu，而有效数据 MTU 应扣除加密与 FEC 开销。
        let v4_cfg = PmtudConfig::new(false, true, true);
        assert_eq!(v4_cfg.ping_wire_overhead(), 52);
        assert_eq!(v4_cfg.ping_payload_len(1400) + 52, 1400);
        assert_eq!(v4_cfg.effective_data_mtu(1400), 1300);

        let v6_cfg = PmtudConfig::new(true, true, true);
        assert_eq!(v6_cfg.ping_wire_overhead(), 72);
        assert_eq!(v6_cfg.ping_payload_len(1464) + 72, 1464);
        assert_eq!(v6_cfg.effective_data_mtu(1464), 1344);

        for true_ceiling in [1280u16, 1367, 1400, 1464, 1490, 1492, 1500] {
            let published = Arc::new(AtomicU16::new(0));
            let cfg = PmtudConfig::new(false, true, true);
            let mut prober = PathMtuProber::new(cfg, published.clone(), None);
            let now = Instant::now();
            let mut probes = 0u32;

            while let Some(candidate) = prober.next_probe(now) {
                probes += 1;
                assert!(probes <= 20, "binary search took too many probes");
                if candidate <= true_ceiling {
                    prober.record_success(candidate, now);
                } else {
                    prober.record_failure(candidate, now);
                }
            }
            assert_eq!(
                prober.effective_data_mtu(),
                cfg.effective_data_mtu(true_ceiling),
                "ceiling={true_ceiling}"
            );
        }

        // 复探周期到期后，若连 1280 基线都连续 2 次失败，应立即回退至安全 MTU 1200。
        let published = Arc::new(AtomicU16::new(0));
        let cfg = PmtudConfig::new(true, true, true);
        let mut prober = PathMtuProber::new(cfg, published.clone(), None);
        let now = Instant::now();
        while let Some(candidate) = prober.next_probe(now) {
            if candidate <= 1464 {
                prober.record_success(candidate, now);
            } else {
                prober.record_failure(candidate, now);
            }
        }
        assert_eq!(prober.effective_data_mtu(), cfg.effective_data_mtu(1464));

        let later = now + PMTU_REPROBE_INTERVAL + Duration::from_secs(1);
        assert_eq!(prober.next_probe(later), Some(1280));
        prober.record_failure(1280, later);
        assert_eq!(prober.next_probe(later), Some(1280));
        prober.record_failure(1280, later);
        assert_eq!(prober.next_probe(later), None);
        assert_eq!(
            prober.effective_data_mtu(),
            cfg.effective_data_mtu(PMTU_SAFE_FALLBACK)
        );
    }
}
