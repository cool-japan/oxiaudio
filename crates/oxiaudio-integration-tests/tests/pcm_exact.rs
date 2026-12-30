//! Integer samples return bit for bit through every reader and writer of uncompressed audio.
//!
//! An integer `k` of `n` bits is `k / 2^(n - 1)` as `f32`. The bytes of the files are compared as well, so that two
//! equal errors in a reader and a writer cannot hide each other.

use std::io::Cursor;

use oxiaudio_core::{
    AudioBuffer, AudioDecoder, AudioEncoder, AudioMetadata, ChannelLayout, OxiAudioError, Sample,
    SampleFormat,
};
use oxiaudio_decode::{
    alaw_to_linear, decode_aiff, decode_aiffc_compressed, decode_au, decode_raw_pcm, decode_to_i16,
    decode_to_i32, ulaw_to_linear, RawPcmConfig, SymphoniaDecoder,
};
use oxiaudio_encode::{
    encode_aiff_with_metadata, encode_au, encode_wav_rf64, encode_wav_streaming,
    encode_wav_with_cues, write_aiff, write_aiff_with_chunks, write_aiffc, AiffBitDepth,
    AiffStreamEncoder, AiffcCodec, AuEncoding, FlacEncoder, WavBitDepth, WavEncoder,
    WavStreamEncoder,
};

type Outcome = Result<(), OxiAudioError>;

/// A check and what it is about.
type Check = (String, Box<dyn FnOnce() + std::panic::UnwindSafe>);

fn buffer(samples: Vec<f32>) -> AudioBuffer<f32> {
    AudioBuffer {
        samples,
        sample_rate: 48_000,
        channels: ChannelLayout::Stereo,
        format: SampleFormat::F32,
    }
}

/// All values of 8 and 16 bits; 65,536 values of 24 and 32 bits that `f32` can hold, with both ends.
fn integers(bits: u32) -> Vec<i32> {
    let one = 1_i64 << (bits - 1);
    if bits <= 16 {
        return (-one..one).map(|k| k as i32).collect();
    }
    let mut x = 7_u64;
    let mut pcm: Vec<i32> = (0..65_526)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x as i32) >> 8 << (bits - 24)
        })
        .collect();
    let highest = (0x7F_FFFF_i64 << (bits - 24)) as i32;
    let half = (one / 2) as i32;
    pcm.extend([
        -one as i32,
        highest,
        0,
        1,
        -1,
        half,
        -half,
        half + 256,
        3,
        -3,
    ]);
    pcm
}

fn as_f32(pcm: &[i32], bits: u32) -> Vec<f32> {
    let one = (1_i64 << (bits - 1)) as f64;
    pcm.iter().map(|&k| (f64::from(k) / one) as f32).collect()
}

fn little(pcm: &[i32], bits: u32) -> Vec<u8> {
    let width = bits as usize / 8;
    pcm.iter()
        .flat_map(|k| k.to_le_bytes()[..width].to_vec())
        .collect()
}

fn big(pcm: &[i32], bits: u32) -> Vec<u8> {
    let width = bits as usize / 8;
    pcm.iter()
        .flat_map(|k| k.to_be_bytes()[4 - width..].to_vec())
        .collect()
}

fn unsigned(pcm: &[i32]) -> Vec<u8> {
    pcm.iter().map(|k| (k + 128) as u8).collect()
}

fn wav_depth(bits: u32) -> WavBitDepth {
    match bits {
        8 => WavBitDepth::U8,
        16 => WavBitDepth::I16,
        24 => WavBitDepth::I24,
        _ => WavBitDepth::I32,
    }
}

/// How a file is read again; `None` for a kind of file that this workspace cannot read.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Reader {
    Symphonia,
    Aiff,
    Au,
    None,
}

struct Writer {
    name: &'static str,
    bits: u32,
    big_endian: bool,
    reader: Reader,
    write: fn(&AudioBuffer<f32>, u32, &mut Cursor<Vec<u8>>) -> Outcome,
}

