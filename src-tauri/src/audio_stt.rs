use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use chrono::Utc;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, StreamConfig};
use futures_util::{SinkExt, StreamExt};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;

use crate::analytics::SpeechDeliveryTracker;
use crate::mobile_mirror::MobileMirror;
use crate::models::{AppSettings, AudioDeviceItem, AudioDeviceList, DeliveryMetrics};
use crate::storage::StorageManager;

const TARGET_SAMPLE_RATE: u32 = 16_000;
const CHUNK_SAMPLES: usize = 320; // 20ms @ 16kHz -> ultra-low latency streaming
const MAX_TRANSCRIPT_CHARS: usize = 8_000;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SttStatusPayload {
    pub listening: bool,
    pub paused: bool,
    pub mic_label: String,
    pub sys_label: String,
    pub engine: String,
    pub error: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptUpdatePayload {
    pub interviewer_text: String,
    pub candidate_text: String,
    pub current_turn: String,
    pub is_final: bool,
    pub source: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioLevelPayload {
    pub mic_db: f64,
    pub sys_db: f64,
    pub mic_rms: f32,
    pub sys_rms: f32,
    pub interviewer_speaking: bool,
}

pub fn list_audio_devices() -> AudioDeviceList {
    let host = cpal::default_host();
    let default_in = host
        .default_input_device()
        .and_then(|d| d.name().ok())
        .unwrap_or_default();
    let default_out = host
        .default_output_device()
        .and_then(|d| d.name().ok())
        .unwrap_or_default();

    let mut mics = vec![AudioDeviceItem {
        id: "default".to_string(),
        label: if default_in.is_empty() {
            "System Default Microphone".to_string()
        } else {
            format!("Default — {}", default_in)
        },
        is_default: true,
    }];

    if let Ok(devs) = host.input_devices() {
        let mut seen = HashSet::new();
        for dev in devs {
            if let Ok(name) = dev.name() {
                if !name.trim().is_empty() && seen.insert(name.clone()) {
                    mics.push(AudioDeviceItem {
                        id: name.clone(),
                        label: name,
                        is_default: false,
                    });
                }
            }
        }
    }

    let mut outputs = vec![AudioDeviceItem {
        id: "desktop".to_string(),
        label: if default_out.is_empty() {
            "System Default Desktop Audio (WASAPI Loopback)".to_string()
        } else {
            format!("Default Desktop Loopback — {}", default_out)
        },
        is_default: true,
    }];

    if let Ok(devs) = host.output_devices() {
        let mut seen = HashSet::new();
        for dev in devs {
            if let Ok(name) = dev.name() {
                if !name.trim().is_empty() && seen.insert(name.clone()) {
                    outputs.push(AudioDeviceItem {
                        id: name.clone(),
                        label: format!("{} (Loopback)", name),
                        is_default: false,
                    });
                }
            }
        }
    }

    AudioDeviceList { mics, outputs }
}

struct LinearResampler {
    in_rate: f64,
    out_rate: f64,
    frac_pos: f64,
    prev_sample: f32,
    has_prev: bool,
    pcm_buf: Vec<u8>,
}

impl LinearResampler {
    fn new(in_rate: u32, out_rate: u32) -> Self {
        Self {
            in_rate: (in_rate.max(8_000)) as f64,
            out_rate: (out_rate.max(8_000)) as f64,
            frac_pos: 0.0,
            prev_sample: 0.0,
            has_prev: false,
            pcm_buf: Vec::with_capacity(CHUNK_SAMPLES * 2),
        }
    }

    fn process_mono(&mut self, samples: &[f32], tx: &mpsc::Sender<Vec<u8>>) {
        if samples.is_empty() {
            return;
        }
        let step = self.in_rate / self.out_rate;

        if (self.in_rate - self.out_rate).abs() < 1.0 {
            for &s in samples {
                self.push_i16(s, tx);
            }
            return;
        }

        if !self.has_prev {
            self.prev_sample = samples[0];
            self.has_prev = true;
        }

        let len = samples.len();
        let mut idx = self.frac_pos;
        while (idx as usize) < len {
            let i0 = idx.floor() as isize;
            let frac = (idx - idx.floor()) as f32;
            let s0 = if i0 < 0 {
                self.prev_sample
            } else {
                samples[i0 as usize]
            };
            let s1 = samples[((i0 + 1).max(0) as usize).min(len - 1)];
            let interp = s0 + (s1 - s0) * frac;
            self.push_i16(interp, tx);
            idx += step;
        }
        self.frac_pos = idx - (len as f64);
        self.prev_sample = *samples.last().unwrap_or(&0.0);
    }

    #[inline]
    fn push_i16(&mut self, sample: f32, tx: &mpsc::Sender<Vec<u8>>) {
        let clamped = sample.clamp(-1.0, 1.0);
        let q = if clamped < 0.0 {
            (clamped * 32768.0) as i16
        } else {
            (clamped * 32767.0) as i16
        };
        self.pcm_buf.extend_from_slice(&q.to_le_bytes());
        if self.pcm_buf.len() >= CHUNK_SAMPLES * 2 {
            let chunk = std::mem::replace(&mut self.pcm_buf, Vec::with_capacity(CHUNK_SAMPLES * 2));
            let _ = tx.try_send(chunk);
        }
    }
}

fn downmix_and_rms<T, F>(data: &[T], channels: usize, to_f32: F, out: &mut Vec<f32>) -> f32
where
    F: Fn(&T) -> f32,
{
    let ch = channels.max(1);
    let frames = data.len() / ch;
    out.clear();
    out.reserve(frames);
    let mut sum_sq = 0.0f64;
    for frame in data.chunks_exact(ch) {
        let mut acc = 0.0f32;
        for s in frame {
            acc += to_f32(s);
        }
        let mono = acc / (ch as f32);
        sum_sq += (mono as f64) * (mono as f64);
        out.push(mono);
    }
    if frames == 0 {
        0.0
    } else {
        (sum_sq / (frames as f64)).sqrt() as f32
    }
}

fn rms_to_db(rms: f32) -> f64 {
    if rms <= 1e-6 {
        -100.0
    } else {
        (20.0 * (rms as f64).log10()).max(-100.0)
    }
}

fn build_typed_input_stream<T, F>(
    device: &cpal::Device,
    config: &StreamConfig,
    channels: usize,
    resampler: Arc<Mutex<LinearResampler>>,
    tx: mpsc::Sender<Vec<u8>>,
    rms_bits: Arc<AtomicU32>,
    cb_ms: Arc<AtomicU64>,
    paused: Arc<AtomicBool>,
    apply_paused: bool,
    broken: Arc<AtomicBool>,
    to_f32: F,
) -> Result<cpal::Stream, String>
where
    T: cpal::SizedSample,
    F: Fn(&T) -> f32 + Send + 'static,
{
    let mut mono_buf = Vec::with_capacity(2048);
    let broken_err = Arc::clone(&broken);
    device
        .build_input_stream(
            config,
            move |data: &[T], _| {
                cb_ms.store(now_ms(), Ordering::Relaxed);
                if apply_paused && paused.load(Ordering::Relaxed) {
                    rms_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
                    return;
                }
                let rms = downmix_and_rms(data, channels, &to_f32, &mut mono_buf);
                rms_bits.store(rms.to_bits(), Ordering::Relaxed);
                if let Ok(mut rs) = resampler.lock() {
                    rs.process_mono(&mono_buf, &tx);
                }
            },
            move |err| {
                eprintln!("[Audio cpal] Stream error: {}", err);
                broken_err.store(true, Ordering::Relaxed);
            },
            None,
        )
        .map_err(|e| format!("Failed building audio stream: {}", e))
}

#[allow(clippy::too_many_arguments)]
fn build_cpal_capture_stream(
    device: &cpal::Device,
    config: &StreamConfig,
    format: SampleFormat,
    resampler_rate: u32,
    tx: mpsc::Sender<Vec<u8>>,
    rms_bits: Arc<AtomicU32>,
    cb_ms: Arc<AtomicU64>,
    paused: Arc<AtomicBool>,
    apply_paused: bool,
    broken: Arc<AtomicBool>,
) -> Result<cpal::Stream, String> {
    let channels = config.channels as usize;
    let resampler = Arc::new(Mutex::new(LinearResampler::new(resampler_rate, TARGET_SAMPLE_RATE)));

    let stream = match format {
        SampleFormat::F32 => build_typed_input_stream::<f32, _>(
            device, config, channels, resampler, tx, rms_bits, cb_ms, paused, apply_paused, broken,
            |&s| s,
        )?,
        SampleFormat::F64 => build_typed_input_stream::<f64, _>(
            device, config, channels, resampler, tx, rms_bits, cb_ms, paused, apply_paused, broken,
            |&s| s as f32,
        )?,
        SampleFormat::I16 => build_typed_input_stream::<i16, _>(
            device, config, channels, resampler, tx, rms_bits, cb_ms, paused, apply_paused, broken,
            |&s| (s as f32) / 32768.0,
        )?,
        SampleFormat::I32 => build_typed_input_stream::<i32, _>(
            device, config, channels, resampler, tx, rms_bits, cb_ms, paused, apply_paused, broken,
            |&s| ((s as f64) / 2_147_483_648.0) as f32,
        )?,
        SampleFormat::U16 => build_typed_input_stream::<u16, _>(
            device, config, channels, resampler, tx, rms_bits, cb_ms, paused, apply_paused, broken,
            |&s| ((s as f32) - 32768.0) / 32768.0,
        )?,
        other => {
            return Err(format!("Unsupported sample format: {:?}", other));
        }
    };

    stream
        .play()
        .map_err(|e| format!("Failed starting audio stream: {}", e))?;
    Ok(stream)
}

#[derive(Default)]
struct TranscriptBuffer {
    interviewer_final: String,
    interviewer_interim: String,
    interviewer_turn: String,
    interviewer_turn_finalized: bool,
    candidate_final: String,
    candidate_interim: String,
    pending_question: Option<String>,
    last_dispatched_q: String,
    last_dispatched_ms: u64,
    last_text_activity_ms: u64,
}

impl TranscriptBuffer {
    fn full_interviewer(&self) -> String {
        join_clean(&self.interviewer_final, &self.interviewer_interim)
    }

    fn full_candidate(&self) -> String {
        join_clean(&self.candidate_final, &self.candidate_interim)
    }

    fn current_turn_text(&self) -> String {
        join_clean(&self.interviewer_turn, &self.interviewer_interim)
    }
}

fn join_clean(a: &str, b: &str) -> String {
    let a = a.trim();
    let b = b.trim();
    if a.is_empty() {
        b.to_string()
    } else if b.is_empty() {
        a.to_string()
    } else {
        format!("{} {}", a, b)
    }
}

fn append_capped(prev: &mut String, add: &str) {
    let clean = add.trim();
    if clean.is_empty() {
        return;
    }
    let merged = merge_overlapping_phrases(prev, clean);
    *prev = if merged.chars().count() > MAX_TRANSCRIPT_CHARS {
        let skip = merged.chars().count() - MAX_TRANSCRIPT_CHARS;
        merged.chars().skip(skip).collect()
    } else {
        merged
    };
}

/// Merges overlapping boundary words between successive transcript chunks
/// so streaming chunk boundaries never duplicate trailing/leading phrases.
pub fn merge_overlapping_phrases(existing: &str, incoming: &str) -> String {
    let prev = existing.trim();
    let next = incoming.trim();
    if prev.is_empty() {
        return next.to_string();
    }
    if next.is_empty() {
        return prev.to_string();
    }
    let prev_words: Vec<&str> = prev.split_whitespace().collect();
    let next_words: Vec<&str> = next.split_whitespace().collect();
    let max_overlap = prev_words.len().min(next_words.len()).min(8);

    let norm = |w: &str| -> String {
        w.chars()
            .filter(|c| c.is_alphanumeric())
            .collect::<String>()
            .to_lowercase()
    };

    for k in (1..=max_overlap).rev() {
        let tail = &prev_words[prev_words.len() - k..];
        let head = &next_words[..k];
        if tail.iter().zip(head.iter()).all(|(a, b)| norm(a) == norm(b) && !norm(a).is_empty()) {
            let rest = next_words[k..].join(" ");
            return if rest.is_empty() {
                prev.to_string()
            } else {
                format!("{} {}", prev, rest)
            };
        }
    }
    format!("{} {}", prev, next)
}

/// Cleans verbal fillers, stutters, and duplicate adjacent words before sending to AI.
pub fn clean_question_for_ai(raw: &str) -> String {
    let fillers: HashSet<&'static str> = [
        "um", "uh", "ah", "er", "erm", "hmm", "hm", "uhh", "umm", "you know",
    ]
    .into_iter()
    .collect();

    let mut out: Vec<String> = Vec::new();
    let mut prev_norm = String::new();
    for tok in raw.split_whitespace() {
        let stripped = tok
            .trim_matches(|c: char| !c.is_alphanumeric())
            .to_lowercase();
        if stripped.is_empty() {
            continue;
        }
        if fillers.contains(stripped.as_str()) {
            continue;
        }
        if stripped == prev_norm && stripped.len() > 1 {
            continue;
        }
        prev_norm = stripped;
        out.push(tok.to_string());
    }
    out.join(" ").trim().to_string()
}

pub fn is_valid_question(text: &str) -> bool {
    let clean = text.trim();
    if clean.len() < 4 {
        return false;
    }
    let lower = clean.to_lowercase();
    let trivial: HashSet<&'static str> = [
        "hello", "hi", "hey", "okay", "ok", "yeah", "yes", "no", "right",
        "sure", "alright", "thanks", "thank you", "good morning", "good evening",
        "can you hear me", "uh huh", "mm hmm",
    ]
    .into_iter()
    .collect();
    if trivial.contains(lower.trim_end_matches(|c: char| !c.is_alphanumeric())) {
        return false;
    }
    let words: Vec<&str> = lower.split_whitespace().collect();
    if words.iter().all(|w| trivial.contains(w.trim_matches(|c: char| !c.is_alphanumeric()))) {
        return false;
    }
    words.len() >= 2 || clean.contains('?')
}

