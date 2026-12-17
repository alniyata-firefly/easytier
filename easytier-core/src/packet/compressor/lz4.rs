use anyhow::Context as _;

use super::CompressorAlgo;

const HASH_LOG: usize = 12;
const HASH_SIZE: usize = 1 << HASH_LOG;
const MIN_MATCH: usize = 4;
const LAST_LITERALS: usize = 5;
const MF_LIMIT: usize = 12;
const MAX_OFFSET: usize = 65535;
const MAX_DECOMPRESS_SIZE: usize = 64 * 1024;

#[inline]
fn read_u32_le(src: &[u8], pos: usize) -> u32 {
    u32::from_le_bytes([src[pos], src[pos + 1], src[pos + 2], src[pos + 3]])
}

#[inline]
fn hash4(val: u32) -> usize {
    ((val.wrapping_mul(2654435761)) >> (32 - HASH_LOG)) as usize
}

#[inline]
fn write_extra_len(out: &mut Vec<u8>, mut len: usize) {
    while len >= 255 {
        out.push(255);
        len -= 255;
    }
    out.push(len as u8);
}

/// 标准 LZ4 块压缩器（零外部依赖）。
/// 使用固定 8 KiB 栈上哈希表完成单遍 O(n) 低延迟匹配。
pub(super) fn compress(src: &[u8], _algo: CompressorAlgo) -> anyhow::Result<Vec<u8>> {
    let src_len = src.len();
    let mut out = Vec::with_capacity(src_len + (src_len >> 8) + 16);
    if src_len < MF_LIMIT {
        emit_last_literals(&mut out, src);
        return Ok(out);
    }

    let mut hash_table = [0u16; HASH_SIZE];
    let match_limit = src_len - LAST_LITERALS;
    let mf_limit = src_len - MF_LIMIT;
    let mut anchor = 0usize;
    let mut ip = 0usize;

    hash_table[hash4(read_u32_le(src, 0))] = 0;
    ip += 1;

    while ip <= mf_limit {
        let seq = read_u32_le(src, ip);
        let hash_idx = hash4(seq);
        let candidate = hash_table[hash_idx] as usize;
        hash_table[hash_idx] = ip as u16;

        let offset = ip.saturating_sub(candidate);
        if offset == 0 || offset > MAX_OFFSET || read_u32_le(src, candidate) != seq {
            // 对不可压缩片段采用自适应步长加速（与参考 LZ4 实现一致）。
            let step = 1 + ((ip - anchor) >> 6);
            ip += step;
            continue;
        }

        let lit_len = ip - anchor;
        let mut match_len = MIN_MATCH;
        while ip + match_len < match_limit && src[candidate + match_len] == src[ip + match_len] {
            match_len += 1;
        }

        let lit_nibble = lit_len.min(15) as u8;
        let match_nibble = (match_len - MIN_MATCH).min(15) as u8;
        out.push((lit_nibble << 4) | match_nibble);
        if lit_len >= 15 {
            write_extra_len(&mut out, lit_len - 15);
        }
        out.extend_from_slice(&src[anchor..ip]);
        out.extend_from_slice(&(offset as u16).to_le_bytes());
        if match_len - MIN_MATCH >= 15 {
            write_extra_len(&mut out, match_len - MIN_MATCH - 15);
        }

        ip += match_len;
        anchor = ip;
        if ip > mf_limit {
            break;
        }
        // 在 ip - 2 处补写哈希表，提高连续匹配密度。
        hash_table[hash4(read_u32_le(src, ip - 2))] = (ip - 2) as u16;
    }

    emit_last_literals(&mut out, &src[anchor..]);
    Ok(out)
}

#[inline]
fn emit_last_literals(out: &mut Vec<u8>, lits: &[u8]) {
    let lit_len = lits.len();
    out.push((lit_len.min(15) as u8) << 4);
    if lit_len >= 15 {
        write_extra_len(out, lit_len - 15);
    }
    out.extend_from_slice(lits);
}