fn wav_stream(buf: &AudioBuffer<f32>, bits: u32, out: &mut Cursor<Vec<u8>>) -> Outcome {
    let mut encoder = WavStreamEncoder::new(out, buf.sample_rate, buf.channels, wav_depth(bits))?;
    for samples in buf.samples.chunks(1_002) {
        encoder.encode_chunk(&buffer(samples.to_vec()))?;
    }
    encoder.finalize()
}

fn aiff_depth(bits: u32) -> AiffBitDepth {
    if bits == 16 {
        AiffBitDepth::I16
    } else {
        AiffBitDepth::I24
    }
}

fn aiff_stream(buf: &AudioBuffer<f32>, bits: u32, out: &mut Cursor<Vec<u8>>) -> Outcome {
    let mut encoder = AiffStreamEncoder::new(out, buf.sample_rate, buf.channels, aiff_depth(bits))?;
    for samples in buf.samples.chunks(1_002) {
        encoder.encode_chunk(&buffer(samples.to_vec()))?;
    }
    encoder.finalize()
}

fn aiff_tagged(buf: &AudioBuffer<f32>, bits: u32, out: &mut Cursor<Vec<u8>>) -> Outcome {
    let metadata = AudioMetadata {
        title: Some("Ramp".into()),
        ..Default::default()
    };
    encode_aiff_with_metadata(buf, out, aiff_depth(bits), &metadata)
}

fn writers() -> Vec<Writer> {
    let mut all = Vec::new();
    let mut add = |name, depths: &[u32], big_endian, reader, write| {
        for &bits in depths {
            all.push(Writer {
                name,
                bits,
                big_endian,
                reader,
                write,
            });
        }
    };
    add(
        "WavEncoder",
        &[8, 16, 24, 32],
        false,
        Reader::Symphonia,
        |b, n, out| {
            WavEncoder {
                bit_depth: wav_depth(n),
            }
            .encode(b, out)
        },
    );
    add(
        "WavStreamEncoder",
        &[8, 16, 24, 32],
        false,
        Reader::Symphonia,
        wav_stream,
    );
    add(
        "encode_wav_rf64",
        &[16, 24, 32],
        false,
        Reader::None,
        |b, n, out| encode_wav_rf64(b, out, wav_depth(n)),
    );
    add(
        "encode_wav_streaming",
        &[16],
        false,
        Reader::Symphonia,
        |b, _, out| encode_wav_streaming(b, out),
    );
    add(
        "encode_wav_with_cues",
        &[16],
        false,
        Reader::Symphonia,
        |b, _, out| encode_wav_with_cues(b, out, &[]),
    );
    add("write_aiff", &[16], true, Reader::Aiff, |b, _, out| {
        write_aiff(b, out)
    });
    add(
        "write_aiff_with_chunks",
        &[16],
        true,
        Reader::Aiff,
        |b, _, out| write_aiff_with_chunks(b, out, Some("Ramp"), None, None),
    );
    add(
        "AiffStreamEncoder",
        &[16, 24],
        true,
        Reader::Aiff,
        aiff_stream,
    );
    add(
        "encode_aiff_with_metadata",
        &[16, 24],
        true,
        Reader::Aiff,
        aiff_tagged,
    );
    add(
        "write_aiffc NONE",
        &[16],
        true,
        Reader::None,
        |b, _, out| write_aiffc(b, out, AiffcCodec::None),
    );
    add(
        "write_aiffc sowt",
        &[16],
        false,
        Reader::None,
        |b, _, out| write_aiffc(b, out, AiffcCodec::Sowt),
    );
    add("encode_au", &[16, 24], true, Reader::Au, |b, n, out| {
        encode_au(
            b,
            out,
            if n == 16 {
                AuEncoding::I16
            } else {
                AuEncoding::I24
            },
        )
    });
    all
}

fn written(writer: &Writer, samples: &[f32]) -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    (writer.write)(&buffer(samples.to_vec()), writer.bits, &mut out).expect(writer.name);
    out.into_inner()
}

