//! Turns recorded speech into text on this computer.

use std::ops::Range;
use std::path::Path;

use tokio_util::sync::CancellationToken;
use whisper_rs::{
    FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters, WhisperError,
};

use super::audio_capture::{SAMPLE_RATE, TRACKS};

#[derive(Debug, thiserror::Error)]
pub enum SttError {
    #[error("no speech was found in the recording")]
    NoSpeech,
    #[error("stopped")]
    Cancelled,
    #[error("could not read the recording: {0}")]
    Io(#[from] std::io::Error),
    #[error("could not turn the recording into text: {0}")]
    Whisper(#[from] WhisperError),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub at_seconds: usize,
    pub text: String,
}

/// 30 ms, long enough to measure loudness and short enough to find pauses.
const FRAME: usize = SAMPLE_RATE * 30 / 1000;
/// Whisper hears 30 seconds at a time, so longer pieces gain nothing.
const PIECE: usize = SAMPLE_RATE * 28;
const PADDING: usize = SAMPLE_RATE / 5;
/// Shorter sounds are clicks, not words.
const MIN_FRAMES: usize = 4;

/// Reads the recording in `dir`. Uses the processor or GPU heavily, so call it off the
/// async runtime. `progress` receives percentages.
pub fn transcribe(
    dir: &Path,
    model: &Path,
    cancel: &CancellationToken,
    progress: impl Fn(u8),
) -> Result<Vec<Line>, SttError> {
    let audio = mix(dir)?;
    let pieces = speech(&audio);
    if pieces.is_empty() {
        return Err(SttError::NoSpeech);
    }
    whisper_rs::install_logging_hooks();
    // Loaded each time. That takes about a second, and frees up to 1 GB in between.
    let context = WhisperContext::new_with_params(model, WhisperContextParameters::default())?;
    let mut state = context.create_state()?;
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get().min(8));

    let mut lines: Vec<Line> = Vec::new();
    let count = pieces.len();
    for (index, piece) in pieces.into_iter().enumerate() {
        if cancel.is_cancelled() {
            return Err(SttError::Cancelled);
        }
        progress((index * 100 / count) as u8);
        let mut samples: Vec<f32> = audio[piece.clone()]
            .iter()
            .map(|&sample| f32::from(sample) / f32::from(i16::MAX))
            .collect();
        samples.resize(samples.len().max(SAMPLE_RATE), 0.0);

        let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
        params.set_n_threads(threads as i32);
        // Detected for each piece, since people switch languages during a meeting.
        params.set_language(Some("auto"));
        params.set_no_context(true);
        params.set_suppress_nst(true);
        params.set_print_special(false);
        params.set_print_progress(false);
        params.set_print_realtime(false);
        params.set_print_timestamps(false);
        state.full(params, &samples)?;

        for segment in state.as_iter() {
            let text = segment.to_str_lossy()?.trim().to_owned();
            // On unclear sound, Whisper returns only dots, or one sentence again and again.
            let repeated = lines.last().is_some_and(|line| line.text == text);
            if repeated || !text.contains(char::is_alphanumeric) {
                continue;
            }
            let offset = segment.start_timestamp().max(0) as usize / 100;
            lines.push(Line {
                at_seconds: piece.start / SAMPLE_RATE + offset,
                text,
            });
        }
    }
    if lines.is_empty() {
        return Err(SttError::NoSpeech);
    }
    Ok(lines)
}

/// Adds the tracks together.
fn mix(dir: &Path) -> Result<Vec<i16>, std::io::Error> {
    let mut mixed: Vec<i16> = Vec::new();
    for track in TRACKS {
        let bytes = match std::fs::read(dir.join(track)) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            bytes => bytes?,
        };
        mixed.resize(mixed.len().max(bytes.len() / 2), 0);
        for (sum, bytes) in mixed.iter_mut().zip(bytes.as_chunks().0) {
            *sum = sum.saturating_add(i16::from_le_bytes(*bytes));
        }
    }
    Ok(mixed)
}

