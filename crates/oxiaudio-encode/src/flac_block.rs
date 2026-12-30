//! One block ("frame") of FLAC, from integers to bytes (RFC 9639, section 9).
//!
//! `flacenc` 0.5.1 has only the codes with parameters up to 14. A block of 20 or 24 bits with loud and quiet parts
//! does not fit them and had to be stored as plain samples. Quiet negative samples of 24 bits begin with the bytes
//! `FF F8` or `FF F9`, as a block does: ffmpeg then took samples for blocks, and lost audio. Here all codes of FLAC
//! are used (parameters up to 30), each part of a block has its own, and the size of every choice is counted
//! exactly. Plain samples remain for noise at full scale.
//!
//! This file uses nothing else of its crate, so that another crate can carry a copy of it.

/// Largest number of parts of a block, as a power of two; more are not allowed in the "streamable subset"
const MAX_PARTITION_ORDER: u32 = 8;
/// Parameters 0 to 30; 31 would mean plain numbers
const PARAMETERS: usize = 31;
/// Bits of a coefficient of the linear prediction, with its sign
const PRECISION: u32 = 14;

/// Bits from the highest to the lowest, collected to bytes.
#[derive(Default)]
struct Bits {
    bytes: Vec<u8>,
    /// The lowest `waiting` bits are not in `bytes` yet; `waiting` is below 8 between two calls
    buffer: u64,
    waiting: u32,
}

impl Bits {
    /// Append the lowest `count` (0 to 32) bits of `value`.
    fn put(&mut self, value: u64, count: u32) {
        self.buffer = self.buffer << count | (value & ((1 << count) - 1));
        self.waiting += count;
        while self.waiting >= 8 {
            self.waiting -= 8;
            self.bytes.push((self.buffer >> self.waiting) as u8);
        }
    }

    fn put_signed(&mut self, value: i64, count: u32) {
        self.put(value as u64, count);
    }

    /// `zeros` times 0, then 1
    fn put_unary(&mut self, mut zeros: u64) {
        while zeros >= 32 {
            self.put(0, 32);
            zeros -= 32;
        }
        self.put(1, zeros as u32 + 1);
    }

    fn fill_byte(&mut self) {
        self.put(0, (8 - self.waiting) % 8);
    }
}

/// CRC of `bits` (8 or 16) bits with the start value 0
fn crc(bytes: &[u8], polynomial: u32, bits: u32) -> u32 {
    let top = 1 << (bits - 1);
    let mask = (top << 1) - 1;
    bytes.iter().fold(0, |crc, &byte| {
        (0..8).fold(crc ^ u32::from(byte) << (bits - 8), |crc, _| {
            (crc << 1 ^ if crc & top == 0 { 0 } else { polynomial }) & mask
        })
    })
}

/// How the differences between the samples and their prediction are stored.
struct Coding {
    /// The block has 2^`order` parts
    order: u32,
    /// One for each part
    parameters: Vec<u32>,
    /// Bits of the field for a parameter: 4 or 5
    field: u32,
    bits: u64,
}

/// A difference without its sign: 0, -1, 1, -2, 2 ... become 0, 1, 2, 3, 4 ...
fn fold(difference: i64) -> u64 {
    (difference << 1 ^ difference >> 63) as u64
}

impl Coding {
    /// The shortest coding of `differences`, the first of which belongs to the sample at `start` of the block.
    fn shortest(differences: &[i64], start: usize) -> Self {
        let length = start + differences.len();
        let finest = (0..=MAX_PARTITION_ORDER)
            .rev()
            .find(|&order| length.is_multiple_of(1 << order) && length >> order > start)
            .unwrap_or(0);
        // For each part and each parameter the number of bits
        let mut parts: Vec<[u64; PARAMETERS]> = part_ranges(length, start, finest)
            .map(|range| {
                let part = &differences[range];
                std::array::from_fn(|k| {
                    let quotients: u64 = part.iter().map(|&d| fold(d) >> k).sum();
                    quotients + part.len() as u64 * (k as u64 + 1)
                })
            })
            .collect();
        let mut best = Self::with_parts(&parts, finest);
        for order in (0..finest).rev() {
            parts = parts
                .chunks_exact(2)
                .map(|pair| std::array::from_fn(|k| pair[0][k] + pair[1][k]))
                .collect();
            let coding = Self::with_parts(&parts, order);
            if coding.bits < best.bits {
                best = coding;
            }
        }
        best
    }

