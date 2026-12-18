//! 路径 MTU 适配：双栈 TCP SYN/SYN-ACK MSS 钳制与主动 ICMP Too Big 反馈。

use std::net::{Ipv4Addr, Ipv6Addr};

use super::ip::{
    IP_PROTO_ICMP, IP_PROTO_ICMPV6, IP_PROTO_TCP, IPV6_AUTHENTICATION, IPV6_DESTINATION_OPTIONS,
    IPV6_FRAGMENT, IPV6_HOP_BY_HOP, IPV6_ROUTING,
};

/// 节点未显式指定 MTU 时使用的默认虚拟网卡基础 MTU。
pub const DEFAULT_TUN_MTU: u16 = 1380;
/// RFC 791 规定的 IPv4 最小路径 MTU。
pub const IPV4_MIN_MTU: u16 = 576;
/// RFC 8200 规定的 IPv6 最小链路 MTU。
pub const IPV6_MIN_MTU: u16 = 1280;
/// TCP MSS 钳制下限，确保极端窄链路下仍保留有效分段空间。
pub const MIN_TCP_MSS: u16 = 536;

const IPV4_MIN_HEADER_LEN: usize = 20;
const IPV6_HEADER_LEN: usize = 40;
const TCP_MIN_HEADER_LEN: usize = 20;
const TCP_FLAG_SYN: u8 = 0x02;
const TCP_OPT_EOL: u8 = 0;
const TCP_OPT_NOP: u8 = 1;
const TCP_OPT_MSS: u8 = 2;
const TCP_OPT_MSS_LEN: usize = 4;

const ICMP_HEADER_LEN: usize = 8;
const ICMP_TYPE_DEST_UNREACHABLE: u8 = 3;
const ICMP_CODE_FRAG_NEEDED: u8 = 4;
const ICMPV6_TYPE_PACKET_TOO_BIG: u8 = 2;
const ICMPV6_CODE_PACKET_TOO_BIG: u8 = 0;

/// RFC 1812 第 4.3.2.3 节要求 ICMPv4 差错报文总长不超过 576 字节。
const IPV4_ICMP_MAX_PACKET_LEN: usize = 576;
/// RFC 4443 第 3.2 节要求 ICMPv6 Packet Too Big 报文总长不超过 1280 字节。
const IPV6_ICMP_MAX_PACKET_LEN: usize = 1280;

/// 根据节点配置计算虚拟网卡有效 MTU（扣除加密尾与独立 UDP FEC 封装开销）。
pub fn effective_tun_mtu(
    configured_mtu: u32,
    enable_encryption: bool,
    enable_udp_fec: bool,
) -> u16 {
    let mut effective = if configured_mtu == 0 {
        u32::from(DEFAULT_TUN_MTU)
    } else {
        configured_mtu
    };
    if enable_encryption {
        effective = effective.saturating_sub(super::StandardAeadTail::SIZE as u32);
    }
    if enable_udp_fec {
        effective = effective.saturating_sub(super::FEC_MAX_OVERHEAD as u32);
    }
    effective.clamp(u32::from(IPV4_MIN_MTU), u32::from(u16::MAX)) as u16
}

/// 结合虚拟网卡配置 MTU 与 DPLPMTUD 动态探测到的链路有效 PMTU，取较小值作为路径 MTU。
pub fn effective_path_mtu(configured_tun_mtu: u16, peer_pmtu: Option<u16>) -> u16 {
    match peer_pmtu {
        Some(pmtu) if pmtu > 0 => configured_tun_mtu.min(pmtu).max(IPV4_MIN_MTU),
        _ => configured_tun_mtu.max(IPV4_MIN_MTU),
    }
}

/// 对明文 IPv4/IPv6 的 TCP SYN 与 SYN-ACK 报文执行原地 MSS 钳制。
///
/// 仅当报文携带 TCP SYN 标志且原 MSS 大于 `path_mtu` 对应的安全上限时才原地改写，
/// 并使用 RFC 1624 增量校验和算法同步更新 TCP 校验和，避免对非 SYN 流量产生额外开销。
pub fn clamp_tcp_mss(ip_packet: &mut [u8], path_mtu: u16) -> bool {
    let Some(&first_byte) = ip_packet.first() else {
        return false;
    };
    match first_byte >> 4 {
        4 => clamp_ipv4_tcp_mss(ip_packet, path_mtu),
        6 => clamp_ipv6_tcp_mss(ip_packet, path_mtu),
        _ => false,
    }
}