/// The parts with sound in them, joined into pieces of up to [`PIECE`] and cut at pauses.
///
/// Whisper invents sentences for silence, such as "Thank you", so it must not hear any.
fn speech(audio: &[i16]) -> Vec<Range<usize>> {
    let loudness: Vec<f64> = audio
        .chunks(FRAME)
        .map(|frame| {
            let sum: f64 = frame.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
            (sum / frame.len() as f64).sqrt()
        })
        .collect();
    // Exact zeros are gaps that were filled in, and say nothing about the room.
    let mut heard: Vec<f64> = loudness.iter().copied().filter(|&l| l > 0.0).collect();
    heard.sort_by(f64::total_cmp);
    let background = heard.get(heard.len() / 10).copied().unwrap_or_default();
    // The upper limit keeps quiet speech without pauses from being taken for background.
    let threshold = (background * 2.0).clamp(40.0, 300.0);

    let mut sounds: Vec<Range<usize>> = Vec::new();
    let mut frame = 0;
    while frame < loudness.len() {
        let start = frame;
        while frame < loudness.len() && loudness[frame] > threshold {
            frame += 1;
        }
        if frame - start >= MIN_FRAMES {
            sounds.push(start * FRAME..frame * FRAME);
        }
        frame += 1;
    }

    let mut pieces = Vec::new();
    let mut first = 0;
    while first < sounds.len() {
        let start = sounds[first].start;
        let mut next = first + 1;
        while next < sounds.len() && sounds[next].end - start <= PIECE {
            next += 1;
        }
        if next < sounds.len() {
            // The last pause that fits may be inside a word. The longest one is most
            // likely between sentences.
            next = (first + 1..=next)
                .filter(|&i| i == next || sounds[i - 1].end - start >= PIECE / 2)
                .max_by_key(|&i| sounds[i].start - sounds[i - 1].end)
                .unwrap_or(next);
        }
        let end = sounds[next - 1].end + PADDING;
        pieces.push(start.saturating_sub(PADDING)..end.min(audio.len()));
        first = next;
    }
    pieces
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `seconds` of a sound this loud. A changing sign makes it a sound, not an offset.
    fn sound(seconds: f64, loudness: i16) -> Vec<i16> {
        (0..(seconds * SAMPLE_RATE as f64) as usize)
            .map(|i| if i % 20 < 10 { loudness } else { -loudness })
            .collect()
    }

    fn seconds(audio: &[Vec<i16>]) -> Vec<(f64, f64)> {
        let round = |at: usize| (at as f64 / SAMPLE_RATE as f64 * 10.0).round() / 10.0;
        speech(&audio.concat())
            .into_iter()
            .map(|piece| (round(piece.start), round(piece.end)))
            .collect()
    }

    #[test]
    fn silence_and_steady_noise_are_not_speech() {
        assert!(speech(&[]).is_empty());
        assert!(seconds(&[sound(20.0, 0)]).is_empty());
        assert!(seconds(&[sound(20.0, 140)]).is_empty());
        // A click.
        assert!(seconds(&[sound(3.0, 10), sound(0.05, 9_000), sound(3.0, 10)]).is_empty());
    }

    #[test]
    fn speech_is_joined_across_pauses_and_split_into_pieces() {
        let quiet = |s| sound(s, 10);
        let talk = |s| sound(s, 2_000);
        assert_eq!(
            seconds(&[
                quiet(5.0),
                talk(4.0),
                quiet(2.0),
                talk(4.0),
                quiet(60.0),
                talk(3.0)
            ]),
            [(4.8, 15.2), (74.8, 78.0)]
        );
        // Cut between sentences, not at the short stop inside a word.
        assert_eq!(
            seconds(&[talk(15.0), quiet(1.0), talk(8.0), quiet(0.12), talk(8.0)]),
            [(0.0, 15.2), (15.8, 32.1)]
        );
        // Longer than one piece without a pause: kept whole.
        assert_eq!(
            seconds(&[quiet(5.0), talk(40.0), quiet(5.0)]),
            [(4.8, 45.2)]
        );
        // Someone far from the microphone, who does not pause.
        assert_eq!(seconds(&[talk(0.0), sound(20.0, 400)]), [(0.0, 20.0)]);
    }

    #[test]
    fn tracks_of_different_length_are_added_together() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name, samples: &[i16]| {
            let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
            std::fs::write(dir.path().join(name), bytes).unwrap();
        };
        write(TRACKS[0], &[1, 30_000]);
        assert_eq!(mix(dir.path()).unwrap(), [1, 30_000]);
        write(TRACKS[1], &[2, 30_000, -5]);
        assert_eq!(mix(dir.path()).unwrap(), [3, i16::MAX, -5]);
    }
}
