//! M6 tests: VBR presets, ABR mode, forced-mono, and the full 16-value
//! bitrate table for the LAME MP3 encoder.
#![cfg(feature = "mp3-encode-lame")]

use std::io::Cursor;

use oxiaudio_core::{AudioBuffer, AudioEncoder, ChannelLayout, SampleFormat};
use oxiaudio_encode_mp3_lame::lame::{LameMode, LameMp3Encoder, VbrPreset};

fn sine(channels: ChannelLayout, sample_rate: u32, secs: f32) -> AudioBuffer<f32> {
    let frames = (sample_rate as f32 * secs) as usize;
    let nc = channels.channel_count();
    let mut samples = Vec::with_capacity(frames * nc);
    for i in 0..frames {
        let s = (2.0 * std::f32::consts::PI * 440.0 * i as f32 / sample_rate as f32).sin() * 0.5;
        for _ in 0..nc {
            samples.push(s);
        }
    }
    AudioBuffer {
        samples,
        sample_rate,
        channels,
        format: SampleFormat::F32,
    }
}

fn encode(encoder: &mut LameMp3Encoder, buf: &AudioBuffer<f32>) -> Vec<u8> {
    let mut cursor = Cursor::new(Vec::new());
    encoder.encode(buf, &mut cursor).expect("encode failed");
    cursor.into_inner()
}

#[test]
fn vbr_presets_map_to_expected_quality() {
    assert_eq!(VbrPreset::Voice.quality(), 6);
    assert_eq!(VbrPreset::Podcast.quality(), 5);
    assert_eq!(VbrPreset::Music.quality(), 2);
    assert_eq!(VbrPreset::HiFidelity.quality(), 1);
    assert_eq!(VbrPreset::HighFidelity.quality(), 0);
    assert_eq!(VbrPreset::Archival.quality(), 0);
    assert_eq!(VbrPreset::Music.to_mode(), LameMode::Vbr { quality: 2 });
}

#[test]
fn vbr_preset_encodes_valid_mp3() {
    let buf = sine(ChannelLayout::Stereo, 44_100, 0.5);
    for preset in [
        VbrPreset::Voice,
        VbrPreset::Podcast,
        VbrPreset::Music,
        VbrPreset::HighFidelity,
    ] {
        let mut enc = LameMp3Encoder {
            bitrate: 128,
            mode: preset.to_mode(),
            id3_tags: None,
        };
        let data = encode(&mut enc, &buf);
        assert!(
            data.len() > 100,
            "preset {preset:?} produced too little data"
        );
    }
}

#[test]
fn abr_mode_keeps_near_its_target() {
    // Two seconds of a tone with noise: a pure tone needs fewer bits than any target
    let mut state = 1_u32;
    let samples = (0..2 * 2 * 44_100)
        .map(|i| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            let noise = state as f32 / u32::MAX as f32 - 0.5;
            noise * 0.2 + (i as f32 * 0.02).sin() * 0.3
        })
        .collect();
    let buf = AudioBuffer {
        samples,
        sample_rate: 44_100,
        channels: ChannelLayout::Stereo,
        format: SampleFormat::F32,
    };
    let kbps_of = |target_kbps| {
        let mut enc = LameMp3Encoder {
            // Not used in this mode
            bitrate: 128,
            mode: LameMode::Abr { target_kbps },
            id3_tags: None,
        };
        encode(&mut enc, &buf).len() as f64 * 8.0 / 2.0 / 1000.0
    };
    let measured = [64, 96, 128, 192, 256, 320].map(|t| (t, kbps_of(t)));
    for (target, kbps) in measured {
        assert!(
            (kbps / f64::from(target) - 1.0).abs() < 0.2,
            "target and result in kbps: {measured:.0?}"
        );
    }
}

#[test]
fn abr_rejects_invalid_target() {
    let buf = sine(ChannelLayout::Mono, 44_100, 0.1);
    let mut enc = LameMp3Encoder {
        bitrate: 128,
        mode: LameMode::Abr { target_kbps: 999 },
        id3_tags: None,
    };
    let mut cursor = Cursor::new(Vec::new());
    assert!(enc.encode(&buf, &mut cursor).is_err());
}