/// 当待发出的明文 IPv4（DF=1）或 IPv6 报文超过路径 MTU 时，构造对应的 ICMP Too Big 回包。
///
/// - IPv4：按 RFC 1191 / RFC 1812 构造 Type 3 Code 4（Fragmentation Needed）。
/// - IPv6：按 RFC 4443 构造 Type 2 Code 0（Packet Too Big），通告 MTU 不低于 1280 字节。
/// - 差错报文源地址统一使用原报文目的地址，因为回包通过本地 TUN 注入内核入向路径：
///   若使用本机 TUN IP，Linux 内核在 `accept_local=0` 下会将其视为 martian source 直接丢弃，
///   使用原目的地址则可同时通过本机发包与子网代理转发场景的 `accept_local` 与严格 `rp_filter` 校验。
/// - 严格遵守差错报文防环路与防放大约束，不对 ICMP 差错报文、分片尾部或组播/广播回包。
pub fn build_icmp_too_big(ip_packet: &[u8], path_mtu: u16) -> Option<Vec<u8>> {
    let version = ip_packet.first()? >> 4;
    match version {
        4 => build_ipv4_frag_needed(ip_packet, path_mtu),
        6 => build_ipv6_packet_too_big(ip_packet, path_mtu),
        _ => None,
    }
}

fn clamp_ipv4_tcp_mss(ip_packet: &mut [u8], path_mtu: u16) -> bool {
    if ip_packet.len() < IPV4_MIN_HEADER_LEN + TCP_MIN_HEADER_LEN {
        return false;
    }
    if ip_packet[9] != IP_PROTO_TCP {
        return false;
    }
    // 非首片分片不包含 TCP 首部，直接跳过。
    let frag_offset = u16::from_be_bytes([ip_packet[6], ip_packet[7]]) & 0x1fff;
    if frag_offset != 0 {
        return false;
    }

    let ip_hdr_len = usize::from(ip_packet[0] & 0x0f) * 4;
    let total_len = usize::from(u16::from_be_bytes([ip_packet[2], ip_packet[3]]));
    if ip_hdr_len < IPV4_MIN_HEADER_LEN
        || total_len < ip_hdr_len + TCP_MIN_HEADER_LEN
        || total_len > ip_packet.len()
    {
        return false;
    }

    let header_overhead = u16::try_from(ip_hdr_len + TCP_MIN_HEADER_LEN).unwrap_or(u16::MAX);
    let max_mss = path_mtu.saturating_sub(header_overhead).max(MIN_TCP_MSS);
    clamp_tcp_segment_mss(&mut ip_packet[ip_hdr_len..total_len], max_mss)
}

fn clamp_ipv6_tcp_mss(ip_packet: &mut [u8], path_mtu: u16) -> bool {
    let Some((protocol, tcp_offset, payload_end, is_non_initial_fragment)) =
        locate_ipv6_upper_layer(ip_packet)
    else {
        return false;
    };
    if is_non_initial_fragment
        || protocol != IP_PROTO_TCP
        || payload_end < tcp_offset + TCP_MIN_HEADER_LEN
    {
        return false;
    }

    let header_overhead = u16::try_from(tcp_offset + TCP_MIN_HEADER_LEN).unwrap_or(u16::MAX);
    let max_mss = path_mtu.saturating_sub(header_overhead).max(MIN_TCP_MSS);
    clamp_tcp_segment_mss(&mut ip_packet[tcp_offset..payload_end], max_mss)
}

