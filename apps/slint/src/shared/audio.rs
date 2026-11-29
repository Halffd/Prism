//! Microphone capture for the composer.
//!
//! The composer has always been text-only; this adds the input a local
//! Whisper install can consume: press the mic button, speak, press it
//! again, and the transcript lands in the composer as text the user can
//! edit before sending.
//!
//! Three things live here, and they are deliberately separate:
//!
//! - the capture itself, behind a platform gate. The desktop host owns
//!   an audio device; a phone build of this same UI answers "not
//!   available" rather than pretending, so one code path serves both.
//! - the WAV encoding, which is pure and tested. Whisper wants 16 kHz
//!   mono PCM, so a device's native rate is resampled before encoding.
//! - the transcription, which delegates to the core's Whisper module —
//!   the same argv and the same report parser the agent's
//!   `transcribe_audio_file` tool uses, so a recording and a file the
//!   agent names are transcribed identically.
//!
//! This is microphone capture — a user pressing a button, an input
//! device, audio never leaving the machine unless the user sends it.
//! It has nothing to do with the file-transcription tool, which reads a
//! file the caller already has and needs no audio device at all.

use std::sync::{Arc, Mutex};

/// The rate Whisper's CLI expects: 16 kHz mono.
pub const TARGET_HZ: u32 = 16_000;

/// Where the composer's mic button is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicState {
    /// Nothing is open; the button offers to start.
    Idle,
    /// Capture is open; the button offers to stop and transcribe.
    Recording,
    /// The recording is being transcribed; the button is inert.
    Transcribing,
}

impl MicState {
    /// The button's label for this state.
    pub fn label(&self) -> &'static str {
        match self {
            MicState::Idle => "Mic",
            MicState::Recording => "Stop",
            MicState::Transcribing => "Transcribing…",
        }
    }

    /// Whether the button does anything in this state.
    pub fn interactive(&self) -> bool {
        !matches!(self, MicState::Transcribing)
    }

    /// The state a button press leads to.
    pub fn pressed(&self) -> MicState {
        match self {
            MicState::Idle => MicState::Recording,
            MicState::Recording => MicState::Transcribing,
            MicState::Transcribing => MicState::Transcribing,
        }
    }
}

/// Resample mono f32 samples from `from_hz` to `to_hz` linearly.
///
/// Linear interpolation is the right trade here: the input is speech
/// headed for a speech model, the resample ratio is a fixed 3:1 in the
/// common case, and a windowed-sinc resampler would cost more code than
/// the quality it buys for a transcript. An equal rate returns the
/// input untouched, and an empty input stays empty.
pub fn resample_linear(input: &[f32], from_hz: u32, to_hz: u32) -> Vec<f32> {
    if input.is_empty() {
        return Vec::new();
    }
    if from_hz == 0 || to_hz == 0 || from_hz == to_hz {
        return input.to_vec();
    }
    let ratio = from_hz as f64 / to_hz as f64;
    let out_len = ((input.len() as f64) / ratio).round() as usize;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let pos = i as f64 * ratio;
        let idx = pos.floor() as usize;
        let frac = (pos - idx as f64) as f32;
        let a = input[idx.min(input.len() - 1)];
        let b = input[(idx + 1).min(input.len() - 1)];
        out.push(a + (b - a) * frac);
    }
    out
}

