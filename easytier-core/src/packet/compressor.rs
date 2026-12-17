use std::sync::{
    LazyLock,
    atomic::{AtomicU64, Ordering},
};

use zerocopy::{AsBytes as _, FromBytes as _};

use crate::config::PeerId;

use super::{
    COMPRESSOR_TAIL_SIZE, CompressorAlgo, CompressorTail, PacketType, ZCPacket,
    header_comp::{
        GLOBAL_HEADER_COMP, HeaderCompDecision, TAIL_HEADER_CO_ONLY, TAIL_HEADER_CO_PLUS_PAYLOAD,
        TAIL_HEADER_IR,
    },
};

mod lz4;
mod lzo;
mod zstd;

type Error = anyhow::Error;

const MIN_COMPRESSIBLE_PAYLOAD_LEN: usize = 64;
const FLOW_SKIP_SLOTS: usize = 256;
const FLOW_SKIP_FAIL_THRESHOLD: u8 = 3;
const FLOW_SKIP_BASE_WINDOW: u16 = 16;
const FLOW_SKIP_MAX_LEVEL: u8 = 3;

/// Lock-free direct-mapped flow-compressibility cache (IEEE WAN Compression Skip).
/// Tracks per-5-tuple high-entropy streams (TLS/QUIC/media/random) so incompressible
/// flows bypass compression with exponential probe backoff (16 -> 32 -> 64 -> 128)
/// while compressible flows pay zero skip penalty.
struct FlowSkipCache {
    slots: [AtomicU64; FLOW_SKIP_SLOTS],
}

impl FlowSkipCache {
    fn new() -> Self {
        Self {
            slots: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }

    #[inline]
    fn slot_and_tag(flow_hash: u64) -> (usize, u32) {
        let idx = (flow_hash as usize) & (FLOW_SKIP_SLOTS - 1);
        let tag = ((flow_hash >> 8) as u32) | 1;
        (idx, tag)
    }

    #[inline]
    fn pack(tag: u32, streak: u8, skip_remaining: u16, level: u8) -> u64 {
        ((tag as u64) << 32)
            | ((streak as u64) << 24)
            | ((skip_remaining as u64) << 8)
            | (level as u64)
    }

    #[inline]
    fn unpack(val: u64) -> (u32, u8, u16, u8) {
        let tag = (val >> 32) as u32;
        let streak = ((val >> 24) & 0xff) as u8;
        let skip_remaining = ((val >> 8) & 0xffff) as u16;
        let level = (val & 0xff) as u8;
        (tag, streak, skip_remaining, level)
    }

    #[inline]
    fn should_skip(&self, flow_hash: u64) -> bool {
        let (idx, tag) = Self::slot_and_tag(flow_hash);
        let raw = self.slots[idx].load(Ordering::Relaxed);
        let (cur_tag, streak, skip_remaining, level) = Self::unpack(raw);
        if cur_tag == tag && skip_remaining > 0 {
            self.slots[idx].store(
                Self::pack(tag, streak, skip_remaining - 1, level),
                Ordering::Relaxed,
            );
            return true;
        }
        false
    }

    #[inline]
    fn record_outcome(&self, flow_hash: u64, compressed: bool) {
        let (idx, tag) = Self::slot_and_tag(flow_hash);
        if compressed {
            self.slots[idx].store(Self::pack(tag, 0, 0, 0), Ordering::Relaxed);
            return;
        }
        let raw = self.slots[idx].load(Ordering::Relaxed);
        let (cur_tag, cur_streak, _cur_skip, cur_level) = Self::unpack(raw);
        let (streak, level) = if cur_tag == tag {
            (cur_streak.saturating_add(1), cur_level)
        } else {
            (1, 0)
        };
        let (skip_remaining, next_level) = if streak >= FLOW_SKIP_FAIL_THRESHOLD {
            let window = FLOW_SKIP_BASE_WINDOW << level.min(FLOW_SKIP_MAX_LEVEL);
            (window, level.saturating_add(1).min(FLOW_SKIP_MAX_LEVEL))
        } else {
            (0, level)
        };
        self.slots[idx].store(
            Self::pack(tag, streak, skip_remaining, next_level),
            Ordering::Relaxed,
        );
    }
}

static GLOBAL_FLOW_SKIP_CACHE: LazyLock<FlowSkipCache> = LazyLock::new(FlowSkipCache::new);

#[async_trait::async_trait]
pub trait Compressor {
    async fn compress(
        &self,
        packet: &mut ZCPacket,
        compress_algo: CompressorAlgo,
    ) -> Result<(), Error>;
    async fn decompress(&self, packet: &mut ZCPacket) -> Result<(), Error>;
}

pub struct DefaultCompressor {}

impl Default for DefaultCompressor {
    fn default() -> Self {
        Self::new()
    }
}

impl DefaultCompressor {
    pub fn new() -> Self {
        DefaultCompressor {}
    }