fn clamp_tcp_segment_mss(tcp: &mut [u8], max_mss: u16) -> bool {
    if tcp.len() < TCP_MIN_HEADER_LEN || (tcp[13] & TCP_FLAG_SYN) == 0 {
        return false;
    }

    let tcp_hdr_len = usize::from(tcp[12] >> 4) * 4;
    if tcp_hdr_len <= TCP_MIN_HEADER_LEN || tcp_hdr_len > tcp.len() {
        return false;
    }

    let mut opt_idx = TCP_MIN_HEADER_LEN;
    while opt_idx < tcp_hdr_len {
        match tcp[opt_idx] {
            TCP_OPT_EOL => break,
            TCP_OPT_NOP => opt_idx += 1,
            TCP_OPT_MSS => {
                if opt_idx + TCP_OPT_MSS_LEN > tcp_hdr_len
                    || usize::from(tcp[opt_idx + 1]) != TCP_OPT_MSS_LEN
                {
                    break;
                }
                let val_offset = opt_idx + 2;
                let current_mss = u16::from_be_bytes([tcp[val_offset], tcp[val_offset + 1]]);
                if current_mss <= max_mss {
                    return false;
                }

                let mut checksum = u16::from_be_bytes([tcp[16], tcp[17]]);
                if val_offset % 2 == 0 {
                    tcp[val_offset..val_offset + 2].copy_from_slice(&max_mss.to_be_bytes());
                    checksum = incremental_checksum_update(checksum, current_mss, max_mss);
                } else {
                    // 当 MSS 选项因前置 NOP 落在奇数偏移时，值横跨两个 16 位校验字，需分别增量更新。
                    let old_word0 = u16::from_be_bytes([tcp[val_offset - 1], tcp[val_offset]]);
                    let old_word1 = u16::from_be_bytes([
                        tcp[val_offset + 1],
                        tcp.get(val_offset + 2).copied().unwrap_or(0),
                    ]);
                    tcp[val_offset..val_offset + 2].copy_from_slice(&max_mss.to_be_bytes());
                    let new_word0 = u16::from_be_bytes([tcp[val_offset - 1], tcp[val_offset]]);
                    let new_word1 = u16::from_be_bytes([
                        tcp[val_offset + 1],
                        tcp.get(val_offset + 2).copied().unwrap_or(0),
                    ]);
                    checksum = incremental_checksum_update(checksum, old_word0, new_word0);
                    checksum = incremental_checksum_update(checksum, old_word1, new_word1);
                }
                tcp[16..18].copy_from_slice(&checksum.to_be_bytes());
                return true;
            }
            _ => {
                if opt_idx + 1 >= tcp_hdr_len {
                    break;
                }
                let opt_len = usize::from(tcp[opt_idx + 1]);
                if opt_len < 2 || opt_idx + opt_len > tcp_hdr_len {
                    break;
                }
                opt_idx += opt_len;
            }
        }
    }

    false
}

fn build_ipv4_frag_needed(ip_packet: &[u8], path_mtu: u16) -> Option<Vec<u8>> {
    if ip_packet.len() < IPV4_MIN_HEADER_LEN {
        return None;
    }

    let ip_hdr_len = usize::from(ip_packet[0] & 0x0f) * 4;
    let total_len = usize::from(u16::from_be_bytes([ip_packet[2], ip_packet[3]]));
    if ip_hdr_len < IPV4_MIN_HEADER_LEN || total_len < ip_hdr_len || total_len > ip_packet.len() {
        return None;
    }

    let effective_mtu = path_mtu.max(IPV4_MIN_MTU);
    if total_len <= usize::from(effective_mtu) {
        return None;
    }

    let flags_frag = u16::from_be_bytes([ip_packet[6], ip_packet[7]]);
    let dont_fragment = (flags_frag & 0x4000) != 0;
    let frag_offset = flags_frag & 0x1fff;
    if !dont_fragment || frag_offset != 0 {
        return None;
    }

    let orig_src = Ipv4Addr::new(ip_packet[12], ip_packet[13], ip_packet[14], ip_packet[15]);
    let orig_dst = Ipv4Addr::new(ip_packet[16], ip_packet[17], ip_packet[18], ip_packet[19]);
    if orig_src.is_unspecified()
        || orig_src.is_broadcast()
        || orig_src.is_multicast()
        || orig_src.is_loopback()
        || orig_dst.is_broadcast()
        || orig_dst.is_multicast()
    {
        return None;
    }

    // RFC 1122 第 3.2.2 节：禁止针对 ICMP 差错报文再次发送 ICMP 差错报文。
    if ip_packet[9] == IP_PROTO_ICMP {
        let icmp_type = *ip_packet.get(ip_hdr_len)?;
        if is_ipv4_icmp_error_type(icmp_type) {
            return None;
        }
    }

    // 注入本地 TUN 入向路径时必须使用远端目的地址，避免本机内核因 accept_local=0 将本机 IP 视作 martian 丢弃。
    let icmp_src = orig_dst;

    let max_quote_len = IPV4_ICMP_MAX_PACKET_LEN - IPV4_MIN_HEADER_LEN - ICMP_HEADER_LEN;
    let quote_len = total_len.min(max_quote_len);
    let reply_total_len = IPV4_MIN_HEADER_LEN + ICMP_HEADER_LEN + quote_len;

    let mut reply = vec![0u8; reply_total_len];
    reply[0] = 0x45;
    reply[1] = 0;
    reply[2..4].copy_from_slice(&(reply_total_len as u16).to_be_bytes());
    reply[4..6].copy_from_slice(&0u16.to_be_bytes());
    reply[6..8].copy_from_slice(&0x4000u16.to_be_bytes());
    reply[8] = 64;
    reply[9] = IP_PROTO_ICMP;
    reply[12..16].copy_from_slice(&icmp_src.octets());
    reply[16..20].copy_from_slice(&orig_src.octets());
    let ip_checksum = internet_checksum(&reply[..IPV4_MIN_HEADER_LEN]);
    reply[10..12].copy_from_slice(&ip_checksum.to_be_bytes());

    let icmp = &mut reply[IPV4_MIN_HEADER_LEN..];
    icmp[0] = ICMP_TYPE_DEST_UNREACHABLE;
    icmp[1] = ICMP_CODE_FRAG_NEEDED;
    icmp[6..8].copy_from_slice(&effective_mtu.to_be_bytes());
    icmp[ICMP_HEADER_LEN..].copy_from_slice(&ip_packet[..quote_len]);
    let icmp_checksum = internet_checksum(icmp);
    icmp[2..4].copy_from_slice(&icmp_checksum.to_be_bytes());

    Some(reply)
}

