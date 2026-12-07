#![allow(dead_code)]

use std::f64::consts::{PI, SQRT_2};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use serde::{Deserialize, Serialize};

pub const EQ_BAND_COUNT: usize = 10;
pub const EQ_FREQUENCIES_HZ: [f32; 10] = [
    32.0, 64.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0,
];
pub const EQ_BAND_LABELS: [&str; 10] = [
    "32", "64", "125", "250", "500", "1k", "2k", "4k", "8k", "16k",
];
pub const EQ_MIN_DB: f32 = -12.0;
pub const EQ_MAX_DB: f32 = 12.0;
pub const EQ_PREAMP_MIN_DB: f32 = -12.0;
pub const EQ_PREAMP_MAX_DB: f32 = 12.0;

const PEAKING_Q: f64 = 1.41;
const PRESET_MATCH_EPSILON_DB: f32 = 0.05;
const RAMP_SECS: f32 = 0.015;
const CONTROL_BLOCK_FRAMES: usize = 32;
const SOFT_LIMIT_KNEE: f32 = 0.95;
const DENORMAL_FLUSH_THRESHOLD: f64 = 1e-25;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EqPreset {
    #[default]
    Flat,
    BassBoost,
    Electronic,
    Vocal,
    Acoustic,
    LateNight,
    TrebleBoost,
    Custom,
}

impl EqPreset {
    pub const PRESET_CHOICES: [Self; 7] = [
        Self::Flat,
        Self::BassBoost,
        Self::Electronic,
        Self::Vocal,
        Self::Acoustic,
        Self::LateNight,
        Self::TrebleBoost,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Flat => "flat",
            Self::BassBoost => "bass_boost",
            Self::Electronic => "electronic",
            Self::Vocal => "vocal",
            Self::Acoustic => "acoustic",
            Self::LateNight => "late_night",
            Self::TrebleBoost => "treble_boost",
            Self::Custom => "custom",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Flat => "Flat",
            Self::BassBoost => "Bass Boost",
            Self::Electronic => "Electronic",
            Self::Vocal => "Vocal",
            Self::Acoustic => "Acoustic",
            Self::LateNight => "Late Night",
            Self::TrebleBoost => "Treble Boost",
            Self::Custom => "Custom",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::Flat => "Flat",
            Self::BassBoost => "Bass",
            Self::Electronic => "Electronic",
            Self::Vocal => "Vocal",
            Self::Acoustic => "Acoustic",
            Self::LateNight => "Late Night",
            Self::TrebleBoost => "Treble",
            Self::Custom => "Custom",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        let mut normalized = String::with_capacity(name.len());
        let mut last_was_sep = true;
        for ch in name.trim().chars() {
            if ch.is_ascii_alphanumeric() {
                normalized.push(ch.to_ascii_lowercase());
                last_was_sep = false;
            } else if (ch == '_' || ch == '-' || ch.is_whitespace()) && !last_was_sep {
                normalized.push('_');
                last_was_sep = true;
            }
        }
        let key = normalized.trim_end_matches('_');
        match key {
            "flat" => Some(Self::Flat),
            "bass_boost" | "bassboost" | "bass" => Some(Self::BassBoost),
            "electronic" => Some(Self::Electronic),
            "vocal" => Some(Self::Vocal),
            "acoustic" => Some(Self::Acoustic),
            "late_night" | "latenight" => Some(Self::LateNight),
            "treble_boost" | "trebleboost" | "treble" => Some(Self::TrebleBoost),
            "custom" => Some(Self::Custom),
            _ => None,
        }
    }