#[test]
fn forced_mono_from_stereo_input() {
    // Stereo input + ForcedMono must encode and decode as a single channel.
    let buf = sine(ChannelLayout::Stereo, 44_100, 0.3);
    let mut enc = LameMp3Encoder {
        bitrate: 128,
        mode: LameMode::ForcedMono,
        id3_tags: None,
    };
    let data = encode(&mut enc, &buf);
    assert!(data.len() > 100);

    // Decode with symphonia and verify it reports a single channel.
    use oxiaudio_core::AudioDecoder;
    let decoded = oxiaudio_decode::SymphoniaDecoder
        .decode(Cursor::new(data))
        .expect("decode forced-mono mp3");
    assert_eq!(
        decoded.channels,
        ChannelLayout::Mono,
        "ForcedMono should yield mono output"
    );
}

#[test]
fn all_cbr_bitrates_encode() {
    let buf = sine(ChannelLayout::Stereo, 44_100, 0.2);
    // The full bitrate table exposed by mp3lame-encoder.
    for kbps in [32u32, 40, 48, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320] {
        let mut enc = LameMp3Encoder {
            bitrate: kbps,
            mode: LameMode::JointStereo,
            id3_tags: None,
        };
        let mut cursor = Cursor::new(Vec::new());
        enc.encode(&buf, &mut cursor)
            .unwrap_or_else(|e| panic!("CBR {kbps}k failed: {e}"));
        assert!(
            cursor.into_inner().len() > 100,
            "CBR {kbps}k produced too little"
        );
    }
}

#[test]
fn unsupported_bitrate_errors() {
    let buf = sine(ChannelLayout::Mono, 44_100, 0.1);
    let mut enc = LameMp3Encoder {
        bitrate: 200, // not a valid MP3 bitrate
        mode: LameMode::Mono,
        id3_tags: None,
    };
    let mut cursor = Cursor::new(Vec::new());
    assert!(enc.encode(&buf, &mut cursor).is_err());
}

/// A tone in the last 40 ms only: it must still be there after decoding, and the file must hold
/// every sample.
#[test]
fn the_end_of_the_audio_is_kept() {
    use oxiaudio_core::AudioDecoder;
    use oxiaudio_encode_mp3_lame::lame::LameMp3StreamEncoder;

    let abr = LameMode::Abr { target_kbps: 128 };
    let vbr = LameMode::Vbr { quality: 2 };
    for (sample_rate, frames) in [(16_000, 16_000), (44_100, 44_100), (44_100, 1152 * 20)] {
        for mode in [LameMode::Mono, abr, vbr] {
            let tone_from = frames - sample_rate as usize / 25;
            let samples: Vec<f32> = (0..frames)
                .map(|i| {
                    let t = i as f32 / sample_rate as f32;
                    let on = if i < tone_from { 0.0 } else { 0.5 };
                    on * (std::f32::consts::TAU * 1000.0 * t).sin()
                })
                .collect();
            let buf = AudioBuffer {
                samples,
                sample_rate,
                channels: ChannelLayout::Mono,
                format: SampleFormat::F32,
            };
            let config = || LameMp3Encoder {
                bitrate: 64,
                mode,
                id3_tags: None,
            };
            let at_once = encode(&mut config(), &buf);
            let mut streamed = Vec::new();
            let mut enc =
                LameMp3StreamEncoder::new(&mut streamed, &config(), sample_rate, buf.channels)
                    .expect("new");
            enc.encode_chunk(&buf).expect("chunk");
            enc.finalize().expect("finalize");

            for (name, data) in [("at once", at_once), ("streamed", streamed)] {
                let decoded = oxiaudio_decode::SymphoniaDecoder
                    .decode(Cursor::new(data))
                    .expect("decode");
                let energy = |s: &[f32]| s.iter().map(|x| f64::from(x * x)).sum::<f64>();
                let kept = energy(&decoded.samples) / energy(&buf.samples);
                assert!(
                    decoded.samples.len() >= frames && (0.8..1.2).contains(&kept),
                    "{name}, {mode:?}, {sample_rate} Hz: {} of {frames} samples, {kept:.2} of the energy",
                    decoded.samples.len()
                );
            }
        }
    }
}
