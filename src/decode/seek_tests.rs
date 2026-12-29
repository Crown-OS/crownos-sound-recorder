use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use ffmpeg_next::format::{Sample, sample};
use ffmpeg_next::{ChannelLayout, Packet, Rational, codec, encoder, format, frame};

use super::PcmDecoder;
use crate::encode::{AudioFileWriter, RecordingFormat, SAMPLE_RATE};
use crate::util::sample_time::{duration_to_samples, samples_to_duration};

const CD_RATE: u32 = 44_100;
const COMPARED_SAMPLES: usize = 4_800;
const LOSSLESS: Tolerance = Tolerance {
    samples: 0,
    error: 0.0,
};
const LOSSY: Tolerance = Tolerance {
    samples: 0,
    error: 0.01,
};
/// The first output sample can fall between two samples of the reference.
const RESAMPLED: Tolerance = Tolerance {
    samples: 1,
    error: 0.01,
};
const LONG_TARGETS_MS: [u64; 10] = [0, 7, 79, 500, 5_300, 9_970, 13_001, 19_500, 19_930, 19_999];

#[derive(Clone, Copy)]
struct Tolerance {
    samples: usize,
    error: f32,
}

const fn tolerance(format: RecordingFormat) -> Tolerance {
    match format {
        RecordingFormat::Opus => LOSSY,
        RecordingFormat::Flac => LOSSLESS,
    }
}

/// Repeatable smoothed noise: it matches itself at no other offset.
fn smoothed_noise(samples: usize) -> Vec<f32> {
    let mut state = 0x9e37_79b9_u32;
    let (mut first, mut second) = (0.0_f32, 0.0_f32);
    std::iter::repeat_with(|| {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        let white = state as f32 / u32::MAX as f32 - 0.5;
        first += 0.2 * (white - first);
        second += 0.2 * (first - second);
        second
    })
    .take(samples)
    .collect()
}

fn write_recording(path: &Path, format: RecordingFormat, samples: usize) -> Result<()> {
    let mut writer = AudioFileWriter::create(path, format)?;
    writer.write(&smoothed_noise(samples))?;
    writer.finish()?;
    Ok(())
}

fn write_cd_rate_flac(path: &Path, samples: usize) -> Result<()> {
    const FORMAT: Sample = Sample::I16(sample::Type::Packed);
    let time_base = Rational(1, CD_RATE as i32);
    let codec = encoder::find_by_name("flac").context("ffmpeg has no flac encoder")?;
    let mut audio = codec::Context::new_with_codec(codec).encoder().audio()?;
    audio.set_rate(CD_RATE as i32);
    audio.set_format(FORMAT);
    audio.set_channel_layout(ChannelLayout::MONO);
    audio.set_time_base(time_base);
    audio.set_flags(codec::Flags::GLOBAL_HEADER);
    let mut encoder = audio.open()?;
    let mut output = format::output_as(path, "flac")?;
    output.add_stream_with(&encoder)?.set_time_base(time_base);
    output.write_header()?;

    let mut packet = Packet::empty();
    let mut write_ready_packets = |encoder: &mut encoder::Audio| -> Result<()> {
        while encoder.receive_packet(&mut packet).is_ok() {
            packet.set_stream(0);
            packet.write_interleaved(&mut output)?;
        }
        Ok(())
    };
    let frame_samples = encoder.frame_size() as usize;
    for (index, block) in smoothed_noise(samples).chunks(frame_samples).enumerate() {
        let mut frame = frame::Audio::new(FORMAT, block.len(), ChannelLayout::MONO);
        frame.set_rate(CD_RATE);
        frame.set_pts(Some((index * frame_samples) as i64));
        for (slot, sample) in frame.plane_mut::<i16>(0).iter_mut().zip(block) {
            *slot = (sample * f32::from(i16::MAX)) as i16;
        }
        encoder.send_frame(&frame)?;
        write_ready_packets(&mut encoder)?;
    }
    encoder.send_eof()?;
    write_ready_packets(&mut encoder)?;
    output.write_trailer()?;
    Ok(())
}

fn read_to_end(decoder: &mut PcmDecoder) -> Result<Vec<f32>> {
    let mut samples = Vec::new();
    let mut block = [0.0; 480];
    loop {
        let count = decoder.read(&mut block)?;
        samples.extend_from_slice(&block[..count]);
        if count < block.len() {
            return Ok(samples);
        }
    }
}

/// Energy of the difference relative to the energy of `expected`.
fn relative_error(actual: &[f32], expected: &[f32]) -> f32 {
    let difference: f32 = actual
        .iter()
        .zip(expected)
        .map(|(actual, expected)| (actual - expected).powi(2))
        .sum();
    let energy: f32 = expected.iter().map(|sample| sample * sample).sum();
    difference / energy.max(f32::MIN_POSITIVE)
}

