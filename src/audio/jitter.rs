use serde::{Deserialize, Serialize};

/// Pure jitter-buffer target controller and latency estimator (mirrors `web/worklet-processor.js`
/// and `web/app.js` rules so the state machine can be unit-tested deterministically without a browser).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum JitterMode {
    #[serde(rename = "auto")]
    Auto,
    #[serde(rename = "stable")]
    Stable,
    #[serde(rename = "low_150")]
    Low150,
    #[serde(rename = "min_40", alias = "very_low_80")]
    Min40,
}

impl JitterMode {
    /// Parse a wire/UI mode identifier. Defaults to `Auto` for unknown values.
    pub fn from_wire_str(s: &str) -> Option<Self> {
        match s.trim() {
            "auto" => Some(Self::Auto),
            "stable" => Some(Self::Stable),
            "low_150" | "low_latency" => Some(Self::Low150),
            // Legacy 80 ms mode from older clients/config -> Low latency (40 ms).
            "very_low_80" => Some(Self::Min40),
            "min_40" => Some(Self::Min40),
            _ => None,
        }
    }

    pub fn as_wire_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Stable => "stable",
            Self::Low150 => "low_150",
            Self::Min40 => "min_40",
        }
    }

    /// Server per-client send queue depth limit in milliseconds.
    pub fn queue_limit_ms(self) -> u16 {
        match self {
            Self::Auto | Self::Stable => 1000,
            Self::Low150 => 250,
            Self::Min40 => 100,
        }
    }

    /// Maximum number of 20 ms frames buffered in the server's per-client send queue.
    pub fn max_queue_frames(self) -> usize {
        (self.queue_limit_ms() as usize / 20).max(1)
    }

    pub fn is_fixed_low(self) -> bool {
        matches!(self, Self::Low150 | Self::Min40)
    }

    pub fn initial_target_ms(self) -> u32 {
        match self {
            Self::Auto => 400,
            Self::Stable => 400,
            Self::Low150 => 150,
            Self::Min40 => 40,
        }
    }
}

#[derive(Debug)]
pub struct JitterController {
    mode: JitterMode,
    target_ms: u32,
    primed: bool,
    buffered_ms: u32,
    last_trouble_ms: Option<u64>,
    last_shrink_ms: u64,
    stalls_2m: Vec<(u64, u32)>,
}

impl JitterController {
    pub fn new(mode: JitterMode) -> Self {
        Self {
            mode,
            target_ms: mode.initial_target_ms(),
            primed: false,
            buffered_ms: 0,
            last_trouble_ms: None,
            last_shrink_ms: 0,
            stalls_2m: Vec::new(),
        }
    }

    pub fn target_ms(&self) -> u32 {
        self.target_ms
    }

    pub fn is_primed(&self) -> bool {
        self.primed
    }

    /// Push `frame_ms` of audio into the simulated buffer; primes as soon as `buffered_ms >= max(40, target_ms)`.
    pub fn push_frame(&mut self, frame_ms: u32) {
        self.buffered_ms += frame_ms;
        let prime_target = self.target_ms.max(40);
        if !self.primed && self.buffered_ms >= prime_target {
            self.primed = true;
        }
    }

    /// Simulate an underrun: drops primed state and re-primes strictly to the mode's target.
    pub fn trigger_underrun(&mut self, now_ms: u64) {
        self.primed = false;
        self.buffered_ms = 0;
        self.on_stall_or_underrun(self.target_ms + 50, now_ms);
    }

    /// Record an underrun or uncovered inter-arrival gap (`gap_ms`) at `now_ms`.
    /// Fixed low modes (Low 150, Very low 80, Minimum 40) never change target.
    /// Auto/Stable grow immediately in one jump to `min(1500, longest_stall_2m * 1.5 + 50)`,
    /// and block shrinking for 5 minutes.
    pub fn on_stall_or_underrun(&mut self, gap_ms: u32, now_ms: u64) {
        self.stalls_2m
            .retain(|(ts, _)| now_ms.saturating_sub(*ts) <= 120_000);
        self.stalls_2m.push((now_ms, gap_ms));
        self.last_trouble_ms = Some(now_ms);
        self.last_shrink_ms = now_ms;

        if self.mode.is_fixed_low() {
            return;
        }
        let max_stall = self.stalls_2m.iter().map(|(_, g)| *g).max().unwrap_or(gap_ms);
        let desired = ((max_stall as f32 * 1.5) + 50.0).round() as u32;
        let floor = match self.mode {
            JitterMode::Auto => 60,
            JitterMode::Stable => 400,
            JitterMode::Low150 => 150,
            JitterMode::Min40 => 40,
        };
        let next = desired.clamp(floor, 1500);
        if next > self.target_ms {
            self.target_ms = next;
        }
    }

    /// Periodic tick (`now_ms`) with `max_recent_gap_ms` observed since last check.
    /// In Auto mode, shrinks every 5 s after 10 s initial quiet (or 30 s after trouble),
    /// down to a floor of 60 ms. Never shrinks in Stable or fixed low modes.
    pub fn tick_quiet(&mut self, max_recent_gap_ms: u32, now_ms: u64) {
        let trouble_thresh = ((self.target_ms as f32 * 0.6) as u32).max(45);
        if max_recent_gap_ms > trouble_thresh {
            self.last_trouble_ms = Some(now_ms);
            return;
        }
        if self.mode != JitterMode::Auto {
            return;
        }
        let quiet_since = self.last_trouble_ms.unwrap_or(0);
        let required_quiet_ms = if self.last_trouble_ms.is_some() {
            30_000
        } else {
            10_000
        };
        if now_ms.saturating_sub(quiet_since) >= required_quiet_ms
            && now_ms.saturating_sub(self.last_shrink_ms) >= 5_000
            && self.target_ms > 60
        {
            let step = (((self.target_ms - 60) as f32 * 0.25).round() as u32).max(20);
            self.target_ms = self.target_ms.saturating_sub(step).max(60);
            self.last_shrink_ms = now_ms;
        }
    }
}

