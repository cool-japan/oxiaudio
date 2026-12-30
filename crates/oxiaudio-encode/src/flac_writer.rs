//! The one place where FLAC is written: every public FLAC function and encoder of this crate ends here.
//!
//! - **Exact samples.** Full scale is `2^(bits - 1)`, as in every reader: a sample that came from a file of
//!   `bits` bits returns bit for bit, `-1.0` is the lowest value, and `+1.0` is limited to the highest one.
//!   NaN and infinity have no value in FLAC and are an error.
//! - **Bounded size.** No block becomes larger than its plain samples, see `flac_block`. `flacenc` writes only the
//!   headers of the file and the MD5.
//! - **STREAMINFO.** Block sizes, frame sizes, length and MD5 are those of the samples in the file.

use std::io::Write;

use flacenc::bitsink::ByteSink;
use flacenc::component::{BitRepr, MetadataBlockData, Stream, StreamInfo};
use flacenc::source::{Context, Fill};
use oxiaudio_core::{f32_to_pcm, AudioBuffer, OxiAudioError};
use rayon::prelude::*;

use crate::flac_block::encode_block;

/// Blocks that are converted and encoded together, by several threads.
const BLOCKS_AT_ONCE: usize = 64;

/// Highest order of the linear prediction; readers of the "streamable subset" need no more up to 48 kHz.
const LINEAR_ORDER: usize = 12;

/// One above the largest payload of a metadata block, whose header has 24 bits for the length.
const METADATA_LIMIT: usize = 1 << 24;

/// A metadata block after STREAMINFO: its type and its payload.
pub(crate) type Metadata = (u8, Vec<u8>);

fn failed(error: impl std::fmt::Display) -> OxiAudioError {
    OxiAudioError::Encode(error.to_string())
}

// ─── Samples ──────────────────────────────────────────────────────────────────

/// Convert samples to integers of `bits` (1 to 32) bits: times `2^(bits - 1)`, rounded, limited to the range.
///
/// Multiplying by a power of two is exact, so that `k / 2^(bits - 1)` becomes `k` again.
pub(crate) fn quantize(samples: &[f32], bits: u8) -> Vec<i32> {
    samples
        .iter()
        .map(|&s| f32_to_pcm(s, u32::from(bits)))
        .collect()
}

/// Refuse NaN and infinity. `before` is the number of samples that came before these.
pub(crate) fn check_finite(samples: &[f32], before: usize) -> Result<(), OxiAudioError> {
    match samples.iter().position(|s| !s.is_finite()) {
        None => Ok(()),
        Some(at) => Err(OxiAudioError::Encode(format!(
            "FLAC cannot store the sample {} at index {}",
            samples[at],
            before + at
        ))),
    }
}

// ─── Blocks ───────────────────────────────────────────────────────────────────

/// What all blocks of a file have in common.
struct BlockEncoder {
    info: StreamInfo,
    sample_rate: u32,
    block_size: usize,
}

impl BlockEncoder {
    fn new(
        sample_rate: u32,
        channels: usize,
        bits: u8,
        block_size: usize,
    ) -> Result<Self, OxiAudioError> {
        Ok(Self {
            info: StreamInfo::new(sample_rate as usize, channels, bits.into()).map_err(failed)?,
            sample_rate,
            block_size,
        })
    }

    /// Encode the interleaved samples of block `number`; only the last block may be shorter than the others.
    fn encode(&self, pcm: &[i32], number: usize) -> Vec<u8> {
        encode_block(
            pcm,
            self.info.channels(),
            self.info.bits_per_sample() as u32,
            self.sample_rate,
            number as u64,
            LINEAR_ORDER,
        )
    }
}

// ─── Files ────────────────────────────────────────────────────────────────────

/// Takes samples in pieces of any length and keeps the finished blocks as bytes until [`Self::finish`].
pub(crate) struct FlacWriter {
    blocks: BlockEncoder,
    bits: u8,
    /// Whole blocks of samples, for the MD5
    context: Context,
    /// Samples of a block that is not full yet
    pending: Vec<i32>,
    encoded: Vec<u8>,
    block_count: usize,
    frame_count: usize,
    /// Bytes of the smallest and of the largest block
    smallest: usize,
    largest: usize,
}

impl FlacWriter {
    /// `bits` is 16, 20 or 24.
    pub(crate) fn new(
        sample_rate: u32,
        channels: usize,
        bits: u8,
        block_size: usize,
    ) -> Result<Self, OxiAudioError> {
        Ok(Self {
            blocks: BlockEncoder::new(sample_rate, channels, bits, block_size)?,
            bits,
            context: Context::new(bits.into(), channels),
            pending: Vec::new(),
            encoded: Vec::new(),
            block_count: 0,
            frame_count: 0,
            smallest: usize::MAX,
            largest: 0,
        })
    }

    /// Samples per channel in the finished blocks.
    pub(crate) fn frames_encoded(&self) -> usize {
        self.frame_count
    }

    fn samples_per_block(&self) -> usize {
        self.blocks.block_size * self.blocks.info.channels()
    }

    /// Append interleaved samples. If one is NaN or infinite, none of them is taken.
    pub(crate) fn push(&mut self, samples: &[f32]) -> Result<(), OxiAudioError> {
        let before = self.frame_count * self.blocks.info.channels() + self.pending.len();
        check_finite(samples, before)?;
        for part in samples.chunks(BLOCKS_AT_ONCE * self.samples_per_block()) {
            self.push_pcm(&quantize(part, self.bits))?;
        }
        Ok(())
    }

