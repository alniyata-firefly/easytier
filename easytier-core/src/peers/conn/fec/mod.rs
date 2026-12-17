//! Connection-local UDP erasure recovery. Original data is delivered without
//! waiting for a coding batch; repair packets cover a bounded sliding window.

mod codec;
mod io;
mod send;
mod wire;

#[cfg(all(test, not(target_family = "wasm")))]
mod tests;

#[cfg(test)]
mod bench;

use std::collections::VecDeque;

use futures::task::AtomicWaker;
use parking_lot::Mutex;
use tokio::sync::Notify;

use crate::{
    foundation::{
        stats::{CounterHandle, LabelSet, LabelType, MetricName, StatsManager},
        time::{Duration, Instant},
    },
    packet::{PacketType, UDP_TUNNEL_HEADER_SIZE, ZCPacket},
    proto::{common::Flags, core_peer::peer::PeerConnFecStats},
    socket::udp::MAX_UDP_SESSION_DATAGRAM_SIZE,
};

pub(crate) use io::PeerConnFecIo;

pub(crate) const FEATURE: &str = "udp-fec-v1";
const ENABLED_FEATURE: &str = "udp-fec-enabled";
const KCP_FEATURE: &str = "udp-fec-kcp";
const QUIC_FEATURE: &str = "udp-fec-quic";
const ADAPTIVE_FEATURE: &str = "udp-fec-adaptive-v1";
// Reorder-immune loss tracking window (128-bit bitmap, 12-packet reorder margin).
const LOSS_REORDER_MARGIN: usize = 12;
const LOSS_MIN_MATURE_SAMPLES: usize = 8;
const LOSS_MAX_EVAL_WINDOW: usize = 64;
const LOSS_IDLE_RESET: Duration = Duration::from_millis(200);
const FEEDBACK_MIN_INTERVAL: Duration = Duration::from_millis(60);
const FEEDBACK_MIN_SOURCES: u32 = 16;
// A passive endpoint and forwarded traffic need not use the local TUN MTU.
// Bound the actual frame by the UDP session limit, not by the local MTU.
// This is a datagram limit, not a guarantee about the underlay path MTU.
const MAX_SYMBOL_SIZE: usize =
    MAX_UDP_SESSION_DATAGRAM_SIZE - UDP_TUNNEL_HEADER_SIZE - wire::REPAIR_HEADER_SIZE;
const DELIVERY_WINDOW: usize = 1024;
const EARLY_PACKET_LIMIT: usize = 32;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Waiting,
    Active,
    Disabled,
    Closed,
}

struct DeliveryWindow {
    highest: Option<u64>,
    ids: Box<[Option<u64>]>,
}

impl DeliveryWindow {
    fn new() -> Self {
        Self {
            highest: None,
            ids: vec![None; DELIVERY_WINDOW].into_boxed_slice(),
        }
    }

    fn contains(&self, id: u64) -> bool {
        if self
            .highest
            .is_some_and(|highest| id < highest.saturating_sub((DELIVERY_WINDOW - 1) as u64))
        {
            return true;
        }
        let slot = id as usize % DELIVERY_WINDOW;
        self.ids[slot] == Some(id)
    }

    fn insert(&mut self, id: u64) -> bool {
        if self
            .highest
            .is_some_and(|highest| id < highest.saturating_sub((DELIVERY_WINDOW - 1) as u64))
        {
            return false;
        }
        let slot = id as usize % DELIVERY_WINDOW;
        if self.ids[slot] == Some(id) {
            return false;
        }
        self.ids[slot] = Some(id);
        self.highest = Some(self.highest.map_or(id, |highest| highest.max(id)));
        true
    }
}

struct Rx {
    decoder: codec::Decoder,
    delivered: DeliveryWindow,
    early: VecDeque<(Instant, ZCPacket)>,
    loss_tracker: LossTracker,
}

impl Rx {
    fn new() -> Self {
        Self {
            decoder: codec::Decoder::new(MAX_SYMBOL_SIZE),
            delivered: DeliveryWindow::new(),
            early: VecDeque::new(),
            loss_tracker: LossTracker::default(),
        }
    }
}