    pub async fn compress_raw(
        &self,
        data: &[u8],
        compress_algo: CompressorAlgo,
    ) -> Result<Vec<u8>, Error> {
        match compress_algo {
            CompressorAlgo::ZstdDefault => zstd::compress(data, compress_algo),
            CompressorAlgo::Lzo => lzo::compress(data, compress_algo),
            CompressorAlgo::Lz4 => lz4::compress(data, compress_algo),
            CompressorAlgo::None => Ok(data.to_vec()),
        }
    }

    pub async fn decompress_raw(
        &self,
        data: &[u8],
        compress_algo: CompressorAlgo,
    ) -> Result<Vec<u8>, Error> {
        self.decompress_raw_with_hint(data, compress_algo, None)
            .await
    }

    async fn decompress_raw_with_hint(
        &self,
        data: &[u8],
        compress_algo: CompressorAlgo,
        expected_len: Option<usize>,
    ) -> Result<Vec<u8>, Error> {
        match compress_algo {
            CompressorAlgo::ZstdDefault => zstd::decompress(data, compress_algo, expected_len),
            CompressorAlgo::Lzo => lzo::decompress(data, compress_algo),
            CompressorAlgo::Lz4 => lz4::decompress(data, compress_algo, expected_len),
            CompressorAlgo::None => Ok(data.to_vec()),
        }
    }