fn now_ms() -> u64 {
    Utc::now().timestamp_millis().max(0) as u64
}

pub struct AudioSttEngine {
    listening: AtomicBool,
    paused: Arc<AtomicBool>,
    mic_rms_bits: Arc<AtomicU32>,
    sys_rms_bits: Arc<AtomicU32>,
    last_mic_cb_ms: Arc<AtomicU64>,
    last_sys_cb_ms: Arc<AtomicU64>,
    last_loud_ms: Arc<AtomicU64>,
    interviewer_speaking: Arc<AtomicBool>,
    long_q_mode: AtomicBool,
    mock_mode: Arc<AtomicBool>,
    track_delivery_live: Arc<AtomicBool>,
    speech_tracker: Mutex<Option<Arc<Mutex<SpeechDeliveryTracker>>>>,
    transcripts: Arc<Mutex<TranscriptBuffer>>,
    stop_tx: Mutex<Option<watch::Sender<bool>>>,
    audio_cmd_tx: Mutex<Option<std::sync::mpsc::Sender<AudioThreadCmd>>>,
    on_auto_ask: Mutex<Option<Arc<dyn Fn(String, bool) + Send + Sync>>>,
    active_mic_label: Mutex<String>,
    active_sys_label: Mutex<String>,
}

enum AudioThreadCmd {
    Stop,
}

pub(crate) fn ensure_tls_crypto_provider() {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
}

pub(crate) fn select_capture_channels(practice_mode: bool) -> (bool, bool) {
    if practice_mode {
        (true, false) // Practice Mode: Microphone ONLY
    } else {
        (false, true) // Real Interview Mode: System Audio Loopback ONLY (headset or speaker)
    }
}

pub(crate) fn resolve_stt_api_key(settings: &AppSettings, is_gemini_stt: bool) -> String {
    if is_gemini_stt {
        if !settings.gemini_stt_api_key.trim().is_empty() {
            return settings.gemini_stt_api_key.trim().to_string();
        }
        for k_name in ["gemini2", "gemini"] {
            if let Some(k) = settings.api_keys.get(k_name).filter(|k| !k.trim().is_empty()) {
                return k.trim().to_string();
            }
        }
        let prov = settings.provider.trim().to_lowercase();
        if prov.starts_with("gemini") && !settings.api_key.trim().is_empty() {
            return settings.api_key.trim().to_string();
        }
        String::new()
    } else if !settings.deepgram_api_key.trim().is_empty() {
        settings.deepgram_api_key.trim().to_string()
    } else {
        settings
            .api_keys
            .get("deepgram")
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    }
}

impl AudioSttEngine {
    pub fn new() -> Self {
        Self {
            listening: AtomicBool::new(false),
            paused: Arc::new(AtomicBool::new(false)),
            mic_rms_bits: Arc::new(AtomicU32::new(0.0f32.to_bits())),
            sys_rms_bits: Arc::new(AtomicU32::new(0.0f32.to_bits())),
            last_mic_cb_ms: Arc::new(AtomicU64::new(0)),
            last_sys_cb_ms: Arc::new(AtomicU64::new(0)),
            last_loud_ms: Arc::new(AtomicU64::new(0)),
            interviewer_speaking: Arc::new(AtomicBool::new(false)),
            long_q_mode: AtomicBool::new(false),
            mock_mode: Arc::new(AtomicBool::new(false)),
            track_delivery_live: Arc::new(AtomicBool::new(false)),
            speech_tracker: Mutex::new(None),
            transcripts: Arc::new(Mutex::new(TranscriptBuffer::default())),
            stop_tx: Mutex::new(None),
            audio_cmd_tx: Mutex::new(None),
            on_auto_ask: Mutex::new(None),
            active_mic_label: Mutex::new(String::new()),
            active_sys_label: Mutex::new(String::new()),
        }
    }

