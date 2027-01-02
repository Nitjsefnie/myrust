// Copyright (c) 2019, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, plugin/x/src/ngs/protocol_flusher_compression.cc, plugin/x/src/ngs/message_decoder.cc
// (Compressed_message_decoder), plugin/x/protocol/stream/compression/*.h.

//! Compressed frames: several messages, or one, in a frame of its own kind. The deflate of a connection is one stream for each direction;
//! what is made by LZ4 and Zstandard is whole in each frame.

use crate::messages::ServerMessages;
use crate::protobuf::{Reader, put_field_varint, put_varint};
use crate::xpl_error::*;
use lz4_flex::frame::{BlockMode, BlockSize, FrameDecoder, FrameEncoder, FrameInfo};
use miniz_oxide::deflate::core::{CompressorOxide, create_comp_flags_from_zip_params};
use miniz_oxide::deflate::stream::deflate;
use miniz_oxide::inflate::stream::{InflateState, inflate};
use miniz_oxide::{DataFormat, MZError, MZFlush};
use ruzstd::decoding::StreamingDecoder;
use ruzstd::encoding::{CompressionLevel, compress_to_vec};
use session::GLOBAL;
use std::io::{self, Read, Write};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CompressionAlgorithm {
    #[default]
    None,
    Deflate,
    Lz4,
    Zstd,
}

/// What a client has asked for
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompressionOptions {
    pub algorithm: CompressionAlgorithm,
    /// How many messages come together; less than 1 is no limit.
    pub max_messages: i64,
    /// Whether messages of different kinds may
    pub combines: bool,
    pub level: i32,
}

/// `get_adjusted_compression_level`
pub fn adjusted_level(algorithm: CompressionAlgorithm, level: Option<i64>) -> i32 {
    let (default, least, most) = match algorithm {
        CompressionAlgorithm::Deflate => (
            GLOBAL.mysqlx_deflate_default_compression_level.get(),
            1,
            GLOBAL.mysqlx_deflate_max_client_compression_level.get(),
        ),
        CompressionAlgorithm::Lz4 => (
            GLOBAL.mysqlx_lz4_default_compression_level.get(),
            0,
            GLOBAL.mysqlx_lz4_max_client_compression_level.get(),
        ),
        CompressionAlgorithm::Zstd => (
            GLOBAL.mysqlx_zstd_default_compression_level.get(),
            // `ZSTD_minCLevel`
            -(1 << 17),
            GLOBAL.mysqlx_zstd_max_client_compression_level.get(),
        ),
        CompressionAlgorithm::None => return 1,
    };
    match level {
        None => default.min(most),
        Some(0) if algorithm == CompressionAlgorithm::Zstd => 1.min(most),
        Some(level) => level.max(least.into()).min(most.into()) as i32,
    }
}

// Sending

/// `Compression_type`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Style {
    Single,
    Multiple,
    Group,
}

/// `Protocol_flusher_compression`: the messages from `start` in the buffer on go into a compressed frame.
pub struct Compressor {
    algorithm: Algorithm,
    style: Style,
    max_messages: i64,
    open: Option<Open>,
}

struct Open {
    start: usize,
    id: u8,
    messages: i64,
}

// shortcut: Zstandard has one level and LZ4 its fast one, whatever the client wants; other levels when the crates have them.
enum Algorithm {
    Deflate(Box<CompressorOxide>),
    Lz4,
    Zstd,
}

/// Bytes before and after, of the payloads
pub type Counts = (i64, i64);

impl Compressor {
    pub fn new(options: &CompressionOptions) -> Option<Compressor> {
        let algorithm = match options.algorithm {
            CompressionAlgorithm::None => return None,
            CompressionAlgorithm::Deflate => {
                let flags = create_comp_flags_from_zip_params(options.level, 15, 0);
                Algorithm::Deflate(Box::new(CompressorOxide::new(flags)))
            }
            CompressionAlgorithm::Lz4 => Algorithm::Lz4,
            CompressionAlgorithm::Zstd => Algorithm::Zstd,
        };
        Some(Compressor {
            algorithm,
            style: match options.combines {
                _ if options.max_messages == 1 => Style::Single,
                true => Style::Group,
                false => Style::Multiple,
            },
            max_messages: options.max_messages,
            open: None,
        })
    }