    fn push_pcm(&mut self, pcm: &[i32]) -> Result<(), OxiAudioError> {
        self.pending.extend_from_slice(pcm);
        let whole = self.pending.len() - self.pending.len() % self.samples_per_block();
        if whole > 0 {
            let rest = self.pending.split_off(whole);
            let blocks = std::mem::replace(&mut self.pending, rest);
            self.encode(&blocks)?;
        }
        Ok(())
    }

    /// Encode blocks, all of them full except perhaps the last one of the file.
    fn encode(&mut self, pcm: &[i32]) -> Result<(), OxiAudioError> {
        let size = self.samples_per_block();
        let first = self.block_count;
        let (blocks, context) = (&self.blocks, &mut self.context);
        let (hashed, encoded) = rayon::join(
            || context.fill_interleaved(pcm).map_err(failed),
            || {
                pcm.par_chunks(size)
                    .enumerate()
                    .map(|(i, block)| blocks.encode(block, first + i))
                    .collect::<Vec<_>>()
            },
        );
        hashed?;
        for block in encoded {
            self.smallest = self.smallest.min(block.len());
            self.largest = self.largest.max(block.len());
            self.block_count += 1;
            self.encoded.extend(block);
        }
        self.frame_count += pcm.len() / self.blocks.info.channels();
        Ok(())
    }

    /// Encode what is left and write the file. Nothing is written if there is an error before.
    pub(crate) fn finish<W: Write>(
        mut self,
        metadata: &[Metadata],
        dst: &mut W,
    ) -> Result<(), OxiAudioError> {
        let channels = self.blocks.info.channels();
        if !self.pending.len().is_multiple_of(channels) {
            return Err(OxiAudioError::Encode(format!(
                "the samples do not make whole frames of {channels} channels: {} left over",
                self.pending.len() % channels
            )));
        }
        let rest = std::mem::take(&mut self.pending);
        if !rest.is_empty() {
            self.encode(&rest)?;
        }

        // flacenc writes the headers from a stream without blocks; the finished blocks follow
        let mut head = Stream::with_stream_info(self.blocks.info.clone());
        let info = head.stream_info_mut();
        // The last block may be shorter and does not count (RFC 9639, 8.2). Readers take equal sizes as the sign
        // that the blocks are numbered, which they are here
        info.set_block_sizes(self.blocks.block_size, self.blocks.block_size)
            .map_err(failed)?;
        info.set_frame_sizes(self.smallest.min(self.largest), self.largest)
            .map_err(failed)?;
        info.set_total_samples(self.frame_count);
        info.set_md5_digest(&self.context.md5_digest());
        for (block_type, payload) in metadata {
            if payload.len() >= METADATA_LIMIT {
                return Err(OxiAudioError::Encode(format!(
                    "{} bytes of FLAC metadata of type {block_type}: a block holds at most {}",
                    payload.len(),
                    METADATA_LIMIT - 1
                )));
            }
            let block = MetadataBlockData::new_unknown(*block_type, payload).map_err(failed)?;
            head.add_metadata_block(block);
        }
        let mut sink = ByteSink::with_capacity(head.count_bits());
        head.write(&mut sink).map_err(failed)?;

        dst.write_all(sink.as_slice()).map_err(OxiAudioError::Io)?;
        dst.write_all(&self.encoded).map_err(OxiAudioError::Io)?;
        dst.flush().map_err(OxiAudioError::Io)
    }
}

/// Write `buf` as one FLAC file with the given metadata blocks after STREAMINFO.
pub(crate) fn write_flac<W: Write>(
    buf: &AudioBuffer<f32>,
    compression_level: u8,
    bits_per_sample: u8,
    metadata: &[Metadata],
    dst: &mut W,
) -> Result<(), OxiAudioError> {
    let mut writer = FlacWriter::new(
        buf.sample_rate,
        buf.channels.channel_count(),
        crate::flac_core::clamp_flac_bits(bits_per_sample),
        crate::flac_core::block_size_for_level(compression_level),
    )?;
    writer.push(&buf.samples)?;
    writer.finish(metadata, dst)
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxiaudio_core::AudioDecoder;

    #[test]
    fn one_to_eight_channels_return() {
        for channels in 1..=8_usize {
            for bits in [16, 20, 24] {
                let one = 1 << (bits - 1);
                let pcm: Vec<i32> = (0..700 * channels as i32)
                    .map(|i| (i * 7919) % one - (i % 3) * one / 2)
                    .map(|s| s.clamp(-one, one - 1))
                    .collect();
                let samples: Vec<f32> = pcm.iter().map(|&s| s as f32 / one as f32).collect();
                assert_eq!(quantize(&samples, bits), pcm);
                let mut writer = FlacWriter::new(48_000, channels, bits, 256).expect("writer");
                writer.push(&samples).expect("push");
                assert_eq!(writer.frames_encoded(), 512);
                let mut file = Vec::new();
                writer.finish(&[], &mut file).expect("finish");
                let found = oxiaudio_decode::SymphoniaDecoder
                    .decode(std::io::Cursor::new(file))
                    .expect("decode");
                assert!(found.samples == samples, "{channels} channels, {bits} bits");
            }
        }
        for channels in [0, 9, 12] {
            assert!(FlacWriter::new(48_000, channels, 16, 256).is_err());
        }
    }

    #[test]
    fn quantize_covers_all_depths() {
        let samples = [-2.0, -1.0, 0.0, 0.5, 1.0, f32::MAX];
        assert_eq!(quantize(&samples, 8), [-128, -128, 0, 64, 127, 127]);
        let (low, high) = (i32::MIN, i32::MAX);
        assert_eq!(quantize(&samples, 32), [low, low, 0, 1 << 30, high, high]);
    }
}
