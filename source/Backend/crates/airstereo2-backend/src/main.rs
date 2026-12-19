mod capture;
mod commands;
mod events;
mod recovery;
mod resolver;

use airplay_audio::{AudioStreamer, RtpTarget, StreamerHealthSnapshot, TimingAnchor};
use airplay_client::{
    probe_receiver_info, AirPlay2Connection, ConnectOutcome, DacpServer, PendingPinSession,
    RaopConnection, ReceiverEvent,
};
use airplay_core::{AirPlayError, AudioCodec, AudioFormat, DeviceDescriptor, FrontendEndpointSelection, SampleRate};
use airplay_timing::{NtpTimingServer, PtpMasterServer};
use base64::Engine as _;
use capture::WasapiLoopbackCapture;
use commands::{parse_command, BackendCommand};
use events::EventEmitter;
use recovery::{Cause, RecoverySession};
use resolver::DeviceResolver;
use serde_json::json;
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, BufReader};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

#[derive(Debug, Clone)]
struct EqState {
    enabled: bool,
    preamp_db: f32,
    bands_db: [f32; 10],
}

impl Default for EqState {
    fn default() -> Self {
        Self {
            enabled: false,
            preamp_db: 0.0,
            bands_db: [0.0; 10],
        }
    }
}

impl EqState {
    fn apply_to(&self, eq: &mut airplay_audio::Equalizer10Band) {
        eq.set_enabled(self.enabled);
        eq.set_preamp_db(self.preamp_db);
        for (i, &db) in self.bands_db.iter().enumerate() {
            eq.set_band_db(i, db);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConnectMode {
    Normal,
    NetworkRecovery,
}

/// Adaptive PTP playout lead controller (exact match to decompiled `session/tick.c L1452-2450`
/// and `session/latency.c 0x1404c5d50 / 0x1404c6150`).
#[derive(Debug, Default)]
struct AdaptivePtpLeadController {
    baseline_ms: u32,
    initial_min_safe_ms: u32,
    min_safe_ms: u32,
    target_ms: u32,
    applied_ms: u32,
    rtt_window: VecDeque<u32>,
    startup_ticks: u8,
    clean_ticks: u8,
    ultra_clean_ticks: u8,
    loss_window_mask: u8,
    loss_streak: u8,
    severe_loss_seen: bool,
    clean_after_severe: u8,
    prev_health: Option<StreamerHealthSnapshot>,
}

impl AdaptivePtpLeadController {
    fn reset(&mut self, baseline_ms: u32) {
        self.reset_with_floor(baseline_ms, 0);
    }

    fn reset_with_floor(&mut self, baseline_ms: u32, min_safe_ms: u32) {
        self.baseline_ms = baseline_ms;
        self.initial_min_safe_ms = min_safe_ms;
        self.min_safe_ms = if min_safe_ms == 0 { baseline_ms } else { min_safe_ms.min(baseline_ms) };
        self.target_ms = baseline_ms;
        self.applied_ms = baseline_ms;
        self.rtt_window.clear();
        self.startup_ticks = 0;
        self.clean_ticks = 0;
        self.ultra_clean_ticks = 0;
        self.loss_window_mask = 0;
        self.loss_streak = 0;
        self.severe_loss_seen = false;
        self.clean_after_severe = 0;
        self.prev_health = None;
    }

    fn median_rtt(&self) -> Option<u32> {
        if self.rtt_window.len() < 3 {
            return None;
        }
        let mut v: Vec<u32> = self.rtt_window.iter().copied().collect();
        v.sort_unstable();
        Some(v[v.len() / 2])
    }

    fn rtt_spread(&self) -> u32 {
        if self.rtt_window.len() < 2 {
            return 0;
        }
        let min_v = self.rtt_window.iter().copied().min().unwrap_or(0);
        let max_v = self.rtt_window.iter().copied().max().unwrap_or(0);
        max_v.saturating_sub(min_v)
    }

    /// Evaluate one 2-second telemetry interval; returns `(Option<(new_applied_ms, slew_per_sec)>, need_reanchor)`.
    fn tick(
        &mut self,
        rtt_ms: u32,
        health: &StreamerHealthSnapshot,
        is_solo_homepod: bool,
        locked: bool,
    ) -> (Option<(u32, u32)>, bool) {
        if self.baseline_ms == 0 {
            return (None, false);
        }
        self.startup_ticks = self.startup_ticks.saturating_add(1);
        if self.rtt_window.len() >= 5 {
            self.rtt_window.pop_front();
        }
        self.rtt_window.push_back(rtt_ms);

        let prev = match &self.prev_health {
            Some(p) => p.clone(),
            None => {
                self.prev_health = Some(health.clone());
                return (None, false);
            }
        };
        self.prev_health = Some(health.clone());

        let d_rtx_req = health.rtx_requested.saturating_sub(prev.rtx_requested);
        let d_rtx_res = health.rtx_resent.saturating_sub(prev.rtx_resent);
        let d_send_err = health.send_errors.saturating_sub(prev.send_errors);
        let d_local_cpu_fault = health.underruns.saturating_sub(prev.underruns)
            | health.input_drops.saturating_sub(prev.input_drops)
            | health.decoded_drops.saturating_sub(prev.decoded_drops);
        let source_silence = health.source_silence_ms > 0;

        let spread_ms = self.rtt_spread();
        let median_rtt = self.median_rtt().unwrap_or(rtt_ms);
        // Require LIVE high RTT (>= 35ms) or sustained high median (>= 35ms); never keep climbing on stale spread alone once RTT drops back to normal!
        let rtt_congested = rtt_ms >= 35 || (median_rtt >= 35 && rtt_ms >= 20);

        if d_rtx_req >= 60 || rtt_ms >= 250 {
            self.severe_loss_seen = true;
            self.clean_after_severe = 0;
        }
        let mut need_reanchor = false;
        if self.severe_loss_seen && d_rtx_req == 0 && d_send_err == 0 && rtt_ms < 30 {
            self.clean_after_severe = self.clean_after_severe.saturating_add(1);
            if self.clean_after_severe >= 2 {
                self.severe_loss_seen = false;
                self.clean_after_severe = 0;
                // Flush stale high RTT samples so recovery starts promptly
                self.rtt_window.clear();
                self.rtt_window.push_back(rtt_ms);
                need_reanchor = true;
            }
        } else if d_rtx_req > 0 || rtt_ms >= 35 {
            self.clean_after_severe = 0;
        }

        // Source silence hold (only when network is also healthy)
        if d_rtx_req == 0 && d_send_err == 0 && !rtt_congested && source_silence {
            self.loss_window_mask = 0;
            self.loss_streak = 0;
            return (None, need_reanchor);
        }

        // Fault classification:
        // 0 = NetworkLossOrCongestion (RTX loss, send congestion, or live high RTT)
        // 1 = PureLocalCpuFault
        // 2 = Clean
        let kind = if d_rtx_req > 0 || d_send_err > 0 || rtt_congested {
            0u8
        } else if d_local_cpu_fault > 0 {
            1u8
        } else {
            2u8
        };

        // Allow Automatic mode to adapt smoothly up to 500 ms under severe Wi-Fi congestion
        // (solo HomePod 50..430 ms, Apple TV 80..460 ms, stereo pair / multi-speaker 120..500 ms)
        // while keeping per-sync slew strictly <= 3 ms/s so HomePod CoreAudio PLL never mutes.
        let max_lead = self.baseline_ms.saturating_add(380).min(500);
        let up_step_ms: u32 = if d_rtx_req >= 12 || rtt_ms >= 100 { 40 } else { 20 };

        let rtt_driven_target = || -> u32 {
            let eff_rtt = median_rtt.max(rtt_ms);
            let extra = eff_rtt.saturating_mul(3) / 2;
            let raw = self.baseline_ms.saturating_add(extra).clamp(self.baseline_ms, max_lead);
            (((raw + 9) / 10) * 10).clamp(self.baseline_ms, max_lead)
        };

        // Stability-first anti-oscillation ratchet:
        // If we ever experience packet loss or congestion while below the conservative baseline,
        // immediately lift the session's safe floor (+20 ms) so we never oscillate between glitch and drop.
        if kind == 0 && (self.target_ms < self.baseline_ms || self.applied_ms < self.baseline_ms) {
            let raised_floor = self.applied_ms.max(self.target_ms).saturating_add(20).min(self.baseline_ms);
            if raised_floor > self.min_safe_ms {
                self.min_safe_ms = raised_floor;
                self.target_ms = self.target_ms.max(self.min_safe_ms);
                self.ultra_clean_ticks = 0;
                tracing::info!(
                    "Adaptive PTP ratchet: loss/congestion observed below baseline (rtt={}ms, d_rtx={}) -> raising session safe floor to {}ms",
                    rtt_ms, d_rtx_req, self.min_safe_ms
                );
            }
        }

        if is_solo_homepod {
            let eff_kind = if self.startup_ticks < 4 && kind == 0 && !rtt_congested { 2 } else { kind };
            match eff_kind {
                0 => {
                    self.ultra_clean_ticks = 0;
                    self.loss_window_mask = (self.loss_window_mask << 1) | 1;
                    let threshold = if rtt_congested || d_rtx_req >= 4 { 2 } else { 3 };
                    if self.loss_window_mask.count_ones() >= threshold {
                        self.loss_window_mask = 0;
                        self.clean_ticks = 0;
                        let step_cand = self.target_ms.saturating_add(up_step_ms).min(max_lead);
                        let rtt_cand = if rtt_congested { rtt_driven_target() } else { self.baseline_ms };
                        self.target_ms = step_cand.max(rtt_cand).max(self.baseline_ms);
                        tracing::info!(
                            "Adaptive PTP lead: congestion/loss (solo HomePod, rtt={}ms, spread={}ms, d_rtx={}/{}) -> target={}ms (max={}ms)",
                            rtt_ms, spread_ms, d_rtx_req, d_rtx_res, self.target_ms, max_lead
                        );
                    }
                }
                1 => {
                    self.loss_window_mask = 0;
                    self.ultra_clean_ticks = 0;
                }
                _ => {
                    self.loss_window_mask <<= 1;
                    if self.target_ms > self.baseline_ms && rtt_ms < 25 {
                        self.ultra_clean_ticks = 0;
                        self.clean_ticks = self.clean_ticks.saturating_add(1);
                        if self.clean_ticks >= 3 {
                            self.clean_ticks = 0;
                            self.target_ms = self.target_ms.saturating_sub(40).max(self.baseline_ms);
                            tracing::info!(
                                "Adaptive PTP lead: network clean (solo HomePod, rtt={}ms) -> recovering target={}ms",
                                rtt_ms, self.target_ms
                            );
                        }
                    } else if self.target_ms > self.min_safe_ms && rtt_ms <= 8 && median_rtt <= 8 && spread_ms <= 6 {
                        self.ultra_clean_ticks = self.ultra_clean_ticks.saturating_add(1);
                        if self.ultra_clean_ticks >= 10 {
                            self.ultra_clean_ticks = 0;
                            self.target_ms = self.target_ms.saturating_sub(10).max(self.min_safe_ms);
                            tracing::info!(
                                "Adaptive PTP lead: ultra-clean LAN (solo, rtt={}ms, spread={}ms) -> gently lowering target={}ms (floor={}ms)",
                                rtt_ms, spread_ms, self.target_ms, self.min_safe_ms
                            );
                        }
                    } else {
                        self.ultra_clean_ticks = 0;
                    }
                }
            }
        } else {
            match kind {
                0 => {
                    self.ultra_clean_ticks = 0;
                    self.loss_streak = self.loss_streak.saturating_add(1);
                    self.clean_ticks = 0;
                    let threshold = if rtt_congested || d_rtx_req >= 4 { 2 } else { 3 };
                    if self.loss_streak >= threshold {
                        self.loss_streak = 0;
                        let step_cand = self.target_ms.saturating_add(up_step_ms).min(max_lead);
                        let rtt_cand = if rtt_congested { rtt_driven_target() } else { self.baseline_ms };
                        self.target_ms = step_cand.max(rtt_cand).max(self.baseline_ms);
                        tracing::info!(
                            "Adaptive PTP lead: congestion/loss (group, rtt={}ms, spread={}ms, d_rtx={}/{}) -> target={}ms (max={}ms)",
                            rtt_ms, spread_ms, d_rtx_req, d_rtx_res, self.target_ms, max_lead
                        );
                    }
                }
                1 => {
                    self.loss_streak = 0;
                    self.ultra_clean_ticks = 0;
                }
                _ => {
                    self.loss_streak = 0;
                    if self.target_ms > self.baseline_ms && rtt_ms < 25 {
                        self.ultra_clean_ticks = 0;
                        self.clean_ticks = self.clean_ticks.saturating_add(1);
                        if self.clean_ticks >= 3 {
                            self.clean_ticks = 0;
                            self.target_ms = self.target_ms.saturating_sub(40).max(self.baseline_ms);
                            tracing::info!(
                                "Adaptive PTP lead: network clean (group, rtt={}ms) -> recovering target={}ms",
                                rtt_ms, self.target_ms
                            );
                        }
                    } else if self.target_ms > self.min_safe_ms && rtt_ms <= 8 && median_rtt <= 8 && spread_ms <= 6 {
                        self.ultra_clean_ticks = self.ultra_clean_ticks.saturating_add(1);
                        if self.ultra_clean_ticks >= 10 {
                            self.ultra_clean_ticks = 0;
                            self.target_ms = self.target_ms.saturating_sub(10).max(self.min_safe_ms);
                            tracing::info!(
                                "Adaptive PTP lead: ultra-clean LAN (group, rtt={}ms, spread={}ms) -> gently lowering target={}ms (floor={}ms)",
                                rtt_ms, spread_ms, self.target_ms, self.min_safe_ms
                            );
                        }
                    } else {
                        self.ultra_clean_ticks = 0;
                    }
                }
            }
        }

        if locked {
            self.applied_ms = self.baseline_ms;
            return (None, need_reanchor);
        }

        // If we just recovered from severe starvation and are re-anchoring, snap applied_ms directly to baseline_ms
        // on the fresh session rebuild so HomePod starts clean.
        if need_reanchor {
            self.target_ms = self.baseline_ms;
            self.applied_ms = self.baseline_ms;
            tracing::info!(
                "Adaptive PTP post-starvation re-anchor: resetting timeline cleanly to {}ms",
                self.baseline_ms
            );
            return (Some((self.applied_ms, 3)), true);
        }

        let desired = self.target_ms.max(self.min_safe_ms);
        let interval_name = match kind {
            0 => "ReceiverLoss",
            1 => "LocalFault",
            _ => "Healthy",
        };
        if self.applied_ms == desired {
            let d_decoded_drops = health.decoded_drops.saturating_sub(prev.decoded_drops);
            let d_underruns = health.underruns.saturating_sub(prev.underruns);
            if d_rtx_req > 0 {
                tracing::info!(
                    "Adaptive PTP hold: applied={}ms target={}ms RTT={}ms median={:?}ms interval={} rtx_req={} rtx_res={} decoded_drops={} underruns={} streak={} baseline={}ms",
                    self.applied_ms, desired, rtt_ms, self.median_rtt(), interval_name,
                    d_rtx_req, d_rtx_res,
                    d_decoded_drops,
                    d_underruns,
                    self.loss_streak, self.baseline_ms
                );
            } else if d_underruns > 0 || d_decoded_drops > 0 {
                tracing::warn!(
                    "Local audio pipeline fault: underruns=+{} decoded_drops=+{} queue_depth={} RTT={}ms applied={}ms",
                    d_underruns, d_decoded_drops, health.queue_depth, rtt_ms, self.applied_ms
                );
            }
            return (None, false);
        }
        // Stay strictly within HomePod CoreAudio's safe PLL pull-in limit (<= 3 ms per 1 Hz sync = 6 ms per 2 s tick)
        let prev_applied = self.applied_ms;
        let next = if self.applied_ms < desired {
            self.applied_ms.saturating_add(6).min(desired)
        } else {
            self.applied_ms.saturating_sub(6).max(desired)
        };
        self.applied_ms = next;
        tracing::info!(
            "Adaptive PTP playout lead slew: applied {} -> {}ms (target={}ms, RTT={}ms, median={:?}ms, interval={}, rtx_req={}, rtx_res={}, decoded_drops={}, underruns={}, streak={}, baseline={}ms)",
            prev_applied, self.applied_ms, desired, rtt_ms, self.median_rtt(), interval_name,
            d_rtx_req, d_rtx_res,
            health.decoded_drops.saturating_sub(prev.decoded_drops),
            health.underruns.saturating_sub(prev.underruns),
            self.loss_streak, self.baseline_ms
        );
        (Some((self.applied_ms, 3)), false)
    }
}

/// Exact decompiled baseline playout lead (`session/latency.c 0x1404c5d50`):
/// - Group (> 1 device): 120 ms
/// - Solo HomePod: 50 ms (hard floor 50 ms for ALAC)
/// - Solo Apple TV: 80 ms
/// - Solo AirPort Express 2 (`airport10,`): 60 ms
/// - Classic RAOP fallback: 220 ms
fn compute_min_safe_playout_ms(
    resolver: &DeviceResolver,
    endpoints: &[FrontendEndpointSelection],
    use_raop: bool,
) -> u32 {
    if use_raop {
        return 120;
    }
    if endpoints.len() > 1 {
        return 80; // Stereo pair / multi-speaker safe lower floor (~102 ms total UI latency)
    }
    if let Some(first) = endpoints.first() {
        if let Some(dev) = resolver.resolve_hinted(first) {
            let m = dev.model.to_ascii_lowercase();
            let n = dev.name.to_ascii_lowercase();
            if m.starts_with("audioaccessory") || n.contains("homepod") {
                return 50; // Solo HomePod hardware floor (~72 ms total UI latency)
            }
        }
    }
    60
}

/// Resolve effective playout lead:
/// - `requested_total_ms == 0` (Automatic): starts at the safe device baseline (`120 ms` group / `50 ms` solo HomePod / `80 ms` Apple TV).
/// - `requested_total_ms > 0` (Fixed 200 / 300 / 500 / Custom): targets that exact total playback latency (`requested - 20 ms pipeline`, clamped at device safe floor).
fn compute_target_playout_ms(
    resolver: &DeviceResolver,
    endpoints: &[FrontendEndpointSelection],
    use_raop: bool,
    requested_total_ms: u32,
) -> u32 {
    if requested_total_ms == 0 {
        compute_baseline_playout_ms(resolver, endpoints, use_raop)
    } else {
        let floor = compute_min_safe_playout_ms(resolver, endpoints, use_raop);
        requested_total_ms.saturating_sub(20).max(floor)
    }
}

fn compute_baseline_playout_ms(
    resolver: &DeviceResolver,
    endpoints: &[FrontendEndpointSelection],
    use_raop: bool,
) -> u32 {
    if use_raop {
        return 220;
    }
    if endpoints.len() > 1 {
        return 120;
    }
    if let Some(first) = endpoints.first() {
        if let Some(dev) = resolver.resolve_hinted(first) {
            let m = dev.model.to_ascii_lowercase();
            let n = dev.name.to_ascii_lowercase();
            if m.starts_with("audioaccessory") || n.contains("homepod") {
                return 50;
            }
            if m.starts_with("appletv") || n.contains("apple tv") {
                return 80;
            }
            if m.starts_with("airport10,") {
                return 60;
            }
        }
    }
    120
}

fn is_encrypted_control_eof(msg: &str) -> bool {
    let low = msg.to_ascii_lowercase();
    low.contains("early eof")
        || low.contains("unexpected eof")
        || low.contains("connection reset")
        || low.contains("connection abort")
        || low.contains("broken pipe")
        || low.contains("10053")
        || low.contains("10054")
        || low.contains("os error 104")
        || low.contains("eof")
        || low.contains("closed")
}

/// Exact decompiled RTSP SETUP protocol window (`session/latency.c 0x14049ae00` & `policy.c`):
/// - `base_samples`: 70 ms (3087 @ 44.1 kHz, 3360 @ 48 kHz)
/// - `span_samples`: 100 ms (4410 @ 44.1 kHz, 4800 @ 48 kHz)
/// - `extra_ms`: 160 ms default; 250 ms Apple TV / AirPort; 330 ms AirPort4 + ALAC (20 ms floor on AirPort)
fn compute_protocol_window_samples(
    model: &str,
    codec: AudioCodec,
    sr: SampleRate,
    user_latency_ms: u32,
    cal_session_max_ms: Option<u32>,
) -> (u32, u32) {
    let sr_hz = sr.hz() as u64;
    let base_samples = (70 * sr_hz) / 1000;
    let span_samples = (100 * sr_hz) / 1000;
    let low = model.to_ascii_lowercase();
    let (eff_user_ms, extra_ms): (u64, u64) = if low.starts_with("airport4,") {
        let extra = if codec == AudioCodec::Alac { 330 } else { 250 };
        ((user_latency_ms as u64).max(20), extra)
    } else if low.starts_with("airport") {
        ((user_latency_ms as u64).max(20), 250)
    } else if low.starts_with("appletv") {
        (user_latency_ms as u64, 250)
    } else {
        (user_latency_ms as u64, 160)
    };
    let a = (eff_user_ms * sr_hz) / 1000 + base_samples;
    let b = ((eff_user_ms + extra_ms) * sr_hz) / 1000;
    let lat_min = a.max(b) as u32;
    let adaptive_headroom_samples = ((550 * sr_hz) / 1000) as u32;
    let mut lat_max = lat_min.saturating_add(span_samples as u32).max(adaptive_headroom_samples);
    if let Some(cal_ms) = cal_session_max_ms {
        let cal_samples = ((cal_ms as u64 * sr_hz) / 1000) as u32;
        if cal_samples > lat_max {
            lat_max = cal_samples;
        }
    }
    (lat_min, lat_max)
}

/// Auto-resync detector (`resync_policy.c 0x14040bd10`):
/// 16-sample sliding window; triggers re-anchor when all 16 samples have the same sign and `|e| > 50 ms`
/// for 3 consecutive evaluations.
#[derive(Debug, Default)]
struct AutoResyncPolicy {
    window: VecDeque<i64>,
    consecutive_triggers: u8,
}

impl AutoResyncPolicy {
    fn reset(&mut self) {
        self.window.clear();
        self.consecutive_triggers = 0;
    }

    fn feed(&mut self, error_ns: i64) -> bool {
        if self.window.len() >= 16 {
            self.window.pop_front();
        }
        self.window.push_back(error_ns);
        if self.window.len() == 16 {
            let all_pos = self.window.iter().all(|&v| v > 50_000_000);
            let all_neg = self.window.iter().all(|&v| v < -50_000_000);
            if all_pos || all_neg {
                self.consecutive_triggers = self.consecutive_triggers.saturating_add(1);
                if self.consecutive_triggers >= 3 {
                    self.reset();
                    return true;
                }
                return false;
            }
        }
        self.consecutive_triggers = 0;
        false
    }
}

fn command_log_summary(line: &str) -> Option<&str> {
    match line.split_whitespace().next()? {
        "DEVICE_HINT" | "NOW_PLAYING" => None,
        "PASSWORD" => Some("PASSWORD <redacted>"),
        "PIN" => Some("PIN <redacted>"),
        _ => Some(line.trim()),
    }
}

fn cancel_codec_target(pending: &mut Option<Vec<FrontendEndpointSelection>>, ip: &str) {
    if let Some(eps) = pending {
        eps.retain(|ep| ep.ip != ip);
        if eps.is_empty() { *pending = None; }
    }
}

async fn network_report(targets: Vec<(String, u16)>) -> serde_json::Value {
    let start = Instant::now();
    let checked = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let mut probes = tokio::task::JoinSet::new();
    for (ip, port) in targets {
        probes.spawn(async move {
            let reachable = match ip.parse::<IpAddr>() {
                Ok(addr) => matches!(tokio::time::timeout(Duration::from_millis(1500), tokio::net::TcpStream::connect((addr, port))).await, Ok(Ok(_))),
                Err(_) => false,
            };
            (ip, port, reachable)
        });
    }
    let mut findings = Vec::new();
    let mut receivers = Vec::new();
    while let Some(result) = probes.join_next().await {
        if let Ok((ip, port, reachable)) = result {
            receivers.push(json!({"ip": ip, "port": port, "reachable": reachable}));
            if !reachable { findings.push(json!({"code":"receiver_tcp_unreachable", "severity":"error", "receiver":ip})); }
        }
    }
    json!({"status": if receivers.is_empty() { "no_targets" } else if findings.is_empty() { "ok" } else { "error" },
        "checked_unix_ms": checked.as_millis() as u64, "duration_ms": start.elapsed().as_millis() as u64,
        "findings": findings, "receivers": receivers, "firewall": {"program": std::env::current_exe().ok()} })
}

struct VolumePoll {
    next: Instant,
    failures: u32,
    pending: bool,
    revision: u64,
}

impl Default for VolumePoll {
    fn default() -> Self { Self { next: Instant::now(), failures: 0, pending: false, revision: 0 } }
}

impl VolumePoll {
    fn completed(&mut self, success: bool) {
        self.pending = false;
        self.failures = if success { 0 } else { (self.failures + 1).min(6) };
        self.next = Instant::now() + Duration::from_secs(if success { 0 } else { 2 << self.failures });
    }
}

struct ActiveSession {
    in_standby_emitted: bool,
    dacp: Option<DacpServer>,
    targets: Vec<RtpTarget>,
    published_volume: HashMap<IpAddr, i32>,
    polls: HashMap<IpAddr, VolumePoll>,
    id: u64,
    playout_ms: u32,
    actual_codec: AudioCodec,
    actual_sr: SampleRate,
    profile: String,
    endpoints: Vec<FrontendEndpointSelection>,
    ap2_conns: HashMap<IpAddr, Arc<tokio::sync::Mutex<AirPlay2Connection>>>,
    raop_conns: HashMap<IpAddr, RaopConnection>,
    ptp: Option<PtpMasterServer>,
    ntp: Option<NtpTimingServer>,
    pcm_tx: Option<crossbeam_channel::Sender<Vec<f32>>>,
    capture: Option<WasapiLoopbackCapture>,
    streamer: Option<AudioStreamer>,
}

impl ActiveSession {
    fn publish_volume(&mut self, emitter: &EventEmitter, ip: IpAddr, pct: i32) {
        if self.published_volume.insert(ip, pct) != Some(pct) {
            emitter.volume_current(&ip.to_string(), pct);
        }
    }

    fn remove_target(&mut self, ip: IpAddr) {
        if let Some(server) = &mut self.dacp { server.unregister_peer(ip); }
        self.published_volume.remove(&ip);
        self.polls.remove(&ip);
        self.targets.retain(|t| t.data_addr.ip() != ip);
        if let Some(s) = &self.streamer { s.update_targets(self.targets.clone()); }
    }

    fn clear_receivers(&mut self) {
        self.in_standby_emitted = false;
        if let Some(server) = &mut self.dacp { server.clear_peers(); }
        self.targets.clear();
        self.polls.clear();
        self.published_volume.clear();
    }

    async fn stop_all(&mut self) {
        self.clear_receivers();
        self.pcm_tx = None;
        if let Some(mut c) = self.capture.take() {
            c.stop();
        }
        if let Some(mut s) = self.streamer.take() {
            s.stop();
        }
        for (_, conn) in self.ap2_conns.drain() {
            let _ = conn.lock().await.teardown().await;
        }
        for (_, mut conn) in self.raop_conns.drain() {
            let _ = conn.teardown().await;
        }
        if let Some(p) = self.ptp.take() {
            p.stop();
        }
        if let Some(n) = self.ntp.take() {
            n.stop();
        }
    }

    /// Stop local audio/clock/event tasks immediately without sending network TEARDOWN
    /// (used when TCP reachability has already failed or peer preempted the socket).
    async fn stop_all_local(&mut self) {
        self.clear_receivers();
        self.pcm_tx = None;
        if let Some(mut c) = self.capture.take() {
            c.stop();
        }
        if let Some(mut s) = self.streamer.take() {
            s.stop();
        }
        for (_, conn) in self.ap2_conns.drain() {
            conn.lock().await.stop_event_channel();
        }
        self.raop_conns.clear();
        if let Some(p) = self.ptp.take() {
            p.stop();
        }
        if let Some(n) = self.ntp.take() {
            n.stop();
        }
    }

    fn is_active(&self) -> bool {
        !self.ap2_conns.is_empty() || !self.raop_conns.is_empty()
    }
}

fn resolve_data_dir() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let portable = dir.join("Data");
            if std::fs::create_dir_all(&portable).is_ok() {
                return Some(portable);
            }
        }
    }
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .map(|p| p.join("AirStereo2"))
}