/// Reorder-immune receiver loss & burst estimator over a 128-bit sliding ID bitmap.
/// Evaluates only IDs at least `LOSS_REORDER_MARGIN` packets behind `highest_id`
/// so packet reordering (e.g. 15% jitter/reorder) never triggers false loss reports.
#[derive(Default)]
struct LossTracker {
    base_id: Option<u64>,
    highest_id: Option<u64>,
    bitmap: u128,
    last_rx: Option<Instant>,
    last_report_at: Option<Instant>,
    sources_since_report: u32,
}

impl LossTracker {
    fn record(&mut self, id: u64, now: Instant) -> Option<wire::FecFeedback> {
        let idle_reset = self
            .last_rx
            .is_some_and(|prev| now.saturating_duration_since(prev) > LOSS_IDLE_RESET);
        if idle_reset || self.highest_id.is_none() {
            self.base_id = Some(id);
            self.highest_id = Some(id);
            self.bitmap = 1;
            self.last_rx = Some(now);
            self.sources_since_report = 1;
            return None;
        }
        let highest = self.highest_id.unwrap();
        if id > highest {
            let shift = (id - highest) as usize;
            if shift >= 128 {
                self.base_id = Some(id);
                self.bitmap = 1;
            } else {
                self.bitmap = (self.bitmap << shift) | 1;
            }
            self.highest_id = Some(id);
            self.sources_since_report = self.sources_since_report.saturating_add(1);
        } else {
            let dist = (highest - id) as usize;
            if dist < 128 {
                self.bitmap |= 1u128 << dist;
            }
        }
        self.last_rx = Some(now);

        if self.sources_since_report < FEEDBACK_MIN_SOURCES {
            return None;
        }
        if self
            .last_report_at
            .is_some_and(|last| now.saturating_duration_since(last) < FEEDBACK_MIN_INTERVAL)
        {
            return None;
        }

        let highest = self.highest_id?;
        let base = self.base_id?;
        let available = highest.saturating_sub(base) as usize + 1;
        if available < LOSS_REORDER_MARGIN + LOSS_MIN_MATURE_SAMPLES {
            return None;
        }
        let mature = (available - LOSS_REORDER_MARGIN).min(LOSS_MAX_EVAL_WINDOW);
        let mut missing = 0usize;
        let mut cur_burst = 0u8;
        let mut max_burst = 0u8;
        for offset in LOSS_REORDER_MARGIN..(LOSS_REORDER_MARGIN + mature) {
            if (self.bitmap >> offset) & 1 == 0 {
                missing += 1;
                cur_burst = cur_burst.saturating_add(1);
                max_burst = max_burst.max(cur_burst);
            } else {
                cur_burst = 0;
            }
        }
        let loss_permille = ((missing * 1000) / mature) as u16;
        self.last_report_at = Some(now);
        self.sources_since_report = 0;
        Some(wire::FecFeedback {
            acked_highest: highest,
            loss_permille,
            max_burst,
            sample_count: mature.min(u8::MAX as usize) as u8,
        })
    }
}

struct State {
    phase: Phase,
    rx: Option<Rx>,
    encode_kcp: bool,
    encode_quic: bool,
    adaptive: bool,
    pending_feedback: Option<wire::FecFeedback>,
    remote_feedback: Option<(wire::FecFeedback, Instant)>,
    stats: PeerConnFecStats,
    metrics: Option<PeerConnFecMetrics>,
}

pub(crate) struct PeerConnFecMetrics {
    tx_sources: CounterHandle,
    tx_source_bytes: CounterHandle,
    tx_repairs: CounterHandle,
    tx_repair_bytes: CounterHandle,
    rx_sources: CounterHandle,
    rx_source_bytes: CounterHandle,
    rx_repairs: CounterHandle,
    rx_repair_bytes: CounterHandle,
    recovered: CounterHandle,
}

impl PeerConnFecMetrics {
    pub(crate) fn new(stats_manager: &StatsManager, network_name: String) -> Self {
        let labels = LabelSet::new().with_label_type(LabelType::NetworkName(network_name));
        let counter = |name| stats_manager.get_counter(name, labels.clone());
        Self {
            tx_sources: counter(MetricName::UdpFecSourcePacketsTx),
            tx_source_bytes: counter(MetricName::UdpFecSourceBytesTx),
            tx_repairs: counter(MetricName::UdpFecRepairPacketsTx),
            tx_repair_bytes: counter(MetricName::UdpFecRepairBytesTx),
            rx_sources: counter(MetricName::UdpFecSourcePacketsRx),
            rx_source_bytes: counter(MetricName::UdpFecSourceBytesRx),
            rx_repairs: counter(MetricName::UdpFecRepairPacketsRx),
            rx_repair_bytes: counter(MetricName::UdpFecRepairBytesRx),
            recovered: counter(MetricName::UdpFecPacketsRecovered),
        }
    }
}