    /// Compress packet with optional negotiated ROHC-style L3/L4 header compression
    /// stacked cleanly ahead of payload compression + flow-level high-entropy skip.
    pub async fn compress_for_peer(
        &self,
        zc_packet: &mut ZCPacket,
        compress_algo: CompressorAlgo,
        header_comp_peer: Option<PeerId>,
    ) -> Result<(), Error> {
        if matches!(compress_algo, CompressorAlgo::None) {
            return Ok(());
        }
        let pm_header = zc_packet.peer_manager_header().unwrap();
        if pm_header.is_compressed() {
            return Ok(());
        }

        let from_peer_id: PeerId = pm_header.from_peer_id.into();
        if let Some(dst_peer_id) = header_comp_peer
            && pm_header.packet_type == PacketType::Data as u8
            && let Some(decision) =
                GLOBAL_HEADER_COMP.classify_tx(from_peer_id, dst_peer_id, zc_packet.payload())
        {
            match decision {
                HeaderCompDecision::Ir { cid, epoch } => {
                    zc_packet
                        .mut_peer_manager_header()
                        .unwrap()
                        .set_compressed(true);
                    zc_packet.mut_inner().extend_from_slice(&[
                        cid,
                        epoch,
                        TAIL_HEADER_IR,
                    ]);
                    return Ok(());
                }
                HeaderCompDecision::Co {
                    cid,
                    epoch,
                    dyn_bytes,
                    dyn_len,
                    inner,
                } => {
                    let flow_key = zc_packet.flow_hash.map(|h| h.raw());
                    let inner_compressed = if inner.len() >= MIN_COMPRESSIBLE_PAYLOAD_LEN
                        && !flow_key.is_some_and(|k| GLOBAL_FLOW_SKIP_CACHE.should_skip(k))
                    {
                        let buf = self.compress_raw(inner, compress_algo).await?;
                        if buf.len() + 1 < inner.len() {
                            if let Some(k) = flow_key {
                                GLOBAL_FLOW_SKIP_CACHE.record_outcome(k, true);
                            }
                            Some(buf)
                        } else {
                            if let Some(k) = flow_key {
                                GLOBAL_FLOW_SKIP_CACHE.record_outcome(k, false);
                            }
                            None
                        }
                    } else {
                        None
                    };

                    let inner_copy = if inner_compressed.is_none() {
                        Some(inner.to_vec())
                    } else {
                        None
                    };
                    zc_packet
                        .mut_peer_manager_header()
                        .unwrap()
                        .set_compressed(true);
                    let payload_offset = zc_packet.payload_offset();
                    let inner_buf = zc_packet.mut_inner();
                    inner_buf.truncate(payload_offset);
                    inner_buf.extend_from_slice(&[cid, epoch]);
                    inner_buf.extend_from_slice(&dyn_bytes[..dyn_len]);
                    if let Some(comp) = inner_compressed {
                        inner_buf.extend_from_slice(&comp);
                        inner_buf.extend_from_slice(&[
                            compress_algo as u8,
                            TAIL_HEADER_CO_PLUS_PAYLOAD,
                        ]);
                    } else {
                        inner_buf.extend_from_slice(inner_copy.as_deref().unwrap());
                        inner_buf.extend_from_slice(&[TAIL_HEADER_CO_ONLY]);
                    }
                    return Ok(());
                }
            }
        }

        self.compress(zc_packet, compress_algo).await
    }
}

#[async_trait::async_trait]
impl Compressor for DefaultCompressor {
    async fn compress(
        &self,
        zc_packet: &mut ZCPacket,
        compress_algo: CompressorAlgo,
    ) -> Result<(), Error> {
        if matches!(compress_algo, CompressorAlgo::None) {
            return Ok(());
        }

        let pm_header = zc_packet.peer_manager_header().unwrap();
        if pm_header.is_compressed() {
            return Ok(());
        }
        if zc_packet.payload().len() < MIN_COMPRESSIBLE_PAYLOAD_LEN {
            return Ok(());
        }
        let flow_key = zc_packet.flow_hash.map(|h| h.raw());
        if let Some(key) = flow_key
            && GLOBAL_FLOW_SKIP_CACHE.should_skip(key)
        {
            return Ok(());
        }

        let tail = CompressorTail::new(compress_algo);
        let buf = self
            .compress_raw(zc_packet.payload(), compress_algo)
            .await?;

        if buf.len() + COMPRESSOR_TAIL_SIZE >= pm_header.len.get() as usize {
            if let Some(key) = flow_key {
                GLOBAL_FLOW_SKIP_CACHE.record_outcome(key, false);
            }
            return Ok(());
        }
        if let Some(key) = flow_key {
            GLOBAL_FLOW_SKIP_CACHE.record_outcome(key, true);
        }

        zc_packet
            .mut_peer_manager_header()
            .unwrap()
            .set_compressed(true);

        let payload_offset = zc_packet.payload_offset();
        zc_packet.mut_inner().truncate(payload_offset);
        zc_packet.mut_inner().extend_from_slice(&buf);
        zc_packet.mut_inner().extend_from_slice(tail.as_bytes());

        Ok(())
    }