const LOG_ROTATE_BYTES: u64 = 4 * 1024 * 1024; // 4 MiB active + 4 MiB backup (.1) = 8 MiB max total

struct RotatingLogWriter {
    active_path: PathBuf,
    backup_path: PathBuf,
    max_bytes: u64,
    current_bytes: u64,
    file: Option<std::fs::File>,
}

impl RotatingLogWriter {
    fn open(dir: &std::path::Path, file_name: &str, max_bytes: u64) -> std::io::Result<Self> {
        let active_path = dir.join(file_name);
        let backup_path = dir.join(format!("{file_name}.1"));
        let mut writer = Self {
            active_path,
            backup_path,
            max_bytes: max_bytes.max(1024),
            current_bytes: 0,
            file: None,
        };
        if let Ok(meta) = std::fs::metadata(&writer.active_path) {
            if meta.len() >= writer.max_bytes {
                writer.rotate()?;
            } else {
                writer.current_bytes = meta.len();
            }
        }
        writer.open_active(false)?;
        Ok(writer)
    }

    fn open_active(&mut self, truncate: bool) -> std::io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).write(true);
        if truncate {
            opts.truncate(true);
        } else {
            opts.append(true);
        }
        let f = opts.open(&self.active_path)?;
        self.current_bytes = f.metadata().map(|m| m.len()).unwrap_or(0);
        self.file = Some(f);
        Ok(())
    }

    fn rotate(&mut self) -> std::io::Result<()> {
        if let Some(mut f) = self.file.take() {
            let _ = std::io::Write::flush(&mut f);
        }
        if self.active_path.exists() {
            let _ = std::fs::remove_file(&self.backup_path);
            if std::fs::rename(&self.active_path, &self.backup_path).is_err() {
                // Fallback if backup/active is transiently locked by another reader: truncate in place
                self.open_active(true)?;
                return Ok(());
            }
        }
        self.current_bytes = 0;
        self.open_active(true)
    }
}