/// 带严格边界检查的标准 LZ4 块解压器。
pub(super) fn decompress(
    src: &[u8],
    _algo: CompressorAlgo,
    expected_len: Option<usize>,
) -> anyhow::Result<Vec<u8>> {
    let max_out = expected_len
        .map(|len| len.min(MAX_DECOMPRESS_SIZE))
        .unwrap_or_else(|| src.len().saturating_mul(32).max(MAX_DECOMPRESS_SIZE));
    let initial_cap = expected_len
        .unwrap_or(src.len().saturating_mul(2))
        .min(max_out);
    let mut out = Vec::with_capacity(initial_cap);
    let mut ip = 0usize;
    let src_len = src.len();

    while ip < src_len {
        let token = src[ip];
        ip += 1;

        let mut lit_len = (token >> 4) as usize;
        if lit_len == 15 {
            loop {
                let extra = *src.get(ip).context("truncated LZ4 literal length")?;
                ip += 1;
                lit_len = lit_len
                    .checked_add(extra as usize)
                    .context("LZ4 literal length overflow")?;
                if extra != 255 {
                    break;
                }
            }
        }
        let lit_end = ip
            .checked_add(lit_len)
            .context("LZ4 literal range overflow")?;
        if lit_end > src_len {
            anyhow::bail!("truncated LZ4 literal payload");
        }
        if out.len().saturating_add(lit_len) > max_out {
            anyhow::bail!("LZ4 output exceeds max bound");
        }
        out.extend_from_slice(&src[ip..lit_end]);
        ip = lit_end;

        if ip == src_len {
            break;
        }
        if ip + 2 > src_len {
            anyhow::bail!("truncated LZ4 match offset");
        }
        let offset = u16::from_le_bytes([src[ip], src[ip + 1]]) as usize;
        ip += 2;
        if offset == 0 || offset > out.len() {
            anyhow::bail!("invalid LZ4 match offset: {}", offset);
        }

        let mut match_len = (token & 0x0f) as usize + MIN_MATCH;
        if (token & 0x0f) == 15 {
            loop {
                let extra = *src.get(ip).context("truncated LZ4 match length")?;
                ip += 1;
                match_len = match_len
                    .checked_add(extra as usize)
                    .context("LZ4 match length overflow")?;
                if extra != 255 {
                    break;
                }
            }
        }
        if out.len().saturating_add(match_len) > max_out {
            anyhow::bail!("LZ4 match output exceeds max bound");
        }

        let start = out.len() - offset;
        if offset >= match_len {
            out.extend_from_within(start..start + match_len);
        } else {
            // offset < match_len 时按 LZ4 规范执行重叠逐字节复制。
            for i in 0..match_len {
                let byte = out[start + i];
                out.push(byte);
            }
        }
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lz4_roundtrips_repetitive_structured_overlapping_and_random_payloads() {
        let json = br#"{"type":"telemetry","peer_id":1024,"routes":[{"cidr":"10.0.2.0/23","metric":10},{"cidr":"10.0.3.0/24","metric":10}],"status":"connected","status_detail":"connected"}"#;
        let c = compress(json, CompressorAlgo::Lz4).unwrap();
        assert!(
            c.len() < json.len(),
            "JSON should shrink: {} -> {}",
            json.len(),
            c.len()
        );
        assert_eq!(
            decompress(&c, CompressorAlgo::Lz4, Some(json.len())).unwrap(),
            json
        );

        // Overlapping RLE-style repetition (offset=1 and offset=3)
        let rle = vec![b'A'; 1400];
        let c_rle = compress(&rle, CompressorAlgo::Lz4).unwrap();
        assert!(c_rle.len() < 32);
        assert_eq!(
            decompress(&c_rle, CompressorAlgo::Lz4, Some(rle.len())).unwrap(),
            rle
        );

        let pat: Vec<u8> = b"XYZ".iter().copied().cycle().take(900).collect();
        let c_pat = compress(&pat, CompressorAlgo::Lz4).unwrap();
        assert!(c_pat.len() < 32);
        assert_eq!(
            decompress(&c_pat, CompressorAlgo::Lz4, Some(pat.len())).unwrap(),
            pat
        );

        // Short / empty / random
        for len in [0, 1, 4, 11, 12, 64, 512, 1400] {
            let mut s = 0x1234_5678u32 ^ (len as u32);
            let data: Vec<u8> = (0..len)
                .map(|_| {
                    s = s.wrapping_mul(1664525).wrapping_add(1013904223);
                    (s >> 24) as u8
                })
                .collect();
            let enc = compress(&data, CompressorAlgo::Lz4).unwrap();
            let dec = decompress(&enc, CompressorAlgo::Lz4, Some(data.len())).unwrap();
            assert_eq!(dec, data);
        }
    }

    #[test]
    fn lz4_rejects_malformed_inputs() {
        // Offset 0
        assert!(decompress(&[0x10, b'a', 0, 0], CompressorAlgo::Lz4, Some(64)).is_err());
        // Offset past start
        assert!(decompress(&[0x10, b'a', 5, 0], CompressorAlgo::Lz4, Some(64)).is_err());
        // Truncated literals
        assert!(decompress(&[0x50, b'a', b'b'], CompressorAlgo::Lz4, Some(64)).is_err());
        // Output bound exceeded
        let rle = compress(&vec![b'B'; 512], CompressorAlgo::Lz4).unwrap();
        assert!(decompress(&rle, CompressorAlgo::Lz4, Some(128)).is_err());
    }
}