/// f32 samples in [-1, 1] to 16-bit PCM, clamped.
pub fn pcm16(samples: &[f32]) -> Vec<i16> {
    samples
        .iter()
        .map(|s| {
            let clamped = if s.is_finite() {
                s.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            (clamped * i16::MAX as f32) as i16
        })
        .collect()
}

/// Encode mono f32 samples as a 16-bit PCM WAV file.
///
/// The header is written here rather than through a crate because it is
/// 44 bytes and a test can read them back: the rate, channel count, bit
/// depth and both chunk sizes are exactly what a WAV reader checks.
pub fn wav_bytes(samples: &[f32], sample_rate: u32) -> Vec<u8> {
    let pcm = pcm16(samples);
    let data_len = pcm.len() * 2;
    let mut bytes = Vec::with_capacity(44 + data_len);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&((36 + data_len) as u32).to_le_bytes());
    bytes.extend_from_slice(b"WAVE");
    bytes.extend_from_slice(b"fmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes()); // PCM
    bytes.extend_from_slice(&1u16.to_le_bytes()); // mono
    bytes.extend_from_slice(&sample_rate.to_le_bytes());
    bytes.extend_from_slice(&((sample_rate * 2) as u32).to_le_bytes()); // byte rate
    bytes.extend_from_slice(&2u16.to_le_bytes()); // block align
    bytes.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&(data_len as u32).to_le_bytes());
    for sample in pcm {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    bytes
}

/// Whether this build can open an audio device at all.
pub fn capture_supported() -> bool {
    !cfg!(target_os = "android")
}

/// The platform handle an open capture holds.
///
/// Desktop: cpal's stream, which must stay alive for the callback to
/// keep writing samples. Android: nothing — that build never opens a
/// device (see [`start_recording`]), and this alias keeps one struct
/// shape across hosts instead of two.
#[cfg(not(target_os = "android"))]
type CaptureStream = cpal::Stream;
#[cfg(target_os = "android")]
type CaptureStream = ();

/// An open capture: the device stream plus the samples it writes.
///
/// Held by the UI state while recording; `stop` closes the stream and
/// returns the encoded WAV.
pub struct MicRecording {
    stream: CaptureStream,
    buffer: Arc<Mutex<Vec<f32>>>,
    from_hz: u32,
}

impl MicRecording {
    /// Close the stream and return the recording as a 16 kHz WAV.
    pub fn stop(self) -> Result<Vec<u8>, String> {
        // Dropping the stream stops the callback.
        drop(self.stream);
        let samples = std::mem::take(&mut *self.buffer.lock().unwrap_or_else(|e| e.into_inner()));
        if samples.is_empty() {
            return Err("the recording is empty — the input device produced no samples".into());
        }
        let resampled = resample_linear(&samples, self.from_hz, TARGET_HZ);
        Ok(wav_bytes(&resampled, TARGET_HZ))
    }
}

/// Open the default input device and start capturing.
#[cfg(not(target_os = "android"))]
pub fn start_recording() -> Result<MicRecording, String> {
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

    let host = cpal::default_host();
    let device = host
        .default_input_device()
        .ok_or("no input device is available")?;
    let supported = device
        .default_input_config()
        .map_err(|e| format!("the input device offers no usable format: {e}"))?;
    let from_hz = supported.sample_rate().0;
    let channels = supported.channels() as usize;
    let buffer: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::new()));
    let writer = buffer.clone();

    // Mono mix-down: a multi-channel device is averaged, which is what a
    // speech model wants and keeps the WAV header a single channel. The
    // callback owns the only other handle to the buffer.
    let push_mono = move |data: &[f32], _: &cpal::InputCallbackInfo| {
        let sum: f32 = data.iter().sum();
        let value = if channels > 0 { sum / channels as f32 } else { 0.0 };
        writer.lock().unwrap_or_else(|e| e.into_inner()).push(value);
    };
    let config: cpal::StreamConfig = supported.clone().into();
    let stream = match supported.sample_format() {
        cpal::SampleFormat::F32 => device
            .build_input_stream(&config, push_mono, |_| {}, None)
            .map_err(|e| format!("cannot open the input stream: {e}"))?,
        cpal::SampleFormat::I16 => device
            .build_input_stream(
                &config,
                move |data: &[i16], _info: &cpal::InputCallbackInfo| {
                    let floats: Vec<f32> =
                        data.iter().map(|s| *s as f32 / i16::MAX as f32).collect();
                    push_mono(&floats, _info);
                },
                |_| {},
                None,
            )
            .map_err(|e| format!("cannot open the input stream: {e}"))?,
        cpal::SampleFormat::U16 => device
            .build_input_stream(
                &config,
                move |data: &[u16], _info: &cpal::InputCallbackInfo| {
                    let floats: Vec<f32> = data
                        .iter()
                        .map(|s| (*s as f32 - 32768.0) / 32768.0)
                        .collect();
                    push_mono(&floats, _info);
                },
                |_| {},
                None,
            )
            .map_err(|e| format!("cannot open the input stream: {e}"))?,
        other => return Err(format!("unsupported input sample format: {other:?}")),
    };
    stream
        .play()
        .map_err(|e| format!("cannot start the input stream: {e}"))?;
    Ok(MicRecording {
        stream,
        buffer,
        from_hz,
    })
}

/// A phone build cannot open a host audio device through this path.
#[cfg(target_os = "android")]
pub fn start_recording() -> Result<MicRecording, String> {
    Err("microphone capture is not available on this build".into())
}