    /// `handle_compression`: before a message goes into the buffer
    pub fn before_message(&mut self, buffer: &mut Vec<u8>, id: u8, can_be_compressed: bool) -> Counts {
        let Some(open) = &mut self.open else {
            if can_be_compressed {
                self.begin(buffer, id);
            }
            return (0, 0);
        };
        if can_be_compressed {
            open.messages += 1;
            let is_other = self.style == Style::Multiple && open.id != id;
            let is_full = self.max_messages > 0 && open.messages >= self.max_messages;
            if !is_other && !is_full {
                return (0, 0);
            }
        }
        let counts = self.end(buffer);
        if can_be_compressed {
            self.begin(buffer, id);
        }
        counts
    }

    fn begin(&mut self, buffer: &[u8], id: u8) {
        self.open = Some(Open {
            start: buffer.len(),
            id,
            messages: 0,
        });
    }

    /// `abort_last_compressed`
    pub fn abort_message(&mut self) {
        if self.style == Style::Single {
            self.open = None;
        }
    }

    /// `end_compression`: what came since `begin` becomes one frame.
    pub fn end(&mut self, buffer: &mut Vec<u8>) -> Counts {
        let Some(open) = self.open.take() else { return (0, 0) };
        let plain = buffer.split_off(open.start);
        let packed = self.algorithm.compress(&plain);
        buffer.extend_from_slice(&[0, 0, 0, 0, ServerMessages::COMPRESSION]);
        if self.style != Style::Group {
            put_field_varint(buffer, 2, open.id.into());
        }
        // Each of the two numbers takes five bytes.
        buffer.push(1 << 3);
        put_fixed_varint(buffer, plain.len());
        buffer.push(4 << 3 | 2);
        put_fixed_varint(buffer, packed.len());
        buffer.extend_from_slice(&packed);
        let length = (buffer.len() - open.start - 4) as u32;
        buffer[open.start..open.start + 4].copy_from_slice(&length.to_le_bytes());
        (plain.len() as i64, packed.len() as i64)
    }
}

fn put_fixed_varint(out: &mut Vec<u8>, number: usize) {
    (0..4).for_each(|i| out.push((number >> (7 * i)) as u8 | 0x80));
    put_varint(out, (number >> 28 & 0xF) as u64);
}

impl Algorithm {
    fn compress(&mut self, plain: &[u8]) -> Vec<u8> {
        match self {
            Algorithm::Deflate(stream) => {
                let (mut out, mut left) = (Vec::with_capacity(plain.len() / 2 + 64), plain);
                let mut part = [0; 4096];
                loop {
                    let done = deflate(stream, left, &mut part, MZFlush::Sync);
                    left = &left[done.bytes_consumed..];
                    out.extend_from_slice(&part[..done.bytes_written]);
                    if left.is_empty() && done.bytes_written < part.len() || done.status.is_err() {
                        return out;
                    }
                }
            }
            Algorithm::Lz4 => {
                let info = FrameInfo::new()
                    .block_mode(BlockMode::Independent)
                    .block_size(BlockSize::Max64KB);
                let mut encoder = FrameEncoder::with_frame_info(info, Vec::new());
                let written = encoder.write_all(plain).and_then(|()| Ok(encoder.finish()?));
                written.expect("writing into memory does not fail")
            }
            Algorithm::Zstd => compress_to_vec(plain, CompressionLevel::Fastest),
        }
    }
}

// Receiving

/// `Decompression_algorithm_interface`: what a connection keeps between its frames
pub enum Decompressor {
    Deflate(Box<InflateState>),
    Lz4,
    Zstd,
}

impl Decompressor {
    pub fn new(algorithm: CompressionAlgorithm) -> Option<Decompressor> {
        Some(match algorithm {
            CompressionAlgorithm::None => return None,
            CompressionAlgorithm::Deflate => Decompressor::Deflate(InflateState::new_boxed(DataFormat::Zlib)),
            CompressionAlgorithm::Lz4 => Decompressor::Lz4,
            CompressionAlgorithm::Zstd => Decompressor::Zstd,
        })
    }

    /// The bytes that a payload stands for, as they are read
    pub fn open<'a>(&'a mut self, payload: &'a [u8]) -> Box<dyn Read + 'a> {
        match self {
            Decompressor::Deflate(state) => Box::new(Inflate { state, payload }),
            Decompressor::Lz4 => Box::new(FrameDecoder::new(payload)),
            Decompressor::Zstd => Box::new(Unzstd { payload, frame: None }),
        }
    }
}

