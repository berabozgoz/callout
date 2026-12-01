//! Engine: receives commands, manages the network and the audio pipeline, emits events.
//!
//! Threads:
//! - **engine** (this module's tokio runtime): command loop, QUIC control
//!   stream, datagram send/receive tasks;
//! - **audio** (`callout-audio-pipeline`): sets up the cpal streams; microphone → VAD/PTT
//!   → Opus → network; network → jitter → Opus → mixer → speaker;
//! - cpal callbacks: ring buffer only.
//!
//! The audio thread lives while connected; while disconnected it only runs when settings are
//! open (preview: for the level meter and the sound test). It is rebuilt when the device changes.

use crate::timing::{self, DeviceLatency, FillMeter, GapMeter, LoopMeter, OutputReserve};
use crate::{
    Command, ConnectionState, ErrorKind, Event, JoinSound, LogUploadOutcome, MicTestState,
};
use bytes::Bytes;
use callout_audio::aec::EchoCanceller;
use callout_audio::agc::{self, Agc};
use callout_audio::codec::{Decoder, Encoder, EncoderConfig, FRAME};
use callout_audio::cues::{self, Cue};
use callout_audio::denoise::Denoiser;
use callout_audio::downmix::Downmix;
use callout_audio::framer::Framer;
use callout_audio::jitter::{JitterBuffer, Playout};
use callout_audio::mixer::Mixer;
use callout_audio::resample::Resampler;
use callout_audio::vad::Vad;
use callout_audio::{find_device, Direction};
use callout_net::cert::Invite;
use callout_net::client::Client;
use callout_net::identity::DeviceKey;
use callout_proto::{
    flags, AudioPacket, ClientMsg, Member, RoomInfo, ServerMsg, UserId, FRAME_SAMPLES, LOBBY_CODE,
    SAMPLE_RATE_HZ,
};
use cpal::traits::{DeviceTrait, StreamTrait};
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::HeapRb;
use std::collections::{HashMap, VecDeque};
use std::f32::consts::TAU;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

const JITTER_TARGET: u32 = 3;
/// Microphone test recording: 250 frames = 5 s.
const MIC_TEST_FRAMES: usize = 250;
/// Voice activity detection: how long the gate stays open after speech ends, and how much
/// audio from before the start is sent retroactively.
const VAD_HANGOVER_MS: u32 = 400;
const VAD_PREROLL_MS: u32 = 60;
const PREROLL_FRAMES: usize = (VAD_PREROLL_MS / 20) as usize;
/// Without noise suppression the room noise between words would be raised along with the voice.
const AGC_MAX_GAIN_NO_NS_DB: f32 = 6.0;

/// AGC ceiling: with noise suppression it depends on the mic's raw noise floor (a clean mic may
/// be raised more), without it the lower fixed ceiling.
fn agc_max_gain_db(noise_suppression: bool, raw_floor_db: Option<f32>) -> f32 {
    match (noise_suppression, raw_floor_db) {
        (false, _) => AGC_MAX_GAIN_NO_NS_DB,
        (true, None) => agc::MAX_GAIN_DB,
        (true, Some(floor)) => agc::max_gain_for_noise_floor(floor),
    }
}

#[derive(Debug, Clone)]
pub struct EngineConfig {
    /// Folder holding the device key and settings.
    pub data_dir: PathBuf,
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    pub push_to_talk: bool,
    /// Apply noise suppression (RNNoise) to the microphone signal.
    pub noise_suppression: bool,
    /// Voice activity sensitivity in dB (see `Command::SetVadSensitivity`).
    pub vad_sensitivity_db: f32,
    /// Automatic gain control on the microphone signal (see `Command::SetAgc`).
    pub agc: bool,
    /// Sound for joins and leaves (see `Command::SetJoinSound`).
    pub join_sound: JoinSound,
    /// Echo cancellation on the microphone signal (see `Command::SetEchoCancellation`).
    pub echo_cancellation: bool,
    /// Never set up the audio pipeline (for test environments without audio devices).
    pub no_audio: bool,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            data_dir: PathBuf::from("callout-data"),
            input_device: None,
            output_device: None,
            push_to_talk: false,
            noise_suppression: true,
            vad_sensitivity_db: 0.0,
            agc: false,
            join_sound: JoinSound::default(),
            echo_cancellation: true,
            no_audio: false,
        }
    }
}

/// Engine handle. The engine stops when it is dropped.
pub struct Engine {
    cmd_tx: mpsc::UnboundedSender<Command>,
}

impl Engine {
    /// Starts the engine on its own thread; events are read from `rx`.
    pub fn start(cfg: EngineConfig) -> (Engine, mpsc::UnboundedReceiver<Event>) {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        std::thread::Builder::new()
            .name("callout-engine".into())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("tokio");
                rt.block_on(run(cfg, cmd_rx, ev_tx));
            })
            .expect("engine thread");
        (Engine { cmd_tx }, ev_rx)
    }

    pub fn send(&self, cmd: Command) {
        let _ = self.cmd_tx.send(cmd);
    }

    /// Cloneable sender for sending commands from other threads.
    pub fn sender(&self) -> mpsc::UnboundedSender<Command> {
        self.cmd_tx.clone()
    }
}

// ---------------------------------------------------------------------------
// Control shared with the audio pipeline
// ---------------------------------------------------------------------------

struct AudioControl {
    stop: AtomicBool,
    muted: AtomicBool,
    deafened: AtomicBool,
    ptt_mode: AtomicBool,
    ptt_pressed: AtomicBool,
    noise_suppression: AtomicBool,
    /// `f32::to_bits` of the VAD sensitivity in dB.
    vad_sensitivity: AtomicU32,
    agc: AtomicBool,
    echo_cancellation: AtomicBool,
    /// Set by the cpal stream error callback (device unplugged/lost); the engine rebuilds the audio pipeline.
    stream_error: AtomicBool,
    /// Audio is sent only while in a room (outside a room the server drops it anyway; keep it off the network).
    in_room: AtomicBool,
    /// Sound test requests: the engine sets them, the audio thread reads and clears them.
    mic_test_start: AtomicBool,
    mic_test_stop: AtomicBool,
    test_sound: AtomicBool,
    /// `JoinSound::to_u8` of the setting.
    join_sound: AtomicU8,
    /// A cue to play: `sound * 2 + leave` (see [`cue_request`]), 0 = none. Set by the engine,
    /// taken by the audio thread.
    cue_request: AtomicU8,
    gains: Mutex<HashMap<UserId, f32>>,
    // statistics
    sent: AtomicU32,
    received: AtomicU32,
    lost: AtomicU32,
    jitter_target: AtomicU32,
}

impl AudioControl {
    fn new(ptt: bool, noise_suppression: bool, vad_sensitivity_db: f32, agc: bool) -> Arc<Self> {
        Arc::new(Self {
            noise_suppression: AtomicBool::new(noise_suppression),
            vad_sensitivity: AtomicU32::new(vad_sensitivity_db.to_bits()),
            agc: AtomicBool::new(agc),
            echo_cancellation: AtomicBool::new(true),
            stop: AtomicBool::new(false),
            muted: AtomicBool::new(false),
            deafened: AtomicBool::new(false),
            ptt_mode: AtomicBool::new(ptt),
            ptt_pressed: AtomicBool::new(false),
            in_room: AtomicBool::new(false),
            stream_error: AtomicBool::new(false),
            mic_test_start: AtomicBool::new(false),
            mic_test_stop: AtomicBool::new(false),
            test_sound: AtomicBool::new(false),
            join_sound: AtomicU8::new(JoinSound::default().to_u8()),
            cue_request: AtomicU8::new(0),
            gains: Mutex::new(HashMap::new()),
            sent: AtomicU32::new(0),
            received: AtomicU32::new(0),
            lost: AtomicU32::new(0),
            jitter_target: AtomicU32::new(JITTER_TARGET),
        })
    }
}

struct Receiver {
    decoder: Decoder,
    jitter: JitterBuffer,
    last_packet: Instant,
}

/// Microphone test: while recording, frames pass through the transmit gate and Opus (`None`
/// when the gate is closed = silence for the room), then are decoded and played back as is.
enum MicTest {
    Off,
    /// Recording does not start until VAD calibration is done (no threshold yet).
    Waiting,
    Recording {
        enc: Box<Encoder>,
        frames: Vec<Option<Vec<u8>>>,
    },
    Playing {
        dec: Decoder,
        frames: Vec<Option<Vec<u8>>>,
        pos: usize,
        pct: u8,
    },
}

impl MicTest {
    fn recording() -> Self {
        MicTest::Recording {
            enc: Box::new(Encoder::new(EncoderConfig::default()).expect("opus encoder")),
            frames: Vec::with_capacity(MIC_TEST_FRAMES),
        }
    }
}