    pub fn bands(self) -> [f32; EQ_BAND_COUNT] {
        match self {
            Self::Flat => [0.0; EQ_BAND_COUNT],
            Self::BassBoost => [5.5, 6.0, 4.0, 2.0, 0.5, 0.0, 0.0, 0.0, 0.5, 0.5],
            Self::Electronic => [4.5, 3.5, 1.5, 0.0, -1.5, 1.0, 2.5, 3.5, 4.0, 3.0],
            Self::Vocal => [-2.0, -1.5, -0.5, 1.5, 3.0, 3.5, 3.0, 1.5, 0.5, -0.5],
            Self::Acoustic => [2.0, 1.5, 1.0, 0.5, 1.5, 1.5, 2.0, 2.5, 2.0, 1.0],
            Self::LateNight => [2.5, 2.0, 1.0, 0.0, -0.5, -0.5, 0.0, -1.0, -2.0, -3.0],
            Self::TrebleBoost => [0.0, 0.0, 0.0, 0.0, 0.5, 1.0, 2.5, 4.0, 5.5, 6.0],
            Self::Custom => [0.0; EQ_BAND_COUNT],
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EqSettings {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub preset: EqPreset,
    #[serde(default)]
    pub bands: [f32; EQ_BAND_COUNT],
    #[serde(default)]
    pub preamp_db: f32,
}

impl Default for EqSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            preset: EqPreset::Flat,
            bands: [0.0; EQ_BAND_COUNT],
            preamp_db: 0.0,
        }
    }
}

impl EqSettings {
    pub fn normalized(&self) -> Self {
        let mut bands = [0.0f32; EQ_BAND_COUNT];
        for (dst, &src) in bands.iter_mut().zip(self.bands.iter()) {
            *dst = sanitize_db(src, EQ_MIN_DB, EQ_MAX_DB);
        }
        let preamp_db = sanitize_db(self.preamp_db, EQ_PREAMP_MIN_DB, EQ_PREAMP_MAX_DB);
        let preset = infer_preset(&bands);
        Self {
            enabled: self.enabled,
            preset,
            bands,
            preamp_db,
        }
    }

    pub fn is_flat(&self) -> bool {
        let preamp_flat =
            self.preamp_db.is_finite() && self.preamp_db.abs() < PRESET_MATCH_EPSILON_DB;
        preamp_flat
            && self
                .bands
                .iter()
                .all(|&b| b.is_finite() && b.abs() < PRESET_MATCH_EPSILON_DB)
    }

    pub fn apply_preset(&mut self, preset: EqPreset) {
        self.preset = preset;
        if preset != EqPreset::Custom {
            self.bands = preset.bands();
        }
        if preset != EqPreset::Flat {
            self.enabled = true;
        }
    }

    pub fn set_band(&mut self, index: usize, db: f32) {
        if index >= EQ_BAND_COUNT {
            return;
        }
        let clamped = sanitize_db(db, EQ_MIN_DB, EQ_MAX_DB);
        self.bands[index] = clamped;
        self.preset = infer_preset(&self.bands);
        if clamped.abs() > PRESET_MATCH_EPSILON_DB {
            self.enabled = true;
        }
    }

    pub fn reset_flat(&mut self) {
        self.bands = [0.0; EQ_BAND_COUNT];
        self.preamp_db = 0.0;
        self.preset = EqPreset::Flat;
    }

    pub fn response_db(&self, freq_hz: f32, sample_rate: f32) -> f32 {
        if !self.enabled {
            return 0.0;
        }
        self.curve_response_db(freq_hz, sample_rate)
    }

    pub fn curve_response_db(&self, freq_hz: f32, sample_rate: f32) -> f32 {
        let fs = sanitize_sample_rate(sample_rate);
        let freq = if freq_hz.is_finite() {
            f64::from(freq_hz).clamp(0.0, 0.5 * fs)
        } else {
            0.0
        };
        let omega = 2.0 * PI * freq / fs;
        let cos1 = omega.cos();
        let sin1 = omega.sin();
        let cos2 = 2.0 * cos1 * cos1 - 1.0;
        let sin2 = 2.0 * sin1 * cos1;

        let mut total_db = f64::from(sanitize_db(
            self.preamp_db,
            EQ_PREAMP_MIN_DB,
            EQ_PREAMP_MAX_DB,
        ));
        for (idx, &band_db) in self.bands.iter().enumerate() {
            let coeffs = design_band_biquad(idx, band_db, fs);
            let mag_sq = coeffs.magnitude_squared(cos1, sin1, cos2, sin2);
            total_db += 10.0 * mag_sq.max(1e-24).log10();
        }
        total_db as f32
    }
}

