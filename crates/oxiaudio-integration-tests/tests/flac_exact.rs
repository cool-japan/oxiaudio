//! FLAC files hold the samples that they were given, on every path, and are never larger than plain samples.
//!
//! The files are read back with the workspace's own decoder (Symphonia), which leaves out damaged blocks without
//! an error: the number of samples is always compared as well. With `OXIAUDIO_KEEP_FLAC` set to a directory, every
//! file is kept there, next to its samples as 32-bit integers, for a check with other programs.

use std::io::Cursor;

use oxiaudio_core::{AudioBuffer, AudioDecoder, AudioEncoder, ChannelLayout, SampleFormat};
use oxiaudio_encode::{
    encode_flac, encode_flac_parallel, encode_flac_to_vec, encode_flac_with_album_art,
    encode_flac_with_config, encode_flac_with_level, encode_flac_with_md5,
    encode_flac_with_metadata, encode_flac_with_metadata_and_picture, encode_flac_with_picture,
    encode_flac_with_progress, encode_flac_with_seektable, inject_flac_md5, EncoderConfig,
    FlacBitDepth, FlacConfig, FlacEncoder, FlacMetaConfig, FlacPicture, FlacStreamEncoder,
    FlacStreamingEncoder,
};
use proptest::prelude::*;

const BLOCK_SIZES: [usize; 9] = [256, 512, 512, 1024, 2048, 4096, 4096, 8192, 8192];
const LAYOUTS: [ChannelLayout; 5] = [
    ChannelLayout::Mono,
    ChannelLayout::Stereo,
    ChannelLayout::Quad,
    ChannelLayout::Surround51,
    ChannelLayout::Surround71,
];

type Written = Result<Vec<u8>, oxiaudio_core::OxiAudioError>;

/// White noise between -1 and 1.
fn noise(mut x: u64) -> impl FnMut() -> f64 {
    move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x as f64 / u64::MAX as f64 * 2.0 - 1.0
    }
}

fn buffer(samples: Vec<f32>, channels: ChannelLayout) -> AudioBuffer<f32> {
    AudioBuffer {
        samples,
        sample_rate: 48_000,
        channels,
        format: SampleFormat::F32,
    }
}

/// Integers of `bits` bits as a reader of a file with that depth gives them.
fn read_as(pcm: &[i32], bits: u8, channels: ChannelLayout) -> AudioBuffer<f32> {
    let scale = (1_u32 << (bits - 1)) as f32;
    buffer(pcm.iter().map(|&s| s as f32 / scale).collect(), channels)
}

fn to_vec(
    write: impl FnOnce(&mut Cursor<Vec<u8>>) -> Result<(), oxiaudio_core::OxiAudioError>,
) -> Written {
    let mut out = Cursor::new(Vec::new());
    write(&mut out)?;
    Ok(out.into_inner())
}

fn one_shot(buf: &AudioBuffer<f32>, level: u8, bits: u8) -> Written {
    to_vec(|out| {
        FlacEncoder::new(level)
            .with_bits_per_sample(bits)
            .encode(buf, out)
    })
}

fn streaming(buf: &AudioBuffer<f32>, level: u8, bits: u8, chunk: usize) -> Written {
    to_vec(|out| {
        let mut encoder = FlacStreamingEncoder::with_bits_per_sample(
            out,
            buf.sample_rate,
            buf.channels,
            level,
            bits,
        )?;
        for samples in buf.samples.chunks(chunk.max(1)) {
            encoder.encode_chunk(&buffer(samples.to_vec(), buf.channels))?;
        }
        encoder.finalize()
    })
}

/// MD5 with the implementation of the crate, through a file of which only STREAMINFO is there.
fn md5_of(buf: &AudioBuffer<f32>, file: &[u8]) -> Vec<u8> {
    let mut head = file[..42].to_vec();
    head[26..42].fill(0);
    inject_flac_md5(&mut head, buf).expect("inject into STREAMINFO");
    head[26..42].to_vec()
}