    pub fn is_listening(&self) -> bool {
        self.listening.load(Ordering::Relaxed)
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    pub fn toggle_mic_pause(&self, app: &AppHandle, storage: &StorageManager) -> bool {
        let next = !self.paused.load(Ordering::Relaxed);
        self.paused.store(next, Ordering::Relaxed);
        self.emit_status(app, storage, "");
        next
    }

    pub fn set_long_q_mode(&self, enabled: bool) {
        self.long_q_mode.store(enabled, Ordering::Relaxed);
    }

    pub fn get_interviewer_text(&self) -> String {
        self.transcripts
            .lock()
            .map(|t| t.full_interviewer())
            .unwrap_or_default()
    }

    pub fn get_current_turn_question(&self) -> String {
        self.transcripts
            .lock()
            .map(|t| clean_question_for_ai(&t.current_turn_text()))
            .unwrap_or_default()
    }

    pub fn get_pending_question(&self) -> Option<String> {
        self.transcripts
            .lock()
            .ok()
            .and_then(|t| t.pending_question.clone())
    }

    pub fn ensure_pending_for_staged(&self, app: &AppHandle, mobile: &MobileMirror) -> String {
        let q = {
            let Ok(mut t) = self.transcripts.lock() else {
                return String::new();
            };
            if let Some(existing) = &t.pending_question {
                existing.clone()
            } else {
                let initial = clean_question_for_ai(&t.current_turn_text());
                t.pending_question = Some(initial.clone());
                initial
            }
        };
        let _ = app.emit("pending-question", json!({ "question": q }));
        mobile.on_pending_question(&q);
        q
    }

    pub fn clear_turn_and_pending(&self, app: &AppHandle, mobile: &MobileMirror) {
        if let Ok(mut t) = self.transcripts.lock() {
            t.pending_question = None;
            t.interviewer_turn.clear();
            t.interviewer_interim.clear();
            t.interviewer_turn_finalized = false;
        }
        let _ = app.emit("pending-cleared", json!({}));
        mobile.on_pending_cleared();
    }

    pub fn consume_pending_or_turn(&self, app: &AppHandle, mobile: &MobileMirror) -> Option<String> {
        let picked = {
            let Ok(mut t) = self.transcripts.lock() else {
                return None;
            };
            if let Some(p) = t.pending_question.take() {
                t.interviewer_turn.clear();
                t.interviewer_interim.clear();
                t.interviewer_turn_finalized = false;
                t.last_dispatched_q = p.clone();
                t.last_dispatched_ms = now_ms();
                Some(p)
            } else {
                let turn = clean_question_for_ai(&t.current_turn_text());
                if !turn.is_empty() {
                    t.interviewer_turn.clear();
                    t.interviewer_interim.clear();
                    t.interviewer_turn_finalized = false;
                    t.last_dispatched_q = turn.clone();
                    t.last_dispatched_ms = now_ms();
                    Some(turn)
                } else {
                    None
                }
            }
        };
        if picked.is_some() {
            let _ = app.emit("pending-cleared", json!({}));
            mobile.on_pending_cleared();
        }
        picked
    }

    pub fn reject_pending(&self, app: &AppHandle, mobile: &MobileMirror) {
        let rejected = {
            let Ok(mut t) = self.transcripts.lock() else {
                return;
            };
            let q = t
                .pending_question
                .take()
                .unwrap_or_else(|| t.current_turn_text());
            t.interviewer_turn.clear();
            t.interviewer_interim.clear();
            t.interviewer_turn_finalized = false;
            q
        };
        let _ = app.emit("pending-rejected", json!({ "question": rejected }));
        mobile.on_pending_rejected(&rejected);
    }

    pub fn clear_transcripts(&self, app: &AppHandle, mobile: &MobileMirror) {
        if let Ok(mut t) = self.transcripts.lock() {
            *t = TranscriptBuffer::default();
        }
        let _ = app.emit(
            "transcript-update",
            TranscriptUpdatePayload {
                interviewer_text: String::new(),
                candidate_text: String::new(),
                current_turn: String::new(),
                is_final: true,
                source: "clear".to_string(),
            },
        );
        let _ = app.emit("pending-cleared", json!({}));
        mobile.on_interviewer_interim("");
        mobile.on_pending_cleared();
    }

    pub fn set_auto_ask_handler<F>(&self, handler: F)
    where
        F: Fn(String, bool) + Send + Sync + 'static,
    {
        if let Ok(mut slot) = self.on_auto_ask.lock() {
            *slot = Some(Arc::new(handler));
        }
    }

    pub fn attach_speech_tracker(&self, tracker: Arc<Mutex<SpeechDeliveryTracker>>) {
        if let Ok(mut slot) = self.speech_tracker.lock() {
            *slot = Some(tracker);
        }
    }

    pub fn set_real_delivery_tracking(&self, enabled: bool) {
        self.track_delivery_live.store(enabled, Ordering::Relaxed);
    }

    pub fn is_mock_mode(&self) -> bool {
        self.mock_mode.load(Ordering::Relaxed)
    }

    pub fn start_mock_listening(
        self: &Arc<Self>,
        app: AppHandle,
        storage: Arc<StorageManager>,
        mobile: Arc<MobileMirror>,
    ) -> Result<(), String> {
        self.start_listening_inner(app, storage, mobile, true)
    }

    pub fn stop_mock_listening(
        &self,
        app: &AppHandle,
        storage: &StorageManager,
        mobile: &MobileMirror,
    ) -> (String, DeliveryMetrics) {
        self.mock_mode.store(false, Ordering::Relaxed);
        self.stop_listening(app, storage, mobile);
        let now = now_ms();
        if let Ok(slot) = self.speech_tracker.lock() {
            if let Some(tr) = slot.as_ref() {
                if let Ok(mut g) = tr.lock() {
                    return g.stop(now);
                }
            }
        }
        (String::new(), DeliveryMetrics::default())
    }

    pub fn flush_real_delivery_snapshot(&self) -> Option<(String, DeliveryMetrics)> {
        let now = now_ms();
        let slot = self.speech_tracker.lock().ok()?;
        let tr = slot.as_ref()?;
        let mut g = tr.lock().ok()?;
        if !g.is_active() {
            return None;
        }
        let res = g.stop(now);
        if res.0.trim().is_empty() && res.1.word_count == 0 {
            None
        } else {
            Some(res)
        }
    }

    fn emit_status(&self, app: &AppHandle, storage: &StorageManager, err: &str) {
        let settings = storage.get_settings();
        let mic_label = self
            .active_mic_label
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default();
        let sys_label = self
            .active_sys_label
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default();
        let payload = SttStatusPayload {
            listening: self.listening.load(Ordering::Relaxed),
            paused: self.paused.load(Ordering::Relaxed),
            mic_label,
            sys_label,
            engine: settings.stt_engine,
            error: err.to_string(),
        };
        let _ = app.emit("stt-status", payload);
    }

    pub fn stop_listening(&self, app: &AppHandle, storage: &StorageManager, mobile: &MobileMirror) {
        self.listening.store(false, Ordering::Relaxed);
        self.paused.store(false, Ordering::Relaxed);
        self.mock_mode.store(false, Ordering::Relaxed);
        self.interviewer_speaking.store(false, Ordering::Relaxed);
        if let Ok(mut tx_opt) = self.stop_tx.lock() {
            if let Some(tx) = tx_opt.take() {
                let _ = tx.send(true);
            }
        }
        if let Ok(mut cmd_opt) = self.audio_cmd_tx.lock() {
            if let Some(tx) = cmd_opt.take() {
                let _ = tx.send(AudioThreadCmd::Stop);
            }
        }
        mobile.update_state_patch(json!({ "micListening": false }));
        self.emit_status(app, storage, "");
    }

    pub fn start_listening(
        self: &Arc<Self>,
        app: AppHandle,
        storage: Arc<StorageManager>,
        mobile: Arc<MobileMirror>,
    ) -> Result<(), String> {
        self.start_listening_inner(app, storage, mobile, false)
    }

    fn start_listening_inner(
        self: &Arc<Self>,
        app: AppHandle,
        storage: Arc<StorageManager>,
        mobile: Arc<MobileMirror>,
        mock_mode: bool,
    ) -> Result<(), String> {
        self.stop_listening(&app, &storage, &mobile);
        ensure_tls_crypto_provider();

        let settings = storage.get_settings();
        let engine_id = settings.stt_engine.trim().to_lowercase();
        let is_gemini_stt = engine_id.contains("gemini");

        let api_key = resolve_stt_api_key(&settings, is_gemini_stt);
        let has_cloud_session = !settings.auth_portal_url.trim().is_empty()
            && !settings.auth_session_token.trim().is_empty();

        if api_key.is_empty() && !has_cloud_session {
            let msg = if is_gemini_stt {
                "Missing Gemini Live STT API key. Sign in to Talently AI or add your Gemini key in AI Models & STT settings."
            } else {
                "Missing Deepgram API key. Sign in to Talently AI or add your Deepgram key in AI Models & STT settings."
            };
            self.emit_status(&app, &storage, msg);
            return Err(msg.to_string());
        }

        let (stop_tx, stop_rx) = watch::channel(false);
        if let Ok(mut slot) = self.stop_tx.lock() {
            *slot = Some(stop_tx);
        }

        let (mic_tx, mic_rx) = mpsc::channel::<Vec<u8>>(96);
        let (sys_tx, sys_rx) = mpsc::channel::<Vec<u8>>(96);
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<AudioThreadCmd>();
        if let Ok(mut slot) = self.audio_cmd_tx.lock() {
            *slot = Some(cmd_tx);
        }

        let practice_mode = settings.practice_mode;
        let track_del = !mock_mode && !practice_mode && self.track_delivery_live.load(Ordering::Relaxed);
        let (capture_mic, capture_sys) = if mock_mode {
            (true, false)
        } else if track_del {
            (true, true)
        } else {
            select_capture_channels(practice_mode)
        };
        if mock_mode || track_del {
            let now = now_ms();
            if let Ok(slot) = self.speech_tracker.lock() {
                if let Some(tr) = slot.as_ref() {
                    if let Ok(mut g) = tr.lock() {
                        g.start(now);
                    }
                }
            }
            if mock_mode {
                if let Ok(mut t) = self.transcripts.lock() {
                    t.candidate_final.clear();
                    t.candidate_interim.clear();
                }
            }
        }
        self.mock_mode.store(mock_mode, Ordering::Relaxed);
        let selected_mic = settings.selected_mic_device_id.clone();
        let selected_sys = settings.selected_sys_device_id.clone();
        let mic_rms_bits = self.mic_rms_bits.clone();
        let sys_rms_bits = self.sys_rms_bits.clone();
        let last_mic_cb_ms = self.last_mic_cb_ms.clone();
        let last_sys_cb_ms = self.last_sys_cb_ms.clone();
        mic_rms_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
        sys_rms_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
        last_mic_cb_ms.store(0, Ordering::Relaxed);
        last_sys_cb_ms.store(0, Ordering::Relaxed);
        let paused_flag = Arc::clone(&self.paused);

        let (init_tx, init_rx) = std::sync::mpsc::channel::<Result<(String, String), String>>();

        // Dedicated OS thread owns cpal::Stream handles (!Send on some targets & COM clean)
        // and automatically re-acquires streams on hardware disconnect/sample-rate changes.
        std::thread::Builder::new()
            .name("wasapi-capture-thread".to_string())
            .spawn(move || {
                let host = cpal::default_host();
                let mic_broken = Arc::new(AtomicBool::new(false));
                let sys_broken = Arc::new(AtomicBool::new(false));

                let open_mic = || -> Result<(cpal::Stream, String), String> {
                    let mic_dev = if selected_mic.is_empty() || selected_mic == "default" {
                        host.default_input_device()
                    } else {
                        host.input_devices()
                            .ok()
                            .and_then(|mut it| it.find(|d| d.name().ok().as_deref() == Some(&selected_mic)))
                            .or_else(|| host.default_input_device())
                    };
                    let mic_dev = mic_dev.ok_or_else(|| "No microphone input device found for Practice Mode.".to_string())?;
                    let label = mic_dev.name().unwrap_or_else(|_| "Microphone".to_string());
                    let supported = mic_dev
                        .default_input_config()
                        .map_err(|e| format!("Mic config error: {}", e))?;
                    let format = supported.sample_format();
                    let rate = supported.sample_rate().0;
                    let cfg: StreamConfig = supported.into();
                    let stream = build_cpal_capture_stream(
                        &mic_dev,
                        &cfg,
                        format,
                        rate,
                        mic_tx.clone(),
                        mic_rms_bits.clone(),
                        last_mic_cb_ms.clone(),
                        paused_flag.clone(),
                        true,
                        mic_broken.clone(),
                    )?;
                    Ok((stream, label))
                };

                let open_sys = || -> Result<(cpal::Stream, String), String> {
                    let preferred_out = if selected_sys.is_empty() || selected_sys == "desktop" {
                        None
                    } else {
                        host.output_devices()
                            .ok()
                            .and_then(|mut it| it.find(|d| d.name().ok().as_deref() == Some(&selected_sys)))
                    };
                    let mut candidates: Vec<cpal::Device> = Vec::new();
                    if let Some(d) = preferred_out {
                        candidates.push(d);
                    }
                    if let Some(def) = host.default_output_device() {
                        candidates.push(def);
                    }

                    let mut last_err = "No audio playback output device (headset or speaker) found.".to_string();

                    #[cfg(target_os = "macos")]
                    {
                        // On macOS, CoreAudio loopback requires a virtual input driver (e.g. BlackHole / Loopback);
                        // auto-detect any virtual loopback input matching user selection or installed drivers first.
                        let is_loopback_input = |name: &str| {
                            let l = name.to_lowercase();
                            l.contains("blackhole")
                                || l.contains("loopback")
                                || l.contains("soundflower")
                                || l.contains("background music")
                                || l.contains("vb-cable")
                                || l.contains("existential")
                        };
                        if let Ok(devs) = host.input_devices() {
                            for in_dev in devs {
                                let name = in_dev.name().unwrap_or_default();
                                let matched = (!selected_sys.is_empty() && selected_sys != "desktop" && name == selected_sys)
                                    || is_loopback_input(&name);
                                if !matched {
                                    continue;
                                }
                                if let Ok(supported) = in_dev.default_input_config() {
                                    let format = supported.sample_format();
                                    let rate = supported.sample_rate().0;
                                    let cfg: StreamConfig = supported.into();
                                    if let Ok(stream) = build_cpal_capture_stream(
                                        &in_dev,
                                        &cfg,
                                        format,
                                        rate,
                                        sys_tx.clone(),
                                        sys_rms_bits.clone(),
                                        last_sys_cb_ms.clone(),
                                        paused_flag.clone(),
                                        true,
                                        sys_broken.clone(),
                                    ) {
                                        return Ok((stream, format!("System Loopback — {}", name)));
                                    }
                                }
                            }
                        }
                    }

                    for out_dev in candidates {
                        let dev_name = out_dev
                            .name()
                            .unwrap_or_else(|_| "System Audio Loopback".to_string());
                        let loop_cfg_res = out_dev
                            .default_output_config()
                            .or_else(|_| out_dev.default_input_config());
                        match loop_cfg_res {
                            Ok(supported) => {
                                let format = supported.sample_format();
                                let rate = supported.sample_rate().0;
                                let cfg: StreamConfig = supported.into();
                                match build_cpal_capture_stream(
                                    &out_dev,
                                    &cfg,
                                    format,
                                    rate,
                                    sys_tx.clone(),
                                    sys_rms_bits.clone(),
                                    last_sys_cb_ms.clone(),
                                    paused_flag.clone(),
                                    true,
                                    sys_broken.clone(),
                                ) {
                                    Ok(stream) => {
                                        return Ok((stream, format!("System Audio — {}", dev_name)));
                                    }
                                    Err(err) => {
                                        last_err = format!("System loopback capture error on {}: {}", dev_name, err);
                                    }
                                }
                            }
                            Err(err) => {
                                last_err = format!("System loopback config error on {}: {}", dev_name, err);
                            }
                        }
                    }

                    #[cfg(target_os = "macos")]
                    {
                        // macOS does not support native WASAPI-style output loopback without a virtual driver;
                        // fall back gracefully to the Mac microphone onto the active sys channel so Mac interviews always work.
                        if let Some(mac_in) = host.default_input_device() {
                            let name = mac_in.name().unwrap_or_else(|_| "Mac Microphone".to_string());
                            if let Ok(supported) = mac_in.default_input_config() {
                                let format = supported.sample_format();
                                let rate = supported.sample_rate().0;
                                let cfg: StreamConfig = supported.into();
                                if let Ok(stream) = build_cpal_capture_stream(
                                    &mac_in,
                                    &cfg,
                                    format,
                                    rate,
                                    sys_tx.clone(),
                                    sys_rms_bits.clone(),
                                    last_sys_cb_ms.clone(),
                                    paused_flag.clone(),
                                    true,
                                    sys_broken.clone(),
                                ) {
                                    return Ok((stream, format!("Mac Mic ({} · Install BlackHole 2ch for speaker-only)", name)));
                                }
                            }
                        }
                    }

                    Err(last_err)
                };

                let mut mic_label = "Off (System Audio Only)".to_string();
                let mut mic_stream: Option<cpal::Stream> = None;
                let mut sys_label = if practice_mode {
                    "Off (Practice Mic Only)".to_string()
                } else {
                    "System Audio Unavailable".to_string()
                };
                let mut sys_stream: Option<cpal::Stream> = None;

                if capture_mic {
                    match open_mic() {
                        Ok((stream, label)) => {
                            mic_stream = Some(stream);
                            mic_label = label;
                        }
                        Err(e) => {
                            if !capture_sys {
                                let _ = init_tx.send(Err(e));
                                return;
                            }
                            mic_label = format!("Mic Analytics Skipped ({e})");
                        }
                    }
                }

                if capture_sys {
                    match open_sys() {
                        Ok((stream, label)) => {
                            sys_stream = Some(stream);
                            sys_label = label;
                        }
                        Err(e) => {
                            let _ = init_tx.send(Err(e));
                            return;
                        }
                    }
                }

                let _ = init_tx.send(Ok((mic_label, sys_label)));

                loop {
                    match cmd_rx.recv_timeout(std::time::Duration::from_millis(60)) {
                        Ok(AudioThreadCmd::Stop)
                        | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    }

                    // Transparently recover if Windows audio device changes, sleeps, or resets mid-call
                    if capture_mic && mic_broken.swap(false, Ordering::Relaxed) {
                        drop(mic_stream.take());
                        std::thread::sleep(std::time::Duration::from_millis(300));
                        if let Ok((stream, _)) = open_mic() {
                            mic_stream = Some(stream);
                        } else {
                            mic_broken.store(true, Ordering::Relaxed);
                        }
                    }
                    if capture_sys && sys_broken.swap(false, Ordering::Relaxed) {
                        drop(sys_stream.take());
                        std::thread::sleep(std::time::Duration::from_millis(300));
                        if let Ok((stream, _)) = open_sys() {
                            sys_stream = Some(stream);
                        } else {
                            sys_broken.store(true, Ordering::Relaxed);
                        }
                    }
                }
            })
            .map_err(|e| format!("Failed spawning audio thread: {}", e))?;

        // Pre-connect single active WebSocket STT worker matching mode
        self.listening.store(true, Ordering::Relaxed);
        self.paused.store(false, Ordering::Relaxed);
        self.last_loud_ms.store(now_ms(), Ordering::Relaxed);

        if mock_mode {
            self.spawn_stt_worker(
                app.clone(),
                storage.clone(),
                mobile.clone(),
                "candidate".to_string(),
                engine_id,
                api_key,
                mic_rx,
                stop_rx.clone(),
            );
            drop(sys_rx);
        } else if capture_mic && capture_sys {
            self.spawn_stt_worker(
                app.clone(),
                storage.clone(),
                mobile.clone(),
                "interviewer".to_string(),
                engine_id.clone(),
                api_key.clone(),
                sys_rx,
                stop_rx.clone(),
            );
            self.spawn_stt_worker(
                app.clone(),
                storage.clone(),
                mobile.clone(),
                "candidate".to_string(),
                engine_id,
                api_key,
                mic_rx,
                stop_rx.clone(),
            );
        } else if capture_mic {
            self.spawn_stt_worker(
                app.clone(),
                storage.clone(),
                mobile.clone(),
                "interviewer".to_string(),
                engine_id,
                api_key,
                mic_rx,
                stop_rx.clone(),
            );
            drop(sys_rx);
        } else {
            self.spawn_stt_worker(
                app.clone(),
                storage.clone(),
                mobile.clone(),
                "interviewer".to_string(),
                engine_id,
                api_key,
                sys_rx,
                stop_rx.clone(),
            );
            drop(mic_rx);
        }

        let (mic_label, sys_label) = match init_rx
            .recv_timeout(std::time::Duration::from_secs(3))
            .map_err(|_| "Timed out initializing Windows WASAPI audio capture.".to_string())
            .and_then(|r| r)
        {
            Ok(pair) => pair,
            Err(e) => {
                self.stop_listening(&app, &storage, &mobile);
                self.emit_status(&app, &storage, &e);
                return Err(e);
            }
        };

        if let Ok(mut s) = self.active_mic_label.lock() {
            *s = mic_label;
        }
        if let Ok(mut s) = self.active_sys_label.lock() {
            *s = sys_label;
        }

        mobile.update_state_patch(json!({ "micListening": true }));
        self.emit_status(&app, &storage, "");

        // Spawn acoustic level & auto-send silence trigger task
        self.spawn_meter_and_silence_loop(app, storage, mobile, stop_rx);

        Ok(())
    }

    fn spawn_meter_and_silence_loop(
        self: &Arc<Self>,
        app: AppHandle,
        storage: Arc<StorageManager>,
        mobile: Arc<MobileMirror>,
        mut stop_rx: watch::Receiver<bool>,
    ) {
        let engine = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_millis(30));
            let mut emit_divider = 0u8;
            loop {
                tokio::select! {
                    _ = ticker.tick() => {}
                    _ = stop_rx.changed() => {
                        if *stop_rx.borrow() { break; }
                    }
                }
                if !engine.listening.load(Ordering::Relaxed) {
                    break;
                }

                let settings = storage.get_settings();
                let now = now_ms();
                // Windows WASAPI loopback pauses invoking data callbacks during total silence;
                // decay stale RMS after 150ms without callbacks so meters and silence triggers stay accurate.
                let mic_cb_age = now.saturating_sub(engine.last_mic_cb_ms.load(Ordering::Relaxed));
                let sys_cb_age = now.saturating_sub(engine.last_sys_cb_ms.load(Ordering::Relaxed));
                let mic_rms = if mic_cb_age > 150 {
                    engine.mic_rms_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
                    0.0
                } else {
                    f32::from_bits(engine.mic_rms_bits.load(Ordering::Relaxed))
                };
                let sys_rms = if sys_cb_age > 150 {
                    engine.sys_rms_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
                    0.0
                } else {
                    f32::from_bits(engine.sys_rms_bits.load(Ordering::Relaxed))
                };
                let mic_db = rms_to_db(mic_rms);
                let sys_db = rms_to_db(sys_rms);

                let is_mock = engine.mock_mode.load(Ordering::Relaxed);
                let track_del = !is_mock && !settings.practice_mode && engine.track_delivery_live.load(Ordering::Relaxed);
                let active_db = if settings.practice_mode || is_mock { mic_db } else { sys_db };
                let speaking_now = active_db > settings.silence_threshold_db;
                if speaking_now {
                    engine.last_loud_ms.store(now, Ordering::Relaxed);
                }
                engine
                    .interviewer_speaking
                    .store(speaking_now && !is_mock, Ordering::Relaxed);

                if is_mock || track_del {
                    if let Ok(slot) = engine.speech_tracker.lock() {
                        if let Some(tr) = slot.as_ref() {
                            if let Ok(mut g) = tr.lock() {
                                g.on_audio_tick(now, mic_rms, settings.silence_threshold_db as f32);
                            }
                        }
                    }
                }

                emit_divider = emit_divider.wrapping_add(1);
                if emit_divider % 2 == 0 {
                    let _ = app.emit(
                        "audio-level",
                        AudioLevelPayload {
                            mic_db,
                            sys_db,
                            mic_rms,
                            sys_rms,
                            interviewer_speaking: speaking_now,
                        },
                    );
                }
                if is_mock && emit_divider % 8 == 0 {
                    if let Ok(slot) = engine.speech_tracker.lock() {
                        if let Some(tr) = slot.as_ref() {
                            if let Ok(g) = tr.lock() {
                                let (txt, met) = g.snapshot(now);
                                let _ = app.emit(
                                    "mock-delivery-live",
                                    json!({ "transcript": txt, "metrics": met }),
                                );
                            }
                        }
                    }
                }

                // Evaluate ultra-snappy trigger (server-finalized utterances dispatch regardless of background noise floor)
                if !is_mock && !engine.long_q_mode.load(Ordering::Relaxed) {
                    let turn_finalized = engine
                        .transcripts
                        .lock()
                        .map(|t| t.interviewer_turn_finalized && !t.interviewer_turn.trim().is_empty())
                        .unwrap_or(false);
                    let last_loud = engine.last_loud_ms.load(Ordering::Relaxed);
                    if turn_finalized
                        || (!speaking_now && now.saturating_sub(last_loud) >= settings.silence_delay_ms.max(200))
                    {
                        engine.maybe_dispatch_turn(&app, &storage, &mobile, now);
                    }
                }
            }
        });
    }

    fn maybe_dispatch_turn(
        &self,
        app: &AppHandle,
        storage: &StorageManager,
        mobile: &MobileMirror,
        now: u64,
    ) {
        let settings = storage.get_settings();
        let staged_count = mobile.get_staged_count();
        enum Action {
            AutoAsk(String),
            Pending(String),
            None,
        }

        let action = {
            let Ok(mut t) = self.transcripts.lock() else {
                return;
            };
            let turn_raw = t.current_turn_text();
            if turn_raw.is_empty() {
                return;
            }
            if !t.interviewer_turn_finalized && now.saturating_sub(t.last_text_activity_ms) < 220 {
                return;
            }
            let cleaned = clean_question_for_ai(&turn_raw);
            if !is_valid_question(&cleaned) {
                if !t.interviewer_turn.is_empty() && now.saturating_sub(t.last_text_activity_ms) > 2000 {
                    t.interviewer_turn.clear();
                    t.interviewer_interim.clear();
                    t.interviewer_turn_finalized = false;
                }
                return;
            }
            if cleaned == t.last_dispatched_q && now.saturating_sub(t.last_dispatched_ms) < 5000 {
                t.interviewer_turn.clear();
                t.interviewer_interim.clear();
                t.interviewer_turn_finalized = false;
                return;
            }

            if settings.auto_send && staged_count == 0 {
                t.interviewer_turn.clear();
                t.interviewer_interim.clear();
                t.interviewer_turn_finalized = false;
                t.last_dispatched_q = cleaned.clone();
                t.last_dispatched_ms = now;
                Action::AutoAsk(cleaned)
            } else if t.pending_question.as_deref() != Some(&cleaned) {
                t.pending_question = Some(cleaned.clone());
                t.interviewer_turn_finalized = false;
                Action::Pending(cleaned)
            } else {
                Action::None
            }
        };

        match action {
            Action::AutoAsk(q) => {
                if let Ok(slot) = self.on_auto_ask.lock() {
                    if let Some(cb) = slot.as_ref() {
                        cb(q, false);
                    }
                }
            }
            Action::Pending(q) => {
                let _ = app.emit("pending-question", json!({ "question": q }));
                mobile.on_pending_question(&q);
            }
            Action::None => {}
        }
    }

    pub(crate) fn apply_transcript_chunk_pure(
        &self,
        settings: &AppSettings,
        staged_count: usize,
        role: &str,
        text: &str,
        is_final: bool,
        now: u64,
    ) -> Option<(String, String, String, String, Option<String>, Option<String>)> {
        let trimmed = text.trim();
        if trimmed.is_empty() && !is_final {
            return None;
        }
        let long_q = self.long_q_mode.load(Ordering::Relaxed);
        let Ok(mut t) = self.transcripts.lock() else {
            return None;
        };
        let mut pending_upd: Option<String> = None;
        let mut auto_q: Option<String> = None;
        if role == "interviewer" {
            if !trimmed.is_empty() {
                t.last_text_activity_ms = now;
            }
            if is_final {
                let final_piece = if !trimmed.is_empty() {
                    trimmed.to_string()
                } else {
                    t.interviewer_interim.trim().to_string()
                };
                if !final_piece.is_empty() {
                    append_capped(&mut t.interviewer_final, &final_piece);
                    append_capped(&mut t.interviewer_turn, &final_piece);
                }
                t.interviewer_interim.clear();
                t.interviewer_turn_finalized = !t.interviewer_turn.trim().is_empty();
            } else {
                t.interviewer_interim = trimmed.to_string();
                t.interviewer_turn_finalized = false;
            }

            let cleaned = clean_question_for_ai(&t.current_turn_text());
            if !long_q && (!settings.auto_send || staged_count > 0) {
                // Stream pending question live at exact 0ms speed alongside the header mic strip
                if !cleaned.is_empty()
                    && (cleaned.len() >= 2 || t.pending_question.is_some())
                    && t.pending_question.as_deref() != Some(&cleaned)
                {
                    t.pending_question = Some(cleaned.clone());
                    pending_upd = Some(cleaned);
                }
            } else if !long_q
                && settings.auto_send
                && staged_count == 0
                && t.interviewer_turn_finalized
                && is_valid_question(&cleaned)
            {
                if cleaned != t.last_dispatched_q || now.saturating_sub(t.last_dispatched_ms) >= 5000 {
                    t.interviewer_turn.clear();
                    t.interviewer_interim.clear();
                    t.interviewer_turn_finalized = false;
                    t.last_dispatched_q = cleaned.clone();
                    t.last_dispatched_ms = now;
                    auto_q = Some(cleaned);
                } else {
                    t.interviewer_turn.clear();
                    t.interviewer_interim.clear();
                    t.interviewer_turn_finalized = false;
                }
            }
        } else if is_final {
            let final_piece = if !trimmed.is_empty() {
                trimmed.to_string()
            } else {
                t.candidate_interim.trim().to_string()
            };
            if !final_piece.is_empty() {
                append_capped(&mut t.candidate_final, &final_piece);
            }
            t.candidate_interim.clear();
        } else {
            t.candidate_interim = trimmed.to_string();
        }

        let disp = if auto_q.is_some() {
            String::new()
        } else if role == "interviewer" {
            t.current_turn_text()
        } else if !trimmed.is_empty() {
            trimmed.to_string()
        } else {
            t.candidate_interim.trim().to_string()
        };

        Some((
            t.full_interviewer(),
            t.full_candidate(),
            t.current_turn_text(),
            disp,
            pending_upd,
            auto_q,
        ))
    }

    fn handle_transcript_chunk(
        &self,
        app: &AppHandle,
        storage: &StorageManager,
        mobile: &MobileMirror,
        role: &str,
        text: &str,
        is_final: bool,
    ) {
        let now = now_ms();
        let settings = storage.get_settings();
        let staged_count = mobile.get_staged_count();
        let Some((interviewer_full, candidate_full, current_turn, display_turn, pending_updated, auto_ask_now)) =
            self.apply_transcript_chunk_pure(&settings, staged_count, role, text, is_final, now)
        else {
            return;
        };

        if role == "candidate" {
            let mut snapshot_payload: Option<(String, DeliveryMetrics)> = None;
            if let Ok(slot) = self.speech_tracker.lock() {
                if let Some(tr) = slot.as_ref() {
                    if let Ok(mut g) = tr.lock() {
                        g.push_transcript(text, is_final, now);
                        snapshot_payload = Some(g.snapshot(now));
                    }
                }
            }
            if let Some((txt, met)) = snapshot_payload {
                let _ = app.emit(
                    "mock-delivery-live",
                    json!({ "transcript": txt, "metrics": met }),
                );
            }
            let _ = app.emit(
                "mock-transcript",
                json!({ "text": candidate_full, "currentTurn": display_turn, "isFinal": is_final }),
            );
            return;
        }
        let _ = app.emit(
            "transcript-update",
            TranscriptUpdatePayload {
                interviewer_text: interviewer_full,
                candidate_text: candidate_full,
                current_turn: display_turn,
                is_final,
                source: role.to_string(),
            },
        );
        if role == "interviewer" {
            mobile.on_interviewer_interim(&current_turn);
            if let Some(p) = pending_updated {
                let _ = app.emit("pending-question", json!({ "question": p }));
                mobile.on_pending_question(&p);
            }
            if let Some(q) = auto_ask_now {
                if let Ok(slot) = self.on_auto_ask.lock() {
                    if let Some(cb) = slot.as_ref() {
                        cb(q, false);
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_stt_worker(
        self: &Arc<Self>,
        app: AppHandle,
        storage: Arc<StorageManager>,
        mobile: Arc<MobileMirror>,
        role: String,
        engine_id: String,
        api_key: String,
        mut audio_rx: mpsc::Receiver<Vec<u8>>,
        mut stop_rx: watch::Receiver<bool>,
    ) {
        let engine = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            let is_gemini = engine_id.contains("gemini");
            let mut backoff_secs = 1u64;
            let mut consecutive_unhealthy_failures = 0u32;
            let mut candidate_idx = 0usize;
            let mut use_minimal_setup = false;
            let mut resume_handle: Option<String> = None;

            while engine.listening.load(Ordering::Relaxed) {
                if *stop_rx.borrow() {
                    break;
                }
                flush_stale_audio(&mut audio_rx);

                let s_now = storage.get_settings();
                let stt_key_name = if is_gemini { "gemini" } else { "deepgram" };
                let portal = s_now.auth_portal_url.trim().trim_end_matches('/');
                let auth_tok = s_now.auth_session_token.trim();
                let server_has_stt = s_now
                    .cloud_relay_stt
                    .iter()
                    .any(|e| e.eq_ignore_ascii_case(stt_key_name));
                let use_cloud_stt = !portal.is_empty()
                    && !auth_tok.is_empty()
                    && (!s_now.is_admin || server_has_stt || api_key.trim().is_empty());
                let relay_ws_url = if use_cloud_stt {
                    Some((portal_stt_ws_url(portal, stt_key_name), auth_tok.to_string()))
                } else {
                    None
                };

                let res = if is_gemini {
                    run_gemini_live_session(
                        &engine,
                        &app,
                        &storage,
                        &mobile,
                        &role,
                        &engine_id,
                        candidate_idx,
                        use_minimal_setup,
                        &mut resume_handle,
                        &api_key,
                        relay_ws_url.as_ref().map(|(u, t)| (u.as_str(), t.as_str())),
                        &mut audio_rx,
                        &mut stop_rx,
                    )
                    .await
                } else {
                    run_deepgram_session(
                        &engine,
                        &app,
                        &storage,
                        &mobile,
                        &role,
                        &api_key,
                        relay_ws_url.as_ref().map(|(u, t)| (u.as_str(), t.as_str())),
                        &mut audio_rx,
                        &mut stop_rx,
                    )
                    .await
                };

                match res {
                    Ok(()) => break,
                    Err(SessionErr::Fatal(msg)) => {
                        engine.emit_status(&app, &storage, &msg);
                        break;
                    }
                    Err(SessionErr::SeamlessReconnect(_reason)) => {
                        // Normal server rotation (e.g. Gemini goAway): reset counters and reconnect immediately.
                        consecutive_unhealthy_failures = 0;
                        backoff_secs = 1;
                        if !engine.listening.load(Ordering::Relaxed) || *stop_rx.borrow() {
                            break;
                        }
                        if wait_or_stop(&mut stop_rx, std::time::Duration::from_millis(120)).await {
                            break;
                        }
                    }
                    Err(SessionErr::Transient {
                        msg,
                        was_healthy,
                        setup_rejected,
                    }) => {
                        if !engine.listening.load(Ordering::Relaxed) || *stop_rx.borrow() {
                            break;
                        }

                        if was_healthy {
                            // Session worked normally before dropping: preserve model and reset backoff
                            consecutive_unhealthy_failures = 0;
                            backoff_secs = 1;
                            if wait_or_stop(&mut stop_rx, std::time::Duration::from_millis(250)).await {
                                break;
                            }
                            continue;
                        }

                        consecutive_unhealthy_failures += 1;
                        if is_gemini {
                            if setup_rejected && !use_minimal_setup {
                                use_minimal_setup = true;
                                resume_handle = None;
                            } else if msg.contains("not found")
                                || msg.contains("supported")
                                || msg.contains("closed")
                                || setup_rejected
                                || consecutive_unhealthy_failures % 2 == 0
                            {
                                candidate_idx = candidate_idx.wrapping_add(1);
                                use_minimal_setup = false;
                                resume_handle = None;
                            }
                        }

                        if consecutive_unhealthy_failures >= 12 {
                            engine.emit_status(
                                &app,
                                &storage,
                                &format!("STT disconnected after retries ({}): {}", role, msg),
                            );
                            break;
                        }
                        if consecutive_unhealthy_failures >= 2 {
                            engine.emit_status(
                                &app,
                                &storage,
                                &format!("STT reconnecting ({}/12): {}", consecutive_unhealthy_failures, msg),
                            );
                        }
                        let wait = std::time::Duration::from_secs(backoff_secs);
                        backoff_secs = (backoff_secs * 2).min(8);
                        if wait_or_stop(&mut stop_rx, wait).await {
                            break;
                        }
                    }
                }
            }
        });
    }
}

async fn wait_or_stop(stop_rx: &mut watch::Receiver<bool>, wait: std::time::Duration) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(wait) => *stop_rx.borrow(),
        _ = stop_rx.changed() => *stop_rx.borrow(),
    }
}