fn read(reader: Reader, file: &[u8]) -> Vec<f32> {
    let mut input = Cursor::new(file.to_vec());
    match reader {
        Reader::Symphonia => SymphoniaDecoder.decode(input),
        Reader::Aiff => decode_aiff(&mut input),
        Reader::Au => decode_au(&mut input),
        Reader::None => panic!("no reader"),
    }
    .expect("read")
    .samples
}

/// The samples of `file`, which are its last bytes.
fn data(file: &[u8], count: usize, bits: u32) -> &[u8] {
    &file[file.len() - count * bits as usize / 8..]
}

fn encoded(writer: &Writer, pcm: &[i32]) -> Vec<u8> {
    match (writer.bits, writer.big_endian) {
        (8, _) => unsigned(pcm),
        (bits, true) => big(pcm, bits),
        (bits, false) => little(pcm, bits),
    }
}

#[track_caller]
fn same<T: PartialEq + std::fmt::Debug>(name: &str, got: &[T], want: &[T]) {
    assert_eq!(got.len(), want.len(), "{name}: number of samples");
    let wrong = got.iter().zip(want).filter(|(g, w)| g != w).count();
    let first = got.iter().zip(want).position(|(g, w)| g != w);
    assert!(
        wrong == 0,
        "{name}: {wrong} of {} differ, the first is {:?} instead of {:?}",
        want.len(),
        first.map(|i| &got[i]),
        first.map(|i| &want[i])
    );
}

/// Collect the failures of all formats instead of stopping at the first one.
fn all(checks: Vec<Check>) {
    let failed: Vec<String> = checks
        .into_iter()
        .filter_map(|(name, check)| std::panic::catch_unwind(check).err().map(|_| name))
        .collect();
    assert!(failed.is_empty(), "wrong: {failed:#?}");
}

#[test]
fn writers_store_the_integers() {
    all(writers()
        .into_iter()
        .map(|writer| {
            let name = format!("{} {}", writer.name, writer.bits);
            let check = move || {
                let pcm = integers(writer.bits);
                let file = written(&writer, &as_f32(&pcm, writer.bits));
                same(
                    &format!("{} {}", writer.name, writer.bits),
                    data(&file, pcm.len(), writer.bits),
                    &encoded(&writer, &pcm),
                );
            };
            (name, Box::new(check) as _)
        })
        .collect());
}

/// A file with exactly these integers, made by replacing the samples of a written file.
fn file_with(writer: &Writer, pcm: &[i32]) -> Vec<u8> {
    let mut file = written(writer, &vec![0.0; pcm.len()]);
    let start = file.len() - pcm.len() * writer.bits as usize / 8;
    file[start..].copy_from_slice(&encoded(writer, pcm));
    file
}

#[test]
fn readers_give_the_exact_fraction() {
    all(writers()
        .into_iter()
        .filter(|writer| writer.reader != Reader::None)
        .map(|writer| {
            let name = format!("{:?} {} ({})", writer.reader, writer.bits, writer.name);
            let check = move || {
                let pcm = integers(writer.bits);
                same(
                    writer.name,
                    &read(writer.reader, &file_with(&writer, &pcm)),
                    &as_f32(&pcm, writer.bits),
                );
            };
            (name, Box::new(check) as _)
        })
        .collect());
}

#[test]
fn every_format_converts_into_every_other() {
    let mut checks: Vec<Check> = Vec::new();
    for bits in [16, 24] {
        let same_depth = move || writers().into_iter().filter(move |w| w.bits == bits);
        for from in same_depth().filter(|w| w.reader != Reader::None) {
            let pcm = integers(bits);
            let samples = read(from.reader, &file_with(&from, &pcm));
            for to in same_depth() {
                let (pcm, samples) = (pcm.clone(), samples.clone());
                let name = format!("{} to {} {bits}", from.name, to.name);
                let check = move || {
                    let file = written(&to, &samples);
                    same(to.name, data(&file, pcm.len(), bits), &encoded(&to, &pcm));
                };
                checks.push((name, Box::new(check)));
            }
            let name = format!("{} to FLAC {bits}", from.name);
            let check = move || {
                let mut flac = Cursor::new(Vec::new());
                FlacEncoder::new(5)
                    .with_bits_per_sample(bits as u8)
                    .encode(&buffer(samples), &mut flac)
                    .expect("FLAC");
                let back = read(Reader::Symphonia, &flac.into_inner());
                same("FLAC", &back, &as_f32(&pcm, bits));
            };
            checks.push((name, Box::new(check)));
        }
    }
    all(checks);
}

