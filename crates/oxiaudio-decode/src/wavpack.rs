//! WavPack decoder in pure Rust, for the lossless files of WavPack 4 and 5.
//!
//! WavPack format documentation: <https://www.wavpack.com/wavpack_doc.html>
//!
//! # Scope
//!
//! - Integers of 8, 16, 24 and 32 bits, and 32-bit floats
//! - One or two channels, and files whose blocks together carry 4, 6, 8 or 12 channels
//! - The checksum of every block is compared: samples that differ from the original are an error, never a result
//!
//! Lossy ("hybrid") files, DSD, and the extended 32-bit mode of WavPack 5.5 are not decoded; they are an
//! [`OxiAudioError::UnsupportedFormat`]. Correction files (`.wvc`) are not read.

#![forbid(unsafe_code)]

use std::path::Path;

use oxiaudio_core::{pcm_to_f32, AudioBuffer, ChannelLayout, OxiAudioError, SampleFormat};

/// WavPack block magic bytes: `"wvpk"`.
pub const WAVPACK_MAGIC: &[u8] = &[0x77, 0x76, 0x70, 0x6B];

/// Size of a block header in bytes
const HEADER: usize = 32;
/// Samples per channel that a block can have; more is not WavPack
const MAX_BLOCK_SAMPLES: u32 = 0x3_0000;
/// Highest number of prediction passes
const MAX_TERMS: usize = 16;

// Flags of a block header. Bits 0 and 1 are the bytes of a sample, less 1.
const FLAG_MONO: u32 = 0x4;
const FLAG_HYBRID: u32 = 0x8;
const FLAG_JOINT_STEREO: u32 = 0x10;
const FLAG_FLOAT: u32 = 0x80;
const FLAG_INT32: u32 = 0x100;
const FLAG_INITIAL_BLOCK: u32 = 0x800;
const FLAG_FINAL_BLOCK: u32 = 0x1000;
/// Two channels with the same samples, stored once
const FLAG_FALSE_STEREO: u32 = 0x4000_0000;
const FLAG_DSD: u32 = 0x8000_0000;

/// Sample rates by bits 23 to 26 of the flags; 15 means that the rate is stored elsewhere
const RATES: [u32; 15] = [
    6_000, 8_000, 9_600, 11_025, 12_000, 16_000, 22_050, 24_000, 32_000, 44_100, 48_000, 64_000,
    88_200, 96_000, 192_000,
];

// Kinds of sub-blocks
const SUB_TERMS: u8 = 0x02;
const SUB_WEIGHTS: u8 = 0x03;
const SUB_HISTORY: u8 = 0x04;
const SUB_MEDIANS: u8 = 0x05;
const SUB_FLOAT_INFO: u8 = 0x08;
const SUB_INT32_INFO: u8 = 0x09;
const SUB_BITSTREAM: u8 = 0x0A;
const SUB_EXTRA_BITS: u8 = 0x0C;
const SUB_RIFF_HEADER: u8 = 0x21;
const SUB_SAMPLE_RATE: u8 = 0x27;
const SUB_EXTRA_BITS_NEW: u8 = 0x2C;
const SUB_CHECKSUM: u8 = 0x2F;

fn damaged(what: &str) -> OxiAudioError {
    OxiAudioError::Decode(format!("WavPack: {what}"))
}

fn unsupported(what: &str) -> OxiAudioError {
    OxiAudioError::UnsupportedFormat(format!("WavPack: {what} not supported"))
}

// ── Block header and sub-blocks ───────────────────────────────────────────────

#[derive(Debug, Clone)]
struct Header {
    /// Bytes of the block, with this header
    size: usize,
    version: u16,
    /// Samples per channel of the file, if known
    total: Option<u64>,
    /// Samples per channel before this block
    index: u64,
    /// Samples per channel of this block
    samples: u32,
    flags: u32,
    crc: u32,
}

impl Header {
    /// The header at the start of `data`
    fn parse(data: &[u8]) -> Result<Self, OxiAudioError> {
        let head: &[u8; HEADER] = data
            .first_chunk()
            .ok_or_else(|| damaged("block too short for its header"))?;
        if head[..4] != *WAVPACK_MAGIC {
            return Err(damaged("a block does not begin with 'wvpk'"));
        }
        let word =
            |at: usize| u32::from_le_bytes([head[at], head[at + 1], head[at + 2], head[at + 3]]);
        // the size counts neither the magic nor itself
        let size = word(4) as usize;
        if size < HEADER - 8 {
            return Err(damaged("a block is smaller than its header"));
        }
        // bytes 10 and 11 are bits 32 to 39 of the block index and of the total
        let total = (word(12) != u32::MAX)
            .then(|| u64::from(word(12)) + (u64::from(head[11]) << 32) - u64::from(head[11]));
        Ok(Header {
            size: size.saturating_add(8),
            version: u16::from_le_bytes([head[8], head[9]]),
            total,
            index: u64::from(word(16)) + (u64::from(head[10]) << 32),
            samples: word(20),
            flags: word(24),
            crc: word(28),
        })
    }