pub(crate) struct PeerConnFec {
    state: Mutex<State>,
    writer_wake: Notify,
    reader_wake: AtomicWaker,
    local_features: Vec<String>,
}

impl PeerConnFec {
    pub(crate) fn new(flags: &Flags, metrics: Option<PeerConnFecMetrics>) -> Self {
        let mut local_features = vec![FEATURE.to_owned(), ADAPTIVE_FEATURE.to_owned()];
        for (enabled, feature) in [
            (flags.enable_udp_fec, ENABLED_FEATURE),
            (flags.enable_udp_fec_kcp, KCP_FEATURE),
            (flags.enable_udp_fec_quic, QUIC_FEATURE),
        ] {
            if enabled {
                local_features.push(feature.to_owned());
            }
        }
        Self {
            state: Mutex::new(State {
                phase: Phase::Waiting,
                // Every UDP connection can negotiate FEC, but ordinary
                // connections do not allocate a decoder or delivery window.
                rx: None,
                encode_kcp: flags.enable_udp_fec_kcp,
                encode_quic: flags.enable_udp_fec_quic,
                adaptive: false,
                pending_feedback: None,
                remote_feedback: None,
                stats: PeerConnFecStats::default(),
                metrics,
            }),
            writer_wake: Notify::new(),
            reader_wake: AtomicWaker::new(),
            local_features,
        }
    }

    pub(crate) fn local_features(&self) -> &[String] {
        &self.local_features
    }

    pub(crate) fn set_remote_features(&self, features: &[String]) {
        let mut state = self.state.lock();
        if state.phase != Phase::Waiting {
            return;
        }
        // Capability is independent of policy. Either endpoint can request
        // bidirectional protection, but an older peer must never see FEC frames.
        let supports = features.iter().any(|feature| feature == FEATURE);
        let requested = self
            .local_features
            .iter()
            .chain(features)
            .any(|feature| feature == ENABLED_FEATURE);
        if supports && requested {
            state.phase = Phase::Active;
            state.rx.get_or_insert_with(Rx::new);
            state.encode_kcp |= features.iter().any(|feature| feature == KCP_FEATURE);
            state.encode_quic |= features.iter().any(|feature| feature == QUIC_FEATURE);
            state.adaptive = features.iter().any(|feature| feature == ADAPTIVE_FEATURE);
            state.stats.active = true;
        } else {
            state.phase = Phase::Disabled;
            state.adaptive = false;
            state.rx = None;
        }
        drop(state);
        self.writer_wake.notify_one();
        self.reader_wake.wake();
    }

    pub(crate) fn stats(&self) -> PeerConnFecStats {
        self.state.lock().stats
    }

    fn active(&self) -> bool {
        self.state.lock().phase == Phase::Active
    }

    fn should_encode(&self, packet: &ZCPacket) -> bool {
        let Some(header) = packet.peer_manager_header() else {
            return false;
        };
        let state = self.state.lock();
        state.phase == Phase::Active
            && match header.packet_type {
                kind if kind == PacketType::Data as u8 => true,
                kind if kind == PacketType::KcpSrc as u8 || kind == PacketType::KcpDst as u8 => {
                    state.encode_kcp
                }
                kind if kind == PacketType::QuicSrc as u8 || kind == PacketType::QuicDst as u8 => {
                    state.encode_quic
                }
                _ => false,
            }
    }

    fn closed(&self) -> bool {
        self.state.lock().phase == Phase::Closed
    }

    fn close(&self) {
        let mut state = self.state.lock();
        state.phase = Phase::Closed;
        state.stats.active = false;
        state.rx = None;
        drop(state);
        self.reader_wake.wake();
        self.writer_wake.notify_one();
    }

    fn deadline(&self) -> Option<Instant> {
        let state = self.state.lock();
        let rx = state.rx.as_ref()?;
        rx.decoder
            .deadline()
            .into_iter()
            .chain(
                rx.early
                    .front()
                    .map(|(at, _)| *at + codec::RECOVERY_LIFETIME),
            )
            .min()
    }