impl std::io::Write for RotatingLogWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.current_bytes > 0
            && self.current_bytes.saturating_add(buf.len() as u64) > self.max_bytes
        {
            self.rotate()?;
        }
        if self.file.is_none() {
            self.open_active(false)?;
        }
        let n = self.file.as_mut().unwrap().write(buf)?;
        self.current_bytes = self.current_bytes.saturating_add(n as u64);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if let Some(f) = self.file.as_mut() {
            f.flush()?;
        }
        Ok(())
    }
}

fn init_logging() -> (Option<PathBuf>, Option<tracing_appender::non_blocking::WorkerGuard>) {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let stderr_layer = tracing_subscriber::fmt::layer().with_writer(std::io::stderr);
    let log_dir = resolve_data_dir();
    if let Some(dir) = &log_dir {
        if std::fs::create_dir_all(dir).is_ok() {
            if let Ok(rotator) = RotatingLogWriter::open(dir, "service.log", LOG_ROTATE_BYTES) {
                let (non_blocking, guard) = tracing_appender::non_blocking(rotator);
                let file_layer = tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .with_writer(non_blocking);
                let _ = tracing_subscriber::registry()
                    .with(filter)
                    .with(stderr_layer)
                    .with(file_layer)
                    .try_init();
                return (log_dir, Some(guard));
            }
        }
    }
    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(stderr_layer)
        .try_init();
    (log_dir, None)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let (data_dir, _log_guard) = init_logging();
    tracing::info!(concat!("AirStereo2.Engine ", env!("CARGO_PKG_VERSION"), " (open-rust) starting"));

    let emitter = Arc::new(EventEmitter::new());
    emitter.emit_banner();

    let mut resolver = DeviceResolver::default();
    let mut requested_codec = AudioCodec::Alac;
    let mut requested_sample_rate = SampleRate::Hz44100;
    // `render_delay_ms` comes from `LATENCY <ms>` (added on top of baseline per decompiled `0x1404c5d50`!).
    // `profile_latency_ms` (`PROFILE_LATENCY`) and `calibration_latency_ms` (`CALIBRATION_LATENCY`) are absolute playout-lead overrides.
    let mut render_delay_ms: u32 = 0;
    let mut profile_latency_ms: Option<u32> = None;
    let mut calibration_latency_ms: Option<u32> = None;
    let mut eq_state = EqState::default();
    let mut capture_enabled = true;
    let mut capture_device_id: Option<String> = None;
    let mut standby_enabled = false;
    let mut standby_timeout_mins: u32 = 120;
    let mut auto_recovery = true;
    let mut pending_passwords: HashMap<String, String> = HashMap::new();
    let mut pending_auth: Option<PendingAuthState> = None;
    let mut pending_codec_confirm: Option<Vec<FrontendEndpointSelection>> = None;
    let mut session_seq: u64 = 0;
    let mut active = ActiveSession {
        in_standby_emitted: false,
        dacp: None,
        targets: Vec::new(),
        published_volume: HashMap::new(),
        polls: HashMap::new(),
        id: 0,
        playout_ms: 120,
        actual_codec: AudioCodec::Alac,
        actual_sr: SampleRate::Hz44100,
        profile: String::new(),
        endpoints: Vec::new(),
        ap2_conns: HashMap::new(),
        raop_conns: HashMap::new(),
        ptp: None,
        ntp: None,
        pcm_tx: None,
        capture: None,
        streamer: None,
    };
    let mut recovery: Option<RecoverySession> = None;
    let mut queued_commands = VecDeque::new();
    let mut recent_takeover: Option<(Instant, u32)> = None;
    let mut adaptive_ptp = AdaptivePtpLeadController::default();
    let mut auto_resync = AutoResyncPolicy::default();
    let mut calibration_locked = false;
    let mut calibration_session_max_ms: Option<u32> = None;
    let mut vernier_offset_ms: i32 = 0;
    let mut rtt_rate_expiry: Option<Instant> = None;
    let mut last_drift_emit = Instant::now();
    let (recv_event_tx, mut recv_event_rx) = tokio::sync::mpsc::unbounded_channel::<ReceiverEvent>();
    let (poll_tx, mut poll_rx) = tokio::sync::mpsc::unbounded_channel::<(u64, IpAddr, u64, Option<i32>)>();
    active.dacp = match DacpServer::start(recv_event_tx.clone()).await {
        Ok(srv) => {
            tracing::info!("DACP reverse-control server listening on TCP port {}", srv.port);
            Some(srv)
        }
        Err(e) => {
            tracing::warn!("DACP server bind failed (non-fatal): {e}");
            None
        }
    };

    let stdin = tokio::io::stdin();
    let mut lines = BufReader::new(stdin).lines();
    let mut telemetry_tick = tokio::time::interval(Duration::from_secs(2));
    telemetry_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut recovery_tick = tokio::time::interval(Duration::from_millis(500));
    recovery_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            Some((session, ip, revision, percent)) = poll_rx.recv() => {
                if session == active.id {
                    if let Some(poll) = active.polls.get_mut(&ip) {
                        poll.completed(percent.is_some());
                        if poll.revision == revision {
                            if let Some(pct) = percent { active.publish_volume(&emitter, ip, pct); }
                        }
                    }
                }
            }
            Some(evt) = recv_event_rx.recv() => {
                match evt {
                    ReceiverEvent::Volume(ip, pct) => {
                        if active.ap2_conns.contains_key(&ip) || active.raop_conns.contains_key(&ip) {
                            if let Some(poll) = active.polls.get_mut(&ip) { poll.revision += 1; }
                            active.publish_volume(&emitter, ip, pct as i32);
                        }
                    }
                    ReceiverEvent::RemoteCommand(ip, cmd) => {
                        if !active.ap2_conns.contains_key(&ip) && !active.raop_conns.contains_key(&ip) { continue; }
                        tracing::info!("Receiver remote command from {ip}: {cmd}");
                        emitter.remote_command(&ip.to_string(), cmd);
                    }
                    ReceiverEvent::Preempted(preempt_ip) => {
                        if active.is_active() && active.ap2_conns.contains_key(&preempt_ip) {
                            tracing::warn!(
                                "Encrypted control EOF observed for {preempt_ip} (source=event-channel-preemption)"
                            );
                            recovery = handle_ap2_disconnect(
                                &emitter, &mut active, &mut recent_takeover, preempt_ip, auto_recovery, "event-channel",
                            ).await;
                            auto_resync.reset();
                        }
                    }
                }
            }
            _ = telemetry_tick.tick(), if active.is_active() => {
                // Auto-fallback CALIBRATION_RTT_RATE back to 0.5 Hz (2s) after 60s (`calibration.c:0x14044d360`)
                if let Some(exp) = rtt_rate_expiry {
                    if Instant::now() >= exp {
                        rtt_rate_expiry = None;
                        telemetry_tick = tokio::time::interval(Duration::from_secs(2));
                        telemetry_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                        tracing::info!("CALIBRATION_RTT_RATE: 60s expired, auto-fallback to 0.5 Hz");
                    }
                }
                // Bridge AudioStreamer standby state to UI IPC ([Status] STANDBY / [Status] ACTIVE)
                // without disconnecting receivers (exact match to decompiled tick.c L3256-3280).
                if let Some(s) = &active.streamer {
                    let stby_now = s.is_in_standby();
                    if stby_now != active.in_standby_emitted {
                        active.in_standby_emitted = stby_now;
                        for ep in &active.endpoints {
                            emitter.status(if stby_now { "STANDBY" } else { "ACTIVE" }, &ep.ip, None);
                        }
                    }
                    // Forward PTP drift ppb to streamer & broadcast [Latency] DRIFT every 5s (tick.c L7264-7388)
                    if let Some(ptp) = &active.ptp {
                        let drift_ppb = ptp.clock.drift_ppb();
                        let samples = ptp.clock.sample_count();
                        if samples >= 48 {
                            s.set_base_drift_ppb(drift_ppb);
                        }
                        if last_drift_emit.elapsed() >= Duration::from_secs(5) {
                            last_drift_emit = Instant::now();
                            for ip in active.ap2_conns.keys() {
                                emitter.latency_drift(&ip.to_string(), drift_ppb, samples);
                            }
                        }
                    }
                }

                let mut dead_ip = None;
                let mut latest_rtt_ms: Option<u32> = None;
                for (&ip, conn) in active.ap2_conns.iter_mut() {
                    // A volume poll owns the same RTSP stream. Defer this tick's
                    // feedback rather than making the control loop wait on a slow poll.
                    let rtt = match conn.try_lock() {
                        Ok(mut session) => session.feedback_rtt_ms().await,
                        Err(_) => continue,
                    };
                    match rtt {
                        Ok(rtt_ms) => {
                            let rtt_u32 = rtt_ms.max(0.0).round() as u32;
                            latest_rtt_ms = Some(latest_rtt_ms.map_or(rtt_u32, |prev| prev.max(rtt_u32)));
                            emitter.latency_telemetry(&ip.to_string(), rtt_ms, active.playout_ms);
                            if let Some(s) = &active.streamer {
                                let reqs = s.rtx_stats.requests.load(std::sync::atomic::Ordering::Relaxed);
                                if reqs > 0 {
                                    emitter.latency_rtx(
                                        &ip.to_string(),
                                        reqs,
                                        s.rtx_stats.requested_packets.load(std::sync::atomic::Ordering::Relaxed),
                                        s.rtx_stats.resent_packets.load(std::sync::atomic::Ordering::Relaxed),
                                    );
                                }
                            }
                            let poll = active.polls.entry(ip).or_default();
                            if !poll.pending && Instant::now() >= poll.next {
                                poll.pending = true;
                                let conn = Arc::clone(conn);
                                let tx = poll_tx.clone();
                                let session = active.id;
                                let revision = poll.revision;
                                tokio::spawn(async move {
                                    let percent = conn.lock().await.get_volume_percent().await.ok().flatten();
                                    let _ = tx.send((session, ip, revision, percent));
                                });
                            }
                        }
                        Err(e) => {
                            let reason = e.to_string();
                            tracing::warn!(
                                "Encrypted control error for {ip} (eof={}, reason={reason})",
                                is_encrypted_control_eof(&reason)
                            );
                            dead_ip = Some((ip, matches!(e, AirPlayError::Timeout(_))));
                            break;
                        }
                    }
                }
                if let Some((ip, timed_out)) = dead_ip {
                    recovery = handle_ap2_disconnect(
                        &emitter, &mut active, &mut recent_takeover, ip, auto_recovery,
                        if timed_out { "feedback-timeout" } else { "feedback-error" },
                    ).await;
                    auto_resync.reset();
                    continue;
                }

                // Adaptive PTP playout lead slew (`tick.c L1452-2450`):
                // active only on PTP sessions without manual/calibration latency override.
                let mut need_post_starvation_rebuild = false;
                if let (Some(rtt_ms), Some(s)) = (latest_rtt_ms, &active.streamer) {
                    if !active.ap2_conns.is_empty() && active.ptp.is_some() {
                        let baseline = compute_target_playout_ms(&resolver, &active.endpoints, false, render_delay_ms);
                        let min_safe = if render_delay_ms == 0 {
                            compute_min_safe_playout_ms(&resolver, &active.endpoints, false)
                        } else {
                            baseline
                        };
                        if adaptive_ptp.baseline_ms != baseline || adaptive_ptp.initial_min_safe_ms != min_safe {
                            adaptive_ptp.reset_with_floor(baseline, min_safe);
                        }
                        let is_solo_homepod = active.endpoints.len() == 1
                            && active.endpoints.first().and_then(|e| resolver.resolve_hinted(e)).is_some_and(|d| {
                                d.model.to_ascii_lowercase().starts_with("audioaccessory")
                                    || d.name.to_ascii_lowercase().contains("homepod")
                            });
                        let locked = calibration_locked
                            || calibration_latency_ms.is_some()
                            || profile_latency_ms.is_some()
                            || render_delay_ms > 0;
                        let health = s.health_snapshot();
                        // Feed servo/drift error into AutoResyncPolicy (`resync_policy.c 0x14040bd10`)
                        let est_err_ns = health.servo_ppb.saturating_mul(20);
                        if auto_resync.feed(est_err_ns) {
                            tracing::warn!("AutoResyncPolicy triggered (persistent_one_sided_sync_error); requesting sync re-anchor");
                            s.request_reanchor();
                        }
                        let (slew_opt, need_reanchor) = adaptive_ptp.tick(rtt_ms, &health, is_solo_homepod, locked);
                        if need_reanchor && !active.endpoints.is_empty() {
                            need_post_starvation_rebuild = true;
                        } else if let Some((new_ms, step_ms)) = slew_opt {
                            active.playout_ms = new_ms;
                            let tgt_samples = active.actual_sr.ms_to_samples(new_ms as u64) as u32;
                            let step_samples = active.actual_sr.ms_to_samples(step_ms as u64).max(1) as u32;
                            s.set_latency_slew(tgt_samples, step_samples);
                        }
                    }
                }
                if need_post_starvation_rebuild {
                    let eps = active.endpoints.clone();
                    let lat_override = calibration_latency_ms.or(profile_latency_ms);
                    tracing::warn!(
                        "Post-starvation recovery: rebuilding AirPlay 2 session for {} target(s) to wake audio pipeline and reset baseline latency",
                        eps.len()
                    );
                    while recv_event_rx.try_recv().is_ok() {}
                    connect_endpoints(
                        &emitter, &resolver, &mut active, &mut session_seq,
                        eps, requested_codec, requested_sample_rate,
                        render_delay_ms, lat_override, calibration_session_max_ms, vernier_offset_ms,
                        &eq_state, standby_enabled, standby_timeout_mins,
                        capture_enabled, &capture_device_id,
                        ConnectMode::Normal, &mut pending_passwords, &mut pending_auth, &data_dir,
                        &mut pending_codec_confirm, &recv_event_tx,
                    ).await;
                    adaptive_ptp.reset(active.playout_ms);
                    continue;
                }

                // Also keep Classic RAOP sessions alive & report RTT / detect disconnects
                let mut dead_raop = Vec::new();
                for (&ip, conn) in active.raop_conns.iter_mut() {
                    match conn.keepalive_rtt_ms().await {
                        Ok(rtt_ms) => emitter.latency_telemetry(&ip.to_string(), rtt_ms, active.playout_ms),
                        Err(e) => {
                            tracing::warn!("RAOP control keepalive failed for {ip}: {e}");
                            dead_raop.push(ip);
                        }
                    }
                }
                for ip in dead_raop {
                    active.remove_target(ip);
                    active.raop_conns.remove(&ip);
                    let matching: Vec<_> = active.endpoints.iter().filter(|e| e.ip == ip.to_string()).cloned().collect();
                    if matching.is_empty() {
                        emitter.status("DISCONNECTED", &ip.to_string(), None);
                    } else {
                        for ep in matching {
                            emitter.endpoint_status("DISCONNECTED", &ep.event_id(), &ep.ip, None);
                        }
                    }
                    active.endpoints.retain(|e| e.ip != ip.to_string());
                }
                if !active.is_active() {
                    active.stop_all().await;
                }
            }
            _ = recovery_tick.tick(), if auto_recovery && !active.is_active() && recovery.is_some() && queued_commands.is_empty() => {
                let started = Instant::now();
                if !recovery.as_ref().is_some_and(|s| s.due(started)) { continue; }
                let mut session = recovery.take().unwrap();
                session.attempts += 1;
                let network = session.cause == Cause::Network;
                tracing::info!("Automatic recovery {:?}: {} target(s), attempt {}/5",
                    session.cause, session.endpoints.len(), session.attempts);
                session.status(&emitter, "RECONNECTING", None);
                while recv_event_rx.try_recv().is_ok() {}
                let connect = connect_endpoints(
                    &emitter, &resolver, &mut active, &mut session_seq,
                    session.endpoints.clone(), requested_codec, requested_sample_rate,
                    render_delay_ms, calibration_latency_ms.or(profile_latency_ms), calibration_session_max_ms, vernier_offset_ms,
                    &eq_state, standby_enabled, standby_timeout_mins, capture_enabled, &capture_device_id,
                    if network { ConnectMode::NetworkRecovery } else { ConnectMode::Normal },
                    &mut pending_passwords, &mut pending_auth, &data_dir, &mut pending_codec_confirm, &recv_event_tx,
                );
                if network {
                    if !recovery::network_attempt(&session, &mut lines, &mut queued_commands, connect).await {
                        active.stop_all_local().await;
                        active.endpoints.clear();
                        session.status(&emitter, "DISCONNECTED", None);
                        tracing::info!("Network recovery cancelled during setup");
                        continue;
                    }
                } else {
                    connect.await;
                }
                if active.is_active() && (!network || active.streamer.is_some()) {
                    tracing::info!("Automatic recovery {:?} succeeded", session.cause);
                    if let Cause::Takeover(n) = session.cause {
                        recent_takeover = Some((Instant::now(), n));
                    }
                    adaptive_ptp.reset(active.playout_ms);
                    continue;
                }
                active.stop_all_local().await;
                active.endpoints.clear();
                if pending_auth.is_some() || pending_codec_confirm.is_some() { continue; }
                if session.retry(started, Instant::now()) {
                    if let Cause::Takeover(n) = session.cause {
                        for ep in &session.endpoints { emitter.preempted(&ep.ip, n.min(3), 3); }
                    }
                    session.status(&emitter, "RECONNECTING", None);
                    recovery = Some(session);
                } else {
                    tracing::warn!("Automatic recovery {:?} exhausted 5 attempts", session.cause);
                    let reason = if network { "NETWORK_RECOVERY_EXHAUSTED" }
                        else { "HomePod is playing from another AirPlay device; connect again to take it back" };
                    session.status(&emitter, "FAILED", Some(reason));
                }
            }
            next = async {
                if let Some(line) = queued_commands.pop_front() { Ok(Some(line)) }
                else { lines.next_line().await }
            } => {
                let Ok(Some(line)) = next else { break };
                if let Some(summary) = command_log_summary(&line) {
                    tracing::info!("Command: {summary}");
                }
                let command = parse_command(&line);
                if recovery.as_ref().is_some_and(|s| s.cause == Cause::Network && s.cancelled_by(&command)) {
                    recovery.take().unwrap().status(&emitter, "DISCONNECTED", None);
                    tracing::info!("Pending network recovery cancelled");
                }
                match command {
                    BackendCommand::IpcFormatJson3 => emitter.enable_json_v3(),
                    BackendCommand::DeviceHint(hint) => resolver.seed_frontend_hint(&hint),
                    BackendCommand::Codec(c) => {
                        requested_codec = c;
                        emitter.emit("Codec", "REQUESTED", json!({ "codec": c.as_str() }), c.as_str());
                    }
                    BackendCommand::CodecConfirm(ip, accept) => {
                        if !pending_codec_confirm.as_ref().is_some_and(|eps| eps.iter().any(|ep| ep.ip == ip)) { continue; }
                        tracing::info!("Codec confirm for {ip}: accept={accept}");
                        if let Some(pending) = pending_codec_confirm.take() {
                            if accept {
                                requested_codec = AudioCodec::Alac;
                                emitter.emit("Codec", "REQUESTED", json!({ "codec": "ALAC" }), "ALAC");
                                let lat_override = calibration_latency_ms.or(profile_latency_ms);
                                while recv_event_rx.try_recv().is_ok() {}
                                connect_endpoints(
                                    &emitter, &resolver, &mut active, &mut session_seq,
                                    pending, AudioCodec::Alac, requested_sample_rate,
                                    render_delay_ms, lat_override, calibration_session_max_ms, vernier_offset_ms,
                                    &eq_state, standby_enabled, standby_timeout_mins,
                                    capture_enabled, &capture_device_id,
                                    ConnectMode::Normal, &mut pending_passwords, &mut pending_auth, &data_dir,
                                    &mut pending_codec_confirm, &recv_event_tx,
                                ).await;
                                adaptive_ptp.reset(active.playout_ms);
                            } else {
                                for ep in pending {
                                    if ep.ip != ip {
                                        emitter.status("DISCONNECTED", &ep.ip, None);
                                    }
                                }
                            }
                        }
                    }
                    BackendCommand::SampleRate(sr) => {
                        let prev = requested_sample_rate;
                        requested_sample_rate = sr;
                        tracing::info!("Sample rate preference updated to {} Hz", sr.hz());
                        // Seamlessly rebuild active AirPlay 2 session if user switched sample rate live
                        if prev != sr && active.is_active() && !active.ap2_conns.is_empty() && !active.endpoints.is_empty() && sr != active.actual_sr {
                            let eps = active.endpoints.clone();
                            let lat_override = calibration_latency_ms.or(profile_latency_ms);
                            while recv_event_rx.try_recv().is_ok() {}
                            connect_endpoints(
                                &emitter, &resolver, &mut active, &mut session_seq,
                                eps, requested_codec, requested_sample_rate,
                                render_delay_ms, lat_override, calibration_session_max_ms, vernier_offset_ms,
                                &eq_state, standby_enabled, standby_timeout_mins,
                                capture_enabled, &capture_device_id,
                                ConnectMode::Normal, &mut pending_passwords, &mut pending_auth, &data_dir,
                                &mut pending_codec_confirm, &recv_event_tx,
                            ).await;
                            adaptive_ptp.reset(active.playout_ms);
                        }
                    }
                    BackendCommand::Latency(ms) => {
                        // `LATENCY 0` = Automatic (adaptive); `LATENCY <ms>` (> 0) = exact target total playback latency.
                        render_delay_ms = ms.min(2000);
                        let use_raop = !active.raop_conns.is_empty() && active.ap2_conns.is_empty();
                        let baseline = compute_target_playout_ms(&resolver, &active.endpoints, use_raop, render_delay_ms);
                        let effective = calibration_latency_ms
                            .or(profile_latency_ms)
                            .unwrap_or(baseline);
                        active.playout_ms = effective;
                        adaptive_ptp.reset(effective);
                        if let Some(s) = &active.streamer {
                            s.set_latency_samples(active.actual_sr.ms_to_samples(effective as u64) as u32);
                        }
                        tracing::info!("Target latency set to {}ms (effective playout={}ms)", render_delay_ms, effective);
                    }
                    BackendCommand::ProfileLatency(opt_ms) => {
                        profile_latency_ms = opt_ms.map(|m| m.clamp(20, 1000));
                        let use_raop = !active.raop_conns.is_empty() && active.ap2_conns.is_empty();
                        let baseline = compute_target_playout_ms(&resolver, &active.endpoints, use_raop, render_delay_ms);
                        let effective = calibration_latency_ms
                            .or(profile_latency_ms)
                            .unwrap_or(baseline);
                        active.playout_ms = effective;
                        adaptive_ptp.reset(effective);
                        if let Some(s) = &active.streamer {
                            s.set_latency_samples(active.actual_sr.ms_to_samples(effective as u64) as u32);
                        }
                        tracing::info!("Profile latency override = {:?} (effective={}ms)", profile_latency_ms, effective);
                    }
                    BackendCommand::CalibrationLatency(opt_ms) => {
                        calibration_latency_ms = opt_ms.map(|m| m.clamp(20, 1000));
                        let use_raop = !active.raop_conns.is_empty() && active.ap2_conns.is_empty();
                        let baseline = compute_target_playout_ms(&resolver, &active.endpoints, use_raop, render_delay_ms);
                        let effective = calibration_latency_ms
                            .or(profile_latency_ms)
                            .unwrap_or(baseline);
                        if let Some(req) = calibration_latency_ms {
                            if req < 50 && active.endpoints.len() == 1 && active.actual_codec == AudioCodec::Alac {
                                emitter.calibration_below_floor(req, 50);
                            }
                        }
                        active.playout_ms = effective;
                        adaptive_ptp.reset(effective);
                        if let Some(s) = &active.streamer {
                            s.set_latency_samples(active.actual_sr.ms_to_samples(effective as u64) as u32);
                        }
                        let mode = if calibration_latency_ms.is_some() { "TEST" } else { "AUTO" };
                        emitter.calibration_latency_applied(effective, mode);
                        tracing::info!("Calibration latency override = {:?} (effective={}ms)", calibration_latency_ms, effective);
                    }
                    BackendCommand::CalibrationTone(mode) => {
                        let (code, label, lock) = match mode.as_str() {
                            "START" => (1u8, "started", true),
                            "PAUSE" => (2u8, "paused", true),
                            _ => (0u8, "stopped", false),
                        };
                        calibration_locked = lock;
                        if let Some(s) = &active.streamer {
                            s.set_calibration_tone(code);
                        }
                        emitter.calibration_tone(label);
                    }
                    BackendCommand::CalibrationSnapshot => {
                        let h = active.streamer.as_ref().map(|s| s.health_snapshot()).unwrap_or_default();
                        let timing = if active.ptp.is_some() { "PTP" } else if active.ntp.is_some() { "NTP" } else { "UNKNOWN" };
                        let snap = json!({
                            "timing": timing,
                            "codec": active.actual_codec.as_str(),
                            "sample_rate_hz": active.actual_sr.hz(),
                            "playout_ms": active.playout_ms,
                            "members": active.ap2_conns.len() + active.raop_conns.len(),
                            "packets": h.packets,
                            "rtx_requested": h.rtx_requested,
                            "rtx_resent": h.rtx_resent,
                            "rtx_miss": h.rtx_missing,
                            "underruns": h.underruns,
                            "decoded_drops": h.decoded_drops,
                            "deadline_resets": h.deadline_resets,
                            "send_errors": h.send_errors,
                            "queue_depth": h.queue_depth,
                            "servo_ppb": h.servo_ppb
                        });
                        let snap_str = snap.to_string();
                        emitter.emit("Calibration", "SNAPSHOT", json!({ "snapshot": snap }), &snap_str);
                        for ip in active.ap2_conns.keys().chain(active.raop_conns.keys()) {
                            emitter.emit("Info", "LATENCY", json!({ "ip": ip.to_string(), "latency": snap }), &format!("{ip} {snap_str}"));
                        }
                    }
                    BackendCommand::CalibrationRttRate(hz) => {
                        let clamped = hz.clamp(0.5, 4.0);
                        let period_ms = (1000.0 / clamped).round() as u64;
                        telemetry_tick = tokio::time::interval(Duration::from_millis(period_ms.max(250)));
                        telemetry_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                        rtt_rate_expiry = if clamped > 0.51 {
                            Some(Instant::now() + Duration::from_secs(60))
                        } else {
                            None
                        };
                        tracing::info!("CALIBRATION_RTT_RATE set to {:.2} Hz ({}ms tick)", clamped, period_ms);
                    }
                    BackendCommand::CalibrationSession(opt_ms) => {
                        calibration_session_max_ms = opt_ms;
                        tracing::info!("CALIBRATION_SESSION latencyMax override = {:?}", calibration_session_max_ms);
                    }
                    BackendCommand::SyncOffset(ms) => {
                        vernier_offset_ms = ms.clamp(-250, 250);
                        emitter.sync_offset("ACCEPTED", vernier_offset_ms);
                        if let Some(s) = &active.streamer {
                            let samples = ((vernier_offset_ms as i64 * active.actual_sr.hz() as i64) / 1000) as i32;
                            s.set_vernier_offset_samples(samples);
                            emitter.sync_offset("APPLIED", vernier_offset_ms);
                        }
                        tracing::info!("Sync/Vernier offset set to {} ms", vernier_offset_ms);
                    }
                    BackendCommand::SetStandby(enabled, mins) => {
                        standby_enabled = enabled;
                        standby_timeout_mins = mins;
                        if let Some(s) = &active.streamer {
                            s.set_standby_config(enabled, mins);
                        }
                        tracing::info!("Standby config updated: enabled={enabled}, timeout={}m", mins);
                    }
                    BackendCommand::AutoReceiverRecovery(flag) => {
                        auto_recovery = flag;
                        if !flag {
                            recovery = None;
                        }
                        tracing::info!("Automatic receiver recovery set to {auto_recovery}");
                    }
                    BackendCommand::RecoverNow => {
                        if let Some(ps) = recovery.take() {
                            tracing::info!("RECOVER_NOW received; immediately reclaiming {} target(s)", ps.endpoints.len());
                            for ep in &ps.endpoints {
                                emitter.status("RECONNECTING", &ep.ip, None);
                            }
                            let lat_override = calibration_latency_ms.or(profile_latency_ms);
                            while recv_event_rx.try_recv().is_ok() {}
                            connect_endpoints(
                                &emitter, &resolver, &mut active, &mut session_seq,
                                ps.endpoints, requested_codec, requested_sample_rate,
                                render_delay_ms, lat_override, calibration_session_max_ms, vernier_offset_ms,
                                &eq_state, standby_enabled, standby_timeout_mins,
                                capture_enabled, &capture_device_id,
                                ConnectMode::Normal, &mut pending_passwords, &mut pending_auth, &data_dir,
                                &mut pending_codec_confirm, &recv_event_tx,
                            ).await;
                            adaptive_ptp.reset(active.playout_ms);
                        }
                    }
                    BackendCommand::CancelRecovery => {
                        if let Some(ps) = recovery.take() {
                            for ep in &ps.endpoints {
                                emitter.status("DISCONNECTED", &ep.ip, None);
                            }
                        }
                        recent_takeover = None;
                        tracing::info!("CANCEL_RECOVERY cleared pending recovery state");
                    }
                    BackendCommand::Pin(ip, pin) => {
                        let mut resume_endpoints: Option<Vec<FrontendEndpointSelection>> = None;
                        if let Some(auth) = pending_auth.as_mut() {
                            if let Some(pin_session) = auth.pending_pin_sessions.remove(&ip) {
                                tracing::info!("Completing interactive HAP PIN pairing on live RTSP session for {ip}");
                                match pin_session.complete_with_pin(&pin, data_dir.as_deref()).await {
                                    Ok(conn) => {
                                        let peer_ip = conn.ip;
                                        auth.pre_paired_conns.insert(peer_ip, conn);
                                        if auth.pending_pin_sessions.is_empty() && auth.pending_password_ips.is_empty() {
                                            resume_endpoints = Some(auth.endpoints.clone());
                                        }
                                    }
                                    Err(AirPlayError::PinRejected(msg)) => {
                                        tracing::warn!("PIN pairing rejected by {ip}: {msg}");
                                        emitter.emit("Auth", "PIN_FAILED", json!({ "ip": ip }), &ip);
                                        if auth.pending_pin_sessions.is_empty() && auth.pending_password_ips.is_empty() {
                                            pending_auth = None;
                                        }
                                    }
                                    Err(e) => {
                                        tracing::error!("PIN pairing error for {ip}: {e}");
                                        emitter.status("FAILED", &ip, Some(&e.to_string()));
                                        if auth.pending_pin_sessions.is_empty() && auth.pending_password_ips.is_empty() {
                                            pending_auth = None;
                                        }
                                    }
                                }
                            } else if auth.endpoints.iter().any(|e| e.ip == ip)
                                && auth.pending_pin_sessions.is_empty()
                                && auth.pending_password_ips.is_empty()
                            {
                                resume_endpoints = Some(auth.endpoints.clone());
                            }
                        }
                        if let Some(eps) = resume_endpoints {
                            let lat_override = calibration_latency_ms.or(profile_latency_ms);
                            while recv_event_rx.try_recv().is_ok() {}
                            connect_endpoints(
                                &emitter, &resolver, &mut active, &mut session_seq,
                                eps, requested_codec, requested_sample_rate,
                                render_delay_ms, lat_override, calibration_session_max_ms, vernier_offset_ms,
                                &eq_state, standby_enabled, standby_timeout_mins,
                                capture_enabled, &capture_device_id,
                                ConnectMode::Normal, &mut pending_passwords, &mut pending_auth, &data_dir,
                                &mut pending_codec_confirm, &recv_event_tx,
                            ).await;
                            adaptive_ptp.reset(active.playout_ms);
                        }
                    }
                    BackendCommand::Password(ip, opt_b64) => {
                        match opt_b64 {
                            Some(b64) => {
                                if let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(b64.as_bytes()) {
                                    if let Ok(pw) = String::from_utf8(raw) {
                                        pending_passwords.insert(ip.clone(), pw);
                                        let mut resume_endpoints: Option<Vec<FrontendEndpointSelection>> = None;
                                        if let Some(auth) = pending_auth.as_mut() {
                                            if auth.pending_password_ips.remove(&ip)
                                                && auth.pending_password_ips.is_empty()
                                                && auth.pending_pin_sessions.is_empty()
                                            {
                                                resume_endpoints = Some(auth.endpoints.clone());
                                            }
                                        }
                                        if let Some(eps) = resume_endpoints {
                                            tracing::info!(
                                                "All pending password(s) received; resuming connection for {} target(s)",
                                                eps.len()
                                            );
                                            let lat_override = calibration_latency_ms.or(profile_latency_ms);
                                            while recv_event_rx.try_recv().is_ok() {}
                                            connect_endpoints(
                                                &emitter, &resolver, &mut active, &mut session_seq,
                                                eps, requested_codec, requested_sample_rate,
                                                render_delay_ms, lat_override, calibration_session_max_ms, vernier_offset_ms,
                                                &eq_state, standby_enabled, standby_timeout_mins,
                                                capture_enabled, &capture_device_id,
                                                ConnectMode::Normal, &mut pending_passwords, &mut pending_auth, &data_dir,
                                                &mut pending_codec_confirm, &recv_event_tx,
                                            ).await;
                                            adaptive_ptp.reset(active.playout_ms);
                                        }
                                    }
                                }
                            }
                            None => {
                                pending_passwords.remove(&ip);
                            }
                        }
                    }
                    BackendCommand::NowPlaying => tracing::debug!("NOW_PLAYING ignored"),
                    BackendCommand::SetCaptureDefault => {
                        capture_enabled = true;
                        capture_device_id = None;
                        if let Some(tx) = active.pcm_tx.clone() {
                            if let Some(mut old) = active.capture.take() {
                                old.stop();
                            }
                            if let Ok(cap) = WasapiLoopbackCapture::start_loopback(None, active.actual_sr, tx) {
                                active.capture = Some(cap);
                            }
                        }
                    }
                    BackendCommand::SetCaptureDevice(dev_id) => {
                        capture_enabled = true;
                        capture_device_id = Some(dev_id.clone());
                        tracing::info!("Capture device requested: {dev_id}");
                        if let Some(tx) = active.pcm_tx.clone() {
                            if let Some(mut old) = active.capture.take() {
                                old.stop();
                            }
                            if let Ok(cap) = WasapiLoopbackCapture::start_loopback(Some(dev_id), active.actual_sr, tx) {
                                active.capture = Some(cap);
                            }
                        }
                    }
                    BackendCommand::SetCaptureDisabled => {
                        capture_enabled = false;
                        if let Some(mut old) = active.capture.take() {
                            old.stop();
                        }
                    }
                    BackendCommand::EqEnable(en) => {
                        eq_state.enabled = en;
                        if let Some(s) = &active.streamer {
                            s.eq().lock().set_enabled(en);
                        }
                        tracing::info!("EQ enabled = {en}");
                    }
                    BackendCommand::EqBand(idx, db) => {
                        if idx < 10 {
                            eq_state.bands_db[idx] = db.clamp(-12.0, 12.0);
                        }
                        if let Some(s) = &active.streamer {
                            s.eq().lock().set_band_db(idx, db);
                        }
                    }
                    BackendCommand::EqPreamp(db) => {
                        eq_state.preamp_db = db.clamp(-24.0, 24.0);
                        if let Some(s) = &active.streamer {
                            s.eq().lock().set_preamp_db(db);
                        }
                    }
                    BackendCommand::EqReset => {
                        eq_state.preamp_db = 0.0;
                        eq_state.bands_db = [0.0; 10];
                        if let Some(s) = &active.streamer {
                            s.eq().lock().reset();
                        }
                    }
                    BackendCommand::Volume(ip_str, vol) => {
                        if let Ok(ip) = ip_str.parse::<IpAddr>() {
                            let ok = if let Some(c) = active.ap2_conns.get_mut(&ip) {
                                c.lock().await.set_volume(vol).await.is_ok()
                            } else if let Some(c) = active.raop_conns.get_mut(&ip) {
                                c.set_volume(vol).await.is_ok()
                            } else {
                                false
                            };
                            if ok {
                                if let Some(poll) = active.polls.get_mut(&ip) { poll.revision += 1; }
                                active.publish_volume(&emitter, ip, (vol * 100.0).round() as i32);
                            }
                        }
                    }
                    BackendCommand::VolumeHinted(sel, vol) => {
                        if let Ok(ip) = sel.ip.parse::<IpAddr>() {
                            let ok = if let Some(c) = active.raop_conns.get_mut(&ip) {
                                c.set_volume(vol).await.is_ok()
                            } else if let Some(c) = active.ap2_conns.get_mut(&ip) {
                                c.lock().await.set_volume(vol).await.is_ok()
                            } else {
                                false
                            };
                            if ok {
                                if let Some(poll) = active.polls.get_mut(&ip) { poll.revision += 1; }
                                active.publish_volume(&emitter, ip, (vol * 100.0).round() as i32);
                            }
                        }
                    }
                    BackendCommand::Add(ip_str) => {
                        recovery = None;
                        pending_codec_confirm = None;
                        while recv_event_rx.try_recv().is_ok() {}
                        let incoming = vec![FrontendEndpointSelection {
                            ip: ip_str,
                            instance_name: String::new(),
                            is_raop: false,
                        }];
                        let endpoints = merge_session_endpoints(&active.endpoints, pending_auth.as_ref(), incoming);
                        pending_auth = None;
                        let lat_override = calibration_latency_ms.or(profile_latency_ms);
                        connect_endpoints(
                            &emitter, &resolver, &mut active, &mut session_seq,
                            endpoints, requested_codec, requested_sample_rate,
                            render_delay_ms, lat_override, calibration_session_max_ms, vernier_offset_ms,
                            &eq_state, standby_enabled, standby_timeout_mins,
                            capture_enabled, &capture_device_id,
                            ConnectMode::Normal, &mut pending_passwords, &mut pending_auth, &data_dir,
                            &mut pending_codec_confirm, &recv_event_tx,
                        ).await;
                        adaptive_ptp.reset(active.playout_ms);
                    }
                    BackendCommand::AddHinted(sel) => {
                        recovery = None;
                        pending_codec_confirm = None;
                        while recv_event_rx.try_recv().is_ok() {}
                        let endpoints = merge_session_endpoints(&active.endpoints, pending_auth.as_ref(), vec![sel]);
                        pending_auth = None;
                        let lat_override = calibration_latency_ms.or(profile_latency_ms);
                        connect_endpoints(
                            &emitter, &resolver, &mut active, &mut session_seq,
                            endpoints, requested_codec, requested_sample_rate,
                            render_delay_ms, lat_override, calibration_session_max_ms, vernier_offset_ms,
                            &eq_state, standby_enabled, standby_timeout_mins,
                            capture_enabled, &capture_device_id,
                            ConnectMode::Normal, &mut pending_passwords, &mut pending_auth, &data_dir,
                            &mut pending_codec_confirm, &recv_event_tx,
                        ).await;
                        adaptive_ptp.reset(active.playout_ms);
                    }
                    BackendCommand::AddGroup(ips) => {
                        recovery = None;
                        recent_takeover = None;
                        pending_codec_confirm = None;
                        while recv_event_rx.try_recv().is_ok() {}
                        let incoming: Vec<FrontendEndpointSelection> = ips
                            .into_iter()
                            .map(|ip| FrontendEndpointSelection { ip, instance_name: String::new(), is_raop: false })
                            .collect();
                        let endpoints = merge_session_endpoints(&active.endpoints, pending_auth.as_ref(), incoming);
                        pending_auth = None;
                        let lat_override = calibration_latency_ms.or(profile_latency_ms);
                        connect_endpoints(
                            &emitter, &resolver, &mut active, &mut session_seq,
                            endpoints, requested_codec, requested_sample_rate,
                            render_delay_ms, lat_override, calibration_session_max_ms, vernier_offset_ms,
                            &eq_state, standby_enabled, standby_timeout_mins,
                            capture_enabled, &capture_device_id,
                            ConnectMode::Normal, &mut pending_passwords, &mut pending_auth, &data_dir,
                            &mut pending_codec_confirm, &recv_event_tx,
                        ).await;
                        adaptive_ptp.reset(active.playout_ms);
                    }
                    BackendCommand::AddGroupHinted(incoming) => {
                        recovery = None;
                        pending_codec_confirm = None;
                        while recv_event_rx.try_recv().is_ok() {}
                        let endpoints = merge_session_endpoints(&active.endpoints, pending_auth.as_ref(), incoming);
                        pending_auth = None;
                        let lat_override = calibration_latency_ms.or(profile_latency_ms);
                        connect_endpoints(
                            &emitter, &resolver, &mut active, &mut session_seq,
                            endpoints, requested_codec, requested_sample_rate,
                            render_delay_ms, lat_override, calibration_session_max_ms, vernier_offset_ms,
                            &eq_state, standby_enabled, standby_timeout_mins,
                            capture_enabled, &capture_device_id,
                            ConnectMode::Normal, &mut pending_passwords, &mut pending_auth, &data_dir,
                            &mut pending_codec_confirm, &recv_event_tx,
                        ).await;
                        adaptive_ptp.reset(active.playout_ms);
                    }
                    cmd @ (BackendCommand::Remove(_) | BackendCommand::RemoveHinted(_)) => {
                        let (ip_str, event_id) = match cmd {
                            BackendCommand::Remove(ip) => (ip, None),
                            BackendCommand::RemoveHinted(sel) => (sel.ip.clone(), Some(sel.event_id())),
                            _ => unreachable!(),
                        };
                        let prompted = pending_codec_confirm.as_ref().and_then(|eps| eps.first()).is_some_and(|ep| ep.ip == ip_str);
                        cancel_codec_target(&mut pending_codec_confirm, &ip_str);
                        if prompted {
                            if let Some(next) = pending_codec_confirm.as_ref().and_then(|eps| eps.first()) {
                                emitter.codec_confirm_required(&next.ip, "PCM", "ALAC", "homepod_requires_alac");
                            }
                        }
                        let mut resume_auth = None;
                        if let Some(auth) = pending_auth.as_mut() {
                            auth.pending_pin_sessions.remove(&ip_str);
                            auth.pending_password_ips.remove(&ip_str);
                            if let Ok(ip) = ip_str.parse::<IpAddr>() { auth.pre_paired_conns.remove(&ip); }
                            auth.endpoints.retain(|e| e.ip != ip_str);
                            if auth.endpoints.is_empty() {
                                pending_auth = None;
                            } else if auth.pending_pin_sessions.is_empty() && auth.pending_password_ips.is_empty() {
                                if auth.pre_paired_conns.is_empty() { pending_auth = None; }
                                else { resume_auth = Some(auth.endpoints.clone()); }
                            }
                        }
                        if let Some(ps) = &mut recovery {
                            ps.endpoints.retain(|e| e.ip != ip_str);
                            if ps.endpoints.is_empty() {
                                recovery = None;
                            }
                        }
                        if let Ok(ip) = ip_str.parse::<IpAddr>() {
                            active.remove_target(ip);
                            if let Some(c) = active.ap2_conns.remove(&ip) {
                                let _ = c.lock().await.teardown().await;
                            }
                            if let Some(mut c) = active.raop_conns.remove(&ip) { let _ = c.teardown().await; }
                            active.endpoints.retain(|e| e.ip != ip_str);
                            if let Some(id) = event_id { emitter.endpoint_status("DISCONNECTED", &id, &ip_str, None); }
                            else { emitter.status("DISCONNECTED", &ip_str, None); }
                            if !active.is_active() { active.stop_all().await; }
                        }
                        if let Some(endpoints) = resume_auth {
                            connect_endpoints(
                                &emitter, &resolver, &mut active, &mut session_seq, endpoints,
                                requested_codec, requested_sample_rate, render_delay_ms,
                                calibration_latency_ms.or(profile_latency_ms), calibration_session_max_ms, vernier_offset_ms,
                                &eq_state, standby_enabled, standby_timeout_mins, capture_enabled, &capture_device_id,
                                ConnectMode::Normal, &mut pending_passwords, &mut pending_auth, &data_dir,
                                &mut pending_codec_confirm, &recv_event_tx,
                            ).await;
                            adaptive_ptp.reset(active.playout_ms);
                        }
                    }
                    BackendCommand::RemoveAll => {
                        pending_codec_confirm = None;
                        recovery = None;
                        recent_takeover = None;
                        pending_auth = None;
                        let ips: Vec<IpAddr> = active.ap2_conns.keys().chain(active.raop_conns.keys()).copied().collect();
                        active.stop_all().await;
                        active.endpoints.clear();
                        for ip in ips {
                            emitter.status("DISCONNECTED", &ip.to_string(), None);
                        }
                    }
                    BackendCommand::NetworkCheck(targets) => {
                        let targets = targets.into_iter().map(|ip| {
                            let port = ip.parse().ok().and_then(|addr| resolver.resolve_by_ip(addr))
                                .map(|d| if d.supports_airplay2() { d.airplay_port } else { d.raop_port.unwrap_or(d.airplay_port) })
                                .filter(|&p| p != 0).unwrap_or(7000);
                            (ip, port)
                        }).collect();
                        let emitter = Arc::clone(&emitter);
                        tokio::spawn(async move {
                            let report = network_report(targets).await;
                            let text = report.to_string();
                            emitter.emit("Diag", "NETWORK", report, &text);
                        });
                    }
                    BackendCommand::DiagSummary => {
                        let connected: Vec<String> = active
                            .ap2_conns
                            .keys()
                            .chain(active.raop_conns.keys())
                            .map(|ip| ip.to_string())
                            .collect();
                        let h = active
                            .streamer
                            .as_ref()
                            .map(|s| s.health_snapshot())
                            .unwrap_or_default();
                        let timing_proto = if active.ptp.is_some() {
                            "PTP"
                        } else if active.ntp.is_some() {
                            "NTP"
                        } else {
                            "NONE"
                        };
                        let (drift_ppb, drift_samples, gm_hex) = active
                            .ptp
                            .as_ref()
                            .map(|p| (p.clock.drift_ppb(), p.clock.sample_count(), p.clock.clock_id_hex()))
                            .unwrap_or((0, 0, String::new()));
                        let summary = json!({
                            "schema": 1,
                            "engine": concat!("AirStereo2.Engine ", env!("CARGO_PKG_VERSION"), " (open-rust)"),
                            "session_id": active.id,
                            "active": active.is_active(),
                            "profile": active.profile,
                            "connected_devices": connected,
                            "sample_rate_hz": active.actual_sr.hz(),
                            "requested_sample_rate_hz": requested_sample_rate.hz(),
                            "codec": active.actual_codec.as_str(),
                            "playout_latency_ms": active.playout_ms,
                            "eq_enabled": eq_state.enabled,
                            "eq_preamp_db": eq_state.preamp_db,
                            "eq_bands_db": eq_state.bands_db,
                            "auto_recovery": auto_recovery,
                            "stream": {
                                "packets": h.packets,
                                "rtx_requested": h.rtx_requested,
                                "rtx_resent": h.rtx_resent,
                                "rtx_miss": h.rtx_missing,
                                "underruns": h.underruns,
                                "decoded_drops": h.decoded_drops,
                                "deadline_resets": h.deadline_resets,
                                "send_errors": h.send_errors,
                                "queue_depth": h.queue_depth,
                                "servo_ppb": h.servo_ppb
                            },
                            "timing": {
                                "protocol": timing_proto,
                                "grandmaster": gm_hex,
                                "playout_ms": active.playout_ms,
                                "clock_drift_ppb": drift_ppb,
                                "clock_drift_samples": drift_samples,
                                "adaptive_lead": {
                                    "baseline_ms": adaptive_ptp.baseline_ms,
                                    "applied_ms": adaptive_ptp.applied_ms,
                                    "target_ms": adaptive_ptp.target_ms,
                                    "rtt_median_ms": adaptive_ptp.median_rtt(),
                                    "loss_streak": adaptive_ptp.loss_streak,
                                    "clean_ticks": adaptive_ptp.clean_ticks
                                }
                            }
                        });
                        let summary_str = summary.to_string();
                        if let Some(dir) = &data_dir {
                            let _ = std::fs::write(dir.join("session-health-info.json"), &summary_str);
                        }
                        emitter.emit("Diag", "SUMMARY", summary, &summary_str);
                    }
                    BackendCommand::Quit => {
                        active.stop_all().await;
                        break;
                    }
                    BackendCommand::Unknown(other) => {
                        if !other.is_empty() {
                            tracing::debug!("Ignored unknown backend command");
                        }
                    }
                }
            }
        }
    }

    Ok(())
}