/// Encodes a frame; `None` for DTX silence (a packet that would not be sent) or on error.
fn encode_opus(enc: &mut Encoder, frame: &[f32]) -> Option<Vec<u8>> {
    enc.encode(frame)
        .ok()
        .filter(|p| !Encoder::is_dtx_packet(p))
        .map(|p| p.to_vec())
}

/// Encodes a cue for `AudioControl::cue_request`; `None` for `JoinSound::Off`.
fn cue_request(sound: JoinSound, cue: Cue) -> Option<u8> {
    let s = sound.to_u8();
    (s != 0).then_some(s * 2 + u8::from(cue == Cue::Leave))
}

/// Decodes an `AudioControl::cue_request` value.
fn decode_cue_request(r: u8) -> Option<(cues::Style, Cue)> {
    let style = JoinSound::from_u8(r / 2).style()?;
    Some((style, if r % 2 == 1 { Cue::Leave } else { Cue::Join }))
}

/// Room event cue with the player's setting; nothing when it is off or we are deafened.
fn play_room_cue(ctl: &AudioControl, cue: Cue) {
    if ctl.deafened.load(Ordering::Relaxed) {
        return;
    }
    let sound = JoinSound::from_u8(ctl.join_sound.load(Ordering::Relaxed));
    if let Some(r) = cue_request(sound, cue) {
        ctl.cue_request.store(r, Ordering::Relaxed);
    }
}

/// Short two-note chime (48 kHz, length a multiple of the frame size).
fn test_sound() -> Vec<f32> {
    let sr = SAMPLE_RATE_HZ as f32;
    let len = ((0.8 * sr) as usize).div_ceil(FRAME) * FRAME;
    (0..len)
        .map(|i| {
            let t = i as f32 / sr;
            let mut s = 0.0;
            for (start, hz) in [(0.0f32, 880.0f32), (0.15, 1318.5)] {
                let dt = t - start;
                if dt >= 0.0 {
                    // 5 ms fade-in, exponential decay
                    s += (TAU * hz * dt).sin() * (-dt * 6.0).exp() * (dt * 200.0).min(1.0);
                }
            }
            0.25 * s
        })
        .collect()
}

