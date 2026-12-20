use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use chrono::Utc;
use image::imageops::FilterType;
use ndarray::Array4;
use ort::session::Session;
use ort::value::TensorRef;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::ai_stream::AiOrchestrator;
use crate::docs_parser::build_resume_context;
use crate::models::{
    AppSettings, DeliveryMetrics, InterviewSession, QaAiEvaluation, SessionAnalyticsReport,
    VideoBehaviorSummary,
};
use crate::rag_engine::{retrieve_enterprise_rag_refs, shared_ort_environment};
use crate::storage::StorageManager;

pub const ULTRAFACE_MODEL_URL: &str = "https://github.com/onnx/models/raw/main/validated/vision/body_analysis/ultraface/models/version-RFB-320.onnx";
pub const PFLD_MODEL_URL: &str = "https://github.com/cunjian/pytorch_face_landmark/raw/master/onnx/pfld.onnx";
const ULTRAFACE_FILENAME: &str = "ultraface-rfb-320.onnx";
const PFLD_FILENAME: &str = "pfld-68.onnx";
const PRIVACY_NOTICE: &str = "Processed locally in RAM. Raw webcam frames are discarded immediately and never saved to disk.";

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct VisionModelsStatus {
    pub ready: bool,
    pub ultraface_bytes: u64,
    pub pfld_bytes: u64,
    pub total_mb: f32,
    pub cache_dir: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct VideoFrameFeedback {
    pub face_visible: bool,
    pub eye_contact: bool,
    pub head_stable: bool,
    pub posture_stable: bool,
    pub confidence: f32,
    pub summary: VideoBehaviorSummary,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct MockQuestionPayload {
    pub question: String,
    pub category: String,
    pub hint: String,
    pub expected_points: Vec<String>,
    pub grounded_docs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct PracticeQaItem {
    pub question: String,
    pub category: String,
    pub model_answer: String,
    pub key_points: Vec<String>,
    pub grounded_docs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct PracticeDeckPayload {
    pub role: String,
    pub company: String,
    pub items: Vec<PracticeQaItem>,
    pub grounded_docs: Vec<String>,
}

/// Counts filler words in raw uncleaned speech transcript using word-boundary tokens.
pub fn count_filler_words(text: &str) -> (usize, HashMap<String, usize>) {
    let cleaned: String = text
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '\'' {
                c
            } else {
                ' '
            }
        })
        .collect();
    let words: Vec<&str> = cleaned.split_whitespace().collect();
    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut total = 0usize;
    let mut i = 0usize;

    let single_fillers = ["um", "uh", "ah", "er", "erm", "hmm", "basically", "actually", "literally"];
    while i < words.len() {
        if i + 1 < words.len() {
            let pair = match (words[i], words[i + 1]) {
                ("you", "know") => Some("you know"),
                ("kind", "of") => Some("kind of"),
                ("sort", "of") => Some("sort of"),
                _ => None,
            };
            if let Some(p) = pair {
                *counts.entry(p.to_string()).or_insert(0) += 1;
                total += 1;
                i += 2;
                continue;
            }
        }
        let w = words[i];
        if single_fillers.contains(&w) {
            *counts.entry(w.to_string()).or_insert(0) += 1;
            total += 1;
        }
        i += 1;
    }

    (total, counts)
}

pub fn compute_delivery_metrics_pure(
    raw_transcript: &str,
    duration_sec: f64,
    active_speaking_sec: f64,
    long_pause_count: usize,
    db_samples: &[f32],
) -> DeliveryMetrics {
    let words: Vec<&str> = raw_transcript.split_whitespace().collect();
    let word_count = words.len();
    let (filler_count, filler_breakdown) = count_filler_words(raw_transcript);

    let effective_sec = if duration_sec > 0.5 {
        duration_sec
    } else {
        active_speaking_sec
    };
    let wpm = if word_count == 0 {
        0.0
    } else {
        let mins = (effective_sec.max(2.0) / 60.0) as f32;
        ((word_count as f32 / mins) * 10.0).round() / 10.0
    };

    let (avg_db, volume_stability_score) = if db_samples.is_empty() {
        (-60.0, if word_count > 0 { 82.0 } else { 0.0 })
    } else {
        let sum: f32 = db_samples.iter().copied().sum();
        let mean = sum / db_samples.len() as f32;
        let var: f32 = db_samples
            .iter()
            .map(|x| {
                let d = *x - mean;
                d * d
            })
            .sum::<f32>()
            / db_samples.len() as f32;
        let std = var.sqrt();
        let stab = (100.0 - (std - 3.5).max(0.0) * 4.5).clamp(35.0, 100.0);
        ((mean * 10.0).round() / 10.0, (stab * 10.0).round() / 10.0)
    };

    let sentence_completion_pct = if word_count == 0 {
        0.0
    } else {
        let trimmed = raw_transcript.trim();
        let ends_punct = trimmed.ends_with('.') || trimmed.ends_with('?') || trimmed.ends_with('!');
        let last_word = words
            .last()
            .map(|w| {
                w.trim_matches(|c: char| !c.is_ascii_alphanumeric())
                    .to_lowercase()
            })
            .unwrap_or_default();
        let trailing_dangling = matches!(
            last_word.as_str(),
            "and" | "but" | "so" | "because" | "or" | "um" | "uh" | "er" | "the" | "a" | "to" | "of"
        );
        let mut base = if ends_punct && !trailing_dangling {
            94.0
        } else if !trailing_dangling && word_count >= 5 {
            86.0
        } else {
            64.0
        };
        base -= (long_pause_count as f32) * 5.0;
        (base.clamp(35.0, 100.0) * 10.0).round() / 10.0
    };

    let clarity_score = if word_count == 0 {
        0.0
    } else {
        let wpm_score = if (115.0..=165.0).contains(&wpm) {
            100.0
        } else if wpm < 115.0 {
            (100.0 - (115.0 - wpm) * 0.9).clamp(45.0, 100.0)
        } else {
            (100.0 - (wpm - 165.0) * 0.85).clamp(45.0, 100.0)
        };
        let filler_rate = (filler_count as f32 / word_count.max(1) as f32) * 100.0;
        let filler_score = (100.0 - filler_rate * 7.5).clamp(35.0, 100.0);
        let pause_score = (100.0 - (long_pause_count as f32) * 12.0).clamp(35.0, 100.0);
        let comp = 0.32 * wpm_score
            + 0.28 * filler_score
            + 0.20 * pause_score
            + 0.10 * volume_stability_score
            + 0.10 * sentence_completion_pct;
        (comp.clamp(0.0, 100.0) * 10.0).round() / 10.0
    };

    DeliveryMetrics {
        duration_sec: (duration_sec * 10.0).round() / 10.0,
        active_speaking_sec: (active_speaking_sec * 10.0).round() / 10.0,
        word_count,
        wpm,
        filler_count,
        filler_breakdown,
        long_pause_count,
        avg_db,
        volume_stability_score,
        sentence_completion_pct,
        clarity_score,
    }
}

#[derive(Default)]
pub struct SpeechDeliveryTracker {
    active: bool,
    started_ms: u64,
    first_voice_ms: Option<u64>,
    last_tick_ms: u64,
    speaking_ms_acc: u64,
    currently_speaking: bool,
    silence_started_ms: Option<u64>,
    long_pause_count: usize,
    db_samples: Vec<f32>,
    final_segments: Vec<String>,
    interim_segment: String,
}

impl SpeechDeliveryTracker {
    pub fn start(&mut self, now_ms: u64) {
        self.active = true;
        self.started_ms = now_ms;
        self.first_voice_ms = None;
        self.last_tick_ms = now_ms;
        self.speaking_ms_acc = 0;
        self.currently_speaking = false;
        self.silence_started_ms = None;
        self.long_pause_count = 0;
        self.db_samples.clear();
        self.final_segments.clear();
        self.interim_segment.clear();
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn on_audio_tick(&mut self, now_ms: u64, rms: f32, silence_threshold_db: f32) {
        if !self.active {
            return;
        }
        let dt = now_ms.saturating_sub(self.last_tick_ms).min(250);
        self.last_tick_ms = now_ms;
        let db = 20.0 * rms.max(1e-6).log10();
        let speaking = db > silence_threshold_db;

        if speaking {
            if self.first_voice_ms.is_none() {
                self.first_voice_ms = Some(now_ms);
            }
            if let Some(sil_start) = self.silence_started_ms.take() {
                let had_speech = self.speaking_ms_acc >= 350 || !self.final_segments.is_empty();
                if had_speech && now_ms.saturating_sub(sil_start) >= 1500 {
                    self.long_pause_count += 1;
                }
            }
            self.speaking_ms_acc += dt;
            if self.db_samples.len() >= 1200 {
                self.db_samples.remove(0);
            }
            self.db_samples.push(db);
        } else if self.currently_speaking && self.silence_started_ms.is_none() {
            self.silence_started_ms = Some(now_ms);
        }
        self.currently_speaking = speaking;
    }

    pub fn push_transcript(&mut self, text: &str, is_final: bool, now_ms: u64) {
        if !self.active {
            return;
        }
        let trimmed = text.trim();
        if trimmed.is_empty() && !is_final {
            return;
        }
        if !trimmed.is_empty() && self.first_voice_ms.is_none() {
            self.first_voice_ms = Some(now_ms);
        }
        if is_final {
            let piece = if !trimmed.is_empty() {
                trimmed.to_string()
            } else {
                self.interim_segment.trim().to_string()
            };
            if !piece.is_empty() {
                if let Some(last) = self.final_segments.last_mut() {
                    let merged = crate::audio_stt::merge_overlapping_phrases(last, &piece);
                    if merged.len() <= last.len() + piece.len() + 2 && merged != format!("{last} {piece}") {
                        *last = merged;
                    } else {
                        self.final_segments.push(piece);
                    }
                } else {
                    self.final_segments.push(piece);
                }
            }
            self.interim_segment.clear();
        } else {
            self.interim_segment = trimmed.to_string();
        }
    }

    pub fn combined_transcript(&self) -> String {
        let mut out = self.final_segments.join(" ");
        let inter = self.interim_segment.trim();
        if !inter.is_empty() {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(inter);
        }
        out.trim().to_string()
    }

    pub fn snapshot(&self, now_ms: u64) -> (String, DeliveryMetrics) {
        let text = self.combined_transcript();
        let origin = self.first_voice_ms.unwrap_or(self.started_ms);
        let dur_sec = now_ms.saturating_sub(origin) as f64 / 1000.0;
        let act_sec = self.speaking_ms_acc as f64 / 1000.0;
        let metrics = compute_delivery_metrics_pure(
            &text,
            dur_sec,
            act_sec,
            self.long_pause_count,
            &self.db_samples,
        );
        (text, metrics)
    }

    pub fn stop(&mut self, now_ms: u64) -> (String, DeliveryMetrics) {
        let res = self.snapshot(now_ms);
        self.active = false;
        res
    }
}

#[derive(Debug, Clone, Copy)]
pub struct FrameLandmarkObservation {
    pub face_visible: bool,
    pub eye_contact: bool,
    pub nose_norm: (f32, f32),
    pub box_center_and_h: (f32, f32, f32),
    pub confidence: f32,
}

#[derive(Default)]
pub struct VideoBehaviorTracker {
    frames_analyzed: usize,
    face_detected_frames: usize,
    eye_contact_frames: usize,
    stable_head_frames: usize,
    stable_posture_frames: usize,
    look_away_events: usize,
    excessive_movement_events: usize,
    prev_eye_contact: Option<bool>,
    prev_nose: Option<(f32, f32)>,
    prev_stable: Option<bool>,
    baseline_box: Option<(f32, f32, f32)>,
}

impl VideoBehaviorTracker {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn record(&mut self, obs: FrameLandmarkObservation) -> VideoFrameFeedback {
        self.frames_analyzed += 1;

        if !obs.face_visible {
            if matches!(self.prev_eye_contact, Some(true)) {
                self.look_away_events += 1;
            }
            self.prev_eye_contact = Some(false);
            self.prev_nose = None;
            return VideoFrameFeedback {
                face_visible: false,
                eye_contact: false,
                head_stable: false,
                posture_stable: false,
                confidence: obs.confidence,
                summary: self.summary(),
            };
        }

        self.face_detected_frames += 1;
        if obs.eye_contact {
            self.eye_contact_frames += 1;
        } else if matches!(self.prev_eye_contact, Some(true)) {
            self.look_away_events += 1;
        }
        self.prev_eye_contact = Some(obs.eye_contact);

        let head_stable = if let Some((pnx, pny)) = self.prev_nose {
            let dist = ((obs.nose_norm.0 - pnx).powi(2) + (obs.nose_norm.1 - pny).powi(2)).sqrt();
            dist <= 0.055
        } else {
            true
        };
        self.prev_nose = Some(obs.nose_norm);

        if head_stable {
            self.stable_head_frames += 1;
        } else if matches!(self.prev_stable, Some(true)) {
            self.excessive_movement_events += 1;
        }
        self.prev_stable = Some(head_stable);

        let posture_stable = if let Some((bx, by, bh)) = self.baseline_box {
            let dx = (obs.box_center_and_h.0 - bx).abs();
            let dy = (obs.box_center_and_h.1 - by).abs();
            let dh = (obs.box_center_and_h.2 - bh).abs() / bh.max(0.1);
            dx <= 0.14 && dy <= 0.12 && dh <= 0.28
        } else {
            self.baseline_box = Some(obs.box_center_and_h);
            true
        };
        if posture_stable {
            self.stable_posture_frames += 1;
        }

        VideoFrameFeedback {
            face_visible: true,
            eye_contact: obs.eye_contact,
            head_stable,
            posture_stable,
            confidence: obs.confidence,
            summary: self.summary(),
        }
    }

    pub fn summary(&self) -> VideoBehaviorSummary {
        if self.frames_analyzed == 0 {
            return VideoBehaviorSummary {
                enabled: false,
                note: PRIVACY_NOTICE.to_string(),
                ..Default::default()
            };
        }
        let total = self.frames_analyzed as f32;
        let det = self.face_detected_frames.max(1) as f32;
        let face_vis = ((self.face_detected_frames as f32 / total) * 1000.0).round() / 10.0;
        let eye_pct = ((self.eye_contact_frames as f32 / total) * 1000.0).round() / 10.0;
        let head_pct = if self.face_detected_frames == 0 {
            0.0
        } else {
            ((self.stable_head_frames as f32 / det) * 1000.0).round() / 10.0
        };
        let pos_pct = if self.face_detected_frames == 0 {
            0.0
        } else {
            ((self.stable_posture_frames as f32 / det) * 1000.0).round() / 10.0
        };
        let engagement = ((0.40 * eye_pct + 0.25 * face_vis + 0.20 * head_pct + 0.15 * pos_pct)
            .clamp(0.0, 100.0)
            * 10.0)
            .round()
            / 10.0;

        VideoBehaviorSummary {
            enabled: true,
            frames_analyzed: self.frames_analyzed,
            face_visibility_pct: face_vis,
            eye_contact_pct: eye_pct,
            head_stability_pct: head_pct,
            posture_stability_pct: pos_pct,
            look_away_events: self.look_away_events,
            excessive_movement_events: self.excessive_movement_events,
            engagement_score: engagement,
            note: PRIVACY_NOTICE.to_string(),
        }
    }
}

/// Computes head orientation / camera-gaze proxy from 68 normalized PFLD facial landmarks (`0..1`).
pub fn evaluate_face_landmarks(
    face_box: [f32; 4],
    landmarks_136: &[f32],
    confidence: f32,
) -> FrameLandmarkObservation {
    if landmarks_136.len() < 136 {
        return FrameLandmarkObservation {
            face_visible: false,
            eye_contact: false,
            nose_norm: (0.5, 0.5),
            box_center_and_h: (0.5, 0.5, 0.3),
            confidence,
        };
    }

    let avg_pts = |start: usize, end: usize| -> (f32, f32) {
        let mut sx = 0.0f32;
        let mut sy = 0.0f32;
        let count = (end - start).max(1) as f32;
        for idx in start..end {
            sx += landmarks_136[idx * 2];
            sy += landmarks_136[idx * 2 + 1];
        }
        (sx / count, sy / count)
    };

    let (lex, ley) = avg_pts(36, 42);
    let (rex, rey) = avg_pts(42, 48);
    let (nx, ny) = (landmarks_136[30 * 2], landmarks_136[30 * 2 + 1]);

    let eye_mid_x = (lex + rex) * 0.5;
    let eye_mid_y = (ley + rey) * 0.5;
    let eye_dist = (rex - lex).hypot(rey - ley).max(0.08);

    // Yaw ratio: 0 = centered between eyes, >0.33 = noticeably turned left/right
    let yaw_ratio = (nx - eye_mid_x).abs() / eye_dist;
    // Pitch ratio: ~0.35..1.15 looking near camera level, outside = looking way down or up
    let pitch_ratio = (ny - eye_mid_y) / eye_dist;

    let [x1, y1, x2, y2] = face_box;
    let bw = (x2 - x1).abs().max(0.05);
    let bh = (y2 - y1).abs().max(0.05);
    let bx = (x1 + x2) * 0.5;
    let by = (y1 + y2) * 0.5;

    let centered_in_frame = (0.15..=0.85).contains(&bx) && (0.12..=0.88).contains(&by);
    let eye_contact =
        centered_in_frame && yaw_ratio <= 0.34 && (0.20..=1.18).contains(&pitch_ratio);

    let global_nose_x = (x1 + nx.clamp(0.0, 1.0) * bw).clamp(0.0, 1.0);
    let global_nose_y = (y1 + ny.clamp(0.0, 1.0) * bh).clamp(0.0, 1.0);

    FrameLandmarkObservation {
        face_visible: true,
        eye_contact,
        nose_norm: (global_nose_x, global_nose_y),
        box_center_and_h: (bx, by, bh),
        confidence,
    }
}

pub fn vision_cache_dir(app_data_dir: &Path) -> PathBuf {
    app_data_dir.join("vision_cache")
}

pub fn vision_models_status(app_data_dir: &Path) -> VisionModelsStatus {
    let dir = vision_cache_dir(app_data_dir);
    let uf_bytes = std::fs::metadata(dir.join(ULTRAFACE_FILENAME))
        .map(|m| m.len())
        .unwrap_or(0);
    let pf_bytes = std::fs::metadata(dir.join(PFLD_FILENAME))
        .map(|m| m.len())
        .unwrap_or(0);
    let ready = uf_bytes > 500_000 && pf_bytes > 1_000_000;
    let total_mb = (((uf_bytes + pf_bytes) as f64 / (1024.0 * 1024.0)) * 100.0).round() as f32 / 100.0;
    VisionModelsStatus {
        ready,
        ultraface_bytes: uf_bytes,
        pfld_bytes: pf_bytes,
        total_mb,
        cache_dir: dir.to_string_lossy().to_string(),
    }
}

async fn download_model_if_missing(
    http: &Client,
    url: &str,
    dest: &Path,
    min_bytes: u64,
) -> Result<(), String> {
    if let Ok(meta) = std::fs::metadata(dest) {
        if meta.is_file() && meta.len() >= min_bytes {
            return Ok(());
        }
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("Vision cache dir error: {e}"))?;
    }
    let resp = tokio::time::timeout(std::time::Duration::from_secs(45), http.get(url).send())
        .await
        .map_err(|_| format!("Timed out downloading vision model from {url}"))?
        .map_err(|e| format!("Download failed ({url}): {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("Vision model download HTTP {} ({url})", resp.status()));
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("Failed reading vision model bytes: {e}"))?;
    if (bytes.len() as u64) < min_bytes {
        return Err(format!(
            "Downloaded model {} was smaller than expected ({} bytes)",
            dest.display(),
            bytes.len()
        ));
    }
    let part = dest.with_extension("onnx.part");
    std::fs::write(&part, &bytes).map_err(|e| format!("Failed saving vision model: {e}"))?;
    std::fs::rename(&part, dest).map_err(|e| format!("Failed finalizing vision model: {e}"))?;
    Ok(())
}

pub struct VisionRuntime {
    sessions: Option<(Session, Session)>,
    pub tracker: VideoBehaviorTracker,
}

impl Default for VisionRuntime {
    fn default() -> Self {
        Self {
            sessions: None,
            tracker: VideoBehaviorTracker::default(),
        }
    }
}

impl VisionRuntime {
    pub fn unload(&mut self) {
        self.sessions = None;
    }

    pub fn is_loaded(&self) -> bool {
        self.sessions.is_some()
    }

    pub fn ensure_loaded(&mut self, app_data_dir: &Path) -> Result<(), String> {
        if self.sessions.is_some() {
            return Ok(());
        }
        let dir = vision_cache_dir(app_data_dir);
        let uf_path = dir.join(ULTRAFACE_FILENAME);
        let pf_path = dir.join(PFLD_FILENAME);
        if !uf_path.exists() || !pf_path.exists() {
            return Err("Vision ONNX models are not downloaded yet.".to_string());
        }
        let env = shared_ort_environment()?;
        let uf = Session::builder(&env)
            .map_err(|e| format!("UltraFace session builder: {e}"))?
            .with_intra_threads(2)
            .map_err(|e| format!("UltraFace threads: {e}"))?
            .commit_from_file(&uf_path)
            .map_err(|e| format!("UltraFace load: {e}"))?;
        let pf = Session::builder(&env)
            .map_err(|e| format!("PFLD session builder: {e}"))?
            .with_intra_threads(2)
            .map_err(|e| format!("PFLD threads: {e}"))?
            .commit_from_file(&pf_path)
            .map_err(|e| format!("PFLD load: {e}"))?;
        self.sessions = Some((uf, pf));
        Ok(())
    }

    pub fn analyze_jpeg_data_uri(
        &mut self,
        app_data_dir: &Path,
        data_uri: &str,
    ) -> Result<VideoFrameFeedback, String> {
        self.ensure_loaded(app_data_dir)?;
        let raw_b64 = data_uri
            .split_once(";base64,")
            .map(|(_, b)| b)
            .unwrap_or(data_uri)
            .trim();
        let bytes = B64
            .decode(raw_b64)
            .map_err(|e| format!("Invalid video frame base64: {e}"))?;
        let img = image::load_from_memory(&bytes)
            .map_err(|e| format!("Failed decoding frame image: {e}"))?
            .to_rgb8();

        let (orig_w, orig_h) = (img.width().max(1), img.height().max(1));
        let resized = image::imageops::resize(&img, 320, 240, FilterType::Triangle);

        let mut uf_input = Array4::<f32>::zeros((1, 3, 240, 320));
        for y in 0..240usize {
            for x in 0..320usize {
                let px = resized.get_pixel(x as u32, y as u32);
                uf_input[[0, 0, y, x]] = (px[0] as f32 - 127.0) / 128.0;
                uf_input[[0, 1, y, x]] = (px[1] as f32 - 127.0) / 128.0;
                uf_input[[0, 2, y, x]] = (px[2] as f32 - 127.0) / 128.0;
            }
        }

        let Some((uf_sess, pf_sess)) = self.sessions.as_mut() else {
            return Err("Vision ONNX sessions unavailable".to_string());
        };

        let uf_out = uf_sess
            .run(ort::inputs![
                TensorRef::from_array_view(uf_input.view()).map_err(|e| e.to_string())?
            ])
            .map_err(|e| format!("UltraFace inference failed: {e}"))?;

        let (_, scores_data) = uf_out["scores"]
            .try_extract_tensor::<f32>()
            .map_err(|e| format!("UltraFace scores extract: {e}"))?;
        let (_, boxes_data) = uf_out["boxes"]
            .try_extract_tensor::<f32>()
            .map_err(|e| format!("UltraFace boxes extract: {e}"))?;

        let anchor_count = (scores_data.len() / 2).min(boxes_data.len() / 4);
        let mut best_score = 0.0f32;
        let mut best_box = [0.0f32; 4];
        for i in 0..anchor_count {
            let face_prob = scores_data[i * 2 + 1];
            if face_prob > best_score {
                best_score = face_prob;
                best_box = [
                    boxes_data[i * 4].clamp(0.0, 1.0),
                    boxes_data[i * 4 + 1].clamp(0.0, 1.0),
                    boxes_data[i * 4 + 2].clamp(0.0, 1.0),
                    boxes_data[i * 4 + 3].clamp(0.0, 1.0),
                ];
            }
        }

        if best_score < 0.42 || best_box[2] <= best_box[0] || best_box[3] <= best_box[1] {
            let obs = FrameLandmarkObservation {
                face_visible: false,
                eye_contact: false,
                nose_norm: (0.5, 0.5),
                box_center_and_h: (0.5, 0.5, 0.3),
                confidence: best_score,
            };
            return Ok(self.tracker.record(obs));
        }

        // Square padded crop around detected face center for clean 112x112 PFLD alignment
        let x1 = best_box[0] * orig_w as f32;
        let y1 = best_box[1] * orig_h as f32;
        let x2 = best_box[2] * orig_w as f32;
        let y2 = best_box[3] * orig_h as f32;
        let cx = (x1 + x2) * 0.5;
        let cy = (y1 + y2) * 0.5;
        let side = (x2 - x1).max(y2 - y1) * 1.15;
        let crop_x1 = (cx - side * 0.5).max(0.0).floor() as u32;
        let crop_y1 = (cy - side * 0.5).max(0.0).floor() as u32;
        let crop_x2 = ((cx + side * 0.5).min(orig_w as f32).ceil() as u32).max(crop_x1 + 2);
        let crop_y2 = ((cy + side * 0.5).min(orig_h as f32).ceil() as u32).max(crop_y1 + 2);

        let sub = image::imageops::crop_imm(
            &img,
            crop_x1.min(orig_w - 1),
            crop_y1.min(orig_h - 1),
            (crop_x2 - crop_x1).min(orig_w - crop_x1.min(orig_w - 1)).max(1),
            (crop_y2 - crop_y1).min(orig_h - crop_y1.min(orig_h - 1)).max(1),
        )
        .to_image();
        let face_112 = image::imageops::resize(&sub, 112, 112, FilterType::Triangle);

        let mut pf_input = Array4::<f32>::zeros((1, 3, 112, 112));
        for y in 0..112usize {
            for x in 0..112usize {
                let px = face_112.get_pixel(x as u32, y as u32);
                pf_input[[0, 0, y, x]] = (px[0] as f32 - 127.0) / 128.0;
                pf_input[[0, 1, y, x]] = (px[1] as f32 - 127.0) / 128.0;
                pf_input[[0, 2, y, x]] = (px[2] as f32 - 127.0) / 128.0;
            }
        }

        let pf_out = pf_sess
            .run(ort::inputs![
                TensorRef::from_array_view(pf_input.view()).map_err(|e| e.to_string())?
            ])
            .map_err(|e| format!("PFLD inference failed: {e}"))?;

        let (_, lm_data) = pf_out[0]
            .try_extract_tensor::<f32>()
            .map_err(|e| format!("PFLD landmarks extract: {e}"))?;

        let norm_crop_box = [
            crop_x1 as f32 / orig_w as f32,
            crop_y1 as f32 / orig_h as f32,
            crop_x2 as f32 / orig_w as f32,
            crop_y2 as f32 / orig_h as f32,
        ];
        let obs = evaluate_face_landmarks(norm_crop_box, lm_data, best_score);
        Ok(self.tracker.record(obs))
    }
}

pub struct AnalyticsEngine {
    pub speech: Arc<Mutex<SpeechDeliveryTracker>>,
    pub vision: Arc<Mutex<VisionRuntime>>,
}

impl AnalyticsEngine {
    pub fn new() -> Self {
        Self {
            speech: Arc::new(Mutex::new(SpeechDeliveryTracker::default())),
            vision: Arc::new(Mutex::new(VisionRuntime::default())),
        }
    }

    pub async fn ensure_vision_ready(
        &self,
        app_data_dir: &Path,
        http: &Client,
    ) -> Result<VisionModelsStatus, String> {
        let dir = vision_cache_dir(app_data_dir);
        download_model_if_missing(http, ULTRAFACE_MODEL_URL, &dir.join(ULTRAFACE_FILENAME), 500_000)
            .await?;
        download_model_if_missing(http, PFLD_MODEL_URL, &dir.join(PFLD_FILENAME), 1_000_000).await?;
        let dir_clone = app_data_dir.to_path_buf();
        let vis = Arc::clone(&self.vision);
        tokio::task::spawn_blocking(move || {
            let mut g = vis.lock().map_err(|_| "Vision lock poisoned".to_string())?;
            g.ensure_loaded(&dir_clone)?;
            g.tracker.reset();
            Ok::<(), String>(())
        })
        .await
        .map_err(|e| e.to_string())??;
        Ok(vision_models_status(app_data_dir))
    }
}

pub fn extract_json_object(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let start = trimmed.find('{')?;
    let end = trimmed.rfind('}')?;
    if end <= start {
        return None;
    }
    Some(trimmed[start..=end].to_string())
}

pub fn resolve_target_role(settings: &AppSettings) -> String {
    let raw = if settings.setup_role == "Custom" || settings.setup_role == "Other" {
        settings.setup_custom_role.trim()
    } else {
        settings.setup_role.trim()
    };
    if raw.is_empty() {
        "Software Engineer".to_string()
    } else {
        raw.to_string()
    }
}

async fn gather_role_jd_rag_context(
    storage: &StorageManager,
    settings: &AppSettings,
    query_seed: &str,
) -> (String, crate::models::RagRetrievalOutcome) {
    let (resume_ctx, refs_arc, fts5) = {
        let rc = storage
            .resume_docs
            .lock()
            .ok()
            .map(|d| build_resume_context(&d, query_seed))
            .unwrap_or_default();
        let refs = storage.get_reference_docs_arc();
        let fts = if settings.rag_enabled && !refs.is_empty() {
            Some(storage.search_fts5_scores(query_seed, 25))
        } else {
            None
        };
        (rc, refs, fts)
    };
    let ref_slice: Vec<&crate::models::ParsedReferenceDoc> =
        refs_arc.iter().map(|d| d.as_ref()).collect();
    let rag = if settings.rag_enabled && !ref_slice.is_empty() {
        retrieve_enterprise_rag_refs(
            &storage.data_dir,
            settings,
            &ref_slice,
            fts5.as_ref(),
            query_seed,
            &settings.setup_techs,
        )
        .await
    } else {
        Default::default()
    };
    (resume_ctx, rag)
}

pub fn parse_practice_deck_json(
    raw: &str,
    role: &str,
    company: &str,
    grounded_docs: &[String],
) -> PracticeDeckPayload {
    let val = extract_json_object(raw)
        .and_then(|j| serde_json::from_str::<Value>(&j).ok())
        .or_else(|| serde_json::from_str::<Value>(raw.trim()).ok());

    let mut items = Vec::new();
    if let Some(arr) = val
        .as_ref()
        .and_then(|v| v.get("items").and_then(|x| x.as_array()).or_else(|| v.as_array()))
    {
        for entry in arr.iter().take(10) {
            let q = entry
                .get("question")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or_default()
                .to_string();
            if q.is_empty() {
                continue;
            }
            let cat = entry
                .get("category")
                .and_then(|v| v.as_str())
                .unwrap_or("Role & JD")
                .to_string();
            let ans = entry
                .get("modelAnswer")
                .or_else(|| entry.get("answer"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("")
                .to_string();
            let pts = entry
                .get("keyPoints")
                .or_else(|| entry.get("expectedPoints"))
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            items.push(PracticeQaItem {
                question: q,
                category: cat,
                model_answer: ans,
                key_points: pts,
                grounded_docs: grounded_docs.to_vec(),
            });
        }
    }

    if items.is_empty() && !raw.trim().is_empty() {
        items.push(PracticeQaItem {
            question: format!("Walk me through your core experience for the {role} role."),
            category: "Role & JD".to_string(),
            model_answer: raw.trim().to_string(),
            key_points: Vec::new(),
            grounded_docs: grounded_docs.to_vec(),
        });
    }

    PracticeDeckPayload {
        role: role.to_string(),
        company: company.to_string(),
        items,
        grounded_docs: grounded_docs.to_vec(),
    }
}

/// Generates a full Role + JD + Resume/RAG-grounded Question & Model Answer deck for Self-Practice & Model Testing.
pub async fn generate_practice_deck_with_ai(
    storage: &StorageManager,
    ai: &AiOrchestrator,
    topic: Option<String>,
    difficulty: Option<String>,
    count: Option<usize>,
) -> Result<PracticeDeckPayload, String> {
    let settings = storage.get_settings();
    let role = resolve_target_role(&settings);
    let company = settings.setup_company.trim().to_string();
    let topic_str = topic.unwrap_or_default().trim().to_string();
    let diff_str = difficulty
        .filter(|d| !d.trim().is_empty())
        .unwrap_or_else(|| "Mid-Senior".to_string());
    let q_count = count.unwrap_or(5).clamp(3, 8);

    let query_seed = format!(
        "{} {} {} {} {}",
        role,
        company,
        topic_str,
        settings.setup_techs.join(" "),
        settings.setup_jd.chars().take(400).collect::<String>()
    );
    let (resume_ctx, rag) = gather_role_jd_rag_context(storage, &settings, &query_seed).await;

    let sys = "You are a senior interview coach preparing high-impact questions AND concise, natural, speakable model answers tailored strictly to the candidate's target role, Job Description, and uploaded documents. Respond with STRICT valid JSON only (no markdown fences): {\"items\":[{\"question\":\"...\",\"category\":\"Role & JD|Technical|Behavioral · STAR|System Design\",\"modelAnswer\":\"Speakable first-person answer ready to say aloud (4-6 clear sentences or bullets).\",\"keyPoints\":[\"...\"]}]}.";
    let mut user = format!(
        "Target Role: {role}\nDifficulty: {diff_str}\nRequested Questions: {q_count}\n"
    );
    if !company.is_empty() {
        user.push_str(&format!("Company: {company}\n"));
    }
    if !settings.setup_techs.is_empty() {
        user.push_str(&format!("Tech Stack: {}\n", settings.setup_techs.join(", ")));
    }
    if !settings.setup_jd.trim().is_empty() {
        let jd_clip: String = settings.setup_jd.trim().chars().take(2400).collect();
        user.push_str(&format!("Job Description:\n{jd_clip}\n\n"));
    }
    if !topic_str.is_empty() {
        user.push_str(&format!("Focus Topic: {topic_str}\n"));
    }
    if !resume_ctx.is_empty() {
        let r_clip: String = resume_ctx.chars().take(1200).collect();
        user.push_str(&format!("Candidate Resume Context:\n{r_clip}\n\n"));
    }
    if !rag.context_block.is_empty() {
        let rag_clip: String = rag.context_block.chars().take(2200).collect();
        user.push_str(&format!("Uploaded Study Material / RAG Excerpts:\n{rag_clip}\n\n"));
    }
    user.push_str(&format!(
        "Create {q_count} realistic, distinct interview questions covering the Role & JD requirements (mix Technical, Role/JD scenario, and Behavioral/STAR) — each with a clear, confident first-person modelAnswer the candidate can study or speak aloud."
    ));

    let raw = ai.complete_prompt(&settings, sys, &user, Some(2200)).await?;
    Ok(parse_practice_deck_json(
        &raw,
        &role,
        &company,
        &rag.matched_docs,
    ))
}

pub async fn generate_mock_question_with_ai(
    storage: &StorageManager,
    ai: &AiOrchestrator,
    topic: Option<String>,
    difficulty: Option<String>,
) -> Result<MockQuestionPayload, String> {
    let settings = storage.get_settings();
    let role = resolve_target_role(&settings);
    let company = settings.setup_company.trim().to_string();
    let topic_str = topic.unwrap_or_default().trim().to_string();
    let diff_str = difficulty
        .filter(|d| !d.trim().is_empty())
        .unwrap_or_else(|| "Mid-Senior".to_string());

    let query_seed = format!(
        "{} {} {} {}",
        role,
        company,
        topic_str,
        settings.setup_techs.join(" ")
    );
    let (resume_ctx, rag) = gather_role_jd_rag_context(storage, &settings, &query_seed).await;

    let sys = "You are a senior technical & behavioral interviewer creating realistic single interview questions. Respond with STRICT valid JSON only (no markdown fences) having exact keys: {\"question\":\"...\",\"category\":\"Technical|Behavioral|System Design\",\"hint\":\"...\",\"expectedPoints\":[\"...\"]}.";
    let mut user = format!("Target Role: {role}\nDifficulty: {diff_str}\n");
    if !company.is_empty() {
        user.push_str(&format!("Company: {company}\n"));
    }
    if !settings.setup_jd.trim().is_empty() {
        let jd_clip: String = settings.setup_jd.trim().chars().take(1200).collect();
        user.push_str(&format!("Job Description Excerpt:\n{jd_clip}\n\n"));
    }
    if !topic_str.is_empty() {
        user.push_str(&format!("Focus Topic: {topic_str}\n"));
    }
    if !resume_ctx.is_empty() {
        let r_clip: String = resume_ctx.chars().take(1200).collect();
        user.push_str(&format!("Candidate Resume Context:\n{r_clip}\n\n"));
    }
    if !rag.context_block.is_empty() {
        let rag_clip: String = rag.context_block.chars().take(1800).collect();
        user.push_str(&format!("Study Material / RAG Excerpts:\n{rag_clip}\n\n"));
    }
    user.push_str("Ask ONE sharp, realistic interview question grounded in the candidate's target role and uploaded documents when available.");

    let raw = ai.complete_prompt(&settings, sys, &user, Some(700)).await?;
    let parsed = extract_json_object(&raw)
        .and_then(|j| serde_json::from_str::<Value>(&j).ok())
        .unwrap_or_else(|| {
            json!({
                "question": raw.trim(),
                "category": "Interview Question",
                "hint": "",
                "expectedPoints": []
            })
        });

    let q_text = parsed
        .get("question")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(raw.trim())
        .to_string();
    let cat = parsed
        .get("category")
        .and_then(|v| v.as_str())
        .unwrap_or("Interview Question")
        .to_string();
    let hint = parsed
        .get("hint")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let pts = parsed
        .get("expectedPoints")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();

    Ok(MockQuestionPayload {
        question: q_text,
        category: cat,
        hint,
        expected_points: pts,
        grounded_docs: rag.matched_docs,
    })
}

pub async fn evaluate_qa_with_ai(
    storage: &StorageManager,
    ai: &AiOrchestrator,
    question: &str,
    candidate_answer: &str,
    delivery: Option<&DeliveryMetrics>,
    video: Option<&VideoBehaviorSummary>,
    rag_docs: &[String],
) -> Result<QaAiEvaluation, String> {
    let settings = storage.get_settings();
    let (resume_ctx, refs_arc, fts5) = {
        let rc = storage
            .resume_docs
            .lock()
            .ok()
            .map(|d| build_resume_context(&d, question))
            .unwrap_or_default();
        let refs = storage.get_reference_docs_arc();
        let fts = if settings.rag_enabled && !refs.is_empty() {
            Some(storage.search_fts5_scores(question, 20))
        } else {
            None
        };
        (rc, refs, fts)
    };
    let ref_slice: Vec<&crate::models::ParsedReferenceDoc> =
        refs_arc.iter().map(|d| d.as_ref()).collect();
    let rag = if settings.rag_enabled && !ref_slice.is_empty() {
        retrieve_enterprise_rag_refs(
            &storage.data_dir,
            &settings,
            &ref_slice,
            fts5.as_ref(),
            question,
            &settings.setup_techs,
        )
        .await
    } else {
        Default::default()
    };

    let sys = "You are a strict, fair interview performance coach. Evaluate the candidate's spoken answer objectively using evidence only. Never infer nervousness or competence from facial appearance alone—only cite objective measurements given. Output STRICT JSON only with keys: {\"overallScore\":0-100,\"relevanceScore\":0-100,\"technicalAccuracyScore\":0-100,\"clarityScore\":0-100,\"starStructureScore\":0-100,\"ragGroundingPct\":0-100,\"answeredQuestion\":true|false,\"strengths\":[...],\"gaps\":[...],\"coachTip\":\"...\",\"improvedSampleAnswer\":\"...\"}.";

    let del_json = serde_json::to_value(delivery).unwrap_or(Value::Null);
    let vid_json = serde_json::to_value(video).unwrap_or(Value::Null);
    let mut user = format!(
        "Question: {question}\n\nCandidate Spoken Transcript:\n{candidate_answer}\n\nSpeaking Delivery Telemetry: {del_json}\nVideo Behavior Telemetry: {vid_json}\nRAG Docs Referenced: {:?}\n",
        rag_docs
    );
    if !resume_ctx.is_empty() {
        user.push_str(&format!(
            "\nCandidate Resume Context:\n{}\n",
            resume_ctx.chars().take(1000).collect::<String>()
        ));
    }
    if !rag.context_block.is_empty() {
        user.push_str(&format!(
            "\nReference Study Material Excerpts:\n{}\n",
            rag.context_block.chars().take(2000).collect::<String>()
        ));
    }

    let raw = ai.complete_prompt(&settings, sys, &user, Some(1200)).await?;
    let val = extract_json_object(&raw)
        .and_then(|j| serde_json::from_str::<Value>(&j).ok())
        .unwrap_or_else(|| json!({ "coachTip": raw.trim() }));

    let num_f = |k: &str, def: f32| -> f32 {
        val.get(k)
            .and_then(|v| v.as_f64())
            .map(|n| (n as f32).clamp(0.0, 100.0))
            .unwrap_or(def)
    };
    let str_vec = |k: &str| -> Vec<String> {
        val.get(k)
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };

    let rel = num_f("relevanceScore", 70.0);
    let tech = num_f("technicalAccuracyScore", 70.0);
    let clar = num_f(
        "clarityScore",
        delivery.map(|d| d.clarity_score).unwrap_or(75.0),
    );
    let star = num_f("starStructureScore", 68.0);
    let fallback_overall = ((rel + tech + clar + star) / 4.0 * 10.0).round() / 10.0;

    Ok(QaAiEvaluation {
        overall_score: num_f("overallScore", fallback_overall),
        relevance_score: rel,
        technical_accuracy_score: tech,
        clarity_score: clar,
        star_structure_score: star,
        rag_grounding_pct: num_f(
            "ragGroundingPct",
            if !rag.hits.is_empty() || !rag_docs.is_empty() { 70.0 } else { 0.0 },
        ),
        answered_question: val
            .get("answeredQuestion")
            .and_then(|v| v.as_bool())
            .unwrap_or(!candidate_answer.trim().is_empty()),
        strengths: str_vec("strengths"),
        gaps: str_vec("gaps"),
        coach_tip: val
            .get("coachTip")
            .and_then(|v| v.as_str())
            .unwrap_or("Tighten structure using Situation-Action-Result and concrete examples.")
            .to_string(),
        improved_sample_answer: val
            .get("improvedSampleAnswer")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
    })
}

/// Computes objective session-level analytics strictly from stored Q&A telemetry (zero fabrication).
pub fn compute_session_analytics(session: &InterviewSession) -> SessionAnalyticsReport {
    let mut qa_total = 0usize;
    let mut rag_grounded = 0usize;
    let mut wpm_vals = Vec::new();
    let mut clarity_vals = Vec::new();
    let mut total_fillers = 0usize;
    let mut total_pauses = 0usize;
    let mut eye_vals = Vec::new();
    let mut pos_vals = Vec::new();
    let mut vis_vals = Vec::new();
    let mut eng_vals = Vec::new();
    let mut qa_scores = Vec::new();

    for item in &session.qa {
        if item.question.as_deref().map(str::trim).is_some_and(|q| !q.is_empty()) {
            qa_total += 1;
            let hits = item.rag_hit_count.unwrap_or(0);
            let has_docs = item.rag_matched_docs.as_ref().is_some_and(|d| !d.is_empty());
            if hits > 0 || has_docs {
                rag_grounded += 1;
            }
        }
        if let Some(d) = &item.delivery {
            if d.word_count > 0 {
                wpm_vals.push(d.wpm);
                clarity_vals.push(d.clarity_score);
            }
            total_fillers += d.filler_count;
            total_pauses += d.long_pause_count;
        }
        if let Some(v) = &item.video {
            if v.enabled && v.frames_analyzed > 0 {
                eye_vals.push(v.eye_contact_pct);
                pos_vals.push(v.posture_stability_pct);
                vis_vals.push(v.face_visibility_pct);
                eng_vals.push(v.engagement_score);
            }
        }
        if let Some(ai) = &item.ai_review {
            qa_scores.push(ai.overall_score);
        }
    }

    let avg = |xs: &[f32]| -> f32 {
        if xs.is_empty() {
            0.0
        } else {
            ((xs.iter().sum::<f32>() / xs.len() as f32) * 10.0).round() / 10.0
        }
    };

    let rag_grounding_pct = if qa_total == 0 {
        0.0
    } else {
        ((rag_grounded as f32 / qa_total as f32) * 1000.0).round() / 10.0
    };
    let ai_usage_pct = if qa_total == 0 {
        0.0
    } else {
        ((100.0 - rag_grounding_pct).clamp(0.0, 100.0) * 10.0).round() / 10.0
    };

    let answer_quality_score = avg(&qa_scores);
    let speaking_delivery_score = avg(&clarity_vals);
    let body_language_score = avg(&eng_vals);

    let mut active_dims = Vec::new();
    if !qa_scores.is_empty() {
        active_dims.push(answer_quality_score);
    }
    if !clarity_vals.is_empty() {
        active_dims.push(speaking_delivery_score);
    }
    if !eng_vals.is_empty() {
        active_dims.push(body_language_score);
    }
    let overall_score = avg(&active_dims);

    SessionAnalyticsReport {
        overall_score,
        answer_quality_score,
        speaking_delivery_score,
        body_language_score,
        rag_grounding_pct,
        ai_usage_pct,
        avg_wpm: avg(&wpm_vals),
        total_fillers,
        total_long_pauses: total_pauses,
        eye_contact_pct: if eye_vals.is_empty() { None } else { Some(avg(&eye_vals)) },
        posture_stability_pct: if pos_vals.is_empty() { None } else { Some(avg(&pos_vals)) },
        face_visibility_pct: if vis_vals.is_empty() { None } else { Some(avg(&vis_vals)) },
        executive_summary: session
            .session_report
            .as_ref()
            .map(|r| r.executive_summary.clone())
            .unwrap_or_default(),
        strengths: session
            .session_report
            .as_ref()
            .map(|r| r.strengths.clone())
            .unwrap_or_default(),
        improvements: session
            .session_report
            .as_ref()
            .map(|r| r.improvements.clone())
            .unwrap_or_default(),
        practice_drills: session
            .session_report
            .as_ref()
            .map(|r| r.practice_drills.clone())
            .unwrap_or_default(),
        generated_at: Utc::now().to_rfc3339(),
        privacy_note: PRIVACY_NOTICE.to_string(),
    }
}

pub async fn generate_session_report_with_ai(
    storage: &StorageManager,
    ai: &AiOrchestrator,
    session_index: usize,
) -> Result<InterviewSession, String> {
    let mut sess = storage
        .get_session_by_index(session_index)
        .ok_or_else(|| "Selected session was not found.".to_string())?;
    if sess.qa.is_empty() {
        return Err("This session has no recorded questions or delivery metrics yet.".to_string());
    }

    let settings = storage.get_settings();
    let mut report = compute_session_analytics(&sess);

    let compact_items: Vec<Value> = sess
        .qa
        .iter()
        .take(18)
        .map(|it| {
            json!({
                "question": it.question.as_deref().unwrap_or(""),
                "candidateAnswer": it.candidate_answer.as_deref().unwrap_or(""),
                "ragDocs": it.rag_matched_docs.clone().unwrap_or_default(),
                "delivery": it.delivery,
                "video": it.video,
                "qaScore": it.ai_review.as_ref().map(|r| r.overall_score),
            })
        })
        .collect();

    let sys = "You are an executive interview performance coach. Based strictly on the recorded session telemetry and Q&A transcripts below, output STRICT JSON only: {\"executiveSummary\":\"...\",\"strengths\":[\"...\"],\"improvements\":[\"...\"],\"practiceDrills\":[\"...\"],\"answerQualityScore\":0-100}. Cite concrete numbers where available without guessing unseen behavior.";
    let user = format!(
        "Company: {}\nRole: {}\nObjective Metrics: overall={}, delivery={}, body={}, ragPct={}, wpm={}, fillers={}, pauses={}\nItems: {}",
        sess.company,
        sess.role,
        report.overall_score,
        report.speaking_delivery_score,
        report.body_language_score,
        report.rag_grounding_pct,
        report.avg_wpm,
        report.total_fillers,
        report.total_long_pauses,
        serde_json::to_string(&compact_items).unwrap_or_default()
    );

    let raw = ai.complete_prompt(&settings, sys, &user, Some(1000)).await?;
    let val = extract_json_object(&raw)
        .and_then(|j| serde_json::from_str::<Value>(&j).ok())
        .unwrap_or_else(|| json!({ "executiveSummary": raw.trim() }));

    let str_vec = |k: &str| -> Vec<String> {
        val.get(k)
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };

    if report.answer_quality_score == 0.0 {
        if let Some(aq) = val.get("answerQualityScore").and_then(|v| v.as_f64()) {
            report.answer_quality_score = (aq as f32).clamp(0.0, 100.0);
            if report.overall_score == 0.0 {
                report.overall_score = report.answer_quality_score;
            }
        }
    }
    report.executive_summary = val
        .get("executiveSummary")
        .and_then(|v| v.as_str())
        .unwrap_or(raw.trim())
        .to_string();
    report.strengths = str_vec("strengths");
    report.improvements = str_vec("improvements");
    report.practice_drills = str_vec("practiceDrills");
    report.generated_at = Utc::now().to_rfc3339();
    sess.session_report = Some(report);

    storage.save_session(sess.clone())?;
    Ok(sess)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::SessionQaItem;

    #[test]
    fn filler_counter_and_delivery_metrics_work() {
        let raw = "Um, basically I actually designed a cache that, you know, handled sort of 50k RPS without pauses.";
        let (total, map) = count_filler_words(raw);
        assert_eq!(total, 5);
        assert_eq!(map.get("um").copied(), Some(1));
        assert_eq!(map.get("basically").copied(), Some(1));
        assert_eq!(map.get("actually").copied(), Some(1));
        assert_eq!(map.get("you know").copied(), Some(1));
        assert_eq!(map.get("sort of").copied(), Some(1));

        let m = compute_delivery_metrics_pure(
            "I designed an idempotent queue using Redis streams and dead-letter retries.",
            5.5,
            4.8,
            0,
            &[-18.0, -17.5, -18.2, -16.8],
        );
        assert_eq!(m.word_count, 11);
        assert!(m.wpm > 100.0 && m.wpm < 140.0);
        assert_eq!(m.filler_count, 0);
        assert!(m.volume_stability_score >= 90.0);
        assert!(m.clarity_score >= 85.0);
    }

    #[test]
    fn speech_tracker_detects_long_pauses() {
        let mut t = SpeechDeliveryTracker::default();
        t.start(1000);
        t.on_audio_tick(1100, 0.08, -42.0);
        t.on_audio_tick(1600, 0.08, -42.0);
        t.push_transcript("Hello this is my answer.", true, 1600);
        // Enter silence then stay silent for 1.8s
        t.on_audio_tick(1700, 0.0001, -42.0);
        t.on_audio_tick(3600, 0.08, -42.0);
        let (txt, m) = t.stop(4000);
        assert_eq!(txt, "Hello this is my answer.");
        assert_eq!(m.long_pause_count, 1);
    }

    #[test]
    fn pfld_landmark_geometry_detects_center_vs_look_away() {
        let mut lm = vec![0.5f32; 136];
        // Center face: eyes at (0.30, 0.40) and (0.70, 0.40), nose at (0.50, 0.62)
        for idx in 36..42 {
            lm[idx * 2] = 0.30;
            lm[idx * 2 + 1] = 0.40;
        }
        for idx in 42..48 {
            lm[idx * 2] = 0.70;
            lm[idx * 2 + 1] = 0.40;
        }
        lm[30 * 2] = 0.50;
        lm[30 * 2 + 1] = 0.62;

        let center_obs = evaluate_face_landmarks([0.3, 0.2, 0.7, 0.8], &lm, 0.98);
        assert!(center_obs.face_visible);
        assert!(center_obs.eye_contact);

        // Turn head sharply to the side (nose shifted well past right eye ratio)
        lm[30 * 2] = 0.74;
        let away_obs = evaluate_face_landmarks([0.3, 0.2, 0.7, 0.8], &lm, 0.97);
        assert!(away_obs.face_visible);
        assert!(!away_obs.eye_contact);

        let mut vt = VideoBehaviorTracker::default();
        vt.record(center_obs);
        let fb = vt.record(away_obs);
        assert_eq!(fb.summary.frames_analyzed, 2);
        assert_eq!(fb.summary.look_away_events, 1);
        assert_eq!(fb.summary.eye_contact_pct, 50.0);
    }

    #[test]
    fn session_analytics_aggregates_rag_and_delivery() {
        let sess = InterviewSession {
            id: 10,
            name: "Acme".into(),
            date: "2026-12-20T10:00:00Z".into(),
            role: "Rust Eng".into(),
            company: "Acme".into(),
            qa: vec![
                SessionQaItem {
                    question: Some("Q1".into()),
                    answer: Some("A1".into()),
                    rag_hit_count: Some(2),
                    rag_matched_docs: Some(vec!["guide.pdf".into()]),
                    rag_confidence: Some("high".into()),
                    delivery: Some(DeliveryMetrics {
                        word_count: 40,
                        wpm: 140.0,
                        filler_count: 1,
                        long_pause_count: 0,
                        clarity_score: 90.0,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                SessionQaItem {
                    question: Some("Q2".into()),
                    answer: Some("A2".into()),
                    rag_hit_count: Some(0),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let rep = compute_session_analytics(&sess);
        assert_eq!(rep.rag_grounding_pct, 50.0);
        assert_eq!(rep.ai_usage_pct, 50.0);
        assert_eq!(rep.avg_wpm, 140.0);
        assert_eq!(rep.total_fillers, 1);
        assert!(rep.eye_contact_pct.is_none());
    }

    #[test]
    fn practice_deck_parser_and_role_resolution_work() {
        let mut s = AppSettings::default();
        s.setup_role = "Custom".into();
        s.setup_custom_role = "  Principal Salesforce Architect  ".into();
        assert_eq!(resolve_target_role(&s), "Principal Salesforce Architect");

        let raw_json = r#"```json
        {"items":[
          {"question":"How do you handle SOQL 101 limits?","category":"Role & JD","modelAnswer":"I bulkify triggers using maps and queueables.","keyPoints":["Use Sets/Maps","Avoid queries in loops"]},
          {"question":"Describe a production outage you fixed.","category":"Behavioral · STAR","modelAnswer":"When API latency spiked 5x, I profiled connection pooling and fixed leak.","keyPoints":["Metric impact"]}
        ]}
        ```"#;
        let deck = parse_practice_deck_json(raw_json, "Salesforce Architect", "Acme", &["apex_guide.pdf".into()]);
        assert_eq!(deck.items.len(), 2);
        assert_eq!(deck.items[0].category, "Role & JD");
        assert!(deck.items[0].model_answer.contains("bulkify"));
        assert_eq!(deck.items[0].key_points.len(), 2);
        assert_eq!(deck.items[0].grounded_docs, vec!["apex_guide.pdf"]);
    }
}
