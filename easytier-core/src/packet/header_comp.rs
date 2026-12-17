//! Lightweight RFC 5795 U-mode inspired L3/L4 header compression for EasyTier tunnels.
//!
//! Compresses unfragmented IPv4/IPv6 + UDP (full L3+L4) and IPv4/IPv6 + TCP (L3 only,
//! preserving TCP options/flags/seq/ack verbatim) after capability negotiation
//! (`header-comp-v1`). Sends redundant Initialization/Refresh (IR) packets with
//! per-CID generation tags so packet loss and reordering never corrupt headers.

use std::sync::LazyLock;

use dashmap::DashMap;
use parking_lot::Mutex;

use crate::config::PeerId;

pub(crate) const HEADER_COMP_FEATURE: &str = "header-comp-v1";

pub(crate) const TAIL_HEADER_IR: u8 = 0x10;
pub(crate) const TAIL_HEADER_CO_ONLY: u8 = 0x11;
pub(crate) const TAIL_HEADER_CO_PLUS_PAYLOAD: u8 = 0x12;

const CONTEXT_SLOTS: usize = 64;
const IR_INIT_COUNT: u32 = 8;
const IR_REFRESH_INTERVAL: u32 = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HeaderTemplate {
    Ipv4Udp {
        ver_ihl: u8,
        dscp_ecn: u8,
        flags_frag: [u8; 2],
        ttl: u8,
        src_ip: [u8; 4],
        dst_ip: [u8; 4],
        src_port: [u8; 2],
        dst_port: [u8; 2],
    },
    Ipv6Udp {
        ver_tc_fl: [u8; 4],
        hop_limit: u8,
        src_ip: [u8; 16],
        dst_ip: [u8; 16],
        src_port: [u8; 2],
        dst_port: [u8; 2],
    },
    Ipv4Tcp {
        ver_ihl: u8,
        dscp_ecn: u8,
        flags_frag: [u8; 2],
        ttl: u8,
        src_ip: [u8; 4],
        dst_ip: [u8; 4],
    },
    Ipv6Tcp {
        ver_tc_fl: [u8; 4],
        hop_limit: u8,
        src_ip: [u8; 16],
        dst_ip: [u8; 16],
    },
}

impl HeaderTemplate {
    pub(crate) fn orig_hdr_len(self) -> usize {
        match self {
            Self::Ipv4Udp { .. } => 28,
            Self::Ipv6Udp { .. } => 48,
            Self::Ipv4Tcp { .. } => 20,
            Self::Ipv6Tcp { .. } => 40,
        }
    }

    pub(crate) fn dynamic_len(self) -> usize {
        match self {
            Self::Ipv4Udp { .. } => 4, // ip_id (2) + udp_checksum (2)
            Self::Ipv6Udp { .. } => 2, // udp_checksum (2)
            Self::Ipv4Tcp { .. } => 2, // ip_id (2)
            Self::Ipv6Tcp { .. } => 0,
        }
    }

    fn slot_index(self) -> u8 {
        let mut h: u64 = 0xcbf29ce484222325;
        let mix = |h: &mut u64, bytes: &[u8]| {
            for &b in bytes {
                *h ^= u64::from(b);
                *h = h.wrapping_mul(0x100000001b3);
            }
        };
        match self {
            Self::Ipv4Udp {
                src_ip,
                dst_ip,
                src_port,
                dst_port,
                ..
            } => {
                mix(&mut h, &[1]);
                mix(&mut h, &src_ip);
                mix(&mut h, &dst_ip);
                mix(&mut h, &src_port);
                mix(&mut h, &dst_port);
            }
            Self::Ipv6Udp {
                src_ip,
                dst_ip,
                src_port,
                dst_port,
                ..
            } => {
                mix(&mut h, &[2]);
                mix(&mut h, &src_ip);
                mix(&mut h, &dst_ip);
                mix(&mut h, &src_port);
                mix(&mut h, &dst_port);
            }
            Self::Ipv4Tcp { src_ip, dst_ip, .. } => {
                mix(&mut h, &[3]);
                mix(&mut h, &src_ip);
                mix(&mut h, &dst_ip);
            }
            Self::Ipv6Tcp { src_ip, dst_ip, .. } => {
                mix(&mut h, &[4]);
                mix(&mut h, &src_ip);
                mix(&mut h, &dst_ip);
            }
        }
        ((h ^ (h >> 32)) as usize % CONTEXT_SLOTS) as u8
    }

