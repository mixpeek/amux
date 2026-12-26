//! Where a recording has sound in it, so words can be checked against it.
//!
//! Owner, 2026-12-25 (MSG-167297): "Recording tab is still not reliable". Every
//! recording was whole on disk; its words were not. A stretch counted as
//! transcribed once an engine had been given it, whatever came back: on one
//! 27-minute call the other side had no words after 3:21 and the rest was marked
//! covered, and a 10 s window a cloud engine answered with nothing was filed as
//! silence. Nothing compared the words with the sound. This does.
//!
//! [`measure`] decodes a file to 8 kHz mono and takes its level every 100 ms.
//! Sound is what stands 6 dB over the recording's own quiet, held between -50
//! and -42 dBFS, so a fan is not speech and a soft voice is. (10 dB and -35
//! counted 512 s of sound in a call with 1,485 s of words, 2026-12-26.) A file that cannot
//! be measured gives None, and nothing is skipped on the strength of a None.

use std::path::Path;
use std::time::Duration;

const FRAME_MS: i64 = 100;
const RATE: usize = 8_000;
const FRAME_BYTES: usize = RATE / 1000 * FRAME_MS as usize * 2;
/// -50 and -42 dBFS.
const LOWEST: f32 = 0.003_16;
const HIGHEST: f32 = 0.008;
/// Sound this close together is one stretch: a gap inside a sentence.
const JOIN_MS: i64 = 300;
/// Shorter than this is a click.
const BLIP_MS: i64 = 200;
/// A stretch with no words is worth asking about once it holds this much sound.
pub(crate) const OWED_MS: i64 = 2_000;
/// The longest clip sent to an engine that gives no times back: a line can be
/// no more precise than its clip.
pub(crate) const CLIP_MS: i64 = 30_000;
/// A silence this long starts a new clip.
const TURN_MS: i64 = 3_000;
/// Kept around a clip, so its first and last letters are in it.
const PAD_MS: i64 = 200;

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Sound {
    levels: Vec<f32>,
    loud: Vec<(i64, i64)>,
}

/// Measure `input`. None when ffmpeg cannot read it or it holds no samples.
pub(crate) fn measure(ffmpeg: &Path, input: &Path, work: &Path) -> Option<Sound> {
    let pcm = work.join("level.s16");
    let mut a: Vec<String> = ["-hide_banner", "-loglevel", "error", "-y", "-i"].iter().map(|s| s.to_string()).collect();
    a.push(input.display().to_string());
    a.extend(["-vn", "-ac", "1", "-ar", "8000", "-f", "s16le"].iter().map(|s| s.to_string()));
    a.push(pcm.display().to_string());
    let got = super::recordings::run_bounded(ffmpeg, &a, Duration::from_secs(300)).and_then(|()| read_levels(&pcm).map_err(|e| e.to_string()));
    if let Err(e) = std::fs::remove_file(&pcm) {
        tracing::trace!(error = %e, "recordings: no level file to remove");
    }
    match got {
        Ok(levels) if !levels.is_empty() => Some(Sound::of(levels)),
        Ok(_) => None,
        Err(e) => {
            tracing::warn!(error = %e, measured = false, n_considered = 0, verdict = "recording_sound_not_measured",
                "recordings: the sound could not be measured, so its words are not checked against it");
            None
        }
    }
}

fn read_levels(pcm: &Path) -> std::io::Result<Vec<f32>> {
    use std::io::Read;
    let mut f = std::io::BufReader::new(std::fs::File::open(pcm)?);
    let mut out = Vec::new();
    loop {
        let mut frame = Vec::with_capacity(FRAME_BYTES);
        f.by_ref().take(FRAME_BYTES as u64).read_to_end(&mut frame)?;
        if frame.len() < 2 {
            return Ok(out);
        }
        let n = frame.len() / 2;
        let sum: f64 = frame.chunks_exact(2).map(|b| (f64::from(i16::from_le_bytes([b[0], b[1]])) / 32_768.0).powi(2)).sum();
        out.push((sum / n as f64).sqrt() as f32);
    }
}

