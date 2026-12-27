//! Automatic gain control (AGC): evens out the speaking level of the microphone signal.
//!
//! A quiet mic (webcam, laptop) and a loud one end up at about the same level for the listeners,
//! and a player who whispers one moment and shouts the next does not need constant volume
//! changes. Runs on the audio thread after noise suppression and voice detection, before the
//! frame goes into the pre-roll history and the encoder. The VAD and the level meter see the
//! signal *before* the gain, so their thresholds do not move with it.
//!
//! The gain is kept in dB and only moves on frames that carry speech (`active`), so noise
//! between words is never pumped up:
//! - **level**: the speech RMS is smoothed (fast up, slow down). A level inside the comfort band
//!   (`BAND_LOW_DB`…`BAND_HIGH_DB`) is left alone (unity gain); a quieter one is raised to the
//!   band's lower edge, a louder one brought down to its upper edge. A level that is already fine
//!   is not touched: the first version aimed everything at −23 dBFS, so even loud in-game speech
//!   on a quiet webcam mic still got +6…+8 dB and was found too loud (CS2 field test, 4 Nov 2026);
//! - **quiet lift**: speech at the band's lower edge is still the quietest in the room when its
//!   peaks are low too (listeners kept such players at 200%, Dec 2026). So the gain may go on up
//!   to `QUIET_TARGET_DB`, but only while the tracked peaks stay below `QUIET_PEAK_DB`. A mic
//!   whose loud syllables already reach that (the CS2 webcam) gets nothing extra;
//! - **peaks**: the speech *peak* is tracked too (instant up, slow down) and the gain never
//!   rises above what keeps those peaks `PEAK_CEIL_DB` below full scale. Speech has a high crest
//!   factor, so a gain that only follows the RMS would push every loud syllable into the limiter;
//! - **limiter** (backstop): when a frame would still pass `LIMIT`, a separate, quickly recovering
//!   reduction is applied (it is not written into the gain, so one pop does not drag the gain
//!   down for seconds); a soft knee is the last safety net so nothing ever clips.
//!
//! Gain changes ramp over `RAMP_SAMPLES` (2 ms): fast enough for the limiter, smooth enough to
//! avoid clicks.

/// Comfort band for the smoothed speech RMS (dBFS): no gain inside it. A normal headset mic
/// speaks around −30…−24; a webcam or laptop mic sits well below the lower edge. The upper
/// edge leaves room for the crest factor of speech.
pub const BAND_LOW_DB: f32 = -30.0;
pub const BAND_HIGH_DB: f32 = -20.0;
/// Speech with low peaks is raised up to this level (dBFS RMS) instead of only to `BAND_LOW_DB`...
const QUIET_TARGET_DB: f32 = -24.0;
/// ...as long as its tracked peaks end up no higher than this (dBFS). The target also applies
/// inside the band, so speaking more quietly never comes out louder than speaking normally.
const QUIET_PEAK_DB: f32 = -14.0;
pub const MIN_GAIN_DB: f32 = -10.0;
/// Highest gain with noise suppression on, for a mic whose noise floor is unknown or not low;
/// without noise suppression the room noise between words would be amplified too, so the
/// caller lowers the ceiling (see `set_max_gain_db`). Every dB also raises the denoiser's
/// residue and the mic's own noise, which matters on a noisy mic (webcam: SNR ~9 dB).
pub const MAX_GAIN_DB: f32 = 12.0;
/// Highest gain for a clean mic (see [`max_gain_for_noise_floor`]). A quiet headset mic can need
/// more than `MAX_GAIN_DB`: on 30 Nov / 1 Dec a player's gain sat at +12 dB all evening with his
/// speech still below the band, and the listener turned him up to 200%. At +20 dB (v0.1.24) he
/// reached the band (median +18), which leaves no room for the quiet lift.
pub const MAX_GAIN_CLEAN_DB: f32 = 26.0;
/// The ceiling is set so the mic's raw noise floor (before noise suppression) ends up no higher
/// than this after the gain (dBFS): well below speech at the band's lower edge.
const NOISE_AFTER_GAIN_DB: f32 = -55.0;

