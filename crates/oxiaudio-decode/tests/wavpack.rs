//! WavPack files that other programs wrote. `stereo32` and `lossy` were made with the reference library
//! (5.9.0), the others with ffmpeg, all from the samples of `pcm`.

use oxiaudio_core::{pcm_to_f32, OxiAudioError};
use oxiaudio_decode::decode_wavpack;

const STEREO16: &[u8] = include_bytes!("data/stereo16.wv");

/// Name, file, bits, channels, frames, sample rate if the file has one
type Case = (&'static str, &'static [u8], u32, usize, usize, Option<u32>);

/// A triangle with some noise, in integers of `bits` bits
fn pcm(bits: u32, channels: usize, frames: usize) -> Vec<i32> {
    let mut x = 1u64;
    (0..frames * channels)
        .map(|i| {
            x = (x * 1_103_515_245 + 12_345) % (1 << 31);
            let frame = (i / channels) as i64;
            let mut s = (frame * 37 % 256 - 128).abs() - 64 + (x >> 16) as i64 % 9;
            if bits > 8 {
                let low = (x >> 8) as i64 % (1 << (bits - 8));
                s = (s << (bits - 8)) + low / 16;
            }
            s.clamp(-1 << (bits - 1), (1 << (bits - 1)) - 1) as i32
        })
        .collect()
}

fn samples(bits: u32, channels: usize, frames: usize) -> Vec<f32> {
    pcm(bits, channels, frames)
        .iter()
        .map(|&s| pcm_to_f32(s, bits))
        .collect()
}

fn bits(samples: &[f32]) -> Vec<u32> {
    samples.iter().map(|s| s.to_bits()).collect()
}

#[test]
fn integers_return_bit_for_bit() {
    let files: [Case; 4] = [
        ("stereo16", STEREO16, 16, 2, 200, Some(44_100)),
        (
            "quad24",
            include_bytes!("data/quad24.wv"),
            24,
            4,
            150,
            Some(48_000),
        ),
        (
            "stereo32",
            include_bytes!("data/stereo32.wv"),
            32,
            2,
            400,
            None,
        ),
        (
            "mono8",
            include_bytes!("data/mono8.wv"),
            8,
            1,
            200,
            Some(8_000),
        ),
    ];
    for (name, file, depth, channels, frames, rate) in files {
        let buffer = decode_wavpack(file).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(buffer.channels.channel_count(), channels, "{name}");
        assert_eq!(buffer.samples, samples(depth, channels, frames), "{name}");
        if let Some(rate) = rate {
            assert_eq!(buffer.sample_rate, rate, "{name}");
        }
    }
}

#[test]
fn floats_return_bit_for_bit() {
    let mut want: Vec<f32> = pcm(16, 1, 200).iter().map(|&s| s as f32 / 3e4).collect();
    want[5] = -0.0;
    want[6] = f32::INFINITY;
    want[7] = 1e-40;
    let buffer = decode_wavpack(include_bytes!("data/mono_float.wv")).expect("a valid file");
    assert_eq!(buffer.sample_rate, 37_123);
    assert_eq!(bits(&buffer.samples), bits(&want));
}

#[test]
fn a_tag_behind_the_samples_is_skipped() {
    let mut file = STEREO16.to_vec();
    file.extend_from_slice(b"APETAGEX....about wvpk files....");
    let buffer = decode_wavpack(&file).expect("a valid file");
    assert_eq!(buffer.samples, samples(16, 2, 200));
}

/// Never other samples than those of the original: every damaged file is an error, or not damaged where it matters
#[test]
fn damage_is_noticed() {
    let want = bits(&samples(16, 2, 200));
    for at in 0..STEREO16.len() {
        assert!(decode_wavpack(&STEREO16[..at]).is_err(), "cut at {at}");
        // bytes 24 to 27 are flags, which files of ffmpeg do not protect
        if (24..28).contains(&at) {
            continue;
        }
        let mut file = STEREO16.to_vec();
        file[at] ^= 0x10;
        if let Ok(buffer) = decode_wavpack(&file) {
            assert_eq!(bits(&buffer.samples), want, "byte {at}");
        }
    }
    // files of the reference library have a checksum of the whole block
    let file: &[u8] = include_bytes!("data/stereo32.wv");
    for at in 24..28 {
        let mut file = file.to_vec();
        file[at] ^= 0x10;
        assert!(decode_wavpack(&file).is_err(), "flags, byte {at}");
    }
}

#[test]
fn a_lossy_file_is_refused() {
    let result = decode_wavpack(include_bytes!("data/lossy.wv"));
    assert!(matches!(result, Err(OxiAudioError::UnsupportedFormat(_))));
}