impl Sound {
    pub(crate) fn of(levels: Vec<f32>) -> Sound {
        // The recording's own quiet: the tenth percentile of what is not
        // digital silence (a gap filled in, a call with nobody speaking).
        let mut heard: Vec<f32> = levels.iter().copied().filter(|l| *l > 0.000_1).collect();
        heard.sort_by(f32::total_cmp);
        let floor = heard.get(heard.len() / 10).copied().unwrap_or(0.0);
        let over = (floor * 2.0).clamp(LOWEST, HIGHEST);
        let mut loud: Vec<(i64, i64)> = Vec::new();
        for (i, _) in levels.iter().enumerate().filter(|(_, l)| **l >= over) {
            let (a, b) = (i as i64 * FRAME_MS, (i as i64 + 1) * FRAME_MS);
            match loud.last_mut() {
                Some(l) if a - l.1 < JOIN_MS => l.1 = b,
                _ => loud.push((a, b)),
            }
        }
        loud.retain(|(a, b)| b - a >= BLIP_MS);
        Sound { levels, loud }
    }

    /// ms of sound in `from..to`.
    pub(crate) fn within(&self, from: i64, to: i64) -> i64 {
        self.loud.iter().map(|&(a, b)| (b.min(to) - a.max(from)).max(0)).sum()
    }

    /// When the sound ended: a chime long after it does not count. The Mac's side
    /// of a 27-minute call stopped near 3:20 and had one short noise at 18:10,
    /// and the page would have given 18:10 as the time it went silent.
    fn ended(&self) -> Option<i64> {
        let mut after = 0;
        for &(a, b) in self.loud.iter().rev() {
            after += b - a;
            if after >= OWED_MS {
                return Some(b);
            }
        }
        self.loud.last().map(|l| l.1)
    }

    /// What a track held, for `transcript.checked`: how much sound, when it
    /// ended ([`Self::ended`]), and the loudest level. `loudest` 0 is digital silence: nothing
    /// was playing, or nothing reached the recorder.
    pub(crate) fn summary(&self) -> serde_json::Value {
        let loudest = self.levels.iter().copied().fold(0.0, f32::max);
        serde_json::json!({"sound_ms": self.within(0, i64::MAX), "last_ms": self.ended(),
            "loudest": (f64::from(loudest) * 10_000.0).round() / 10_000.0})
    }

    /// The middle of the last pause in the second half of `from..to`: where a
    /// live window can end without cutting a word.
    pub(crate) fn pause_in(&self, from: i64, to: i64) -> Option<i64> {
        let half = from + (to - from) / 2;
        self.loud.windows(2).map(|w| (w[0].1 + w[1].0) / 2).rfind(|&m| m > half && m < to)
    }

    /// The sound in `from..to` as clips of at most [`CLIP_MS`], cut in pauses.
    pub(crate) fn clips(&self, from: i64, to: i64) -> Vec<(i64, i64)> {
        let mut out: Vec<(i64, i64)> = Vec::new();
        for &(a, b) in &self.loud {
            let (mut a, b) = (a.max(from), b.min(to));
            if b <= a {
                continue;
            }
            if let Some(l) = out.last_mut().filter(|l| a - l.1 < TURN_MS && b - l.0 <= CLIP_MS) {
                l.1 = b;
                continue;
            }
            // Somebody who never pauses is cut where they are quietest.
            while b - a > CLIP_MS {
                let cut = self.quietest(a + CLIP_MS * 2 / 3, a + CLIP_MS);
                out.push((a, cut));
                a = cut;
            }
            out.push((a, b));
        }
        // Padded, but never into the clip beside it.
        let bare = out.clone();
        for (i, c) in out.iter_mut().enumerate() {
            let before = if i > 0 { bare[i - 1].1 } else { from };
            let after = bare.get(i + 1).map_or(to, |n| n.0);
            c.0 = (c.0 - PAD_MS).max((before + c.0) / 2);
            c.1 = (c.1 + PAD_MS).min((after + c.1 + 1) / 2);
        }
        out
    }

    fn quietest(&self, from: i64, to: i64) -> i64 {
        let (i, j) = ((from / FRAME_MS) as usize, ((to / FRAME_MS) as usize).min(self.levels.len()));
        (i..j).min_by(|x, y| self.levels[*x].total_cmp(&self.levels[*y])).map_or(to, |k| k as i64 * FRAME_MS + FRAME_MS / 2)
    }