    async fn decompress(&self, zc_packet: &mut ZCPacket) -> Result<(), Error> {
        let pm_header = zc_packet.peer_manager_header().unwrap();
        if !pm_header.is_compressed() {
            return Ok(());
        }

        let payload_len = zc_packet.payload().len();
        if payload_len < COMPRESSOR_TAIL_SIZE {
            return Err(anyhow::anyhow!("Packet too short: {}", payload_len));
        }

        let expected_len = pm_header.len.get() as usize;
        let from_peer_id: PeerId = pm_header.from_peer_id.into();
        let to_peer_id: PeerId = pm_header.to_peer_id.into();
        let tail_byte = zc_packet.payload()[payload_len - 1];

        if tail_byte == TAIL_HEADER_IR {
            if payload_len < 3 {
                anyhow::bail!("Header-comp IR packet too short: {}", payload_len);
            }
            let full_len = payload_len - 3;
            let cid = zc_packet.payload()[full_len];
            let epoch = zc_packet.payload()[full_len + 1];
            if full_len != expected_len {
                anyhow::bail!(
                    "Header-comp IR length mismatch: {} != {}",
                    full_len,
                    expected_len
                );
            }
            if !GLOBAL_HEADER_COMP.install_rx(
                from_peer_id,
                to_peer_id,
                cid,
                epoch,
                &zc_packet.payload()[..full_len],
            ) {
                anyhow::bail!("Invalid header-comp IR template");
            }
            zc_packet
                .mut_peer_manager_header()
                .unwrap()
                .set_compressed(false);
            let new_len = zc_packet.payload_offset() + full_len;
            zc_packet.mut_inner().truncate(new_len);
            return Ok(());
        }

        if tail_byte == TAIL_HEADER_CO_ONLY || tail_byte == TAIL_HEADER_CO_PLUS_PAYLOAD {
            let min_len = if tail_byte == TAIL_HEADER_CO_PLUS_PAYLOAD {
                4
            } else {
                3
            };
            if payload_len < min_len {
                anyhow::bail!("Header-comp CO packet too short: {}", payload_len);
            }
            let payload = zc_packet.payload();
            let cid = payload[0];
            let epoch = payload[1];
            let tpl = GLOBAL_HEADER_COMP
                .lookup_rx(from_peer_id, to_peer_id, cid, epoch)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "Missing header-comp context peer={} cid={} epoch={}",
                        from_peer_id,
                        cid,
                        epoch
                    )
                })?;
            let dyn_len = tpl.dynamic_len();
            let body_end = if tail_byte == TAIL_HEADER_CO_PLUS_PAYLOAD {
                payload_len - 2
            } else {
                payload_len - 1
            };
            if 2 + dyn_len > body_end {
                anyhow::bail!("Header-comp CO dynamic header truncated");
            }
            let dyn_slice = &payload[2..2 + dyn_len];
            let body_slice = &payload[2 + dyn_len..body_end];
            let restored = if tail_byte == TAIL_HEADER_CO_PLUS_PAYLOAD {
                let inner_algo = CompressorTail {
                    algo: payload[payload_len - 2],
                }
                .get_algo()
                .ok_or_else(|| anyhow::anyhow!("Unknown inner algo: {}", payload[payload_len - 2]))?;
                let expected_inner = expected_len.checked_sub(tpl.orig_hdr_len()).ok_or_else(|| {
                    anyhow::anyhow!("Header-comp expected length smaller than header")
                })?;
                let inner = self
                    .decompress_raw_with_hint(body_slice, inner_algo, Some(expected_inner))
                    .await?;
                tpl.restore(dyn_slice, &inner)
            } else {
                tpl.restore(dyn_slice, body_slice)
            }
            .ok_or_else(|| anyhow::anyhow!("Failed to restore compressed IP header"))?;

            if restored.len() != expected_len {
                anyhow::bail!(
                    "Header-comp restored length mismatch: {} != {}",
                    restored.len(),
                    expected_len
                );
            }
            zc_packet
                .mut_peer_manager_header()
                .unwrap()
                .set_compressed(false);
            let payload_offset = zc_packet.payload_offset();
            zc_packet.mut_inner().truncate(payload_offset);
            zc_packet.mut_inner().extend_from_slice(&restored);
            return Ok(());
        }

        let text_len = payload_len - COMPRESSOR_TAIL_SIZE;

        let tail = CompressorTail::ref_from_suffix(zc_packet.payload())
            .unwrap()
            .clone();

        let algo = tail
            .get_algo()
            .ok_or(anyhow::anyhow!("Unknown algo: {:?}", tail))?;

        let buf = self
            .decompress_raw_with_hint(&zc_packet.payload()[..text_len], algo, Some(expected_len))
            .await?;

        if buf.len() != expected_len {
            anyhow::bail!(
                "Decompressed length mismatch: decompressed len {} != pm header len {}",
                buf.len(),
                expected_len
            );
        }

        zc_packet
            .mut_peer_manager_header()
            .unwrap()
            .set_compressed(false);

        let payload_offset = zc_packet.payload_offset();
        zc_packet.mut_inner().truncate(payload_offset);
        zc_packet.mut_inner().extend_from_slice(&buf);

        Ok(())
    }
}

pub(super) fn zstd_available() -> bool {
    zstd::AVAILABLE
}

#[cfg(test)]
pub mod tests {
    use super::*;

    #[cfg(any(feature = "zstd", feature = "lzo"))]
    async fn test_compress_algo(compress_algo: CompressorAlgo) {
        let text = vec![b'a'; 4096];
        let mut packet = ZCPacket::new_with_payload(&text);
        packet.fill_peer_manager_hdr(0, 0, 0);

        let compressor = DefaultCompressor {};

        println!(
            "Uncompressed packet: {:?}, len: {}",
            packet,
            packet.payload_len()
        );

        compressor
            .compress(&mut packet, compress_algo)
            .await
            .unwrap();
        println!(
            "Compressed packet: {:?}, len: {}",
            packet,
            packet.payload_len()
        );
        assert!(packet.peer_manager_header().unwrap().is_compressed());

        compressor.decompress(&mut packet).await.unwrap();
        assert_eq!(packet.payload(), text);
        assert!(!packet.peer_manager_header().unwrap().is_compressed());
    }