    fn has(&self, flag: u32) -> bool {
        self.flags & flag != 0
    }

    /// Whether the block stores one channel (which may stand for two)
    fn stores_one(&self) -> bool {
        self.has(FLAG_MONO | FLAG_FALSE_STEREO)
    }
}

/// The sub-blocks of a block: kind and content
struct SubBlocks<'a>(&'a [u8]);

impl<'a> Iterator for SubBlocks<'a> {
    type Item = Result<(u8, &'a [u8]), OxiAudioError>;

    fn next(&mut self) -> Option<Self::Item> {
        const ODD_SIZE: u8 = 0x40;
        const LARGE: u8 = 0x80;
        let data = std::mem::take(&mut self.0);
        if data.len() < 2 {
            return None;
        }
        let (words, start) = match (data[0] & LARGE != 0, data.get(2), data.get(3)) {
            (false, _, _) => (usize::from(data[1]), 2),
            (true, Some(&b), Some(&c)) => (
                usize::from(data[1]) | usize::from(b) << 8 | usize::from(c) << 16,
                4,
            ),
            _ => return Some(Err(damaged("a sub-block is cut off"))),
        };
        let odd = usize::from(data[0] & ODD_SIZE != 0);
        let end = start + 2 * words;
        if end > data.len() || odd > 2 * words {
            return Some(Err(damaged("a sub-block is larger than its block")));
        }
        self.0 = &data[end..];
        Some(Ok((data[0] & 0x3F, &data[start..end - odd])))
    }
}

/// Compares the checksum of a whole block with its header, which files of WavPack 5 have
fn check(block: &[u8]) -> Result<(), OxiAudioError> {
    let mut subs = SubBlocks(&block[HEADER..]);
    loop {
        let start = block.len() - subs.0.len();
        let Some(sub) = subs.next() else {
            return Ok(());
        };
        let (SUB_CHECKSUM, stored) = sub? else {
            continue;
        };
        let sum = block[..start].chunks_exact(2).fold(u32::MAX, |sum, b| {
            sum.wrapping_mul(3)
                .wrapping_add(u16::from_le_bytes([b[0], b[1]]).into())
        });
        let right = match *stored {
            [a, b, c, d] => sum == u32::from_le_bytes([a, b, c, d]),
            [a, b] => (sum ^ sum >> 16) as u16 == u16::from_le_bytes([a, b]),
            _ => false,
        };
        return if right {
            Ok(())
        } else {
            Err(damaged("a block has a wrong checksum"))
        };
    }
}

// ── Bits and numbers ──────────────────────────────────────────────────────────

/// Bits of a stream, the lowest bit of each byte first
struct Bits<'a> {
    data: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    fn bit(&mut self) -> Result<u32, OxiAudioError> {
        let byte = self
            .data
            .get(self.at / 8)
            .ok_or_else(|| damaged("the samples of a block are cut off"))?;
        let bit = byte >> (self.at % 8) & 1;
        self.at += 1;
        Ok(u32::from(bit))
    }

    /// A number of `count` bits (at most 32)
    fn number(&mut self, count: u32) -> Result<u32, OxiAudioError> {
        (0..count).try_fold(0, |value, place| Ok(value | self.bit()? << place))
    }

    /// The number of ones before the next zero, which must not be more than `most`
    fn ones(&mut self, most: u32) -> Result<u32, OxiAudioError> {
        let mut count = 0;
        while self.bit()? == 1 {
            count += 1;
            if count > most {
                return Err(damaged("a sample has an invalid code"));
            }
        }
        Ok(count)
    }

    /// A number whose length is stored in front of it (Elias gamma)
    fn long_number(&mut self) -> Result<u32, OxiAudioError> {
        let length = self.ones(32)?;
        if length < 2 {
            return Ok(length);
        }
        Ok(self.number(length - 1)? | 1 << (length - 1))
    }

    /// A number from 0 to `highest`, where the lower numbers have the shorter codes
    fn up_to(&mut self, highest: u32) -> Result<u32, OxiAudioError> {
        if highest == 0 {
            return Ok(0);
        }
        let length = 32 - highest.leading_zeros();
        let short = ((1u64 << length) - u64::from(highest) - 1) as u32;
        let code = self.number(length - 1)?;
        if code < short {
            return Ok(code);
        }
        Ok((code << 1).wrapping_sub(short) + self.bit()?)
    }
}