fn build_ipv6_packet_too_big(ip_packet: &[u8], path_mtu: u16) -> Option<Vec<u8>> {
    let (protocol, upper_offset, total_len, is_non_initial_fragment) =
        locate_ipv6_upper_layer(ip_packet)?;

    // RFC 4443 / RFC 8200：ICMPv6 Packet Too Big 通告的 MTU 不得小于 1280 字节。
    let effective_mtu_v6 = path_mtu.max(IPV6_MIN_MTU);
    if total_len <= usize::from(effective_mtu_v6) {
        return None;
    }

    let orig_src = Ipv6Addr::from(<[u8; 16]>::try_from(&ip_packet[8..24]).ok()?);
    let orig_dst = Ipv6Addr::from(<[u8; 16]>::try_from(&ip_packet[24..40]).ok()?);
    if orig_src.is_unspecified()
        || orig_src.is_multicast()
        || orig_src.is_loopback()
        || orig_dst.is_multicast()
    {
        return None;
    }

    // RFC 4443 第 2.4 节：禁止针对 ICMPv6 差错报文（Type < 128）再次发送 ICMPv6 差错报文。
    if !is_non_initial_fragment && protocol == IP_PROTO_ICMPV6 {
        let icmpv6_type = *ip_packet.get(upper_offset)?;
        if icmpv6_type < 128 {
            return None;
        }
    }

    // 注入本地 TUN 入向路径时使用远端目的地址，确保本机发包与转发流量均可通过内核源地址校验。
    let icmp_src = orig_dst;

    let max_quote_len = IPV6_ICMP_MAX_PACKET_LEN - IPV6_HEADER_LEN - ICMP_HEADER_LEN;
    let quote_len = total_len.min(max_quote_len);
    let icmp_len = ICMP_HEADER_LEN + quote_len;
    let reply_total_len = IPV6_HEADER_LEN + icmp_len;

    let mut reply = vec![0u8; reply_total_len];
    reply[0] = 0x60;
    reply[4..6].copy_from_slice(&(icmp_len as u16).to_be_bytes());
    reply[6] = IP_PROTO_ICMPV6;
    reply[7] = 64;
    reply[8..24].copy_from_slice(&icmp_src.octets());
    reply[24..40].copy_from_slice(&orig_src.octets());

    let icmp = &mut reply[IPV6_HEADER_LEN..];
    icmp[0] = ICMPV6_TYPE_PACKET_TOO_BIG;
    icmp[1] = ICMPV6_CODE_PACKET_TOO_BIG;
    icmp[4..8].copy_from_slice(&u32::from(effective_mtu_v6).to_be_bytes());
    icmp[ICMP_HEADER_LEN..].copy_from_slice(&ip_packet[..quote_len]);

    let icmp_checksum = ipv6_upper_layer_checksum(icmp_src, orig_src, IP_PROTO_ICMPV6, icmp);
    icmp[2..4].copy_from_slice(&icmp_checksum.to_be_bytes());

    Some(reply)
}