#[derive(Clone)]
pub struct EqHandle {
    settings: Arc<Mutex<EqSettings>>,
    version: Arc<AtomicU64>,
}

impl EqHandle {
    pub fn new(initial: EqSettings) -> Self {
        Self {
            settings: Arc::new(Mutex::new(initial.normalized())),
            version: Arc::new(AtomicU64::new(1)),
        }
    }

    pub fn get(&self) -> EqSettings {
        self.settings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn set(&self, settings: EqSettings) {
        let normalized = settings.normalized();
        let mut guard = self.settings.lock().unwrap_or_else(PoisonError::into_inner);
        *guard = normalized;
        self.version.fetch_add(1, Ordering::Release);
    }

    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Acquire)
    }
}

#[derive(Clone, Copy, Debug)]
struct BiquadCoeffs {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
}

impl BiquadCoeffs {
    const IDENTITY: Self = Self {
        b0: 1.0,
        b1: 0.0,
        b2: 0.0,
        a1: 0.0,
        a2: 0.0,
    };

    #[inline]
    fn magnitude_squared(&self, cos1: f64, sin1: f64, cos2: f64, sin2: f64) -> f64 {
        let num_re = self.b0 + self.b1 * cos1 + self.b2 * cos2;
        let num_im = -(self.b1 * sin1 + self.b2 * sin2);
        let den_re = 1.0 + self.a1 * cos1 + self.a2 * cos2;
        let den_im = -(self.a1 * sin1 + self.a2 * sin2);
        let den_sq = den_re * den_re + den_im * den_im;
        if den_sq <= 1e-30 {
            1.0
        } else {
            (num_re * num_re + num_im * num_im) / den_sq
        }
    }
}

pub struct EqProcessor {
    sample_rate: f64,
    channels: usize,
    coeffs: [BiquadCoeffs; EQ_BAND_COUNT],
    z1: Vec<f64>,
    z2: Vec<f64>,
    current_bands: [f32; EQ_BAND_COUNT],
    target_bands: [f32; EQ_BAND_COUNT],
    current_preamp_db: f32,
    target_preamp_db: f32,
    current_wet: f32,
    target_wet: f32,
    remaining_ramp_frames: usize,
}

impl EqProcessor {
    pub fn new(sample_rate: f32, channels: usize, initial: &EqSettings) -> Self {
        let fs = sanitize_sample_rate(sample_rate);
        let ch = channels.max(1);
        let norm = initial.normalized();
        let wet = if norm.enabled { 1.0 } else { 0.0 };
        let mut proc = Self {
            sample_rate: fs,
            channels: ch,
            coeffs: [BiquadCoeffs::IDENTITY; EQ_BAND_COUNT],
            z1: vec![0.0; ch * EQ_BAND_COUNT],
            z2: vec![0.0; ch * EQ_BAND_COUNT],
            current_bands: norm.bands,
            target_bands: norm.bands,
            current_preamp_db: norm.preamp_db,
            target_preamp_db: norm.preamp_db,
            current_wet: wet,
            target_wet: wet,
            remaining_ramp_frames: 0,
        };
        proc.recompute_all_coeffs();
        proc
    }

    pub fn reconfigure(&mut self, sample_rate: f32, channels: usize) {
        let fs = sanitize_sample_rate(sample_rate);
        let ch = channels.max(1);
        if (self.sample_rate - fs).abs() <= 0.5 && self.channels == ch {
            return;
        }
        self.sample_rate = fs;
        self.channels = ch;
        let state_len = ch * EQ_BAND_COUNT;
        self.z1.clear();
        self.z1.resize(state_len, 0.0);
        self.z2.clear();
        self.z2.resize(state_len, 0.0);
        self.recompute_all_coeffs();
    }

    pub fn reset_state(&mut self) {
        self.z1.fill(0.0);
        self.z2.fill(0.0);
    }