fn flush_stale_audio(rx: &mut mpsc::Receiver<Vec<u8>>) {
    while rx.try_recv().is_ok() {}
}

fn parse_ws_json_frame(msg: Message) -> Option<Value> {
    match msg {
        Message::Text(txt) => serde_json::from_str::<Value>(&txt).ok(),
        Message::Binary(bin) => serde_json::from_slice::<Value>(&bin).ok(),
        _ => None,
    }
}

enum SessionErr {
    Fatal(String),
    SeamlessReconnect(String),
    Transient {
        msg: String,
        was_healthy: bool,
        setup_rejected: bool,
    },
}

pub(crate) fn deepgram_ws_url() -> &'static str {
    "wss://api.deepgram.com/v1/listen?model=nova-3&language=en&smart_format=true&punctuate=true&interim_results=true&endpointing=250&utterance_end_ms=1000&encoding=linear16&sample_rate=16000&channels=1"
}

pub(crate) fn portal_stt_ws_url(portal_url: &str, engine: &str) -> String {
    let base = portal_url.trim().trim_end_matches('/');
    let ws_base = if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        format!("wss://{base}")
    };
    format!("{ws_base}/api/stt/ws?engine={}", urlencoding::encode(engine))
}

fn ws_handshake_error(err: tokio_tungstenite::tungstenite::Error, provider: &str) -> SessionErr {
    if let tokio_tungstenite::tungstenite::Error::Http(resp) = &err {
        let status = resp.status().as_u16();
        let dg_err = resp
            .headers()
            .get("dg-error")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if status == 402 {
            return SessionErr::Fatal("Plan time limit reached (0:00 remaining). Upgrade or wait for daily reset.".to_string());
        }
        if status == 401 || status == 403 {
            return SessionErr::Fatal(format!(
                "{} authentication rejected (HTTP {}). Check your sign-in or API key.",
                provider, status
            ));
        }
        if status == 503 {
            return SessionErr::Fatal(format!(
                "{} cloud key is not configured on the server yet.",
                provider
            ));
        }
        if status == 400 {
            return SessionErr::Fatal(format!(
                "{} rejected handshake (HTTP 400{}).",
                provider,
                if dg_err.is_empty() {
                    String::new()
                } else {
                    format!(": {}", dg_err)
                }
            ));
        }
    }
    SessionErr::Transient {
        msg: err.to_string(),
        was_healthy: false,
        setup_rejected: false,
    }
}