    /// Parse an unfragmented IPv4/IPv6 UDP/TCP packet into (template, dynamic_bytes, inner_payload).
    pub(crate) fn extract(pkt: &[u8]) -> Option<(Self, [u8; 4], usize, &[u8])> {
        let first = *pkt.first()?;
        match first >> 4 {
            4 => {
                if pkt.len() < 20 || (first & 0x0f) != 5 {
                    return None;
                }
                let total_len = u16::from_be_bytes([pkt[2], pkt[3]]) as usize;
                if total_len != pkt.len() {
                    return None;
                }
                let flags_frag_u16 = u16::from_be_bytes([pkt[6], pkt[7]]);
                // Skip fragmented packets (MF bit or non-zero fragment offset).
                if (flags_frag_u16 & 0x3fff) != 0 {
                    return None;
                }
                let proto = pkt[9];
                let mut dyn_bytes = [0u8; 4];
                dyn_bytes[0] = pkt[4];
                dyn_bytes[1] = pkt[5];
                match proto {
                    17 => {
                        if pkt.len() < 28 {
                            return None;
                        }
                        let udp_len = u16::from_be_bytes([pkt[24], pkt[25]]) as usize;
                        if udp_len != pkt.len() - 20 {
                            return None;
                        }
                        dyn_bytes[2] = pkt[26];
                        dyn_bytes[3] = pkt[27];
                        let tpl = Self::Ipv4Udp {
                            ver_ihl: pkt[0],
                            dscp_ecn: pkt[1],
                            flags_frag: [pkt[6], pkt[7]],
                            ttl: pkt[8],
                            src_ip: [pkt[12], pkt[13], pkt[14], pkt[15]],
                            dst_ip: [pkt[16], pkt[17], pkt[18], pkt[19]],
                            src_port: [pkt[20], pkt[21]],
                            dst_port: [pkt[22], pkt[23]],
                        };
                        Some((tpl, dyn_bytes, 4, &pkt[28..]))
                    }
                    6 => {
                        if pkt.len() < 40 {
                            return None;
                        }
                        let tpl = Self::Ipv4Tcp {
                            ver_ihl: pkt[0],
                            dscp_ecn: pkt[1],
                            flags_frag: [pkt[6], pkt[7]],
                            ttl: pkt[8],
                            src_ip: [pkt[12], pkt[13], pkt[14], pkt[15]],
                            dst_ip: [pkt[16], pkt[17], pkt[18], pkt[19]],
                        };
                        Some((tpl, dyn_bytes, 2, &pkt[20..]))
                    }
                    _ => None,
                }
            }
            6 => {
                if pkt.len() < 40 {
                    return None;
                }
                let payload_len = u16::from_be_bytes([pkt[4], pkt[5]]) as usize;
                if payload_len != pkt.len() - 40 {
                    return None;
                }
                let next_hdr = pkt[6];
                let ver_tc_fl = [pkt[0], pkt[1], pkt[2], pkt[3]];
                let hop_limit = pkt[7];
                let src_ip: [u8; 16] = pkt[8..24].try_into().ok()?;
                let dst_ip: [u8; 16] = pkt[24..40].try_into().ok()?;
                match next_hdr {
                    17 => {
                        if pkt.len() < 48 {
                            return None;
                        }
                        let udp_len = u16::from_be_bytes([pkt[44], pkt[45]]) as usize;
                        if udp_len != pkt.len() - 40 {
                            return None;
                        }
                        let mut dyn_bytes = [0u8; 4];
                        dyn_bytes[0] = pkt[46];
                        dyn_bytes[1] = pkt[47];
                        let tpl = Self::Ipv6Udp {
                            ver_tc_fl,
                            hop_limit,
                            src_ip,
                            dst_ip,
                            src_port: [pkt[40], pkt[41]],
                            dst_port: [pkt[42], pkt[43]],
                        };
                        Some((tpl, dyn_bytes, 2, &pkt[48..]))
                    }
                    6 => {
                        if pkt.len() < 60 {
                            return None;
                        }
                        let tpl = Self::Ipv6Tcp {
                            ver_tc_fl,
                            hop_limit,
                            src_ip,
                            dst_ip,
                        };
                        Some((tpl, [0u8; 4], 0, &pkt[40..]))
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    pub(crate) fn restore(self, dyn_bytes: &[u8], inner: &[u8]) -> Option<Vec<u8>> {
        if dyn_bytes.len() != self.dynamic_len() {
            return None;
        }
        let mut out = Vec::with_capacity(self.orig_hdr_len() + inner.len());
        match self {
            Self::Ipv4Udp {
                ver_ihl,
                dscp_ecn,
                flags_frag,
                ttl,
                src_ip,
                dst_ip,
                src_port,
                dst_port,
            } => {
                let total_len = u16::try_from(28 + inner.len()).ok()?;
                let udp_len = u16::try_from(8 + inner.len()).ok()?;
                let mut hdr = [0u8; 20];
                hdr[0] = ver_ihl;
                hdr[1] = dscp_ecn;
                hdr[2..4].copy_from_slice(&total_len.to_be_bytes());
                hdr[4] = dyn_bytes[0];
                hdr[5] = dyn_bytes[1];
                hdr[6..8].copy_from_slice(&flags_frag);
                hdr[8] = ttl;
                hdr[9] = 17;
                hdr[12..16].copy_from_slice(&src_ip);
                hdr[16..20].copy_from_slice(&dst_ip);
                let csum = ipv4_header_checksum(&hdr);
                hdr[10..12].copy_from_slice(&csum.to_be_bytes());
                out.extend_from_slice(&hdr);
                out.extend_from_slice(&src_port);
                out.extend_from_slice(&dst_port);
                out.extend_from_slice(&udp_len.to_be_bytes());
                out.push(dyn_bytes[2]);
                out.push(dyn_bytes[3]);
                out.extend_from_slice(inner);
            }
            Self::Ipv6Udp {
                ver_tc_fl,
                hop_limit,
                src_ip,
                dst_ip,
                src_port,
                dst_port,
            } => {
                let udp_len = u16::try_from(8 + inner.len()).ok()?;
                out.extend_from_slice(&ver_tc_fl);
                out.extend_from_slice(&udp_len.to_be_bytes());
                out.push(17);
                out.push(hop_limit);
                out.extend_from_slice(&src_ip);
                out.extend_from_slice(&dst_ip);
                out.extend_from_slice(&src_port);
                out.extend_from_slice(&dst_port);
                out.extend_from_slice(&udp_len.to_be_bytes());
                out.push(dyn_bytes[0]);
                out.push(dyn_bytes[1]);
                out.extend_from_slice(inner);
            }
            Self::Ipv4Tcp {
                ver_ihl,
                dscp_ecn,
                flags_frag,
                ttl,
                src_ip,
                dst_ip,
            } => {
                let total_len = u16::try_from(20 + inner.len()).ok()?;
                let mut hdr = [0u8; 20];
                hdr[0] = ver_ihl;
                hdr[1] = dscp_ecn;
                hdr[2..4].copy_from_slice(&total_len.to_be_bytes());
                hdr[4] = dyn_bytes[0];
                hdr[5] = dyn_bytes[1];
                hdr[6..8].copy_from_slice(&flags_frag);
                hdr[8] = ttl;
                hdr[9] = 6;
                hdr[12..16].copy_from_slice(&src_ip);
                hdr[16..20].copy_from_slice(&dst_ip);
                let csum = ipv4_header_checksum(&hdr);
                hdr[10..12].copy_from_slice(&csum.to_be_bytes());
                out.extend_from_slice(&hdr);
                out.extend_from_slice(inner);
            }
            Self::Ipv6Tcp {
                ver_tc_fl,
                hop_limit,
                src_ip,
                dst_ip,
            } => {
                let payload_len = u16::try_from(inner.len()).ok()?;
                out.extend_from_slice(&ver_tc_fl);
                out.extend_from_slice(&payload_len.to_be_bytes());
                out.push(6);
                out.push(hop_limit);
                out.extend_from_slice(&src_ip);
                out.extend_from_slice(&dst_ip);
                out.extend_from_slice(inner);
            }
        }
        Some(out)
    }
}

#[inline]
fn ipv4_header_checksum(hdr: &[u8; 20]) -> u16 {
    let mut sum: u32 = 0;
    for chunk in hdr.chunks_exact(2) {
        sum += u32::from(u16::from_be_bytes([chunk[0], chunk[1]]));
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

#[derive(Clone, Copy)]
struct TxSlot {
    template: Option<HeaderTemplate>,
    epoch: u8,
    sent: u32,
}

impl Default for TxSlot {
    fn default() -> Self {
        Self {
            template: None,
            epoch: 0,
            sent: 0,
        }
    }
}

#[derive(Clone, Copy, Default)]
struct RxSlot {
    template: Option<HeaderTemplate>,
    epoch: u8,
}

struct TxTable {
    slots: [TxSlot; CONTEXT_SLOTS],
}

impl Default for TxTable {
    fn default() -> Self {
        Self {
            slots: [TxSlot::default(); CONTEXT_SLOTS],
        }
    }
}

struct RxTable {
    slots: [RxSlot; CONTEXT_SLOTS],
}

impl Default for RxTable {
    fn default() -> Self {
        Self {
            slots: [RxSlot::default(); CONTEXT_SLOTS],
        }
    }
}

pub(crate) enum HeaderCompDecision<'a> {
    Ir {
        cid: u8,
        epoch: u8,
    },
    Co {
        cid: u8,
        epoch: u8,
        dyn_bytes: [u8; 4],
        dyn_len: usize,
        inner: &'a [u8],
    },
}

pub(crate) struct HeaderCompTables {
    tx: DashMap<(PeerId, PeerId), Mutex<TxTable>>,
    rx: DashMap<(PeerId, PeerId), Mutex<RxTable>>,
}

impl HeaderCompTables {
    pub(crate) fn new() -> Self {
        Self {
            tx: DashMap::new(),
            rx: DashMap::new(),
        }
    }

    pub(crate) fn classify_tx<'a>(
        &self,
        from_peer_id: PeerId,
        dst_peer_id: PeerId,
        pkt: &'a [u8],
    ) -> Option<HeaderCompDecision<'a>> {
        let (tpl, dyn_bytes, dyn_len, inner) = HeaderTemplate::extract(pkt)?;
        let cid = tpl.slot_index();
        let entry = self.tx.entry((from_peer_id, dst_peer_id)).or_default();
        let mut table = entry.lock();
        let slot = &mut table.slots[cid as usize];
        if slot.template != Some(tpl) {
            slot.template = Some(tpl);
            slot.epoch = slot.epoch.wrapping_add(1);
            slot.sent = 0;
        }
        let sent = slot.sent;
        slot.sent = slot.sent.wrapping_add(1);
        let epoch = slot.epoch;
        let send_ir =
            sent < IR_INIT_COUNT || sent == 12 || sent == 20 || (sent % IR_REFRESH_INTERVAL == 0);
        if send_ir {
            Some(HeaderCompDecision::Ir { cid, epoch })
        } else {
            Some(HeaderCompDecision::Co {
                cid,
                epoch,
                dyn_bytes,
                dyn_len,
                inner,
            })
        }
    }

    pub(crate) fn install_rx(
        &self,
        from_peer_id: PeerId,
        to_peer_id: PeerId,
        cid: u8,
        epoch: u8,
        full_pkt: &[u8],
    ) -> bool {
        if usize::from(cid) >= CONTEXT_SLOTS {
            return false;
        }
        let Some((tpl, _, _, _)) = HeaderTemplate::extract(full_pkt) else {
            return false;
        };
        let entry = self.rx.entry((from_peer_id, to_peer_id)).or_default();
        let mut table = entry.lock();
        table.slots[cid as usize] = RxSlot {
            template: Some(tpl),
            epoch,
        };
        true
    }

    pub(crate) fn lookup_rx(
        &self,
        from_peer_id: PeerId,
        to_peer_id: PeerId,
        cid: u8,
        epoch: u8,
    ) -> Option<HeaderTemplate> {
        if usize::from(cid) >= CONTEXT_SLOTS {
            return None;
        }
        let entry = self.rx.get(&(from_peer_id, to_peer_id))?;
        let table = entry.lock();
        let slot = table.slots[cid as usize];
        (slot.epoch == epoch).then_some(slot.template).flatten()
    }
}

pub(crate) static GLOBAL_HEADER_COMP: LazyLock<HeaderCompTables> =
    LazyLock::new(HeaderCompTables::new);

#[cfg(test)]
mod tests {
    use super::*;

    fn build_ipv4_udp(ip_id: u16, payload: &[u8]) -> Vec<u8> {
        let total_len = (28 + payload.len()) as u16;
        let udp_len = (8 + payload.len()) as u16;
        let mut hdr = [0u8; 20];
        hdr[0] = 0x45;
        hdr[1] = 0x00;
        hdr[2..4].copy_from_slice(&total_len.to_be_bytes());
        hdr[4..6].copy_from_slice(&ip_id.to_be_bytes());
        hdr[6..8].copy_from_slice(&0x4000u16.to_be_bytes());
        hdr[8] = 64;
        hdr[9] = 17;
        hdr[12..16].copy_from_slice(&[10, 77, 0, 1]);
        hdr[16..20].copy_from_slice(&[10, 77, 0, 2]);
        let csum = ipv4_header_checksum(&hdr);
        hdr[10..12].copy_from_slice(&csum.to_be_bytes());
        let mut pkt = hdr.to_vec();
        pkt.extend_from_slice(&53000u16.to_be_bytes());
        pkt.extend_from_slice(&53u16.to_be_bytes());
        pkt.extend_from_slice(&udp_len.to_be_bytes());
        pkt.extend_from_slice(&0x1234u16.to_be_bytes());
        pkt.extend_from_slice(payload);
        pkt
    }

    fn build_ipv6_udp(payload: &[u8]) -> Vec<u8> {
        let udp_len = (8 + payload.len()) as u16;
        let mut pkt = Vec::with_capacity(48 + payload.len());
        pkt.extend_from_slice(&[0x60, 0x00, 0x12, 0x34]);
        pkt.extend_from_slice(&udp_len.to_be_bytes());
        pkt.push(17);
        pkt.push(64);
        pkt.extend_from_slice(&[0xfd, 0x77, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        pkt.extend_from_slice(&[0xfd, 0x77, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
        pkt.extend_from_slice(&40001u16.to_be_bytes());
        pkt.extend_from_slice(&9000u16.to_be_bytes());
        pkt.extend_from_slice(&udp_len.to_be_bytes());
        pkt.extend_from_slice(&0xabcdu16.to_be_bytes());
        pkt.extend_from_slice(payload);
        pkt
    }

    fn build_ipv6_tcp(tcp_and_payload: &[u8]) -> Vec<u8> {
        let mut pkt = Vec::with_capacity(40 + tcp_and_payload.len());
        pkt.extend_from_slice(&[0x60, 0x00, 0x00, 0x01]);
        pkt.extend_from_slice(&(tcp_and_payload.len() as u16).to_be_bytes());
        pkt.push(6);
        pkt.push(64);
        pkt.extend_from_slice(&[0xfd, 0x77, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        pkt.extend_from_slice(&[0xfd, 0x77, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
        pkt.extend_from_slice(tcp_and_payload);
        pkt
    }

    #[test]
    fn rohc_header_compression_roundtrips_ipv4_ipv6_udp_and_tcp_bit_exact() {
        let tables = HeaderCompTables::new();
        let peer_a = 100u32;
        let peer_b = 200u32;

        // IPv6+UDP: 48B header shrinks to 4B (44B saved)
        let v6_udp = build_ipv6_udp(&[0x5a; 96]);
        let mut cid_epoch = None;
        for i in 0..10 {
            match tables.classify_tx(peer_a, peer_b, &v6_udp).unwrap() {
                HeaderCompDecision::Ir { cid, epoch } => {
                    assert!(i < IR_INIT_COUNT);
                    assert!(tables.install_rx(peer_a, peer_b, cid, epoch, &v6_udp));
                    cid_epoch = Some((cid, epoch));
                }
                HeaderCompDecision::Co {
                    cid,
                    epoch,
                    dyn_bytes,
                    dyn_len,
                    inner,
                } => {
                    assert_eq!(Some((cid, epoch)), cid_epoch);
                    assert_eq!(dyn_len, 2);
                    assert_eq!(inner.len(), 96);
                    let tpl = tables.lookup_rx(peer_a, peer_b, cid, epoch).unwrap();
                    let restored = tpl.restore(&dyn_bytes[..dyn_len], inner).unwrap();
                    assert_eq!(restored, v6_udp);
                }
            }
        }

        // IPv4+UDP: 28B header shrinks to 6B (22B saved) with changing ip_id
        for i in 0..10u16 {
            let v4_udp = build_ipv4_udp(1000 + i, b"dns-query-payload-12345");
            match tables.classify_tx(peer_a, peer_b, &v4_udp).unwrap() {
                HeaderCompDecision::Ir { cid, epoch } => {
                    assert!(tables.install_rx(peer_a, peer_b, cid, epoch, &v4_udp));
                }
                HeaderCompDecision::Co {
                    cid,
                    epoch,
                    dyn_bytes,
                    dyn_len,
                    inner,
                } => {
                    assert_eq!(dyn_len, 4);
                    let tpl = tables.lookup_rx(peer_a, peer_b, cid, epoch).unwrap();
                    let restored = tpl.restore(&dyn_bytes[..dyn_len], inner).unwrap();
                    assert_eq!(restored, v4_udp);
                }
            }
        }

        // IPv6+TCP: 40B IP header shrinks to 2B (38B saved) preserving TCP header verbatim
        let tcp_seg = vec![0x33; 64];
        let v6_tcp = build_ipv6_tcp(&tcp_seg);
        for _ in 0..10 {
            match tables.classify_tx(peer_a, peer_b, &v6_tcp).unwrap() {
                HeaderCompDecision::Ir { cid, epoch } => {
                    assert!(tables.install_rx(peer_a, peer_b, cid, epoch, &v6_tcp));
                }
                HeaderCompDecision::Co {
                    cid,
                    epoch,
                    dyn_bytes,
                    dyn_len,
                    inner,
                } => {
                    assert_eq!(dyn_len, 0);
                    let tpl = tables.lookup_rx(peer_a, peer_b, cid, epoch).unwrap();
                    let restored = tpl.restore(&dyn_bytes[..dyn_len], inner).unwrap();
                    assert_eq!(restored, v6_tcp);
                }
            }
        }
    }
}