/// The number whose logarithm to base 2, in steps of 1/256, is `log`
fn exp2(log: i16) -> i32 {
    let size = u32::from(log.unsigned_abs());
    let mantissa = ((f64::from(size & 0xFF) / 256.0).exp2() * 256.0).round() as u32;
    let value = match size >> 8 {
        shift @ 0..=9 => mantissa >> (9 - shift),
        shift => mantissa.checked_shl(shift - 9).unwrap_or(0),
    } as i32;
    if log < 0 {
        value.wrapping_neg()
    } else {
        value
    }
}

// ── Entropy decoder ───────────────────────────────────────────────────────────

/// Three running medians of the sizes of the samples of one channel
#[derive(Debug, Default, Clone, Copy)]
struct Medians([u32; 3]);

impl Medians {
    fn get(&self, n: usize) -> u32 {
        (self.0[n] >> 4) + 1
    }

    fn raise(&mut self, n: usize) {
        let part = 128 >> n;
        let median = self.0[n];
        self.0[n] = median.wrapping_add((median.wrapping_add(part) / part).wrapping_mul(5));
    }

    fn lower(&mut self, n: usize) {
        let part = 128 >> n;
        let median = self.0[n];
        self.0[n] = median.wrapping_sub((median.wrapping_add(part - 2) / part).wrapping_mul(2));
    }
}

/// Reads the residuals of a block
struct Words<'a> {
    bits: Bits<'a>,
    medians: [Medians; 2],
    /// What the last code said about the next one
    one_held: bool,
    zero_held: bool,
    /// Rest of a run of zeros
    zeros: u32,
}

impl Words<'_> {
    fn next(&mut self, channel: usize) -> Result<i32, OxiAudioError> {
        let silent = self.medians.iter().all(|m| m.0[0] < 2);
        if silent && !self.zero_held && !self.one_held {
            if self.zeros > 0 {
                self.zeros -= 1;
                if self.zeros > 0 {
                    return Ok(0);
                }
            } else {
                self.zeros = self.bits.long_number()?;
                if self.zeros > 0 {
                    self.medians = Default::default();
                    return Ok(0);
                }
            }
        }

        let part = if self.zero_held {
            self.zero_held = false;
            0
        } else {
            let mut ones = self.bits.ones(16)?;
            if ones == 16 {
                ones = self.bits.long_number()?.wrapping_add(16);
            }
            let part = (ones >> 1) + u32::from(self.one_held);
            self.one_held = ones & 1 == 1;
            self.zero_held = !self.one_held;
            part
        };

        let medians = &mut self.medians[channel];
        let mut low = 0u32;
        for n in 0..part.min(2) as usize {
            low = low.wrapping_add(medians.get(n));
            medians.raise(n);
        }
        let last = part.min(2) as usize;
        let width = medians.get(last);
        if part > 2 {
            low = low.wrapping_add((part - 2).wrapping_mul(width));
            medians.raise(2);
        } else {
            medians.lower(last);
        }
        let high = low.wrapping_add(width - 1) & 0x7FFF_FFFF;
        low &= 0x7FFF_FFFF;
        let size = low + self.bits.up_to(high.saturating_sub(low))?;
        Ok(if self.bits.bit()? == 1 { !size } else { size } as i32)
    }
}

// ── Prediction ────────────────────────────────────────────────────────────────

/// One pass of the prediction; the weight and the history of both channels
#[derive(Debug, Default, Clone)]
struct Pass {
    term: i32,
    delta: i32,
    weights: [i32; 2],
    history: [[i32; 8]; 2],
}

/// `sample * weight / 1024`, rounded
fn weighted(weight: i32, sample: i32) -> i32 {
    ((i64::from(weight) * i64::from(sample) + 512) >> 10) as i32
}

impl Pass {
    /// A sample from its residual and the sample `source` that predicts it. The weight follows.
    fn sample(&mut self, channel: usize, source: i32, residual: i32) -> i32 {
        let weight = &mut self.weights[channel];
        let sample = weighted(*weight, source).wrapping_add(residual);
        if source != 0 && residual != 0 {
            let step = if (source ^ residual) < 0 {
                -self.delta
            } else {
                self.delta
            };
            *weight += step;
            if self.term < 0 {
                *weight = (*weight).clamp(-1024, 1024);
            }
        }
        sample
    }