async fn send_ws_timeout<S>(
    write: &mut S,
    msg: Message,
) -> Result<(), String>
where
    S: futures_util::Sink<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
{
    match tokio::time::timeout(std::time::Duration::from_secs(6), write.send(msg)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("WebSocket write timed out (stalled connection)".to_string()),
    }
}

async fn run_deepgram_session(
    engine: &AudioSttEngine,
    app: &AppHandle,
    storage: &StorageManager,
    mobile: &MobileMirror,
    role: &str,
    api_key: &str,
    cloud_relay: Option<(&str, &str)>,
    audio_rx: &mut mpsc::Receiver<Vec<u8>>,
    stop_rx: &mut watch::Receiver<bool>,
) -> Result<(), SessionErr> {
    ensure_tls_crypto_provider();
    let req = if let Some((relay_url, auth_tok)) = cloud_relay {
        let mut r = relay_url
            .into_client_request()
            .map_err(|e| SessionErr::Fatal(e.to_string()))?;
        let auth_val = HeaderValue::from_str(&format!("Bearer {}", auth_tok))
            .map_err(|e| SessionErr::Fatal(e.to_string()))?;
        r.headers_mut().insert("Authorization", auth_val);
        r
    } else {
        let url = deepgram_ws_url();
        let mut r = url
            .into_client_request()
            .map_err(|e| SessionErr::Fatal(e.to_string()))?;
        let auth_val = HeaderValue::from_str(&format!("Token {}", api_key))
            .map_err(|e| SessionErr::Fatal(e.to_string()))?;
        r.headers_mut().insert("Authorization", auth_val);
        r
    };

    let (ws, _) = tokio_tungstenite::connect_async(req)
        .await
        .map_err(|e| ws_handshake_error(e, "Deepgram"))?;

    let started_at = std::time::Instant::now();
    let mut got_transcript = false;
    engine.emit_status(app, storage, "");

    let (mut write, mut read) = ws.split();
    let mut keepalive = tokio::time::interval(std::time::Duration::from_secs(4));
    keepalive.tick().await;

    loop {
        tokio::select! {
            _ = stop_rx.changed() => {
                if *stop_rx.borrow() {
                    let _ = send_ws_timeout(&mut write, Message::Text(r#"{"type":"CloseStream"}"#.into())).await;
                    let _ = write.close().await;
                    return Ok(());
                }
            }
            _ = keepalive.tick() => {
                if let Err(e) = send_ws_timeout(&mut write, Message::Text(r#"{"type":"KeepAlive"}"#.into())).await {
                    return Err(SessionErr::Transient {
                        msg: format!("Deepgram keepalive failed: {}", e),
                        was_healthy: started_at.elapsed().as_secs() >= 10 || got_transcript,
                        setup_rejected: false,
                    });
                }
            }
            chunk = audio_rx.recv() => {
                match chunk {
                    Some(mut pcm) => {
                        while let Ok(more) = audio_rx.try_recv() {
                            pcm.extend_from_slice(&more);
                            if pcm.len() >= 8192 {
                                break;
                            }
                        }
                        if let Err(e) = send_ws_timeout(&mut write, Message::Binary(pcm.into())).await {
                            return Err(SessionErr::Transient {
                                msg: format!("Deepgram audio send failed: {}", e),
                                was_healthy: started_at.elapsed().as_secs() >= 10 || got_transcript,
                                setup_rejected: false,
                            });
                        }
                    }
                    None => return Ok(()),
                }
            }
            msg = read.next() => {
                match msg {
                    Some(Ok(Message::Ping(p))) => {
                        let _ = send_ws_timeout(&mut write, Message::Pong(p)).await;
                    }
                    Some(Ok(Message::Text(txt))) => {
                        if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                            if let Some(t) = v.get("type").and_then(|x| x.as_str()) {
                                if t == "Results" {
                                    let transcript = v.pointer("/channel/alternatives/0/transcript")
                                        .and_then(|x| x.as_str())
                                        .unwrap_or("");
                                    let is_final = v.get("is_final").and_then(|x| x.as_bool()).unwrap_or(false);
                                    let speech_final = v.get("speech_final").and_then(|x| x.as_bool()).unwrap_or(false);
                                    if !transcript.trim().is_empty() {
                                        got_transcript = true;
                                    }
                                    if !transcript.trim().is_empty() || is_final || speech_final {
                                        engine.handle_transcript_chunk(app, storage, mobile, role, transcript, is_final || speech_final);
                                    }
                                    if is_final && !speech_final && role == "interviewer" {
                                        if let Ok(mut buf) = engine.transcripts.lock() {
                                            buf.interviewer_turn_finalized = false;
                                        }
                                    }
                                } else if t == "UtteranceEnd" {
                                    engine.handle_transcript_chunk(app, storage, mobile, role, "", true);
                                } else if t == "Error" {
                                    let err_msg = v
                                        .get("description")
                                        .or_else(|| v.get("message"))
                                        .and_then(|x| x.as_str())
                                        .unwrap_or("Deepgram socket error")
                                        .to_string();
                                    return Err(SessionErr::Transient {
                                        msg: err_msg,
                                        was_healthy: started_at.elapsed().as_secs() >= 10 || got_transcript,
                                        setup_rejected: !got_transcript && started_at.elapsed().as_secs() < 5,
                                    });
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Close(frame))) => {
                        let reason = frame.as_ref().map(|f| f.reason.to_string()).unwrap_or_default();
                        return Err(SessionErr::Transient {
                            msg: if reason.is_empty() {
                                "Deepgram socket closed".to_string()
                            } else {
                                format!("Deepgram socket closed: {}", reason)
                            },
                            was_healthy: started_at.elapsed().as_secs() >= 10 || got_transcript,
                            setup_rejected: false,
                        });
                    }
                    None => {
                        return Err(SessionErr::Transient {
                            msg: "Deepgram socket closed".to_string(),
                            was_healthy: started_at.elapsed().as_secs() >= 10 || got_transcript,
                            setup_rejected: false,
                        });
                    }
                    Some(Err(e)) => {
                        return Err(SessionErr::Transient {
                            msg: e.to_string(),
                            was_healthy: started_at.elapsed().as_secs() >= 10 || got_transcript,
                            setup_rejected: false,
                        });
                    }
                    _ => {}
                }
            }
        }
    }
}

pub(crate) fn gemini_live_model_candidates(engine_id: &str) -> Vec<&'static str> {
    if engine_id.contains("3.8") {
        vec![
            "models/gemini-3.8-live",
            "models/gemini-transcribe-live-1",
            "models/gemini-2.5-flash-native-audio-preview-12-2025",
            "models/gemini-live-2.5-flash-preview",
        ]
    } else if engine_id.contains("3.5") {
        vec![
            "models/gemini-3.5-transcribe-live",
            "models/gemini-transcribe-live-1",
            "models/gemini-2.5-flash-native-audio-preview-12-2025",
            "models/gemini-live-2.5-flash-preview",
        ]
    } else {
        vec![
            "models/gemini-transcribe-live-1",
            "models/gemini-2.5-flash-native-audio-preview-12-2025",
            "models/gemini-live-2.5-flash-preview",
        ]
    }
}

pub(crate) fn build_gemini_live_setup_payload(model: &str) -> Value {
    build_gemini_live_setup_payload_ext(model, false, None)
}

pub(crate) fn build_gemini_live_setup_payload_ext(
    model: &str,
    minimal: bool,
    resume_handle: Option<&str>,
) -> Value {
    let is_transcribe_dedicated = model.contains("transcribe-live");
    if minimal {
        return json!({
            "setup": {
                "model": model,
                "generationConfig": {
                    "responseModalities": [if is_transcribe_dedicated { "TEXT" } else { "AUDIO" }],
                    "temperature": 0
                },
                "inputAudioTranscription": {},
                "systemInstruction": {
                    "parts": [{
                        "text": "You are a speech-to-text engine. Transcribe only spoken English verbatim into English text. Never add conversational replies."
                    }]
                }
            }
        });
    }

    let resumption = match resume_handle {
        Some(h) if !h.trim().is_empty() => json!({ "handle": h }),
        _ => json!({}),
    };

    if is_transcribe_dedicated {
        json!({
            "setup": {
                "model": model,
                "generationConfig": {
                    "responseModalities": ["TEXT"]
                },
                "inputAudioTranscription": {
                    "mode": "VERBATIM",
                    "languageCodes": ["en-US"]
                },
                "realtimeInputConfig": {
                    "automaticActivityDetection": {
                        "disabled": false,
                        "startOfSpeechSensitivity": "START_SENSITIVITY_HIGH",
                        "endOfSpeechSensitivity": "END_SENSITIVITY_HIGH",
                        "prefixPaddingMs": 80,
                        "silenceDurationMs": 250
                    }
                },
                "sessionResumption": resumption
            }
        })
    } else {
        json!({
            "setup": {
                "model": model,
                "generationConfig": {
                    "responseModalities": ["AUDIO"]
                },
                "inputAudioTranscription": {},
                "systemInstruction": {
                    "parts": [{
                        "text": "Transcribe only spoken English into English text. Never translate to other languages or output non-English scripts. Never generate conversational advice."
                    }]
                },
                "sessionResumption": resumption
            }
        })
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_gemini_live_session(
    engine: &AudioSttEngine,
    app: &AppHandle,
    storage: &StorageManager,
    mobile: &MobileMirror,
    role: &str,
    engine_id: &str,
    candidate_idx: usize,
    minimal_setup: bool,
    resume_handle: &mut Option<String>,
    api_key: &str,
    cloud_relay: Option<(&str, &str)>,
    audio_rx: &mut mpsc::Receiver<Vec<u8>>,
    stop_rx: &mut watch::Receiver<bool>,
) -> Result<(), SessionErr> {
    ensure_tls_crypto_provider();
    let candidates = gemini_live_model_candidates(engine_id);
    let req = if let Some((relay_url, auth_tok)) = cloud_relay {
        let mut r = relay_url
            .into_client_request()
            .map_err(|e| SessionErr::Fatal(e.to_string()))?;
        let auth_val = HeaderValue::from_str(&format!("Bearer {}", auth_tok))
            .map_err(|e| SessionErr::Fatal(e.to_string()))?;
        r.headers_mut().insert("Authorization", auth_val);
        r
    } else {
        let url = format!(
            "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent?key={}",
            urlencoding::encode(api_key)
        );
        url.into_client_request()
            .map_err(|e| SessionErr::Fatal(e.to_string()))?
    };

    let (ws, _) = tokio_tungstenite::connect_async(req)
        .await
        .map_err(|e| ws_handshake_error(e, "Gemini Live STT"))?;

    let (mut write, mut read) = ws.split();

    let model = candidates[candidate_idx % candidates.len()];
    let is_transcribe_dedicated = model.contains("transcribe-live");
    let setup_payload = build_gemini_live_setup_payload_ext(model, minimal_setup, resume_handle.as_deref());

    if let Err(e) = send_ws_timeout(&mut write, Message::Text(setup_payload.to_string().into())).await {
        return Err(SessionErr::Transient {
            msg: format!("Gemini Live setup send failed: {}", e),
            was_healthy: false,
            setup_rejected: false,
        });
    }

    let started_at = std::time::Instant::now();
    let mut last_audio_sent_at = std::time::Instant::now();
    let mut pending_pcm: Vec<u8> = Vec::with_capacity(4096);
    let mut setup_done = false;
    let mut got_transcript = false;
    let mut setup_deadline = tokio::time::interval(std::time::Duration::from_secs(10));
    setup_deadline.tick().await;
    let mut keepalive = tokio::time::interval(std::time::Duration::from_secs(3));
    keepalive.tick().await;
    let silent_b64 = B64.encode(vec![0u8; 1600]); // 50ms silent 16kHz PCM keepalive prevents server idle drops

    let make_transient = |msg: String, setup_done: bool, got_transcript: bool| SessionErr::Transient {
        msg,
        was_healthy: setup_done && (started_at.elapsed().as_secs() >= 10 || got_transcript),
        setup_rejected: !setup_done,
    };

    loop {
        tokio::select! {
            _ = stop_rx.changed() => {
                if *stop_rx.borrow() {
                    let _ = write.close().await;
                    return Ok(());
                }
            }
            _ = setup_deadline.tick() => {
                if !setup_done {
                    return Err(SessionErr::Transient {
                        msg: format!("Gemini Live setup timed out waiting for {} handshake", model),
                        was_healthy: false,
                        setup_rejected: true,
                    });
                }
            }
            _ = keepalive.tick() => {
                if setup_done && last_audio_sent_at.elapsed() >= std::time::Duration::from_secs(2) {
                    let frame = json!({
                        "realtimeInput": {
                            "audio": {
                                "mimeType": "audio/pcm;rate=16000",
                                "data": &silent_b64
                            }
                        }
                    });
                    if let Err(e) = send_ws_timeout(&mut write, Message::Text(frame.to_string().into())).await {
                        return Err(make_transient(format!("Gemini Live keepalive send failed: {}", e), setup_done, got_transcript));
                    }
                    last_audio_sent_at = std::time::Instant::now();
                }
            }
            chunk = audio_rx.recv() => {
                match chunk {
                    Some(pcm) => {
                        pending_pcm.extend_from_slice(&pcm);
                        while let Ok(more) = audio_rx.try_recv() {
                            pending_pcm.extend_from_slice(&more);
                            if pending_pcm.len() >= 8192 {
                                break;
                            }
                        }
                        if setup_done && !pending_pcm.is_empty() {
                            let b64 = B64.encode(&pending_pcm);
                            pending_pcm.clear();
                            let frame = json!({
                                "realtimeInput": {
                                    "audio": {
                                        "mimeType": "audio/pcm;rate=16000",
                                        "data": b64
                                    }
                                }
                            });
                            if let Err(e) = send_ws_timeout(&mut write, Message::Text(frame.to_string().into())).await {
                                return Err(make_transient(format!("Gemini Live audio send failed: {}", e), setup_done, got_transcript));
                            }
                            last_audio_sent_at = std::time::Instant::now();
                        } else if pending_pcm.len() > 64_000 {
                            let drain = pending_pcm.len() - 32_000;
                            pending_pcm.drain(..drain);
                        }
                    }
                    None => return Ok(()),
                }
            }
            msg = read.next() => {
                match msg {
                    Some(Ok(Message::Ping(p))) => {
                        let _ = send_ws_timeout(&mut write, Message::Pong(p)).await;
                    }
                    Some(Ok(frame @ (Message::Text(_) | Message::Binary(_)))) => {
                        if let Some(v) = parse_ws_json_frame(frame) {
                            let was_setup_done = setup_done;
                            match handle_gemini_ws_json(
                                engine,
                                app,
                                storage,
                                mobile,
                                role,
                                &v,
                                is_transcribe_dedicated,
                                &mut setup_done,
                                &mut got_transcript,
                                resume_handle,
                            ) {
                                GeminiFrameAction::Continue => {}
                                GeminiFrameAction::ClearErrorBanner => {
                                    engine.emit_status(app, storage, "");
                                }
                                GeminiFrameAction::Fatal(err) => {
                                    return Err(SessionErr::Fatal(err));
                                }
                                GeminiFrameAction::SeamlessRotate => {
                                    return Err(SessionErr::SeamlessReconnect("Gemini Live goAway rotation".to_string()));
                                }
                                GeminiFrameAction::Transient(err) => {
                                    return Err(make_transient(err, setup_done, got_transcript));
                                }
                            }
                            if !was_setup_done && setup_done && !pending_pcm.is_empty() {
                                let b64 = B64.encode(&pending_pcm);
                                pending_pcm.clear();
                                let flush_frame = json!({
                                    "realtimeInput": {
                                        "audio": {
                                            "mimeType": "audio/pcm;rate=16000",
                                            "data": b64
                                        }
                                    }
                                });
                                let _ = send_ws_timeout(&mut write, Message::Text(flush_frame.to_string().into())).await;
                                last_audio_sent_at = std::time::Instant::now();
                            }
                        }
                    }
                    Some(Ok(Message::Close(frame))) => {
                        let code = frame.as_ref().map(|f| u16::from(f.code)).unwrap_or(0);
                        let reason = frame.as_ref().map(|f| f.reason.to_string()).unwrap_or_default();
                        let lower = reason.to_lowercase();
                        if lower.contains("api key") || lower.contains("permission") || lower.contains("unauthenticated") {
                            return Err(SessionErr::Fatal(format!("Gemini Live rejected connection: {}", reason)));
                        }
                        return Err(SessionErr::Transient {
                            msg: format!("Gemini Live closed ({}): {}", code, reason),
                            was_healthy: setup_done && (started_at.elapsed().as_secs() >= 10 || got_transcript),
                            setup_rejected: !setup_done || code == 1007,
                        });
                    }
                    None => {
                        return Err(make_transient("Gemini Live socket ended".to_string(), setup_done, got_transcript));
                    }
                    Some(Err(e)) => {
                        return Err(make_transient(e.to_string(), setup_done, got_transcript));
                    }
                    _ => {}
                }
            }
        }
    }
}

enum GeminiFrameAction {
    Continue,
    ClearErrorBanner,
    SeamlessRotate,
    Transient(String),
    Fatal(String),
}

pub(crate) fn extract_gemini_transcript_events(v: &Value, is_transcribe_dedicated: bool) -> Vec<(String, bool)> {
    let mut events = Vec::new();
    if let Some(sc) = v.get("serverContent") {
        if let Some(txt) = sc.pointer("/interimInputTranscription/text").and_then(|x| x.as_str()) {
            if !txt.trim().is_empty() {
                events.push((txt.to_string(), false));
            }
        }
        if let Some(txt) = sc.pointer("/inputTranscription/text").and_then(|x| x.as_str()) {
            let finished = sc
                .pointer("/inputTranscription/finished")
                .and_then(|x| x.as_bool())
                .unwrap_or(is_transcribe_dedicated);
            if !txt.trim().is_empty() || finished {
                events.push((txt.to_string(), finished));
            }
        } else if let Some(parts) = sc.pointer("/modelTurn/parts").and_then(|x| x.as_array()) {
            let mut combined = String::new();
            for p in parts {
                if p.get("thought").and_then(|b| b.as_bool()) == Some(true) {
                    continue;
                }
                if let Some(t) = p.get("text").and_then(|x| x.as_str()) {
                    combined.push_str(t);
                }
            }
            if !combined.trim().is_empty() {
                let turn_done = sc
                    .get("turnComplete")
                    .and_then(|x| x.as_bool())
                    .unwrap_or(false);
                events.push((combined, turn_done));
            }
        }

        let done_flag = sc.get("turnComplete").and_then(|x| x.as_bool()) == Some(true)
            || sc.get("generationComplete").and_then(|x| x.as_bool()) == Some(true);
        if done_flag {
            events.push((String::new(), true));
        }
    }
    if v.pointer("/voiceActivity/type").and_then(|x| x.as_str()) == Some("ACTIVITY_END") {
        events.push((String::new(), true));
    }
    events
}

#[allow(clippy::too_many_arguments)]
fn handle_gemini_ws_json(
    engine: &AudioSttEngine,
    app: &AppHandle,
    storage: &StorageManager,
    mobile: &MobileMirror,
    role: &str,
    v: &Value,
    is_transcribe_dedicated: bool,
    setup_done: &mut bool,
    got_transcript: &mut bool,
    resume_handle: &mut Option<String>,
) -> GeminiFrameAction {
    if let Some(err) = v.get("error") {
        let msg = err
            .get("message")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| err.to_string());
        let lower = msg.to_lowercase();
        if lower.contains("api key")
            || lower.contains("unauthorized")
            || lower.contains("permission")
            || lower.contains("unauthenticated")
            || lower.contains("quota")
        {
            return GeminiFrameAction::Fatal(format!("Gemini Live STT error: {}", msg));
        }
        return GeminiFrameAction::Transient(format!("Gemini Live STT error: {}", msg));
    }

    let mut action = GeminiFrameAction::Continue;
    if v.get("setupComplete").is_some() && !*setup_done {
        *setup_done = true;
        action = GeminiFrameAction::ClearErrorBanner;
    }

    if let Some(handle) = v
        .pointer("/sessionResumptionUpdate/newHandle")
        .and_then(|x| x.as_str())
    {
        let resumable = v
            .pointer("/sessionResumptionUpdate/resumable")
            .and_then(|x| x.as_bool())
            .unwrap_or(true);
        if resumable && !handle.trim().is_empty() {
            *resume_handle = Some(handle.to_string());
        }
    }

    for (text, is_final) in extract_gemini_transcript_events(v, is_transcribe_dedicated) {
        if !text.trim().is_empty() {
            *got_transcript = true;
        }
        engine.handle_transcript_chunk(app, storage, mobile, role, &text, is_final);
    }

    if v.get("goAway").is_some() {
        return GeminiFrameAction::SeamlessRotate;
    }

    action
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transcript_cleaning_and_phrase_merging() {
        assert_eq!(clean_question_for_ai("um what is is uh Rust ownership?"), "what is Rust ownership?");
        assert!(!is_valid_question("okay thanks"));
        assert!(is_valid_question("What is MVCC in PostgreSQL?"));
        assert_eq!(
            merge_overlapping_phrases("How does Tokio work", "Tokio work under the hood"),
            "How does Tokio work under the hood"
        );
    }

    #[test]
    fn gemini_transcribe_live_events_extract_interim_and_final() {
        let interim = json!({
            "serverContent": {
                "interimInputTranscription": { "text": "What is dependency" }
            }
        });
        assert_eq!(
            extract_gemini_transcript_events(&interim, true),
            vec![("What is dependency".to_string(), false)]
        );

        let final_seg = json!({
            "serverContent": {
                "inputTranscription": { "text": "What is dependency injection in Java?" }
            }
        });
        assert_eq!(
            extract_gemini_transcript_events(&final_seg, true),
            vec![("What is dependency injection in Java?".to_string(), true)]
        );

        let gen_done = json!({
            "serverContent": { "generationComplete": true }
        });
        assert_eq!(
            extract_gemini_transcript_events(&gen_done, true),
            vec![(String::new(), true)]
        );
    }

    #[test]
    fn linear_resampler_emits_exact_16k_chunks() {
        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(16);
        let mut rs = LinearResampler::new(48_000, TARGET_SAMPLE_RATE);
        // 48kHz -> 16kHz is 3:1; sending 3072 samples yields ~1024 output samples (3 chunks of 320 samples)
        let input = vec![0.25f32; 3072];
        rs.process_mono(&input, &tx);
        let c1 = rx.try_recv().expect("first chunk");
        let c2 = rx.try_recv().expect("second chunk");
        let c3 = rx.try_recv().expect("third chunk");
        assert_eq!(c1.len(), CHUNK_SAMPLES * 2);
        assert_eq!(c2.len(), CHUNK_SAMPLES * 2);
        assert_eq!(c3.len(), CHUNK_SAMPLES * 2);
        assert!(rms_to_db(0.0) <= -99.9);
        assert!((rms_to_db(1.0) - 0.0).abs() < 0.01);
    }
}