/// Gain ceiling (dB, with noise suppression on) for a mic whose raw noise floor (before noise
/// suppression) is `raw_floor_db` dBFS: `MAX_GAIN_DB` for a noisy mic (webcam at −42 dBFS), up
/// to `MAX_GAIN_CLEAN_DB` for a clean one (floor −81 dBFS or lower).
pub fn max_gain_for_noise_floor(raw_floor_db: f32) -> f32 {
    (NOISE_AFTER_GAIN_DB - raw_floor_db).clamp(MAX_GAIN_DB, MAX_GAIN_CLEAN_DB)
}

/// Frames without speech needed before [`NoiseFloor::floor_db`] gives a value (1 s).
const FLOOR_MIN_FRAMES: u32 = 50;

/// Tracks a mic's noise floor (dBFS) on frames without speech, like the VAD's adaptive floor:
/// follows a quieter room fast and a louder one slowly. Fed with the raw signal (before noise
/// suppression), it tells how much gain the mic can take (see [`max_gain_for_noise_floor`]).
#[derive(Debug, Default)]
pub struct NoiseFloor {
    db: Option<f32>,
    frames: u32,
}

impl NoiseFloor {
    pub fn new() -> Self {
        Self::default()
    }

    /// `rms`: the frame's RMS (linear); `speech`: the VAD heard speech (or is in its hangover).
    pub fn update(&mut self, rms: f32, speech: bool) {
        if speech {
            return;
        }
        let db = to_db(rms).max(-100.0);
        self.db = Some(match self.db {
            None => db,
            Some(f) => f + (db - f) * if db < f { 0.05 } else { 0.005 },
        });
        self.frames = self.frames.saturating_add(1);
    }

    /// The floor once at least 1 s of non-speech has been seen.
    pub fn floor_db(&self) -> Option<f32> {
        (self.frames >= FLOOR_MIN_FRAMES)
            .then_some(self.db)
            .flatten()
    }
}
/// Where the tracked speech peaks may end up (dBFS).
const PEAK_CEIL_DB: f32 = -6.0;
/// Peak level (linear) the output is kept under.
const LIMIT: f32 = 0.89;

const FRAME_MS: f32 = 20.0;
/// Level detector time constants: a louder frame is followed fast, a quieter one slowly (so the
/// gain does not follow every syllable).
const LEVEL_UP_MS: f32 = 50.0;
const LEVEL_DOWN_MS: f32 = 400.0;
/// The tracked speech peak: follows a louder peak within a few frames (a single pop only moves it
/// part of the way) and falls back slowly.
const PEAK_UP_MS: f32 = 40.0;
const PEAK_DOWN_MS: f32 = 1500.0;
/// Gain time constants: down (speaker got louder), up, and up during the first speech.
const ATTACK_MS: f32 = 100.0;
const RELEASE_MS: f32 = 1500.0;
const FAST_RELEASE_MS: f32 = 300.0;
/// How fast the limiter's reduction recovers.
const LIMITER_RELEASE_MS: f32 = 80.0;
/// Active frames (2 s of speech) that count as "the first speech" after a reset.
const FAST_START_FRAMES: u32 = 100;
/// Samples (48 kHz) over which a gain change is ramped.
const RAMP_SAMPLES: usize = 96;

/// What the AGC did since the last `take_stats` (for the log).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Stats {
    /// Frames processed.
    pub frames: u32,
    /// Frames in which the limiter had to act.
    pub limited_frames: u32,
    /// Highest output sample (linear).
    pub peak_out: f32,
}