fn locate_ipv6_upper_layer(ip_packet: &[u8]) -> Option<(u8, usize, usize, bool)> {
    if ip_packet.len() < IPV6_HEADER_LEN {
        return None;
    }

    let payload_len = usize::from(u16::from_be_bytes([ip_packet[4], ip_packet[5]]));
    let total_len = IPV6_HEADER_LEN.checked_add(payload_len)?;
    if total_len > ip_packet.len() {
        return None;
    }

    let mut protocol = ip_packet[6];
    let mut offset = IPV6_HEADER_LEN;
    let mut is_non_initial_fragment = false;
    let mut saw_fragment_header = false;

    loop {
        match protocol {
            IPV6_HOP_BY_HOP | IPV6_ROUTING | IPV6_DESTINATION_OPTIONS => {
                let header = ip_packet.get(offset..total_len)?;
                let header_len = usize::from(*header.get(1)?);
                let extension_len = (header_len + 1) * 8;
                let next_offset = offset.checked_add(extension_len)?;
                if next_offset > total_len {
                    return None;
                }
                protocol = header[0];
                offset = next_offset;
            }
            IPV6_AUTHENTICATION => {
                let header = ip_packet.get(offset..total_len)?;
                let header_len = usize::from(*header.get(1)?);
                let extension_len = (header_len + 2) * 4;
                let next_offset = offset.checked_add(extension_len)?;
                if next_offset > total_len {
                    return None;
                }
                protocol = header[0];
                offset = next_offset;
            }
            IPV6_FRAGMENT => {
                if saw_fragment_header {
                    return None;
                }
                saw_fragment_header = true;
                let next_offset = offset.checked_add(8)?;
                if next_offset > total_len {
                    return None;
                }
                let header = &ip_packet[offset..next_offset];
                let fragment_field = u16::from_be_bytes([header[2], header[3]]);
                is_non_initial_fragment = (fragment_field & 0xfff8) != 0;
                protocol = header[0];
                offset = next_offset;
                if is_non_initial_fragment {
                    break;
                }
            }
            _ => break,
        }
    }

    Some((protocol, offset, total_len, is_non_initial_fragment))
}

fn is_ipv4_icmp_error_type(icmp_type: u8) -> bool {
    matches!(icmp_type, 3 | 4 | 5 | 11 | 12)
}