/// Check everything about `file` that must hold for `pcm`; `extra` is the size of the metadata.
fn check(name: &str, file: &[u8], pcm: &[i32], bits: u8, channels: ChannelLayout, extra: usize) {
    let width = channels.channel_count();
    let frames = pcm.len() / width;
    if let Some(dir) = std::env::var_os("OXIAUDIO_KEEP_FLAC") {
        let hash = file
            .iter()
            .fold(0_u64, |h, b| h.wrapping_mul(31) + u64::from(*b));
        let path = std::path::Path::new(&dir).join(format!("{name}_{bits}_{width}_{hash:x}"));
        let plain: Vec<u8> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
        std::fs::write(path.with_extension("s32"), plain).expect("keep samples");
        std::fs::write(path.with_extension("flac"), file).expect("keep file");
    }
    assert_eq!(&file[..4], b"fLaC", "{name}");
    assert_eq!(
        file[4],
        if extra == 0 { 0x80 } else { 0 },
        "{name}: STREAMINFO is the last metadata"
    );
    let field = |from: usize, to: usize| {
        file[from..to]
            .iter()
            .fold(0_usize, |v, b| v << 8 | usize::from(*b))
    };
    let block_size = field(8, 10);
    assert_eq!(
        block_size,
        field(10, 12),
        "{name}: smallest and largest block"
    );
    let blocks = frames.div_ceil(block_size);

    // Per block at most 16 bytes of header, 2 of checksum, and 1 per channel
    let limit = 42 + extra + pcm.len() * usize::from(bits) / 8 + blocks * (19 + width);
    assert!(
        file.len() <= limit,
        "{name}: {} bytes, plain {limit}",
        file.len()
    );
    let largest = field(15, 18);
    assert!(
        field(12, 15) <= largest && largest < file.len(),
        "{name}: sizes of blocks"
    );
    assert_eq!(field(21, 26) & 0xF_FFFF_FFFF, frames, "{name}: length");

    let expected = read_as(pcm, bits, channels);
    assert_eq!(&file[26..42], md5_of(&expected, file), "{name}: MD5");
    if frames == 0 {
        return; // The decoder does not open files without samples
    }
    let found = oxiaudio_decode::SymphoniaDecoder
        .decode(Cursor::new(file.to_vec()))
        .unwrap_or_else(|e| panic!("{name}: {e}"));
    assert_eq!(found.samples.len(), pcm.len(), "{name}: number of samples");
    assert_eq!(found.channels, channels, "{name}");
    let other = found
        .samples
        .iter()
        .zip(&expected.samples)
        .position(|(a, b)| a != b);
    if let Some(at) = other {
        let scale = f64::from(1_u32 << (bits - 1));
        let found = f64::from(found.samples[at]) * scale;
        panic!(
            "{name}, {bits} bits: sample {at} was {} and is {found}",
            pcm[at]
        );
    }
}

/// Signals of `frames` frames that are hard for a FLAC encoder, or ordinary.
fn signals(frames: usize, width: usize, bits: u8) -> Vec<(String, Vec<i32>)> {
    let top = f64::from(1_u32 << (bits - 1));
    let mut all: Vec<(String, Vec<i32>)> = Vec::new();
    let mut add = |name: String, f: &mut dyn FnMut(usize, usize) -> f64| {
        let mut pcm = Vec::with_capacity(frames * width);
        for t in 0..frames {
            for channel in 0..width {
                pcm.push(((f(t, channel) * top).round() as i32).clamp(-top as i32, top as i32 - 1));
            }
        }
        all.push((name, pcm));
    };
    let mut random = noise(1);
    for db in [0, -6, -12, -20, -30, -40, -80] {
        let gain = 10_f64.powf(f64::from(db) / 20.0);
        add(format!("noise{db}"), &mut |_, _| random() * gain);
    }
    add(
        "one_channel_of_noise".into(),
        &mut |t, channel| match channel {
            0 => 0.5 * random(),
            _ => 0.3 * (t as f64 * 0.01).sin(),
        },
    );
    add("bursts".into(), &mut |t, _| match t % 3000 {
        0..1000 => random(),
        _ => 0.01 * (t as f64 * 0.05).sin(),
    });
    for period in [2, 3, 7, 200, 5000] {
        add(format!("square{period}"), &mut |t, _| {
            f64::from(t % period < period / 2) * 2.0 - 1.0
        });
    }
    for step in [0.0003, 0.003, 0.03] {
        add(format!("clicks{step}"), &mut |t, channel| match t % 1777 {
            0 => 1.0,
            1 => -1.0,
            _ => 0.9 * (t as f64 * step + channel as f64).sin(),
        });
    }
    add("opposite".into(), &mut |t, channel| {
        (1.0 - 2.0 * (channel % 2) as f64) * f64::from(t % 90 < 45).mul_add(2.0, -1.0)
    });
    add("tone".into(), &mut |t, _| 0.7 * (t as f64 * 0.06).sin());
    add("silence".into(), &mut |_, _| 0.0);
    add("lowest".into(), &mut |_, _| -1.0);
    all
}