    fn with_parts(parts: &[[u64; PARAMETERS]], order: u32) -> Self {
        let with_field = |field: u32| {
            // The highest value of the field has another meaning
            let choices = (1 << field) - 1;
            let mut bits = 2 + 4;
            let mut parameters = Vec::with_capacity(parts.len());
            for part in parts {
                let (k, size) = part[..choices]
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, size)| **size)
                    .map_or((0, 0), |(k, size)| (k as u32, *size));
                parameters.push(k);
                bits += u64::from(field) + size;
            }
            Self {
                order,
                parameters,
                field,
                bits,
            }
        };
        let (short, long) = (with_field(4), with_field(5));
        if long.bits < short.bits {
            long
        } else {
            short
        }
    }

    fn write(&self, differences: &[i64], start: usize, out: &mut Bits) {
        out.put(u64::from(self.field - 4), 2);
        out.put(u64::from(self.order), 4);
        let ranges = part_ranges(start + differences.len(), start, self.order);
        for (range, &k) in ranges.zip(&self.parameters) {
            out.put(u64::from(k), self.field);
            for &difference in &differences[range] {
                let value = fold(difference);
                out.put_unary(value >> k);
                out.put(value, k);
            }
        }
    }
}

/// The parts of a block of `length` samples as ranges of its differences, which begin at the sample `start`
fn part_ranges(
    length: usize,
    start: usize,
    order: u32,
) -> impl Iterator<Item = std::ops::Range<usize>> {
    let size = length >> order;
    (0..1_usize << order).map(move |i| (i * size).saturating_sub(start)..(i + 1) * size - start)
}

/// How one channel is stored.
enum Kind {
    Constant,
    Plain,
    /// Differences to a prediction of the given number of samples before
    Fixed(usize, Vec<i64>, Coding),
    Linear(Linear, Vec<i64>, Coding),
}

struct Linear {
    /// From the latest sample to the oldest one
    coefficients: Vec<i64>,
    shift: u32,
}

/// One channel of a block, or the middle or the side of two.
struct Channel {
    /// The samples without the lowest `wasted` bits, which are 0 in all of them
    samples: Vec<i64>,
    depth: u32,
    wasted: u32,
    kind: Kind,
    bits: u64,
}

impl Channel {
    fn shortest(mut samples: Vec<i64>, mut depth: u32, max_linear: usize) -> Self {
        let set = samples.iter().fold(0, |all, sample| all | sample);
        let constant = samples.iter().all(|sample| *sample == samples[0]);
        let wasted = if constant { 0 } else { set.trailing_zeros() };
        samples.iter_mut().for_each(|sample| *sample >>= wasted);
        depth -= wasted;

        let header = 8 + u64::from(wasted);
        let length = samples.len() as u64;
        let depth_64 = u64::from(depth);
        if constant {
            let bits = header + depth_64;
            return Self {
                samples,
                depth,
                wasted,
                kind: Kind::Constant,
                bits,
            };
        }
        let mut kind = Kind::Plain;
        let mut bits = header + length * depth_64;
        if let Some((order, differences)) = best_fixed(&samples) {
            let coding = Coding::shortest(&differences, order);
            let size = header + order as u64 * depth_64 + coding.bits;
            if size < bits {
                (kind, bits) = (Kind::Fixed(order, differences, coding), size);
            }
        }
        if let Some((linear, differences)) = Linear::for_samples(&samples, depth, max_linear) {
            let order = linear.coefficients.len();
            let coding = Coding::shortest(&differences, order);
            let fields = 4 + 5 + order as u64 * u64::from(PRECISION);
            let size = header + order as u64 * depth_64 + fields + coding.bits;
            if size < bits {
                (kind, bits) = (Kind::Linear(linear, differences, coding), size);
            }
        }
        Self {
            samples,
            depth,
            wasted,
            kind,
            bits,
        }
    }