    fn expire(&self, now: Instant) {
        let mut state = self.state.lock();
        if let Some(rx) = state.rx.as_mut() {
            rx.decoder.expire(now);
            while rx
                .early
                .front()
                .is_some_and(|(at, _)| *at + codec::RECOVERY_LIFETIME <= now)
            {
                rx.early.pop_front();
            }
        }
    }

    fn take_pending_feedback(&self) -> Option<wire::FecFeedback> {
        self.state.lock().pending_feedback.take()
    }

    fn take_remote_feedback(&self) -> Option<(wire::FecFeedback, Instant)> {
        self.state.lock().remote_feedback.take()
    }

    fn receive(&self, packet: ZCPacket, now: Instant) -> Option<PendingFecPacket> {
        let mut state = self.state.lock();
        let frame_kind = wire::classify(&packet);
        if frame_kind == wire::FrameKind::Invalid {
            state.stats.invalid_packets += 1;
            return None;
        }
        if frame_kind == wire::FrameKind::Feedback {
            if state.phase == Phase::Active && state.adaptive {
                if let Some(fb) = wire::parse_feedback(&packet) {
                    state.remote_feedback = Some((fb, now));
                    drop(state);
                    self.writer_wake.notify_one();
                } else {
                    state.stats.invalid_packets += 1;
                }
            }
            return None;
        }
        let prev_deadline = state.rx.as_ref().and_then(|rx| rx.decoder.deadline());
        let result = match state.phase {
            Phase::Active => Self::decode(&mut state, packet, now),
            Phase::Waiting => {
                // A datagram may overtake the last handshake packet. Keep a
                // bounded queue while allowing handshake/control packets through.
                if packet.tunnel_payload().len()
                    <= MAX_UDP_SESSION_DATAGRAM_SIZE - UDP_TUNNEL_HEADER_SIZE
                {
                    let rx = state.rx.get_or_insert_with(Rx::new);
                    if rx.early.len() < EARLY_PACKET_LIMIT {
                        rx.early.push_back((now, packet));
                    }
                }
                None
            }
            Phase::Disabled | Phase::Closed => None,
        };
        let next_deadline = state.rx.as_ref().and_then(|rx| rx.decoder.deadline());
        let should_wake = match (prev_deadline, next_deadline) {
            (None, Some(_)) => true,
            (Some(prev), Some(next)) if next < prev => true,
            _ => false,
        };
        drop(state);
        if should_wake {
            self.writer_wake.notify_one();
        }
        result
    }

    fn commit_authenticated(&self, meta: AuthenticatedFecMeta, now: Instant) {
        let mut state = self.state.lock();
        if state.phase != Phase::Active {
            return;
        }
        let prev_deadline = state.rx.as_ref().and_then(|rx| rx.decoder.deadline());
        let adaptive = state.adaptive;
        let Some(rx) = state.rx.as_mut() else {
            return;
        };
        rx.decoder.expire(now);
        let mut feedback_ready = false;
        match meta {
            AuthenticatedFecMeta::Source { id, peer } => {
                rx.decoder.source(id, &peer, now);
                rx.delivered.insert(id);
                if adaptive && let Some(fb) = rx.loss_tracker.record(id, now) {
                    state.pending_feedback = Some(fb);
                    feedback_ready = true;
                }
            }
            AuthenticatedFecMeta::Recovered { id } => {
                if rx.delivered.insert(id) {
                    state.stats.recovered += 1;
                    if let Some(metrics) = &state.metrics {
                        metrics.recovered.inc();
                    }
                }
            }
        }
        let next_deadline = state.rx.as_ref().and_then(|rx| rx.decoder.deadline());
        let should_wake = feedback_ready
            || match (prev_deadline, next_deadline) {
                (None, Some(_)) => true,
                (Some(prev), Some(next)) if next < prev => true,
                _ => false,
            };
        drop(state);
        if should_wake {
            self.writer_wake.notify_one();
        }
    }

