//! Chunks of an AIFF file begin at even positions: sample data of an odd length is followed by a padding byte.

use std::io::Cursor;

use oxiaudio_core::{AudioBuffer, AudioMetadata, ChannelLayout, SampleFormat};
use oxiaudio_decode::{decode_aiff, decode_aiff_reader_with_metadata};
use oxiaudio_encode::{encode_aiff_with_metadata, AiffBitDepth, AiffStreamEncoder};

fn mono(frames: usize) -> AudioBuffer<f32> {
    AudioBuffer {
        samples: (1..=frames).map(|i| i as f32 / 16.0).collect(),
        sample_rate: 48_000,
        channels: ChannelLayout::Mono,
        format: SampleFormat::F32,
    }
}

/// The same audio from both writers of 24 bits
fn files(buffer: &AudioBuffer<f32>) -> [Vec<u8>; 2] {
    let mut whole = Cursor::new(Vec::new());
    let metadata = AudioMetadata::default();
    encode_aiff_with_metadata(buffer, &mut whole, AiffBitDepth::I24, &metadata).expect("encode");
    let mut stream = Cursor::new(Vec::new());
    let mut encoder =
        AiffStreamEncoder::new(&mut stream, 48_000, ChannelLayout::Mono, AiffBitDepth::I24)
            .expect("encoder");
    encoder.encode_chunk(buffer).expect("chunk");
    encoder.finalize().expect("finalize");
    [whole.into_inner(), stream.into_inner()]
}

#[test]
fn writers_pad_sample_data() {
    for frames in [0, 1, 2, 3, 8] {
        let buffer = mono(frames);
        for file in files(&buffer) {
            assert_eq!(file.len(), 54 + 3 * frames + frames % 2, "{frames} frames");
            let form = u32::from_be_bytes([file[4], file[5], file[6], file[7]]);
            assert_eq!(form as usize, file.len() - 8, "{frames} frames");
            let data = u32::from_be_bytes([file[42], file[43], file[44], file[45]]);
            assert_eq!(data as usize, 8 + 3 * frames, "{frames} frames");
            let read = decode_aiff(&mut Cursor::new(file)).expect("decode");
            assert_eq!(read.samples, buffer.samples, "{frames} frames");
        }
    }
}

#[test]
fn the_reader_finds_a_chunk_behind_padded_data() {
    for frames in [1, 2, 3] {
        for mut file in files(&mono(frames)) {
            file.extend_from_slice(b"NAME\0\0\0\x05Title\0");
            let (read, metadata) =
                decode_aiff_reader_with_metadata(&mut Cursor::new(file)).expect("decode");
            assert_eq!(read.samples, mono(frames).samples);
            assert_eq!(metadata.title.as_deref(), Some("Title"), "{frames} frames");
        }
    }
}

/// OxiAudio up to 0.2.2 did not write the byte
#[test]
fn the_reader_accepts_a_file_that_ends_without_padding() {
    for mut file in files(&mono(3)) {
        file.pop();
        let read = decode_aiff(&mut Cursor::new(file)).expect("decode");
        assert_eq!(read.samples, mono(3).samples);
    }
}
