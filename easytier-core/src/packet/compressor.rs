use std::sync::{
    LazyLock,
    atomic::{AtomicU64, Ordering},
};

use zerocopy::{AsBytes as _, FromBytes as _};

use super::{COMPRESSOR_TAIL_SIZE, CompressorAlgo, CompressorTail, ZCPacket};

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
            CompressorAlgo::None => Ok(data.to_vec()),
        }
    }

    pub async fn decompress_raw(
        &self,
        data: &[u8],
        compress_algo: CompressorAlgo,
    ) -> Result<Vec<u8>, Error> {
        match compress_algo {
            CompressorAlgo::ZstdDefault => zstd::decompress(data, compress_algo),
            CompressorAlgo::Lzo => lzo::decompress(data, compress_algo),
            CompressorAlgo::None => Ok(data.to_vec()),
        }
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

        let text_len = payload_len - COMPRESSOR_TAIL_SIZE;

        let tail = CompressorTail::ref_from_suffix(zc_packet.payload())
            .unwrap()
            .clone();

        let algo = tail
            .get_algo()
            .ok_or(anyhow::anyhow!("Unknown algo: {:?}", tail))?;

        let buf = self
            .decompress_raw(&zc_packet.payload()[..text_len], algo)
            .await?;

        if buf.len() != pm_header.len.get() as usize {
            anyhow::bail!(
                "Decompressed length mismatch: decompressed len {} != pm header len {}",
                buf.len(),
                pm_header.len.get()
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