fn raw(format: SampleFormat, little_endian: bool) -> RawPcmConfig {
    RawPcmConfig {
        sample_rate: 48_000,
        channels: 2,
        format,
        little_endian,
        skip_bytes: 0,
    }
}

#[test]
fn raw_samples_give_the_exact_fraction() {
    let check = |bytes: Vec<u8>, format, little_endian, bits: u32| {
        let read = decode_raw_pcm(&mut Cursor::new(bytes), &raw(format, little_endian));
        same(
            &format!("raw {format}"),
            &read.expect("raw").samples,
            &as_f32(&integers(bits), bits),
        );
    };
    check(unsigned(&integers(8)), SampleFormat::U8, true, 8);
    check(little(&integers(16), 16), SampleFormat::I16, true, 16);
    check(big(&integers(16), 16), SampleFormat::I16, false, 16);
    check(little(&integers(32), 32), SampleFormat::I32, true, 32);
    check(big(&integers(32), 32), SampleFormat::I32, false, 32);
}

/// AIFF stores 8 bits with a sign, unlike WAV.
#[test]
fn aiff_of_8_bits_is_signed() {
    let sixteen = writers()
        .into_iter()
        .find(|w| w.name == "write_aiff")
        .expect("write_aiff");
    let mut file = written(&sixteen, &[0.0; 128]);
    let comm = file.windows(4).position(|w| w == b"COMM").expect("COMM");
    file[comm + 10..comm + 14].copy_from_slice(&128_u32.to_be_bytes());
    file[comm + 14..comm + 16].copy_from_slice(&8_u16.to_be_bytes());
    let pcm = integers(8);
    let start = file.len() - 256;
    file[start..].copy_from_slice(&big(&pcm, 8));
    same("AIFF 8", &read(Reader::Aiff, &file), &as_f32(&pcm, 8));
}

#[test]
fn decoding_to_integers_returns_them() {
    let dir = std::env::temp_dir();
    let path = dir.join(format!("oxiaudio_pcm_exact_{}.wav", std::process::id()));
    for writer in writers().iter().filter(|w| w.name == "WavEncoder") {
        let pcm = integers(writer.bits);
        std::fs::write(&path, file_with(writer, &pcm)).expect("write");
        let wide: Vec<i32> = pcm.iter().map(|k| k << (32 - writer.bits)).collect();
        let to_i32 = decode_to_i32(&path).expect("decode_to_i32").samples;
        let to_i16 = decode_to_i16(&path).expect("decode_to_i16").samples;
        std::fs::remove_file(&path).expect("remove");
        same("decode_to_i32", &to_i32, &wide);
        if writer.bits <= 16 {
            let narrow: Vec<i16> = wide.iter().map(|k| (k >> 16) as i16).collect();
            same("decode_to_i16", &to_i16, &narrow);
        }
    }
}