fn check_seek(
    decoder: &mut PcmDecoder,
    reference: &[f32],
    target: Duration,
    tolerance: Tolerance,
) -> Result<()> {
    decoder.seek(target)?;
    let heard = read_to_end(decoder)?;
    let first = usize::try_from(duration_to_samples(target))?.min(reference.len());
    let expected = &reference[first..];
    assert!(
        heard.len().abs_diff(expected.len()) <= tolerance.samples,
        "{} samples instead of {} after {target:?}",
        heard.len(),
        expected.len()
    );
    let compared = expected.len().min(heard.len()).min(COMPARED_SAMPLES);
    let error = relative_error(&heard[..compared], &expected[..compared]);
    assert!(error <= tolerance.error, "error {error} after {target:?}");
    Ok(())
}

fn check_seeks(path: &Path, targets_ms: &[u64], tolerance: Tolerance) -> Result<()> {
    let reference = read_to_end(&mut PcmDecoder::open(path)?)?;
    let mut decoder = PcmDecoder::open(path)?;
    for &target in targets_ms.iter().chain(targets_ms.iter().rev()) {
        check_seek(
            &mut decoder,
            &reference,
            Duration::from_millis(target),
            tolerance,
        )?;
    }
    Ok(())
}

fn check_long_recording(format: RecordingFormat) -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join(format.extension());
    write_recording(&path, format, 20 * SAMPLE_RATE as usize)?;
    check_seeks(&path, &LONG_TARGETS_MS, tolerance(format))
}

/// Seeks through a recording that ends with a long Ogg page or a short FLAC frame.
fn check_seeks_near_the_end(format: RecordingFormat, samples: usize) -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join(format.extension());
    write_recording(&path, format, samples)?;
    let end_ms = u64::try_from(samples_to_duration(samples as u64).as_millis())?;
    let targets_ms: Vec<u64> = (end_ms.saturating_sub(1_100)..=end_ms)
        .step_by(20)
        .collect();
    check_seeks(&path, &targets_ms, tolerance(format))
}

#[test]
fn opus_seeks_start_at_the_requested_sample() -> Result<()> {
    check_long_recording(RecordingFormat::Opus)
}

#[test]
fn flac_seeks_start_at_the_requested_sample() -> Result<()> {
    check_long_recording(RecordingFormat::Flac)
}

#[test]
fn resampled_seeks_start_at_the_requested_sample() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("noise.flac");
    write_cd_rate_flac(&path, 20 * CD_RATE as usize)?;
    check_seeks(&path, &LONG_TARGETS_MS, RESAMPLED)
}

#[test]
fn opus_seeks_near_the_end_are_exact() -> Result<()> {
    check_seeks_near_the_end(RecordingFormat::Opus, 30_001)?;
    check_seeks_near_the_end(RecordingFormat::Opus, 10 * SAMPLE_RATE as usize + 40_001)
}

#[test]
fn flac_seeks_near_the_end_are_exact() -> Result<()> {
    check_seeks_near_the_end(RecordingFormat::Flac, 30_001)?;
    check_seeks_near_the_end(RecordingFormat::Flac, 10 * SAMPLE_RATE as usize + 77)
}

#[test]
fn a_seek_drops_what_was_buffered_before_it() -> Result<()> {
    let directory = tempfile::tempdir()?;
    for format in RecordingFormat::ALL {
        let path = directory.path().join(format.extension());
        write_recording(&path, format, 10 * SAMPLE_RATE as usize)?;
        let reference = read_to_end(&mut PcmDecoder::open(&path)?)?;
        let mut decoder = PcmDecoder::open(&path)?;
        decoder.seek(Duration::from_millis(9_900))?;
        decoder.seek(Duration::from_millis(1_234))?;
        decoder.read(&mut [0.0; 480])?;
        let target = samples_to_duration(100_001);
        check_seek(&mut decoder, &reference, target, tolerance(format))?;
    }
    Ok(())
}

#[test]
fn a_seek_past_the_end_reads_nothing_and_can_be_undone() -> Result<()> {
    let directory = tempfile::tempdir()?;
    for format in RecordingFormat::ALL {
        let path = directory.path().join(format.extension());
        write_recording(&path, format, 3 * SAMPLE_RATE as usize)?;
        let reference = read_to_end(&mut PcmDecoder::open(&path)?)?;
        let mut decoder = PcmDecoder::open(&path)?;
        for target in [3_000, 3_500, 1_000, 60_000, 0] {
            let target = Duration::from_millis(target);
            check_seek(&mut decoder, &reference, target, tolerance(format))?;
        }
    }
    Ok(())
}