/// Every function and encoder that writes FLAC, with the bit depths that it offers and the size of its metadata.
fn every_path(buf: &AudioBuffer<f32>) -> Vec<(&'static str, u8, usize, Written)> {
    let picture = FlacPicture::front_cover_png(vec![7; 100]);
    let mut all = vec![
        ("encode_flac", 24, 0, to_vec(|out| encode_flac(buf, out))),
        ("to_vec", 24, 0, encode_flac_to_vec(buf)),
        (
            "with_level",
            24,
            0,
            to_vec(|out| encode_flac_with_level(buf, out, 5)),
        ),
        (
            "with_progress",
            24,
            0,
            to_vec(|out| encode_flac_with_progress(buf, out, 5, &|_, _| {})),
        ),
        (
            "with_seektable",
            16,
            100,
            to_vec(|out| encode_flac_with_seektable(buf, out, 5)),
        ),
        ("with_md5", 16, 100, encode_flac_with_md5(buf)),
        (
            "with_picture",
            16,
            300,
            to_vec(|out| encode_flac_with_picture(buf, out, &picture)),
        ),
        (
            "with_album_art",
            16,
            300,
            to_vec(|out| encode_flac_with_album_art(buf, out, 5, 3, "image/png", &[7; 100])),
        ),
        (
            "config_builder",
            24,
            0,
            to_vec(|out| EncoderConfig::new(48_000, 1).encode_flac(buf, out)),
        ),
        (
            "stream_encoder",
            24,
            0,
            to_vec(|out| {
                let mut encoder = FlacStreamEncoder::new(out, buf.sample_rate, buf.channels, 5);
                for samples in buf.samples.chunks(1000 * buf.channels.channel_count()) {
                    encoder.encode_chunk(&buffer(samples.to_vec(), buf.channels))?;
                }
                encoder.finalize()
            }),
        ),
    ];
    for bits in [16, 24] {
        let bit_depth = if bits == 16 {
            FlacBitDepth::I16
        } else {
            FlacBitDepth::I24
        };
        let config = FlacConfig {
            compression: 5,
            bit_depth,
        };
        all.push((
            "with_config",
            bits,
            0,
            to_vec(|out| encode_flac_with_config(buf, out, &config)),
        ));
    }
    for bits in [16, 20, 24] {
        let meta = FlacMetaConfig {
            compression_level: 5,
            bits_per_sample: bits,
            comments: vec![("TITLE".into(), "x".into())],
        };
        all.push(("one_shot", bits, 0, one_shot(buf, 5, bits)));
        all.push((
            "parallel",
            bits,
            0,
            to_vec(|out| encode_flac_parallel(buf, out, 5, bits)),
        ));
        all.push(("streaming", bits, 0, streaming(buf, 5, bits, 777)));
        all.push((
            "with_metadata",
            bits,
            100,
            to_vec(|out| encode_flac_with_metadata(buf, out, &meta)),
        ));
        all.push((
            "metadata_and_picture",
            bits,
            400,
            to_vec(|out| encode_flac_with_metadata_and_picture(buf, out, &meta, &picture)),
        ));
    }
    all
}

/// Samples from a 16-bit file fit into every depth.
fn widen(pcm: &[i32], bits: u8) -> Vec<i32> {
    pcm.iter().map(|s| s << (bits - 16)).collect()
}

