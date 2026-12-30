//! Resampling must neither move the sound in time nor cut its end.

use oxiaudio_core::{AudioBuffer, ChannelLayout, SampleFormat};
use oxiaudio_dsp::resample;

/// A smooth pulse, some 60 frames wide, around the frame `at`.
fn pulse(rate: u32, channels: ChannelLayout, frames: usize, at: usize) -> AudioBuffer<f32> {
    let samples = (0..frames)
        .flat_map(|i| {
            let distance = (i as f64 - at as f64) / 20.0;
            let value = (-distance * distance).exp() as f32;
            std::iter::repeat_n(value, channels.channel_count())
        })
        .collect();
    AudioBuffer {
        samples,
        sample_rate: rate,
        channels,
        format: SampleFormat::F32,
    }
}

#[test]
fn a_pulse_stays_where_it_was() {
    for (from, to, frames, at) in [
        (44_100, 48_000, 10_000, 5_000),
        (48_000, 44_100, 9_000, 100),
        (48_000, 16_000, 9_000, 8_900),
        (16_000, 48_000, 300, 150),
        (44_100, 48_000, 20_000, 19_900),
    ] {
        for channels in [ChannelLayout::Mono, ChannelLayout::Stereo] {
            let input = pulse(from, channels, frames, at);
            let output = resample(&input, to).expect("resample");
            let ratio = f64::from(to) / f64::from(from);
            let count = channels.channel_count();
            let got_frames = (output.samples.len() / count) as f64;
            assert!((got_frames - frames as f64 * ratio).abs() <= 1.0);
            for channel in 0..count {
                let of_channel = || output.samples.iter().skip(channel).step_by(count);
                let sum: f64 = of_channel().map(|&s| f64::from(s)).sum();
                let moment: f64 = of_channel()
                    .enumerate()
                    .map(|(i, &s)| i as f64 * f64::from(s))
                    .sum();
                let shift = moment / sum - at as f64 * ratio;
                assert!(
                    shift.abs() < 1.5,
                    "{from} to {to} Hz, {frames} frames, channel {channel}: moved by {shift:.2} frames"
                );
            }
        }
    }
}