    pub fn update_target(&mut self, settings: &EqSettings) {
        let norm = settings.normalized();
        let next_wet = if norm.enabled { 1.0 } else { 0.0 };

        if self.current_wet == 0.0 && next_wet == 0.0 {
            self.current_bands = norm.bands;
            self.target_bands = norm.bands;
            self.current_preamp_db = norm.preamp_db;
            self.target_preamp_db = norm.preamp_db;
            self.target_wet = 0.0;
            self.remaining_ramp_frames = 0;
            self.recompute_all_coeffs();
            return;
        }

        // Clear stale filter history when emerging from a full bypass so wet ramps in cleanly.
        if self.current_wet == 0.0 && next_wet > 0.0 {
            self.current_bands = norm.bands;
            self.current_preamp_db = norm.preamp_db;
            self.recompute_all_coeffs();
            self.reset_state();
        }

        let changed = self.target_bands != norm.bands
            || (self.target_preamp_db - norm.preamp_db).abs() > 1e-6
            || (self.target_wet - next_wet).abs() > 1e-6;

        self.target_bands = norm.bands;
        self.target_preamp_db = norm.preamp_db;
        self.target_wet = next_wet;

        if changed {
            self.remaining_ramp_frames = self.ramp_frames();
        }
    }

    pub fn process_interleaved(&mut self, pcm: &mut [f32]) {
        if self.channels == 0 || pcm.is_empty() {
            return;
        }
        if self.current_wet == 0.0 && self.target_wet == 0.0 {
            return;
        }

        let channels = self.channels;
        let total_frames = pcm.len() / channels;
        let mut frame_offset = 0usize;

        while frame_offset < total_frames {
            let block_frames = (total_frames - frame_offset).min(CONTROL_BLOCK_FRAMES);

            let wet_start = self.current_wet;
            let preamp_start = db_to_linear(self.current_preamp_db);

            let mut bands_changed = false;
            if self.remaining_ramp_frames > 0 {
                let step_frames = block_frames.min(self.remaining_ramp_frames);
                let t = step_frames as f32 / self.remaining_ramp_frames as f32;
                self.remaining_ramp_frames -= step_frames;

                if self.remaining_ramp_frames == 0 {
                    if self.current_bands != self.target_bands {
                        self.current_bands = self.target_bands;
                        bands_changed = true;
                    }
                    self.current_preamp_db = self.target_preamp_db;
                    self.current_wet = self.target_wet;
                } else {
                    for i in 0..EQ_BAND_COUNT {
                        let diff = self.target_bands[i] - self.current_bands[i];
                        if diff.abs() > 1e-6 {
                            self.current_bands[i] += diff * t;
                            bands_changed = true;
                        }
                    }
                    self.current_preamp_db += (self.target_preamp_db - self.current_preamp_db) * t;
                    self.current_wet += (self.target_wet - self.current_wet) * t;
                }
            }

            if bands_changed {
                self.recompute_all_coeffs();
            }

            let wet_end = self.current_wet;
            let preamp_end = db_to_linear(self.current_preamp_db);
            let inv_block = 1.0 / block_frames as f32;

            for f in 0..block_frames {
                let frac = (f + 1) as f32 * inv_block;
                let wet = wet_start + (wet_end - wet_start) * frac;
                let preamp_gain = f64::from(preamp_start + (preamp_end - preamp_start) * frac);
                let base = (frame_offset + f) * channels;

                for ch in 0..channels {
                    let dry = pcm[base + ch];
                    let dry_clean = if dry.is_finite() { dry } else { 0.0 };
                    let mut x = f64::from(dry_clean) * preamp_gain;

                    let state_base = ch * EQ_BAND_COUNT;
                    for band in 0..EQ_BAND_COUNT {
                        let c = &self.coeffs[band];
                        let state_idx = state_base + band;
                        let z1 = self.z1[state_idx];
                        let z2 = self.z2[state_idx];
                        let y = c.b0 * x + z1;
                        let next_z1 = c.b1 * x - c.a1 * y + z2;
                        let next_z2 = c.b2 * x - c.a2 * y;
                        self.z1[state_idx] = if next_z1.abs() < DENORMAL_FLUSH_THRESHOLD {
                            0.0
                        } else {
                            next_z1
                        };
                        self.z2[state_idx] = if next_z2.abs() < DENORMAL_FLUSH_THRESHOLD {
                            0.0
                        } else {
                            next_z2
                        };
                        x = y;
                    }

                    let wet_sample = soft_limit(x as f32);
                    pcm[base + ch] = if wet >= 1.0 - 1e-6 {
                        wet_sample
                    } else if wet <= 1e-6 {
                        dry_clean
                    } else {
                        dry_clean * (1.0 - wet) + wet_sample * wet
                    };
                }
            }

            frame_offset += block_frames;

            if self.current_wet == 0.0 && self.target_wet == 0.0 {
                break;
            }
        }
    }