pub struct Agc {
    /// Gain from the level/peak loop (dB).
    gain_db: f32,
    /// Extra reduction by the limiter (dB, ≤ 0).
    limit_db: f32,
    /// Total gain at the end of the previous frame (linear), where the next ramp starts.
    prev_total: f32,
    max_gain_db: f32,
    /// Smoothed speech level and tracked speech peak (dBFS) before the gain; `None` until the
    /// first speech frame.
    level_db: Option<f32>,
    peak_db: Option<f32>,
    active_frames: u32,
    stats: Stats,
    level_up: f32,
    level_down: f32,
    peak_up: f32,
    peak_down: f32,
    attack: f32,
    release: f32,
    fast_release: f32,
    limiter_release: f32,
}

impl Default for Agc {
    fn default() -> Self {
        Self::new()
    }
}

/// One-pole smoothing coefficient for a time constant, per 20 ms frame.
fn coeff(tau_ms: f32) -> f32 {
    1.0 - (-FRAME_MS / tau_ms).exp()
}

fn to_db(x: f32) -> f32 {
    20.0 * x.max(1e-5).log10()
}

fn from_db(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

/// Passes samples up to `LIMIT` unchanged, then bends smoothly toward 1.0 (never above it).
fn soft_limit(x: f32) -> f32 {
    let a = x.abs();
    if a <= LIMIT {
        return x;
    }
    let knee = 1.0 - LIMIT;
    (LIMIT + knee * ((a - LIMIT) / knee).tanh()).min(1.0) * x.signum()
}

impl Agc {
    pub fn new() -> Self {
        Self {
            gain_db: 0.0,
            limit_db: 0.0,
            prev_total: 1.0,
            max_gain_db: MAX_GAIN_DB,
            level_db: None,
            peak_db: None,
            active_frames: 0,
            stats: Stats::default(),
            level_up: coeff(LEVEL_UP_MS),
            level_down: coeff(LEVEL_DOWN_MS),
            peak_up: coeff(PEAK_UP_MS),
            peak_down: coeff(PEAK_DOWN_MS),
            attack: coeff(ATTACK_MS),
            release: coeff(RELEASE_MS),
            fast_release: coeff(FAST_RELEASE_MS),
            limiter_release: coeff(LIMITER_RELEASE_MS),
        }
    }

    /// Back to unity gain and no level history (when the AGC is switched on again).
    pub fn reset(&mut self) {
        *self = Self {
            max_gain_db: self.max_gain_db,
            ..Self::new()
        };
    }

    /// Ceiling for the gain (dB), e.g. lower without noise suppression, higher on a clean mic.
    pub fn set_max_gain_db(&mut self, db: f32) {
        self.max_gain_db = db.clamp(0.0, MAX_GAIN_CLEAN_DB);
    }

    /// The current ceiling (dB).
    pub fn max_gain_db(&self) -> f32 {
        self.max_gain_db
    }

    /// The gain of the level/peak loop (dB), without the limiter's momentary reduction.
    pub fn gain_db(&self) -> f32 {
        self.gain_db
    }

    /// Returns what happened since the last call and starts counting again.
    pub fn take_stats(&mut self) -> Stats {
        std::mem::take(&mut self.stats)
    }

    /// Applies the gain to a frame in place. `active`: the frame carries speech (the VAD's
    /// decision for this frame, not the hangover).
    pub fn process(&mut self, frame: &mut [f32], active: bool) {
        if frame.is_empty() {
            return;
        }
        let peak = frame.iter().fold(0f32, |m, s| m.max(s.abs()));

        if active {
            let rms = (frame.iter().map(|s| s * s).sum::<f32>() / frame.len() as f32).sqrt();
            if rms > 1e-5 {
                let level = to_db(rms);
                let level = match self.level_db {
                    None => level,
                    Some(l) => {
                        l + (level - l)
                            * if level > l {
                                self.level_up
                            } else {
                                self.level_down
                            }
                    }
                };
                self.level_db = Some(level);
                let p = to_db(peak);
                let tracked = match self.peak_db {
                    None => p,
                    Some(t) => t + (p - t) * if p > t { self.peak_up } else { self.peak_down },
                };
                self.peak_db = Some(tracked);

                let to_band = if level < BAND_LOW_DB {
                    BAND_LOW_DB - level
                } else if level > BAND_HIGH_DB {
                    BAND_HIGH_DB - level
                } else {
                    0.0
                };
                let to_band = to_band.min(PEAK_CEIL_DB - tracked);
                let desired = if level < QUIET_TARGET_DB {
                    to_band.max((QUIET_TARGET_DB - level).min(QUIET_PEAK_DB - tracked))
                } else {
                    to_band
                }
                .clamp(MIN_GAIN_DB, self.max_gain_db);
                let alpha = if desired < self.gain_db {
                    self.attack
                } else if self.active_frames < FAST_START_FRAMES {
                    self.fast_release
                } else {
                    self.release
                };
                self.gain_db += (desired - self.gain_db) * alpha;
                self.active_frames = self.active_frames.saturating_add(1);
            }
        }
        self.gain_db = self.gain_db.clamp(MIN_GAIN_DB, self.max_gain_db);

        // Limiter backstop: reduce just enough for this frame's peak, recover quickly after.
        let needed = (to_db(LIMIT / peak.max(1e-5)) - self.gain_db).min(0.0);
        self.limit_db = if needed < self.limit_db {
            needed
        } else {
            (self.limit_db * (1.0 - self.limiter_release)).min(needed)
        };
        let limited = self.limit_db < -0.05;

        let start = self.prev_total;
        let end = from_db(self.gain_db + self.limit_db);
        let mut soft_hit = false;
        let mut peak_out = 0f32;
        for (i, s) in frame.iter_mut().enumerate() {
            let t = ((i + 1) as f32 / RAMP_SAMPLES as f32).min(1.0);
            let y = *s * (start + (end - start) * t);
            soft_hit |= y.abs() > LIMIT;
            *s = soft_limit(y).clamp(-1.0, 1.0);
            peak_out = peak_out.max(s.abs());
        }
        self.prev_total = end;

        self.stats.frames += 1;
        self.stats.limited_frames += u32::from(limited || soft_hit);
        self.stats.peak_out = self.stats.peak_out.max(peak_out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::FRAME;
    use std::f32::consts::TAU;

    /// Sine frame at `rms_db` dBFS RMS (160 Hz, phase continues across calls).
    fn tone(rms_db: f32, phase: &mut f32) -> Vec<f32> {
        let amp = from_db(rms_db) * 2f32.sqrt();
        (0..FRAME)
            .map(|_| {
                *phase += TAU * 160.0 / 48_000.0;
                amp * phase.sin()
            })
            .collect()
    }

    fn rms_db(f: &[f32]) -> f32 {
        to_db((f.iter().map(|s| s * s).sum::<f32>() / f.len() as f32).sqrt())
    }

    fn peak(f: &[f32]) -> f32 {
        f.iter().fold(0f32, |m, s| m.max(s.abs()))
    }

    /// A quiet (webcam-like) speaker: speech RMS ≈ −40 dBFS.
    const QUIET_DB: f32 = -40.0;

    /// Like `tone`, with a peak at `peak_db` dBFS (real speech has peaks far above its RMS).
    fn peaky(rms_db: f32, peak_db: f32, phase: &mut f32) -> Vec<f32> {
        let mut f = tone(rms_db, phase);
        f[480] = from_db(peak_db);
        f
    }

    /// Gain after 10 s of speech at this level and with these peaks.
    fn settled_gain(rms_db: f32, peak_db: f32, max_gain_db: f32) -> f32 {
        let mut agc = Agc::new();
        agc.set_max_gain_db(max_gain_db);
        let mut ph = 0.0;
        for _ in 0..500 {
            agc.process(&mut peaky(rms_db, peak_db, &mut ph), true);
        }
        agc.gain_db()
    }

    #[test]
    fn brings_quiet_speech_up_to_the_quiet_target() {
        let mut agc = Agc::new();
        agc.set_max_gain_db(MAX_GAIN_CLEAN_DB);
        let mut ph = 0.0;
        let mut last = Vec::new();
        for _ in 0..500 {
            last = tone(QUIET_DB, &mut ph);
            agc.process(&mut last, true);
        }
        let out = rms_db(&last);
        assert!((out - QUIET_TARGET_DB).abs() < 2.0, "{out:.1} dBFS");
        let want = QUIET_TARGET_DB - QUIET_DB;
        assert!(
            (agc.gain_db() - want).abs() < 2.0,
            "{:.1} dB",
            agc.gain_db()
        );
    }

    #[test]
    fn a_mic_already_in_the_band_is_left_alone() {
        // Speech at a comfortable level, with the peaks of real speech (the old −23 dBFS target
        // still added gain here). Above the quiet target the peaks do not matter.
        for (level, peak_db) in [
            (-29.0, -13.0),
            (-26.0, -12.0),
            (-23.0, -20.0),
            (-21.0, -8.0),
        ] {
            let gain = settled_gain(level, peak_db, MAX_GAIN_DB);
            assert!(gain.abs() < 0.5, "{level}: {gain:.1} dB");
        }
    }

    #[test]
    fn low_peaks_allow_the_quiet_lift_and_high_peaks_do_not() {
        // A quiet, even headset mic (the player kept at 200%): 6 dB past the band's lower edge.
        let gain = settled_gain(-47.0, -38.0, MAX_GAIN_CLEAN_DB);
        assert!((gain - 23.0).abs() < 0.5, "{gain:.1} dB");
        // In between, the peaks decide: −22 dBFS may go up to −14.
        let gain = settled_gain(-36.0, -22.0, MAX_GAIN_DB);
        assert!((gain - 8.0).abs() < 0.5, "{gain:.1} dB");
        // The webcam that was too loud in CS2: quiet on average, loud peaks. Only to the band
        // (+2.5: the peak itself adds 0.5 dB to the RMS).
        let gain = settled_gain(-33.0, -12.0, MAX_GAIN_DB);
        assert!((gain - 2.5).abs() < 0.3, "{gain:.1} dB");
    }

    #[test]
    fn speaking_more_quietly_never_comes_out_louder() {
        let mut last = f32::NEG_INFINITY;
        for i in 0..=30 {
            let level = -50.0 + i as f32;
            let out = level + settled_gain(level, level + 12.0, MAX_GAIN_CLEAN_DB);
            assert!(out > last - 0.2, "{level}: {out:.1} after {last:.1} dBFS");
            last = out;
        }
    }

    #[test]
    fn a_quiet_mic_that_gets_louder_goes_back_to_unity() {
        let mut agc = Agc::new();
        let mut ph = 0.0;
        for _ in 0..150 {
            let mut f = tone(QUIET_DB, &mut ph);
            agc.process(&mut f, true);
        }
        assert!(agc.gain_db() > 8.0);
        // The player moves the mic closer: now inside the band, so the boost goes away.
        for _ in 0..300 {
            let mut f = tone(-23.0, &mut ph);
            agc.process(&mut f, true);
        }
        assert!(agc.gain_db().abs() < 0.5, "{:.1} dB", agc.gain_db());
    }

    #[test]
    fn brings_loud_speech_down_without_clipping() {
        let mut agc = Agc::new();
        let mut ph = 0.0;
        let mut last = Vec::new();
        for i in 0..150 {
            // −3 dBFS RMS: the peak is full scale.
            last = tone(-3.0, &mut ph);
            agc.process(&mut last, true);
            assert!(peak(&last) <= 1.0, "frame {i}");
            if i > 0 {
                assert!(peak(&last) <= LIMIT + 0.01, "frame {i}: {}", peak(&last));
            }
        }
        assert!(agc.gain_db() < -5.0, "{:.1} dB", agc.gain_db());
        assert!(rms_db(&last) < -12.0, "{:.1} dBFS", rms_db(&last));
    }

    #[test]
    fn frames_without_speech_do_not_change_the_gain() {
        let mut agc = Agc::new();
        let mut ph = 0.0;
        for _ in 0..150 {
            let mut f = tone(QUIET_DB, &mut ph);
            agc.process(&mut f, true);
        }
        let before = agc.gain_db();
        // Room noise at −60 dBFS (denoised floor is lower still): flagged as not speech.
        for _ in 0..500 {
            let mut f = tone(-60.0, &mut ph);
            agc.process(&mut f, false);
        }
        assert_eq!(
            agc.gain_db(),
            before,
            "the gain must stay where speech left it"
        );
    }

    #[test]
    fn sudden_shout_is_caught_within_a_frame() {
        let mut agc = Agc::new();
        let mut ph = 0.0;
        for _ in 0..150 {
            let mut f = tone(QUIET_DB, &mut ph);
            agc.process(&mut f, true);
        }
        assert!(agc.gain_db() > 7.0);
        // From a murmur to −10 dBFS RMS with +10 dB gain would be far over full scale.
        for i in 0..20 {
            let mut f = tone(-10.0, &mut ph);
            agc.process(&mut f, true);
            assert!(peak(&f) <= 1.0, "frame {i} clipped");
            if i > 0 {
                assert!(peak(&f) <= LIMIT + 0.01, "frame {i}: {}", peak(&f));
            }
        }
    }

    #[test]
    fn ceiling_follows_the_raw_noise_floor() {
        // Webcam (−42 dBFS floor): stays at the old ceiling.
        assert_eq!(max_gain_for_noise_floor(-42.0), MAX_GAIN_DB);
        assert_eq!(max_gain_for_noise_floor(-70.0), 15.0);
        assert_eq!(max_gain_for_noise_floor(-75.0), 20.0);
        assert_eq!(max_gain_for_noise_floor(-81.0), MAX_GAIN_CLEAN_DB);
        assert_eq!(max_gain_for_noise_floor(-100.0), MAX_GAIN_CLEAN_DB);
    }

    #[test]
    fn noise_floor_ignores_speech_and_needs_a_second() {
        let mut nf = NoiseFloor::new();
        for _ in 0..200 {
            nf.update(from_db(-20.0), true); // speech: ignored
        }
        assert_eq!(nf.floor_db(), None);
        for _ in 0..49 {
            nf.update(from_db(-70.0), false);
        }
        assert_eq!(nf.floor_db(), None);
        nf.update(from_db(-70.0), false);
        assert!((nf.floor_db().unwrap() + 70.0).abs() < 0.1);
        // A short louder noise (a click between words) moves it only a little.
        for _ in 0..5 {
            nf.update(from_db(-40.0), false);
        }
        assert!(nf.floor_db().unwrap() < -69.0);
    }

    #[test]
    fn clean_quiet_mic_reaches_the_target_with_the_higher_ceiling() {
        // Speech at −45 dBFS RMS (a quiet headset): +21 dB needed to reach the target.
        let mut agc = Agc::new();
        agc.set_max_gain_db(max_gain_for_noise_floor(-90.0));
        let mut ph = 0.0;
        let mut f = Vec::new();
        for _ in 0..500 {
            f = tone(-45.0, &mut ph);
            agc.process(&mut f, true);
        }
        assert!((agc.gain_db() - 21.0).abs() < 0.5, "{:.1}", agc.gain_db());
        assert!(
            (rms_db(&f) - QUIET_TARGET_DB).abs() < 0.5,
            "{:.1}",
            rms_db(&f)
        );
        // The same mic with the ceiling for noisy mics stays below the band.
        let mut agc = Agc::new();
        for _ in 0..500 {
            f = tone(-45.0, &mut ph);
            agc.process(&mut f, true);
        }
        assert!((agc.gain_db() - MAX_GAIN_DB).abs() < 0.1);
    }

    #[test]
    fn gain_stays_within_limits() {
        let mut agc = Agc::new();
        let mut ph = 0.0;
        // Very quiet speech: wants +26 dB, gets the ceiling.
        for _ in 0..500 {
            let mut f = tone(-50.0, &mut ph);
            agc.process(&mut f, true);
        }
        assert!(
            (agc.gain_db() - MAX_GAIN_DB).abs() < 0.1,
            "{:.1}",
            agc.gain_db()
        );
        // Without noise suppression the ceiling is lower; the gain follows it down at once.
        agc.set_max_gain_db(6.0);
        let mut f = tone(-50.0, &mut ph);
        agc.process(&mut f, true);
        assert!(agc.gain_db() <= 6.0 + 1e-3, "{:.1}", agc.gain_db());
        for _ in 0..500 {
            let mut f = tone(-3.0, &mut ph);
            agc.process(&mut f, true);
        }
        assert!(agc.gain_db() >= MIN_GAIN_DB - 1e-3, "{:.1}", agc.gain_db());
    }

    #[test]
    fn peaky_speech_gets_less_gain_instead_of_hitting_the_limiter() {
        // A quiet tone (−40 dBFS RMS) with a sharp peak at −6 dBFS in every fifth frame, like the
        // plosives and loud vowels of real speech. The RMS alone would ask for +10 dB, which would
        // put those peaks 4 dB over full scale.
        let mut agc = Agc::new();
        let mut ph = 0.0;
        let mut run = |agc: &mut Agc, frames: usize| {
            for i in 0..frames {
                let mut f = tone(QUIET_DB, &mut ph);
                if i % 5 == 0 {
                    f[480] = 0.5;
                }
                agc.process(&mut f, true);
            }
        };
        run(&mut agc, 200);
        agc.take_stats();
        run(&mut agc, 200);
        assert!(agc.gain_db() < 4.0, "{:.1} dB", agc.gain_db());
        let stats = agc.take_stats();
        assert_eq!(stats.limited_frames, 0, "{stats:?}");
        assert!(stats.peak_out < LIMIT, "{stats:?}");
    }

    #[test]
    fn a_single_pop_does_not_drag_the_gain_down_for_long() {
        let mut agc = Agc::new();
        let mut ph = 0.0;
        for _ in 0..300 {
            let mut f = tone(QUIET_DB, &mut ph);
            agc.process(&mut f, true);
        }
        let before = agc.gain_db();
        let mut pop = tone(QUIET_DB, &mut ph);
        pop[100] = 1.0;
        agc.process(&mut pop, true);
        assert!(peak(&pop) <= 1.0);
        // The limiter's own reduction is gone within half a second...
        for _ in 0..25 {
            let mut f = tone(QUIET_DB, &mut ph);
            agc.process(&mut f, true);
        }
        assert!(agc.limit_db > -0.1, "{:.2} dB", agc.limit_db);
        // ...and the loop's gain comes back too, instead of staying down.
        for _ in 0..400 {
            let mut f = tone(QUIET_DB, &mut ph);
            agc.process(&mut f, true);
        }
        assert!(
            (agc.gain_db() - before).abs() < 1.0,
            "{:.1} dB, was {before:.1} dB",
            agc.gain_db()
        );
    }

    #[test]
    fn reset_returns_to_unity() {
        let mut agc = Agc::new();
        let mut ph = 0.0;
        for _ in 0..100 {
            let mut f = tone(QUIET_DB, &mut ph);
            agc.process(&mut f, true);
        }
        assert!(agc.gain_db() > 5.0);
        agc.reset();
        assert_eq!(agc.gain_db(), 0.0);
        let mut f = tone(QUIET_DB, &mut ph);
        let before = f.clone();
        agc.process(&mut f, false);
        assert_eq!(f, before, "unity gain leaves the frame untouched");
    }

    #[test]
    fn gain_changes_are_smooth_within_a_frame() {
        let mut agc = Agc::new();
        // A constant (DC) input makes any step in the gain visible as a step in the output.
        let mut f = vec![0.01f32; FRAME];
        for _ in 0..10 {
            f.fill(0.01);
            agc.process(&mut f, true);
        }
        let max_step = f
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0f32, f32::max);
        assert!(max_step < 1e-4, "step {max_step}");
    }
}
