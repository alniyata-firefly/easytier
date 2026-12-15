#[cfg(feature = "lzo")]
use anyhow::Context as _;

use super::CompressorAlgo;

#[cfg(feature = "lzo")]
pub(super) fn compress(data: &[u8], compress_algo: CompressorAlgo) -> anyhow::Result<Vec<u8>> {
    thread_local! {
        static DICT: std::cell::RefCell<lzokay_native::Dict> =
            std::cell::RefCell::new(lzokay_native::Dict::new());
    }
    DICT.with(|dict| lzokay_native::compress_with_dict(data, &mut dict.borrow_mut()))
        .with_context(|| {
            format!(
                "Failed to compress data with algorithm: {:?}",
                compress_algo
            )
        })
}

#[cfg(not(feature = "lzo"))]
pub(super) fn compress(_data: &[u8], compress_algo: CompressorAlgo) -> anyhow::Result<Vec<u8>> {
    Err(super::super::CompressionUnavailableError(compress_algo).into())
}

#[cfg(feature = "lzo")]
pub(super) fn decompress(data: &[u8], compress_algo: CompressorAlgo) -> anyhow::Result<Vec<u8>> {
    // Match the maximum output size allowed by the Zstd path.
    let max_size = data.len().saturating_mul(32).max(64 * 1024);
    lzokay_native::decompress_all_bounded(data, max_size).with_context(|| {
        format!(
            "Failed to decompress data with algorithm: {:?}",
            compress_algo
        )
    })
}

#[cfg(not(feature = "lzo"))]
pub(super) fn decompress(_data: &[u8], compress_algo: CompressorAlgo) -> anyhow::Result<Vec<u8>> {
    Err(super::super::CompressionUnavailableError(compress_algo).into())
}

#[cfg(all(test, feature = "lzo"))]
#[test]
fn reused_dictionary_keeps_packets_independent() {
    let workers: Vec<_> = (1..=4u32)
        .map(|mut seed| {
            std::thread::spawn(move || {
                for n in [1200, 4, 65536, 31, 1400, 17, 4096, 256, 1200] {
                    for random in [true, false] {
                        let bytes: Vec<_> = (0..n)
                            .map(|_| {
                                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                                if random { (seed >> 24) as u8 } else { 65 }
                            })
                            .collect();
                        let encoded = compress(&bytes, CompressorAlgo::Lzo).unwrap();
                        assert_eq!(encoded, lzokay_native::compress(&bytes).unwrap());
                        assert_eq!(decompress(&encoded, CompressorAlgo::Lzo).unwrap(), bytes);
                    }
                }
            })
        })
        .collect();
    for worker in workers {
        worker.join().unwrap();
    }
}