/// Exact 30-second takeover counter (`tick.c:L5557-5579`):
/// if previous reclaim occurred within 30s, increments takeover count (1..=3); otherwise resets to 1.
fn next_takeover_count(recent: &mut Option<(Instant, u32)>) -> u32 {
    let now = Instant::now();
    let count = match *recent {
        Some((t, n)) if now.duration_since(t) < Duration::from_secs(30) => n.saturating_add(1),
        _ => 1,
    };
    *recent = Some((now, count));
    count
}

async fn trigger_preemption(
    emitter: &EventEmitter,
    active: &mut ActiveSession,
    trigger_ip: IpAddr,
    auto_recovery: bool,
    takeover_num: u32,
) -> Option<RecoverySession> {
    let saved_endpoints = if !active.endpoints.is_empty() {
        active.endpoints.clone()
    } else {
        active
            .ap2_conns
            .keys()
            .map(|ip| FrontendEndpointSelection {
                ip: ip.to_string(),
                instance_name: String::new(),
                is_raop: false,
            })
            .collect()
    };
    tracing::warn!(
        "Receiver {trigger_ip} preempted by external sender (takeover {takeover_num}/3, auto_recovery={auto_recovery}); pausing PC stream for {} target(s)",
        saved_endpoints.len()
    );
    // Stop capture/streamer/PTP immediately without blocking on dead TCP sockets
    active.stop_all_local().await;
    active.endpoints.clear();

    if auto_recovery && takeover_num >= 3 {
        // Exact 3/3 yield behavior (`tick.c:L5677-5722, L6786-6850`)
        tracing::info!(
            "HomePod {trigger_ip} taken over 3 times in a row within 30s of reclaim; yielding to external device"
        );
        for ep in &saved_endpoints {
            emitter.status(
                "FAILED",
                &ep.ip,
                Some("HomePod is playing from another AirPlay device; connect again to take it back"),
            );
        }
        return None;
    }

    // Keep takeover targets for RECOVER_NOW even if automatic reclaim is disabled.
    for ep in &saved_endpoints {
        emitter.preempted(&ep.ip, takeover_num.min(3), 3);
        emitter.status(if auto_recovery { "RECONNECTING" } else { "DISCONNECTED" }, &ep.ip, None);
    }
    Some(RecoverySession::new(saved_endpoints, Cause::Takeover(takeover_num)))
}

