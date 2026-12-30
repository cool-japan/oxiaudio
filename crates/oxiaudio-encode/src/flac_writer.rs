//! The one place where FLAC is written: every public FLAC function and encoder of this crate ends here.
//!
//! - **Exact samples.** Full scale is `2^(bits - 1)`, as in every reader: a sample that came from a file of
//!   `bits` bits returns bit for bit, `-1.0` is the lowest value, and `+1.0` is limited to the highest one.
//!   NaN and infinity have no value in FLAC and are an error.
//! - **Bounded size.** No block becomes larger than its plain samples. `flacenc` 0.5.1 chooses a fixed predictor
//!   by an estimate and does not look at the result; its codes end at a parameter of 14 bits, so that loud audio
//!   of 20 or 24 bits could grow a thousandfold. The size is counted here before a byte of the block is written.
//! - **Valid prediction.** `flacenc` cuts the differences of its linear prediction to 32 bits. A block in which
//!   one does not fit is encoded without linear prediction.
//! - **STREAMINFO.** Block sizes, frame sizes, length and MD5 are those of the samples in the file.

use std::io::Write;

use flacenc::bitsink::ByteSink;
use flacenc::component::{
    BitRepr, ChannelAssignment, Frame, Lpc, MetadataBlockData, Stream, StreamInfo, SubFrame,
    Verbatim,
};
use flacenc::config;
use flacenc::error::{Verified, Verify};
use flacenc::source::{Context, Fill, FrameBuf};
use oxiaudio_core::{f32_to_pcm, AudioBuffer, OxiAudioError};
use rayon::prelude::*;

/// Blocks that are converted and encoded together, by several threads.
const BLOCKS_AT_ONCE: usize = 64;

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

/// Encodes single blocks; every block is independent of the others.
struct BlockEncoder {
    info: StreamInfo,
    block_size: usize,
    predicting: Verified<config::Encoder>,
    without_lpc: Verified<config::Encoder>,
    plain: Verified<config::Encoder>,
}

impl BlockEncoder {
    fn new(
        sample_rate: u32,
        channels: usize,
        bits: u8,
        block_size: usize,
    ) -> Result<Self, OxiAudioError> {
        let config = |use_lpc: bool, use_fixed: bool| {
            let mut config = config::Encoder::default();
            config.block_size = block_size;
            config.subframe_coding.use_lpc = use_lpc;
            config.subframe_coding.use_fixed = use_fixed;
            config.into_verified().map_err(|(_, e)| failed(e))
        };
        Ok(Self {
            info: StreamInfo::new(sample_rate as usize, channels, bits.into()).map_err(failed)?,
            block_size,
            predicting: config(true, true)?,
            without_lpc: config(false, true)?,
            plain: config(false, false)?,
        })
    }

    /// Encode the interleaved samples of block `number`; only the last block may be shorter than the others.
    fn encode(&self, pcm: &[i32], number: usize) -> Result<Vec<u8>, OxiAudioError> {
        // `FrameBuf` refuses fewer than 32 samples, but takes a buffer that is not full
        let mut buffer =
            FrameBuf::with_size(self.info.channels(), self.block_size).map_err(failed)?;
        buffer.fill_interleaved(pcm).map_err(failed)?;
        let frame = self.encode_with(&self.predicting, &buffer, number)?;
        let frame = self.repair(frame, &buffer, pcm, number)?;

        let mut sink = ByteSink::with_capacity(frame.count_bits());
        frame.write(&mut sink).map_err(failed)?;
        Ok(sink.into_inner())
    }

    fn encode_with(
        &self,
        config: &Verified<config::Encoder>,
        buffer: &FrameBuf,
        number: usize,
    ) -> Result<Frame, OxiAudioError> {
        flacenc::encode_fixed_size_frame(config, buffer, number, &self.info).map_err(failed)
    }

    /// Make sure that `frame`, which holds `pcm`, is valid and not larger than plain samples.
    fn repair(
        &self,
        mut frame: Frame,
        buffer: &FrameBuf,
        pcm: &[i32],
        number: usize,
    ) -> Result<Frame, OxiAudioError> {
        if !lpc_fits(&frame, pcm) {
            frame = self.encode_with(&self.without_lpc, buffer, number)?;
        }
        frame = limit_subframes(frame, pcm)?;
        if frame.count_bits() > self.plain_bits(&frame) {
            frame = self.encode_with(&self.plain, buffer, number)?;
        }
        Ok(frame)
    }