    #[test]
    fn flow_skip_cache_bypasses_high_entropy_flow_and_reprobes_compressible_transition() {
        let cache = FlowSkipCache::new();
        let flow = 0xDEAD_BEEF_1234_5678u64;

        // First 3 probes are allowed through until fail streak reaches threshold.
        for _ in 0..FLOW_SKIP_FAIL_THRESHOLD {
            assert!(!cache.should_skip(flow));
            cache.record_outcome(flow, false);
        }

        // Next 16 packets bypass compression without invoking codec.
        for _ in 0..FLOW_SKIP_BASE_WINDOW {
            assert!(cache.should_skip(flow));
        }

        // Probe packet is allowed through; another failure doubles skip window to 32.
        assert!(!cache.should_skip(flow));
        cache.record_outcome(flow, false);
        for _ in 0..(FLOW_SKIP_BASE_WINDOW * 2) {
            assert!(cache.should_skip(flow));
        }

        // Next probe succeeds (flow transitioned to compressible): immediately resumes compressing.
        assert!(!cache.should_skip(flow));
        cache.record_outcome(flow, true);
        assert!(!cache.should_skip(flow));
    }

    #[cfg(any(feature = "zstd", feature = "lzo"))]
    async fn test_short_text_compress_algo(compress_algo: CompressorAlgo) {
        let text = b"1234";
        let mut packet = ZCPacket::new_with_payload(text);
        packet.fill_peer_manager_hdr(0, 0, 0);

        let compressor = DefaultCompressor {};

        // short text can't be compressed
        compressor
            .compress(&mut packet, compress_algo)
            .await
            .unwrap();
        assert!(!packet.peer_manager_header().unwrap().is_compressed());

        compressor.decompress(&mut packet).await.unwrap();
        assert_eq!(packet.payload(), text);
        assert!(!packet.peer_manager_header().unwrap().is_compressed());
    }

    #[cfg(feature = "zstd")]
    #[tokio::test]
    async fn incompressible_and_tiny_payloads_skip_compression() {
        let compressor = DefaultCompressor {};
        // Tiny payload (< 64B) is skipped without compressing even if repetitive.
        let tiny = vec![b'a'; 32];
        let mut tiny_pkt = ZCPacket::new_with_payload(&tiny);
        tiny_pkt.fill_peer_manager_hdr(0, 0, 0);
        compressor
            .compress(&mut tiny_pkt, CompressorAlgo::ZstdDefault)
            .await
            .unwrap();
        assert!(!tiny_pkt.peer_manager_header().unwrap().is_compressed());
        assert_eq!(tiny_pkt.payload(), tiny.as_slice());

        // High-entropy payload that does not shrink is left uncompressed.
        let mut x = 0x1234_5678u32;
        let random: Vec<u8> = (0..128)
            .map(|_| {
                x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                (x >> 24) as u8
            })
            .collect();
        let mut rand_pkt = ZCPacket::new_with_payload(&random);
        rand_pkt.fill_peer_manager_hdr(0, 0, 0);
        compressor
            .compress(&mut rand_pkt, CompressorAlgo::ZstdDefault)
            .await
            .unwrap();
        assert!(!rand_pkt.peer_manager_header().unwrap().is_compressed());
        assert_eq!(rand_pkt.payload(), random.as_slice());
    }

    #[cfg(feature = "zstd")]
    #[tokio::test]
    async fn test_zstd_compress() {
        test_compress_algo(CompressorAlgo::ZstdDefault).await;
    }

    #[cfg(feature = "zstd")]
    #[tokio::test]
    async fn test_zstd_short_text_compress() {
        test_short_text_compress_algo(CompressorAlgo::ZstdDefault).await;
    }