    fn ramp_frames(&self) -> usize {
        ((self.sample_rate as f32 * RAMP_SECS).round() as usize).max(1)
    }

    fn recompute_all_coeffs(&mut self) {
        for (idx, &band_db) in self.current_bands.iter().enumerate() {
            self.coeffs[idx] = design_band_biquad(idx, band_db, self.sample_rate);
        }
    }
}

fn sanitize_db(value: f32, min: f32, max: f32) -> f32 {
    if value.is_finite() {
        value.clamp(min, max)
    } else {
        0.0
    }
}

fn sanitize_sample_rate(sample_rate: f32) -> f64 {
    if sample_rate.is_finite() && sample_rate >= 8_000.0 {
        f64::from(sample_rate)
    } else {
        48_000.0
    }
}

fn infer_preset(bands: &[f32; EQ_BAND_COUNT]) -> EqPreset {
    for preset in EqPreset::PRESET_CHOICES {
        let target = preset.bands();
        if bands
            .iter()
            .zip(target.iter())
            .all(|(a, b)| (a - b).abs() <= PRESET_MATCH_EPSILON_DB)
        {
            return preset;
        }
    }
    EqPreset::Custom
}

#[inline]
fn db_to_linear(db: f32) -> f32 {
    10.0f32.powf(db / 20.0)
}

#[inline]
fn soft_limit(sample: f32) -> f32 {
    if !sample.is_finite() {
        return 0.0;
    }
    let abs = sample.abs();
    if abs <= SOFT_LIMIT_KNEE {
        sample
    } else {
        const CEILING_SPAN: f32 = 0.049_9;
        let limited =
            SOFT_LIMIT_KNEE + CEILING_SPAN * ((abs - SOFT_LIMIT_KNEE) / CEILING_SPAN).tanh();
        sample.signum() * limited
    }
}