async fn handle_ap2_disconnect(
    emitter: &EventEmitter,
    active: &mut ActiveSession,
    recent_takeover: &mut Option<(Instant, u32)>,
    ip: IpAddr,
    auto_recovery: bool,
    source: &str,
) -> Option<RecoverySession> {
    let port = match active.ap2_conns.get(&ip) {
        Some(c) => c.lock().await.device.airplay_port,
        None => 7000,
    };
    // A fresh probe can succeed immediately after a feedback timeout. Reachability
    // alone in that case is not evidence that another sender took over.
    let reason = match probe_receiver_info(ip, port).await {
        Ok((model, external_active)) if external_active || source != "feedback-timeout" => {
            tracing::warn!(
                "Disconnect reachability probe OK for {ip}:{port} (source={source}, model={model}, external_active={external_active}); treating as external takeover"
            );
            let next_takeover = next_takeover_count(recent_takeover);
            return trigger_preemption(emitter, active, ip, auto_recovery, next_takeover).await;
        }
        Ok(_) => format!("feedback timeout for {ip}; receiver reachable again"),
        Err(probe_err) => {
            tracing::warn!(
                "Disconnect reachability probe FAILED for {ip}:{port} (source={source}): {probe_err}; treating as network disconnect (NOT takeover)"
            );
            format!("TCP probe failed: device unreachable on network ({probe_err})")
        }
    };
    let endpoints = std::mem::take(&mut active.endpoints);
    active.stop_all_local().await;
    if endpoints.is_empty() { return None; }
    let session = RecoverySession::new(endpoints, Cause::Network);
    if auto_recovery {
        tracing::info!("Network interruption ({reason}); scheduling group recovery");
        session.status(emitter, "RECONNECTING", None);
        Some(session)
    } else {
        session.status(emitter, "FAILED", Some(&reason));
        None
    }
}

