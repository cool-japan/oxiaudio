//! Streaming FLAC encoder that encodes every block as soon as it is full.
//!
//! Unlike the buffering [`crate::FlacStreamEncoder`], which keeps all samples and encodes them at the end,
//! this encoder keeps only the finished blocks and the samples of the block that is not full yet. The file is
//! written by `finalize`, when its length and its MD5 are known.
use std::io::{Seek, Write};

use oxiaudio_core::{AudioBuffer, ChannelLayout, OxiAudioError};

use crate::flac_core::{block_size_for_level, clamp_flac_bits};
use crate::flac_writer::FlacWriter;

// ─── FlacStreamingEncoder ─────────────────────────────────────────────────────

/// A FLAC encoder that encodes frames immediately as they arrive, without
/// buffering all audio in memory.
///
/// Partial blocks are held in a small buffer until the next [`Self::encode_chunk`]
/// call fills them, or until [`Self::finalize`] flushes them. Chunks may have any
/// length: the file is the same as that of [`crate::FlacEncoder`] for all of the
/// samples at once.
///
/// How samples are converted, and which are refused, is described at
/// [`crate::FlacEncoder`].
///
/// # Block size
///
/// The block size follows from the compression level and is set once at construction.
///
/// # Examples
///
/// ```
/// use std::io::Cursor;
/// use oxiaudio_encode::FlacStreamingEncoder;
/// use oxiaudio_core::{AudioBuffer, ChannelLayout, SampleFormat};
///
/// let mut enc = FlacStreamingEncoder::new(
///     Cursor::new(Vec::new()),
///     44_100,
///     ChannelLayout::Stereo,
///     5,
/// ).unwrap();
///
/// let buf = AudioBuffer {
///     samples: vec![0.0f32; 2048],
///     sample_rate: 44_100,
///     channels: ChannelLayout::Stereo,
///     format: SampleFormat::F32,
/// };
/// enc.encode_chunk(&buf).unwrap();
/// enc.finalize().unwrap();
/// ```
pub struct FlacStreamingEncoder<W: Write + Seek> {
    dst: W,
    writer: FlacWriter,
}

impl<W: Write + Seek> FlacStreamingEncoder<W> {
    /// Create a new `FlacStreamingEncoder`.
    ///
    /// Writes no bytes at construction; all output is deferred until
    /// [`Self::finalize`].
    ///
    /// # Errors
    ///
    /// Returns [`OxiAudioError::Encode`] if FLAC does not have the configuration
    /// (e.g. unsupported sample rate / channel count).
    pub fn new(
        writer: W,
        sample_rate: u32,
        channels: ChannelLayout,
        compression_level: u8,
    ) -> Result<Self, OxiAudioError> {
        Self::with_bits_per_sample(writer, sample_rate, channels, compression_level, 16)
    }

    /// Create with a custom bit depth (16, 20, or 24).
    ///
    /// # Errors
    ///
    /// Returns [`OxiAudioError::Encode`] if FLAC does not have the configuration.
    pub fn with_bits_per_sample(
        writer: W,
        sample_rate: u32,
        channels: ChannelLayout,
        compression_level: u8,
        bits_per_sample: u8,
    ) -> Result<Self, OxiAudioError> {
        Ok(Self {
            dst: writer,
            writer: FlacWriter::new(
                sample_rate,
                channels.channel_count(),
                clamp_flac_bits(bits_per_sample),
                block_size_for_level(compression_level),
            )?,
        })
    }

    /// Append audio samples to the encoder.
    ///
    /// Each complete block is encoded immediately; the rest waits for more samples.
    ///
    /// # Errors
    ///
    /// Returns [`OxiAudioError::Encode`] if a sample is NaN or infinite; then nothing of
    /// this chunk is taken, and the encoder can go on with another one.
    pub fn encode_chunk(&mut self, buf: &AudioBuffer<f32>) -> Result<(), OxiAudioError> {
        self.writer.push(&buf.samples)
    }

    /// Returns the total number of PCM *frames* (not samples) encoded so far, without those
    /// that wait for their block to be full.
    pub fn frames_encoded(&self) -> usize {
        self.writer.frames_encoded()
    }

    /// Flush any pending samples, finalize the FLAC stream, and write to the writer.
    ///
    /// Consumes the encoder.
    ///
    /// # Errors
    ///
    /// Returns [`OxiAudioError`] on encoding or I/O failure, or if the samples do not
    /// make whole frames of all channels.
    pub fn finalize(mut self) -> Result<(), OxiAudioError> {
        self.writer.finish(&[], &mut self.dst)
    }
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use oxiaudio_core::{AudioBuffer, ChannelLayout, SampleFormat};

    use super::FlacStreamingEncoder;

    fn sine_buf_stereo(sample_rate: u32, duration_secs: f32) -> AudioBuffer<f32> {
        let n_frames = (sample_rate as f32 * duration_secs) as usize;
        let samples: Vec<f32> = (0..n_frames)
            .flat_map(|i| {
                let s = (2.0 * std::f32::consts::PI * 440.0 * i as f32 / sample_rate as f32).sin()
                    * 0.4;
                [s, -s]
            })
            .collect();
        AudioBuffer {
            samples,
            sample_rate,
            channels: ChannelLayout::Stereo,
            format: SampleFormat::F32,
        }
    }

    #[test]
    fn test_flac_streaming_encoder_produces_valid_flac() {
        let buf = sine_buf_stereo(44_100, 2.0);
        let mut out = Cursor::new(Vec::new());
        let mut enc = FlacStreamingEncoder::new(&mut out, 44_100, ChannelLayout::Stereo, 5)
            .expect("FlacStreamingEncoder::new");

        // Feed in three chunks.
        let n_ch = 2usize;
        let chunk_frames = 8192usize;
        for chunk in buf.samples.chunks(chunk_frames * n_ch) {
            let chunk_buf = AudioBuffer {
                samples: chunk.to_vec(),
                sample_rate: buf.sample_rate,
                channels: buf.channels,
                format: buf.format,
            };
            enc.encode_chunk(&chunk_buf).expect("encode_chunk");
        }
        enc.finalize().expect("finalize");

        let bytes = out.into_inner();
        assert!(!bytes.is_empty(), "output must not be empty");
        assert_eq!(&bytes[..4], b"fLaC", "output must start with fLaC magic");
        assert!(
            bytes.len() > 100,
            "output must contain more than the header"
        );
    }

    #[test]
    fn test_flac_streaming_encoder_mono() {
        let n_frames = 44_100usize;
        let samples: Vec<f32> = (0..n_frames)
            .map(|i| (2.0 * std::f32::consts::PI * 220.0 * i as f32 / 44_100.0).sin() * 0.3)
            .collect();
        let buf = AudioBuffer {
            samples,
            sample_rate: 44_100,
            channels: ChannelLayout::Mono,
            format: SampleFormat::F32,
        };

        let mut out = Cursor::new(Vec::new());
        let mut enc = FlacStreamingEncoder::new(&mut out, 44_100, ChannelLayout::Mono, 3)
            .expect("FlacStreamingEncoder::new mono");
        enc.encode_chunk(&buf).expect("encode_chunk mono");
        enc.finalize().expect("finalize mono");

        let bytes = out.into_inner();
        assert_eq!(&bytes[..4], b"fLaC", "mono output must start with fLaC");
    }
}