    /// Turns the residuals of the pass into its samples; `data` has `channels` channels
    fn undo(&mut self, data: &mut [i32], channels: usize) {
        match self.term {
            17 | 18 => {
                for frame in data.chunks_exact_mut(channels) {
                    for (channel, value) in frame.iter_mut().enumerate() {
                        let [last, before, ..] = self.history[channel];
                        let slope = last.wrapping_sub(before);
                        let source =
                            last.wrapping_add(if self.term == 17 { slope } else { slope >> 1 });
                        *value = self.sample(channel, source, *value);
                        self.history[channel][1] = last;
                        self.history[channel][0] = *value;
                    }
                }
            }
            1..=8 => {
                let ahead = self.term as usize;
                for (at, frame) in data.chunks_exact_mut(channels).enumerate() {
                    for (channel, value) in frame.iter_mut().enumerate() {
                        *value = self.sample(channel, self.history[channel][at % 8], *value);
                        self.history[channel][(at + ahead) % 8] = *value;
                    }
                }
            }
            // the channels predict each other; `history[c]` is the last sample of the other channel
            _ => {
                for frame in data.chunks_exact_mut(2) {
                    let (left, right) = (frame[0], frame[1]);
                    match self.term {
                        -1 => {
                            frame[0] = self.sample(0, self.history[0][0], left);
                            frame[1] = self.sample(1, frame[0], right);
                        }
                        -2 => {
                            frame[1] = self.sample(1, self.history[1][0], right);
                            frame[0] = self.sample(0, frame[1], left);
                        }
                        _ => {
                            frame[0] = self.sample(0, self.history[0][0], left);
                            frame[1] = self.sample(1, self.history[1][0], right);
                        }
                    }
                    self.history[0][0] = frame[1];
                    self.history[1][0] = frame[0];
                }
            }
        }
    }
}

/// The passes of a block, in the order in which they are stored
fn passes(
    terms: &[u8],
    weights: &[u8],
    history: &[u8],
    one: bool,
) -> Result<Vec<Pass>, OxiAudioError> {
    let channels = if one { 1 } else { 2 };
    if terms.len() > MAX_TERMS || weights.len() > terms.len() * channels {
        return Err(damaged("a block has too many prediction terms"));
    }
    let mut passes = Vec::with_capacity(terms.len());
    let mut weights = weights.chunks_exact(channels);
    let mut numbers = history
        .chunks_exact(2)
        .map(|b| exp2(i16::from_le_bytes([b[0], b[1]])));
    for &byte in terms {
        let term = i32::from(byte & 0x1F) - 5;
        if !matches!(term, 1..=8 | 17 | 18) && (one || !matches!(term, -3..=-1)) {
            return Err(damaged("a block has an unknown prediction term"));
        }
        let mut pass = Pass {
            term,
            delta: i32::from(byte >> 5),
            ..Pass::default()
        };
        for (weight, &stored) in pass.weights.iter_mut().zip(weights.next().unwrap_or(&[])) {
            let value = i32::from(stored as i8) * 8;
            *weight = if value > 0 {
                value + ((value + 64) >> 7)
            } else {
                value
            };
        }
        // terms 17 and 18: two samples of the first channel, then of the second; others: sample by sample
        for n in 0..if term > 8 {
            2 * channels
        } else {
            term.max(1) as usize * channels
        } {
            let (channel, at) = if term > 8 {
                (n / 2, n % 2)
            } else {
                (n % channels, n / channels)
            };
            pass.history[channel][at] = numbers.next().unwrap_or(0);
        }
        passes.push(pass);
    }
    Ok(passes)
}

// ── From decoded integers to samples ──────────────────────────────────────────

/// Low bits of 32-bit integers that the main stream does not have
struct Int32Info {
    /// Bits of each sample that are stored apart
    sent: u32,
    zeros: u32,
    ones: u32,
    /// Bits that repeat the lowest one
    repeated: u32,
}

impl Int32Info {
    fn parse(data: &[u8]) -> Result<Self, OxiAudioError> {
        let [sent, zeros, ones, repeated] = match *data {
            [a, b, c, d] => [a, b, c, d].map(u32::from),
            [_, _, _, _, _] => return Err(unsupported("the extended 32-bit mode is")),
            _ => {
                return Err(damaged(
                    "the description of 32-bit samples has a wrong length",
                ))
            }
        };
        if [sent, zeros, ones, repeated].iter().any(|&bits| bits > 31) {
            return Err(damaged("the description of 32-bit samples is invalid"));
        }
        Ok(Int32Info {
            sent,
            zeros,
            ones,
            repeated,
        })
    }