struct PendingAuthState {
    endpoints: Vec<FrontendEndpointSelection>,
    pending_password_ips: HashSet<String>,
    pending_pin_sessions: HashMap<String, PendingPinSession>,
    pre_paired_conns: HashMap<IpAddr, AirPlay2Connection>,
}

/// Merge newly added endpoint(s) with currently active (or auth-pending) endpoints, deduplicating by IP
/// so adding a second independent speaker via `ADD` / `ADD_HINTED` plays all selected speakers in sync
/// instead of tearing down the first speaker.
fn merge_session_endpoints(
    active_endpoints: &[FrontendEndpointSelection],
    pending_auth: Option<&PendingAuthState>,
    incoming: Vec<FrontendEndpointSelection>,
) -> Vec<FrontendEndpointSelection> {
    let mut merged: Vec<FrontendEndpointSelection> = Vec::new();
    let mut upsert = |sel: FrontendEndpointSelection| {
        if let Some(slot) = merged.iter_mut().find(|e| e.ip.eq_ignore_ascii_case(&sel.ip)) {
            if !sel.instance_name.is_empty() || slot.instance_name.is_empty() {
                *slot = sel;
            }
        } else {
            merged.push(sel);
        }
    };
    for ep in active_endpoints {
        upsert(ep.clone());
    }
    if let Some(auth) = pending_auth {
        for ep in &auth.endpoints {
            upsert(ep.clone());
        }
    }
    for ep in incoming {
        upsert(ep);
    }
    merged
}