/// Write the WAV to a temp file and transcribe it with the local CLI.
pub fn transcribe_wav(wav: &[u8], language: Option<&str>) -> Result<String, String> {
    let path = std::env::temp_dir().join(format!(
        "prism-mic-{}-{}.wav",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    ));
    std::fs::write(&path, wav).map_err(|e| format!("cannot stage the recording: {e}"))?;
    prism_core::whisper::transcribe_file(&path, language)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_button_cycles_idle_recording_transcribing() {
        assert_eq!(MicState::Idle.pressed(), MicState::Recording);
        assert_eq!(MicState::Recording.pressed(), MicState::Transcribing);
        // A second press while transcribing changes nothing.
        assert_eq!(MicState::Transcribing.pressed(), MicState::Transcribing);
        assert_eq!(MicState::Idle.label(), "Mic");
        assert_eq!(MicState::Recording.label(), "Stop");
        assert!(!MicState::Transcribing.interactive());
    }

    #[test]
    fn downsampling_three_to_one_lands_on_the_target_length() {
        let input: Vec<f32> = (0..4800).map(|i| (i as f32) / 4800.0).collect();
        let out = resample_linear(&input, 48000, TARGET_HZ);
        assert_eq!(out.len(), 1600);
        // A ramp stays a ramp: the first and last samples are preserved.
        assert!((out[0] - input[0]).abs() < 1e-6);
        assert!((out[out.len() - 1] - input[4799]).abs() < 0.01);
    }

    #[test]
    fn an_equal_rate_is_a_copy_and_an_empty_input_stays_empty() {
        let input = vec![0.1f32, -0.2, 0.3];
        assert_eq!(resample_linear(&input, TARGET_HZ, TARGET_HZ), input);
        assert!(resample_linear(&[], 48000, TARGET_HZ).is_empty());
    }

    #[test]
    fn pcm16_scales_and_clamps() {
        let pcm = pcm16(&[0.0, 0.5, -0.5, 2.0, f32::NAN]);
        assert_eq!(pcm[0], 0);
        assert_eq!(pcm[1], 16383);
        assert_eq!(pcm[2], -16383);
        assert_eq!(pcm[3], i16::MAX);
        assert_eq!(pcm[4], 0);
    }

    #[test]
    fn the_wav_header_is_what_a_reader_checks() {
        let bytes = wav_bytes(&[0.0f32, 1.0, -1.0], TARGET_HZ);
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WAVE");
        assert_eq!(&bytes[12..16], b"fmt ");
        assert_eq!(u32::from_le_bytes(bytes[16..20].try_into().unwrap()), 16);
        // PCM, mono.
        assert_eq!(u16::from_le_bytes(bytes[20..22].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(bytes[22..24].try_into().unwrap()), 1);
        assert_eq!(
            u32::from_le_bytes(bytes[24..28].try_into().unwrap()),
            TARGET_HZ
        );
        assert_eq!(
            u32::from_le_bytes(bytes[28..32].try_into().unwrap()),
            TARGET_HZ * 2
        );
        assert_eq!(u16::from_le_bytes(bytes[32..34].try_into().unwrap()), 2);
        assert_eq!(u16::from_le_bytes(bytes[34..36].try_into().unwrap()), 16);
        assert_eq!(&bytes[36..40], b"data");
        let data_len = u32::from_le_bytes(bytes[40..44].try_into().unwrap());
        assert_eq!(data_len as usize, 6);
        assert_eq!(bytes.len(), 44 + 6);
        // RIFF size covers everything after the first eight bytes.
        assert_eq!(
            u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize,
            bytes.len() - 8
        );
        // The samples survive the round trip.
        assert_eq!(i16::from_le_bytes(bytes[44..46].try_into().unwrap()), 0);
        assert_eq!(
            i16::from_le_bytes(bytes[46..48].try_into().unwrap()),
            i16::MAX
        );
    }

    #[test]
    fn a_phone_build_says_so_rather_than_failing_strangely() {
        if capture_supported() {
            // Desktop: nothing to assert without a device; the message
            // path is the Android build's, covered by cfg above.
            return;
        }
        let err = match start_recording() {
            Err(e) => e,
            Ok(_) => panic!("this build should refuse to open a device"),
        };
        assert!(err.contains("not available"), "{err}");
    }
}