    fn restore(&self, value: i32, extra: &mut Option<Bits<'_>>) -> Result<i32, OxiAudioError> {
        let mut value = value;
        if self.sent > 0 {
            let bits = extra
                .as_mut()
                .ok_or_else(|| damaged("the low bits of the samples are missing"))?;
            value = value << self.sent | bits.number(self.sent)? as i32;
        }
        Ok(if self.zeros > 0 {
            value << self.zeros
        } else if self.ones > 0 {
            (value.wrapping_add(1) << self.ones).wrapping_sub(1)
        } else if self.repeated > 0 {
            let low = value & 1;
            (value.wrapping_add(low) << self.repeated).wrapping_sub(low)
        } else {
            value
        })
    }
}

/// How floats were turned into integers
struct FloatInfo {
    flags: u8,
    shift: u32,
    max_exponent: u32,
    /// Exponent of full scale; 127 is 1.0
    norm_exponent: i32,
}

impl FloatInfo {
    const SHIFT_ONES: u8 = 0x01;
    const SHIFT_SAME: u8 = 0x02;
    const SHIFT_SENT: u8 = 0x04;
    const ZEROS_SENT: u8 = 0x08;
    const NEGATIVE_ZEROS: u8 = 0x10;
    const EXCEPTIONS: u8 = 0x20;

    fn parse(data: &[u8]) -> Result<Self, OxiAudioError> {
        match *data {
            [flags, shift, max, norm] if shift < 32 => Ok(FloatInfo {
                flags,
                shift: shift.into(),
                max_exponent: max.into(),
                norm_exponent: norm.into(),
            }),
            _ => Err(damaged("the description of float samples is invalid")),
        }
    }

    fn has(&self, flag: u8) -> bool {
        self.flags & flag != 0
    }

    /// Sign, exponent and mantissa of a float
    fn restore(
        &self,
        value: i32,
        extra: &mut Option<Bits<'_>>,
    ) -> Result<(u32, u32, u32), OxiAudioError> {
        let mut extra = |count: u32| {
            let bits = extra
                .as_mut()
                .ok_or_else(|| damaged("the low bits of the samples are missing"))?;
            bits.number(count)
        };
        if value == 0 {
            if self.has(Self::ZEROS_SENT) && extra(1)? == 1 {
                let mantissa = extra(23)?;
                let exponent = if self.max_exponent >= 25 {
                    extra(8)?
                } else {
                    0
                };
                return Ok((extra(1)?, exponent, mantissa));
            }
            let sign = if self.has(Self::NEGATIVE_ZEROS) {
                extra(1)?
            } else {
                0
            };
            return Ok((sign, 0, 0));
        }
        let value = value.wrapping_shl(self.shift);
        let sign = u32::from(value < 0);
        let mut size = value.unsigned_abs();
        if size >= 0x100_0000 {
            let mantissa = if self.has(Self::EXCEPTIONS) && extra(1)? == 1 {
                extra(23)?
            } else {
                0
            };
            return Ok((sign, 255, mantissa));
        }
        let mut exponent = self.max_exponent;
        let mut shifted = 0;
        while exponent > 0 && size & 0x80_0000 == 0 {
            exponent -= 1;
            if exponent == 0 {
                break;
            }
            shifted += 1;
            size <<= 1;
        }
        if shifted > 0 {
            let low = (1u32 << shifted) - 1;
            if self.has(Self::SHIFT_ONES) || (self.has(Self::SHIFT_SAME) && extra(1)? == 1) {
                size |= low;
            } else if self.has(Self::SHIFT_SENT) {
                size |= extra(shifted)?;
            }
        }
        Ok((sign, exponent, size & 0x7F_FFFF))
    }
}

// ── One block ─────────────────────────────────────────────────────────────────