fn design_band_biquad(band_index: usize, gain_db: f32, sample_rate: f64) -> BiquadCoeffs {
    let db = f64::from(sanitize_db(gain_db, EQ_MIN_DB, EQ_MAX_DB));
    if db.abs() < 1e-6 {
        return BiquadCoeffs::IDENTITY;
    }

    let freq_hz = f64::from(EQ_FREQUENCIES_HZ[band_index]).clamp(10.0, 0.45 * sample_rate);
    let a = 10.0_f64.powf(db / 40.0);
    let w0 = 2.0 * PI * freq_hz / sample_rate;
    let cos_w0 = w0.cos();
    let sin_w0 = w0.sin();

    let (b0, b1, b2, a0, a1, a2) = if band_index == 0 {
        // RBJ Low-Shelf with S = 1.0 (Q = 1 / sqrt(2) ≈ 0.7071).
        let alpha = sin_w0 / SQRT_2;
        let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;
        (
            a * ((a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha),
            2.0 * a * ((a - 1.0) - (a + 1.0) * cos_w0),
            a * ((a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha),
            (a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha,
            -2.0 * ((a - 1.0) + (a + 1.0) * cos_w0),
            (a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha,
        )
    } else if band_index == EQ_BAND_COUNT - 1 {
        // RBJ High-Shelf with S = 1.0 (Q = 1 / sqrt(2) ≈ 0.7071).
        let alpha = sin_w0 / SQRT_2;
        let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;
        (
            a * ((a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha),
            -2.0 * a * ((a - 1.0) + (a + 1.0) * cos_w0),
            a * ((a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha),
            (a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha,
            2.0 * ((a - 1.0) - (a + 1.0) * cos_w0),
            (a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha,
        )
    } else {
        // RBJ Peaking EQ with Q = 1.41.
        let alpha = sin_w0 / (2.0 * PEAKING_Q);
        (
            1.0 + alpha * a,
            -2.0 * cos_w0,
            1.0 - alpha * a,
            1.0 + alpha / a,
            -2.0 * cos_w0,
            1.0 - alpha / a,
        )
    };

    if a0.abs() <= 1e-24 || !a0.is_finite() {
        return BiquadCoeffs::IDENTITY;
    }

    let inv_a0 = 1.0 / a0;
    BiquadCoeffs {
        b0: b0 * inv_a0,
        b1: b1 * inv_a0,
        b2: b2 * inv_a0,
        a1: a1 * inv_a0,
        a2: a2 * inv_a0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn measure_sine_gain_db(settings: &EqSettings, freq_hz: f32, sample_rate: f32) -> f32 {
        let frames = (sample_rate * 0.5) as usize;
        let channels = 2usize;
        let amplitude = 0.05f32;
        let mut pcm = Vec::with_capacity(frames * channels);
        for n in 0..frames {
            let phase = 2.0 * std::f32::consts::PI * freq_hz * (n as f32) / sample_rate;
            let sample = amplitude * phase.sin();
            pcm.push(sample);
            pcm.push(sample);
        }
        let original = pcm.clone();

        let mut proc = EqProcessor::new(sample_rate, channels, settings);
        proc.process_interleaved(&mut pcm);

        let settle_start = (frames / 2) * channels;
        let in_energy: f64 = original[settle_start..]
            .iter()
            .map(|&s| f64::from(s) * f64::from(s))
            .sum();
        let out_energy: f64 = pcm[settle_start..]
            .iter()
            .map(|&s| f64::from(s) * f64::from(s))
            .sum();
        (10.0 * (out_energy / in_energy).log10()) as f32
    }

    #[test]
    fn flat_response_is_unity_gain() {
        let settings = EqSettings {
            enabled: true,
            ..EqSettings::default()
        };
        assert!(settings.is_flat());

        for &freq in &[20.0, 32.0, 64.0, 125.0, 500.0, 1000.0, 4000.0, 12000.0, 18000.0] {
            let db = settings.curve_response_db(freq, 48_000.0);
            assert!(
                db.abs() < 1e-4,
                "expected 0 dB at {freq} Hz for flat EQ, got {db} dB"
            );
        }

        let sample_rate = 48_000.0;
        let frames = 2048;
        let mut pcm = Vec::with_capacity(frames * 2);
        for n in 0..frames {
            let t = n as f32 / sample_rate;
            let l = 0.4 * (2.0 * std::f32::consts::PI * 100.0 * t).sin()
                + 0.3 * (2.0 * std::f32::consts::PI * 3000.0 * t).sin();
            let r = 0.4 * (2.0 * std::f32::consts::PI * 440.0 * t).sin()
                + 0.3 * (2.0 * std::f32::consts::PI * 8000.0 * t).sin();
            pcm.push(l);
            pcm.push(r);
        }
        let expected = pcm.clone();

        let mut proc = EqProcessor::new(sample_rate, 2, &settings);
        proc.process_interleaved(&mut pcm);

        let max_err = pcm
            .iter()
            .zip(expected.iter())
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(
            max_err < 1e-5,
            "flat EQ altered PCM by {max_err} (expected < 1e-5)"
        );
    }

    #[test]
    fn bass_boost_boosts_lows_and_preserves_4khz() {
        let mut settings = EqSettings::default();
        settings.apply_preset(EqPreset::BassBoost);
        assert!(settings.enabled);
        assert_eq!(settings.preset, EqPreset::BassBoost);

        let sample_rate = 48_000.0;
        let analytical_64 = settings.response_db(64.0, sample_rate);
        let analytical_4k = settings.response_db(4000.0, sample_rate);
        assert!(
            analytical_64 > 4.5,
            "expected analytical BassBoost > +4.5 dB at 64 Hz, got {analytical_64} dB"
        );
        assert!(
            analytical_4k.abs() <= 1.0,
            "expected analytical BassBoost within ±1.0 dB at 4 kHz, got {analytical_4k} dB"
        );

        let measured_64 = measure_sine_gain_db(&settings, 64.0, sample_rate);
        let measured_4k = measure_sine_gain_db(&settings, 4000.0, sample_rate);
        assert!(
            measured_64 > 4.5,
            "expected measured BassBoost > +4.5 dB at 64 Hz, got {measured_64} dB"
        );
        assert!(
            measured_4k.abs() <= 1.0,
            "expected measured BassBoost within ±1.0 dB at 4 kHz, got {measured_4k} dB"
        );
        assert!(
            (measured_64 - analytical_64).abs() < 0.25,
            "64 Hz RMS ({measured_64} dB) diverged from analytical ({analytical_64} dB)"
        );
        assert!(
            (measured_4k - analytical_4k).abs() < 0.25,
            "4 kHz RMS ({measured_4k} dB) diverged from analytical ({analytical_4k} dB)"
        );
    }

    #[test]
    fn stereo_pcm_stability_and_soft_limiter() {
        let max_boost = EqSettings {
            enabled: true,
            preset: EqPreset::Custom,
            bands: [EQ_MAX_DB; EQ_BAND_COUNT],
            preamp_db: EQ_PREAMP_MAX_DB,
        };

        for &sample_rate in &[44_100.0f32, 48_000.0f32] {
            let mut proc = EqProcessor::new(sample_rate, 2, &max_boost);
            let frames = (sample_rate * 0.25) as usize;
            let mut pcm = Vec::with_capacity(frames * 2);
            for n in 0..frames {
                let t = n as f32 / sample_rate;
                let l = (2.0 * std::f32::consts::PI * 64.0 * t).sin();
                let r = (2.0 * std::f32::consts::PI * 1000.0 * t).sin();
                pcm.push(l);
                pcm.push(r);
            }

            proc.process_interleaved(&mut pcm);
            for &s in &pcm {
                assert!(s.is_finite(), "non-finite sample at {sample_rate} Hz: {s}");
                assert!(
                    s.abs() < 1.0,
                    "sample reached or exceeded [-1.0, 1.0] at {sample_rate} Hz: {s}"
                );
            }
            assert!(soft_limit(1000.0).abs() < 1.0);
            assert!(soft_limit(-1000.0).abs() < 1.0);

            // Toggle bypass off and back on mid-stream with a low-frequency tone and verify no jump spike.
            let mut bypass_settings = EqSettings::default();
            bypass_settings.apply_preset(EqPreset::BassBoost);
            let mut toggle_proc = EqProcessor::new(sample_rate, 2, &bypass_settings);
            let chunk_frames = 256;
            let mut prev_l = 0.0f32;
            let mut max_step = 0.0f32;
            let freq = 100.0f32;

            for chunk_idx in 0..20 {
                if chunk_idx == 6 {
                    bypass_settings.enabled = false;
                    toggle_proc.update_target(&bypass_settings);
                } else if chunk_idx == 13 {
                    bypass_settings.enabled = true;
                    toggle_proc.update_target(&bypass_settings);
                }

                let mut chunk = Vec::with_capacity(chunk_frames * 2);
                for i in 0..chunk_frames {
                    let n = chunk_idx * chunk_frames + i;
                    let phase = 2.0 * std::f32::consts::PI * freq * (n as f32) / sample_rate;
                    let s = 0.2 * phase.sin();
                    chunk.push(s);
                    chunk.push(s);
                }
                toggle_proc.process_interleaved(&mut chunk);

                for frame in chunk.as_chunks::<2>().0 {
                    assert!(frame[0].is_finite() && frame[1].is_finite());
                    assert!(frame[0].abs() < 1.0 && frame[1].abs() < 1.0);
                    let step = (frame[0] - prev_l).abs();
                    if chunk_idx >= 1 && step > max_step {
                        max_step = step;
                    }
                    prev_l = frame[0];
                }
            }

            assert!(
                max_step < 0.05,
                "bypass toggle produced sudden step {max_step} at {sample_rate} Hz"
            );
        }
    }
}