fn is_transient_takeover_error(err: &AirPlayError) -> bool {
    match err {
        AirPlayError::AuthRequired(_)
        | AirPlayError::PinRejected(_)
        | AirPlayError::PasswordRejected(_)
        | AirPlayError::AuthBackoff(_)
        | AirPlayError::CodecUnsupported(_) => false,
        AirPlayError::Io(_) | AirPlayError::Timeout(_) => true,
        AirPlayError::Rtsp { status, .. } => matches!(status, 0 | 408 | 453 | 500 | 503),
        other => {
            let msg = other.to_string().to_ascii_lowercase();
            msg.contains("eof")
                || msg.contains("reset")
                || msg.contains("refused")
                || msg.contains("aborted")
                || msg.contains("closed")
        }
    }
}

fn random_uuid_v4_upper() -> String {
    format!(
        "{:08X}-{:04X}-4{:03X}-8{:03X}-{:012X}",
        rand::random::<u32>(),
        rand::random::<u16>(),
        rand::random::<u16>() & 0x0FFF,
        rand::random::<u16>() & 0x0FFF,
        rand::random::<u64>() & 0xFFFF_FFFF_FFFF
    )
}

enum Ap2JoinOutcome {
    Connected(AirPlay2Connection, airplay_client::AirPlay2SetupResult, SampleRate),
    NeedPassword { rejected: bool },
    NeedPin(PendingPinSession),
    Failed(AirPlayError),
}