/// The samples of a block, for one or two channels, and the number of its channels
fn decode_block(head: &Header, body: &[u8]) -> Result<(Vec<f32>, usize), OxiAudioError> {
    if head.has(FLAG_DSD) {
        return Err(unsupported("DSD is"));
    }
    if head.has(FLAG_HYBRID) {
        return Err(unsupported("lossy (hybrid) files are"));
    }
    if !(0x402..=0x410).contains(&head.version) {
        return Err(unsupported(&format!(
            "version {:#x} of the format is",
            head.version
        )));
    }
    if head.samples > MAX_BLOCK_SAMPLES {
        return Err(damaged("a block has too many samples"));
    }

    let (mut terms, mut weights, mut history): (&[u8], &[u8], &[u8]) = (&[], &[], &[]);
    let (mut medians, mut main, mut extra, mut int32, mut float) = (None, None, None, None, None);
    for sub in SubBlocks(body) {
        let (kind, data) = sub?;
        match kind {
            SUB_TERMS => terms = data,
            SUB_WEIGHTS => weights = data,
            SUB_HISTORY => history = data,
            SUB_MEDIANS => medians = Some(data),
            SUB_BITSTREAM => main = Some(data),
            SUB_EXTRA_BITS | SUB_EXTRA_BITS_NEW => extra = Some(data),
            SUB_INT32_INFO => int32 = Some(Int32Info::parse(data)?),
            SUB_FLOAT_INFO => float = Some(FloatInfo::parse(data)?),
            _ => {}
        }
    }

    let one = head.stores_one();
    let stored = if one { 1 } else { 2 };
    let numbers: Vec<u32> = medians
        .ok_or_else(|| damaged("a block has no medians"))?
        .chunks_exact(2)
        .map(|b| exp2(i16::from_le_bytes([b[0], b[1]])) as u32)
        .collect();
    if numbers.len() != 3 * stored {
        return Err(damaged("the medians of a block have a wrong length"));
    }
    let mut words = Words {
        bits: Bits {
            data: main.ok_or_else(|| damaged("a block has no samples"))?,
            at: 0,
        },
        medians: Default::default(),
        one_held: false,
        zero_held: false,
        zeros: 0,
    };
    for (channel, three) in words.medians.iter_mut().zip(numbers.chunks_exact(3)) {
        channel.0.copy_from_slice(three);
    }

    let mut data = Vec::with_capacity(head.samples as usize * stored);
    for n in 0..head.samples as usize * stored {
        data.push(words.next(n % stored)?);
    }
    // the encoder's last pass is stored first, and is undone last
    for pass in passes(terms, weights, history, one)?.iter_mut().rev() {
        pass.undo(&mut data, stored);
    }
    if head.has(FLAG_JOINT_STEREO) && !one {
        for frame in data.chunks_exact_mut(2) {
            frame[1] = frame[1].wrapping_sub(frame[0] >> 1);
            frame[0] = frame[0].wrapping_add(frame[1]);
        }
    }
    let crc = data.iter().fold(u32::MAX, |crc, &v| {
        crc.wrapping_mul(3).wrapping_add(v as u32)
    });
    if crc != head.crc {
        return Err(damaged(&format!(
            "the block at sample {} has a wrong checksum",
            head.index
        )));
    }

    let (stored_crc, mut extra) = match extra.and_then(<[u8]>::split_first_chunk) {
        Some((crc, bits)) => (
            Some(u32::from_le_bytes(*crc)),
            Some(Bits { data: bits, at: 0 }),
        ),
        None => (None, None),
    };
    let mut crc = u32::MAX;
    let mut samples = Vec::with_capacity(data.len());
    if head.has(FLAG_FLOAT) {
        let info = float.ok_or_else(|| damaged("a block of floats has no description of them"))?;
        let scale = 2f64.powi(127 - info.norm_exponent);
        for value in data {
            let (sign, exponent, mantissa) = info.restore(value, &mut extra)?;
            crc = crc
                .wrapping_mul(27)
                .wrapping_add(mantissa * 9)
                .wrapping_add(exponent * 3)
                .wrapping_add(sign);
            let sample = f32::from_bits(sign << 31 | exponent << 23 | mantissa);
            // most files need no scaling, and keep even the bits of a NaN
            samples.push(if scale == 1.0 {
                sample
            } else {
                (f64::from(sample) * scale) as f32
            });
        }
    } else {
        let shift = head.flags >> 13 & 0x1F;
        let bits = 8 * ((head.flags & 3) + 1);
        let info =
            if head.has(FLAG_INT32) {
                Some(int32.ok_or_else(|| {
                    damaged("a block of 32-bit samples has no description of them")
                })?)
            } else {
                None
            };
        for mut value in data {
            if let Some(info) = &info {
                value = info.restore(value, &mut extra)?;
                crc = crc
                    .wrapping_mul(9)
                    .wrapping_add((value as u32 & 0xFFFF) * 3)
                    .wrapping_add(value as u32 >> 16);
            }
            samples.push(pcm_to_f32(value << shift, bits));
        }
    }
    if stored_crc.is_some_and(|stored| stored != crc) && head.has(FLAG_FLOAT | FLAG_INT32) {
        return Err(damaged(&format!(
            "the low bits of the block at sample {} have a wrong checksum",
            head.index
        )));
    }

    if head.has(FLAG_FALSE_STEREO) && !head.has(FLAG_MONO) {
        samples = samples.iter().flat_map(|&s| [s, s]).collect();
        return Ok((samples, 2));
    }
    Ok((samples, stored))
}