    fn write(&self, out: &mut Bits) {
        let code = match &self.kind {
            Kind::Constant => 0,
            Kind::Plain => 1,
            Kind::Fixed(order, ..) => 8 + order,
            Kind::Linear(linear, ..) => 31 + linear.coefficients.len(),
        };
        out.put(code as u64, 7);
        if self.wasted == 0 {
            out.put(0, 1);
        } else {
            out.put(1, 1);
            out.put_unary(u64::from(self.wasted) - 1);
        }
        let plain = match &self.kind {
            Kind::Constant => 1,
            Kind::Plain => self.samples.len(),
            Kind::Fixed(order, ..) => *order,
            Kind::Linear(linear, ..) => linear.coefficients.len(),
        };
        for &sample in &self.samples[..plain] {
            out.put_signed(sample, self.depth);
        }
        match &self.kind {
            Kind::Constant | Kind::Plain => {}
            Kind::Fixed(order, differences, coding) => coding.write(differences, *order, out),
            Kind::Linear(linear, differences, coding) => {
                out.put(u64::from(PRECISION) - 1, 4);
                out.put(u64::from(linear.shift), 5);
                for &coefficient in &linear.coefficients {
                    out.put_signed(coefficient, PRECISION);
                }
                coding.write(differences, linear.coefficients.len(), out);
            }
        }
    }
}

/// Whether FLAC allows a difference: above -2^31 and below 2^31 (RFC 9639, 9.2.7.3)
fn allowed(difference: i64) -> bool {
    difference.unsigned_abs() < 1 << 31
}

/// The fixed predictor (order 0 to 4) with the smallest differences, and these.
fn best_fixed(samples: &[i64]) -> Option<(usize, Vec<i64>)> {
    let mut differences = samples.to_vec();
    let mut best: Option<(u64, usize, Vec<i64>)> = None;
    for order in 0..=4 {
        if order > 0 {
            differences = differences.windows(2).map(|w| w[1] - w[0]).collect();
        }
        if differences.is_empty() {
            break;
        }
        let sum: u64 = differences.iter().map(|d| d.unsigned_abs()).sum();
        let smaller = best.as_ref().is_none_or(|(least, ..)| sum < *least);
        if smaller && differences.iter().all(|&d| allowed(d)) {
            best = Some((sum, order, differences.clone()));
        }
    }
    best.map(|(_, order, differences)| (order, differences))
}

impl Linear {
    /// Linear prediction from the autocorrelation of the samples (Levinson and Durbin), and its differences.
    fn for_samples(samples: &[i64], depth: u32, max_order: usize) -> Option<(Self, Vec<i64>)> {
        let length = samples.len();
        if max_order == 0 || length <= 2 * max_order {
            return None;
        }
        // The first and the last quarter fade in and out (a Tukey window)
        let fade = (length / 4).max(1);
        let faded: Vec<f64> = samples
            .iter()
            .enumerate()
            .map(|(i, &sample)| {
                let edge = i.min(length - 1 - i);
                let window = if edge >= fade {
                    1.0
                } else {
                    0.5 - 0.5 * (std::f64::consts::PI * (edge as f64 + 0.5) / fade as f64).cos()
                };
                sample as f64 * window
            })
            .collect();
        let correlation: Vec<f64> = (0..=max_order)
            .map(|lag| faded.iter().zip(&faded[lag..]).map(|(a, b)| a * b).sum())
            .collect();

        let mut error = correlation[0];
        let mut current: Vec<f64> = Vec::new();
        let mut best: Option<(f64, Vec<f64>)> = None;
        for order in 1..=max_order {
            if error <= 0.0 {
                break;
            }
            let known: f64 = current
                .iter()
                .enumerate()
                .map(|(i, c)| c * correlation[order - 1 - i])
                .sum();
            let reflection = (correlation[order] - known) / error;
            let mirrored = current.iter().rev();
            let mut next: Vec<f64> = current
                .iter()
                .zip(mirrored)
                .map(|(c, m)| c - reflection * m)
                .collect();
            next.push(reflection);
            current = next;
            error *= 1.0 - reflection * reflection;
            // Expected size: the differences, the first samples and the coefficients
            let mean = (error / length as f64).max(1e-3);
            let bits = 0.5 * mean.log2() * (length - order) as f64
                + (order as u32 * (depth + PRECISION)) as f64;
            if bits.is_finite() && best.as_ref().is_none_or(|(least, _)| bits < *least) {
                best = Some((bits, current.clone()));
            }
        }
        let linear = Self::rounded(&best?.1)?;
        let differences = linear.differences(samples)?;
        Some((linear, differences))
    }