    /// The stretches of `0..len` outside `lines` that hold at least
    /// [`OWED_MS`] of sound: said, and in no line.
    pub(crate) fn unheard(&self, lines: &[(i64, i64)], len: i64) -> Vec<(i64, i64)> {
        let mut lines = lines.to_vec();
        lines.sort_unstable();
        let mut out = Vec::new();
        let mut at = 0;
        for (a, b) in lines.into_iter().chain([(len, len)]) {
            if a > at && self.within(at, a) >= OWED_MS {
                out.push((at, a));
            }
            at = at.max(b);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Levels from (seconds, level) runs.
    fn sound(runs: &[(f64, f32)]) -> Sound {
        Sound::of(runs.iter().flat_map(|&(s, l)| vec![l; (s * 10.0).round() as usize]).collect())
    }

    #[test]
    fn a_fan_is_not_sound_and_a_soft_voice_is() {
        let fan = sound(&[(20.0, 0.004), (5.0, 0.05), (20.0, 0.004)]);
        assert_eq!(fan.within(0, 45_000), 5_000, "only the voice over the fan");
        let soft = sound(&[(10.0, 0.0005), (4.0, 0.006), (10.0, 0.0005)]);
        assert_eq!(soft.within(0, 24_000), 4_000);
        assert_eq!(sound(&[(30.0, 0.0)]).within(0, 30_000), 0, "digital silence");
        assert_eq!(sound(&[(30.0, 0.05)]).within(0, 30_000), 30_000, "somebody who never pauses is all sound");
    }

    #[test]
    fn a_quiet_speaker_over_a_noisy_room_is_sound() {
        // The words of 2026-12-24's call sat between the old bar and this one.
        let s = sound(&[(3.0, 0.004), (20.0, 0.012), (3.0, 0.004)]);
        assert_eq!(s.within(0, 26_000), 20_000);
        assert_eq!(s.summary(), serde_json::json!({"sound_ms": 20_000, "last_ms": 23_000, "loudest": 0.012}));
        assert_eq!(sound(&[(5.0, 0.0)]).summary(), serde_json::json!({"sound_ms": 0, "last_ms": null, "loudest": 0.0}));
        let chime = sound(&[(20.0, 0.1), (900.0, 0.0), (0.5, 0.1), (30.0, 0.0)]);
        assert_eq!(chime.summary()["last_ms"], 20_000, "a short noise long after does not move the end");
        assert_eq!(sound(&[(5.0, 0.0), (0.5, 0.1)]).summary()["last_ms"], 5_500, "and is the end when it is all there is");
    }

    #[test]
    fn sound_in_no_line_is_owed_and_a_cough_or_a_silence_is_not() {
        let s = sound(&[(5.0, 0.05), (5.0, 0.0), (0.5, 0.05), (5.0, 0.0), (10.0, 0.05)]);
        assert_eq!(s.unheard(&[(0, 5_000)], 25_500), [(5_000, 25_500)]);
        assert!(s.unheard(&[(0, 5_000), (15_500, 25_500)], 25_500).is_empty(), "the cough between them");
        assert_eq!(s.unheard(&[], 25_500), [(0, 25_500)]);
    }

    #[test]
    fn clips_are_cut_in_pauses_and_are_never_too_long() {
        let s = sound(&[(12.0, 0.05), (1.0, 0.0), (12.0, 0.05), (1.0, 0.0), (12.0, 0.05), (10.0, 0.0), (4.0, 0.05)]);
        assert_eq!(s.clips(0, 52_000), [(0, 25_200), (25_800, 38_200), (47_800, 52_000)]);
        // 70 s with one dip at 25 s, and no pause.
        let long = sound(&[(25.0, 0.05), (0.1, 0.02), (44.9, 0.05)]);
        let c = long.clips(0, 70_000);
        assert_eq!(c[0], (0, 25_050), "cut at the dip");
        assert!(c.iter().all(|x| x.1 - x.0 <= CLIP_MS) && c.windows(2).all(|w| w[0].1 == w[1].0), "{c:?}");
        assert_eq!(c.last().unwrap().1, 70_000);
    }

    #[test]
    fn a_live_window_ends_in_its_last_pause() {
        let s = sound(&[(6.0, 0.05), (0.6, 0.0), (3.4, 0.05)]);
        assert_eq!(s.pause_in(0, 10_000), Some(6_300));
        assert_eq!(sound(&[(2.0, 0.05), (1.0, 0.0), (7.0, 0.05)]).pause_in(0, 10_000), None, "too early to be worth it");
    }
}