/// RFC 1624 式 (3) 增量校验和更新：仅依据被修改的单个 16 位字更新原校验和。
fn incremental_checksum_update(old_checksum: u16, old_value: u16, new_value: u16) -> u16 {
    let mut sum = u32::from(!old_checksum) + u32::from(!old_value) + u32::from(new_value);
    while (sum >> 16) != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

fn accumulate_checksum_words(mut sum: u32, data: &[u8]) -> u32 {
    let mut chunks = data.chunks_exact(2);
    for chunk in &mut chunks {
        sum += u32::from(u16::from_be_bytes([chunk[0], chunk[1]]));
    }
    if let Some(&last) = chunks.remainder().first() {
        sum += u32::from(u16::from_be_bytes([last, 0]));
    }
    sum
}

fn finalize_checksum(mut sum: u32) -> u16 {
    while (sum >> 16) != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

fn internet_checksum(data: &[u8]) -> u16 {
    finalize_checksum(accumulate_checksum_words(0, data))
}

fn ipv6_upper_layer_checksum(src: Ipv6Addr, dst: Ipv6Addr, next_header: u8, payload: &[u8]) -> u16 {
    let mut sum = 0u32;
    sum = accumulate_checksum_words(sum, &src.octets());
    sum = accumulate_checksum_words(sum, &dst.octets());
    sum = accumulate_checksum_words(sum, &(payload.len() as u32).to_be_bytes());
    sum += u32::from(next_header);
    sum = accumulate_checksum_words(sum, payload);
    finalize_checksum(sum)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ipv4_tcp_checksum(src: Ipv4Addr, dst: Ipv4Addr, tcp: &[u8]) -> u16 {
        let mut sum = 0u32;
        sum = accumulate_checksum_words(sum, &src.octets());
        sum = accumulate_checksum_words(sum, &dst.octets());
        sum += u32::from(IP_PROTO_TCP);
        sum += tcp.len() as u32;
        sum = accumulate_checksum_words(sum, tcp);
        finalize_checksum(sum)
    }

    fn build_ipv4_tcp_packet(
        src: Ipv4Addr,
        dst: Ipv4Addr,
        tcp_flags: u8,
        tcp_options: &[u8],
        payload: &[u8],
    ) -> Vec<u8> {
        assert_eq!(tcp_options.len() % 4, 0);
        let tcp_hdr_len = TCP_MIN_HEADER_LEN + tcp_options.len();
        let tcp_len = tcp_hdr_len + payload.len();
        let total_len = IPV4_MIN_HEADER_LEN + tcp_len;
        let mut packet = vec![0u8; total_len];

        packet[0] = 0x45;
        packet[2..4].copy_from_slice(&(total_len as u16).to_be_bytes());
        packet[6..8].copy_from_slice(&0x4000u16.to_be_bytes());
        packet[8] = 64;
        packet[9] = IP_PROTO_TCP;
        packet[12..16].copy_from_slice(&src.octets());
        packet[16..20].copy_from_slice(&dst.octets());
        let ip_csum = internet_checksum(&packet[..IPV4_MIN_HEADER_LEN]);
        packet[10..12].copy_from_slice(&ip_csum.to_be_bytes());

        let tcp = &mut packet[IPV4_MIN_HEADER_LEN..];
        tcp[0..2].copy_from_slice(&51234u16.to_be_bytes());
        tcp[2..4].copy_from_slice(&443u16.to_be_bytes());
        tcp[12] = ((tcp_hdr_len / 4) as u8) << 4;
        tcp[13] = tcp_flags;
        tcp[14..16].copy_from_slice(&65535u16.to_be_bytes());
        tcp[TCP_MIN_HEADER_LEN..tcp_hdr_len].copy_from_slice(tcp_options);
        tcp[tcp_hdr_len..].copy_from_slice(payload);
        let tcp_csum = ipv4_tcp_checksum(src, dst, tcp);
        tcp[16..18].copy_from_slice(&tcp_csum.to_be_bytes());

        packet
    }

    fn build_ipv6_tcp_packet(
        src: Ipv6Addr,
        dst: Ipv6Addr,
        tcp_flags: u8,
        tcp_options: &[u8],
        payload: &[u8],
        with_hop_by_hop_ext: bool,
    ) -> Vec<u8> {
        assert_eq!(tcp_options.len() % 4, 0);
        let ext_len = if with_hop_by_hop_ext { 8 } else { 0 };
        let tcp_hdr_len = TCP_MIN_HEADER_LEN + tcp_options.len();
        let tcp_len = tcp_hdr_len + payload.len();
        let ipv6_payload_len = ext_len + tcp_len;
        let mut packet = vec![0u8; IPV6_HEADER_LEN + ipv6_payload_len];

        packet[0] = 0x60;
        packet[4..6].copy_from_slice(&(ipv6_payload_len as u16).to_be_bytes());
        packet[6] = if with_hop_by_hop_ext {
            IPV6_HOP_BY_HOP
        } else {
            IP_PROTO_TCP
        };
        packet[7] = 64;
        packet[8..24].copy_from_slice(&src.octets());
        packet[24..40].copy_from_slice(&dst.octets());

        if with_hop_by_hop_ext {
            packet[IPV6_HEADER_LEN] = IP_PROTO_TCP;
            packet[IPV6_HEADER_LEN + 1] = 0; // 8 字节扩展头
        }

        let tcp_start = IPV6_HEADER_LEN + ext_len;
        let tcp = &mut packet[tcp_start..];
        tcp[0..2].copy_from_slice(&51234u16.to_be_bytes());
        tcp[2..4].copy_from_slice(&443u16.to_be_bytes());
        tcp[12] = ((tcp_hdr_len / 4) as u8) << 4;
        tcp[13] = tcp_flags;
        tcp[14..16].copy_from_slice(&65535u16.to_be_bytes());
        tcp[TCP_MIN_HEADER_LEN..tcp_hdr_len].copy_from_slice(tcp_options);
        tcp[tcp_hdr_len..].copy_from_slice(payload);
        let tcp_csum = ipv6_upper_layer_checksum(src, dst, IP_PROTO_TCP, tcp);
        tcp[16..18].copy_from_slice(&tcp_csum.to_be_bytes());

        packet
    }

    #[test]
    fn effective_tun_mtu_matches_encryption_and_fec_overhead() {
        assert_eq!(effective_tun_mtu(0, false, false), 1380);
        assert_eq!(effective_tun_mtu(1380, true, false), 1352);
        assert_eq!(effective_tun_mtu(1380, false, true), 1364);
        assert_eq!(effective_tun_mtu(1380, true, true), 1336);
        assert_eq!(effective_path_mtu(1336, Some(1288)), 1288);
        assert_eq!(effective_path_mtu(1336, Some(1388)), 1336);
        assert_eq!(effective_path_mtu(1336, None), 1336);
    }

    #[test]
    fn clamp_ipv4_syn_and_syn_ack_updates_mss_and_checksum_even_and_odd_offsets() {
        let src = Ipv4Addr::new(192, 168, 10, 2);
        let dst = Ipv4Addr::new(10, 144, 144, 2);

        // 偶数偏移 MSS：选项直接以 MSS 开头。
        let mut syn = build_ipv4_tcp_packet(
            src,
            dst,
            TCP_FLAG_SYN,
            &[TCP_OPT_MSS, 4, 0x05, 0xb4], // 1460
            b"",
        );
        assert!(clamp_tcp_mss(&mut syn, 1336));
        assert_eq!(u16::from_be_bytes([syn[42], syn[43]]), 1296);
        assert_eq!(ipv4_tcp_checksum(src, dst, &syn[20..]), 0);

        // 奇数偏移 MSS：前置单个 NOP 令 MSS 值横跨两个 16 位字。
        let mut syn_ack = build_ipv4_tcp_packet(
            dst,
            src,
            TCP_FLAG_SYN | 0x10,
            &[TCP_OPT_NOP, TCP_OPT_MSS, 4, 0x05, 0xb4, TCP_OPT_NOP, 3, 3],
            b"abc",
        );
        assert!(clamp_tcp_mss(&mut syn_ack, 1288));
        assert_eq!(u16::from_be_bytes([syn_ack[43], syn_ack[44]]), 1248);
        assert_eq!(ipv4_tcp_checksum(dst, src, &syn_ack[20..]), 0);

        // 已低于上限的 SYN 不应被重复改写。
        assert!(!clamp_tcp_mss(&mut syn_ack, 1336));
    }

    #[test]
    fn clamp_ignores_non_syn_and_malformed_options() {
        let src = Ipv4Addr::new(10, 0, 2, 10);
        let dst = Ipv4Addr::new(10, 5, 0, 10);

        let mut ack = build_ipv4_tcp_packet(
            src,
            dst,
            0x10, // 仅 ACK
            &[TCP_OPT_MSS, 4, 0x05, 0xb4],
            b"payload",
        );
        let before = ack.clone();
        assert!(!clamp_tcp_mss(&mut ack, 1200));
        assert_eq!(ack, before);

        // 非法零长度选项不能死循环或崩溃。
        let mut malformed =
            build_ipv4_tcp_packet(src, dst, TCP_FLAG_SYN, &[99, 0, TCP_OPT_MSS, 4], b"");
        assert!(!clamp_tcp_mss(&mut malformed, 1200));
    }

    #[test]
    fn clamp_ipv6_syn_with_and_without_extension_headers() {
        let src: Ipv6Addr = "fd00:1::10".parse().unwrap();
        let dst: Ipv6Addr = "fd00:2::20".parse().unwrap();

        let mut syn = build_ipv6_tcp_packet(
            src,
            dst,
            TCP_FLAG_SYN,
            &[TCP_OPT_MSS, 4, 0x05, 0xa0], // 1440
            b"",
            false,
        );
        assert!(clamp_tcp_mss(&mut syn, 1336));
        assert_eq!(u16::from_be_bytes([syn[62], syn[63]]), 1276);
        assert_eq!(
            ipv6_upper_layer_checksum(src, dst, IP_PROTO_TCP, &syn[40..]),
            0
        );

        // 含 8 字节 Hop-by-Hop 扩展头且 MSS 落在奇数偏移。
        let mut syn_ext = build_ipv6_tcp_packet(
            src,
            dst,
            TCP_FLAG_SYN | 0x10,
            &[TCP_OPT_NOP, TCP_OPT_MSS, 4, 0x05, 0xa0, TCP_OPT_EOL, 0, 0],
            b"hello",
            true,
        );
        assert!(clamp_tcp_mss(&mut syn_ext, 1168));
        // 1168 - (40 + 8 + 20) = 1100
        assert_eq!(u16::from_be_bytes([syn_ext[71], syn_ext[72]]), 1100);
        assert_eq!(
            ipv6_upper_layer_checksum(src, dst, IP_PROTO_TCP, &syn_ext[48..]),
            0
        );
    }

    #[test]
    fn build_ipv4_frag_needed_generates_valid_icmp_and_respects_guards() {
        let lan_host = Ipv4Addr::new(192, 168, 10, 50);
        let remote = Ipv4Addr::new(10, 144, 144, 2);
        let local_tun = Ipv4Addr::new(10, 144, 144, 1);

        let oversized = build_ipv4_tcp_packet(lan_host, remote, 0x18, &[], &[0x5a; 1460]);
        assert_eq!(oversized.len(), 1500);

        let icmp_reply = build_icmp_too_big(&oversized, 1336)
            .expect("oversized DF=1 IPv4 packet must produce ICMP Frag Needed");
        assert_eq!(icmp_reply.len(), IPV4_ICMP_MAX_PACKET_LEN);
        assert_eq!(internet_checksum(&icmp_reply[..20]), 0);
        assert_eq!(internet_checksum(&icmp_reply[20..]), 0);
        assert_eq!(&icmp_reply[12..16], &remote.octets());
        assert_eq!(&icmp_reply[16..20], &lan_host.octets());
        assert_eq!(icmp_reply[20], ICMP_TYPE_DEST_UNREACHABLE);
        assert_eq!(icmp_reply[21], ICMP_CODE_FRAG_NEEDED);
        assert_eq!(u16::from_be_bytes([icmp_reply[26], icmp_reply[27]]), 1336);
        assert_eq!(&icmp_reply[28..48], &oversized[..20]);

        // 本机虚拟网卡直接发包时，ICMP 源地址同样为远端目的地址，避免被内核视作伪造本机源。
        let self_oversized = build_ipv4_tcp_packet(local_tun, remote, 0x18, &[], &[0x5a; 1460]);
        let self_reply = build_icmp_too_big(&self_oversized, 1288)
            .expect("local host oversized DF=1 packet should get ICMP reply");
        assert_eq!(&self_reply[12..16], &remote.octets());
        assert_eq!(&self_reply[16..20], &local_tun.octets());
        assert_eq!(u16::from_be_bytes([self_reply[26], self_reply[27]]), 1288);

        // DF=0 时不发送 ICMP Fragmentation Needed。
        let mut allow_frag = oversized.clone();
        allow_frag[6] = 0;
        assert!(build_icmp_too_big(&allow_frag, 1336).is_none());

        // 未超限时不应生成差错报文。
        let within_mtu = build_ipv4_tcp_packet(lan_host, remote, 0x18, &[], &[0x5a; 1200]);
        assert!(build_icmp_too_big(&within_mtu, 1336).is_none());

        // 不应对 ICMP 差错报文回发 ICMP 差错报文。
        let mut icmp_error = vec![0u8; 1400];
        icmp_error[0] = 0x45;
        icmp_error[2..4].copy_from_slice(&1400u16.to_be_bytes());
        icmp_error[6..8].copy_from_slice(&0x4000u16.to_be_bytes());
        icmp_error[9] = IP_PROTO_ICMP;
        icmp_error[12..16].copy_from_slice(&lan_host.octets());
        icmp_error[16..20].copy_from_slice(&remote.octets());
        icmp_error[20] = ICMP_TYPE_DEST_UNREACHABLE;
        assert!(build_icmp_too_big(&icmp_error, 1336).is_none());
    }

    #[test]
    fn build_ipv6_packet_too_big_enforces_1280_floor_and_checksum() {
        let lan_host: Ipv6Addr = "fd00:1::50".parse().unwrap();
        let remote: Ipv6Addr = "fd00:2::20".parse().unwrap();

        let oversized = build_ipv6_tcp_packet(lan_host, remote, 0x18, &[], &[0xa5; 1440], false);
        assert_eq!(oversized.len(), 1500);

        // 即使底层探测值低于 1280，ICMPv6 PTB 通告 MTU 也必须保持不低于 1280（RFC 8200）。
        let ptb = build_icmp_too_big(&oversized, 1168)
            .expect("oversized IPv6 packet must produce ICMPv6 PTB");
        assert_eq!(ptb.len(), IPV6_ICMP_MAX_PACKET_LEN);
        assert_eq!(&ptb[8..24], &remote.octets());
        assert_eq!(&ptb[24..40], &lan_host.octets());
        assert_eq!(ptb[40], ICMPV6_TYPE_PACKET_TOO_BIG);
        assert_eq!(ptb[41], ICMPV6_CODE_PACKET_TOO_BIG);
        assert_eq!(
            u32::from_be_bytes([ptb[44], ptb[45], ptb[46], ptb[47]]),
            1280
        );
        assert_eq!(
            ipv6_upper_layer_checksum(remote, lan_host, IP_PROTO_ICMPV6, &ptb[40..]),
            0
        );

        // 路径 MTU 为 1336 时通告 1336。
        let ptb_1336 = build_icmp_too_big(&oversized, 1336).unwrap();
        assert_eq!(
            u32::from_be_bytes([ptb_1336[44], ptb_1336[45], ptb_1336[46], ptb_1336[47]]),
            1336
        );

        // 1280 字节的 IPv6 报文永远不应触发 ICMPv6 PTB。
        let min_v6 = build_ipv6_tcp_packet(lan_host, remote, 0x18, &[], &[0xa5; 1220], false);
        assert_eq!(min_v6.len(), 1280);
        assert!(build_icmp_too_big(&min_v6, 1168).is_none());

        // 不应对 ICMPv6 差错报文（Type < 128）回发 ICMPv6 PTB。
        let mut icmpv6_err = vec![0u8; 1400];
        icmpv6_err[0] = 0x60;
        icmpv6_err[4..6].copy_from_slice(&1360u16.to_be_bytes());
        icmpv6_err[6] = IP_PROTO_ICMPV6;
        icmpv6_err[8..24].copy_from_slice(&lan_host.octets());
        icmpv6_err[24..40].copy_from_slice(&remote.octets());
        icmpv6_err[40] = ICMPV6_TYPE_PACKET_TOO_BIG;
        assert!(build_icmp_too_big(&icmpv6_err, 1336).is_none());
    }
}