#[test]
fn conversions_of_the_core_return() {
    let pcm = integers(16);
    let short: Vec<i16> = pcm.iter().map(|&k| k as i16).collect();
    let floats = as_f32(&pcm, 16);
    let of_i16 = AudioBuffer {
        samples: short.clone(),
        sample_rate: 48_000,
        channels: ChannelLayout::Stereo,
        format: SampleFormat::I16,
    };
    same(
        "i16 to f32",
        &AudioBuffer::<f32>::from(&of_i16).samples,
        &floats,
    );
    same(
        "f32 to i16",
        &AudioBuffer::<i16>::from(&buffer(floats.clone())).samples,
        &short,
    );
    let single: Vec<f32> = short.iter().map(|k| k.to_f32()).collect();
    same("i16::to_f32", &single, &floats);
    let single: Vec<i16> = floats.iter().map(|&s| i16::from_f32(s)).collect();
    same("i16::from_f32", &single, &short);

    let pcm = integers(24);
    let floats = as_f32(&pcm, 24);
    same(
        "to_i32_24bit",
        &buffer(floats.clone()).to_i32_24bit().samples,
        &pcm,
    );
    let single: Vec<f32> = pcm
        .iter()
        .map(|&k| SampleFormat::I24.normalize_i32_to_f32(k))
        .collect();
    same("normalize I24", &single, &floats);

    let pcm = integers(32);
    let floats = as_f32(&pcm, 32);
    let of_i32 = AudioBuffer {
        samples: pcm.clone(),
        sample_rate: 48_000,
        channels: ChannelLayout::Stereo,
        format: SampleFormat::I32,
    };
    same(
        "i32 to f32",
        &AudioBuffer::<f32>::from(&of_i32).samples,
        &floats,
    );
    same(
        "f32 to i32",
        &AudioBuffer::<i32>::from(&buffer(floats.clone())).samples,
        &pcm,
    );
    let single: Vec<i32> = floats.iter().map(|&s| i32::from_f32(s)).collect();
    same("i32::from_f32", &single, &pcm);

    let bytes: Vec<u8> = (0..=255).collect();
    let floats: Vec<f32> = bytes.iter().map(|b| b.to_f32()).collect();
    same("u8 to f32", &floats, &as_f32(&integers(8), 8));
    let single: Vec<u8> = floats.iter().map(|&s| u8::from_f32(s)).collect();
    same("u8::from_f32", &single, &bytes);
    same(
        "f32 to u8",
        &AudioBuffer::<u8>::from(&buffer(floats)).samples,
        &bytes,
    );
}

/// `+1.0` lies one step above the highest value; nothing wraps, and NaN is silence.
#[test]
fn values_beyond_the_range_are_limited() {
    let samples = [
        1.0,
        -1.0,
        7.5,
        -7.5,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::NAN,
        -0.0,
    ];
    for writer in writers() {
        let one = 1_i64 << (writer.bits - 1);
        let (low, high) = (-one as i32, (one - 1) as i32);
        let want = encoded(&writer, &[high, low, high, low, high, low, 0, 0]);
        let file = written(&writer, &samples);
        same(writer.name, data(&file, samples.len(), writer.bits), &want);
    }
}

/// Codes and values of ITU-T G.711, table 2 (µ-law, 14 bits, times 4) and table 1 (A-law, 13 bits, times 8).
#[test]
fn telephone_codes_follow_g711() {
    for (code, value) in [
        (0xFF, 0),
        (0x7F, 0),
        (0xFE, 8),
        (0xF0, 120),
        (0xEF, 132),
        (0x80, 32_124),
        (0x00, -32_124),
        (0x01, -31_100),
    ] {
        assert_eq!(ulaw_to_linear(code), value, "µ-law {code:#04x}");
    }
    for (code, value) in [
        (0xD5, 8),
        (0x55, -8),
        (0xC5, 264),
        (0xF5, 528),
        (0xAA, 32_256),
        (0x2A, -32_256),
        (0x00, -5_504),
    ] {
        assert_eq!(alaw_to_linear(code), value, "A-law {code:#04x}");
    }
    // The same codes from a WAV file, which Symphonia reads
    for (tag, law) in [
        (7_u16, ulaw_to_linear as fn(u8) -> i16),
        (6, alaw_to_linear),
    ] {
        let mut file = b"RIFF".to_vec();
        file.extend(294_u32.to_le_bytes());
        file.extend(b"WAVEfmt \x12\0\0\0");
        file.extend(tag.to_le_bytes());
        file.extend(b"\x01\0\x40\x1f\0\0\x40\x1f\0\0\x01\0\x08\0\0\0data\0\x01\0\0");
        file.extend(0..=255_u8);
        let want: Vec<f32> = (0..=255).map(|c| f32::from(law(c)) / 32_768.0).collect();
        same("codes in WAV", &read(Reader::Symphonia, &file), &want);
    }
    assert!(decode_aiffc_compressed(&mut Cursor::new(b"FORM".to_vec())).is_err());
}
