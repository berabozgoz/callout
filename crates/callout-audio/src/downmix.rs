//! Multi-channel microphone → mono, leaving out channels that carry (almost) nothing.
//!
//! Many devices report a "stereo" microphone. Usually both channels carry the same signal and
//! averaging them is fine, but some headsets and audio interfaces put the mic on one channel
//! only and leave the other silent (or with a little noise). Averaging then halves the level
//! (−6 dB): a quiet mic gets quieter (1 Dec field log: a stereo mic where the AGC sat at its
//! ceiling all evening). Here the per-channel energy is measured over a window, and only the
//! channels within `KEEP_WITHIN_DB` of the loudest are averaged.
//!
//! Runs on the audio thread (not in the cpal callback); no allocation after `new`.

/// Channels this much (dB) quieter than the loudest one are left out of the mix. A real stereo
/// or array mic differs by a few dB between channels; an unused input is far below.
const KEEP_WITHIN_DB: f64 = 20.0;
/// A window whose loudest channel is below this (dBFS, mean square) is too quiet to decide on;
/// the previous choice stays.
const DECIDE_ABOVE_DB: f64 = -70.0;

pub struct Downmix {
    channels: usize,
    /// Frames per decision window.
    window: usize,
    /// Sum of squares per channel in the current window.
    energy: Vec<f64>,
    frames: usize,
    /// Channels currently averaged.
    used: Vec<bool>,
    used_count: usize,
}

fn db(mean_square: f64) -> f64 {
    10.0 * mean_square.max(1e-20).log10()
}

impl Downmix {
    /// `channels`: interleaved channels of the input; `window_frames`: frames per decision
    /// (e.g. half a second at the device rate). All channels are used until the first decision.
    pub fn new(channels: usize, window_frames: usize) -> Self {
        let channels = channels.max(1);
        Self {
            channels,
            window: window_frames.max(1),
            energy: vec![0.0; channels],
            frames: 0,
            used: vec![true; channels],
            used_count: channels,
        }
    }

    /// Appends the mono version of `interleaved` (whole frames; a trailing partial frame is
    /// ignored) to `out`. Returns `true` if the set of used channels changed in this call.
    pub fn process(&mut self, interleaved: &[f32], out: &mut Vec<f32>) -> bool {
        if self.channels == 1 {
            out.extend_from_slice(interleaved);
            return false;
        }
        let mut changed = false;
        for frame in interleaved.chunks_exact(self.channels) {
            let mut sum = 0.0;
            for (c, &s) in frame.iter().enumerate() {
                self.energy[c] += (s as f64) * (s as f64);
                if self.used[c] {
                    sum += s;
                }
            }
            out.push(sum / self.used_count as f32);
            self.frames += 1;
            if self.frames == self.window {
                changed |= self.decide();
            }
        }
        changed
    }

    fn decide(&mut self) -> bool {
        let loudest = self.energy.iter().copied().fold(0.0, f64::max) / self.frames as f64;
        let mut changed = false;
        if db(loudest) >= DECIDE_ABOVE_DB {
            for c in 0..self.channels {
                let keep = db(self.energy[c] / self.frames as f64) >= db(loudest) - KEEP_WITHIN_DB;
                changed |= keep != self.used[c];
                self.used[c] = keep;
            }
            self.used_count = self.used.iter().filter(|&&u| u).count();
        }
        self.energy.fill(0.0);
        self.frames = 0;
        changed
    }

    /// Which channels are averaged (for the log).
    pub fn used_channels(&self) -> &[bool] {
        &self.used
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Interleaved stereo: a 200 Hz tone of amplitude `l` on the left and `r` on the right.
    fn stereo(l: f32, r: f32, frames: usize) -> Vec<f32> {
        (0..frames)
            .flat_map(|i| {
                let s = (i as f32 * 200.0 / 48_000.0 * std::f32::consts::TAU).sin();
                [l * s, r * s]
            })
            .collect()
    }

    fn peak(x: &[f32]) -> f32 {
        x.iter().fold(0.0, |m, s| m.max(s.abs()))
    }

    #[test]
    fn mono_passes_through() {
        let mut d = Downmix::new(1, 100);
        let mut out = Vec::new();
        d.process(&[0.1, -0.2, 0.3], &mut out);
        assert_eq!(out, [0.1, -0.2, 0.3]);
    }

    #[test]
    fn identical_channels_keep_their_level() {
        let mut d = Downmix::new(2, 480);
        let mut out = Vec::new();
        d.process(&stereo(0.1, 0.1, 4800), &mut out);
        assert_eq!(out.len(), 4800);
        assert!((peak(&out) - 0.1).abs() < 1e-3);
        assert_eq!(d.used_channels(), [true, true]);
    }

    #[test]
    fn silent_channel_is_left_out_after_the_first_window() {
        let mut d = Downmix::new(2, 480);
        let mut out = Vec::new();
        // First window: averaged, half the level.
        let changed = d.process(&stereo(0.1, 0.0, 480), &mut out);
        assert!(changed);
        assert!((peak(&out) - 0.05).abs() < 1e-3);
        assert_eq!(d.used_channels(), [true, false]);
        // From then on the full level of the left channel.
        out.clear();
        assert!(!d.process(&stereo(0.1, 0.0, 4800), &mut out));
        assert!((peak(&out) - 0.1).abs() < 1e-3);
        // Faint noise on the unused channel (−40 dB below the mic) does not bring it back.
        out.clear();
        d.process(&stereo(0.1, 0.001, 4800), &mut out);
        assert_eq!(d.used_channels(), [true, false]);
    }

    #[test]
    fn slightly_different_channels_are_both_used() {
        let mut d = Downmix::new(2, 480);
        let mut out = Vec::new();
        d.process(&stereo(0.1, 0.05, 4800), &mut out); // 6 dB apart
        assert_eq!(d.used_channels(), [true, true]);
    }

    #[test]
    fn silence_does_not_change_the_choice() {
        let mut d = Downmix::new(2, 480);
        let mut out = Vec::new();
        d.process(&stereo(0.0, 0.1, 960), &mut out);
        assert_eq!(d.used_channels(), [false, true]);
        d.process(&stereo(0.0, 0.0, 4800), &mut out);
        assert_eq!(d.used_channels(), [false, true]);
    }

    #[test]
    fn partial_frame_is_ignored() {
        let mut d = Downmix::new(2, 480);
        let mut out = Vec::new();
        d.process(&[0.1, 0.1, 0.2], &mut out);
        assert_eq!(out.len(), 1);
    }
}