struct Inflate<'a> {
    state: &'a mut InflateState,
    payload: &'a [u8],
}

impl Read for Inflate<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let done = inflate(self.state, self.payload, out, MZFlush::None);
        self.payload = &self.payload[done.bytes_consumed..];
        match done.status {
            Ok(_) | Err(MZError::Buf) => Ok(done.bytes_written),
            Err(_) => Err(io::ErrorKind::InvalidData.into()),
        }
    }
}

/// One frame after the other
struct Unzstd<'a> {
    payload: &'a [u8],
    frame: Option<StreamingDecoder<&'a [u8], ruzstd::decoding::FrameDecoder>>,
}

impl Read for Unzstd<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        loop {
            if let Some(frame) = &mut self.frame {
                let read = frame.read(out)?;
                if read > 0 || out.is_empty() {
                    return Ok(read);
                }
                self.payload = frame.get_ref();
                self.frame = None;
            }
            if self.payload.is_empty() {
                return Ok(0);
            }
            self.frame = Some(StreamingDecoder::new(self.payload).map_err(io::Error::other)?);
        }
    }
}

/// `parse_compressed_header`: the length that the messages have together, if the client tells it, and the payload, which comes last.
pub fn parse_compressed_header(frame: &[u8]) -> Result<(Option<u64>, &[u8])> {
    let bad = || ErrorCode::new(ER_X_BAD_COMPRESSED_FRAME, "Invalid compressed frame.");
    let mut reader = Reader::new(frame);
    let mut size = None;
    while !reader.is_empty() {
        let (number, wire) = reader.tag().map_err(|_| bad())?;
        match number {
            1 => size = Some(reader.varint().map_err(|_| bad())?).filter(|size| *size != 0),
            3 => drop(reader.varint().map_err(|_| bad())?),
            4 => {
                let length = reader.varint().map_err(|_| bad())?;
                return match length {
                    0 => Err(bad()),
                    _ => Ok((size, reader.rest())),
                };
            }
            _ => reader.skip(number, wire).map_err(|_| bad())?,
        }
    }
    Err(bad())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(algorithm: CompressionAlgorithm) {
        let options = CompressionOptions {
            algorithm,
            max_messages: -1,
            combines: true,
            level: 3,
        };
        let mut compressor = Compressor::new(&options).unwrap();
        let mut decompressor = Decompressor::new(algorithm).unwrap();
        for round in 0u8..3 {
            let mut buffer = b"before".to_vec();
            let mut expected = Vec::new();
            for n in 0..200u8 {
                assert_eq!(compressor.before_message(&mut buffer, 13, true), (0, 0));
                let message = [&[n; 40][..], &[round]].concat();
                buffer.extend_from_slice(&message);
                expected.extend_from_slice(&message);
            }
            let (plain, packed) = compressor.before_message(&mut buffer, 17, false);
            assert_eq!(plain as usize, expected.len());
            assert!(packed < plain / 2);
            let frame = buffer.strip_prefix(b"before").unwrap();
            assert_eq!(
                frame.len(),
                4 + u32::from_le_bytes(frame[..4].try_into().unwrap()) as usize
            );
            assert_eq!(frame[4], 19);
            let (size, payload) = parse_compressed_header(&frame[5..]).unwrap();
            assert_eq!((size, payload.len()), (Some(plain as u64), packed as usize));
            let mut got = Vec::new();
            decompressor.open(payload).read_to_end(&mut got).unwrap();
            assert!(got == expected, "{algorithm:?}, round {round}");
        }
    }

    #[test]
    fn what_is_packed_can_be_read() {
        round_trip(CompressionAlgorithm::Deflate);
        round_trip(CompressionAlgorithm::Lz4);
        round_trip(CompressionAlgorithm::Zstd);
    }

    #[test]
    fn messages_of_one_kind_together() {
        let mut compressor = Compressor::new(&CompressionOptions {
            algorithm: CompressionAlgorithm::Lz4,
            max_messages: 0,
            combines: false,
            level: 0,
        })
        .unwrap();
        let mut buffer = Vec::new();
        let counts = [12, 12, 13, 13, 17].map(|id| {
            let counts = compressor.before_message(&mut buffer, id, id != 17);
            buffer.extend_from_slice(b"0123456789");
            counts.0
        });
        assert_eq!(counts, [0, 0, 20, 0, 20]);
        assert!(buffer.ends_with(b"0123456789"));
    }
}
