#[cfg(feature = "zstd")]
use std::cell::RefCell;

#[cfg(feature = "zstd")]
use anyhow::Context as _;
#[cfg(feature = "zstd")]
use zstd::bulk;

use super::CompressorAlgo;

#[cfg(feature = "zstd")]
pub(super) const AVAILABLE: bool = true;
#[cfg(not(feature = "zstd"))]
pub(super) const AVAILABLE: bool = false;

// IEEE WAN low-latency Zstd fast level (level 1, 100% RFC 8878 wire-compatible).
#[cfg(feature = "zstd")]
const ZSTD_FAST_LEVEL: i32 = 1;

#[cfg(feature = "zstd")]
thread_local! {
    static CTX: RefCell<Option<bulk::Compressor<'static>>> = const { RefCell::new(None) };
    static DCTX: RefCell<Option<bulk::Decompressor<'static>>> = const { RefCell::new(None) };
}

#[cfg(feature = "zstd")]
pub(super) fn compress(data: &[u8], compress_algo: CompressorAlgo) -> anyhow::Result<Vec<u8>> {
    CTX.with(|cell| {
        let mut slot = cell.borrow_mut();
        let ctx = match slot.as_mut() {
            Some(ctx) => ctx,
            None => slot.insert(
                bulk::Compressor::new(ZSTD_FAST_LEVEL)
                    .context("Failed to initialize Zstd compressor")?,
            ),
        };
        ctx.compress(data).with_context(|| {
            format!(
                "Failed to compress data with algorithm: {:?}",
                compress_algo
            )
        })
    })
}

#[cfg(not(feature = "zstd"))]
pub(super) fn compress(_data: &[u8], compress_algo: CompressorAlgo) -> anyhow::Result<Vec<u8>> {
    unavailable(compress_algo)
}

#[cfg(feature = "zstd")]
pub(super) fn decompress(
    data: &[u8],
    compress_algo: CompressorAlgo,
    expected_len: Option<usize>,
) -> anyhow::Result<Vec<u8>> {
    DCTX.with(|cell| {
        let mut slot = cell.borrow_mut();
        let ctx = match slot.as_mut() {
            Some(ctx) => ctx,
            None => slot.insert(
                bulk::Decompressor::new()
                    .context("Failed to initialize Zstd decompressor")?,
            ),
        };
        if let Some(exact) = expected_len.filter(|&n| n > 0 && n <= 64 * 1024) {
            return ctx.decompress(data, exact).with_context(|| {
                format!(
                    "Failed to decompress data with algorithm: {:?}",
                    compress_algo
                )
            });
        }
        for i in 1..=5 {
            let mut len = data.len() * 2usize.pow(i);
            if i == 5 && len < 64 * 1024 {
                len = 64 * 1024;
            }
            match ctx.decompress(data, len) {
                Ok(buf) => return Ok(buf),
                Err(error) if error.to_string().contains("buffer is too small") => continue,
                Err(error) => return Err(error.into()),
            }
        }
        Err(anyhow::anyhow!(
            "Failed to decompress data after multiple attempts with algorithm: {:?}",
            compress_algo
        ))
    })
}

#[cfg(not(feature = "zstd"))]
pub(super) fn decompress(
    _data: &[u8],
    compress_algo: CompressorAlgo,
    _expected_len: Option<usize>,
) -> anyhow::Result<Vec<u8>> {
    unavailable(compress_algo)
}

#[cfg(not(feature = "zstd"))]
fn unavailable(compress_algo: CompressorAlgo) -> anyhow::Result<Vec<u8>> {
    Err(super::super::CompressionUnavailableError(compress_algo).into())
}
