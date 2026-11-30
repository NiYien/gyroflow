// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::{hash_map::DefaultHasher, BTreeMap};
#[cfg(test)]
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::OnceLock;

#[path = "optical_translation/smoothing.rs"]
mod smoothing;
#[cfg(all(test, feature = "use-opencv"))]
#[path = "optical_translation/acceptance.rs"]
mod acceptance;
pub const GEOMETRY_VERSION: u32 = 6;
pub const CONDITIONED_GEOMETRY_VERSION: u32 = 7;

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct OpticalTranslationSettings {
    pub reference: f64,
    pub smoothness_s: f64,
    pub along_axis: bool,
    /// Choose the reference layer and the smoothness from the analysis; `reference` and `smoothness_s` are kept but unused
    pub auto: bool,
}

impl Default for OpticalTranslationSettings {
    fn default() -> Self {
        Self { reference: 1.0, smoothness_s: 1.0, along_axis: true, auto: false }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TranslationSample {
    pub timestamp_us: i64,
    pub position: [f32; 3],
    pub ref_inv_depth: f32,
    pub confidence: f32,
    pub track_age_s: f32,
    pub segment: u32,
    /// Samples sharing a fixed depth coordinate system, within an analysis range.
    #[serde(default)]
    pub depth_segment: u32,
    /// Camera-to-world quaternion at this sample's video time, in w, x, y, z order.
    #[serde(default)]
    pub camera_to_world: [f32; 4],
    #[serde(default)]
    pub focal_length_over_short_side: f32,
    /// Image-plane increment of the layer with relative inverse depth one.
    #[serde(default)]
    pub layer_motion: [f32; 2],
    #[serde(default)]
    pub layer_scale_rate: f32,
    /// Visible scale measured independently of the translation depth model; absent when unsupported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_scale_rate: Option<f32>,
    #[serde(default)]
    pub far_beta: f32,
    /// Layer the automatic parameters hold steady, relative like `far_beta`; zero in analyses made before it existed.
    #[serde(default)]
    pub auto_beta: f32,
    /// Confidence in the translation fit; retained rotation is weighted separately.
    #[serde(default)]
    pub weight: f32,
}

impl TranslationSample {
    fn geometry(&self) -> Option<smoothing::Geometry> {
        let focal_ratio = self.focal_length_over_short_side as f64;
        if !focal_ratio.is_finite() || focal_ratio <= 0.0 { return None; }
        Some(smoothing::Geometry { world_to_camera: nalgebra::Matrix3::identity(), focal_ratio })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TranslationRowMode {
    /// Apply the solved whole-frame shift rigidly to every row.
    WholeFrame,
    /// Keep the solved whole-frame shift at frame center and add only the C2 cubic-spline
    /// intra-frame delta of cumulative physical reference-layer motion.
    Physical,
    /// Legacy mode: evaluate the full smoothed shift curve at each row's timestamp.
    LegacyPerRow,
}

impl TranslationRowMode {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::WholeFrame => "whole_frame",
            Self::Physical => "physical",
            Self::LegacyPerRow => "legacy_per_row",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TranslationConfig {
    pub track_age_k: f64,
    pub max_shift: f64,
    pub row_mode: TranslationRowMode,
}

impl TranslationConfig {
    pub const DEFAULT: Self = Self { track_age_k: 2.0, max_shift: 0.08, row_mode: TranslationRowMode::Physical };

    // More room for lateral motion must not increase forward/backward zoom compensation.
    pub(crate) fn max_axial_shift(self) -> f64 { self.max_shift.min(0.04) }

    pub fn resolved() -> Self {
        static RESOLVED: OnceLock<TranslationConfig> = OnceLock::new();
        *RESOLVED.get_or_init(|| {
            let config = Self {
                track_age_k: resolve_number("GYROFLOW_TRANSLATION_TRACK_AGE_K", Self::DEFAULT.track_age_k, |v| v >= 0.0),
                max_shift: resolve_number("GYROFLOW_TRANSLATION_MAX_SHIFT", Self::DEFAULT.max_shift, |v| v > 0.0 && v <= 0.5),
                row_mode: resolve_row_mode(),
            };
            log::info!(
                target: "lifecycle",
                "translation_config resolved track_age_k={} max_shift={} max_axial_shift={} per_row={} row_mode={}",
                config.track_age_k, config.max_shift, config.max_axial_shift(),
                config.row_mode == TranslationRowMode::LegacyPerRow, config.row_mode.as_str()
            );
            config
        })
    }
}

fn resolve_number(name: &str, default: f64, valid: impl Fn(f64) -> bool) -> f64 {
    match std::env::var(name) {
        Ok(raw) if !raw.is_empty() => {
            if let Ok(value) = raw.trim().parse::<f64>() {
                if value.is_finite() && valid(value) {
                    return value;
                }
            }
            log::warn!(target: "lifecycle", "{}={} invalid, falling back to {}", name, raw, default);
            default
        }
        _ => default,
    }
}

fn resolve_row_mode() -> TranslationRowMode {
    match std::env::var("GYROFLOW_TRANSLATION_PER_ROW") {
        Ok(raw) if !raw.is_empty() => match raw.trim().to_ascii_lowercase().as_str() {
            "0" | "false" | "off" | "no" | "whole" | "frame" => TranslationRowMode::WholeFrame,
            "physical" | "spline" | "phys" => TranslationRowMode::Physical,
            "1" | "true" | "on" | "yes" | "legacy" => TranslationRowMode::LegacyPerRow,
            _ => {
                log::warn!(
                    target: "lifecycle",
                    "GYROFLOW_TRANSLATION_PER_ROW={} invalid, falling back to {}",
                    raw, TranslationConfig::DEFAULT.row_mode.as_str()
                );
                TranslationConfig::DEFAULT.row_mode
            }
        },
        _ => TranslationConfig::DEFAULT.row_mode,
    }
}

#[derive(Default, Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct OpticalTranslation {
    pub enabled: bool,
    pub settings: OpticalTranslationSettings,
    pub samples: Vec<TranslationSample>,
    pub quats_checksum: u64,
    pub context_checksum: u64,
    /// Sensor response removed before estimating these samples; zero for measurements without reconstruction.
    pub reconstruction_checksum: u64,
    pub frames: usize,
    pub measured_frames: usize,
    pub geometry_version: u32,
    #[serde(skip)]
    pub applies: bool,
    #[serde(skip)]
    curve: Vec<TranslationCurvePoint>,
    #[serde(skip)]
    physical_splines: Vec<PhysicalSplineSegment>,
    #[serde(skip)]
    effective_smoothness_s: f64,
    #[serde(skip)]
    geometry_valid: bool,
    #[serde(skip)]
    pub(crate) output_path_checksum: u64,
    #[cfg(test)]
    #[serde(skip)]
    pub(crate) rebuild_count: usize,
}

#[derive(Clone, Debug)]
struct TranslationCurvePoint {
    timestamp_us: i64,
    segment: u32,
    shift: nalgebra::Vector3<f64>,
}

#[derive(Clone, Debug)]
struct PhysicalSplineSegment {
    first_ts_us: i64,
    last_ts_us: i64,
    /// Strictly increasing knot times in seconds relative to `first_ts_us`, length `n >= 2`.
    times_s: Vec<f64>,
    /// Cubic coefficients `[a, b, c, d]` per interval `[times_s[i], times_s[i + 1]]`:
    /// `a + u * (b + u * (c + u * d))` for `u = t - times_s[i]`.
    coeffs_x: Vec<[f64; 4]>,
    coeffs_y: Vec<[f64; 4]>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct PhysicalFrameAnchor<'a> {
    segment: &'a PhysicalSplineSegment,
    frame_time_ms: f64,
    frame_value: nalgebra::Vector2<f64>,
    delta_limit: f64,
    inverted: bool,
}

#[cfg(test)]
const CONFIDENCE_SIGMA_US: i128 = 250_000;
#[cfg(test)]
const CONFIDENCE_RADIUS_US: i128 = 3 * CONFIDENCE_SIGMA_US;

#[cfg(test)]
const ZERO_CONFIDENCE_CACHE_BYTES: usize = 32 * 1024 * 1024;
#[cfg(test)]
const ZERO_CONFIDENCE_CACHE_GRIDS: usize = 2048;

#[cfg(test)]
struct ZeroConfidenceCache {
    suffixes: HashMap<(i128, i128), Vec<f64>>,
    payload_bytes: usize,
    payload_limit: usize,
    grid_limit: usize,
    #[cfg(test)]
    evaluated_weights: usize,
}

#[cfg(test)]
impl Default for ZeroConfidenceCache {
    fn default() -> Self {
        Self {
            suffixes: HashMap::new(), payload_bytes: 0,
            payload_limit: ZERO_CONFIDENCE_CACHE_BYTES, grid_limit: ZERO_CONFIDENCE_CACHE_GRIDS,
            #[cfg(test)]
            evaluated_weights: 0,
        }
    }
}

#[cfg(test)]
impl ZeroConfidenceCache {
    fn sum(&mut self, distance_us: i128, interval_us: i128) -> f64 {
        if distance_us > CONFIDENCE_RADIUS_US { return 0.0; }
        let remainder = distance_us % interval_us;
        let first = if remainder == 0 { interval_us } else { remainder };
        let key = (interval_us, remainder);
        let index = ((distance_us - first) / interval_us) as usize;
        if let Some(suffix) = self.suffixes.get(&key) { return suffix[index]; }
        let count = ((CONFIDENCE_RADIUS_US - first) / interval_us + 1) as usize;
        let payload = (count + 1) * std::mem::size_of::<f64>();
        if payload > self.payload_limit.saturating_sub(self.payload_bytes) || self.suffixes.len() >= self.grid_limit {
            // Stream every term when another cached grid would exceed either resource budget.
            let mut distance = distance_us;
            let mut sum = 0.0;
            while distance <= CONFIDENCE_RADIUS_US {
                sum += (-0.5 * (distance as f64 / CONFIDENCE_SIGMA_US as f64).powi(2)).exp();
                #[cfg(test)]
                { self.evaluated_weights += 1; }
                distance += interval_us;
            }
            return sum;
        }
        // Integer timestamps put all queries with this remainder on the same finite grid.
        let mut suffix = vec![0.0; count + 1];
        for index in (0..count).rev() {
            let distance = first + index as i128 * interval_us;
            let weight = (-0.5 * (distance as f64 / CONFIDENCE_SIGMA_US as f64).powi(2)).exp();
            suffix[index] = weight + suffix[index + 1];
        }
        #[cfg(test)]
        { self.evaluated_weights += count; }
        let sum = suffix[index];
        self.payload_bytes += payload;
        self.suffixes.insert(key, suffix);
        sum
    }
}

fn median(values: &mut [f64]) -> f64 {
    if values.is_empty() { return 0.0; }
    values.sort_by(f64::total_cmp);
    let middle = values.len() / 2;
    if values.len() % 2 == 0 { values[middle - 1] * 0.5 + values[middle] * 0.5 } else { values[middle] }
}

fn time_difference_s(a: i64, b: i64) -> f64 {
    (a as i128 - b as i128) as f64 / 1e6
}

pub(crate) fn output_orientation(gyro: &super::GyroSource, timestamp_ms: f64) -> super::Quat64 {
    gyro.org_quat_at_timestamp(timestamp_ms) * gyro.smoothed_quat_at_timestamp(timestamp_ms).inverse()
}

/// Motion of the previous output's centre ray in the current output's normalized image plane.
pub(crate) fn retained_rotation(previous: &super::Quat64, current: &super::Quat64) -> nalgebra::Vector2<f64> {
    let ray = current.inverse() * previous * nalgebra::Vector3::new(0.0, 0.0, -1.0);
    if !ray.iter().all(|v| v.is_finite()) || ray.z >= -1e-9 { return nalgebra::Vector2::zeros(); }
    nalgebra::Vector2::new(-ray.x / ray.z, ray.y / ray.z)
}

fn filtered_far_beta(segment: &[TranslationSample]) -> Vec<f64> {
    filtered_beta(segment, |s| s.far_beta, false)
}

/// The automatic reference averages log depth, so that a switch between layers fades evenly in depth.
fn filtered_auto_beta(segment: &[TranslationSample]) -> Vec<f64> {
    filtered_beta(segment, |s| s.auto_beta, true)
}

/// Time a sample stands for: half the span to its neighbours, or one for a lone sample.
fn sample_duration(times: &[f64], j: usize) -> f64 {
    let n = times.len();
    if n == 1 { 1.0 } else { (times[(j + 1).min(n - 1)] - times[j.saturating_sub(1)]) * 0.5 }
}

fn filtered_beta(segment: &[TranslationSample], beta: impl Fn(&TranslationSample) -> f32, log: bool) -> Vec<f64> {
    let n = segment.len();
    let times: Vec<_> = segment.iter().map(|s| time_difference_s(s.timestamp_us, segment[0].timestamp_us)).collect();
    let mut output = vec![0.0; n];
    for i in 0..n {
        let left = times.partition_point(|t| *t < times[i] - 0.75);
        let right = times.partition_point(|t| *t <= times[i] + 0.75);
        let (mut sum, mut weights) = (0.0, 0.0);
        for j in left..right {
            let s = &segment[j];
            if s.depth_segment != segment[i].depth_segment { continue; }
            let value = beta(s);
            if !value.is_finite() || value <= 0.0 || !s.weight.is_finite() || s.weight <= 0.0 { continue; }
            let duration = sample_duration(&times, j);
            let weight = (-0.5 * ((times[j] - times[i]) / 0.25).powi(2)).exp() * s.weight.clamp(0.0, 1.0) as f64 * duration;
            sum += weight * if log { (value as f64).ln() } else { value as f64 };
            weights += weight;
        }
        if weights > 0.0 { output[i] = if log { (sum / weights).exp() } else { sum / weights }; }
    }
    output
}

/// Unusable layer fits carry no motion and no confidence; the rest keep a confidence within [0, 1].
fn clean_layer_fit(sample: &mut TranslationSample) {
    sample.observed_scale_rate = sample.observed_scale_rate.filter(|value| value.is_finite());
    if sample.layer_motion.iter().all(|value| value.is_finite()) && sample.layer_scale_rate.is_finite()
        && sample.far_beta.is_finite() && sample.far_beta > 0.0 && sample.weight.is_finite() {
        sample.weight = sample.weight.clamp(0.0, 1.0);
    } else {
        sample.layer_motion = [0.0; 2];
        sample.layer_scale_rate = 0.0;
        sample.far_beta = 0.0;
        sample.weight = 0.0;
    }
}

// The neighbour estimate uses the time scale of the reference-layer filter (`filtered_beta`).
const NEIGHBOUR_SIGMA_S: f64 = 0.25;
const NEIGHBOUR_RADIUS_S: f64 = 0.75;

/// Layer motion (x, y, scale rate) each pair adds within one analysis range of cleaned samples. Confidence says how far
/// the pair's own measurement can be trusted, not how much the layer moved: a trusted pair keeps its measurement, an
/// untrusted one takes the confidence-weighted estimate of its neighbours in the range, and confidence mixes the two in
/// between. The estimate is pulled toward no motion by a prior that weighs like a fully trusted pair of the same
/// duration at two sigma, so where no trusted pair is near, the motion fades to zero instead of carrying a distant
/// velocity.
fn blended_layer_motion(segment: &[TranslationSample]) -> Vec<nalgebra::Vector3<f64>> {
    blend_motion(segment, &segment.iter().map(|s| nalgebra::Vector3::new(
        s.layer_motion[0] as f64, s.layer_motion[1] as f64, s.layer_scale_rate as f64)).collect::<Vec<_>>())
}

fn blend_motion(segment: &[TranslationSample], measured: &[nalgebra::Vector3<f64>]) -> Vec<nalgebra::Vector3<f64>> {
    let times: Vec<_> = segment.iter().map(|s| time_difference_s(s.timestamp_us, segment[0].timestamp_us)).collect();
    let durations: Vec<_> = (0..segment.len()).map(|j| sample_duration(&times, j)).collect();
    let prior = (-2.0_f64).exp();
    segment.iter().enumerate().map(|(i, sample)| {
        let confidence = sample.weight as f64;
        // Exactly the measurement, so fully trusted analyses build the same curve as before.
        if confidence == 1.0 { return measured[i]; }
        let left = times.partition_point(|t| *t < times[i] - NEIGHBOUR_RADIUS_S);
        let right = times.partition_point(|t| *t <= times[i] + NEIGHBOUR_RADIUS_S);
        let (mut sum, mut weights) = (nalgebra::Vector3::zeros(), 0.0);
        for j in (left..right).filter(|j| *j != i) {
            let weight = (-0.5 * ((times[j] - times[i]) / NEIGHBOUR_SIGMA_S).powi(2)).exp() * segment[j].weight as f64 * durations[j];
            if weight > 0.0 {
                sum += measured[j] * weight;
                weights += weight;
            }
        }
        let estimate = sum / (weights + prior * durations[i]);
        measured[i] * confidence + estimate * (1.0 - confidence)
    }).collect()
}

/// Neighbours must be compared in image units, even when their depth solves use unrelated scales.
fn reference_layer_motion(segment: &[TranslationSample], depths: &[f64], reference: f64, fixed_depth_units: bool) -> Vec<nalgebra::Vector3<f64>> {
    if !fixed_depth_units {
        return blended_layer_motion(segment).into_iter().zip(depths).map(|(motion, depth)| motion * (reference * depth)).collect();
    }
    let measured: Vec<_> = segment.iter().zip(depths).map(|(s, depth)| nalgebra::Vector3::new(
        s.layer_motion[0] as f64, s.layer_motion[1] as f64, s.layer_scale_rate as f64) * (reference * depth)).collect();
    blend_motion(segment, &measured)
}

/// Position minus its Gaussian-weighted local straight line (weighted least squares over ±3σ, taken at the sample), so a
/// constant velocity stays unchanged. Where the range ends the line is fitted to the side there is: the end samples keep
/// their own deviation from the motion around them instead of being pinned to the line through them. `None` when
/// cancelled.
fn high_pass(times: &[f64], positions: &[nalgebra::Vector3<f64>], sigma: f64, cancelled: &dyn Fn() -> bool) -> Option<Vec<nalgebra::Vector3<f64>>> {
    let radius = 3.0 * sigma;
    let mut request = Vec::with_capacity(times.len());
    for i in 0..times.len() {
        if cancelled() { return None; }
        let left = times.partition_point(|time| *time < times[i] - radius);
        let right = times.partition_point(|time| *time <= times[i] + radius);
        // Weighted moments about this sample, of the positions relative to it
        let (mut s0, mut s1, mut s2) = (0.0, 0.0, 0.0);
        let (mut m0, mut m1) = (nalgebra::Vector3::zeros(), nalgebra::Vector3::zeros());
        for j in left..right {
            let dt = times[j] - times[i];
            let weight = (-0.5 * (dt / sigma).powi(2)).exp();
            let relative = positions[j] - positions[i];
            s0 += weight;
            s1 += weight * dt;
            s2 += weight * dt * dt;
            m0 += relative * weight;
            m1 += relative * (weight * dt);
        }
        let det = s0 * s2 - s1 * s1;
        // A lone sample has no line: its weighted mean is itself
        let line = if det > 0.0 { (m0 * s2 - m1 * s1) / det } else { m0 / s0 };
        request.push(-line);
    }
    Some(request)
}

/// A single gain avoids introducing motion at confidence transitions. Every local window must support it;
/// missing observations or a contradictory window disable the axis for this analysed range.
fn conservative_axial_gain(samples: &[TranslationSample], times: &[f64], curve: &[TranslationCurvePoint],
    sigma: f64, cancelled: &dyn Fn() -> bool) -> Option<f64> {
    if samples.len() < 3 { return Some(0.0); }
    let mut position = 0.0;
    let mut observed = vec![nalgebra::Vector3::zeros()];
    for sample in &samples[1..] {
        let Some(rate) = sample.observed_scale_rate else { return Some(0.0); };
        position += rate as f64;
        observed.push(nalgebra::Vector3::new(0.0, 0.0, position));
    }
    let target = high_pass(times, &observed, sigma, cancelled)?;
    let durations: Vec<_> = (0..times.len()).map(|i| sample_duration(times, i)).collect();
    let mut gain = 1.0_f64;
    let mut supported = false;
    for &time in times {
        if cancelled() { return None; }
        let left = times.partition_point(|t| *t < time - 0.5);
        let right = times.partition_point(|t| *t <= time + 0.5);
        let (mut covariance, mut energy) = (0.0, 0.0);
        for i in left..right {
            covariance += durations[i] * target[i].z * curve[i].shift.z;
            energy += durations[i] * curve[i].shift.z.powi(2);
        }
        if energy > f64::EPSILON {
            supported = true;
            gain = gain.min((covariance / energy).clamp(0.0, 1.0));
            if gain == 0.0 { break; }
        }
    }
    Some(if supported { gain } else { 0.0 })
}

// Automatic smoothness: the strongest smoothing whose request leaves the planning budget for at most
// AUTO_OVER_BUDGET_TIME of the segment. The threshold first came from an offline sweep whose prototype planner had
// the barrier gradient sign wrong. Redone with the production planner and checked on rendered output of ten R50 V
// clips (2026-10-07, target/translation-smoothing): this rule picks 0.8-2 s, fixed 1 s and 1.58 s leave the same shake
// (within 1.5%), 0.5 s leaves more. Within that range the choice hardly matters, so the rule is kept as it is.
const AUTO_SIGMA_MIN_S: f64 = 0.1;
const AUTO_SIGMA_MAX_S: f64 = 10.0;
const AUTO_SIGMA_STEPS_PER_DECADE: f64 = 10.0;
const AUTO_OVER_BUDGET_TIME: f64 = 0.3;

/// Share of the segment's time in which the request leaves the planning budget, measured like `smoothing::constrain`.
fn over_budget_time(times: &[f64], request: &[nalgebra::Vector3<f64>], geometry: &[smoothing::Geometry],
    budget: f64, axial_budget: f64, along_axis: bool) -> f64 {
    let n = times.len();
    if n < 2 { return 0.0; }
    let (mut over, mut total) = (0.0, 0.0);
    for i in 0..n {
        let duration = (times[(i + 1).min(n - 1)] - times[i.saturating_sub(1)]) * 0.5;
        let lateral = request[i].xy().norm() * geometry[i].focal_ratio;
        if lateral > budget || (along_axis && request[i].z.abs() > axial_budget) { over += duration; }
        total += duration;
    }
    if total > 0.0 { over / total } else { 0.0 }
}

/// Smoothness in seconds and its share of time over the budget. Smoothing is tried from weak to strong and the search
/// stops at the first one that overruns the budget. `None` when cancelled.
fn auto_sigma(times: &[f64], positions: &[nalgebra::Vector3<f64>], geometry: &[smoothing::Geometry], cap: Option<f64>,
    config: &TranslationConfig, along_axis: bool, cancelled: &dyn Fn() -> bool) -> Option<(f64, f64)> {
    let upper = cap.map_or(AUTO_SIGMA_MAX_S, |cap| cap.min(AUTO_SIGMA_MAX_S));
    let (budget, axial_budget) = (config.max_shift * 0.5, config.max_axial_shift() * 0.5);
    let mut chosen = None;
    for step in 0.. {
        let sigma = (AUTO_SIGMA_MIN_S * 10.0_f64.powf(step as f64 / AUTO_SIGMA_STEPS_PER_DECADE)).min(upper).max(0.001);
        let request = high_pass(times, positions, sigma, cancelled)?;
        let over = over_budget_time(times, &request, geometry, budget, axial_budget, along_axis);
        if over > AUTO_OVER_BUDGET_TIME && chosen.is_some() { break; }
        chosen = Some((sigma, over));
        if over > AUTO_OVER_BUDGET_TIME || sigma >= upper { break; }
    }
    chosen
}

fn soft_limit(x: f64, limit: f64) -> f64 {
    let half = limit / 2.0;
    if x <= half { x } else { half + half * ((x - half) / half).tanh() }
}

fn eval_cubic(c: &[f64; 4], u: f64) -> f64 {
    c[0] + u * (c[1] + u * (c[2] + u * c[3]))
}

/// Fit a C2 not-a-knot cubic spline over strictly increasing `times` (linear for 2 points,
/// quadratic for 3 points, tridiagonal Thomas solve for 4+ points).
fn fit_not_a_knot_cubic_1d(times: &[f64], values: &[f64]) -> Option<Vec<[f64; 4]>> {
    let n = times.len();
    if n < 2 || n != values.len() { return None; }
    if values.iter().any(|v| !v.is_finite()) { return None; }
    let mut h = Vec::with_capacity(n - 1);
    let mut d = Vec::with_capacity(n - 1);
    for i in 0..n - 1 {
        let hi = times[i + 1] - times[i];
        if !(hi.is_finite() && hi > 0.0) { return None; }
        let di = (values[i + 1] - values[i]) / hi;
        if !di.is_finite() { return None; }
        h.push(hi);
        d.push(di);
    }
    if n == 2 {
        return Some(vec![[values[0], d[0], 0.0, 0.0]]);
    }
    let s: Vec<f64> = if n == 3 {
        let s1 = (h[1] * d[0] + h[0] * d[1]) / (h[0] + h[1]);
        vec![2.0 * d[0] - s1, s1, 2.0 * d[1] - s1]
    } else {
        let mut lower = vec![0.0; n];
        let mut diag = vec![0.0; n];
        let mut upper = vec![0.0; n];
        let mut rhs = vec![0.0; n];
        diag[0] = h[1];
        upper[0] = h[0] + h[1];
        rhs[0] = (h[1] * (3.0 * h[0] + 2.0 * h[1]) * d[0] + h[0] * h[0] * d[1]) / (h[0] + h[1]);
        for i in 1..n - 1 {
            lower[i] = h[i];
            diag[i] = 2.0 * (h[i - 1] + h[i]);
            upper[i] = h[i - 1];
            rhs[i] = 3.0 * (h[i] * d[i - 1] + h[i - 1] * d[i]);
        }
        let (a, b, da, db) = (h[n - 3], h[n - 2], d[n - 3], d[n - 2]);
        lower[n - 1] = a + b;
        diag[n - 1] = a;
        rhs[n - 1] = (b * b * da + a * (2.0 * a + 3.0 * b) * db) / (a + b);
        for i in 1..n {
            if !diag[i - 1].is_finite() || diag[i - 1].abs() <= 1e-18 { return None; }
            let factor = lower[i] / diag[i - 1];
            diag[i] -= factor * upper[i - 1];
            rhs[i] -= factor * rhs[i - 1];
        }
        if !diag[n - 1].is_finite() || diag[n - 1].abs() <= 1e-18 { return None; }
        let mut slopes = vec![0.0; n];
        slopes[n - 1] = rhs[n - 1] / diag[n - 1];
        for i in (0..n - 1).rev() {
            slopes[i] = (rhs[i] - upper[i] * slopes[i + 1]) / diag[i];
        }
        slopes
    };
    if s.iter().any(|v| !v.is_finite()) { return None; }
    let mut coeffs = Vec::with_capacity(n - 1);
    for i in 0..n - 1 {
        let hi = h[i];
        let c = (3.0 * d[i] - 2.0 * s[i] - s[i + 1]) / hi;
        let k = (s[i] + s[i + 1] - 2.0 * d[i]) / (hi * hi);
        if !(c.is_finite() && k.is_finite()) { return None; }
        coeffs.push([values[i], s[i], c, k]);
    }
    Some(coeffs)
}

impl PhysicalSplineSegment {
    fn eval(&self, ts_us: f64) -> nalgebra::Vector2<f64> {
        const MAX_END_EXTRAP_S: f64 = 0.05;
        let t = (ts_us - self.first_ts_us as f64) / 1e6;
        let last_t = *self.times_s.last().expect("segment has at least 2 knots");
        if t < 0.0 {
            let u = t.max(-MAX_END_EXTRAP_S);
            return nalgebra::Vector2::new(
                self.coeffs_x[0][0] + self.coeffs_x[0][1] * u,
                self.coeffs_y[0][0] + self.coeffs_y[0][1] * u,
            );
        }
        if t > last_t {
            let last = self.coeffs_x.len() - 1;
            let h = last_t - self.times_s[last];
            let u = (t - last_t).min(MAX_END_EXTRAP_S);
            let extrap = |c: &[f64; 4]| {
                let end_val = eval_cubic(c, h);
                let slope = c[1] + h * (2.0 * c[2] + 3.0 * h * c[3]);
                end_val + slope * u
            };
            return nalgebra::Vector2::new(extrap(&self.coeffs_x[last]), extrap(&self.coeffs_y[last]));
        }
        let idx = self.times_s.partition_point(|&tk| tk <= t).saturating_sub(1).min(self.coeffs_x.len() - 1);
        let u = t - self.times_s[idx];
        nalgebra::Vector2::new(eval_cubic(&self.coeffs_x[idx], u), eval_cubic(&self.coeffs_y[idx], u))
    }
}

impl<'a> PhysicalFrameAnchor<'a> {
    pub(crate) fn delta_at(&self, row_time_ms: f64) -> nalgebra::Vector2<f64> {
        if !row_time_ms.is_finite() || row_time_ms == self.frame_time_ms {
            return nalgebra::Vector2::zeros();
        }
        let raw = self.segment.eval(row_time_ms * 1000.0) - self.frame_value;
        let mut delta = nalgebra::Vector2::new(raw.x, if self.inverted { -raw.y } else { raw.y });
        let n = delta.norm();
        if n > 0.0 && self.delta_limit > 0.0 {
            delta *= soft_limit(n, self.delta_limit) / n;
        }
        if delta.x.is_finite() && delta.y.is_finite() { delta } else { nalgebra::Vector2::zeros() }
    }
}

impl OpticalTranslation {
    /// Builds the curve without deciding whether its analysis context is current.
    pub fn new(samples: Vec<TranslationSample>, settings: OpticalTranslationSettings) -> Self {
        Self::new_with_cancel(samples, settings, &|| false).expect("a non-cancelled translation rebuild completes")
    }

    pub(crate) fn new_with_cancel(samples: Vec<TranslationSample>, settings: OpticalTranslationSettings, cancelled: &dyn Fn() -> bool) -> Option<Self> {
        let mut result = Self { enabled: true, samples, settings, geometry_version: GEOMETRY_VERSION, ..Default::default() };
        result.rebuild_with_cancel(TranslationConfig::resolved().track_age_k, cancelled).then_some(result)
    }

    /// Rebuilds the cached curve after loading or changing the stored data.
    pub fn rebuild(&mut self) {
        self.rebuild_with(TranslationConfig::resolved().track_age_k);
    }

    pub fn set_settings(&mut self, settings: OpticalTranslationSettings) {
        self.settings = settings;
        self.rebuild();
    }

    pub fn rebuild_with(&mut self, track_age_k: f64) {
        self.rebuild_with_cancel(track_age_k, &|| false);
    }

    /// Build privately and publish only a complete curve. Cancellation leaves the previous one intact.
    pub fn rebuild_with_cancel(&mut self, track_age_k: f64, cancelled: &dyn Fn() -> bool) -> bool {
        self.rebuild_with_output_path(track_age_k, &BTreeMap::new(), 0, cancelled)
    }

    /// Sample the already smoothed output while holding the gyro read lock, then plan without that lock.
    pub(crate) fn output_path(&self, gyro: &super::GyroSource) -> (BTreeMap<i64, super::Quat64>, u64) {
        let path: BTreeMap<_, _> = self.samples.iter().map(|s|
            (s.timestamp_us, output_orientation(gyro, s.timestamp_us as f64 / 1000.0))).collect();
        let mut hasher = DefaultHasher::new();
        gyro.get_checksum().hash(&mut hasher);
        for (ts, q) in &path {
            ts.hash(&mut hasher);
            for value in q.as_vector().iter() { value.to_bits().hash(&mut hasher); }
        }
        (path, hasher.finish().max(1))
    }

    pub(crate) fn rebuild_with_output_path(&mut self, track_age_k: f64, output_path: &BTreeMap<i64, super::Quat64>,
        path_checksum: u64, cancelled: &dyn Fn() -> bool) -> bool {
        let began = std::time::Instant::now();
        if cancelled() { return false; }
        let mut curve = Vec::new();
        let mut physical_splines = Vec::new();
        let mut samples = self.samples.clone();
        samples.sort_by_key(|sample| sample.timestamp_us);
        samples.dedup_by_key(|sample| sample.timestamp_us);
        let geometry: Option<Vec<_>> = samples.iter().map(TranslationSample::geometry).collect();
        if cancelled() { return false; }
        let Some(geometry) = geometry.filter(|_| self.geometry_version_matches()) else {
            self.curve.clear();
            self.physical_splines.clear();
            self.effective_smoothness_s = 0.0;
            self.geometry_valid = false;
            self.output_path_checksum = path_checksum;
            return true;
        };
        samples.iter_mut().for_each(clean_layer_fit);
        let requested_sigma = if self.settings.smoothness_s.is_finite() { self.settings.smoothness_s } else { OpticalTranslationSettings::default().smoothness_s };
        let auto = self.settings.auto;
        let reference = if auto { 1.0 } else if self.settings.reference.is_finite() { self.settings.reference } else { 0.0 };
        let config = TranslationConfig::resolved();
        let mut smoothness = Vec::new();
        let (mut solved_segments, mut fallback_segments, mut iterations, mut far_fallback_segments) = (0, 0, 0, 0);
        let mut start = 0;
        while start < samples.len() {
            if cancelled() { return false; }
            let mut end = start + 1;
            while end < samples.len() && samples[end].segment == samples[start].segment { end += 1; }
            let segment = &samples[start..end];
            if segment.len() == 1 {
                curve.push(TranslationCurvePoint { timestamp_us: segment[0].timestamp_us, segment: segment[0].segment, shift: nalgebra::Vector3::zeros() });
                start = end;
                continue;
            }
            let mut ages: Vec<_> = segment.iter().filter_map(|sample| {
                let age = sample.track_age_s as f64;
                (age.is_finite() && age >= 0.0).then_some(age)
            }).collect();
            let age_cap = (track_age_k.is_finite() && track_age_k > 0.0).then(|| track_age_k * median(&mut ages));
            let times: Vec<_> = segment.iter().map(|sample| time_difference_s(sample.timestamp_us, segment[0].timestamp_us)).collect();
            // The ±3σ window within half the segment: beyond it the local line is one straight line through all of it, and
            // motion slower than the segment is long can't be told from the camera's own movement
            let length_cap = times.last().copied().unwrap_or_default() / 6.0;
            let sigma_cap = Some(age_cap.map_or(length_cap, |cap| cap.min(length_cap)));
            let far_fallback = auto && !segment.iter().any(|s| s.auto_beta.is_finite() && s.auto_beta > 0.0 && s.weight > 0.0);
            // Analysed before the automatic reference existed: hold the far layer until analysed again
            if far_fallback { far_fallback_segments += 1; }
            let depths = if auto && !far_fallback { filtered_auto_beta(segment) } else { filtered_far_beta(segment) };
            let motion = reference_layer_motion(segment, &depths, reference, self.fixed_depth_units());
            if cancelled() { return false; }
            let mut phys_x = Vec::with_capacity(segment.len());
            let mut phys_y = Vec::with_capacity(segment.len());
            let (mut acc_x, mut acc_y) = (0.0, 0.0);
            for (i, m) in motion.iter().enumerate() {
                if i > 0 {
                    acc_x += m.x;
                    acc_y += m.y;
                }
                phys_x.push(acc_x);
                phys_y.push(acc_y);
            }
            if let (Some(coeffs_x), Some(coeffs_y)) = (
                fit_not_a_knot_cubic_1d(&times, &phys_x),
                fit_not_a_knot_cubic_1d(&times, &phys_y),
            ) {
                physical_splines.push(PhysicalSplineSegment {
                    first_ts_us: segment[0].timestamp_us,
                    last_ts_us: segment[segment.len() - 1].timestamp_us,
                    times_s: times.clone(),
                    coeffs_x,
                    coeffs_y,
                });
            }
            // One position sequence for both the automatic smoothness and the high pass
            let mut position = nalgebra::Vector3::zeros();
            let positions: Vec<_> = segment.iter().enumerate().map(|(i, sample)| {
                if i > 0 {
                    let previous = output_path.get(&segment[i - 1].timestamp_us).copied().unwrap_or_default();
                    let current = output_path.get(&sample.timestamp_us).copied().unwrap_or_default();
                    let rotation = retained_rotation(&previous, &current);
                    position += nalgebra::Vector3::new(rotation.x + motion[i].x, rotation.y + motion[i].y,
                        if self.settings.along_axis { motion[i].z } else { 0.0 });
                }
                position
            }).collect();
            let sigma = if auto {
                let Some((sigma, over)) = auto_sigma(&times, &positions, &geometry[start..end], sigma_cap, &config, self.settings.along_axis, cancelled) else { return false; };
                log::debug!(target: "stab.translation", "translation auto segment={} samples={} sigma_s={} over_budget_time={} reference={}",
                    segment[0].segment, segment.len(), sigma, over, if far_fallback { "far" } else { "auto" });
                sigma
            } else {
                sigma_cap.map_or(requested_sigma, |cap| requested_sigma.min(cap))
            }.max(0.001);
            smoothness.push(sigma);
            // The ends are as free as the rest: an analysed range is what gets rendered, there is nothing past it to meet
            let fixed = vec![false; segment.len()];
            let curve_start = curve.len();
            let Some(request) = high_pass(&times, &positions, sigma, cancelled) else { return false; };
            curve.extend(segment.iter().zip(&request).map(|(sample, shift)|
                TranslationCurvePoint { timestamp_us: sample.timestamp_us, segment: sample.segment, shift: *shift }));
            match smoothing::constrain(&times, &request, &geometry[start..end], &fixed, sigma,
                config.max_shift * 0.5, config.max_axial_shift() * 0.5, self.settings.along_axis, cancelled) {
                Ok((shifts, stats)) => {
                    log::debug!(target: "stab.translation", "translation budget segment={} samples={} sigma_s={} request_ratio={} applied_ratio={} correction_ratio={} iterations={} stages={} line_searches={}",
                        segment[0].segment, segment.len(), sigma, stats.requested_fraction, stats.maximum_fraction,
                        stats.correction_fraction, stats.iterations, stats.stages, stats.line_searches);
                    solved_segments += usize::from(stats.iterations > 0);
                    iterations += stats.iterations;
                    for (point, shift) in curve[curve_start..].iter_mut().zip(shifts) { point.shift = shift; }
                }
                Err(error) if error.reason == smoothing::SolveError::Cancelled => return false,
                Err(error) => {
                    fallback_segments += 1;
                    log::warn!(target: "stab.translation", "translation budget fallback segment={} samples={} reason={:?} iterations={} stages={} line_searches={}",
                        segment[0].segment, segment.len(), error.reason, error.stats.iterations, error.stats.stages, error.stats.line_searches);
                }
            }
            if self.settings.along_axis {
                let Some(gain) = conservative_axial_gain(segment, &times, &curve[curve_start..], sigma, cancelled) else { return false; };
                for point in &mut curve[curve_start..] { point.shift.z *= gain; }
                log::debug!(target: "stab.translation", "translation axial segment={} gain={gain:.6}", segment[0].segment);
            }
            start = end;
        }
        if cancelled() { return false; }
        self.curve = curve;
        self.physical_splines = physical_splines;
        self.geometry_valid = !samples.is_empty();
        self.output_path_checksum = path_checksum;
        #[cfg(test)]
        { self.rebuild_count += 1; }
        self.effective_smoothness_s = median(&mut smoothness);
        log::debug!(target: "stab.translation", "translation rebuild samples={} corrected_segments={} fallback_segments={} iterations={} elapsed_ms={:.3}",
            samples.len(), solved_segments, fallback_segments, iterations, began.elapsed().as_secs_f64() * 1000.0);
        if far_fallback_segments > 0 {
            log::info!(target: "stab.translation", "translation auto reference missing in {} segments, holding the far layer; analyze again to use it", far_fallback_segments);
        }
        true
    }

    /// Returns normalized image-plane motion and expansion to remove from the output. Before the first sample of the
    /// analysed ranges, after their last and between two of them, the nearest end holds.
    pub fn shift_at(&self, timestamp_ms: f64) -> nalgebra::Vector3<f64> {
        let timestamp_us = timestamp_ms * 1000.0;
        if !timestamp_us.is_finite() || self.curve.is_empty() { return nalgebra::Vector3::zeros(); }
        let right = self.curve.partition_point(|point| point.timestamp_us as f64 <= timestamp_us);
        if right == 0 { return self.curve[0].shift; }
        let left = &self.curve[right - 1];
        if timestamp_us == left.timestamp_us as f64 || right == self.curve.len() { return left.shift; }
        let next = &self.curve[right];
        if left.segment != next.segment {
            let nearer_left = timestamp_us - left.timestamp_us as f64 <= next.timestamp_us as f64 - timestamp_us;
            return if nearer_left { left.shift } else { next.shift };
        }
        let fraction = (timestamp_us - left.timestamp_us as f64) / (next.timestamp_us as i128 - left.timestamp_us as i128) as f64;
        left.shift * (1.0 - fraction) + next.shift * fraction
    }

    pub fn effective_smoothness_s(&self) -> f64 {
        self.effective_smoothness_s
    }

    /// Source-camera compensation, shared by rendering and the frame-centre status.
    pub(crate) fn camera_shift_at(&self, _source: &nalgebra::UnitQuaternion<f64>, timestamp_ms: f64,
        short_side: f64, focal_px: f64, inverted: bool, config: &TranslationConfig) -> nalgebra::Vector3<f64> {
        let shift = self.shift_at(timestamp_ms);
        // The inverse sampling matrix removes positive expansion with a negative z shift.
        let mut t = nalgebra::Vector3::new(shift.x, if inverted { -shift.y } else { shift.y }, -shift.z);
        let limit = config.max_shift * short_side / focal_px;
        let n = t.xy().norm();
        if n > 0.0 {
            let scale = soft_limit(n, limit) / n;
            t.x *= scale;
            t.y *= scale;
        }
        t.z = t.z.signum() * soft_limit(t.z.abs(), config.max_axial_shift());
        if !self.settings.along_axis { t.z = 0.0; }
        t
    }

    pub(crate) fn physical_frame_anchor(
        &self,
        frame_time_ms: f64,
        short_side: f64,
        focal_px: f64,
        inverted: bool,
        config: &TranslationConfig,
    ) -> Option<PhysicalFrameAnchor<'_>> {
        if !frame_time_ms.is_finite()
            || !(short_side.is_finite() && short_side > 0.0)
            || !(focal_px.is_finite() && focal_px > 0.0)
            || self.physical_splines.is_empty()
        {
            return None;
        }
        const EDGE_EPS_US: f64 = 1.0;
        let frame_ts_us = frame_time_ms * 1000.0;
        let idx = self.physical_splines.partition_point(|s| (s.first_ts_us as f64) - EDGE_EPS_US <= frame_ts_us);
        if idx == 0 { return None; }
        let segment = &self.physical_splines[idx - 1];
        if frame_ts_us > segment.last_ts_us as f64 + EDGE_EPS_US { return None; }
        Some(PhysicalFrameAnchor {
            segment,
            frame_time_ms,
            frame_value: segment.eval(frame_ts_us),
            delta_limit: config.max_shift * 0.5 * short_side / focal_px,
            inverted,
        })
    }

    #[cfg(test)]
    pub(crate) fn physical_camera_delta_at(
        &self,
        row_time_ms: f64,
        frame_time_ms: f64,
        short_side: f64,
        focal_px: f64,
        inverted: bool,
        config: &TranslationConfig,
    ) -> nalgebra::Vector2<f64> {
        self.physical_frame_anchor(frame_time_ms, short_side, focal_px, inverted, config)
            .map(|anchor| anchor.delta_at(row_time_ms))
            .unwrap_or_else(nalgebra::Vector2::zeros)
    }

    #[cfg(test)]
    pub(crate) fn with_curve(mut points: Vec<(i64, [f64; 3])>) -> Self {
        points.sort_by_key(|point| point.0);
        points.dedup_by_key(|point| point.0);
        let samples = points.iter().map(|point| TranslationSample { timestamp_us: point.0, ..Default::default() }).collect();
        let curve = points.into_iter().map(|(timestamp_us, shift)| TranslationCurvePoint { timestamp_us, segment: 0, shift: nalgebra::Vector3::from(shift) }).collect();
        Self { enabled: true, applies: true, samples, curve, geometry_valid: true, geometry_version: GEOMETRY_VERSION, ..Default::default() }
    }

    pub fn has_valid_geometry(&self) -> bool { self.geometry_valid }

    fn geometry_version_matches(&self) -> bool {
        if self.reconstruction_checksum == 0 { matches!(self.geometry_version, 2 | 4 | GEOMETRY_VERSION) }
        else { matches!(self.geometry_version, 3 | 5 | CONDITIONED_GEOMETRY_VERSION) }
    }

    fn fixed_depth_units(&self) -> bool { matches!(self.geometry_version, 4 | 5 | GEOMETRY_VERSION | CONDITIONED_GEOMETRY_VERSION) }

    pub(crate) fn validate_geometry(&mut self) {
        self.geometry_valid = self.geometry_version_matches() && !self.samples.is_empty()
            && self.samples.iter().all(|sample| sample.geometry().is_some());
    }

    pub fn is_active(&self) -> bool {
        self.enabled && self.applies && self.geometry_valid && !self.samples.is_empty()
    }

    pub fn hash_into(&self, hasher: &mut impl Hasher) {
        self.hash_into_with_config(&TranslationConfig::resolved(), hasher);
    }

    pub(crate) fn hash_into_with_config(&self, config: &TranslationConfig, hasher: &mut impl Hasher) {
        self.enabled.hash(hasher);
        self.settings.reference.to_bits().hash(hasher);
        self.settings.smoothness_s.to_bits().hash(hasher);
        self.settings.along_axis.hash(hasher);
        // Hashed only when set, so results without it keep their checksum.
        if self.settings.auto { true.hash(hasher); }
        self.quats_checksum.hash(hasher);
        self.context_checksum.hash(hasher);
        if self.reconstruction_checksum != 0 { self.reconstruction_checksum.hash(hasher); }
        self.geometry_version.hash(hasher);
        self.output_path_checksum.hash(hasher);
        config.max_shift.to_bits().hash(hasher);
        config.max_axial_shift().to_bits().hash(hasher);
        match config.row_mode {
            TranslationRowMode::WholeFrame => false.hash(hasher),
            TranslationRowMode::LegacyPerRow => true.hash(hasher),
            TranslationRowMode::Physical => 2u8.hash(hasher),
        }
        self.samples.len().hash(hasher);
        for sample in &self.samples {
            sample.timestamp_us.hash(hasher);
            for value in sample.position {
                value.to_bits().hash(hasher);
            }
            sample.ref_inv_depth.to_bits().hash(hasher);
            sample.confidence.to_bits().hash(hasher);
            sample.track_age_s.to_bits().hash(hasher);
            sample.segment.hash(hasher);
            if self.fixed_depth_units() { sample.depth_segment.hash(hasher); }
            for value in sample.camera_to_world { value.to_bits().hash(hasher); }
            sample.focal_length_over_short_side.to_bits().hash(hasher);
            for value in sample.layer_motion { value.to_bits().hash(hasher); }
            sample.layer_scale_rate.to_bits().hash(hasher);
            sample.far_beta.to_bits().hash(hasher);
            if sample.auto_beta != 0.0 { sample.auto_beta.to_bits().hash(hasher); }
            sample.weight.to_bits().hash(hasher);
            if let Some(value) = sample.observed_scale_rate { true.hash(hasher); value.to_bits().hash(hasher); }
        }
    }

    pub fn checksum(&self) -> u64 {
        if !self.is_active() { return 0; }
        self.content_checksum()
    }

    pub(crate) fn content_checksum(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        self.hash_into(&mut hasher);
        hasher.finish().max(1)
    }

    /// Fingerprint of the measured dominant layer (`layer_motion` scaled by `auto_beta`, chained within segments), what
    /// the residual rotation is measured without; independent of the settings and the checkbox. Never zero
    pub fn dominant_layer_fingerprint(&self) -> u64 {
        let mut h = DefaultHasher::new();
        h.write_usize(self.samples.len());
        for s in &self.samples {
            h.write_i64(s.timestamp_us);
            h.write_u32(s.segment);
            h.write_u32(s.layer_motion[0].to_bits());
            h.write_u32(s.layer_motion[1].to_bits());
            h.write_u32(s.auto_beta.to_bits());
        }
        h.finish().max(1)
    }
}

#[cfg(test)]
mod tests {
    fn axial_fixture() -> (Vec<TranslationSample>, Vec<f64>, Vec<TranslationCurvePoint>) {
        let times: Vec<_> = (0..301).map(|i| i as f64 / 30.0).collect();
        let position: Vec<_> = times.iter().map(|t| nalgebra::Vector3::new(0.0, 0.0, 0.01 * (t * 5.0).sin())).collect();
        let target = high_pass(&times, &position, 0.6, &|| false).unwrap();
        let samples = times.iter().enumerate().map(|(i, t)| TranslationSample {
            timestamp_us: (t * 1e6).round() as i64,
            observed_scale_rate: (i > 0).then(|| (position[i].z - position[i - 1].z) as f32),
            ..Default::default()
        }).collect();
        let curve = times.iter().zip(target).map(|(t, shift)| TranslationCurvePoint {
            timestamp_us: (t * 1e6).round() as i64, segment: 0, shift,
        }).collect();
        (samples, times, curve)
    }

    #[test]
    fn translation_axial_support_preserves_correct_motion_and_limits_overcompensation() {
        let (samples, times, mut curve) = axial_fixture();
        assert!((conservative_axial_gain(&samples, &times, &curve, 0.6, &|| false).unwrap() - 1.0).abs() < 1e-6);
        for point in &mut curve { point.shift.z *= 4.0; }
        assert!((conservative_axial_gain(&samples, &times, &curve, 0.6, &|| false).unwrap() - 0.25).abs() < 1e-6);
    }

    #[test]
    fn translation_axial_missing_or_locally_opposite_motion_disables_the_range() {
        let (mut samples, times, mut curve) = axial_fixture();
        let measurement = samples[120].observed_scale_rate.take();
        assert_eq!(conservative_axial_gain(&samples, &times, &curve, 0.6, &|| false), Some(0.0));
        samples[120].observed_scale_rate = measurement;
        for point in &mut curve[90..151] { point.shift.z = -point.shift.z; }
        assert_eq!(conservative_axial_gain(&samples, &times, &curve, 0.6, &|| false), Some(0.0));
        assert_eq!(conservative_axial_gain(&samples, &times, &curve, 0.6, &|| true), None);
    }

    #[test]
    fn translation_axial_evidence_roundtrips_and_changes_the_content_hash() {
        let (samples, _, _) = axial_fixture();
        let a = OpticalTranslation { samples, ..Default::default() };
        let encoded = serde_json::to_value(&a).unwrap();
        let b: OpticalTranslation = serde_json::from_value(encoded).unwrap();
        assert_eq!(a.samples, b.samples);
        assert_eq!(a.content_checksum(), b.content_checksum());
        let mut missing = b.clone();
        missing.samples[120].observed_scale_rate = None;
        assert_ne!(a.content_checksum(), missing.content_checksum());
        let legacy_json = serde_json::to_value(TranslationSample::default()).unwrap();
        assert!(legacy_json.get("observed_scale_rate").is_none());
        let legacy: TranslationSample = serde_json::from_value(legacy_json).unwrap();
        assert_eq!(legacy.observed_scale_rate, None);
    }

    #[test]
    fn translation_axial_fallback_keeps_lateral_planning_and_supports_legacy_geometry() {
        let samples: Vec<_> = (0..301).map(|i| {
            let t = i as f64 / 30.0;
            let dt = if i == 0 { 0.0 } else { (t * 5.0).sin() - ((t - 1.0 / 30.0) * 5.0).sin() };
            TranslationSample {
                timestamp_us: (t * 1e6).round() as i64,
                camera_to_world: [1.0, 0.0, 0.0, 0.0], focal_length_over_short_side: 1.0,
                confidence: 1.0, weight: 1.0, track_age_s: 1.0, far_beta: 1.0, auto_beta: 1.0,
                layer_motion: [(0.01 * dt) as f32, (0.005 * dt) as f32],
                layer_scale_rate: (0.005 * dt) as f32, observed_scale_rate: Some((0.005 * dt) as f32),
                ..Default::default()
            }
        }).collect();
        let settings = OpticalTranslationSettings { auto: true, ..Default::default() };
        let supported = OpticalTranslation::new(samples.clone(), settings);
        let mut missing = OpticalTranslation::new(samples.into_iter().map(|mut s| { s.observed_scale_rate = None; s }).collect(), settings);
        assert!(supported.curve.iter().any(|p| p.shift.z.abs() > 0.001));
        assert!(missing.curve.iter().all(|p| p.shift.z == 0.0));
        assert_eq!(supported.effective_smoothness_s, missing.effective_smoothness_s);
        for (a, b) in supported.curve.iter().zip(&missing.curve) {
            assert_eq!(a.shift.x.to_bits(), b.shift.x.to_bits());
            assert_eq!(a.shift.y.to_bits(), b.shift.y.to_bits());
        }
        for (version, dependency) in [(2, 0), (4, 0), (3, 1), (5, 1)] {
            missing.geometry_version = version; missing.reconstruction_checksum = dependency;
            missing.validate_geometry();
            assert!(missing.has_valid_geometry());
        }
    }
    use super::*;

    fn geometry_sample() -> TranslationSample {
        TranslationSample { camera_to_world: [1.0, 0.0, 0.0, 0.0], focal_length_over_short_side: 0.1, ..Default::default() }
    }

    fn sample(i: i64) -> TranslationSample {
        TranslationSample { timestamp_us: i * 33_333, position: [i as f32 * 0.01, 0.0, 0.0], ref_inv_depth: 2.0, confidence: 1.0, track_age_s: 5.0, segment: 0,
            layer_motion: [0.01, 0.0], far_beta: 2.0, weight: 1.0, ..geometry_sample() }
    }

    #[test]
    fn settings_default_to_the_spec_values() {
        assert_eq!(OpticalTranslationSettings::default(), OpticalTranslationSettings { reference: 1.0, smoothness_s: 1.0, along_axis: true, auto: false });
        assert_eq!(TranslationConfig::DEFAULT, TranslationConfig { track_age_k: 2.0, max_shift: 0.08, row_mode: TranslationRowMode::Physical });
    }

    #[test]
    fn checksum_follows_per_row_config() {
        let t = OpticalTranslation::new((0..90).map(sample).collect(), Default::default());
        let hash_for = |row_mode: TranslationRowMode| {
            let mut h = DefaultHasher::new();
            t.hash_into_with_config(&TranslationConfig { row_mode, ..TranslationConfig::DEFAULT }, &mut h);
            h.finish()
        };
        let whole = hash_for(TranslationRowMode::WholeFrame);
        let physical = hash_for(TranslationRowMode::Physical);
        let legacy = hash_for(TranslationRowMode::LegacyPerRow);
        assert_ne!(whole, legacy);
        assert_ne!(whole, physical);
        assert_ne!(physical, legacy);
    }

    #[test]
    fn conditioned_translation_format_requires_its_dependency() {
        let mut t = OpticalTranslation::new((0..31).map(sample).collect(), OpticalTranslationSettings::default());
        assert!(t.has_valid_geometry());
        t.geometry_version = CONDITIONED_GEOMETRY_VERSION;
        t.reconstruction_checksum = 123;
        t.validate_geometry();
        assert!(t.has_valid_geometry());
        let mut saved = serde_json::to_value(&t).unwrap();
        let mut restored: OpticalTranslation = serde_json::from_value(saved.clone()).unwrap();
        restored.validate_geometry();
        assert!(restored.has_valid_geometry());
        saved.as_object_mut().unwrap().remove("reconstruction_checksum");
        let mut missing: OpticalTranslation = serde_json::from_value(saved).unwrap();
        missing.validate_geometry();
        assert!(!missing.has_valid_geometry());
        t.geometry_version = GEOMETRY_VERSION;
        t.validate_geometry();
        assert!(!t.has_valid_geometry());
    }

    #[test]
    fn translation_reference_blends_across_depth_coordinates_in_image_units() {
        let base: Vec<_> = (0..180).map(|i| TranslationSample {
            layer_motion: [0.001 * (i as f32 * 0.13).sin(), -0.002], layer_scale_rate: 0.0003,
            far_beta: 1.0, auto_beta: 1.0, depth_segment: u32::from(i >= 90),
            weight: if (85..95).contains(&i) { 0.0 } else { 1.0 }, ..sample(i)
        }).collect();
        let mut changed = base.clone();
        for s in &mut changed[90..] {
            for value in &mut s.layer_motion { *value *= 32.0; }
            s.layer_scale_rate *= 32.0;
            s.far_beta /= 32.0; s.auto_beta /= 32.0;
        }
        for auto in [false, true] {
            let depths = |s: &[TranslationSample]| if auto { filtered_auto_beta(s) } else { filtered_far_beta(s) };
            let a = reference_layer_motion(&base, &depths(&base), 1.0, true);
            let b = reference_layer_motion(&changed, &depths(&changed), 1.0, true);
            for (a, b) in a.iter().zip(b) { assert!((a - b).norm() * 4616.63 < 0.01); }
            let settings = OpticalTranslationSettings { auto, ..Default::default() };
            let a = OpticalTranslation::new(base.clone(), settings);
            let b = OpticalTranslation::new(changed.clone(), settings);
            for (a, b) in a.curve.iter().zip(b.curve) { assert!((a.shift - b.shift).norm() * 4616.63 < 0.01); }
        }
    }

    #[test]
    fn translation_legacy_depth_formats_keep_their_curve_and_checksum() {
        for (version, dependency) in [(2, 0), (3, 123)] {
            let mut a = OpticalTranslation::new((0..90).map(sample).collect(), OpticalTranslationSettings::default());
            a.geometry_version = version; a.reconstruction_checksum = dependency; a.rebuild();
            assert!(a.has_valid_geometry() && !a.fixed_depth_units());
            let encoded = crate::util::compress_to_base91_cbor(&a).unwrap();
            let mut b: OpticalTranslation = crate::util::decompress_from_base91_cbor(&encoded).unwrap();
            b.rebuild();
            assert_eq!(a.content_checksum(), b.content_checksum());
            for (a, b) in a.curve.iter().zip(b.curve) { assert_eq!(a.shift, b.shift); }
        }
    }

    #[test]
    fn project_round_trip_keeps_what_is_stored_and_nothing_else() {
        let t = OpticalTranslation { enabled: true, applies: true, samples: (0..90).map(sample).collect(), quats_checksum: 7, context_checksum: 9, frames: 90, measured_frames: 88, ..Default::default() };
        let text = crate::util::compress_to_base91_cbor(&t).unwrap();
        let back: OpticalTranslation = crate::util::decompress_from_base91_cbor(&text).unwrap();
        assert_eq!((back.enabled, back.settings, &back.samples, back.quats_checksum, back.context_checksum, back.frames, back.measured_frames),
                   (t.enabled, t.settings, &t.samples, t.quats_checksum, t.context_checksum, t.frames, t.measured_frames));
        assert!(!back.applies, "whether it applies is decided again after loading");
    }

    #[test]
    fn translation_v2_payload_round_trip_and_hash_cover_the_layer_fit() {
        let mut samples: Vec<_> = (0..90).map(sample).collect();
        samples[40].layer_motion = [0.001, -0.002];
        samples[40].layer_scale_rate = 0.003;
        samples[40].far_beta = 0.4;
        samples[40].weight = 0.7;
        let mut t = OpticalTranslation::new(samples, Default::default());
        // This fixture deliberately exercises the older per-frame depth format.
        t.geometry_version = 2;
        let encoded = crate::util::compress_to_base91_cbor(&t).unwrap();
        let back: OpticalTranslation = crate::util::decompress_from_base91_cbor(&encoded).unwrap();
        assert_eq!(back.samples, t.samples);
        assert_eq!(back.geometry_version, 2);
        for field in 0..5 {
            let mut changed = back.clone();
            let s = &mut changed.samples[40];
            match field {
                0 => s.layer_motion[0] += 0.01,
                1 => s.layer_motion[1] += 0.01,
                2 => s.layer_scale_rate += 0.01,
                3 => s.far_beta += 0.01,
                _ => s.weight += 0.01,
            }
            assert_ne!(changed.content_checksum(), back.content_checksum());
        }
        let mut legacy = serde_json::to_value(&t).unwrap();
        legacy["geometry_version"] = 1.into();
        for sample in legacy["samples"].as_array_mut().unwrap() {
            for field in ["layer_motion", "layer_scale_rate", "far_beta", "weight"] { sample.as_object_mut().unwrap().remove(field); }
        }
        let mut legacy: OpticalTranslation = serde_json::from_value(legacy).unwrap();
        legacy.applies = true;
        legacy.rebuild();
        assert_eq!(legacy.samples.len(), t.samples.len());
        assert!(legacy.samples.iter().all(|s| s.weight == 0.0 && s.layer_motion == [0.0; 2]));
        assert!(!legacy.has_valid_geometry() && !legacy.is_active());
        assert_eq!(legacy.checksum(), 0);
    }

    #[test]
    fn checksum_is_zero_unless_active_and_follows_the_content() {
        let mut t = OpticalTranslation::new((0..90).map(sample).collect(), Default::default());
        t.applies = true;
        let c = t.checksum();
        assert_ne!(c, 0);
        t.settings.reference = 0.5;
        assert_ne!(t.checksum(), c);
        t.settings.reference = 1.0;
        t.samples[40].position[1] = 0.3;
        assert_ne!(t.checksum(), c);
        for (enabled, applies) in [(false, true), (true, false)] {
            t.enabled = enabled; t.applies = applies;
            assert_eq!(t.checksum(), 0);
        }
        assert_eq!(OpticalTranslation { enabled: true, applies: true, ..Default::default() }.checksum(), 0, "nothing measured");
    }

    /// 10 s at 30 fps: a fast sinusoid in x on top of a constant velocity
    fn walk(confidence: f32, track_age_s: f32) -> Vec<TranslationSample> {
        (0..300).map(|i| {
            let t = i as f64 / 30.0;
            let position = |t: f64| 0.02 * (std::f64::consts::TAU * 3.0 * t).sin() + 0.5 * t;
            TranslationSample { timestamp_us: (t * 1e6) as i64, position: [(0.02 * (std::f64::consts::TAU * 3.0 * t).sin() + 0.5 * t) as f32, 0.0, 0.0],
                ref_inv_depth: 2.0, confidence, track_age_s, segment: 0,
                layer_motion: [(position(t) - position(t - 1.0 / 30.0)) as f32, 0.0], far_beta: 2.0, weight: confidence, ..geometry_sample() }
        }).collect()
    }
    fn built(samples: Vec<TranslationSample>, settings: OpticalTranslationSettings, k: f64) -> OpticalTranslation {
        let mut t = OpticalTranslation { enabled: true, applies: true, samples, settings, geometry_version: GEOMETRY_VERSION, ..Default::default() };
        t.rebuild_with(k);
        t
    }

    #[test]
    fn translation_zero_reference_and_zero_weight_keep_the_rotation_high_pass() {
        let samples = walk(1.0, 100.0);
        let path: BTreeMap<_, _> = samples.iter().map(|s| {
            let t = s.timestamp_us as f64 / 1e6;
            (s.timestamp_us, super::super::Quat64::from_euler_angles(0.001 * (std::f64::consts::TAU * 1.5 * t).sin(), 0.0, 0.0))
        }).collect();
        let mut infinite = built(samples.clone(), OpticalTranslationSettings { reference: 0.0, ..Default::default() }, 0.0);
        assert!(infinite.rebuild_with_output_path(0.0, &path, 7, &|| false));
        let mut rejected = built(samples.iter().map(|s| TranslationSample { weight: 0.0, ..*s }).collect(), Default::default(), 0.0);
        assert!(rejected.rebuild_with_output_path(0.0, &path, 7, &|| false));
        for i in 100..200 {
            let time = samples[i].timestamp_us as f64 / 1000.0;
            let shift = infinite.shift_at(time);
            assert!((shift - rejected.shift_at(time)).norm() < 1e-12);
            let expected = 0.001 * (std::f64::consts::TAU * 1.5 * time / 1000.0).sin();
            assert!((shift.y - expected).abs() < 1e-5, "{time}: {} vs {expected}", shift.y);
        }
    }

    #[test]
    fn translation_vo_restart_does_not_split_the_analysis_range() {
        let mut samples = walk(1.0, 100.0);
        let mut before = built(samples.clone(), Default::default(), 0.0);
        // A VO reset changes its diagnostic position, but has no motion for that pair.
        samples[150].weight = 0.0;
        samples[150].confidence = 0.0;
        for sample in &mut samples[150..] { sample.position = [0.0; 3]; }
        before.samples[150].weight = 0.0;
        before.rebuild_with(0.0);
        let after = built(samples, Default::default(), 0.0);
        for time in [4960.0, 4990.0, 5000.0, 5010.0, 5040.0] {
            assert_eq!(before.shift_at(time), after.shift_at(time));
        }
        assert!(after.shift_at(5000.0).norm() > 1e-3);
        assert!((after.shift_at(5000.01) - after.shift_at(4999.99)).norm() < 1e-4);
    }

    #[test]
    fn fast_movement_is_recovered_and_steady_movement_is_left_alone() {
        let t = built(walk(1.0, 100.0), Default::default(), 2.0);
        for i in 90..210 {
            let s = i as f64 / 30.0;
            let got = t.shift_at(s * 1000.0);
            let want = 2.0 * 0.02 * (std::f64::consts::TAU * 3.0 * s).sin();
            assert!((got.x - want).abs() < 0.05 * 0.04, "t={s} got {} want {want}", got.x);
            assert!(got.y.abs() < 1e-9 && got.z.abs() < 1e-9);
        }
    }

    #[test]
    fn smoothness_is_capped_by_how_long_tracks_live() {
        // Tracks that live 0.2 s allow 0.4 s at k = 2 (the age is stored in single precision)
        assert!((built(walk(1.0, 0.2), Default::default(), 2.0).effective_smoothness_s() - 0.4).abs() < 1e-6);
        assert_eq!(built(walk(1.0, 0.2), Default::default(), 0.0).effective_smoothness_s(), 1.0);
        assert_eq!(built(walk(1.0, 100.0), Default::default(), 2.0).effective_smoothness_s(), 1.0);
    }

    #[test]
    fn shift_at_the_range_ends_keeps_the_deviation_from_the_local_line() {
        // A 3 Hz wobble on a constant velocity: the line takes the velocity at the ends too, so the samples there are
        // corrected for the wobble like those in the middle at the same phase, and nothing holds them at zero
        let t = built(walk(1.0, 100.0), Default::default(), 2.0);
        let at = |i: usize| t.shift_at(i as f64 / 30.0 * 1000.0);
        for (end, middle) in [(2, 152), (3, 153), (296, 146), (299, 149)] {
            assert!((at(end) - at(middle)).norm() <= 0.25 * at(middle).norm(), "{end}: {} vs {}", at(end), at(middle));
        }
        // Outside the samples the nearest end holds
        assert_eq!(t.shift_at(-50.0), at(0));
        assert_eq!(t.shift_at(11_000.0), at(299));
    }

    #[test]
    fn segments_do_not_leak_into_each_other() {
        let mut samples = walk(1.0, 100.0);
        samples.truncate(90);
        let alone = built(samples.clone(), Default::default(), 2.0);
        samples.extend((120..210).map(|i| TranslationSample { timestamp_us: (i as f64 / 30.0 * 1e6) as i64, position: [i as f32 * 3.0, 50.0, 0.0], ref_inv_depth: 0.01, confidence: 1.0, track_age_s: 100.0, segment: 1, ..geometry_sample() }));
        let both = built(samples, Default::default(), 2.0);
        for i in 0..90 {
            let ts = i as f64 / 30.0 * 1000.0;
            assert_eq!(both.shift_at(ts), alone.shift_at(ts));
        }
        assert_eq!(both.shift_at(3500.0).norm(), 0.0, "between the segments");
    }

    /// 10 s at 30 fps of a 0.2 Hz sway with a constant velocity, smooth on the scale of the neighbour estimate
    fn slow_walk(confidence: f32) -> Vec<TranslationSample> {
        let position = |t: f64| 0.05 * (std::f64::consts::TAU * 0.2 * t).sin() + 0.5 * t;
        walk(confidence, 100.0).into_iter().map(|s| {
            let t = s.timestamp_us as f64 / 1e6;
            TranslationSample { layer_motion: [(position(t) - position(t - 1.0 / 30.0)) as f32, 0.0], ..s }
        }).collect()
    }

    #[test]
    fn translation_uniform_confidence_keeps_the_curve_and_reference_scales_it() {
        let shift = |samples: Vec<TranslationSample>, reference: f64| {
            let t = built(samples, OpticalTranslationSettings { reference, ..Default::default() }, 2.0);
            (90..210).map(|i| t.shift_at(i as f64 / 30.0 * 1000.0)).collect::<Vec<_>>()
        };
        let full = shift(slow_walk(1.0), 1.0);
        let half = shift(slow_walk(0.5), 1.0);
        let double = shift(slow_walk(1.0), 2.0);
        let peak = full.iter().map(|s| s.x.abs()).fold(0.0, f64::max);
        assert!(peak > 1e-3);
        // Equal confidence everywhere leaves nothing to prefer over the measurement: the neighbour estimate only
        // averages it over +-0.75 s and the prior shrinks it by about 1.5 %, so a 0.2 Hz sway keeps about 97 % of its
        // amplitude. Multiplying the velocity by the confidence, as before, gave exactly half.
        let worst = full.iter().zip(&half).map(|(f, h)| (h - f).norm()).fold(0.0, f64::max);
        assert!(worst < 0.05 * peak, "{worst} vs {peak}");
        for (f, d) in full.iter().zip(&double) { assert!((d - 2.0 * f).norm() < 1e-9); }
        assert!(shift(slow_walk(0.0), 1.0).iter().all(|s| s.norm() == 0.0), "no trusted pair, no layer motion");
    }

    /// Lateral and axial layer motion of varying depth under a retained rotation, every pair fully trusted
    fn trusted_sway() -> (Vec<TranslationSample>, BTreeMap<i64, super::super::Quat64>) {
        let tau = std::f64::consts::TAU;
        let position = |t: f64| [0.02 * (tau * 1.2 * t).sin(), 0.01 * (tau * 0.7 * t).cos(), 0.002 * (tau * 1.3 * t).sin()];
        let samples: Vec<TranslationSample> = (0..300).map(|i| {
            let t = i as f64 / 30.0;
            let (now, before) = (position(t), position(t - 1.0 / 30.0));
            TranslationSample { timestamp_us: (t * 1e6) as i64, track_age_s: 100.0, weight: 1.0,
                layer_motion: [(now[0] - before[0]) as f32, (now[1] - before[1]) as f32], layer_scale_rate: (now[2] - before[2]) as f32,
                far_beta: (2.0 + 0.3 * (tau * 0.1 * t).sin()) as f32, auto_beta: (0.5 + 0.1 * (tau * 0.15 * t).cos()) as f32, ..geometry_sample() }
        }).collect();
        let path = samples.iter().map(|s| {
            let t = s.timestamp_us as f64 / 1e6;
            (s.timestamp_us, super::super::Quat64::from_euler_angles(0.001 * (tau * 1.5 * t).sin(), 0.0005 * (tau * 0.8 * t).cos(), 0.0))
        }).collect();
        (samples, path)
    }

    #[test]
    fn translation_full_confidence_keeps_the_lateral_velocity_weighted_curve() {
        let (samples, path) = trusted_sway();
        for (u, s) in blended_layer_motion(&samples).iter().zip(&samples) {
            assert_eq!(*u, nalgebra::Vector3::new(s.layer_motion[0] as f64, s.layer_motion[1] as f64, s.layer_scale_rate as f64));
        }
        let times: Vec<_> = samples.iter().map(|s| time_difference_s(s.timestamp_us, samples[0].timestamp_us)).collect();
        let geometry: Vec<_> = samples.iter().map(|s| s.geometry().unwrap()).collect();
        for auto in [false, true] {
            let mut t = built(samples.clone(), OpticalTranslationSettings { auto, ..Default::default() }, 0.0);
            assert!(t.rebuild_with_output_path(0.0, &path, 7, &|| false));
            // The accumulation before this change: gain = reference x depth x confidence
            let depths = if auto { filtered_auto_beta(&samples) } else { filtered_far_beta(&samples) };
            let mut position = nalgebra::Vector3::zeros();
            let positions: Vec<_> = samples.iter().enumerate().map(|(i, s)| {
                if i > 0 {
                    let rotation = retained_rotation(&path[&samples[i - 1].timestamp_us], &path[&s.timestamp_us]);
                    let gain = 1.0 * depths[i] * s.weight as f64;
                    position += nalgebra::Vector3::new(rotation.x + gain * s.layer_motion[0] as f64,
                        rotation.y + gain * s.layer_motion[1] as f64, gain * s.layer_scale_rate as f64);
                }
                position
            }).collect();
            let cap = times.last().unwrap() / 6.0;
            let sigma = if auto {
                auto_sigma(&times, &positions, &geometry, Some(cap), &TranslationConfig::resolved(), true, &|| false).unwrap().0.max(0.001)
            } else { 1.0_f64.min(cap) };
            assert_eq!(t.effective_smoothness_s(), sigma);
            let request = high_pass(&times, &positions, sigma, &|| false).unwrap();
            assert!(request.iter().any(|r| r.xy().norm() > 1e-3 && r.z.abs() > 1e-4), "lateral and axial motion are both exercised");
            // The stored curve points, since shift_at takes milliseconds and may interpolate in the last bit
            assert_eq!(t.curve.len(), request.len());
            for (point, want) in t.curve.iter().zip(&request) {
                assert_eq!(point.shift.xy(), want.xy(), "auto={auto} at {}", point.timestamp_us);
                // Translation confidence alone is no longer evidence for the axial component.
                assert_eq!(point.shift.z, 0.0);
            }
        }
    }

    #[test]
    fn translation_untrusted_pairs_in_a_steady_drift_keep_the_trusted_curve() {
        // The 500 mm clip of the diagnosis: the layer drifts about 4 px per pair at a focal length of 60572 px, with a
        // quarter of the pairs untrusted and a sixth partly trusted. 1e-6 is 0.06 px there.
        let focal_ratio = 60572.0 / 2160.0;
        let drift: [f32; 3] = [4.0 / 60572.0, -1.5 / 60572.0, 1e-6];
        let make = |confidence: &dyn Fn(usize) -> f32, scale_by_confidence: bool| -> Vec<TranslationSample> {
            (0..300).map(|i| {
                // The first sample starts the analysis range and has no pair
                let c = if i == 0 { 0.0 } else { confidence(i) };
                let k = if i == 0 { 0.0 } else if scale_by_confidence { c } else { 1.0 };
                TranslationSample { timestamp_us: (i as f64 / 29.97 * 1e6).round() as i64, track_age_s: 100.0, far_beta: 1.0,
                    weight: if scale_by_confidence && i > 0 { 1.0 } else { c },
                    layer_motion: [drift[0] * k, drift[1] * k], layer_scale_rate: drift[2] * k,
                    camera_to_world: [1.0, 0.0, 0.0, 0.0], focal_length_over_short_side: focal_ratio, ..Default::default() }
            }).collect()
        };
        let pattern = |i: usize| -> f32 { match i % 7 { 2 | 5 => 0.0, 4 => 0.4, _ => 1.0 } };
        let trusted = built(make(&|_| 1.0, false), Default::default(), 0.0);
        let mixed = built(make(&pattern, false), Default::default(), 0.0);
        // The previous formula, gain x confidence x motion, is a fully trusted pair with motion scaled by the confidence
        let previous = built(make(&pattern, true), Default::default(), 0.0);
        let end = trusted.samples.last().unwrap().timestamp_us as f64 / 1e6;
        // Largest difference from the trusted curve within 1 s of either end of the range, and further inside
        let difference = |a: &OpticalTranslation| a.samples.iter().fold((0.0f64, 0.0f64), |(near_ends, inside), s| {
            let (t, time) = (s.timestamp_us as f64 / 1e6, s.timestamp_us as f64 / 1000.0);
            let d = (a.shift_at(time) - trusted.shift_at(time)).norm();
            if t < 1.0 || t > end - 1.0 { (near_ends.max(d), inside) } else { (near_ends, inside.max(d)) }
        });
        let (blended, scaled) = (difference(&mixed), difference(&previous));
        println!("steady drift: largest difference from the trusted curve near the ends {:e}, inside {:e} (previous formula {:e}, {:e})",
            blended.0, blended.1, scaled.0, scaled.1);
        assert!(scaled.1 > 1e-5, "the pattern does disturb the previous formula: {}", scaled.1);
        // Near an end only one side has neighbours, so the prior pulls the estimate about twice as hard (about 2 %
        // instead of 1 %), and the high pass carries that some way inside. Bounds accepted by the user on 2026-10-10
        // after the pre-registered 1e-6 for the whole range measured 1.69e-6 at the ends.
        assert!(blended.1 < 1e-6, "inside: {}", blended.1);
        assert!(blended.0 < 2e-6, "near the ends: {}", blended.0);
    }

    #[test]
    fn translation_long_untrusted_stretch_fades_to_the_retained_rotation() {
        // 10 s with no trusted pair from 3 s to 6 s
        let samples: Vec<_> = walk(1.0, 100.0).into_iter().map(|s| {
            let t = s.timestamp_us as f64 / 1e6;
            TranslationSample { weight: if (3.0..6.0).contains(&t) { 0.0 } else { 1.0 }, ..s }
        }).collect();
        let motion = blended_layer_motion(&samples);
        let drift = 0.5 / 30.0;
        // Next to trusted pairs the estimate carries their drift; beyond the 0.75 s reach of every trusted pair it is
        // exactly zero rather than an extrapolated velocity.
        assert!(motion[90].x > 0.8 * drift, "{}", motion[90].x);
        for (s, u) in samples.iter().zip(&motion) {
            let t = s.timestamp_us as f64 / 1e6;
            if t > 2.99 + 0.75 && t < 6.0 - 0.75 { assert_eq!(u.norm(), 0.0, "{t}"); }
        }
        let path: BTreeMap<_, _> = samples.iter().map(|s| {
            let t = s.timestamp_us as f64 / 1e6;
            (s.timestamp_us, super::super::Quat64::from_euler_angles(0.001 * (std::f64::consts::TAU * 1.5 * t).sin(), 0.0, 0.0))
        }).collect();
        // At the shortest smoothness the high pass of the middle second reaches only pairs without layer motion
        let curve = |reference: f64| {
            let mut t = built(samples.clone(), OpticalTranslationSettings { reference, smoothness_s: 0.1, ..Default::default() }, 0.0);
            assert!(t.rebuild_with_output_path(0.0, &path, 7, &|| false));
            t
        };
        let (stretch, rotation_only) = (curve(1.0), curve(0.0));
        let mut compared = 0;
        for s in &samples {
            let (t, time) = (s.timestamp_us as f64 / 1e6, s.timestamp_us as f64 / 1000.0);
            if t >= 4.05 && t <= 4.95 {
                assert!((stretch.shift_at(time) - rotation_only.shift_at(time)).norm() < 1e-4, "{t}");
                compared += 1;
            }
        }
        assert!(compared > 20 && rotation_only.shift_at(4500.0).norm() > 1e-5);
    }

    #[test]
    fn translation_neighbour_estimate_stays_within_its_analysis_range() {
        // Range 0 ends in a fast trusted drift; range 1 starts right after with untrusted pairs, then drifts the other way
        let sample = |i: i64, segment: u32, x: f32, weight: f32| TranslationSample { timestamp_us: i * 33_333, track_age_s: 100.0,
            segment, layer_motion: [x, 0.0], far_beta: 1.0, weight, ..geometry_sample() };
        let first: Vec<_> = (0..90).map(|i| sample(i, 0, if i == 0 { 0.0 } else { 0.05 }, if i == 0 { 0.0 } else { 1.0 })).collect();
        // Its first sample starts the range and has no pair; the next nine pairs are untrusted
        let second: Vec<_> = (90..180).map(|i| if i - 90 < 10 { sample(i, 1, 0.0, 0.0) } else { sample(i, 1, -0.01, 1.0) }).collect();
        let motion = blended_layer_motion(&second);
        assert!(motion[1..10].iter().all(|u| u.x < 0.0 && u.x > -0.01), "taken from range 1's own pairs");
        let alone = built(second.clone(), Default::default(), 0.0);
        let both = built(first.iter().chain(&second).copied().collect(), Default::default(), 0.0);
        for s in &second {
            let time = s.timestamp_us as f64 / 1000.0;
            assert_eq!(both.shift_at(time), alone.shift_at(time));
        }
        assert!(alone.shift_at(3500.0).norm() > 1e-6);
    }

    #[test]
    fn bad_samples_never_reach_the_curve() {
        let mut samples = walk(1.0, 100.0);
        samples[100].layer_motion = [f32::NAN, 0.0];
        samples[150].layer_scale_rate = f32::INFINITY;
        samples[200].far_beta = f32::NAN;
        let t = built(samples, Default::default(), 2.0);
        for i in 0..3000 {
            let s = t.shift_at(i as f64 * 3.4);
            assert!(s.iter().all(|v| v.is_finite()), "at {} ms: {s:?}", i as f64 * 3.4);
        }
    }

    #[test]
    fn degenerate_inputs_do_not_panic() {
        assert_eq!(built(Vec::new(), Default::default(), 2.0).shift_at(100.0).norm(), 0.0);
        assert_eq!(built(vec![walk(1.0, 100.0)[5]], Default::default(), 2.0).shift_at(166.0).norm(), 0.0);
        let mut shuffled = walk(1.0, 100.0);
        shuffled.reverse();
        shuffled.push(shuffled[10]);
        let a = built(shuffled, Default::default(), 2.0);
        let b = built(walk(1.0, 100.0), Default::default(), 2.0);
        assert_eq!(a.shift_at(5010.0), b.shift_at(5010.0), "order and duplicates don't matter");
        let zero_smooth = built(walk(1.0, 100.0), OpticalTranslationSettings { smoothness_s: 0.0, ..Default::default() }, 2.0);
        assert!(zero_smooth.shift_at(5010.0).iter().all(|v| v.is_finite()));
    }

    #[test]
    fn settings_and_reloading_rebuild_the_curve() {
        let mut t = OpticalTranslation::new(walk(1.0, 100.0), Default::default());
        let before = t.shift_at(5010.0);
        t.set_settings(OpticalTranslationSettings { reference: 0.5, ..Default::default() });
        assert!((t.shift_at(5010.0).x - 0.5 * before.x).abs() < 1e-9);
        let text = crate::util::compress_to_base91_cbor(&t).unwrap();
        let mut back: OpticalTranslation = crate::util::decompress_from_base91_cbor(&text).unwrap();
        assert_eq!(back.shift_at(5010.0).norm(), 0.0, "no curve until rebuilt");
        back.rebuild();
        assert_eq!(back.shift_at(5010.0), t.shift_at(5010.0));
    }

    #[test]
    fn translation_smoothness_stays_within_a_sixth_of_the_segment() {
        // Ten seconds: neither the requested smoothness nor the strongest automatic one passes 10 s / 6
        let samples = walk(1.0, 100.0);
        let length = (samples.last().unwrap().timestamp_us - samples[0].timestamp_us) as f64 / 1e6;
        let manual = built(samples.clone(), OpticalTranslationSettings { smoothness_s: 5.0, ..Default::default() }, 2.0);
        assert!((manual.effective_smoothness_s() - length / 6.0).abs() < 1e-12, "{}", manual.effective_smoothness_s());
        let small: Vec<_> = samples.iter().map(|s| TranslationSample { layer_motion: [s.layer_motion[0] * 1e-3, 0.0], ..*s }).collect();
        let auto = built(small, OpticalTranslationSettings { auto: true, ..Default::default() }, 2.0);
        assert!(auto.effective_smoothness_s() <= length / 6.0 + 1e-12, "{}", auto.effective_smoothness_s());
        // Below the cap the request stands
        assert_eq!(built(samples, OpticalTranslationSettings { smoothness_s: 1.0, ..Default::default() }, 2.0).effective_smoothness_s(), 1.0);
    }

    #[test]
    fn translation_range_ends_follow_the_one_sided_line() {
        // 1.2 s of samples, positions 0 except 0.5 at 0.1 s from the layer motion: within the budget the curve is the
        // request itself, and the first sample takes the line fitted to the side after it
        let samples: Vec<_> = (0..13).map(|i| TranslationSample {
            timestamp_us: i * 100_000,
            position: [0.0; 3], ref_inv_depth: 1.0, confidence: 1.0, track_age_s: 100.0, segment: 0,
            layer_motion: [match i { 1 => 0.5, 2 => -0.5, _ => 0.0 }, 0.0], far_beta: 1.0, weight: 1.0, ..geometry_sample()
        }).collect();
        let sigma = 0.09;
        let t = built(samples, OpticalTranslationSettings { smoothness_s: sigma, ..Default::default() }, 0.0);
        assert_eq!(t.effective_smoothness_s(), sigma);
        let positions = [0.0, 0.5, 0.0, 0.0];
        let (mut s0, mut s1, mut s2, mut m0, mut m1) = (0.0, 0.0, 0.0, 0.0, 0.0);
        for (k, p) in positions.iter().enumerate() {
            let dt = k as f64 * 0.1;
            if dt > 3.0 * sigma { continue; }
            let w = (-0.5 * (dt / sigma).powi(2)).exp();
            s0 += w; s1 += w * dt; s2 += w * dt * dt; m0 += w * p; m1 += w * dt * p;
        }
        let want = -(m0 * s2 - m1 * s1) / (s0 * s2 - s1 * s1);
        assert!((t.shift_at(0.0).x - want).abs() < 1e-12, "{} vs {want}", t.shift_at(0.0).x);
        assert!(want.abs() > 0.01, "the end is not held at zero");
    }

    fn naive_zero_confidence_weight_sum(mut distance_us: i128, interval_us: i128) -> f64 {
        let mut sum = 0.0;
        while distance_us <= 750_000 {
            sum += (-0.5 * (distance_us as f64 / 250_000.0).powi(2)).exp();
            distance_us += interval_us;
        }
        sum
    }

    #[test]
    fn cached_zero_confidence_weights_match_discrete_sums() {
        let mut cache = ZeroConfidenceCache::default();
        for (distance, interval) in [(100_000, 100_000), (100_010, 100_003), (27_182, 12_345), (750_000, 250_000), (1_000_000, 1_000_000)] {
            let got = cache.sum(distance, interval);
            let want = naive_zero_confidence_weight_sum(distance, interval);
            assert!((got - want).abs() < 1e-12 * want.max(1.0), "distance={distance} interval={interval} got {got} want {want}");
        }
    }

    #[test]
    fn dense_zero_confidence_grid_is_built_once_for_different_queries() {
        let mut cache = ZeroConfidenceCache::default();
        let first = cache.sum(1, 1);
        assert_eq!(cache.evaluated_weights, 750_000);
        let second = cache.sum(2, 1);
        assert!((second - (first - (-0.5 * (1.0_f64 / 250_000.0).powi(2)).exp())).abs() < 1e-9);
        for distance in [100_000, 200_000, 500_000, 750_000] {
            let got = cache.sum(distance, 1);
            let want = naive_zero_confidence_weight_sum(distance, 1);
            assert!((got - want).abs() < 1e-12 * want.max(1.0), "distance={distance} got {got} want {want}");
        }
        assert_eq!(cache.evaluated_weights, 750_000, "queries on the same grid must reuse the suffix weights");
        assert_eq!(cache.suffixes.len(), 1);
    }

    #[test]
    fn high_pass_matches_a_direct_weighted_least_squares_line() {
        // Uneven times, a lone sample far from the others, and a constant velocity that has to come out as nothing
        let mut times = vec![0.0, 0.004, 0.011, 0.05, 0.051, 0.12, 0.2, 0.33, 0.34, 0.5];
        times.push(5.0);
        let positions: Vec<_> = times.iter().enumerate().map(|(i, t)| nalgebra::Vector3::new(
            0.3 * t + 0.01 * (i as f64 * 1.7).sin(), -0.2 * t + 0.02 * (i as f64 * 0.9).cos(), 0.05 * t * t)).collect();
        let sigma = 0.1;
        let request = high_pass(&times, &positions, sigma, &|| false).unwrap();
        for i in 0..times.len() {
            let (mut a, mut b) = (nalgebra::Matrix2::<f64>::zeros(), nalgebra::Matrix2x3::<f64>::zeros());
            for j in 0..times.len() {
                // The window as high_pass takes it
                if times[j] < times[i] - 3.0 * sigma || times[j] > times[i] + 3.0 * sigma { continue; }
                let dt = times[j] - times[i];
                let w = (-0.5 * (dt / sigma).powi(2)).exp();
                let x = nalgebra::Vector2::new(1.0, dt);
                a += x * x.transpose() * w;
                b += x * positions[j].transpose() * w;
            }
            let line = match a.try_inverse() { Some(inverse) => (inverse * b).row(0).transpose(), None => positions[i] };
            assert!((request[i] - (positions[i] - line)).norm() < 1e-9, "{i}: {} vs {}", request[i], positions[i] - line);
        }
        assert_eq!(request[times.len() - 1], nalgebra::Vector3::zeros(), "a lone sample is its own line");
        let steady: Vec<_> = times.iter().map(|t| nalgebra::Vector3::new(0.3 * t, -0.2 * t, 0.0)).collect();
        assert!(high_pass(&times, &steady, sigma, &|| false).unwrap().iter().all(|r| r.norm() < 1e-12), "a constant velocity stays");
    }

    #[test]
    fn high_pass_of_even_samples_is_the_gaussian_average_away_from_the_ends() {
        let times: Vec<_> = (0..200).map(|i| i as f64 / 50.0).collect();
        let positions: Vec<_> = times.iter().map(|t| nalgebra::Vector3::new((t * 7.0).sin(), (t * 3.0).cos(), t * t)).collect();
        // No sample sits on the window's edge, where rounding could take it on one side only
        let sigma = 0.31;
        let request = high_pass(&times, &positions, sigma, &|| false).unwrap();
        for i in 50..150 {
            let (mut sum, mut weights) = (nalgebra::Vector3::zeros(), 0.0);
            for j in 0..times.len() {
                let dt = times[j] - times[i];
                if dt.abs() > 3.0 * sigma { continue; }
                let w = (-0.5 * (dt / sigma).powi(2)).exp();
                sum += positions[j] * w;
                weights += w;
            }
            assert!((request[i] - (positions[i] - sum / weights)).norm() < 1e-9, "{i}");
        }
    }

    #[test]
    fn zero_confidence_cache_respects_its_payload_budget() {
        let mut cache = ZeroConfidenceCache { payload_limit: 64, ..Default::default() };
        let cached = cache.sum(100_000, 100_000);
        assert_eq!(cache.payload_bytes, 64);
        assert_eq!(cache.suffixes.len(), 1);
        let evaluated = cache.evaluated_weights;
        for distance in [10_000, 110_000, 210_000] {
            let got = cache.sum(distance, 100_000);
            assert_eq!(got, naive_zero_confidence_weight_sum(distance, 100_000), "budget fallback must keep every discrete term");
            assert_eq!(cache.payload_bytes, 64);
            assert_eq!(cache.suffixes.len(), 1);
        }
        let after_fallback = cache.evaluated_weights;
        assert!(after_fallback > evaluated);
        assert_eq!(cache.sum(100_000, 100_000), cached, "already cached grids remain usable at the budget limit");
        assert_eq!(cache.evaluated_weights, after_fallback);
        let mut none = ZeroConfidenceCache { payload_limit: 0, ..Default::default() };
        assert_eq!(none.sum(100_000, 100_000), naive_zero_confidence_weight_sum(100_000, 100_000));
        assert_eq!(none.payload_bytes, 0);
        assert!(none.suffixes.is_empty());
    }

    #[test]
    fn zero_confidence_cache_respects_its_grid_budget() {
        let mut cache = ZeroConfidenceCache { grid_limit: 2, ..Default::default() };
        cache.sum(100_000, 100_000);
        cache.sum(200_000, 200_000);
        assert_eq!(cache.suffixes.len(), 2);
        let payload = cache.payload_bytes;
        let got = cache.sum(150_000, 150_000);
        assert_eq!(got, naive_zero_confidence_weight_sum(150_000, 150_000));
        assert_eq!(cache.suffixes.len(), 2);
        assert_eq!(cache.payload_bytes, payload);
        let evaluated = cache.evaluated_weights;
        cache.sum(300_000, 100_000);
        assert_eq!(cache.evaluated_weights, evaluated, "a different query on a cached grid must still reuse its weights");
        let mut none = ZeroConfidenceCache { grid_limit: 0, ..Default::default() };
        assert_eq!(none.sum(100_000, 100_000), naive_zero_confidence_weight_sum(100_000, 100_000));
        assert!(none.suffixes.is_empty());
        assert_eq!(none.payload_bytes, 0);
    }

    #[test]
    fn depth_filter_preserves_constant_gain_and_rejects_invalid_support() {
        let mut samples: Vec<_> = (0..61).map(sample).collect();
        samples[20].far_beta = 0.0;
        samples[21].far_beta = f32::NAN;
        samples[22].far_beta = -1.0;
        samples[23].far_beta = 1000.0;
        samples[23].weight = 0.0;
        let depths = filtered_far_beta(&samples);
        for depth in depths { assert!((depth - 2.0).abs() < 1e-12); }
        for sample in &mut samples { sample.weight = 0.0; }
        assert!(filtered_far_beta(&samples).iter().all(|rho| *rho == 0.0));
    }

    #[test]
    fn depth_filter_respects_time_density_and_arbitrary_depth_scale() {
        let make = |times: Vec<f64>| times.into_iter().map(|t| TranslationSample {
            timestamp_us: (t*1e6).round() as i64, far_beta: (2.0 + 0.2*t) as f32,
            ..sample(0)
        }).collect::<Vec<_>>();
        let regular = make((0..101).map(|i| i as f64 * 0.02).collect());
        let mut times: Vec<_> = (0..101).map(|i| i as f64 * 0.02).collect();
        times.extend((0..100).map(|i| i as f64 * 0.02 + 0.01).filter(|t| *t > 1.0));
        times.sort_by(f64::total_cmp);
        let irregular = make(times);
        let regular_depth = filtered_far_beta(&regular)[50];
        let index = irregular.iter().position(|s| s.timestamp_us == 1_000_000).unwrap();
        let irregular_depth = filtered_far_beta(&irregular)[index];
        assert!((regular_depth-irregular_depth).abs() < 0.0001);
        let scaled: Vec<_> = irregular.iter().map(|s| TranslationSample { far_beta: s.far_beta * 8.0, ..*s }).collect();
        assert!((filtered_far_beta(&scaled)[index] - 8.0*irregular_depth).abs() < 1e-12);
    }

    #[test]
    fn missing_or_unknown_geometry_stays_unavailable_without_dropping_samples() {
        let mut t = OpticalTranslation::new(walk(1.0, 100.0), Default::default());
        t.applies = true;
        assert!(t.is_active());
        let samples = t.samples.clone();
        t.geometry_version = 0;
        t.rebuild();
        assert!(!t.is_active());
        assert_eq!(t.samples, samples);
        t.geometry_version = GEOMETRY_VERSION + 1;
        t.rebuild();
        assert!(!t.has_valid_geometry());
        t.geometry_version = GEOMETRY_VERSION;
        t.samples[30].focal_length_over_short_side = 0.0;
        t.rebuild();
        assert!(!t.has_valid_geometry());
        assert_eq!(t.shift_at(1000.0), nalgebra::Vector3::zeros());
    }

    #[test]
    fn cancelled_curve_build_keeps_the_previous_complete_curve() {
        let mut t = built(walk(1.0, 100.0), Default::default(), 2.0);
        let before = t.shift_at(5010.0);
        let calls = std::cell::Cell::new(0);
        assert!(!t.rebuild_with_cancel(2.0, &|| { calls.set(calls.get()+1); calls.get() > 20 }));
        assert_eq!(before, t.shift_at(5010.0));
    }

    #[test]
    fn translation_camera_curve_is_independent_of_pose_and_keeps_the_final_guard() {
        let mut t = OpticalTranslation::with_curve(vec![(0,[0.5,0.0,2.0]),(1_000_000,[0.5,0.0,2.0])]);
        t.settings.along_axis = false;
        let measured = nalgebra::UnitQuaternion::identity();
        let corrected = nalgebra::UnitQuaternion::from_euler_angles(0.0,0.02,0.0);
        let config = TranslationConfig::DEFAULT;
        let applied = t.camera_shift_at(&corrected,500.0,1080.0,2160.0,false,&config);
        assert_eq!(t.camera_shift_at(&measured,500.0,1080.0,2160.0,false,&config), applied);
        let actual_fraction = applied.xy().norm()*2.0;
        assert!(actual_fraction>0.039 && actual_fraction<=config.max_shift);
        assert_eq!(applied.z,0.0);
    }

    #[test]
    fn larger_lateral_range_keeps_the_original_axial_guard() {
        let mut t = OpticalTranslation::with_curve(vec![(0,[0.5,0.0,0.5]),(1_000_000,[0.5,0.0,0.5])]);
        t.settings.along_axis = true;
        let source = nalgebra::UnitQuaternion::identity();
        let old = TranslationConfig { max_shift: 0.04, ..TranslationConfig::DEFAULT };
        let new = TranslationConfig::DEFAULT;
        let before = t.camera_shift_at(&source,500.0,2160.0,2160.0,false,&old);
        let after = t.camera_shift_at(&source,500.0,2160.0,2160.0,false,&new);
        assert!(after.xy().norm() > before.xy().norm() * 1.9);
        assert!(after.xy().norm() <= new.max_shift);
        assert_eq!(after.z, before.z);
        assert!(after.z.abs() <= 0.04);
        t.settings.along_axis = false;
        assert_eq!(t.camera_shift_at(&source,500.0,2160.0,2160.0,false,&new).z,0.0);
    }

    #[test]
    fn translation_auto_holds_the_auto_layer_and_ignores_the_manual_values() {
        let samples: Vec<_> = walk(1.0, 100.0).into_iter().map(|s| TranslationSample { auto_beta: 0.5, ..s }).collect();
        let auto = built(samples.clone(), OpticalTranslationSettings { reference: 2.0, smoothness_s: 0.2, auto: true, ..Default::default() }, 0.0);
        let sigma = auto.effective_smoothness_s();
        assert!(sigma > 0.2, "the manual smoothness is not used: {sigma}");
        // The same curve as a manual build whose far layer is the automatic one, at the chosen smoothness
        let manual = built(samples.iter().map(|s| TranslationSample { far_beta: 0.5, ..*s }).collect(),
            OpticalTranslationSettings { reference: 1.0, smoothness_s: sigma, ..Default::default() }, 0.0);
        for i in 30..270 {
            let time = i as f64 / 30.0 * 1000.0;
            assert!((auto.shift_at(time) - manual.shift_at(time)).norm() < 1e-12, "{time}");
        }
        assert!(auto.shift_at(5010.0).norm() > 1e-4);
    }

    #[test]
    fn translation_auto_without_auto_depths_holds_the_far_layer() {
        let auto = built(walk(1.0, 100.0), OpticalTranslationSettings { auto: true, ..Default::default() }, 0.0);
        let manual = built(walk(1.0, 100.0), OpticalTranslationSettings { smoothness_s: auto.effective_smoothness_s(), ..Default::default() }, 0.0);
        for time in [1000.0, 3333.0, 5010.0, 8000.0] {
            assert!((auto.shift_at(time) - manual.shift_at(time)).norm() < 1e-12, "{time}");
        }
    }

    #[test]
    fn translation_auto_off_keeps_the_checksum_and_on_changes_it() {
        let mut t = OpticalTranslation::new(walk(1.0, 100.0), Default::default());
        t.applies = true;
        let before = t.checksum();
        t.samples[10].auto_beta = 0.0;
        assert_eq!(t.checksum(), before, "unset automatic depths hash like before");
        t.settings.auto = true;
        assert_ne!(t.checksum(), before);
    }

    /// One minute at 25 fps: a 0.2 Hz sway whose request outgrows the budget as the smoothing gets stronger
    fn slow_sway() -> (Vec<f64>, Vec<nalgebra::Vector3<f64>>, Vec<smoothing::Geometry>) {
        let times: Vec<_> = (0..1500).map(|i| i as f64 / 25.0).collect();
        let positions = times.iter().map(|t| nalgebra::Vector3::new(0.2 * (std::f64::consts::TAU * 0.2 * t).sin() + 0.1 * t, 0.0, 0.0)).collect();
        let geometry = vec![smoothing::Geometry { world_to_camera: nalgebra::Matrix3::identity(), focal_ratio: 1.0 }; times.len()];
        (times, positions, geometry)
    }

    #[test]
    fn translation_auto_smoothness_is_the_strongest_that_fits_the_budget() {
        let (times, positions, geometry) = slow_sway();
        let config = TranslationConfig::DEFAULT;
        let over = |sigma: f64| over_budget_time(&times, &high_pass(&times, &positions, sigma, &|| false).unwrap(), &geometry,
            config.max_shift * 0.5, config.max_axial_shift() * 0.5, true);
        let (sigma, chosen_over) = auto_sigma(&times, &positions, &geometry, None, &config, true, &|| false).unwrap();
        assert!(sigma > 0.3 && sigma < 0.8, "{sigma}");
        assert_eq!(chosen_over, over(sigma));
        assert!(chosen_over <= AUTO_OVER_BUDGET_TIME);
        assert!(over(sigma * 10.0_f64.powf(1.0 / AUTO_SIGMA_STEPS_PER_DECADE)) > AUTO_OVER_BUDGET_TIME, "the next step overruns");
        // Small motion fits at the strongest smoothing, which the track age still caps
        let small: Vec<_> = positions.iter().map(|p| p * 0.01).collect();
        assert_eq!(auto_sigma(&times, &small, &geometry, None, &config, true, &|| false).unwrap().0, AUTO_SIGMA_MAX_S);
        assert_eq!(auto_sigma(&times, &small, &geometry, Some(2.5), &config, true, &|| false).unwrap().0, 2.5);
        assert_eq!(auto_sigma(&times, &small, &geometry, Some(0.05), &config, true, &|| false).unwrap().0, 0.05);
        // Motion too large for any smoothing takes the weakest one
        let large: Vec<_> = positions.iter().map(|p| p * 1000.0).collect();
        assert_eq!(auto_sigma(&times, &large, &geometry, None, &config, true, &|| false).unwrap().0, AUTO_SIGMA_MIN_S);
        assert!(auto_sigma(&times, &positions, &geometry, None, &config, true, &|| true).is_none(), "cancellation");
    }

    #[test]
    fn translation_high_pass_helper_matches_the_manual_curve_before_the_budget() {
        // The request the rebuild constrains is exactly the helper's output for small motion that fits the budget
        let t = built(walk(1.0, 100.0), Default::default(), 0.0);
        let samples = walk(1.0, 100.0);
        let times: Vec<_> = samples.iter().map(|s| time_difference_s(s.timestamp_us, samples[0].timestamp_us)).collect();
        let mut position = nalgebra::Vector3::zeros();
        let positions: Vec<_> = samples.iter().enumerate().map(|(i, s)| {
            if i > 0 { position += nalgebra::Vector3::new(2.0 * s.layer_motion[0] as f64, 2.0 * s.layer_motion[1] as f64, 0.0); }
            position
        }).collect();
        let request = high_pass(&times, &positions, 1.0, &|| false).unwrap();
        for (sample, want) in samples.iter().zip(&request) {
            assert!((t.shift_at(sample.timestamp_us as f64 / 1000.0) - want).norm() < 1e-12);
        }
    }

    #[test]
    fn changing_the_arbitrary_position_scale_does_not_change_compensation() {
        let original = walk(1.0,100.0);
        let scaled:Vec<_> = original.iter().map(|s|TranslationSample {
            position:s.position.map(|v|v*8.0),ref_inv_depth:s.ref_inv_depth/8.0,..*s
        }).collect();
        let a=built(original,Default::default(),2.0);
        let b=built(scaled,Default::default(),2.0);
        for time in [0.0,50.0,300.0,1200.0,5010.0,9200.0] {
            assert_eq!(a.shift_at(time),b.shift_at(time));
        }
    }

    #[test]
    fn physical_cubic_spline_reproduces_polynomials_and_is_c2() {
        // Non-uniform n = 6 cubic polynomial reproduction
        let times = [0.0, 0.03, 0.08, 0.11, 0.19, 0.25];
        let poly = |t: f64| 0.2 - 0.5 * t + 0.3 * t * t - 0.07 * t * t * t;
        let values: Vec<f64> = times.iter().map(|&t| poly(t)).collect();
        let coeffs = fit_not_a_knot_cubic_1d(&times, &values).unwrap();
        let seg = PhysicalSplineSegment {
            first_ts_us: 1_000_000,
            last_ts_us: 1_250_000,
            times_s: times.to_vec(),
            coeffs_x: coeffs.clone(),
            coeffs_y: coeffs.clone(),
        };
        for step in 0..=50 {
            let t = 0.25 * (step as f64 / 50.0);
            let got = seg.eval(1_000_000.0 + t * 1e6);
            assert!((got.x - poly(t)).abs() < 1e-12, "t={t} got={} want={}", got.x, poly(t));
            assert!((got.y - poly(t)).abs() < 1e-12);
        }
        // Check C0, C1, and C2 continuity across interior knots on a sine wave
        let sine_vals: Vec<f64> = times.iter().map(|&t| (std::f64::consts::TAU * 3.0 * t).sin()).collect();
        let sc = fit_not_a_knot_cubic_1d(&times, &sine_vals).unwrap();
        for i in 0..sc.len() - 1 {
            let h = times[i + 1] - times[i];
            let left_val = eval_cubic(&sc[i], h);
            let right_val = sc[i + 1][0];
            let left_d1 = sc[i][1] + h * (2.0 * sc[i][2] + 3.0 * h * sc[i][3]);
            let right_d1 = sc[i + 1][1];
            let left_d2 = 2.0 * sc[i][2] + 6.0 * h * sc[i][3];
            let right_d2 = 2.0 * sc[i + 1][2];
            assert!((left_val - right_val).abs() < 1e-12);
            assert!((left_d1 - right_d1).abs() < 1e-12);
            assert!((left_d2 - right_d2).abs() < 1e-11);
        }
        // n = 3 quadratic reproduction
        let t3 = [0.0, 0.04, 0.13];
        let quad = |t: f64| 0.1 + 0.4 * t - 0.25 * t * t;
        let c3 = fit_not_a_knot_cubic_1d(&t3, &t3.map(quad)).unwrap();
        let seg3 = PhysicalSplineSegment {
            first_ts_us: 0,
            last_ts_us: 130_000,
            times_s: t3.to_vec(),
            coeffs_x: c3.clone(),
            coeffs_y: c3,
        };
        for step in 0..=26 {
            let t = 0.13 * (step as f64 / 26.0);
            assert!((seg3.eval(t * 1e6).x - quad(t)).abs() < 1e-12);
        }
        // n = 2 linear reproduction
        let t2 = [0.0, 0.05];
        let lin = |t: f64| -0.3 + 0.8 * t;
        let c2 = fit_not_a_knot_cubic_1d(&t2, &t2.map(lin)).unwrap();
        let seg2 = PhysicalSplineSegment {
            first_ts_us: 0,
            last_ts_us: 50_000,
            times_s: t2.to_vec(),
            coeffs_x: c2.clone(),
            coeffs_y: c2,
        };
        assert!((seg2.eval(25_000.0).x - lin(0.025)).abs() < 1e-12);
        // Exact zero at frame center
        let anchor = PhysicalFrameAnchor {
            segment: &seg,
            frame_time_ms: 1120.0,
            frame_value: seg.eval(1_120_000.0),
            delta_limit: 1.0,
            inverted: false,
        };
        assert_eq!(anchor.delta_at(1120.0), nalgebra::Vector2::zeros());
    }

    #[test]
    fn physical_delta_decouples_retained_rotation_and_respects_segments_and_reference_zero() {
        let samples = walk(1.0, 100.0);
        let path: BTreeMap<_, _> = samples.iter().map(|s| {
            let t = s.timestamp_us as f64 / 1e6;
            (s.timestamp_us, super::super::Quat64::from_euler_angles(
                0.005 * (std::f64::consts::TAU * 2.0 * t).sin(),
                0.004 * (std::f64::consts::TAU * 1.5 * t).cos(),
                0.0,
            ))
        }).collect();
        let config = TranslationConfig { row_mode: TranslationRowMode::Physical, ..TranslationConfig::DEFAULT };
        let plain = built(samples.clone(), Default::default(), 0.0);
        let mut with_rot = built(samples.clone(), Default::default(), 0.0);
        assert!(with_rot.rebuild_with_output_path(0.0, &path, 9, &|| false));

        // Retained rotation moves the frame shift curve substantially, but leaves physical intra-frame delta identical.
        let mut max_shift_diff = 0.0_f64;
        for i in 100..200 {
            let frame_ms = samples[i].timestamp_us as f64 / 1000.0;
            max_shift_diff = max_shift_diff.max((with_rot.shift_at(frame_ms) - plain.shift_at(frame_ms)).norm());
            for dt in [-12.0, -4.0, 0.0, 4.0, 12.0] {
                let a = plain.physical_camera_delta_at(frame_ms + dt, frame_ms, 1080.0, 1400.0, false, &config);
                let b = with_rot.physical_camera_delta_at(frame_ms + dt, frame_ms, 1080.0, 1400.0, false, &config);
                assert_eq!(a.x.to_bits(), b.x.to_bits(), "frame={frame_ms} dt={dt}");
                assert_eq!(a.y.to_bits(), b.y.to_bits(), "frame={frame_ms} dt={dt}");
            }
        }
        assert!(max_shift_diff > 1e-3, "retained rotation must affect shift_at: {max_shift_diff}");
        assert!(plain.physical_camera_delta_at(5012.0, 5000.0, 1080.0, 1400.0, false, &config).norm() > 1e-4);

        // reference == 0 means infinity layer -> zero physical intra-frame delta.
        let mut zero_ref = built(samples.clone(), OpticalTranslationSettings { reference: 0.0, ..Default::default() }, 0.0);
        assert!(zero_ref.rebuild_with_output_path(0.0, &path, 9, &|| false));
        for dt in [-12.0, 0.0, 12.0] {
            assert_eq!(zero_ref.physical_camera_delta_at(5000.0 + dt, 5000.0, 1080.0, 1400.0, false, &config), nalgebra::Vector2::zeros());
        }

        // Segments stay isolated and gaps between segments return zero.
        let mut seg_samples = walk(1.0, 100.0);
        seg_samples.truncate(90);
        let seg0_only = built(seg_samples.clone(), Default::default(), 2.0);
        seg_samples.extend((120..210).map(|i| TranslationSample {
            timestamp_us: (i as f64 / 30.0 * 1e6) as i64,
            ref_inv_depth: 0.01,
            confidence: 1.0,
            track_age_s: 100.0,
            segment: 1,
            layer_motion: [-0.01, 0.005],
            far_beta: 2.0,
            weight: 1.0,
            ..geometry_sample()
        }));
        let both = built(seg_samples, Default::default(), 2.0);
        for i in 5..85 {
            let ms = i as f64 / 30.0 * 1000.0;
            assert_eq!(
                both.physical_camera_delta_at(ms + 8.0, ms, 1080.0, 1400.0, false, &config),
                seg0_only.physical_camera_delta_at(ms + 8.0, ms, 1080.0, 1400.0, false, &config),
            );
        }
        assert_eq!(both.physical_camera_delta_at(3508.0, 3500.0, 1080.0, 1400.0, false, &config), nalgebra::Vector2::zeros());

        // Depth-segment scale jump preserves physical delta in image units.
        let base: Vec<_> = (0..180).map(|i| TranslationSample {
            layer_motion: [0.001 * (i as f32 * 0.13).sin(), -0.002],
            layer_scale_rate: 0.0003,
            far_beta: 1.0,
            auto_beta: 1.0,
            depth_segment: u32::from(i >= 90),
            weight: if (85..95).contains(&i) { 0.0 } else { 1.0 },
            ..sample(i)
        }).collect();
        let mut scaled = base.clone();
        for s in &mut scaled[90..] {
            for v in &mut s.layer_motion { *v *= 32.0; }
            s.layer_scale_rate *= 32.0;
            s.far_beta /= 32.0;
            s.auto_beta /= 32.0;
        }
        for auto in [false, true] {
            let settings = OpticalTranslationSettings { auto, ..Default::default() };
            let a = OpticalTranslation::new(base.clone(), settings);
            let b = OpticalTranslation::new(scaled.clone(), settings);
            for i in 5..175 {
                let frame_ms = base[i].timestamp_us as f64 / 1000.0;
                for dt in [-10.0, 10.0] {
                    let da = a.physical_camera_delta_at(frame_ms + dt, frame_ms, 2160.0, 4616.63, false, &config);
                    let db = b.physical_camera_delta_at(frame_ms + dt, frame_ms, 2160.0, 4616.63, false, &config);
                    assert!((da - db).norm() * 4616.63 < 0.01, "auto={auto} i={i} dt={dt}: {da:?} vs {db:?}");
                }
            }
        }
    }
}