    #[tokio::test]
    async fn test_lz4_compress_and_rohc_stacking() {
        let compressor = DefaultCompressor::new();
        let text = vec![b'z'; 1024];
        let mut packet = ZCPacket::new_with_payload(&text);
        packet.fill_peer_manager_hdr(1, 2, PacketType::Data as u8);
        compressor
            .compress(&mut packet, CompressorAlgo::Lz4)
            .await
            .unwrap();
        assert!(packet.peer_manager_header().unwrap().is_compressed());
        assert!(packet.payload_len() < 64);
        compressor.decompress(&mut packet).await.unwrap();
        assert_eq!(packet.payload(), text.as_slice());

        // Verify ROHC IPv6+UDP header compression + LZ4 payload stacking end-to-end
        let payload = vec![b'Q'; 200];
        let udp_len = (8 + payload.len()) as u16;
        let mut v6_udp = Vec::with_capacity(48 + payload.len());
        v6_udp.extend_from_slice(&[0x60, 0x00, 0x00, 0x01]);
        v6_udp.extend_from_slice(&udp_len.to_be_bytes());
        v6_udp.push(17);
        v6_udp.push(64);
        v6_udp.extend_from_slice(&[0xfd, 0x77, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xaa]);
        v6_udp.extend_from_slice(&[0xfd, 0x77, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xbb]);
        v6_udp.extend_from_slice(&50001u16.to_be_bytes());
        v6_udp.extend_from_slice(&50002u16.to_be_bytes());
        v6_udp.extend_from_slice(&udp_len.to_be_bytes());
        v6_udp.extend_from_slice(&0x4242u16.to_be_bytes());
        v6_udp.extend_from_slice(&payload);

        let src_peer = 7001u32;
        let dst_peer = 7002u32;
        let mut saw_stacked = false;
        for _ in 0..10 {
            let mut pkt = ZCPacket::new_with_payload(&v6_udp);
            pkt.fill_peer_manager_hdr(src_peer, dst_peer, PacketType::Data as u8);
            compressor
                .compress_for_peer(&mut pkt, CompressorAlgo::Lz4, Some(dst_peer))
                .await
                .unwrap();
            assert!(pkt.peer_manager_header().unwrap().is_compressed());
            if *pkt.payload().last().unwrap() == TAIL_HEADER_CO_PLUS_PAYLOAD {
                saw_stacked = true;
                assert!(pkt.payload_len() < 40, "expected header+payload shrink: {}", pkt.payload_len());
            }
            compressor.decompress(&mut pkt).await.unwrap();
            assert!(!pkt.peer_manager_header().unwrap().is_compressed());
            assert_eq!(pkt.payload(), v6_udp.as_slice());
        }
        assert!(saw_stacked, "expected CO+payload stacked compression after IR packets");
    }

    #[cfg(feature = "lzo")]
    #[tokio::test]
    async fn test_lzo_compress() {
        test_compress_algo(CompressorAlgo::Lzo).await;
    }

    #[cfg(feature = "lzo")]
    #[tokio::test]
    async fn test_lzo_short_text_compress() {
        test_short_text_compress_algo(CompressorAlgo::Lzo).await;
    }

    #[cfg(not(feature = "zstd"))]
    #[tokio::test]
    async fn unavailable_zstd_returns_an_explicit_error() {
        let error = DefaultCompressor::new()
            .compress_raw(b"payload", CompressorAlgo::ZstdDefault)
            .await
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "compression algorithm is unavailable in this build: ZstdDefault"
        );
    }

    #[cfg(not(feature = "lzo"))]
    #[tokio::test]
    async fn unavailable_lzo_returns_an_explicit_error() {
        let compressor = DefaultCompressor::new();
        for result in [
            compressor
                .compress_raw(b"payload", CompressorAlgo::Lzo)
                .await,
            compressor
                .decompress_raw(b"payload", CompressorAlgo::Lzo)
                .await,
        ] {
            assert_eq!(
                result.unwrap_err().to_string(),
                "compression algorithm is unavailable in this build: Lzo"
            );
        }
    }

    #[cfg(feature = "lzo")]
    #[tokio::test]
    async fn test_lzo_decompress_output_limit() {
        let compressor = DefaultCompressor::new();
        for size in [64 * 1024, 64 * 1024 + 1] {
            let text = vec![b'a'; size];
            let compressed = compressor
                .compress_raw(&text, CompressorAlgo::Lzo)
                .await
                .unwrap();
            assert!(compressed.len() * 32 < 64 * 1024);

            let result = compressor
                .decompress_raw(&compressed, CompressorAlgo::Lzo)
                .await;
            if size == 64 * 1024 {
                assert_eq!(result.unwrap(), text);
            } else {
                assert!(matches!(
                    result.unwrap_err().downcast_ref::<lzokay_native::Error>(),
                    Some(lzokay_native::Error::OutputOverrun)
                ));
            }
        }
    }
}