#[test]
fn all_16_bit_samples_return_on_every_path() {
    let pcm: Vec<i32> = (-32_768..32_768).collect();
    for (name, bits, extra, file) in every_path(&read_as(&pcm, 16, ChannelLayout::Mono)) {
        let file = file.unwrap_or_else(|e| panic!("{name}: {e}"));
        check(
            name,
            &file,
            &widen(&pcm, bits),
            bits,
            ChannelLayout::Mono,
            extra,
        );
    }
}

#[test]
fn loud_24_bit_noise_is_not_larger_than_plain_samples() {
    let mut random = noise(3);
    let pcm: Vec<i32> = (0..8192)
        .map(|_| (random() * 0.1 * 8_388_608.0) as i32)
        .collect();
    let file = one_shot(&read_as(&pcm, 24, ChannelLayout::Mono), 5, 24).expect("encode");
    assert!(
        file.len() <= 24_576 + 100,
        "{} bytes for 24576 bytes of samples",
        file.len()
    );
}

#[test]
fn a_file_with_md5_can_be_opened() {
    let pcm: Vec<i32> = (0..20_000).map(|i| i % 1000).collect();
    let file = encode_flac_with_md5(&read_as(&pcm, 16, ChannelLayout::Mono)).expect("encode");
    check("md5", &file, &pcm, 16, ChannelLayout::Mono, 100);
}

#[test]
fn streaming_takes_a_last_block_of_any_length() {
    for frames in [1, 2, 15, 16, 17, 31, 32, 33, 4097, 4096 + 31] {
        let pcm: Vec<i32> = (0..frames * 2).map(|i| i % 777 - 300).collect();
        let file = streaming(&read_as(&pcm, 16, ChannelLayout::Stereo), 5, 16, 500);
        let file = file.unwrap_or_else(|e| panic!("{frames} frames: {e}"));
        check("streaming_end", &file, &pcm, 16, ChannelLayout::Stereo, 0);
    }
}

#[test]
fn every_signal_returns_and_stays_small() {
    for bits in [16, 20, 24] {
        for channels in [ChannelLayout::Mono, ChannelLayout::Stereo] {
            for (name, pcm) in signals(8192 + 4097, channels.channel_count(), bits) {
                let buf = read_as(&pcm, bits, channels);
                for level in [2, 5, 8] {
                    let file = one_shot(&buf, level, bits).expect("encode");
                    check(&format!("{name}_{level}"), &file, &pcm, bits, channels, 0);
                }
            }
        }
    }
}

#[test]
fn short_files_and_all_layouts_and_levels() {
    for bits in [16, 20, 24] {
        let top = 1 << (bits - 1);
        for channels in LAYOUTS {
            for level in 0..=9 {
                let block = BLOCK_SIZES[usize::from(level.min(8))] as i32;
                let lengths = [
                    0,
                    1,
                    2,
                    15,
                    16,
                    17,
                    31,
                    32,
                    33,
                    63,
                    64,
                    65,
                    block - 1,
                    block,
                    block + 1,
                ];
                for frames in lengths {
                    let pcm: Vec<i32> = (0..frames * channels.channel_count() as i32)
                        .map(|i| [-top, top - 1, 0, i % 30_000][i as usize % 4])
                        .collect();
                    let buf = read_as(&pcm, bits, channels);
                    let file = one_shot(&buf, level, bits).expect("encode");
                    assert_eq!(
                        usize::from(file[8]) << 8 | usize::from(file[9]),
                        block as usize
                    );
                    check("short", &file, &pcm, bits, channels, 0);
                    let pieces = streaming(&buf, level, bits, 100).expect("streaming");
                    assert!(pieces == file, "streaming writes another file");
                }
            }
        }
    }
}

#[test]
fn full_scale_is_that_of_the_readers() {
    let samples = vec![
        -1.0,
        1.0,
        0.5,
        1e30,
        -3.0,
        -1e30,
        f32::MIN_POSITIVE,
        0.6 / 8_388_608.0,
    ];
    let buf = buffer(samples, ChannelLayout::Mono);
    let pcm = [
        -8_388_608, 8_388_607, 4_194_304, 8_388_607, -8_388_608, -8_388_608, 0, 1,
    ];
    check(
        "scale",
        &one_shot(&buf, 5, 24).expect("encode"),
        &pcm,
        24,
        ChannelLayout::Mono,
        0,
    );
    let pcm = [-32_768, 32_767, 16_384, 32_767, -32_768, -32_768, 0, 0];
    check(
        "scale",
        &one_shot(&buf, 5, 16).expect("encode"),
        &pcm,
        16,
        ChannelLayout::Mono,
        0,
    );
}