    fn decode(state: &mut State, packet: ZCPacket, now: Instant) -> Option<PendingFecPacket> {
        let rx = state.rx.as_mut()?;
        rx.decoder.expire(now);
        if wire::classify(&packet) == wire::FrameKind::Source {
            let Some((id, peer)) = wire::parse_source(&packet, MAX_SYMBOL_SIZE) else {
                state.stats.invalid_packets += 1;
                return None;
            };
            state.stats.rx_sources += 1;
            if let Some(metrics) = &state.metrics {
                metrics.rx_sources.inc();
                metrics
                    .rx_source_bytes
                    .add(packet.tunnel_payload().len() as u64);
            }
            if rx.delivered.contains(id) {
                state.stats.duplicates += 1;
                return None;
            }
            let restored = wire::restore_peer(peer)?;
            Some(PendingFecPacket {
                packet: restored,
                meta: AuthenticatedFecMeta::Source {
                    id,
                    peer: peer.to_vec(),
                },
            })
        } else {
            let Some((first, count, repair, symbol)) = wire::parse_repair(&packet, MAX_SYMBOL_SIZE)
            else {
                state.stats.invalid_packets += 1;
                return None;
            };
            state.stats.rx_repairs += 1;
            if let Some(metrics) = &state.metrics {
                metrics.rx_repairs.inc();
                metrics
                    .rx_repair_bytes
                    .add(packet.tunnel_payload().len() as u64);
            }
            rx.decoder.repair(first, count, repair, symbol, now);
            None
        }
    }

    fn take_received(&self, now: Instant) -> Option<PendingFecPacket> {
        let mut state = self.state.lock();
        if state.phase != Phase::Active {
            return None;
        }
        loop {
            let rx = state.rx.as_mut()?;
            rx.decoder.expire(now);
            while let Some((id, peer, _)) = rx.decoder.take_recovered() {
                if rx.delivered.contains(id) {
                    continue;
                }
                let Some(packet) = wire::restore_peer(peer) else {
                    continue;
                };
                return Some(PendingFecPacket {
                    packet,
                    meta: AuthenticatedFecMeta::Recovered { id },
                });
            }
            let (at, packet) = rx.early.pop_front()?;
            if at + codec::RECOVERY_LIFETIME <= now {
                continue;
            }
            if let Some(pending) = Self::decode(&mut state, packet, at) {
                return Some(pending);
            }
        }
    }
}

pub(super) struct PendingFecPacket {
    pub(super) packet: ZCPacket,
    pub(super) meta: AuthenticatedFecMeta,
}

pub(super) enum AuthenticatedFecMeta {
    Source { id: u64, peer: Vec<u8> },
    Recovered { id: u64 },
}

#[cfg(test)]
mod adaptive_tests {
    use super::*;

    #[test]
    fn loss_tracker_ignores_reordering_detects_bursts_and_resets_after_idle() {
        let mut tracker = LossTracker::default();
        let t0 = Instant::now();

        // Simulate 15% packet reordering (swap every 5th pair) with 0% real loss.
        let mut fb = None;
        for i in 0..40u64 {
            let id = if i % 5 == 1 {
                i + 1
            } else if i % 5 == 2 {
                i - 1
            } else {
                i
            };
            if let Some(report) = tracker.record(id, t0 + Duration::from_millis(i * 5)) {
                fb = Some(report);
            }
        }
        let fb = fb.expect("expected feedback after >=16 sources and >=60ms");
        assert_eq!(fb.loss_permille, 0, "reordering must not report false loss");
        assert_eq!(fb.max_burst, 0);

        // Simulate a 4-packet burst drop (ids 45..49 missing), then continue to 80.
        let mut burst_fb = None;
        for id in 40..80u64 {
            if (45..49).contains(&id) {
                continue;
            }
            if let Some(report) = tracker.record(id, t0 + Duration::from_millis(id * 5)) {
                burst_fb = Some(report);
            }
        }
        let burst_fb = burst_fb.expect("expected burst feedback");
        assert!(burst_fb.loss_permille > 0);
        assert_eq!(burst_fb.max_burst, 4);

        // Idle gap > 200ms resets stale burst history cleanly.
        let t_after_idle = t0 + Duration::from_secs(2);
        let mut clean_fb = None;
        for id in 80..120u64 {
            if let Some(report) =
                tracker.record(id, t_after_idle + Duration::from_millis((id - 80) * 5))
            {
                clean_fb = Some(report);
            }
        }
        let clean_fb = clean_fb.expect("expected clean feedback after idle reset");
        assert_eq!(clean_fb.loss_permille, 0);
        assert_eq!(clean_fb.max_burst, 0);
    }
}
