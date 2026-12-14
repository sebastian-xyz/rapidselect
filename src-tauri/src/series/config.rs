use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShootingProfile {
    #[default]
    General,
    Landscape,
    Portrait,
    Street,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SeriesWeights {
    pub visual: f32,
    pub color: f32,
    pub time: f32,
    pub settings: f32,
}

impl SeriesWeights {
    /// Clamps negative/non-finite weights to 0 and normalizes them so the sum equals 1.0.
    pub fn normalized(self) -> Self {
        let clamp = |v: f32| if v.is_finite() && v > 0.0 { v } else { 0.0 };
        let v = clamp(self.visual);
        let c = clamp(self.color);
        let t = clamp(self.time);
        let s = clamp(self.settings);
        let sum = v + c + t + s;
        if sum <= f32::EPSILON {
            return Self {
                visual: 0.50,
                color: 0.20,
                time: 0.20,
                settings: 0.10,
            };
        }
        Self {
            visual: v / sum,
            color: c / sum,
            time: t / sum,
            settings: s / sum,
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SeriesOverrides {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_gap_s: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub patience: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weights: Option<SeriesWeights>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cut: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_shift: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detect_hdr: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detect_focus_stack: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detect_panorama: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pano_graph_enabled: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SeriesConfig {
    pub profile: ShootingProfile,
    pub max_gap_s: f32,
    pub patience: usize,
    pub weights: SeriesWeights,
    pub cut: f32,
    pub max_shift: f32,
    pub bridge_penalty: f32,
    pub linkage_sample: usize,
    pub max_series_len: usize,
    pub detect_hdr: bool,
    pub detect_focus_stack: bool,
    pub detect_panorama: bool,
    #[serde(default = "default_true")]
    pub pano_graph_enabled: bool,
    pub hdr_min_ev: f32,
    pub stack_min_owners: usize,
}

impl Default for SeriesConfig {
    fn default() -> Self {
        Self::preset(ShootingProfile::General)
    }
}

/// Minimal recalculation work required when switching from one `SeriesConfig` to another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigDiff {
    None,
    /// Only `cut` or classification toggles changed -> O(n) replay, zero distance recomputation.
    CutOrClassifyOnly,
    /// Weights or `patience` changed -> re-run clustering reusing cached `PairContent`.
    Recluster,
    /// `max_shift`, portrait mode, or `pano_graph_enabled` changed -> drop `PairContent` cache (keep features & spectra), re-cluster.
    DropPairCache,
    /// `max_gap_s` changed -> rebuild time clusters and re-cluster (still zero file I/O).
    RebuildTimeClusters,
}

impl SeriesConfig {
    pub fn preset(profile: ShootingProfile) -> Self {
        use ShootingProfile::*;
        let base = Self {
            profile,
            max_gap_s: 20.0,
            patience: 2,
            weights: SeriesWeights {
                visual: 0.62,
                color: 0.16,
                time: 0.12,
                settings: 0.10,
            },
            cut: 0.34,
            max_shift: 0.25,
            bridge_penalty: 0.08,
            linkage_sample: 4,
            max_series_len: 100,
            detect_hdr: true,
            detect_focus_stack: true,
            detect_panorama: true,
            pano_graph_enabled: true,
            hdr_min_ev: 0.7,
            stack_min_owners: 3,
        };
        match profile {
            General => base,
            Landscape => Self {
                max_gap_s: 60.0,
                weights: SeriesWeights {
                    visual: 0.68,
                    color: 0.10,
                    time: 0.07,
                    settings: 0.15,
                },
                cut: 0.30,
                max_shift: 0.25,
                max_series_len: 300,
                detect_panorama: true,
                ..base
            },
            Portrait => Self {
                weights: SeriesWeights {
                    visual: 0.58,
                    color: 0.18,
                    time: 0.14,
                    settings: 0.10,
                },
                cut: 0.38,
                max_series_len: 60,
                detect_hdr: false,
                detect_focus_stack: false,
                detect_panorama: false,
                ..base
            },
            Street => Self {
                max_gap_s: 8.0,
                patience: 3,
                weights: SeriesWeights {
                    visual: 0.55,
                    color: 0.20,
                    time: 0.18,
                    settings: 0.07,
                },
                cut: 0.30,
                max_series_len: 40,
                detect_hdr: false,
                detect_focus_stack: false,
                detect_panorama: false,
                ..base
            },
        }
    }

    pub fn effective(profile: ShootingProfile, o: &SeriesOverrides) -> Self {
        let p = Self::preset(profile);
        let finite_clamped = |opt: Option<f32>, fallback: f32, lo: f32, hi: f32| {
            opt.filter(|v| v.is_finite())
                .unwrap_or(fallback)
                .clamp(lo, hi)
        };
        Self {
            max_gap_s: finite_clamped(o.max_gap_s, p.max_gap_s, 1.0, 3600.0),
            patience: o.patience.unwrap_or(p.patience).clamp(1, 10),
            weights: o.weights.unwrap_or(p.weights).normalized(),
            cut: finite_clamped(o.cut, p.cut, 0.0, 1.0),
            max_shift: finite_clamped(o.max_shift, p.max_shift, 0.02, 0.50),
            detect_hdr: o.detect_hdr.unwrap_or(p.detect_hdr),
            detect_focus_stack: o.detect_focus_stack.unwrap_or(p.detect_focus_stack),
            detect_panorama: o.detect_panorama.unwrap_or(p.detect_panorama),
            pano_graph_enabled: o.pano_graph_enabled.unwrap_or(p.pano_graph_enabled),
            ..p
        }
    }

    pub fn all_presets() -> Vec<Self> {
        use ShootingProfile::*;
        [General, Landscape, Portrait, Street]
            .into_iter()
            .map(Self::preset)
            .collect()
    }

    pub fn diff(&self, next: &Self) -> ConfigDiff {
        if (self.max_gap_s - next.max_gap_s).abs() > 1e-4 {
            return ConfigDiff::RebuildTimeClusters;
        }
        if (self.max_shift - next.max_shift).abs() > 1e-4
            || (self.profile == ShootingProfile::Portrait)
                != (next.profile == ShootingProfile::Portrait)
        {
            return ConfigDiff::DropPairCache;
        }
        let weights_changed = (self.weights.visual - next.weights.visual).abs() > 1e-4
            || (self.weights.color - next.weights.color).abs() > 1e-4
            || (self.weights.time - next.weights.time).abs() > 1e-4
            || (self.weights.settings - next.weights.settings).abs() > 1e-4;
        if weights_changed
            || self.patience != next.patience
            || (self.bridge_penalty - next.bridge_penalty).abs() > 1e-4
            || self.linkage_sample != next.linkage_sample
        {
            return ConfigDiff::Recluster;
        }
        if (self.cut - next.cut).abs() > 1e-4
            || self.detect_hdr != next.detect_hdr
            || self.detect_focus_stack != next.detect_focus_stack
            || self.detect_panorama != next.detect_panorama
            || self.pano_graph_enabled != next.pano_graph_enabled
            || self.max_series_len != next.max_series_len
            || (self.hdr_min_ev - next.hdr_min_ev).abs() > 1e-4
            || self.stack_min_owners != next.stack_min_owners
        {
            return ConfigDiff::CutOrClassifyOnly;
        }
        ConfigDiff::None
    }
}