/// Pure latency estimate calculation (mirrors `estimateLatencyMs` in `web/app.js`).
pub fn estimate_latency_ms(
    rtt_ms: f32,
    target_buffer_ms: f32,
    codec_latency_ms: f32,
    audio_output_latency_ms: f32,
    capture_buffer_ms: f32,
) -> u32 {
    let one_way_net = (rtt_ms.max(0.0)) * 0.5;
    (one_way_net
        + target_buffer_ms.max(0.0)
        + codec_latency_ms.max(0.0)
        + audio_output_latency_ms.max(0.0)
        + capture_buffer_ms.max(0.0))
    .round() as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_grows_in_one_jump_blocks_30s_then_shrinks_to_60() {
        let mut jc = JitterController::new(JitterMode::Auto);
        assert_eq!(jc.target_ms(), 400);

        // Simulate 400ms stall at t=10s -> one jump to 400*1.5 + 50 = 650ms
        jc.on_stall_or_underrun(400, 10_000);
        assert_eq!(jc.target_ms(), 650);

        // Must NOT shrink within 30s of underrun/stall (up to t=35s)
        for t in (15_000..=35_000).step_by(5_000) {
            jc.tick_quiet(20, t);
            assert_eq!(jc.target_ms(), 650);
        }

        // At t=40s (30s after trouble), shrinks: (650-60)*0.25 = 148 -> 502ms
        jc.tick_quiet(20, 40_000);
        assert!(jc.target_ms() < 650);

        // Continue quiet ticks every 5s -> reaches 60ms floor quickly, never below 60ms
        let mut t = 45_000;
        for _ in 0..20 {
            jc.tick_quiet(10, t);
            t += 5_000;
        }
        assert_eq!(jc.target_ms(), 60);
    }

    #[test]
    fn fixed_low_modes_and_stable_never_violate_rules() {
        let mut stable = JitterController::new(JitterMode::Stable);
        assert_eq!(stable.target_ms(), 400);
        stable.on_stall_or_underrun(500, 5_000);
        assert_eq!(stable.target_ms(), 800);
        for t in (30_000..=900_000).step_by(30_000) {
            stable.tick_quiet(10, t);
        }
        assert_eq!(stable.target_ms(), 800);

        for (mode, expected) in [
            (JitterMode::Low150, 150),
            (JitterMode::Min40, 40),
        ] {
            let mut jc = JitterController::new(mode);
            assert_eq!(jc.target_ms(), expected);
            jc.on_stall_or_underrun(800, 5_000);
            assert_eq!(jc.target_ms(), expected);
            for t in (30_000..=900_000).step_by(30_000) {
                jc.tick_quiet(10, t);
            }
            assert_eq!(jc.target_ms(), expected);
        }
    }

    #[test]
    fn fixed_low_modes_reprime_only_to_mode_target_after_underrun() {
        for (mode, frames_needed) in [
            (JitterMode::Min40, 2),  // 2 * 20 ms = 40 ms
            (JitterMode::Low150, 8), // 8 * 20 ms = 160 ms >= 150 ms
        ] {
            let mut jc = JitterController::new(mode);
            jc.trigger_underrun(10_000);
            assert!(!jc.is_primed());
            assert_eq!(jc.target_ms(), mode.initial_target_ms());

            for i in 1..frames_needed {
                jc.push_frame(20);
                assert!(!jc.is_primed(), "mode {mode:?} primed too early at frame {i}");
            }
            jc.push_frame(20);
            assert!(jc.is_primed(), "mode {mode:?} did not prime at target");
        }
    }

    #[test]
    fn latency_estimate_sums_components_accurately() {
        // 10ms RTT -> 5ms one-way + 40ms buffer + 26ms Opus + 12ms audio out + 30ms capture = 113ms
        assert_eq!(estimate_latency_ms(10.0, 40.0, 26.0, 12.0, 30.0), 113);
        // 0ms RTT + 80ms buffer + 26ms Opus + 0ms audio out + 30ms capture = 136ms
        assert_eq!(estimate_latency_ms(0.0, 80.0, 26.0, 0.0, 30.0), 136);
    }

    #[test]
    fn serde_roundtrip_uses_wire_names() {
        #[derive(serde::Serialize, serde::Deserialize)]
        struct Wrapper {
            mode: JitterMode,
        }
        for mode in [
            JitterMode::Auto,
            JitterMode::Stable,
            JitterMode::Low150,
            JitterMode::Min40,
        ] {
            let text = toml::to_string(&Wrapper { mode }).unwrap();
            assert!(text.contains(mode.as_wire_str()), "unexpected serde name: {text}");
            let parsed: Wrapper = toml::from_str(&text).unwrap();
            assert_eq!(parsed.mode, mode);
        }
    }

    #[test]
    fn legacy_80ms_maps_to_low_latency() {
        #[derive(serde::Deserialize)]
        struct AliasWrapper {
            mode: JitterMode,
        }
        assert_eq!(
            JitterMode::from_wire_str("very_low_80"),
            Some(JitterMode::Min40)
        );
        let parsed: AliasWrapper = toml::from_str("mode = \"very_low_80\"").unwrap();
        assert_eq!(parsed.mode, JitterMode::Min40);
    }
}