    /// The coefficients as integers of `PRECISION` bits and a shift to the right.
    fn rounded(coefficients: &[f64]) -> Option<Self> {
        let limit = 1_i64 << (PRECISION - 1);
        let largest = coefficients.iter().fold(0.0_f64, |m, c| m.max(c.abs()));
        if !largest.is_finite() || largest <= 0.0 {
            return None;
        }
        // The largest shift, at most 15, with which all of them fit
        let shift = (0..=15_u32)
            .rev()
            .find(|&s| largest * f64::from(1_u32 << s) < (limit - 1) as f64)?;
        // What rounding loses goes to the next coefficient
        let mut rest = 0.0;
        let coefficients = coefficients
            .iter()
            .map(|c| {
                let exact = c * f64::from(1_u32 << shift) + rest;
                let rounded = (exact.round() as i64).clamp(-limit, limit - 1);
                rest = exact - rounded as f64;
                rounded
            })
            .collect();
        Some(Self {
            coefficients,
            shift,
        })
    }

    /// `None` if there is one that FLAC does not allow.
    fn differences(&self, samples: &[i64]) -> Option<Vec<i64>> {
        let order = self.coefficients.len();
        samples
            .windows(order + 1)
            .map(|window| {
                let past = window[..order].iter().rev();
                let sum: i64 = self.coefficients.iter().zip(past).map(|(c, s)| c * s).sum();
                let difference = window[order] - (sum >> self.shift);
                allowed(difference).then_some(difference)
            })
            .collect()
    }
}

/// The number of a block, coded as UTF-8 codes a character, but up to 36 bits
fn coded_number(number: u64) -> Vec<u8> {
    if number < 0x80 {
        return vec![number as u8];
    }
    // `more` bytes with 6 bits each follow the first one, which has 6 - `more` bits
    let more = (1..6)
        .find(|more| number < 1 << (6 * more + 6 - more))
        .unwrap_or(6);
    let mark = 0xFF_u64 << (7 - more) & 0xFF;
    let mut bytes = vec![(mark | number >> (6 * more)) as u8];
    bytes.extend(
        (0..more)
            .rev()
            .map(|i| (0x80 | number >> (6 * i) & 0x3F) as u8),
    );
    bytes
}

fn header(length: usize, channels: u64, depth: u32, rate: u32, number: u64) -> Vec<u8> {
    let mut out = Bits::default();
    // Blocks of a fixed size, which are numbered
    out.put(0xFFF8, 16);
    // The length minus 1 stands in 16 bits at the end
    out.put(7, 4);
    let (rate_code, rate_field, rate_bits) = match rate {
        88_200 => (1, 0, 0),
        176_400 => (2, 0, 0),
        192_000 => (3, 0, 0),
        8_000 => (4, 0, 0),
        16_000 => (5, 0, 0),
        22_050 => (6, 0, 0),
        24_000 => (7, 0, 0),
        32_000 => (8, 0, 0),
        44_100 => (9, 0, 0),
        48_000 => (10, 0, 0),
        96_000 => (11, 0, 0),
        _ if rate <= 0xFFFF => (13, rate, 16),
        _ if rate.is_multiple_of(10) && rate / 10 <= 0xFFFF => (14, rate / 10, 16),
        // As in the header of the file
        _ => (0, 0, 0),
    };
    out.put(rate_code, 4);
    out.put(channels, 4);
    let depth_code = match depth {
        8 => 1,
        12 => 2,
        16 => 4,
        20 => 5,
        24 => 6,
        32 => 7,
        _ => 0,
    };
    out.put(depth_code, 3);
    out.put(0, 1);
    for byte in coded_number(number) {
        out.put(byte.into(), 8);
    }
    out.put(length as u64 - 1, 16);
    out.put(rate_field.into(), rate_bits);
    let check = crc(&out.bytes, 0x07, 8);
    out.bytes.push(check as u8);
    out.bytes
}

