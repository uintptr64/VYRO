//! Time-decayed online logistic regression with diagonal uncertainty (LinUCB style).

use crate::features::{FEATURE_DIM, FeatureVec};
use serde::{Deserialize, Serialize};

/// Taste half-life: about 30 days.
pub(crate) const HALF_LIFE_SECS: f32 = 30.0 * 86_400.0;
/// Learning rate of the online SGD step.
const LEARNING_RATE: f32 = 0.08;
/// L2 regularisation on the effective weights.
const L2: f32 = 1e-4;
/// Prior diagonal precision for the uncertainty bonus.
pub(crate) const UNCERTAINTY_LAMBDA: f32 = 0.25;
/// Rescale stored weights before the decay scale gets too small for f32.
const RESCALE_BELOW: f32 = 0.05;

/// Decay factor over a time difference in Unix seconds.
pub(crate) fn decay_factor(from: u64, to: u64) -> f32 {
    if to <= from {
        return 1.0;
    }
    let dt = (to - from) as f32;
    0.5f32.powf(dt / HALF_LIFE_SECS)
}

/// Time-decayed value (used for affinities).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Affinity {
    pub score: f32,
    pub last: u64,
}

impl Affinity {
    pub(crate) fn new(score: f32, now: u64) -> Self {
        Self { score, last: now }
    }

    pub(crate) fn decayed(&self, now: u64) -> f32 {
        self.score * decay_factor(self.last, now)
    }

    pub(crate) fn add(&mut self, delta: f32, now: u64) {
        self.score = self.decayed(now) + delta;
        self.last = now;
    }
}

/// Online logistic regression over hashed features. Weights and the diagonal
/// Fisher accumulator share one global decay scale so time decay is O(1) per event.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct OnlineModel {
    pub w: Vec<f32>,
    pub var: Vec<f32>,
    pub scale: f32,
    pub last_decay: u64,
    pub updates: u64,
}

impl OnlineModel {
    pub(crate) fn new(now: u64) -> Self {
        Self {
            w: vec![0.0; FEATURE_DIM],
            var: vec![0.0; FEATURE_DIM],
            scale: 1.0,
            last_decay: now,
            updates: 0,
        }
    }

    /// Apply elapsed decay to the global scale. Replay calls this with event times,
    /// so it stays deterministic.
    pub(crate) fn decay_to(&mut self, now: u64) {
        if now <= self.last_decay {
            return;
        }
        let f = decay_factor(self.last_decay, now);
        self.scale *= f;
        self.last_decay = now;
        if self.scale < RESCALE_BELOW {
            for v in &mut self.w {
                *v *= self.scale;
            }
            for v in &mut self.var {
                *v *= self.scale;
            }
            self.scale = 1.0;
        }
    }

    /// Effective decay scale at `now` (read-only; computed once per `recommend`).
    pub(crate) fn scale_at(&self, now: u64) -> f32 {
        self.scale * decay_factor(self.last_decay, now)
    }

    /// Prepare effective weights and inverse precisions once per `recommend`.
    pub(crate) fn scorer_at(&self, now: u64) -> ModelScorer {
        let s = self.scale_at(now);
        let w_eff = self.w.iter().map(|w| *w * s).collect();
        let inv_var = self.var.iter().map(|var| 1.0 / (UNCERTAINTY_LAMBDA + s * *var)).collect();
        ModelScorer { w_eff, inv_var }
    }

    /// One online SGD step with time decay and L2.
    pub(crate) fn update(&mut self, features: &FeatureVec, target: f32, weight: f32, now: u64) {
        self.decay_to(now);
        let mut z = 0.0;
        for &i in features.indices() {
            z += self.w[i as usize] * self.scale;
        }
        let p = sigmoid(z);
        let err = (target - p) * weight;
        let inv_scale = 1.0 / self.scale;
        for &i in features.indices() {
            let i = i as usize;
            let eff_w = self.w[i] * self.scale;
            let delta_eff = LEARNING_RATE * (err - L2 * eff_w);
            self.w[i] += delta_eff * inv_scale;
            self.var[i] += weight * inv_scale;
        }
        self.updates = self.updates.saturating_add(1);
    }
}

/// Precomputed effective weights and inverse precisions for fast candidate scoring.
pub(crate) struct ModelScorer {
    w_eff: Vec<f32>,
    inv_var: Vec<f32>,
}

impl ModelScorer {
    /// Raw logit and diagonal uncertainty bonus:
    /// logit = sum x_i * scale * w_i,
    /// uncertainty = sqrt(sum x_i^2 / (lambda + scale * var_i)).
    pub(crate) fn scores(&self, features: &FeatureVec) -> (f32, f32) {
        let mut z = 0.0;
        let mut acc = 0.0;
        for &i in features.indices() {
            let i = i as usize;
            z += self.w_eff[i];
            acc += self.inv_var[i];
        }
        (z, acc.max(0.0).sqrt())
    }
}

/// Numerically stable logistic sigmoid.
pub(crate) fn sigmoid(z: f32) -> f32 {
    if z >= 0.0 {
        1.0 / (1.0 + (-z).exp())
    } else {
        let e = z.exp();
        e / (1.0 + e)
    }
}
