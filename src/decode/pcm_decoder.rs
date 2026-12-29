use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use ffmpeg_next::format::{Sample, sample};
use ffmpeg_next::software::resampling;
use ffmpeg_next::util::error::EAGAIN;
use ffmpeg_next::{ChannelLayout, Packet, Rational, Rescale, codec, decoder, format, frame, media};

use super::probe::container_duration;
use crate::encode::SAMPLE_RATE;
use crate::util::ffmpeg::init_ffmpeg;
use crate::util::sample_time::duration_to_samples;

const PACKED_FLOAT: Sample = Sample::F32(sample::Type::Packed);
const RESAMPLED_CAPACITY: usize = 16_384;
const OUTPUT_TIME_BASE: Rational = Rational(1, SAMPLE_RATE as i32);

/// Opus needs 80 ms of earlier sound to converge after a seek (RFC 7845, section 4.6).
const SEEK_PREROLL: Duration = Duration::from_millis(80);
/// FFmpeg cannot start at the last Ogg page or near the last FLAC frame. An Ogg page holds
/// at most 255 packets, which is 5.1 s of 20 ms Opus frames.
const UNSEEKABLE_END: Duration = Duration::from_secs(6);

/// Decodes any audio file to mono 48 kHz `f32`, read like a stream.
pub struct PcmDecoder {
    input: format::context::Input,
    decoder: decoder::Audio,
    stream_index: usize,
    resampler: Option<resampling::Context>,
    packet: Packet,
    decoded: frame::Audio,
    resampled: frame::Audio,
    read_offset: usize,
    seek_target: Option<u64>,
    samples_to_skip: u64,
    end_of_input_sent: bool,
    duration: Duration,
}

impl PcmDecoder {
    pub fn open(path: &Path) -> Result<Self> {
        init_ffmpeg()?;
        let input = format::input(path).with_context(|| format!("opening {}", path.display()))?;
        let stream = input
            .streams()
            .best(media::Type::Audio)
            .with_context(|| format!("{} has no audio", path.display()))?;
        let stream_index = stream.index();
        let mut decoder = codec::Context::from_parameters(stream.parameters())?
            .decoder()
            .audio()?;
        decoder.set_packet_time_base(stream.time_base());
        let duration = container_duration(&input);
        let mut resampled =
            frame::Audio::new(PACKED_FLOAT, RESAMPLED_CAPACITY, ChannelLayout::MONO);
        resampled.set_samples(0);
        Ok(Self {
            input,
            decoder,
            stream_index,
            resampler: None,
            packet: Packet::empty(),
            decoded: frame::Audio::empty(),
            resampled,
            read_offset: 0,
            seek_target: None,
            samples_to_skip: 0,
            end_of_input_sent: false,
            duration,
        })
    }

    pub fn duration(&self) -> Duration {
        self.duration
    }

    /// Fills `samples` and returns how many were written; fewer than asked means the end.
    pub fn read(&mut self, samples: &mut [f32]) -> Result<usize> {
        let mut written = 0;
        while written < samples.len() {
            self.skip_buffered();
            let buffered = self.resampled.samples();
            if self.read_offset == buffered {
                if !self.refill()? {
                    break;
                }
                continue;
            }
            let available = &self.resampled.plane::<f32>(0)[self.read_offset..buffered];
            let count = available.len().min(samples.len() - written);
            samples[written..written + count].copy_from_slice(&available[..count]);
            written += count;
            self.read_offset += count;
        }
        Ok(written)
    }

    /// Makes the next read start at the sample that `position` falls on.
    pub fn seek(&mut self, position: Duration) -> Result<()> {
        let decode_start = position
            .saturating_sub(SEEK_PREROLL)
            .min(self.duration.saturating_sub(UNSEEKABLE_END));
        let timestamp = i64::try_from(decode_start.as_micros()).unwrap_or(i64::MAX);
        self.input.seek(timestamp, ..timestamp)?;
        self.decoder.flush();
        self.resampler = None;
        self.resampled.set_samples(0);
        self.read_offset = 0;
        self.end_of_input_sent = false;
        self.seek_target = Some(duration_to_samples(position));
        self.samples_to_skip = 0;
        Ok(())
    }

    fn skip_buffered(&mut self) {
        let unread = (self.resampled.samples() - self.read_offset) as u64;
        let skipped = self.samples_to_skip.min(unread);
        self.read_offset += skipped as usize;
        self.samples_to_skip -= skipped;
    }

    fn skip_to_seek_target(&mut self) {
        if let Some(target) = self.seek_target.take()
            && let Some(timestamp) = self.decoded.timestamp()
        {
            let first_sample = timestamp.rescale(self.decoder.packet_time_base(), OUTPUT_TIME_BASE);
            self.samples_to_skip = target.saturating_sub_signed(first_sample);
        }
    }

    fn refill(&mut self) -> Result<bool> {
        self.read_offset = 0;
        loop {
            match self.decoder.receive_frame(&mut self.decoded) {
                Ok(()) => {
                    self.skip_to_seek_target();
                    self.resample_decoded()?;
                    if self.resampled.samples() > 0 {
                        return Ok(true);
                    }
                }
                Err(ffmpeg_next::Error::Other { errno: EAGAIN }) => self.send_next_packet()?,
                Err(ffmpeg_next::Error::Eof) => return self.flush_resampler(),
                Err(error) => return Err(error.into()),
            }
        }
    }

    fn send_next_packet(&mut self) -> Result<()> {
        loop {
            match self.packet.read(&mut self.input) {
                Ok(()) if self.packet.stream() == self.stream_index => {
                    return Ok(self.decoder.send_packet(&self.packet)?);
                }
                Ok(()) => {}
                Err(ffmpeg_next::Error::Eof) if !self.end_of_input_sent => {
                    self.end_of_input_sent = true;
                    return Ok(self.decoder.send_eof()?);
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    fn resample_decoded(&mut self) -> Result<()> {
        let decoded = &self.decoded;
        let resampler = match &mut self.resampler {
            Some(resampler) => resampler,
            empty => empty.insert(resampling::Context::get(
                decoded.format(),
                source_layout(decoded),
                decoded.rate(),
                PACKED_FLOAT,
                ChannelLayout::MONO,
                SAMPLE_RATE,
            )?),
        };
        self.resampled.set_samples(0);
        resampler.run(decoded, &mut self.resampled)?;
        Ok(())
    }

    fn flush_resampler(&mut self) -> Result<bool> {
        let Some(resampler) = &mut self.resampler else {
            return Ok(false);
        };
        self.resampled.set_samples(0);
        resampler.flush(&mut self.resampled)?;
        Ok(self.resampled.samples() > 0)
    }
}

fn source_layout(decoded: &frame::Audio) -> ChannelLayout {
    let layout = decoded.channel_layout();
    if layout.is_empty() {
        ChannelLayout::default(i32::from(decoded.channels()))
    } else {
        layout
    }
}