    /// Size of the block of `frame` if all of its channels were stored as plain samples.
    fn plain_bits(&self, frame: &Frame) -> usize {
        let channel = plain_subframe_bits(frame.block_size(), self.info.bits_per_sample());
        let bits = frame.header().count_bits() + self.info.channels() * channel;
        // Filled up to a whole byte, then a checksum of 16 bits
        bits.div_ceil(8) * 8 + 16
    }
}

/// Size of one channel of a block as plain samples: a header of one byte and the samples.
fn plain_subframe_bits(block_size: usize, bits_per_sample: usize) -> usize {
    8 + block_size * bits_per_sample
}

/// Store the channels of a block plainly that prediction made larger.
fn limit_subframes(frame: Frame, pcm: &[i32]) -> Result<Frame, OxiAudioError> {
    let samples = frame.block_size();
    let plain_bits = |subframe: &SubFrame| match subframe {
        SubFrame::FixedLpc(s) => plain_subframe_bits(samples, s.bits_per_sample()),
        SubFrame::Lpc(s) => plain_subframe_bits(samples, s.bits_per_sample()),
        SubFrame::Constant(_) | SubFrame::Verbatim(_) => usize::MAX,
    };
    let (header, mut subframes) = frame.into_parts();
    for (channel, subframe) in subframes.iter_mut().enumerate() {
        let limit = plain_bits(subframe);
        if subframe.count_bits() > limit {
            let signal = channel_signal(header.channel_assignment(), channel, pcm);
            let bits = (limit - 8) / samples.max(1);
            *subframe = Verbatim::new(&signal, bits).map_err(failed)?.into();
        }
    }
    Frame::new(header, subframes.into_iter()).map_err(failed)
}

/// What is stored as the given channel of a block: a channel of `pcm`, or the middle or side of two.
fn channel_signal(assignment: &ChannelAssignment, channel: usize, pcm: &[i32]) -> Vec<i32> {
    let of_pairs = |f: fn(i32, i32) -> i32| pcm.chunks_exact(2).map(|p| f(p[0], p[1])).collect();
    match (assignment, channel) {
        (ChannelAssignment::Independent(channels), _) => pcm
            .iter()
            .skip(channel)
            .step_by(usize::from(*channels).max(1))
            .copied()
            .collect(),
        (ChannelAssignment::LeftSide, 0) => of_pairs(|left, _| left),
        (ChannelAssignment::RightSide, 1) => of_pairs(|_, right| right),
        (ChannelAssignment::MidSide, 0) => of_pairs(|left, right| (left + right) >> 1),
        _ => of_pairs(|left, right| left - right),
    }
}

/// Whether all differences of the linear prediction in `frame` fit into 32 bits.
fn lpc_fits(frame: &Frame, pcm: &[i32]) -> bool {
    (0..frame.subframe_count()).all(|channel| match frame.subframe(channel) {
        Some(SubFrame::Lpc(lpc)) => {
            let signal = channel_signal(frame.header().channel_assignment(), channel, pcm);
            differences_fit(lpc, &signal)
        }
        _ => true,
    })
}

