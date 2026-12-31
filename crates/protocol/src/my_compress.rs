// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, mysys/my_compress.cc.

/// `MIN_COMPRESS_LENGTH`: what is shorter goes out as it is.
const MIN_COMPRESS_LENGTH: usize = 50;

/// `enum_compression_algorithm`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompressionAlgorithm {
    Zlib,
    Zstd,
}

impl CompressionAlgorithm {
    pub fn name(self) -> &'static str {
        match self {
            CompressionAlgorithm::Zlib => "zlib",
            CompressionAlgorithm::Zstd => "zstd",
        }
    }
}

/// `mysql_compress_context`
#[derive(Clone, Copy, Debug)]
pub struct CompressContext {
    pub algorithm: CompressionAlgorithm,
    pub level: u32,
}

impl CompressContext {
    /// `my_compress`: `None` when the packet is short or would get longer.
    pub fn compress(&self, packet: &[u8]) -> Option<Vec<u8>> {
        if packet.len() < MIN_COMPRESS_LENGTH {
            return None;
        }
        let packed = match self.algorithm {
            CompressionAlgorithm::Zlib => miniz_oxide::deflate::compress_to_vec_zlib(packet, self.level.min(9) as u8),
            // shortcut: every level compresses as level 1, until the crate has more.
            CompressionAlgorithm::Zstd => {
                ruzstd::encoding::compress_to_vec(packet, ruzstd::encoding::CompressionLevel::Fastest)
            }
        };
        (packed.len() < packet.len()).then_some(packed)
    }

    /// `my_uncompress`: appends the `complen` bytes that the packet holds to `out`; `None` when it does not hold them.
    pub fn uncompress(&self, packet: &[u8], complen: usize, out: &mut Vec<u8>) -> Option<()> {
        let before = out.len();
        match self.algorithm {
            CompressionAlgorithm::Zlib => {
                let data = miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(packet, complen).ok()?;
                out.extend_from_slice(&data);
            }
            CompressionAlgorithm::Zstd => {
                out.resize(before + complen, 0);
                let mut decoder = ruzstd::decoding::FrameDecoder::new();
                let n = decoder.decode_all(packet, &mut out[before..]).ok()?;
                out.truncate(before + n);
            }
        }
        (out.len() - before == complen).then_some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_packet_comes_back_and_a_wrong_length_does_not() {
        let packet = b"a packet that is long enough to be compressed ".repeat(9);
        for algorithm in [CompressionAlgorithm::Zlib, CompressionAlgorithm::Zstd] {
            let context = CompressContext { algorithm, level: 3 };
            let packed = context.compress(&packet).unwrap();
            let mut out = b"before".to_vec();
            context.uncompress(&packed, packet.len(), &mut out).unwrap();
            assert_eq!(out, [b"before", &packet[..]].concat());
            assert!(context.uncompress(&packed, packet.len() - 1, &mut out).is_none());
        }
    }
}