/// A sample rate that is stored in a sub-block of its own, or in the header of the original WAV file
fn stored_rate(body: &[u8]) -> Option<u32> {
    let mut riff = None;
    for (kind, data) in SubBlocks(body).map_while(Result::ok) {
        match (kind, data) {
            (SUB_SAMPLE_RATE, &[a, b, c]) => return Some(u32::from_le_bytes([a, b, c, 0])),
            (SUB_SAMPLE_RATE, &[a, b, c, d]) => {
                return Some(u32::from_le_bytes([a, b, c, d & 0x7F]))
            }
            (SUB_RIFF_HEADER, data) if data.starts_with(b"RIFF") => {
                let format = data.windows(16).find(|w| w.starts_with(b"fmt "));
                riff = format.map(|f| u32::from_le_bytes([f[12], f[13], f[14], f[15]]));
            }
            _ => {}
        }
    }
    riff
}

// ── Public API ────────────────────────────────────────────────────────────────

/// Decode a WavPack file from raw bytes into an `AudioBuffer<f32>`.
///
/// Integers of `n` bits are divided by 2^(n - 1), as everywhere in OxiAudio: samples of 8, 16 and 24 bits, and
/// floats, are exactly those of the original. Data between or after the blocks, such as APEv2 tags, is skipped.
///
/// # Errors
///
/// - [`OxiAudioError::Decode`]: the data is not WavPack, is damaged (a checksum does not fit), or ends too early
/// - [`OxiAudioError::UnsupportedFormat`]: lossy ("hybrid") files, DSD, the extended 32-bit mode of WavPack 5.5,
///   and numbers of channels that [`ChannelLayout`] does not have
#[must_use = "discarding the Result ignores decode errors"]
pub fn decode_wavpack(data: &[u8]) -> Result<AudioBuffer<f32>, OxiAudioError> {
    Header::parse(data)?;

    let mut samples: Vec<f32> = Vec::new();
    let mut rate = None;
    let mut channels = 0usize;
    // number of the first sample; more than 0 in a piece of a longer file
    let mut first = None;
    // samples per channel that the file should have
    let mut expected = None;
    // the channels of the current stretch of time, from its first to its last block
    let mut parts: Vec<(Vec<f32>, usize)> = Vec::new();

    let mut rest = data;
    while let Some(at) = rest.windows(4).position(|w| w == WAVPACK_MAGIC) {
        rest = &rest[at..];
        let head = match Header::parse(rest) {
            Ok(head) => head,
            // the four letters can occur in a tag behind the blocks
            Err(_) if at > 0 => {
                rest = &rest[4..];
                continue;
            }
            Err(error) => return Err(error),
        };
        let Some(block) = rest.get(..head.size) else {
            if at > 0 {
                rest = &rest[4..];
                continue;
            }
            return Err(damaged("the last block is cut off"));
        };
        rest = &rest[head.size..];
        let body = &block[HEADER..];
        if rate.is_none() {
            let known = RATES.get((head.flags >> 23 & 0xF) as usize).copied();
            rate = known
                .filter(|_| head.samples > 0)
                .or_else(|| stored_rate(body))
                .filter(|&r| r > 0);
        }
        check(block)?;
        if head.samples == 0 {
            continue;
        }
        let first = *first.get_or_insert(head.index);
        if expected.is_none() {
            expected = Some(head.total.map(|total| total.saturating_sub(first)));
        }
        let so_far = samples.len().checked_div(channels).unwrap_or(0) as u64;
        if head.index != first + so_far {
            return Err(damaged(&format!(
                "a block is missing at sample {}",
                first + so_far
            )));
        }

        if head.has(FLAG_INITIAL_BLOCK) != parts.is_empty() {
            return Err(damaged("a block with channels is missing"));
        }
        parts.push(decode_block(&head, body)?);
        if !head.has(FLAG_FINAL_BLOCK) {
            continue;
        }
        let count = parts.iter().map(|part| part.1).sum();
        if channels == 0 {
            channels = count;
        }
        let frames = parts[0].0.len() / parts[0].1;
        if count != channels || parts.iter().any(|(part, n)| part.len() / n != frames) {
            return Err(damaged("the number of channels changes within the file"));
        }
        if let [(part, _)] = parts.as_slice() {
            samples.extend_from_slice(part);
        } else {
            for frame in 0..frames {
                for (part, n) in &parts {
                    samples.extend_from_slice(&part[frame * n..(frame + 1) * n]);
                }
            }
        }
        parts.clear();
    }
    if !parts.is_empty() {
        return Err(damaged("a block with channels is missing"));
    }
    let tag = [&b"APETAGEX"[..], b"TAG", b"ID3"]
        .iter()
        .any(|t| rest.starts_with(t));
    if !samples.is_empty() && expected == Some(None) && !rest.is_empty() && !tag {
        return Err(damaged(
            "there is something other than a block or a tag behind the samples",
        ));
    }

    let frames = samples.len().checked_div(channels).unwrap_or(0) as u64;
    let expected = match expected {
        Some(expected) => expected,
        None => Header::parse(data)?.total,
    };
    if let Some(expected) = expected.filter(|&expected| expected != frames) {
        return Err(damaged(&format!(
            "the file should have {expected} samples per channel, but has {frames}"
        )));
    }
    let layout = ChannelLayout::from(u16::try_from(channels).unwrap_or(u16::MAX));
    if channels != 0 && layout.channel_count() != channels {
        return Err(unsupported(&format!("a file of {channels} channels is")));
    }
    Ok(AudioBuffer {
        samples,
        sample_rate: rate.unwrap_or(44_100),
        channels: layout,
        format: SampleFormat::F32,
    })
}