#[test]
fn nan_and_infinity_are_errors_and_nothing_is_written() {
    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let mut samples = vec![0.25; 10_000];
        samples[9_000] = bad;
        let buf = buffer(samples, ChannelLayout::Mono);
        for (name, _, _, file) in every_path(&buf) {
            let error = file.expect_err(name).to_string();
            assert!(error.contains("9000"), "{name}: {error}");
        }
        let mut out = Cursor::new(Vec::new());
        assert!(encode_flac(&buf, &mut out).is_err());
        assert!(out.into_inner().is_empty());
    }

    // A refused chunk leaves the streaming encoder as it was
    let file = to_vec(|out| {
        let mut encoder = FlacStreamingEncoder::new(out, 48_000, ChannelLayout::Mono, 5)?;
        encoder.encode_chunk(&buffer(vec![0.5; 5000], ChannelLayout::Mono))?;
        let refused = encoder.encode_chunk(&buffer(vec![0.5, f32::NAN], ChannelLayout::Mono));
        assert!(refused.expect_err("NaN").to_string().contains("5001"));
        encoder.finalize()
    });
    check(
        "refused",
        &file.expect("encode"),
        &[16_384; 5000],
        16,
        ChannelLayout::Mono,
        0,
    );
}

#[test]
fn half_a_frame_is_an_error() {
    let buf = buffer(vec![0.1; 4001], ChannelLayout::Stereo);
    assert!(one_shot(&buf, 5, 16).is_err());
    assert!(streaming(&buf, 5, 16, 100).is_err());
}

#[test]
fn metadata_that_does_not_fit_is_an_error() {
    let buf = buffer(vec![0.1; 100], ChannelLayout::Mono);
    // The payload has 41 bytes around the picture
    for (bytes, fits) in [((1 << 24) - 42, true), ((1 << 24) - 41, false)] {
        let picture = FlacPicture::front_cover_png(vec![0; bytes]);
        let file = to_vec(|out| encode_flac_with_picture(&buf, out, &picture));
        assert_eq!(file.is_ok(), fits, "{bytes} bytes");
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(if cfg!(debug_assertions) { 64 } else { 256 }))]

    /// A sum of tones, noise, clicks and steps of any loudness returns bit for bit.
    #[test]
    fn random_signals_return(
        seed in 1_u64..u64::MAX,
        bits in prop::sample::select(vec![16_u8, 20, 24]),
        layout in 0_usize..LAYOUTS.len(),
        level in 0_u8..=8,
        frames in 0_usize..10_000,
        loudness in prop::array::uniform4(-8.0_f64..1.0),
        step in 0.0001_f64..3.0,
        click in 1_usize..5000,
        chunk in 1_usize..20_000,
    ) {
        let channels = LAYOUTS[layout];
        let width = channels.channel_count();
        let [tone, hiss, clicks, square] = loudness.map(|power| 4_f64.powf(power));
        let top = f64::from(1_u32 << (bits - 1));
        let mut random = noise(seed);
        let pcm: Vec<i32> = (0..frames * width).map(|i| {
            let (t, channel) = (i / width, i % width);
            let mut s = tone * (t as f64 * step + channel as f64).sin() + hiss * random();
            if t % click == 0 { s += clicks * random().signum(); }
            s += square * (f64::from(t % (2 * click) < click) * 2.0 - 1.0);
            (s * top).round().clamp(-top, top - 1.0) as i32
        }).collect();
        let buf = read_as(&pcm, bits, channels);
        let file = one_shot(&buf, level, bits).expect("encode");
        check("random", &file, &pcm, bits, channels, 0);
        prop_assert!(streaming(&buf, level, bits, chunk).expect("streaming") == file);
        prop_assert!(to_vec(|out| encode_flac_parallel(&buf, out, level, bits)).expect("parallel") == file);
    }
}