/// Audio pipeline thread; runs until `ctl.stop` is true.
fn audio_thread(
    input_name: Option<String>,
    output_name: Option<String>,
    ctl: Arc<AudioControl>,
    tx_net: mpsc::UnboundedSender<Bytes>,
    rx_net: std::sync::mpsc::Receiver<Bytes>,
    ev: mpsc::UnboundedSender<Event>,
    ready: std::sync::mpsc::Sender<Result<(), String>>,
) {
    // Under a game's CPU load a normal-priority thread is run late (playback underruns, packets
    // that look late); cpal raises its own callback threads, this raises ours. Restored on return.
    let _priority = match callout_priority::AudioThreadPriority::raise() {
        Ok(p) => {
            tracing::info!(boost = p.boost().as_str(), "audio thread priority raised");
            Some(p)
        }
        Err(callout_priority::Error::Unsupported) => None,
        Err(e) => {
            tracing::warn!("audio thread priority not raised: {e}");
            None
        }
    };
    // The output is required; the input is optional: without a microphone (missing device, Windows
    // privacy setting denying access, …) the user can still join and listen.
    let output = match find_device(Direction::Output, output_name.as_deref())
        .map_err(|e| format!("output device: {e}"))
        .and_then(|d| {
            let cfg = d.default_output_config().map_err(|e| e.to_string())?;
            Ok((d, cfg))
        }) {
        Ok(v) => v,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let (output, out_cfg) = output;
    let input = find_device(Direction::Input, input_name.as_deref())
        .map_err(|e| format!("input device: {e}"))
        .and_then(|d| {
            let cfg = d
                .default_input_config()
                .map_err(|e| format!("input device: {e}"))?;
            Ok((d, cfg))
        });
    let out_rate = out_cfg.sample_rate().0;
    let out_ch = out_cfg.channels() as usize;
    // Without an input the resampler still needs a rate; nothing is ever pushed through it.
    let (in_rate, in_ch) = match &input {
        Ok((_, cfg)) => (cfg.sample_rate().0, cfg.channels() as usize),
        Err(_) => (SAMPLE_RATE_HZ, 1),
    };

    // The input ring holds interleaved frames (all channels); the audio thread mixes them down.
    let (mut in_prod, mut in_cons) = HeapRb::<f32>::new(in_rate as usize / 5 * in_ch).split();
    let (mut out_prod, mut out_cons) = HeapRb::<f32>::new(out_rate as usize / 5).split();
    // Samples the callbacks could not move (input ring full / output ring empty): dropouts
    // that are heard as clicks. Logged every 30 s when not zero.
    let in_overrun = Arc::new(AtomicU32::new(0));
    let out_underrun = Arc::new(AtomicU32::new(0));
    let (in_overrun_cb, out_underrun_cb) = (in_overrun.clone(), out_underrun.clone());
    // How late the callbacks ran (largest gap between calls), logged every 30 s with the loop's.
    let (in_gaps, out_gaps) = (Arc::new(GapMeter::new()), Arc::new(GapMeter::new()));
    let (in_gaps_cb, out_gaps_cb) = (in_gaps.clone(), out_gaps.clone());
    // Device buffering as the callbacks report it, for the `audio latency` log line.
    let (in_dev, out_dev) = (
        Arc::new(DeviceLatency::new()),
        Arc::new(DeviceLatency::new()),
    );
    let (in_dev_cb, out_dev_cb) = (in_dev.clone(), out_dev.clone());

    // Error callbacks only set the flag (logging the first error); the engine handles recovery.
    let (err_in, err_out) = (ctl.clone(), ctl.clone());
    let out_stream = (|| -> Result<_, String> {
        let out_stream = output
            .build_output_stream(
                &out_cfg.clone().into(),
                move |data: &mut [f32], info: &cpal::OutputCallbackInfo| {
                    out_gaps_cb.tick();
                    let ts = info.timestamp();
                    out_dev_cb.set(ts.playback.duration_since(&ts.callback));
                    for frame in data.chunks_mut(out_ch) {
                        let s = out_cons.try_pop().unwrap_or_else(|| {
                            out_underrun_cb.fetch_add(1, Ordering::Relaxed);
                            0.0
                        });
                        frame.fill(s);
                    }
                },
                move |e| {
                    if !err_out.stream_error.swap(true, Ordering::Relaxed) {
                        tracing::error!("output error: {e}");
                    }
                },
                None,
            )
            .map_err(|e| format!("output stream: {e}"))?;
        out_stream.play().map_err(|e| e.to_string())?;
        Ok(out_stream)
    })();
    let _out_stream = match out_stream {
        Ok(s) => s,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let in_stream = input.and_then(|(device, cfg)| {
        let stream = device
            .build_input_stream(
                &cfg.into(),
                move |data: &[f32], info: &cpal::InputCallbackInfo| {
                    in_gaps_cb.tick();
                    let ts = info.timestamp();
                    in_dev_cb.set(ts.callback.duration_since(&ts.capture));
                    // Whole frames only, so the channels stay aligned in the ring.
                    for frame in data.chunks_exact(in_ch) {
                        if in_prod.vacant_len() < in_ch {
                            in_overrun_cb.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                        for &s in frame {
                            let _ = in_prod.try_push(s);
                        }
                    }
                },
                move |e| {
                    if !err_in.stream_error.swap(true, Ordering::Relaxed) {
                        tracing::error!("input error: {e}");
                    }
                },
                None,
            )
            .map_err(|e| format!("input stream: {e}"))?;
        stream.play().map_err(|e| format!("input stream: {e}"))?;
        Ok(stream)
    });
    let has_input = in_stream.is_ok();
    let _in_stream = match in_stream {
        Ok(s) => Some(s),
        Err(e) => {
            tracing::warn!("no microphone, listening only: {e}");
            let _ = ev.send(Event::Error {
                kind: ErrorKind::from_audio_error(&e),
                message: format!("audio pipeline: {e}"),
            });
            None
        }
    };
    let _ = ready.send(Ok(()));
    tracing::info!(
        in_rate,
        out_rate,
        in_ch,
        out_ch,
        has_input,
        "audio pipeline started"
    );
    let _ = ev.send(Event::AudioStarted {
        input_rate: has_input.then_some(in_rate),
        input_channels: has_input.then_some(in_ch as u16),
    });

    let mut up = Resampler::new(in_rate, SAMPLE_RATE_HZ).expect("resampler");
    let mut down = Resampler::new(SAMPLE_RATE_HZ, out_rate).expect("resampler");
    let mut framer = Framer::new();
    let mut vad = Vad::new(-45.0, VAD_HANGOVER_MS, VAD_PREROLL_MS);
    let mut denoiser = Denoiser::new();
    let mut sensitivity_bits = ctl.vad_sensitivity.load(Ordering::Relaxed);
    vad.set_sensitivity_db(f32::from_bits(sensitivity_bits));
    let mut ns_active = ctl.noise_suppression.load(Ordering::Relaxed);
    let mut agc = Agc::new();
    agc.set_max_gain_db(agc_max_gain_db(ns_active, None));
    // The mic's noise floor before noise suppression: how much gain it can take.
    let mut raw_floor = agc::NoiseFloor::new();
    // Echo cancellation: fed with the final mix as it goes to the device, applied first on the
    // microphone (before noise suppression, the VAD and the AGC).
    let mut aec = EchoCanceller::new();
    let mut aec_active = ctl.echo_cancellation.load(Ordering::Relaxed);
    let mut aec_rendered = false;
    let mut agc_active = ctl.agc.load(Ordering::Relaxed);
    let mut agc_log = Instant::now();
    let mut agc_spoke = false;
    // Pre-roll buffer: the latest frames (including the current one). When speech starts, the earlier ones are sent too.
    let mut history: VecDeque<[f32; FRAME]> = VecDeque::with_capacity(PREROLL_FRAMES + 1);
    // Speech started but no packet has gone out yet (the first frames may be DTX): TALK_START is pending.
    let mut pending_start = false;
    let mut calib: Vec<f32> = Vec::with_capacity(75);
    let mut enc = Encoder::new(EncoderConfig::default()).expect("opus encoder");
    let mut receivers: HashMap<UserId, Receiver> = HashMap::new();
    let started = Instant::now();
    let mut mixer = Mixer::new();

    let mut chunk = Vec::with_capacity(1024);
    let mut interleaved = Vec::with_capacity(1024 * in_ch);
    // Decides every half second which mic channels carry the voice.
    let mut downmix = Downmix::new(in_ch, in_rate as usize / 2);
    let mut at48 = Vec::with_capacity(4096);
    let mut frame = [0f32; FRAME];
    let mut pkt_buf = Vec::with_capacity(512);
    let mut seq: u16 = 0;
    let mut timestamp: u32 = 0;
    let mut mix = vec![0f32; FRAME];
    let mut decoded = vec![0f32; FRAME];
    let mut out = Vec::with_capacity(4096);
    // Audio kept queued ahead of the playback callback: a new frame is mixed when the output
    // ring holds less than this. Adapts to underruns (see `OutputReserve`).
    let reserve_samples = |ms: u32| out_rate as usize * ms as usize / 1000;
    let mut reserve = OutputReserve::new();
    let mut out_low_water = reserve_samples(reserve.ms());
    let mut reserve_check = Instant::now();
    // `out_underrun` only ever grows; these are the totals last seen by the reserve and the log.
    let mut underrun_seen = 0u32;
    let mut underrun_logged = 0u32;
    let mut out_fill = FillMeter::new();
    let mut last_adapt = Instant::now();
    let mut adapt_ticks = 0u32;
    // Losses of senders removed from the table after going silent (so the total counter never goes down).
    let mut lost_retired = 0u32;
    let mut last_level = Instant::now();
    let mut xrun_log = Instant::now();
    let mut loop_meter = LoopMeter::new();
    let mut level_peak = 0f32;
    let mut was_transmitting = false;
    let mut mic_test = MicTest::Off;
    // For the level meter: whether the gate is open during the test recording (even though nothing is sent to the room).
    let mut test_gate = false;
    let mut tone: Vec<f32> = Vec::new();
    let mut tone_pos = 0usize;
    let mut cue: Vec<f32> = Vec::new();
    let mut cue_pos = 0usize;
    let emit_test = |state: MicTestState, transmitted_pct: Option<u8>| {
        let _ = ev.send(Event::MicTest {
            state,
            transmitted_pct,
        });
    };

    while !ctl.stop.load(Ordering::Relaxed) {
        loop_meter.tick();
        // 0) Sound test requests
        if ctl.mic_test_stop.swap(false, Ordering::Relaxed) && !matches!(mic_test, MicTest::Off) {
            mic_test = MicTest::Off;
            test_gate = false;
            emit_test(MicTestState::Idle, None);
        }
        if ctl.mic_test_start.swap(false, Ordering::Relaxed) {
            if !has_input {
                emit_test(MicTestState::Idle, Some(0));
            } else if calib.len() < 75 {
                mic_test = MicTest::Waiting;
                emit_test(MicTestState::Calibrating, None);
            } else {
                mic_test = MicTest::recording();
                emit_test(MicTestState::Recording, None);
            }
        }
        if ctl.test_sound.swap(false, Ordering::Relaxed) {
            tone = test_sound();
            tone_pos = 0;
        }
        if let Some((style, kind)) = decode_cue_request(ctl.cue_request.swap(0, Ordering::Relaxed))
        {
            tracing::debug!(?style, ?kind, "join/leave cue");
            cue = cues::render(style, kind);
            cue_pos = 0;
        }

        // 1) Transmit
        chunk.clear();
        interleaved.clear();
        while in_cons.occupied_len() >= in_ch && interleaved.len() < 1024 * in_ch {
            for _ in 0..in_ch {
                interleaved.extend(in_cons.try_pop());
            }
        }
        if downmix.process(&interleaved, &mut chunk) {
            tracing::info!(used = ?downmix.used_channels(), "mic channels");
        }
        if !chunk.is_empty() {
            at48.clear();
            if up.process(&chunk, &mut at48).is_err() {
                continue;
            }
            framer.push(&at48);
            while framer.next_frame(&mut frame) {
                let ec = ctl.echo_cancellation.load(Ordering::Relaxed);
                if ec != aec_active {
                    aec_active = ec;
                    // Start learning the echo path afresh rather than from a stale state.
                    aec = EchoCanceller::new();
                    tracing::info!(enabled = ec, "echo cancellation");
                }
                if aec_active {
                    aec.capture(&mut frame);
                }
                let ns = ctl.noise_suppression.load(Ordering::Relaxed);
                if ns != ns_active {
                    // Denoised and raw audio have very different noise floors: re-measure the threshold.
                    ns_active = ns;
                    calib.clear();
                    denoiser = Denoiser::new();
                    agc.set_max_gain_db(agc_max_gain_db(ns, raw_floor.floor_db()));
                    tracing::info!(enabled = ns, "noise suppression");
                }
                let agc_on = ctl.agc.load(Ordering::Relaxed);
                if agc_on != agc_active {
                    agc_active = agc_on;
                    // Start from unity gain when switched on again, not from a stale level.
                    agc.reset();
                    tracing::info!(enabled = agc_on, "agc");
                }
                let bits = ctl.vad_sensitivity.load(Ordering::Relaxed);
                if bits != sensitivity_bits {
                    sensitivity_bits = bits;
                    vad.set_sensitivity_db(f32::from_bits(bits));
                }
                let raw_rms = Vad::rms(&frame);
                let speech_prob = ns_active.then(|| denoiser.process(&mut frame));
                let rms = Vad::rms(&frame);
                level_peak = level_peak.max(rms);
                timestamp = timestamp.wrapping_add(FRAME_SAMPLES);

                if calib.len() < 75 {
                    calib.push(Vad::to_db(rms));
                    if calib.len() == 75 {
                        calib.sort_by(|a, b| a.partial_cmp(b).unwrap());
                        let floor = calib[calib.len() / 2];
                        vad.set_adaptive(floor, 6.0);
                        tracing::info!(floor, threshold = vad.threshold_db(), "VAD calibrated");
                        if matches!(mic_test, MicTest::Waiting) {
                            mic_test = MicTest::recording();
                            emit_test(MicTestState::Recording, None);
                        }
                    }
                    continue;
                }

                let d = vad.process_with_prob(&frame, speech_prob);
                raw_floor.update(raw_rms, d.send || d.active);
                agc.set_max_gain_db(agc_max_gain_db(ns_active, raw_floor.floor_db()));
                // After the VAD (and the meter above), so their thresholds do not follow the gain;
                // before the history, so pre-roll frames and the mic test carry it too.
                if agc_active {
                    agc.process(&mut frame, d.active);
                    agc_spoke |= d.active;
                    if agc_log.elapsed() >= Duration::from_secs(30) {
                        let stats = agc.take_stats();
                        if agc_spoke {
                            tracing::info!(
                                gain_db = agc.gain_db(),
                                max_gain_db = agc.max_gain_db(),
                                raw_floor_db = raw_floor.floor_db(),
                                limited_frames = stats.limited_frames,
                                frames = stats.frames,
                                peak_out = stats.peak_out,
                                "agc"
                            );
                        }
                        agc_log = Instant::now();
                        agc_spoke = false;
                    }
                }
                let ptt = ctl.ptt_mode.load(Ordering::Relaxed);
                if history.len() > PREROLL_FRAMES {
                    history.pop_front();
                }
                history.push_back(frame);
                // Number of frames to send retroactively if voice detection opened the gate.
                let preroll = if ptt {
                    0
                } else {
                    (d.preroll as usize).min(history.len() - 1)
                };
                let hist_end = history.len() - 1; // the last element is this frame

                if let MicTest::Recording { enc, frames } = &mut mic_test {
                    // In push-to-talk mode the test records without the key (the shortcut is not registered outside a room).
                    test_gate = ptt || d.send;
                    // Speech started: fill the last frames that were skipped while the gate was closed from the pre-roll buffer.
                    let n = preroll.min(frames.len());
                    if n > 0 {
                        let start = frames.len() - n;
                        for (slot, f) in frames[start..]
                            .iter_mut()
                            .zip(history.range(hist_end - n..hist_end))
                        {
                            *slot = encode_opus(enc, f);
                        }
                    }
                    let opus = if test_gate {
                        encode_opus(enc, &frame)
                    } else {
                        None
                    };
                    frames.push(opus);
                    if frames.len() >= MIC_TEST_FRAMES {
                        let sent = frames.iter().filter(|f| f.is_some()).count();
                        let pct = (sent * 100 / frames.len()) as u8;
                        mic_test = MicTest::Playing {
                            dec: Decoder::new().expect("decoder"),
                            frames: std::mem::take(frames),
                            pos: 0,
                            pct,
                        };
                        test_gate = false;
                        emit_test(MicTestState::Playing, Some(pct));
                    }
                    // Do not send to the room while recording; afterwards a new talk spurt starts with TALK_START.
                    was_transmitting = false;
                    continue;
                }

                let gate = if ptt {
                    ctl.ptt_pressed.load(Ordering::Relaxed)
                } else {
                    d.send
                };
                let send = gate
                    && !ctl.muted.load(Ordering::Relaxed)
                    && ctl.in_room.load(Ordering::Relaxed);
                let talk_start = send && !was_transmitting;
                was_transmitting = send;
                if !send {
                    continue;
                }
                // If transmission just started because voice detection triggered, the earlier frames go too
                // (not on unmute: there is no need to reach back into speech already under way).
                let preroll = if talk_start && d.talk_start {
                    preroll
                } else {
                    0
                };
                pending_start |= talk_start;
                for (i, f) in history.range(hist_end - preroll..=hist_end).enumerate() {
                    let Ok(opus) = enc.encode(f) else {
                        continue;
                    };
                    if Encoder::is_dtx_packet(opus) {
                        continue;
                    }
                    seq = seq.wrapping_add(1);
                    let p = AudioPacket {
                        sender_id: 0,
                        seq,
                        timestamp: timestamp.wrapping_sub((preroll - i) as u32 * FRAME_SAMPLES),
                        flags: if pending_start { flags::TALK_START } else { 0 },
                        opus,
                    };
                    if p.write_to(&mut pkt_buf).is_ok() {
                        pending_start = false;
                        ctl.sent.fetch_add(1, Ordering::Relaxed);
                        let _ = tx_net.send(Bytes::copy_from_slice(&pkt_buf));
                    }
                }
            }
        }

        // 2) Receive
        while let Ok(bytes) = rx_net.try_recv() {
            let Ok(p) = AudioPacket::parse(&bytes) else {
                continue;
            };
            ctl.received.fetch_add(1, Ordering::Relaxed);
            let r = receivers.entry(p.sender_id).or_insert_with(|| Receiver {
                decoder: Decoder::new().expect("decoder"),
                jitter: JitterBuffer::new(JITTER_TARGET),
                last_packet: Instant::now(),
            });
            // Arrival time feeds the per-sender delay estimate (target depth). It is taken here,
            // not at the socket: the loop's few-ms latency is small against 20 ms frames.
            let now = Instant::now();
            let arrival_ms = now.duration_since(started).as_secs_f64() * 1000.0;
            r.jitter.push_timed(
                p.seq,
                p.timestamp,
                p.flags & flags::TALK_START != 0,
                p.opus,
                arrival_ms,
            );
            r.last_packet = now;
        }

        // 3) Mix
        out_fill.sample(out_prod.occupied_len());
        if reserve_check.elapsed() >= Duration::from_secs(1) {
            let elapsed = reserve_check.elapsed();
            reserve_check = Instant::now();
            let total = out_underrun.load(Ordering::Relaxed);
            let new = total.wrapping_sub(underrun_seen);
            underrun_seen = total;
            // The first moments of a pipeline underrun while the ring fills: not a scheduling issue.
            if started.elapsed() >= Duration::from_secs(2) {
                if let Some(ms) = reserve.update(elapsed, new > 0) {
                    out_low_water = reserve_samples(ms);
                    tracing::info!(reserve_ms = ms, underrun_samples = new, "output reserve");
                }
            }
        }
        if out_prod.occupied_len() < out_low_water {
            {
                let gains = ctl.gains.lock().unwrap();
                for (id, g) in gains.iter() {
                    mixer.set_gain(*id, *g);
                }
            }
            mixer.set_master(if ctl.deafened.load(Ordering::Relaxed) {
                0.0
            } else {
                1.0
            });
            mixer.begin();
            let now_ms = started.elapsed().as_secs_f64() * 1000.0;
            for (id, r) in receivers.iter_mut() {
                let ok = match r.jitter.pop_timed(now_ms) {
                    Playout::Packet(pkt) => r.decoder.decode(Some(&pkt), &mut decoded).is_ok(),
                    Playout::Lost { next: Some(nxt) } => {
                        r.decoder.decode_fec(&nxt, &mut decoded).is_ok()
                    }
                    Playout::Lost { next: None } => r.decoder.decode(None, &mut decoded).is_ok(),
                    Playout::Idle => false,
                };
                if ok {
                    mixer.add(*id, &decoded);
                }
            }
            mixer.finish(&mut mix);
            // The sound test is added on top of the mix (audible even when deafened: it is a test).
            let mut test_done = None;
            if let MicTest::Playing {
                dec,
                frames,
                pos,
                pct,
            } = &mut mic_test
            {
                let ok = match &frames[*pos] {
                    Some(p) => dec.decode(Some(p), &mut decoded).is_ok(),
                    None => false,
                };
                if ok {
                    for (m, s) in mix.iter_mut().zip(&decoded) {
                        *m = (*m + s).clamp(-1.0, 1.0);
                    }
                }
                *pos += 1;
                if *pos >= frames.len() {
                    test_done = Some(*pct);
                }
            }
            if let Some(pct) = test_done {
                mic_test = MicTest::Off;
                emit_test(MicTestState::Idle, Some(pct));
            }
            if tone_pos < tone.len() {
                for (m, s) in mix.iter_mut().zip(&tone[tone_pos..tone_pos + FRAME]) {
                    *m = (*m + s).clamp(-1.0, 1.0);
                }
                tone_pos += FRAME;
            }
            if cue_pos < cue.len() {
                for (m, s) in mix.iter_mut().zip(&cue[cue_pos..cue_pos + FRAME]) {
                    *m = (*m + s).clamp(-1.0, 1.0);
                }
                cue_pos += FRAME;
            }
            if aec_active {
                // Delay from here to the echo reaching `capture`: what is queued for the device
                // plus both device buffers and about half a frame waiting in the framer.
                let queued_ms = out_prod.occupied_len() * 1000 / out_rate as usize;
                let dev_ms = timing::ms(out_dev.get()) + timing::ms(in_dev.get());
                aec.set_delay_ms(queued_ms as u32 + dev_ms as u32 + 10);
                aec.render(&mix);
                aec_rendered |= mix.iter().any(|&s| s != 0.0);
            }
            out.clear();
            if down.process(&mix, &mut out).is_ok() {
                for &s in &out {
                    let _ = out_prod.try_push(s);
                }
            }
            if out.is_empty() {
                // Nothing reached the output ring (resampler error or still filling): without a
                // pause a raised-priority thread would spin here while the ring stays low.
                std::thread::sleep(Duration::from_millis(2));
            }
            if last_adapt.elapsed() >= Duration::from_secs(5) {
                last_adapt = Instant::now();
                adapt_ticks += 1;
                let mut max_target = 0;
                let mut lost = lost_retired;
                for r in receivers.values_mut() {
                    r.jitter
                        .adapt_timed(started.elapsed().as_secs_f64() * 1000.0);
                    let st = r.jitter.stats();
                    max_target = max_target.max(st.target);
                    lost += st.lost;
                }
                if !receivers.is_empty() {
                    ctl.jitter_target.store(max_target, Ordering::Relaxed);
                }
                ctl.lost.store(lost, Ordering::Relaxed);
                // Per-sender diagnostics (every 30 s, cumulative): whose packets arrive
                // irregularly (buffer target, late/lost/underflow counts). `lost - fec`
                // is the frames filled by PLC alone (consecutive losses). `wait_ms` is the
                // average time played packets spent in the buffer over the last 30 s.
                if adapt_ticks.is_multiple_of(6) {
                    for (id, r) in receivers.iter_mut() {
                        let st = r.jitter.stats();
                        tracing::info!(
                            sender = id,
                            target_ms = st.target * 20,
                            wait_ms = r.jitter.take_wait_ms().map(|w| w.round() as u32),
                            late = st.late,
                            lost = st.lost,
                            fec = st.fec_recovered,
                            underflow = st.underflow,
                            "sender jitter"
                        );
                    }
                }
                receivers.retain(|_, r| {
                    let keep = r.last_packet.elapsed() < Duration::from_secs(60);
                    if !keep {
                        lost_retired += r.jitter.stats().lost;
                    }
                    keep
                });
            }
        } else {
            std::thread::sleep(Duration::from_millis(2));
        }

        if xrun_log.elapsed() >= Duration::from_secs(30) {
            xrun_log = Instant::now();
            let lost_in = in_overrun.swap(0, Ordering::Relaxed);
            let total_out = out_underrun.load(Ordering::Relaxed);
            let lost_out = total_out.wrapping_sub(underrun_logged);
            underrun_logged = total_out;
            if lost_in > 0 || lost_out > 0 {
                tracing::warn!(
                    in_overrun = lost_in,
                    out_underrun = lost_out,
                    "audio dropouts (samples)"
                );
            }
            // Largest gaps in the last 30 s, in ms. Normal: callbacks ~10, loop a few. A loop gap
            // longer than the output reserve (`reserve_ms`) runs the playback dry (underrun) and
            // makes packets look late.
            let (loop_max, loop_stalls) = loop_meter.take();
            tracing::info!(
                loop_max_ms = loop_max.as_millis() as u64,
                loop_stalls,
                capture_max_ms = timing::ms(in_gaps.take_max()).round() as u32,
                playback_max_ms = timing::ms(out_gaps.take_max()).round() as u32,
                "audio timing"
            );
            // Local parts of the mouth-to-ear delay, in ms: the output reserve setting and the
            // ring's measured average fill (decoded audio waiting for the device), and the
            // device buffers on both sides. The jitter buffer's share is `wait_ms` per sender.
            tracing::info!(
                reserve_ms = reserve.ms(),
                out_fill_ms = out_fill.take_ms(out_rate).map(|f| f.round() as u32),
                out_device_ms = out_dev.get().map(|d| d.as_millis() as u32),
                in_device_ms = in_dev.get().map(|d| d.as_millis() as u32),
                "audio latency"
            );
            // Echo cancellation, when something was played: `erl_db` is how much quieter the
            // echo is than what was played (headphones high, speakers low), `erle_db` how much
            // of it the canceller removed, `delay_ms` its estimate of the echo delay.
            if aec_active && std::mem::take(&mut aec_rendered) {
                let st = aec.stats();
                tracing::info!(
                    erl_db = st.erl_db.map(|v| v.round() as i32),
                    erle_db = st.erle_db.map(|v| v.round() as i32),
                    delay_ms = st.delay_ms,
                    "echo"
                );
            }
        }

        // 4) Level event (~100 ms)
        if last_level.elapsed() >= Duration::from_millis(100) {
            last_level = Instant::now();
            // -60 dBFS → 0.0, 0 dBFS → 1.0
            let db = Vad::to_db(level_peak);
            let level = ((db + 60.0) / 60.0).clamp(0.0, 1.0);
            level_peak = 0.0;
            let threshold = ((vad.threshold_db() + 60.0) / 60.0).clamp(0.0, 1.0);
            let _ = ev.send(Event::InputLevel {
                level,
                transmitting: was_transmitting || test_gate,
                threshold,
            });
        }
    }
    if !matches!(mic_test, MicTest::Off) {
        // The pipeline stopped during a test (preview closed, device changed): don't leave the UI waiting.
        emit_test(MicTestState::Idle, None);
    }
    tracing::info!("audio pipeline stopped");
}

// ---------------------------------------------------------------------------
// Engine loop
// ---------------------------------------------------------------------------

struct AudioHandle {
    ctl: Arc<AudioControl>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for AudioHandle {
    fn drop(&mut self) {
        self.ctl.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn start_audio(
    cfg: &EngineConfig,
    ctl: Arc<AudioControl>,
    tx_net: mpsc::UnboundedSender<Bytes>,
    rx_net: std::sync::mpsc::Receiver<Bytes>,
    ev: mpsc::UnboundedSender<Event>,
) -> Result<AudioHandle, String> {
    ctl.stop.store(false, Ordering::Relaxed);
    ctl.stream_error.store(false, Ordering::Relaxed);
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let (inp, outp, c) = (
        cfg.input_device.clone(),
        cfg.output_device.clone(),
        ctl.clone(),
    );
    let thread = std::thread::Builder::new()
        .name("callout-audio-pipeline".into())
        .spawn(move || audio_thread(inp, outp, c, tx_net, rx_net, ev, ready_tx))
        .map_err(|e| e.to_string())?;
    ready_rx
        .recv()
        .map_err(|_| "audio pipeline did not start".to_string())??;
    Ok(AudioHandle {
        ctl,
        thread: Some(thread),
    })
}

/// Local audio pipeline while disconnected (preview): the network channels are dangling, and
/// since `in_room` is off nothing is sent anyway. Emits an error event if it cannot be set up.
fn open_preview(
    cfg: &EngineConfig,
    ctl: &Arc<AudioControl>,
    ev: &mpsc::UnboundedSender<Event>,
) -> Option<AudioHandle> {
    if cfg.no_audio {
        return None;
    }
    let (tx_net, _) = mpsc::unbounded_channel::<Bytes>();
    let (_, rx_net) = std::sync::mpsc::channel::<Bytes>();
    match start_audio(cfg, ctl.clone(), tx_net, rx_net, ev.clone()) {
        Ok(a) => Some(a),
        Err(e) => {
            let (kind, message) = audio_err(e);
            log_error(kind, &message);
            let _ = ev.send(Event::Error { kind, message });
            None
        }
    }
}

/// Writes an [`Event::Error`] to the log too: the UI shows it only for a moment, and without
/// this an uploaded log had no reason for a failed audio start or connect. An invalid invite's
/// detail is left out, since it echoes what the user typed or pasted.
fn log_error(kind: ErrorKind, message: &str) {
    match kind {
        ErrorKind::InvalidInvite => tracing::warn!(?kind, "error shown to the user"),
        // Not a failure: the owner closed the room.
        ErrorKind::RoomClosed => tracing::info!(?kind, detail = message, "error shown to the user"),
        _ => tracing::warn!(?kind, detail = message, "error shown to the user"),
    }
}

/// How long to wait for the server's answer to a log upload; a server without upload support
/// never answers.
const LOG_UPLOAD_TIMEOUT: Duration = Duration::from_secs(20);

async fn upload_log(
    conn: &callout_net::client::Connection,
    app_version: &str,
    log: &[u8],
) -> (LogUploadOutcome, String) {
    use callout_proto::LogUploadReply as R;
    match tokio::time::timeout(
        LOG_UPLOAD_TIMEOUT,
        Client::upload_log(conn, app_version, log),
    )
    .await
    {
        Err(_) => (
            LogUploadOutcome::Unsupported,
            "no answer from the server".into(),
        ),
        Ok(Err(e)) => (LogUploadOutcome::Failed, e.to_string()),
        Ok(Ok(R::Stored)) => (LogUploadOutcome::Stored, String::new()),
        Ok(Ok(R::Disabled)) => (
            LogUploadOutcome::Unsupported,
            "turned off on the server".into(),
        ),
        Ok(Ok(R::RateLimited)) => (LogUploadOutcome::RateLimited, String::new()),
        Ok(Ok(r @ (R::Rejected | R::Failed))) => (LogUploadOutcome::Failed, format!("{r:?}")),
    }
}

async fn run(
    mut cfg: EngineConfig,
    mut cmd_rx: mpsc::UnboundedReceiver<Command>,
    ev: mpsc::UnboundedSender<Event>,
) {
    let emit = |e: Event| {
        if let Event::Error { kind, message } = &e {
            log_error(*kind, message);
        }
        let _ = ev.send(e);
    };
    let ctl = AudioControl::new(
        cfg.push_to_talk,
        cfg.noise_suppression,
        cfg.vad_sensitivity_db,
        cfg.agc,
    );
    ctl.join_sound
        .store(cfg.join_sound.to_u8(), Ordering::Relaxed);
    ctl.echo_cancellation
        .store(cfg.echo_cancellation, Ordering::Relaxed);
    // The UI asks for a preview while on the settings screen; it persists after a disconnect too.
    let mut preview_wanted = false;
    // Set after an involuntary disconnect: retry with backoff until it works or the user cancels.
    let mut reconnect: Option<Reconnect> = None;

    loop {
        // ---------------- Disconnected / waiting to reconnect ----------------
        let mut retry_at = reconnect.as_ref().map(|r| Instant::now() + r.backoff());
        emit(Event::ConnectionState {
            state: if reconnect.is_some() {
                ConnectionState::Reconnecting
            } else {
                ConnectionState::Disconnected
            },
        });
        let mut preview = if preview_wanted {
            open_preview(&cfg, &ctl, &ev)
        } else {
            None
        };
        let (invite, nickname) = loop {
            let cmd = match retry_at {
                Some(at) => tokio::select! {
                    cmd = cmd_rx.recv() => cmd,
                    _ = tokio::time::sleep_until(at.into()) => {
                        let r = reconnect.as_ref().expect("retry without reconnect state");
                        break (r.invite.clone(), r.nickname.clone());
                    }
                },
                None => cmd_rx.recv().await,
            };
            match cmd {
                None => return,
                Some(Command::Connect { invite, nickname }) => {
                    // A connect from the user starts fresh (no room to rejoin).
                    reconnect = None;
                    break (invite, nickname);
                }
                Some(Command::SetInputDevice { name }) => {
                    cfg.input_device = name;
                    if preview.take().is_some() {
                        preview = open_preview(&cfg, &ctl, &ev);
                    }
                }
                Some(Command::SetOutputDevice { name }) => {
                    cfg.output_device = name;
                    if preview.take().is_some() {
                        preview = open_preview(&cfg, &ctl, &ev);
                    }
                }
                Some(Command::SetAudioPreview { enabled }) => {
                    preview_wanted = enabled;
                    if !enabled {
                        preview = None;
                    } else if preview.is_none() {
                        preview = open_preview(&cfg, &ctl, &ev);
                    }
                }
                Some(Command::StartMicTest) => {
                    if preview.is_none() {
                        preview = open_preview(&cfg, &ctl, &ev);
                    }
                    if preview.is_some() {
                        ctl.mic_test_start.store(true, Ordering::Relaxed);
                    }
                }
                Some(Command::StopMicTest) => ctl.mic_test_stop.store(true, Ordering::Relaxed),
                Some(Command::PlayTestSound) => {
                    if preview.is_none() {
                        preview = open_preview(&cfg, &ctl, &ev);
                    }
                    if preview.is_some() {
                        ctl.test_sound.store(true, Ordering::Relaxed);
                    }
                }
                Some(Command::SetPushToTalkMode { enabled }) => {
                    ctl.ptt_mode.store(enabled, Ordering::Relaxed)
                }
                Some(Command::PushToTalk { pressed }) => {
                    ctl.ptt_pressed.store(pressed, Ordering::Relaxed)
                }
                Some(Command::SetMuted { muted }) => ctl.muted.store(muted, Ordering::Relaxed),
                Some(Command::SetNoiseSuppression { enabled }) => {
                    ctl.noise_suppression.store(enabled, Ordering::Relaxed)
                }
                Some(Command::SetVadSensitivity { db }) => {
                    ctl.vad_sensitivity.store(db.to_bits(), Ordering::Relaxed)
                }
                Some(Command::SetAgc { enabled }) => ctl.agc.store(enabled, Ordering::Relaxed),
                Some(Command::SetEchoCancellation { enabled }) => {
                    ctl.echo_cancellation.store(enabled, Ordering::Relaxed)
                }
                Some(Command::SetJoinSound { sound }) => {
                    ctl.join_sound.store(sound.to_u8(), Ordering::Relaxed)
                }
                Some(Command::PreviewJoinSound { sound, leave }) => {
                    let kind = if leave { Cue::Leave } else { Cue::Join };
                    if let Some(r) = cue_request(sound, kind) {
                        if preview.is_none() {
                            preview = open_preview(&cfg, &ctl, &ev);
                        }
                        if preview.is_some() {
                            ctl.cue_request.store(r, Ordering::Relaxed);
                        }
                    }
                }
                Some(Command::SetDeafened { deafened }) => {
                    ctl.deafened.store(deafened, Ordering::Relaxed)
                }
                Some(Command::Disconnect) => {
                    // Stop reconnecting.
                    if reconnect.take().is_some() {
                        retry_at = None;
                        emit(Event::ConnectionState {
                            state: ConnectionState::Disconnected,
                        });
                    }
                }
                Some(Command::UploadLog { .. }) => emit(Event::LogUpload {
                    outcome: LogUploadOutcome::Failed,
                    detail: "not connected".into(),
                }),
                Some(other) => emit(Event::Error {
                    kind: ErrorKind::RequestFailed,
                    message: format!("while disconnected: {other:?}"),
                }),
            }
        };

        // Close the preview before the real audio pipeline starts (same devices, same control).
        drop(preview);

        // ---------------- Connecting ----------------
        if reconnect.is_none() {
            emit(Event::ConnectionState {
                state: ConnectionState::Connecting,
            });
        }
        let invite_link = invite.clone();
        let invite = match Invite::parse(&invite) {
            Ok(i) => i,
            Err(e) => {
                emit(Event::Error {
                    kind: ErrorKind::InvalidInvite,
                    message: format!("invite link: {e}"),
                });
                continue;
            }
        };
        let key = match DeviceKey::load_or_generate(&cfg.data_dir.join("device.key")) {
            Ok(k) => k,
            Err(e) => {
                emit(Event::Error {
                    kind: ErrorKind::DeviceKey,
                    message: format!("device key: {e}"),
                });
                continue;
            }
        };
        // While reconnecting, give up on an attempt after a few seconds: an unreachable server would
        // otherwise hold each attempt for the full QUIC idle timeout (10 s) on top of the backoff.
        let attempt = Client::connect(&invite, &key, &nickname);
        let connected = if reconnect.is_some() {
            match tokio::time::timeout(RECONNECT_ATTEMPT_TIMEOUT, attempt).await {
                Ok(r) => r.map_err(|e| e.to_string()),
                Err(_) => Err("attempt timed out".into()),
            }
        } else {
            attempt.await.map_err(|e| e.to_string())
        };
        let mut client = match connected {
            Ok(c) => c,
            Err(e) => {
                if let Some(r) = reconnect.as_mut() {
                    // Expected while the network or server is down: retry quietly.
                    r.attempt += 1;
                    tracing::warn!(attempt = r.attempt, "reconnect failed: {e}");
                } else {
                    emit(Event::Error {
                        kind: ErrorKind::ConnectFailed,
                        message: format!("could not connect: {e}"),
                    });
                }
                continue;
            }
        };
        let my_id = client.user_id();

        // Audio pipeline
        let (tx_net, mut rx_net_out) = mpsc::unbounded_channel::<Bytes>();
        let (tx_net_in, rx_net_in) = std::sync::mpsc::channel::<Bytes>();
        let mut audio = if cfg.no_audio {
            drop(rx_net_in);
            None
        } else {
            match start_audio(&cfg, ctl.clone(), tx_net.clone(), rx_net_in, ev.clone()) {
                Ok(a) => Some(a),
                Err(e) => {
                    emit(Event::Error {
                        kind: ErrorKind::from_audio_error(&e),
                        message: format!("audio pipeline: {e}"),
                    });
                    client.close();
                    // Not a network problem: retrying would fail the same way.
                    reconnect = None;
                    continue;
                }
            }
        };

        // Network tasks
        let conn = client.connection();
        let send_task = tokio::spawn(async move {
            while let Some(pkt) = rx_net_out.recv().await {
                let _ = conn.send_datagram(pkt);
            }
        });
        let conn = client.connection();
        let (tx_net_in_arc, audio_restart_rx) = {
            // The receive channel changes when the audio pipeline restarts; the Mutex lets it be swapped.
            let shared = Arc::new(Mutex::new(tx_net_in));
            let (restart_tx, restart_rx) =
                mpsc::unbounded_channel::<std::sync::mpsc::Sender<Bytes>>();
            let s2 = shared.clone();
            tokio::spawn(async move {
                let mut rx = restart_rx;
                while let Some(new_tx) = rx.recv().await {
                    *s2.lock().unwrap() = new_tx;
                }
            });
            (shared, restart_tx)
        };
        let shared_in = tx_net_in_arc.clone();
        let recv_task = tokio::spawn(async move {
            while let Ok(bytes) = conn.read_datagram().await {
                let _ = shared_in.lock().unwrap().send(bytes);
            }
        });

        emit(Event::ConnectionState {
            state: ConnectionState::Connected,
        });
        let lobby = client.has_lobby();
        emit(Event::Connected {
            user_id: my_id,
            lobby,
        });
        if let Some(code) = reconnect.take().and_then(|r| r.room) {
            tracing::info!(code, "reconnected; rejoining room");
            let rejoin = if code == LOBBY_CODE {
                if lobby {
                    client.join_lobby().await
                } else {
                    // Reconnected to an older server (downgraded meanwhile): no lobby to go back to.
                    Ok(())
                }
            } else {
                client.join_room(&code).await
            };
            if let Err(e) = rejoin {
                emit(Event::Error {
                    kind: ErrorKind::RequestFailed,
                    message: format!("rejoin room: {e}"),
                });
            }
        }

        let mut room: Option<RoomInfo> = None;
        let mut members: Vec<Member> = Vec::new();
        let mut stats = tokio::time::interval(Duration::from_secs(2));
        let mut stats_ticks = 0u32;
        let mut ping = tokio::time::interval(Duration::from_secs(3));
        // If the audio device disappears (headset unplugged, Bluetooth drop, default device change),
        // rebuild the pipeline automatically; on failure retry with exponential backoff.
        let mut audio_check = tokio::time::interval(Duration::from_secs(1));
        let mut recover_attempts = 0u32;
        let mut next_retry = Instant::now();
        let mut recovering = false;
        let mut last_restore = Instant::now();

        // ---------------- Connected ----------------
        let reason: String = loop {
            tokio::select! {
                cmd = cmd_rx.recv() => {
                    let Some(cmd) = cmd else { break "engine shut down".into() };
                    let r: Result<(), (ErrorKind, String)> = match cmd {
                        Command::Disconnect => break "user disconnected".into(),
                        // The UI may have lost its state (e.g. the webview was reloaded): don't error,
                        // re-emit the current state.
                        Command::Connect { .. } => {
                            emit(Event::ConnectionState { state: ConnectionState::Connected });
                            emit(Event::Connected { user_id: my_id, lobby });
                            emit(Event::RoomUpdated { room: room.clone(), members: members.clone() });
                            Ok(())
                        }
                        Command::CreateRoom { name } => client.create_room(&name).await.map_err(request_err),
                        Command::JoinRoom { code } => client.join_room(&code).await.map_err(request_err),
                        Command::JoinLobby if !lobby => Err((ErrorKind::RoomNotFound, "this server has no lobby".into())),
                        Command::JoinLobby => client.join_lobby().await.map_err(request_err),
                        Command::CloseRoom => client.close_room().await.map_err(request_err),
                        Command::LeaveRoom => {
                            // The server sends no confirmation to the leaver; clear local state right away.
                            let r = client.leave_room().await.map_err(request_err);
                            if room.is_some() {
                                room = None;
                                ctl.in_room.store(false, Ordering::Relaxed);
                                members.clear();
                                emit(Event::RoomUpdated { room: None, members: Vec::new() });
                            }
                            r
                        }
                        Command::SetMuted { muted } => {
                            ctl.muted.store(muted, Ordering::Relaxed);
                            client.control().send(&ClientMsg::SetMuted(muted)).await.map_err(request_err)
                        }
                        Command::SetDeafened { deafened } => {
                            ctl.deafened.store(deafened, Ordering::Relaxed);
                            client.control().send(&ClientMsg::SetDeafened(deafened)).await.map_err(request_err)
                        }
                        Command::SetPushToTalkMode { enabled } => { ctl.ptt_mode.store(enabled, Ordering::Relaxed); Ok(()) }
                        Command::PushToTalk { pressed } => { ctl.ptt_pressed.store(pressed, Ordering::Relaxed); Ok(()) }
                        Command::SetUserVolume { user_id, gain } => {
                            ctl.gains.lock().unwrap().insert(user_id, gain.clamp(0.0, 4.0));
                            Ok(())
                        }
                        Command::SetInputDevice { name } => {
                            cfg.input_device = name;
                            restart_audio(&cfg, &ctl, &tx_net, &audio_restart_rx, &ev, &mut audio).map_err(audio_err)
                        }
                        Command::SetOutputDevice { name } => {
                            cfg.output_device = name;
                            restart_audio(&cfg, &ctl, &tx_net, &audio_restart_rx, &ev, &mut audio).map_err(audio_err)
                        }
                        // While connected the pipeline is already open; just remember what to do after a disconnect.
                        Command::SetAudioPreview { enabled } => { preview_wanted = enabled; Ok(()) }
                        Command::StartMicTest if audio.is_none() => Err((ErrorKind::AudioFailed, "audio pipeline is not running".into())),
                        Command::StartMicTest => { ctl.mic_test_start.store(true, Ordering::Relaxed); Ok(()) }
                        Command::StopMicTest => { ctl.mic_test_stop.store(true, Ordering::Relaxed); Ok(()) }
                        Command::PlayTestSound => { ctl.test_sound.store(true, Ordering::Relaxed); Ok(()) }
                        Command::SetNoiseSuppression { enabled } => { ctl.noise_suppression.store(enabled, Ordering::Relaxed); Ok(()) }
                        Command::SetVadSensitivity { db } => { ctl.vad_sensitivity.store(db.to_bits(), Ordering::Relaxed); Ok(()) }
                        Command::SetAgc { enabled } => { ctl.agc.store(enabled, Ordering::Relaxed); Ok(()) }
                        Command::SetEchoCancellation { enabled } => { ctl.echo_cancellation.store(enabled, Ordering::Relaxed); Ok(()) }
                        Command::SetJoinSound { sound } => { ctl.join_sound.store(sound.to_u8(), Ordering::Relaxed); Ok(()) }
                        Command::PreviewJoinSound { sound, leave } => {
                            if let Some(r) = cue_request(sound, if leave { Cue::Leave } else { Cue::Join }) {
                                ctl.cue_request.store(r, Ordering::Relaxed);
                            }
                            Ok(())
                        }
                        Command::UploadLog { app_version, log } => {
                            // In a task of its own: the upload may take a while (and an older server
                            // never answers), the control loop must go on.
                            let conn = client.connection();
                            let ev = ev.clone();
                            tokio::spawn(async move {
                                let (outcome, detail) = upload_log(&conn, &app_version, log.as_bytes()).await;
                                tracing::info!(?outcome, detail, bytes = log.len(), "log upload");
                                let _ = ev.send(Event::LogUpload { outcome, detail });
                            });
                            Ok(())
                        }
                    };
                    if let Err((kind, message)) = r {
                        emit(Event::Error { kind, message });
                    }
                }
                msg = client.control().recv() => {
                    let msg = match msg {
                        Ok(m) => m,
                        // Report QUIC's actual reason instead of "connection lost" (timeout, reset…).
                        Err(e) => match client.connection().close_reason() {
                            Some(cause) => break format!("connection lost: {cause}"),
                            None => break format!("connection lost: {e}"),
                        },
                    };
                    match msg {
                        ServerMsg::RoomState { room: r, members: m } => {
                            if room.is_none() {
                                // Just joined (or rejoined after a reconnect): the server starts every
                                // member unmuted, so restate ours.
                                if ctl.muted.load(Ordering::Relaxed) {
                                    let _ = client.control().send(&ClientMsg::SetMuted(true)).await;
                                }
                                if ctl.deafened.load(Ordering::Relaxed) {
                                    let _ = client.control().send(&ClientMsg::SetDeafened(true)).await;
                                }
                                play_room_cue(&ctl, Cue::Join);
                            }
                            room = Some(r);
                            ctl.in_room.store(true, Ordering::Relaxed);
                            members = m;
                            emit(Event::RoomUpdated { room: room.clone(), members: members.clone() });
                        }
                        ServerMsg::MemberJoined(m) => {
                            let known = members.iter().any(|x| x.user_id == m.user_id);
                            if !known && m.user_id != my_id && room.is_some() {
                                play_room_cue(&ctl, Cue::Join);
                            }
                            members.retain(|x| x.user_id != m.user_id);
                            members.push(m);
                            emit(Event::RoomUpdated { room: room.clone(), members: members.clone() });
                        }
                        ServerMsg::MemberLeft(id) => {
                            if id != my_id && members.iter().any(|x| x.user_id == id) {
                                play_room_cue(&ctl, Cue::Leave);
                            }
                            members.retain(|x| x.user_id != id);
                            emit(Event::RoomUpdated { room: room.clone(), members: members.clone() });
                        }
                        ServerMsg::MemberUpdated { user_id, muted, deafened } => {
                            if let Some(m) = members.iter_mut().find(|x| x.user_id == user_id) {
                                m.muted = muted;
                                m.deafened = deafened;
                            }
                            emit(Event::RoomUpdated { room: room.clone(), members: members.clone() });
                        }
                        ServerMsg::Speaking { user_id, speaking } => emit(Event::SpeakingChanged { user_id, speaking }),
                        ServerMsg::Error { code, message } => {
                            // Leaving a room is not confirmed by the server; errors other than NotInRoom go to the user.
                            emit(Event::Error { kind: ErrorKind::from_server(code), message: format!("{code:?}: {message}") });
                        }
                        ServerMsg::RoomClosed { code } => {
                            if room.as_ref().is_some_and(|r| r.code == code) {
                                room = None;
                                ctl.in_room.store(false, Ordering::Relaxed);
                                members.clear();
                                emit(Event::RoomUpdated { room: None, members: Vec::new() });
                                emit(Event::Error { kind: ErrorKind::RoomClosed, message: format!("room {code} closed by its owner") });
                            }
                        }
                        ServerMsg::Pong(_) | ServerMsg::Welcome { .. } | ServerMsg::Authed => {}
                    }
                }
                _ = audio_check.tick() => {
                    if cfg.no_audio {
                        continue;
                    }
                    if !(ctl.stream_error.load(Ordering::Relaxed) || audio.is_none()) {
                        // The backoff resets after 30 s without problems (so a flapping device
                        // is not rebuilt immediately every time, flooding the log).
                        if last_restore.elapsed() > Duration::from_secs(30) {
                            recover_attempts = 0;
                        }
                        continue;
                    }
                    if !recovering {
                        recovering = true;
                        emit(Event::Error { kind: ErrorKind::AudioDeviceLost, message: "Audio device lost; reconnecting automatically…".into() });
                    }
                    if Instant::now() < next_retry {
                        continue;
                    }
                    recover_attempts += 1;
                    let wait = Duration::from_secs((1u64 << recover_attempts.min(4)).min(15));
                    let mut res = restart_audio(&cfg, &ctl, &tx_net, &audio_restart_rx, &ev, &mut audio);
                    let mut fallback = false;
                    if res.is_err() && (cfg.input_device.is_some() || cfg.output_device.is_some()) {
                        // The selected device is still missing: try the default devices (the selection stays in settings).
                        let default_cfg = EngineConfig { input_device: None, output_device: None, ..cfg.clone() };
                        res = restart_audio(&default_cfg, &ctl, &tx_net, &audio_restart_rx, &ev, &mut audio);
                        fallback = res.is_ok();
                    }
                    match res {
                        Ok(()) => {
                            tracing::info!(attempts = recover_attempts, fallback, "audio pipeline recovered");
                            recovering = false;
                            last_restore = Instant::now();
                            next_retry = last_restore + wait;
                            emit(Event::AudioRestored { fallback_to_default: fallback });
                        }
                        Err(e) => {
                            next_retry = Instant::now() + wait;
                            tracing::warn!(attempts = recover_attempts, wait_secs = wait.as_secs(), "could not set up audio pipeline: {e}");
                        }
                    }
                }
                _ = ping.tick() => {
                    if client.control().send(&ClientMsg::Ping(0)).await.is_err() {
                        break "ping failed".into();
                    }
                }
                _ = stats.tick() => {
                    let ev = Event::Stats {
                        rtt_ms: client.rtt().as_millis() as u32,
                        jitter_ms: ctl.jitter_target.load(Ordering::Relaxed) * 20,
                        lost: ctl.lost.load(Ordering::Relaxed),
                        sent: ctl.sent.swap(0, Ordering::Relaxed),
                        received: ctl.received.swap(0, Ordering::Relaxed),
                    };
                    // Session log: every 10 s (every 5th 2 s tick).
                    stats_ticks += 1;
                    if stats_ticks.is_multiple_of(5) {
                        if let Event::Stats { rtt_ms, jitter_ms, lost, sent, received } = &ev {
                            tracing::info!(rtt_ms, jitter_ms, lost, sent, received, "stats (last 2 s: sent/received)");
                        }
                    }
                    emit(ev);
                }
            }
        };

        tracing::info!(reason, "closing connection");
        let _ = client.control().send(&ClientMsg::LeaveRoom).await;
        ctl.in_room.store(false, Ordering::Relaxed);
        client.close_graceful(Duration::from_millis(500)).await;
        send_task.abort();
        recv_task.abort();
        drop(audio);
        if room.is_some() {
            emit(Event::RoomUpdated {
                room: None,
                members: Vec::new(),
            });
        }
        if reason.starts_with("connection lost") || reason.starts_with("ping") {
            emit(Event::Error {
                kind: ErrorKind::ConnectionLost,
                message: reason.clone(),
            });
            reconnect = Some(Reconnect {
                invite: invite_link,
                nickname,
                room: room.as_ref().map(|r| r.code.clone()),
                attempt: 0,
            });
        }
        if reason == "engine shut down" {
            return;
        }
    }
}

/// Longest a single reconnect attempt may take (a reachable server answers in well under a second).
const RECONNECT_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(4);

/// What to restore after an involuntary disconnect.
struct Reconnect {
    invite: String,
    nickname: String,
    /// Room to rejoin; it is gone if everyone left or the server restarted (the server then
    /// answers RoomNotFound and the user lands in the lobby).
    room: Option<String>,
    attempt: u32,
}

impl Reconnect {
    /// 1, 2, 4, 8, 15, 15, … seconds.
    fn backoff(&self) -> Duration {
        Duration::from_secs((1u64 << self.attempt.min(4)).min(15))
    }
}

/// A command's network/state failure, for [`Event::Error`].
fn request_err(e: impl std::fmt::Display) -> (ErrorKind, String) {
    (ErrorKind::RequestFailed, e.to_string())
}

/// An audio pipeline (re)start failure, for [`Event::Error`].
fn audio_err(e: String) -> (ErrorKind, String) {
    (
        ErrorKind::from_audio_error(&e),
        format!("audio pipeline: {e}"),
    )
}

fn restart_audio(
    cfg: &EngineConfig,
    ctl: &Arc<AudioControl>,
    tx_net: &mpsc::UnboundedSender<Bytes>,
    restart_tx: &mpsc::UnboundedSender<std::sync::mpsc::Sender<Bytes>>,
    ev: &mpsc::UnboundedSender<Event>,
    audio: &mut Option<AudioHandle>,
) -> Result<(), String> {
    if cfg.no_audio {
        return Ok(());
    }
    // Stop the old one (Drop), rebuild with a new channel.
    audio.take();
    let (tx_in, rx_in) = std::sync::mpsc::channel::<Bytes>();
    let _ = restart_tx.send(tx_in);
    *audio = Some(start_audio(
        cfg,
        ctl.clone(),
        tx_net.clone(),
        rx_in,
        ev.clone(),
    )?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cue_requests_round_trip_and_off_plays_nothing() {
        use callout_audio::cues::Style;
        assert_eq!(cue_request(JoinSound::Off, Cue::Join), None);
        assert_eq!(cue_request(JoinSound::Off, Cue::Leave), None);
        for (sound, style) in [
            (JoinSound::Chime, Style::Chime),
            (JoinSound::Pop, Style::Pop),
            (JoinSound::Marimba, Style::Marimba),
            (JoinSound::Beep, Style::Beep),
        ] {
            for cue in [Cue::Join, Cue::Leave] {
                let r = cue_request(sound, cue).expect("a request");
                assert_ne!(r, 0, "0 means no request");
                assert_eq!(decode_cue_request(r), Some((style, cue)));
            }
        }
        assert_eq!(decode_cue_request(0), None);
    }

    #[test]
    fn room_cue_respects_setting_and_deafen() {
        let ctl = AudioControl::new(false, true, 0.0, false);
        play_room_cue(&ctl, Cue::Join);
        assert_eq!(
            decode_cue_request(ctl.cue_request.swap(0, Ordering::Relaxed)),
            Some((callout_audio::cues::Style::Chime, Cue::Join)),
            "default sound"
        );
        ctl.deafened.store(true, Ordering::Relaxed);
        play_room_cue(&ctl, Cue::Leave);
        assert_eq!(
            ctl.cue_request.load(Ordering::Relaxed),
            0,
            "deafened: silent"
        );
        ctl.deafened.store(false, Ordering::Relaxed);
        ctl.join_sound
            .store(JoinSound::Off.to_u8(), Ordering::Relaxed);
        play_room_cue(&ctl, Cue::Leave);
        assert_eq!(ctl.cue_request.load(Ordering::Relaxed), 0, "off: silent");
    }

    #[test]
    fn join_sound_serializes_as_snake_case() {
        assert_eq!(
            serde_json::to_string(&JoinSound::Marimba).unwrap(),
            "\"marimba\""
        );
        let c: Command =
            serde_json::from_str(r#"{"type":"preview_join_sound","sound":"pop","leave":true}"#)
                .unwrap();
        assert_eq!(
            c,
            Command::PreviewJoinSound {
                sound: JoinSound::Pop,
                leave: true
            }
        );
    }

    #[test]
    fn test_sound_is_frame_aligned_and_safe() {
        let s = test_sound();
        assert!(!s.is_empty());
        assert_eq!(s.len() % FRAME, 0, "the mixer reads frame by frame");
        let peak = s.iter().fold(0f32, |m, x| m.max(x.abs()));
        assert!(peak > 0.1 && peak < 0.6, "peak {peak}");
        // Decays to the end: the last frame is nearly silent.
        let tail = s[s.len() - FRAME..]
            .iter()
            .fold(0f32, |m, x| m.max(x.abs()));
        assert!(tail < 0.05, "last frame peak {tail}");
    }
}