/// Encode a block of interleaved samples of `depth` (4 to 24) bits.
///
/// `pcm` holds 1 to 65,536 samples for each of the 1 to 8 `channels`; `number` counts the blocks of the file.
/// `max_linear` is the highest order of the linear prediction, 0 (none) to 12.
pub(crate) fn encode_block(
    pcm: &[i32],
    channels: usize,
    depth: u32,
    rate: u32,
    number: u64,
    max_linear: usize,
) -> Vec<u8> {
    let length = pcm.len() / channels;
    let encode = |samples: Vec<i64>, depth| Channel::shortest(samples, depth, max_linear);
    let mut code = channels as u64 - 1;
    let mut stored: Vec<Channel> = (0..channels)
        .map(|c| {
            let samples = pcm.iter().skip(c).step_by(channels);
            encode(samples.map(|&s| s.into()).collect(), depth)
        })
        .collect();
    if channels == 2 {
        let of_pairs = |f: fn(i64, i64) -> i64| -> Vec<i64> {
            let pairs = pcm.chunks_exact(2);
            pairs.map(|p| f(p[0].into(), p[1].into())).collect()
        };
        let side = encode(of_pairs(|left, right| left - right), depth + 1);
        let middle = encode(of_pairs(|left, right| (left + right) >> 1), depth);
        let [left, right] = [stored[0].bits, stored[1].bits];
        let sizes = [
            (left + right, 1),
            (left + side.bits, 8),
            (side.bits + right, 9),
            (middle.bits + side.bits, 10),
        ];
        // The first one of equal sizes
        code = sizes
            .iter()
            .min_by_key(|(size, _)| *size)
            .map_or(1, |s| s.1);
        match code {
            8 => stored[1] = side,
            9 => stored[0] = side,
            10 => stored = vec![middle, side],
            _ => {}
        }
    }
    let mut out = Bits {
        bytes: header(length, code, depth, rate, number),
        ..Bits::default()
    };
    for channel in &stored {
        channel.write(&mut out);
    }
    out.fill_byte();
    let check = crc(&out.bytes, 0x8005, 16);
    out.put(check.into(), 16);
    out.bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_are_coded_as_in_utf_8() {
        for c in [
            'a',
            '\u{7F}',
            '\u{80}',
            '\u{7FF}',
            '\u{800}',
            '\u{FFFF}',
            '\u{10000}',
            '\u{10FFFF}',
        ] {
            let expected = c.to_string().into_bytes();
            assert_eq!(coded_number(u32::from(c).into()), expected, "{c:?}");
        }
        assert_eq!(coded_number((1 << 31) - 1)[..2], [0xFD, 0xBF]);
        assert_eq!(coded_number(1 << 31)[..2], [0xFE, 0x82]);
        assert_eq!(
            coded_number((1 << 36) - 1),
            [0xFE, 0xBF, 0xBF, 0xBF, 0xBF, 0xBF, 0xBF]
        );
    }

    #[test]
    fn checksums_have_the_published_values() {
        // CRC-8/SMBUS and CRC-16/UMTS of the usual test text
        assert_eq!(crc(b"123456789", 0x07, 8), 0xF4);
        assert_eq!(crc(b"123456789", 0x8005, 16), 0xFEE8);
    }

    #[test]
    fn the_counted_size_is_the_written_one() {
        let mut state = 1_u32;
        for (case, depth) in [16, 24, 20, 24, 8].into_iter().enumerate() {
            for length in [1, 2, 5, 13, 24, 25, 192, 4096, 4097] {
                let samples: Vec<i64> = (0..length)
                    .map(|i| {
                        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                        let noise = i64::from(state as i32) >> (32 - depth);
                        match case {
                            0 => noise,
                            1 if i % 700 < 200 => noise,
                            1 => noise >> 12,
                            2 => noise >> 6 << 5,
                            3 => ((i as f64 * 0.05).sin() * 8e6) as i64 + (noise >> 14),
                            _ => 3,
                        }
                    })
                    .collect();
                let channel = Channel::shortest(samples, depth, 12);
                let mut out = Bits::default();
                channel.write(&mut out);
                let written = out.bytes.len() as u64 * 8 + u64::from(out.waiting);
                assert_eq!(channel.bits, written, "case {case}, {length} samples");
                assert!(written <= 8 + length as u64 * u64::from(depth) + 24);
            }
        }
    }

    /// Loud and quiet noise in one block: stored as plain samples, it had about one false start of a block, with
    /// a correct checksum, in 2,000 bytes.
    #[test]
    fn quiet_samples_do_not_look_like_blocks() {
        let mut state = 1_u32;
        let pcm: Vec<i32> = (0..2 * 8192)
            .map(|i| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                if i % 3000 < 1000 {
                    state as i32 >> 8
                } else {
                    state as i32 >> 20
                }
            })
            .collect();
        let block = encode_block(&pcm, 2, 24, 48_000, 0, 12);
        // `flac` 1.5 needs 71% for such audio
        assert!(block.len() < pcm.len() * 3 * 3 / 4, "{} bytes", block.len());
        let starts = |bytes: &[u8]| {
            let pairs = bytes.windows(2);
            pairs
                .filter(|w| w[0] == 0xFF && w[1] & 0xFE == 0xF8)
                .count()
        };
        let plain: Vec<u8> = pcm
            .iter()
            .flat_map(|s| s.to_be_bytes()[1..].to_vec())
            .collect();
        assert!(starts(&plain) > 1000);
        assert!(starts(&block) < 10);
    }
}