#[allow(clippy::too_many_arguments)]
async fn connect_endpoints(
    emitter: &EventEmitter,
    resolver: &DeviceResolver,
    active: &mut ActiveSession,
    session_seq: &mut u64,
    endpoints: Vec<FrontendEndpointSelection>,
    requested_codec: AudioCodec,
    requested_sr: SampleRate,
    render_delay_ms: u32,
    latency_override_ms: Option<u32>,
    calibration_session_max_ms: Option<u32>,
    vernier_offset_ms: i32,
    eq_state: &EqState,
    standby_enabled: bool,
    standby_timeout_mins: u32,
    capture_enabled: bool,
    capture_device_id: &Option<String>,
    mode: ConnectMode,
    passwords: &mut HashMap<String, String>,
    pending_auth: &mut Option<PendingAuthState>,
    data_dir: &Option<PathBuf>,
    pending_codec_confirm: &mut Option<Vec<FrontendEndpointSelection>>,
    recv_event_tx: &tokio::sync::mpsc::UnboundedSender<ReceiverEvent>,
) {
    if endpoints.is_empty() {
        tracing::warn!("connect_endpoints called with empty endpoints");
        return;
    }
    if !capture_enabled {
        tracing::warn!("connect_endpoints proceeding with default loopback even though capture_enabled was false");
    }

    let mut resolved: Vec<(FrontendEndpointSelection, IpAddr, DeviceDescriptor)> = Vec::new();
    for sel in &endpoints {
        let Ok(ip) = sel.ip.parse::<IpAddr>() else { continue };
        let desc = resolver.resolve_hinted(sel).unwrap_or_else(|| DeviceDescriptor {
            id: sel.ip.clone(),
            name: sel.ip.clone(),
            instance_name: sel.instance_name.clone(),
            model: String::new(),
            addresses: vec![ip],
            airplay_port: 7000,
            raop_port: if sel.is_raop { Some(7000) } else { None },
            features: Default::default(),
            status_flags: 0,
            codecs: vec![0, 1],
            encryption_types: vec![0, 1],
            public_key: None,
            group_id: None,
            tight_sync_id: None,
            password_required: false,
            txt: Default::default(),
        });
        resolved.push((sel.clone(), ip, desc));
    }
    if resolved.is_empty() {
        return;
    }

    let classic = |sel: &FrontendEndpointSelection, desc: &DeviceDescriptor| {
        (sel.is_raop || desc.raop_port.is_some()) && !desc.supports_airplay2()
    };
    let use_raop = resolved.iter().all(|(sel, _, desc)| classic(sel, desc));
    // FAILED causes the UI to unsubscribe and send REMOVE. Keep retries private
    // until every original AirPlay 2 member and the audio pipeline are ready.
    let recovering = mode == ConnectMode::NetworkRecovery;
    if recovering && (resolved.len() != endpoints.len() || resolved.iter().any(|(s, _, d)| classic(s, d))) {
        tracing::warn!("Network recovery: incomplete AirPlay 2 group");
        return;
    }
    if !use_raop && resolved.iter().any(|(sel, _, desc)| classic(sel, desc)) {
        for (sel, ip, _) in &resolved {
            if !active.ap2_conns.contains_key(ip) && !active.raop_conns.contains_key(ip) {
                emitter.status("FAILED", &sel.ip, Some("Cannot mix AirPlay 1 (RAOP) and AirPlay 2 in one session"));
            }
        }
        return;
    }
    active.stop_all().await;
    active.endpoints.clear();
    *session_seq += 1;
    active.id = *session_seq;

    let Ok((control_sock, local_control_port)) = AudioStreamer::bind_control_socket() else {
        if recovering { tracing::warn!("Network recovery: UDP control port unavailable"); return; }
        for (sel, _, _) in &resolved {
            emitter.status("FAILED", &sel.ip, Some("Failed to bind local UDP control port"));
        }
        return;
    };

    // Exact decompiled baseline playout lead (`session/latency.c 0x1404c5d50`):
    // baseline(Group=120ms, Solo HomePod=50ms, Solo Apple TV=80ms, AirPort Express 2=60ms, RAOP=220ms) + render_delay_ms.
    let baseline_ms = compute_target_playout_ms(resolver, &endpoints, use_raop, render_delay_ms);
    let latency_ms = latency_override_ms.unwrap_or(baseline_ms);
    active.playout_ms = latency_ms;
    tracing::info!(
        "connect_endpoints: {} target(s), codec={}, sr={}Hz, latency={}ms (override={:?}, eq_enabled={})",
        resolved.len(),
        requested_codec,
        requested_sr.hz(),
        latency_ms,
        latency_override_ms,
        eq_state.enabled
    );
    let mut actual_sr = if use_raop { SampleRate::Hz44100 } else { requested_sr };

    // If user requested PCM on AirPlay 2, verify whether any target is a HomePod (AudioAccessory*).
    // HomePod requires ALAC; ask frontend for explicit confirmation via [Codec] CONFIRM_REQUIRED.
    if !use_raop && requested_codec == AudioCodec::Pcm {
        let mut is_any_homepod = resolved.iter().any(|(_, _, d)| d.is_homepod());
        if !is_any_homepod {
            for (_, ip, desc) in &resolved {
                if desc.model.is_empty() {
                    if let Ok((model, _)) = probe_receiver_info(*ip, desc.airplay_port).await {
                        if model.starts_with("AudioAccessory") {
                            is_any_homepod = true;
                            break;
                        }
                    }
                }
            }
        }
        if is_any_homepod {
            let primary_ip = resolved[0].0.ip.clone();
            tracing::warn!(
                "HomePod target(s) detected with requested codec PCM; requesting codec confirmation to switch to ALAC"
            );
            *pending_codec_confirm = Some(resolved.iter().map(|(sel, _, _)| sel.clone()).collect());
            emitter.codec_confirm_required(&primary_ip, "PCM", "ALAC", "homepod_requires_alac");
            return;
        }
    }

    let actual_codec = requested_codec;
    let mut format = AudioFormat::new(actual_codec, actual_sr);
    let start_seq: u16 = 1;
    let start_rtptime: u32 = 1000;

    let mut rtp_targets = Vec::new();
    let mut connected_ips = Vec::new();

    if use_raop {
        let ntp = match NtpTimingServer::start().await {
            Ok(n) => n,
            Err(e) => {
                for (sel, _, _) in &resolved {
                    emitter.endpoint_status("FAILED", &sel.event_id(), &sel.ip, Some(&e.to_string()));
                }
                return;
            }
        };
        let timing_port = ntp.local_port;
        active.ntp = Some(ntp);
        let mut connected_endpoints = Vec::new();
        for (idx, (sel, ip, desc)) in resolved.iter().enumerate() {
            let ev_id = sel.event_id();
            emitter.endpoint_status("CONNECTING", &ev_id, &sel.ip, None);
            match RaopConnection::connect(desc.clone(), *ip).await {
                Ok(mut conn) => {
                    match conn
                        .setup(format, local_control_port, timing_port, start_seq, start_rtptime, idx as u32 + 1)
                        .await
                    {
                        Ok(res) => {
                            rtp_targets.push(res.rtp_target);
                            if let Some(server) = &mut active.dacp { server.register_peer(*ip, conn.dacp_peer()); }
                            active.raop_conns.insert(*ip, conn);
                            connected_ips.push(sel.ip.clone());
                            connected_endpoints.push(sel.clone());
                            emitter.endpoint_status("CONNECTED", &ev_id, &sel.ip, None);
                            emitter.codec_exact_endpoint_active(&ev_id, &sel.ip, actual_codec.as_str());
                        }
                        Err(e) => {
                            tracing::error!("RAOP setup failed for {}: {e}", sel.ip);
                            emitter.endpoint_status("FAILED", &ev_id, &sel.ip, Some(&e.to_string()));
                        }
                    }
                }
                Err(e) => {
                    tracing::error!("RAOP connect rejected for {}: {e}", sel.ip);
                    emitter.endpoint_status("FAILED", &ev_id, &sel.ip, Some(&e.to_string()));
                }
            }
        }
        active.endpoints = connected_endpoints;
    } else {
        let local_clock_id: u64 = (rand::random::<u64>() & 0x7FFF_FFFF_FFFF_FFFF).max(1);
        let peer_ips: Vec<IpAddr> = resolved.iter().map(|(_, ip, _)| *ip).collect();
        let ptp = match PtpMasterServer::start(local_clock_id).await {
            Ok(p) => {
                p.set_peers(peer_ips.clone()).await;
                if peer_ips.len() >= 2 {
                    if let Some((gm_ip, gm_id)) = p.wait_for_bmca_consensus(Duration::from_millis(650)).await {
                        tracing::info!(
                            "BMCA: Using remote shared Grandmaster {} (GM={:016x}) for SETUP1",
                            gm_ip,
                            gm_id
                        );
                    }
                }
                p
            }
            Err(e) => {
                tracing::error!("PTP master start failed (UDP 319/320): {e}");
                if recovering { return; }
                for (sel, _, _) in &resolved {
                    emitter.status("FAILED", &sel.ip, Some(&format!("PTP start failed: {e}")));
                }
                return;
            }
        };
        let clock_id = ptp.clock.active_clock_id();
        active.ptp = Some(ptp);
        let group_uuid = random_uuid_v4_upper();

        if !recovering {
            for (sel, _, _) in &resolved {
                emitter.status("CONNECTING", &sel.ip, None);
            }
        }

        // Take any already-paired connections (e.g. just completed PIN Pair-Setup + Pair-Verify)
        let mut pre_paired = pending_auth
            .take()
            .map(|a| a.pre_paired_conns)
            .unwrap_or_default();

        // Connect all stereo-pair / group members concurrently with automatic transient takeover retry
        // (up to 3 attempts) using exact decompiled RTSP protocol window (`latency.c 0x14049ae00`).
        let user_lat_ms = render_delay_ms;
        let mut join_set = tokio::task::JoinSet::new();
        for (idx, (sel, ip, desc)) in resolved.iter().cloned().enumerate() {
            let pw = passwords.get(&sel.ip).cloned();
            let pre_conn = pre_paired.remove(&ip);
            let data_dir_c = data_dir.clone();
            let peer_ips_c = peer_ips.clone();
            let group_uuid_c = group_uuid.clone();
            let recv_event_tx_c = recv_event_tx.clone();
            let target_id = idx as u32 + 1;
            join_set.spawn(async move {
                let mut cur_sr = actual_sr;
                let mut cur_fmt = format;
                let mut last_err: Option<AirPlayError> = None;
                let mut pre_conn_opt = pre_conn;

                let max_attempts = if recovering { 1 } else { 3u32 };
                for attempt in 1..=max_attempts {
                    let (lat_min_s, lat_max_s) = compute_protocol_window_samples(
                        &desc.model,
                        cur_fmt.codec,
                        cur_sr,
                        user_lat_ms,
                        calibration_session_max_ms,
                    );
                    let mut conn = if let Some(existing) = pre_conn_opt.take() {
                        existing
                    } else {
                        match AirPlay2Connection::begin_connect_and_pair(
                            desc.clone(),
                            ip,
                            pw.as_deref(),
                            data_dir_c.as_deref(),
                        )
                        .await
                        {
                            Ok(ConnectOutcome::Connected(c)) => c,
                            Ok(ConnectOutcome::NeedPassword { rejected }) => {
                                return (sel, ip, Ap2JoinOutcome::NeedPassword { rejected });
                            }
                            Ok(ConnectOutcome::NeedPin(pin_sess)) => {
                                return (sel, ip, Ap2JoinOutcome::NeedPin(pin_sess));
                            }
                            Err(e) => {
                                if attempt < max_attempts && is_transient_takeover_error(&e) {
                                    tracing::warn!(
                                        "Transient connect error for {} (attempt {}/3): {e}; retrying...",
                                        sel.ip,
                                        attempt
                                    );
                                    tokio::time::sleep(Duration::from_millis(450 * attempt as u64)).await;
                                    last_err = Some(e);
                                    continue;
                                }
                                return (sel, ip, Ap2JoinOutcome::Failed(e));
                            }
                        }
                    };

                    let mut setup_res = conn
                        .setup_realtime_ptp(
                            cur_fmt,
                            clock_id,
                            &group_uuid_c,
                            &peer_ips_c,
                            local_control_port,
                            lat_min_s,
                            lat_max_s,
                            start_seq,
                            start_rtptime,
                            target_id,
                            Some(recv_event_tx_c.clone()),
                        )
                        .await;
                    if matches!(setup_res, Err(AirPlayError::CodecUnsupported(_)))
                        && cur_sr == SampleRate::Hz48000
                    {
                        tracing::warn!(
                            "Receiver {} rejected 48 kHz; falling back to 44.1 kHz",
                            sel.ip
                        );
                        cur_sr = SampleRate::Hz44100;
                        cur_fmt = AudioFormat::new(actual_codec, cur_sr);
                        let (fb_min, fb_max) = compute_protocol_window_samples(
                            &desc.model,
                            cur_fmt.codec,
                            cur_sr,
                            user_lat_ms,
                            calibration_session_max_ms,
                        );
                        setup_res = conn
                            .setup_realtime_ptp(
                                cur_fmt,
                                clock_id,
                                &group_uuid_c,
                                &peer_ips_c,
                                local_control_port,
                                fb_min,
                                fb_max,
                                start_seq,
                                start_rtptime,
                                target_id,
                                Some(recv_event_tx_c.clone()),
                            )
                            .await;
                    }

                    match setup_res {
                        Ok(res) => return (sel, ip, Ap2JoinOutcome::Connected(conn, res, cur_sr)),
                        Err(e) => {
                            if attempt < max_attempts && is_transient_takeover_error(&e) {
                                tracing::warn!(
                                    "Transient setup/takeover error for {} (attempt {}/3): {e}; retrying...",
                                    sel.ip,
                                    attempt
                                );
                                tokio::time::sleep(Duration::from_millis(450 * attempt as u64)).await;
                                last_err = Some(e);
                                continue;
                            }
                            return (sel, ip, Ap2JoinOutcome::Failed(e));
                        }
                    }
                }
                (
                    sel,
                    ip,
                    Ap2JoinOutcome::Failed(
                        last_err.unwrap_or_else(|| AirPlayError::Timeout("Takeover retries exhausted".into())),
                    ),
                )
            });
        }

        let mut connected_endpoints = Vec::new();
        let mut need_pw_ips: HashSet<String> = HashSet::new();
        let mut need_pin_sessions: HashMap<String, PendingPinSession> = HashMap::new();
        while let Some(joined) = join_set.join_next().await {
            let Ok((sel, ip, outcome)) = joined else { continue };
            match outcome {
                Ap2JoinOutcome::Connected(conn, res, negotiated_sr) => {
                    if negotiated_sr != actual_sr {
                        actual_sr = negotiated_sr;
                        format = AudioFormat::new(actual_codec, actual_sr);
                    }
                    rtp_targets.push(res.rtp_target);
                    if let Some(server) = &mut active.dacp { server.register_peer(ip, conn.dacp_peer()); }
                    active.ap2_conns.insert(ip, Arc::new(tokio::sync::Mutex::new(conn)));
                    connected_ips.push(sel.ip.clone());
                    connected_endpoints.push(sel.clone());
                    if !recovering {
                        emitter.status("CONNECTED", &sel.ip, None);
                        emitter.codec_endpoint_active(&sel.ip, actual_codec.as_str());
                    }
                }
                Ap2JoinOutcome::NeedPassword { rejected } => {
                    tracing::warn!(
                        "AirPlay2 {} for {}",
                        if rejected { "PASSWORD_FAILED" } else { "PASSWORD_REQUIRED" },
                        sel.ip
                    );
                    if rejected {
                        passwords.remove(&sel.ip);
                    }
                    need_pw_ips.insert(sel.ip.clone());
                    let evt_kind = if rejected { "PASSWORD_FAILED" } else { "PASSWORD_REQUIRED" };
                    emitter.emit("Auth", evt_kind, json!({ "ip": sel.ip }), &sel.ip);
                }
                Ap2JoinOutcome::NeedPin(pin_sess) => {
                    tracing::warn!("AirPlay2 PIN_REQUIRED for {} (live RTSP session parked)", sel.ip);
                    need_pin_sessions.insert(sel.ip.clone(), pin_sess);
                    emitter.emit("Auth", "PIN_REQUIRED", json!({ "ip": sel.ip }), &sel.ip);
                }
                Ap2JoinOutcome::Failed(e) => {
                    tracing::error!("AirPlay2 connect/setup failed for {}: {e}", sel.ip);
                    if !recovering { emitter.status("FAILED", &sel.ip, Some(&e.to_string())); }
                }
            }
        }
        if !need_pw_ips.is_empty() || !need_pin_sessions.is_empty() {
            // Preserve the target endpoint list & live PIN sessions so receiving PASSWORD / PIN resumes cleanly.
            *pending_auth = Some(PendingAuthState {
                endpoints: resolved.iter().map(|(sel, _, _)| sel.clone()).collect(),
                pending_password_ips: need_pw_ips,
                pending_pin_sessions: need_pin_sessions,
                pre_paired_conns: HashMap::new(),
            });
            // If all targets are waiting on auth, stop PTP cleanly until auth completes.
            if connected_endpoints.is_empty() {
                if let Some(p) = active.ptp.take() {
                    p.stop();
                }
            }
        }
        if recovering && connected_endpoints.len() != endpoints.len() {
            tracing::warn!("Network recovery: only {}/{} targets ready", connected_endpoints.len(), endpoints.len());
            return;
        }
        active.endpoints = connected_endpoints;
    }

    if !rtp_targets.is_empty() {
        active.targets = rtp_targets.clone();
        let (tx, rx) = crossbeam_channel::bounded::<Vec<f32>>(12);
        let final_lat_samples = actual_sr.ms_to_samples(latency_ms as u64) as u32;
        let timing_anchor = if let Some(ptp) = &active.ptp {
            let clk_id = ptp.clock.clone();
            let clk_ns = ptp.clock.clone();
            TimingAnchor::Ptp {
                clock_id: Arc::new(move || clk_id.active_clock_id()),
                now_nanos: Arc::new(move || clk_ns.now_nanos()),
            }
        } else {
            TimingAnchor::Ntp
        };
        let cap_res = WasapiLoopbackCapture::start_loopback(capture_device_id.clone(), actual_sr, tx.clone());
        match cap_res {
            Ok(cap) => match AudioStreamer::start(
                format,
                rx,
                rtp_targets,
                control_sock,
                start_seq,
                start_rtptime,
                final_lat_samples,
                timing_anchor,
            ) {
                Ok(streamer) => {
                    // Apply persisted EQ, Standby, & Vernier sync offset immediately before streaming audio
                    eq_state.apply_to(&mut streamer.eq().lock());
                    streamer.set_standby_config(standby_enabled, standby_timeout_mins);
                    if vernier_offset_ms != 0 {
                        let v_samples = ((vernier_offset_ms as i64 * actual_sr.hz() as i64) / 1000) as i32;
                        streamer.set_vernier_offset_samples(v_samples);
                    }
                    let profile = if use_raop {
                        if connected_ips.len() > 1 { "ClassicRaopGroup" } else { "ClassicRaopSolo" }
                    } else {
                        let homepods = resolved.iter().filter(|(s, _, _)| connected_ips.contains(&s.ip)).all(|(_, _, d)| d.is_homepod());
                        match (connected_ips.len() > 1, homepods) {
                            (true, true) => "GroupHomePod", (true, false) => "GroupAirPlay2",
                            (false, true) => "NativePtpHomePod", (false, false) => "NativePtpAirPlay2",
                        }
                    };
                    active.actual_codec = actual_codec;
                    active.actual_sr = actual_sr;
                    active.profile = profile.to_string();
                    active.pcm_tx = Some(tx);
                    active.capture = Some(cap);
                    active.streamer = Some(streamer);
                    if recovering {
                        for ip in &connected_ips {
                            emitter.status("CONNECTED", ip, None);
                            emitter.codec_endpoint_active(ip, actual_codec.as_str());
                        }
                    }
                    emitter.codec_active(actual_codec.as_str());
                    emitter.session_started(active.id, &connected_ips.join(","), profile, actual_codec.as_str(), actual_sr.hz());
                }
                Err(e) => tracing::error!("AudioStreamer::start failed: {e}"),
            },
            Err(e) => tracing::error!("WasapiLoopbackCapture::start_loopback failed: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn metadata_and_pin_do_not_enter_logs() {
        let metadata = r#"NOW_PLAYING {"artwork_base64":"test-artwork","title":"test-title"}"#;
        assert_eq!(command_log_summary(metadata), None);
        assert!(matches!(parse_command(metadata), BackendCommand::NowPlaying));
        for pin in ["", "12", "123456789", "123a", "１２３４", "1234 extra"] {
            let cmd = format!("PIN 127.0.0.1 {pin}");
            assert!(matches!(parse_command(&cmd), BackendCommand::Unknown(_)));
            assert_eq!(command_log_summary(&cmd), Some("PIN <redacted>"));
        }
        for pin in ["0123", "01234567"] {
            assert!(matches!(parse_command(&format!("PIN 127.0.0.1 {pin}")), BackendCommand::Pin(_, s) if s == pin));
        }
    }

    #[test]
    fn cancelling_codec_targets_preserves_only_remaining_members() {
        let mut pending = Some(["127.0.0.1", "127.0.0.2"].map(|ip| FrontendEndpointSelection {
            ip: ip.into(), instance_name: String::new(), is_raop: false,
        }).to_vec());
        cancel_codec_target(&mut pending, "127.0.0.1");
        assert_eq!(pending.as_ref().unwrap()[0].ip, "127.0.0.2");
        cancel_codec_target(&mut pending, "127.0.0.2");
        assert!(pending.is_none());
    }

    #[test]
    fn volume_poll_backs_off_on_failure_and_resets_on_success() {
        let mut poll = VolumePoll::default();
        for failures in 1..=8 {
            let now = Instant::now();
            poll.pending = true;
            poll.completed(false);
            assert!(!poll.pending);
            assert_eq!(poll.failures, failures.min(6));
            assert!(poll.next >= now + Duration::from_secs(2 << failures.min(6)));
        }
        poll.completed(true);
        assert_eq!(poll.failures, 0);
        assert!(poll.next <= Instant::now());
    }

    #[tokio::test]
    async fn network_check_reports_actual_tcp_reachability() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let targets = vec![("127.0.0.1".into(), port)];
        let report = network_report(targets.clone()).await;
        assert_eq!(report["status"], "ok");
        assert_eq!(report["receivers"][0]["reachable"], true);
        drop(listener);
        let report = network_report(targets).await;
        assert_eq!(report["status"], "error");
        assert_eq!(report["findings"][0]["receiver"], "127.0.0.1");
        assert_eq!(report["receivers"][0]["reachable"], false);
    }

    #[test]
    fn rotating_log_writer_rotates_and_caps_at_2x_limit() {
        let dir = std::env::temp_dir().join(format!(
            "airstereo2_log_rot_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let max_bytes = 2048u64;
        {
            let mut w = RotatingLogWriter::open(&dir, "service.log", max_bytes).unwrap();
            let line = vec![b'A'; 256];
            for _ in 0..40 {
                w.write_all(&line).unwrap();
            }
            w.flush().unwrap();
        }

        let active_len = std::fs::metadata(dir.join("service.log")).unwrap().len();
        let backup_len = std::fs::metadata(dir.join("service.log.1")).unwrap().len();
        assert!(active_len > 0 && active_len <= max_bytes, "active_len={active_len}");
        assert!(backup_len > 0 && backup_len <= max_bytes, "backup_len={backup_len}");
        assert!(active_len + backup_len <= max_bytes * 2);
        assert_eq!(LOG_ROTATE_BYTES, 4 * 1024 * 1024);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
