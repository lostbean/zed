use anyhow::{Context as _, Result, anyhow, bail};
use cpal::DeviceId;
use futures::channel::oneshot;
use rodio::{SampleRate, nz};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    thread::{self, JoinHandle},
};

use crate::{RodioExt as _, open_input_stream};

/// Speech models resample to 16 kHz, so a higher rate would only make uploads larger.
const RECORDING_SAMPLE_RATE: SampleRate = nz!(16000);
const SAMPLES_PER_LEVEL: usize = 800;

/// A microphone recording in progress. Dropping it stops and discards the recording.
pub struct Recording {
    stop: Arc<AtomicBool>,
    /// The bits of an `f32`.
    level: Arc<AtomicU32>,
    thread: Option<JoinHandle<Vec<i16>>>,
}

impl Recording {
    /// Resolves once the microphone is open.
    pub async fn start(device_id: Option<DeviceId>) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let level = Arc::new(AtomicU32::new(0));
        let (opened_tx, opened_rx) = oneshot::channel();
        // The input stream isn't `Send`, and reading from it blocks.
        let thread = thread::Builder::new()
            .name("AudioRecording".to_string())
            .spawn({
                let stop = stop.clone();
                let level = level.clone();
                move || {
                    let source = match open_input_stream(device_id) {
                        Ok(stream) => stream
                            .possibly_disconnected_channels_to_mono()
                            .constant_samplerate(RECORDING_SAMPLE_RATE),
                        Err(error) => {
                            if opened_tx.send(Err(error)).is_err() {
                                log::debug!("Recording was cancelled while opening the microphone");
                            }
                            return Vec::new();
                        }
                    };
                    if opened_tx.send(Ok(())).is_err() {
                        return Vec::new();
                    }
                    let mut meter = LevelMeter::default();
                    source
                        .take_while(|_| !stop.load(Ordering::Relaxed))
                        .inspect(|sample| {
                            if let Some(loudest) = meter.add(*sample) {
                                level.store(loudest.to_bits(), Ordering::Relaxed);
                            }
                        })
                        .map(|sample| (sample.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16)
                        .collect()
                }
            })?;
        let recording = Self {
            stop,
            level,
            thread: Some(thread),
        };
        opened_rx
            .await
            .context("The recording thread stopped unexpectedly")?
            .context("Could not open the microphone")?;
        Ok(recording)
    }

    /// How loud the microphone currently is, from 0 to 1.
    pub fn level(&self) -> f32 {
        f32::from_bits(self.level.load(Ordering::Relaxed))
    }

    /// Stops recording and returns the audio as a WAV file. Blocks until the microphone
    /// is closed, so call it on a background thread.
    pub fn finish(mut self) -> Result<Vec<u8>> {
        self.stop.store(true, Ordering::Relaxed);
        let samples = self
            .thread
            .take()
            .context("The recording already finished")?
            .join()
            .map_err(|_| anyhow!("The recording thread panicked"))?;
        // macOS delivers silence, rather than an error, when microphone access is denied.
        if samples.iter().all(|sample| *sample == 0) {
            bail!(
                "No sound was recorded. Check the input device, and that Zed is allowed to use \
                 the microphone."
            );
        }
        encode_wav(&samples, RECORDING_SAMPLE_RATE)
    }
}

/// Finds the loudest sample of every 50 ms.
#[derive(Default)]
struct LevelMeter {
    loudest: f32,
    samples: usize,
}

impl LevelMeter {
    fn add(&mut self, sample: f32) -> Option<f32> {
        self.loudest = self.loudest.max(sample.abs().min(1.0));
        self.samples += 1;
        (self.samples == SAMPLES_PER_LEVEL).then(|| std::mem::take(self).loudest)
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Encodes mono samples as a WAV file.
pub fn encode_wav(samples: &[i16], sample_rate: SampleRate) -> Result<Vec<u8>> {
    const HEADER_LENGTH: u32 = 44;
    const BYTES_PER_SAMPLE: u16 = 2;
    let sample_rate = sample_rate.get();
    let data_length = u32::try_from(samples.len() * usize::from(BYTES_PER_SAMPLE))
        .ok()
        .filter(|length| *length <= u32::MAX - HEADER_LENGTH)
        .context("The recording is too long")?;

    let mut wav = Vec::with_capacity((HEADER_LENGTH + data_length) as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(HEADER_LENGTH - 8 + data_length).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&1u16.to_le_bytes()); // mono
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&(sample_rate * u32::from(BYTES_PER_SAMPLE)).to_le_bytes());
    wav.extend_from_slice(&BYTES_PER_SAMPLE.to_le_bytes());
    wav.extend_from_slice(&(BYTES_PER_SAMPLE * 8).to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_length.to_le_bytes());
    for sample in samples {
        wav.extend_from_slice(&sample.to_le_bytes());
    }
    Ok(wav)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rodio::Source as _;
    use std::io::Cursor;

    #[test]
    fn level_follows_the_loudest_recent_sample() {
        let mut meter = LevelMeter::default();
        let mut levels = Vec::new();
        for loudness in [0.5, 0.0, 2.0] {
            levels.extend(
                (0..SAMPLES_PER_LEVEL)
                    .filter_map(|index| meter.add(if index == 1 { -loudness } else { 0.0 })),
            );
        }
        assert_eq!(levels, [0.5, 0.0, 1.0]);
    }

    #[test]
    fn encoded_recordings_decode_to_the_same_audio() -> Result<()> {
        let samples = [0, 1000, -1000, i16::MAX, i16::MIN];
        let decoder =
            rodio::Decoder::new(Cursor::new(encode_wav(&samples, RECORDING_SAMPLE_RATE)?))?;
        assert_eq!(decoder.channels().get(), 1);
        assert_eq!(decoder.sample_rate(), RECORDING_SAMPLE_RATE);
        let decoded = decoder.collect::<Vec<_>>();
        assert_eq!(decoded.len(), samples.len());
        for (decoded, sample) in decoded.into_iter().zip(samples) {
            assert!((decoded - f32::from(sample) / 32768.0).abs() < 0.001);
        }
        Ok(())
    }
}