/// Decode a WavPack file at `path` to `AudioBuffer<f32>`.
///
/// # Errors
///
/// - [`OxiAudioError::Io`]: file cannot be read.
/// - [`OxiAudioError::Decode`] / [`OxiAudioError::UnsupportedFormat`]: see [`decode_wavpack`].
#[must_use = "discarding the Result ignores decode errors"]
pub fn decode_wavpack_file(path: &Path) -> Result<AudioBuffer<f32>, OxiAudioError> {
    let data = std::fs::read(path).map_err(OxiAudioError::Io)?;
    decode_wavpack(&data)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A block without sub-blocks
    fn header(total: u32, samples: u32, flags: u32) -> Vec<u8> {
        let mut head = vec![0u8; HEADER];
        head[..4].copy_from_slice(WAVPACK_MAGIC);
        head[4..8].copy_from_slice(&(HEADER as u32 - 8).to_le_bytes());
        head[8..10].copy_from_slice(&0x0407u16.to_le_bytes());
        head[12..16].copy_from_slice(&total.to_le_bytes());
        head[20..24].copy_from_slice(&samples.to_le_bytes());
        head[24..28].copy_from_slice(&flags.to_le_bytes());
        head
    }

    const WHOLE: u32 = FLAG_INITIAL_BLOCK | FLAG_FINAL_BLOCK;

    #[test]
    fn a_file_without_samples_is_empty() {
        let buffer = decode_wavpack(&header(0, 0, WHOLE | FLAG_MONO | 1)).expect("a valid file");
        assert!(buffer.samples.is_empty());
    }

    #[test]
    fn what_is_not_wavpack_is_an_error() {
        for data in [&b""[..], b"wvpk", b"RIFF\0\0\0\0WAVE", &[0; 64]] {
            assert!(matches!(
                decode_wavpack(data),
                Err(OxiAudioError::Decode(_))
            ));
        }
    }

    #[test]
    fn lossy_and_dsd_are_unsupported() {
        for flag in [FLAG_HYBRID, FLAG_DSD] {
            let result = decode_wavpack(&header(1, 1, WHOLE | flag));
            assert!(matches!(result, Err(OxiAudioError::UnsupportedFormat(_))));
        }
    }

    #[test]
    fn a_block_smaller_than_its_header_is_an_error() {
        let mut data = header(0, 0, WHOLE);
        data[4..8].fill(0);
        assert!(matches!(
            decode_wavpack(&data),
            Err(OxiAudioError::Decode(_))
        ));
    }

    #[test]
    fn a_large_number_of_samples_without_data_is_an_error() {
        for samples in [0, 1, MAX_BLOCK_SAMPLES, u32::MAX] {
            let result = decode_wavpack(&header(u32::MAX - 1, samples, WHOLE));
            assert!(matches!(result, Err(OxiAudioError::Decode(_))));
        }
    }

    #[test]
    fn a_missing_file_is_an_io_error() {
        let path = std::env::temp_dir().join("oxiaudio_nonexistent_xyz_test.wv");
        assert!(matches!(
            decode_wavpack_file(&path),
            Err(OxiAudioError::Io(_))
        ));
    }

    #[test]
    fn bits_come_lowest_first() {
        let mut bits = Bits {
            data: &[0b1011_0011],
            at: 0,
        };
        assert_eq!(bits.number(3).ok(), Some(0b011));
        assert_eq!(bits.number(5).ok(), Some(0b10110));
        assert!(bits.bit().is_err());
    }

    #[test]
    fn logarithms() {
        // 0x100 is 1, and every 0x100 doubles
        for (log, value) in [
            (0, 0),
            (0x100, 1),
            (0x180, 1),
            (0x900, 256),
            (0xA00, 512),
            (-0x900, -256),
        ] {
            assert_eq!(exp2(log), value, "{log:#x}");
        }
    }
}