/// Whether the differences between `signal` and its prediction by `lpc` are above -2^31 and below 2^31.
///
/// RFC 9639 (9.2.7.3) allows no others.
fn differences_fit(lpc: &Lpc, signal: &[i32]) -> bool {
    const LIMIT: u64 = i32::MAX as u64;
    let parameters = lpc.parameters();
    // From the oldest sample to the latest one
    let coefficients: Vec<i64> = (0..parameters.order())
        .rev()
        .filter_map(|i| parameters.coefficient(i))
        .map(i64::from)
        .collect();
    let shift = parameters.shift().max(0);

    // No prediction can be larger than this
    let peak = signal.iter().map(|s| u64::from(s.unsigned_abs())).max();
    let peak = peak.unwrap_or(0);
    let gain: u64 = coefficients.iter().map(|c| c.unsigned_abs()).sum();
    if ((gain * peak) >> shift) + 1 + peak <= LIMIT {
        return true;
    }
    signal.windows(coefficients.len() + 1).all(|window| {
        let (past, now) = window.split_at(coefficients.len());
        let products = coefficients.iter().zip(past);
        let sum: i64 = products.map(|(c, s)| c * i64::from(*s)).sum();
        (i64::from(now[0]) - (sum >> shift)).unsigned_abs() <= LIMIT
    })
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
                    .collect::<Result<Vec<_>, _>>()
            },
        );
        hashed?;
        for block in encoded? {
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
    use flacenc::component::{FrameHeader, FrameOffset, QuantizedParameters, Residual};
    use oxiaudio_core::AudioDecoder;

    /// Linear prediction of order 2 with a shift of 0; differences are cut to 32 bits, as flacenc does it.
    fn cut_lpc(coefficients: [i16; 2], signal: &[i32]) -> Lpc {
        let codes: Vec<u32> = (0..signal.len())
            .map(|t| {
                if t < 2 {
                    return 0;
                }
                let past = [signal[t - 1], signal[t - 2]];
                let sum: i64 = (0..2)
                    .map(|i| i64::from(coefficients[i]) * i64::from(past[i]))
                    .sum();
                let cut = (i64::from(signal[t]) - sum) as i32;
                ((cut << 1) ^ (cut >> 31)) as u32
            })
            .collect();
        let quotients: Vec<u32> = codes.iter().map(|c| c >> 14).collect();
        let remainders: Vec<u32> = codes.iter().map(|c| c & 0x3FFF).collect();
        let residual =
            Residual::new(0, signal.len(), 2, &[14], &quotients, &remainders).expect("residual");
        let parameters = QuantizedParameters::new(&coefficients, 2, 0, 15).expect("parameters");
        Lpc::new(&signal[..2], parameters, residual, 24).expect("linear prediction")
    }

    #[test]
    fn differences_beyond_32_bits_are_found() {
        let loud: Vec<i32> = (0..64).map(|t| (t % 5) * 2_000_000 - 4_000_000).collect();
        assert!(differences_fit(&cut_lpc([2, -1], &loud), &loud));
        assert!(!differences_fit(&cut_lpc([16_383, 0], &loud), &loud));
        // Only one difference is too large, by one: 2^31 - 1 is the limit
        let mut one = vec![0; 64];
        (one[40], one[41]) = (-131_072, 1);
        assert!(differences_fit(&cut_lpc([-16_384, 0], &one), &one));
        one[41] = 0;
        assert!(!differences_fit(&cut_lpc([-16_384, 0], &one), &one));
        // Large coefficients that cancel each other
        let same = vec![8_000_000; 64];
        assert!(differences_fit(&cut_lpc([16_383, -16_383], &same), &same));
    }

    #[test]
    fn a_block_with_cut_differences_is_replaced() {
        let pcm: Vec<i32> = (0..256).map(|t| (t % 5) * 2_000_000 - 4_000_000).collect();
        let blocks = BlockEncoder::new(48_000, 1, 24, 256).expect("encoder");
        let mut buffer = FrameBuf::with_size(1, 256).expect("buffer");
        buffer.fill_interleaved(&pcm).expect("fill");
        let header = FrameHeader::new(
            256,
            ChannelAssignment::Independent(1),
            24,
            48_000,
            FrameOffset::Frame(0),
        )
        .expect("header");
        let bad = SubFrame::from(cut_lpc([16_383, 0], &pcm));
        let bad = Frame::new(header, [bad].into_iter()).expect("frame");
        assert!(!lpc_fits(&bad, &pcm));
        assert!(bad.count_bits() > blocks.plain_bits(&bad));

        let good = blocks.repair(bad, &buffer, &pcm, 0).expect("repair");
        assert!(!matches!(good.subframe(0), Some(SubFrame::Lpc(_))));
        assert!(good.count_bits() <= blocks.plain_bits(&good));
    }

    #[test]
    fn the_plain_size_is_that_of_a_plain_block() {
        for (channels, bits) in [(1, 16), (2, 24), (3, 20), (8, 24)] {
            for samples in [1, 31, 100, 255, 256] {
                let blocks = BlockEncoder::new(44_100, channels, bits, 256).expect("encoder");
                let mut buffer = FrameBuf::with_size(channels, 256).expect("buffer");
                let pcm: Vec<i32> = (0..(samples * channels) as i32)
                    .map(|i| i * i % 1000)
                    .collect();
                buffer.fill_interleaved(&pcm).expect("fill");
                let frame = blocks
                    .encode_with(&blocks.plain, &buffer, 200)
                    .expect("block");
                if samples > 1 {
                    assert_eq!(frame.count_bits(), blocks.plain_bits(&frame));
                }
                assert!(frame.count_bits() <= blocks.plain_bits(&frame));
            }
        }
    }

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
