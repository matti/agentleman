use std::f64::consts::PI;
use std::time::Duration;

use crate::common::SensorReading;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PwmStep {
    HoldOff(Duration),
    HoldOn(Duration),
    Pulse { on: Duration, off: Duration },
}

/// Computes a single gamma-corrected software PWM slice for a smooth breathing LED.
/// Uses `sin^4(pi * phase)` so perceived brightness rises and fades smoothly while
/// minimizing toggles near full-off and full-on.
pub fn compute_breathe_step(
    elapsed: Duration,
    breath_period: Duration,
    pwm_period: Duration,
    min_pulse: Duration,
) -> PwmStep {
    let period_s = breath_period.as_secs_f64();
    if period_s <= 0.0 || pwm_period.is_zero() {
        return PwmStep::HoldOff(pwm_period);
    }

    let phase = (elapsed.as_secs_f64() % period_s) / period_s;
    let wave = 0.5 - 0.5 * (2.0 * PI * phase).cos();
    let duty = (wave * wave).clamp(0.0, 1.0);

    let on = Duration::from_secs_f64(pwm_period.as_secs_f64() * duty);
    let off = pwm_period.saturating_sub(on);

    if on < min_pulse {
        PwmStep::HoldOff(pwm_period)
    } else if off < min_pulse {
        PwmStep::HoldOn(pwm_period)
    } else {
        PwmStep::Pulse { on, off }
    }
}

/// Computes whether a simple blinking LED should be on at `elapsed` within `cycle`.
pub fn compute_blink_on(elapsed: Duration, cycle: Duration) -> bool {
    let cycle_ms = cycle.as_millis();
    if cycle_ms == 0 {
        return false;
    }
    (elapsed.as_millis() % cycle_ms) < (cycle_ms / 2)
}

/// Computes a calm double-pulse heartbeat pattern (lub-dub ... pause) over a 2.0s cycle:
///   0..160ms   : ON  (lub)
///   160..320ms : OFF
///   320..480ms : ON  (dub)
///   480..2000ms: OFF (pause)
pub fn compute_heartbeat_on(elapsed: Duration) -> bool {
    let ms = elapsed.as_millis() % 2000;
    ms < 160 || (320..480).contains(&ms)
}

#[derive(Debug, Clone, PartialEq)]
pub enum StopReason {
    Interrupted,
    Timeout,
    CommandFinished(i32),
    Overheat(f32),
    LowBattery(u8),
}

impl StopReason {
    pub fn exit_code(&self) -> u8 {
        match self {
            StopReason::Interrupted | StopReason::Timeout => 0,
            StopReason::CommandFinished(code) => (code & 0xff) as u8,
            StopReason::Overheat(_) => 3,
            StopReason::LowBattery(_) => 4,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LidAction {
    None,
    /// Lid transitioned open -> closed: engage closed-lid protections and optionally lock screen.
    EnteredClosed { lock_screen: bool },
    /// Lid transitioned closed -> open: disengage closed-lid protections and optionally wake prompt.
    EnteredOpen { wake_prompt: bool },
}

#[derive(Debug, Clone, Copy)]
pub struct GuardConfig {
    pub max_temp_c: Option<f32>,
    pub temp_grace: Duration,
    pub min_battery_pct: Option<u8>,
    pub max_duration: Option<Duration>,
    pub lock_on_lid: bool,
    pub wake_prompt_on_open: bool,
    pub suspend_on_exit: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GuardEvaluation {
    pub stop: Option<StopReason>,
    pub overheat_warning: bool,
}

/// Pure, hardware-free state machine that tracks lid transitions, thermal grace
/// periods, battery discharge guards, timeouts, and exit suspend policy.
#[derive(Debug, Clone)]
pub struct GuardState {
    config: GuardConfig,
    last_lid_closed: Option<bool>,
    overheat_since: Option<Duration>,
}

impl GuardState {
    pub fn new(config: GuardConfig, initial_lid_closed: Option<bool>) -> Self {
        Self {
            config,
            last_lid_closed: initial_lid_closed,
            overheat_since: None,
        }
    }

    /// Returns whether closed-lid protections (power-saver, lid LED, thermal/battery
    /// guards) should currently be engaged. Defaults to `true` if the lid sensor is
    /// unavailable (`None`) so safety guards still protect hardware without a lid switch.
    pub fn is_closed_lid_engaged(&self) -> bool {
        self.last_lid_closed.unwrap_or(true)
    }

    /// Processes a lid sensor reading and returns any closed/open transition action.
    pub fn on_lid_reading(&mut self, lid_closed: Option<bool>) -> LidAction {
        let action = match (self.last_lid_closed, lid_closed) {
            (Some(false), Some(true)) => LidAction::EnteredClosed {
                lock_screen: self.config.lock_on_lid,
            },
            (Some(true), Some(false)) => {
                // Reset overheat grace timer when the lid is opened again
                self.overheat_since = None;
                LidAction::EnteredOpen {
                    wake_prompt: self.config.wake_prompt_on_open,
                }
            }
            _ => LidAction::None,
        };
        if lid_closed.is_some() {
            self.last_lid_closed = lid_closed;
        }
        action
    }

    /// Checks whether the configured `--for` duration limit has elapsed.
    pub fn check_timeout(&self, elapsed: Duration) -> bool {
        self.config
            .max_duration
            .map(|limit| elapsed >= limit)
            .unwrap_or(false)
    }

    /// Evaluates thermal and battery safety thresholds for the latest sensor sample.
    /// Thermal and battery guards only trip while the lid is closed (or unknown),
    /// so starting or using the laptop with the lid open will not suspend unexpectedly.
    pub fn on_sensor_sample(
        &mut self,
        elapsed: Duration,
        reading: &SensorReading,
    ) -> GuardEvaluation {
        if self.check_timeout(elapsed) {
            return GuardEvaluation {
                stop: Some(StopReason::Timeout),
                overheat_warning: self.overheat_since.is_some(),
            };
        }

        // Only enforce thermal and battery suspend guards when closed-lid mode is engaged
        let engaged = reading.lid_closed.or(self.last_lid_closed).unwrap_or(true);
        if !engaged {
            self.overheat_since = None;
            return GuardEvaluation {
                stop: None,
                overheat_warning: false,
            };
        }

        // Thermal guard with grace period
        if let Some(max_temp) = self.config.max_temp_c {
            if let Some(temp) = reading.temp_c {
                if temp >= max_temp {
                    let since = *self.overheat_since.get_or_insert(elapsed);
                    if elapsed.saturating_sub(since) >= self.config.temp_grace {
                        return GuardEvaluation {
                            stop: Some(StopReason::Overheat(temp)),
                            overheat_warning: true,
                        };
                    }
                } else {
                    self.overheat_since = None;
                }
            }
        }

        // Battery guard (only while actively discharging)
        if let Some(min_batt) = self.config.min_battery_pct {
            if reading.is_discharging() {
                if let Some(pct) = reading.battery_pct {
                    if pct <= min_batt {
                        return GuardEvaluation {
                            stop: Some(StopReason::LowBattery(pct)),
                            overheat_warning: self.overheat_since.is_some(),
                        };
                    }
                }
            }
        }

        GuardEvaluation {
            stop: None,
            overheat_warning: self.overheat_since.is_some(),
        }
    }

    /// Decides whether the system should be suspended after releasing inhibitors.
    pub fn should_suspend_on_exit(&self, reason: &StopReason, lid_closed_now: bool) -> bool {
        if !self.config.suspend_on_exit {
            return false;
        }
        match reason {
            StopReason::Interrupted => false,
            StopReason::Timeout | StopReason::CommandFinished(_) => lid_closed_now,
            StopReason::Overheat(_) | StopReason::LowBattery(_) => true,
        }
    }
}

/// Pure, hardware-free telemetry tracker for `agentleman --test`.
#[derive(Debug, Clone)]
pub struct LidTestTracker {
    guard: GuardState,
    max_tick_gap: Duration,
    heartbeats: u64,
    display_total_ticks: u64,
    display_off_ticks: u64,
    first_display_off_after: Option<Duration>,
    closed_display_detail: Option<String>,
    min_temp: Option<f32>,
    max_temp: Option<f32>,
    start_battery_pct: Option<u8>,
    profile_during: Option<String>,
    watts_sum: f64,
    watts_count: u64,
    min_watts: Option<f32>,
    max_watts: Option<f32>,
}

#[derive(Debug, Clone)]
pub struct LidTestReport {
    pub slept: bool,
    pub wall_elapsed: Duration,
    pub awake_elapsed: Duration,
    pub heartbeats: u64,
    pub max_tick_gap: Duration,
    pub display_total_ticks: u64,
    pub display_off_ticks: u64,
    pub first_display_off_after: Option<Duration>,
    pub closed_display_detail: Option<String>,
    pub open_watts: Option<f32>,
    pub closed_watts: Option<WattsStats>,
    pub temp_range: Option<(f32, f32)>,
    pub battery_change: Option<(u8, u8)>,
    pub profile_during: Option<String>,
}

#[derive(Debug, Clone, Copy)]
pub struct WattsStats {
    pub avg: f32,
    pub min: f32,
    pub max: f32,
}

impl LidTestTracker {
    pub fn new(config: GuardConfig, start_reading: &SensorReading) -> Self {
        Self {
            guard: GuardState::new(config, Some(true)),
            max_tick_gap: Duration::ZERO,
            heartbeats: 0,
            display_total_ticks: 0,
            display_off_ticks: 0,
            first_display_off_after: None,
            closed_display_detail: None,
            min_temp: start_reading.temp_c,
            max_temp: start_reading.temp_c,
            start_battery_pct: start_reading.battery_pct,
            profile_during: start_reading.power_profile.clone(),
            watts_sum: 0.0,
            watts_count: 0,
            min_watts: None,
            max_watts: None,
        }
    }

    pub fn record_heartbeat(&mut self, wall_gap: Duration) {
        if wall_gap > self.max_tick_gap {
            self.max_tick_gap = wall_gap;
        }
        self.heartbeats += 1;
    }

    pub fn record_display(
        &mut self,
        closed_elapsed: Duration,
        display_on: Option<bool>,
        display_detail: Option<String>,
    ) {
        if let Some(is_on) = display_on {
            self.display_total_ticks += 1;
            if !is_on {
                self.display_off_ticks += 1;
                if self.first_display_off_after.is_none() {
                    self.first_display_off_after = Some(closed_elapsed);
                }
            }
            if display_detail.is_some() {
                self.closed_display_detail = display_detail;
            }
        }
    }

    pub fn record_sensor(
        &mut self,
        closed_elapsed: Duration,
        reading: &SensorReading,
    ) -> Option<StopReason> {
        if let Some(w) = reading.power_watts {
            self.watts_sum += w as f64;
            self.watts_count += 1;
            self.min_watts = Some(self.min_watts.map_or(w, |m| m.min(w)));
            self.max_watts = Some(self.max_watts.map_or(w, |m| m.max(w)));
        }

        if let Some(t) = reading.temp_c {
            self.min_temp = Some(self.min_temp.map_or(t, |m| m.min(t)));
            self.max_temp = Some(self.max_temp.map_or(t, |m| m.max(t)));
        }

        self.guard.on_sensor_sample(closed_elapsed, reading).stop
    }

    pub fn finish(
        &self,
        awake_elapsed: Duration,
        wall_elapsed: Duration,
        end_battery_pct: Option<u8>,
        open_watts: Option<f32>,
    ) -> LidTestReport {
        let clock_drift = wall_elapsed.saturating_sub(awake_elapsed);
        let slept =
            clock_drift > Duration::from_secs(3) || self.max_tick_gap > Duration::from_secs(3);

        let closed_watts = if self.watts_count > 0 {
            let avg = (self.watts_sum / self.watts_count as f64) as f32;
            Some(WattsStats {
                avg,
                min: self.min_watts.unwrap_or(avg),
                max: self.max_watts.unwrap_or(avg),
            })
        } else {
            None
        };

        let temp_range = match (self.min_temp, self.max_temp) {
            (Some(lo), Some(hi)) => Some((lo, hi)),
            _ => None,
        };

        let battery_change = match (self.start_battery_pct, end_battery_pct) {
            (Some(b0), Some(b1)) => Some((b0, b1)),
            _ => None,
        };

        LidTestReport {
            slept,
            wall_elapsed,
            awake_elapsed,
            heartbeats: self.heartbeats,
            max_tick_gap: self.max_tick_gap,
            display_total_ticks: self.display_total_ticks,
            display_off_ticks: self.display_off_ticks,
            first_display_off_after: self.first_display_off_after,
            closed_display_detail: self.closed_display_detail.clone(),
            open_watts,
            closed_watts,
            temp_range,
            battery_change,
            profile_during: self.profile_during.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_config() -> GuardConfig {
        GuardConfig {
            max_temp_c: Some(85.0),
            temp_grace: Duration::from_secs(15),
            min_battery_pct: Some(15),
            max_duration: None,
            lock_on_lid: true,
            wake_prompt_on_open: true,
            suspend_on_exit: true,
        }
    }

    fn reading(temp_c: Option<f32>, battery_pct: Option<u8>, status: Option<&str>) -> SensorReading {
        SensorReading {
            temp_c,
            battery_pct,
            battery_status: status.map(str::to_string),
            ..SensorReading::default()
        }
    }

    #[test]
    fn lid_transitions_trigger_closed_and_open_actions() {
        let mut state = GuardState::new(default_config(), Some(false));
        assert!(!state.is_closed_lid_engaged());
        assert_eq!(state.on_lid_reading(Some(false)), LidAction::None);
        assert_eq!(
            state.on_lid_reading(Some(true)),
            LidAction::EnteredClosed { lock_screen: true }
        );
        assert!(state.is_closed_lid_engaged());
        // Staying closed does not re-trigger
        assert_eq!(state.on_lid_reading(Some(true)), LidAction::None);
        // Opening lid disengages closed-lid mode and wakes unlock prompt
        assert_eq!(
            state.on_lid_reading(Some(false)),
            LidAction::EnteredOpen { wake_prompt: true }
        );
        assert!(!state.is_closed_lid_engaged());
        // Staying open does not re-trigger
        assert_eq!(state.on_lid_reading(Some(false)), LidAction::None);
        // Closing again triggers EnteredClosed again
        assert_eq!(
            state.on_lid_reading(Some(true)),
            LidAction::EnteredClosed { lock_screen: true }
        );
    }

    #[test]
    fn lid_lock_and_wake_prompt_flags_are_respected() {
        let mut cfg = default_config();
        cfg.lock_on_lid = false;
        cfg.wake_prompt_on_open = false;
        let mut state = GuardState::new(cfg, Some(false));
        assert_eq!(
            state.on_lid_reading(Some(true)),
            LidAction::EnteredClosed { lock_screen: false }
        );
        assert_eq!(
            state.on_lid_reading(Some(false)),
            LidAction::EnteredOpen { wake_prompt: false }
        );
    }

    #[test]
    fn safety_guards_do_not_trip_while_lid_is_open() {
        let mut state = GuardState::new(default_config(), Some(false));

        // Low battery and high temp while lid is open should NOT suspend
        let hot_low = SensorReading {
            temp_c: Some(95.0),
            battery_pct: Some(10),
            battery_status: Some("Discharging".to_string()),
            lid_closed: Some(false),
            ..SensorReading::default()
        };
        let ev = state.on_sensor_sample(Duration::from_secs(0), &hot_low);
        assert_eq!(ev.stop, None);
        assert!(!ev.overheat_warning);
        let ev = state.on_sensor_sample(Duration::from_secs(30), &hot_low);
        assert_eq!(ev.stop, None);
        assert!(!ev.overheat_warning);

        // Once the lid closes, battery guard trips immediately
        assert_eq!(
            state.on_lid_reading(Some(true)),
            LidAction::EnteredClosed { lock_screen: true }
        );
        let mut closed_low = hot_low.clone();
        closed_low.temp_c = Some(60.0);
        closed_low.lid_closed = Some(true);
        let ev = state.on_sensor_sample(Duration::from_secs(32), &closed_low);
        assert_eq!(ev.stop, Some(StopReason::LowBattery(10)));
    }

    #[test]
    fn thermal_guard_respects_grace_and_resets_when_cooled() {
        let mut state = GuardState::new(default_config(), Some(true));

        // Spike starts at t=10s
        let ev = state.on_sensor_sample(Duration::from_secs(10), &reading(Some(86.0), Some(80), Some("Discharging")));
        assert_eq!(ev.stop, None);
        assert!(ev.overheat_warning);

        // Still hot at t=24s (14s elapsed < 15s grace)
        let ev = state.on_sensor_sample(Duration::from_secs(24), &reading(Some(88.0), Some(80), Some("Discharging")));
        assert_eq!(ev.stop, None);
        assert!(ev.overheat_warning);

        // Cools down at t=25s -> resets grace timer
        let ev = state.on_sensor_sample(Duration::from_secs(25), &reading(Some(80.0), Some(80), Some("Discharging")));
        assert_eq!(ev.stop, None);
        assert!(!ev.overheat_warning);

        // Heats up again at t=30s
        let ev = state.on_sensor_sample(Duration::from_secs(30), &reading(Some(90.0), Some(80), Some("Discharging")));
        assert_eq!(ev.stop, None);
        assert!(ev.overheat_warning);

        // Sustained 15s later at t=45s -> trips thermal guard
        let ev = state.on_sensor_sample(Duration::from_secs(45), &reading(Some(91.5), Some(80), Some("Discharging")));
        assert_eq!(ev.stop, Some(StopReason::Overheat(91.5)));
        assert_eq!(ev.stop.unwrap().exit_code(), 3);
    }

    #[test]
    fn battery_guard_only_trips_when_discharging() {
        let mut state = GuardState::new(default_config(), Some(true));

        // Low battery while charging should NOT trip
        let ev = state.on_sensor_sample(Duration::from_secs(2), &reading(Some(50.0), Some(10), Some("Charging")));
        assert_eq!(ev.stop, None);

        // Low battery while discharging trips immediately
        let ev = state.on_sensor_sample(Duration::from_secs(4), &reading(Some(50.0), Some(15), Some("Discharging")));
        assert_eq!(ev.stop, Some(StopReason::LowBattery(15)));
        assert_eq!(ev.stop.unwrap().exit_code(), 4);
    }

    #[test]
    fn timeout_triggers_stop() {
        let mut cfg = default_config();
        cfg.max_duration = Some(Duration::from_secs(120));
        let mut state = GuardState::new(cfg, Some(true));

        assert!(!state.check_timeout(Duration::from_secs(119)));
        assert!(state.check_timeout(Duration::from_secs(120)));

        let ev = state.on_sensor_sample(Duration::from_secs(120), &reading(Some(50.0), Some(80), Some("Charging")));
        assert_eq!(ev.stop, Some(StopReason::Timeout));
    }

    #[test]
    fn suspend_policy_on_exit() {
        let state = GuardState::new(default_config(), Some(true));

        assert!(!state.should_suspend_on_exit(&StopReason::Interrupted, true));
        assert!(state.should_suspend_on_exit(&StopReason::Timeout, true));
        assert!(!state.should_suspend_on_exit(&StopReason::Timeout, false));
        assert!(state.should_suspend_on_exit(&StopReason::CommandFinished(0), true));
        assert!(!state.should_suspend_on_exit(&StopReason::CommandFinished(0), false));
        assert!(state.should_suspend_on_exit(&StopReason::Overheat(90.0), false));
        assert!(state.should_suspend_on_exit(&StopReason::LowBattery(10), false));

        let mut no_suspend = default_config();
        no_suspend.suspend_on_exit = false;
        let state_no_suspend = GuardState::new(no_suspend, Some(true));
        assert!(!state_no_suspend.should_suspend_on_exit(&StopReason::Overheat(90.0), true));
    }

    #[test]
    fn lid_test_tracker_detects_awake_and_sleep() {
        let start = SensorReading {
            temp_c: Some(52.0),
            battery_pct: Some(80),
            power_profile: Some("power-saver".to_string()),
            ..SensorReading::default()
        };
        let mut tracker = LidTestTracker::new(default_config(), &start);
        tracker.record_heartbeat(Duration::from_millis(250));
        tracker.record_display(Duration::from_millis(250), Some(true), Some("dpms=On".to_string()));
        tracker.record_heartbeat(Duration::from_millis(260));
        tracker.record_display(Duration::from_millis(510), Some(false), Some("dpms=Off".to_string()));

        let sample = SensorReading {
            temp_c: Some(56.0),
            battery_pct: Some(79),
            battery_status: Some("Discharging".to_string()),
            power_watts: Some(4.2),
            ..SensorReading::default()
        };
        assert_eq!(tracker.record_sensor(Duration::from_secs(2), &sample), None);

        let report_ok = tracker.finish(
            Duration::from_secs(15),
            Duration::from_secs(15),
            Some(79),
            Some(7.5),
        );
        assert!(!report_ok.slept);
        assert_eq!(report_ok.heartbeats, 2);
        assert_eq!(report_ok.display_off_ticks, 1);
        assert_eq!(report_ok.first_display_off_after, Some(Duration::from_millis(510)));
        assert_eq!(report_ok.temp_range, Some((52.0, 56.0)));
        assert_eq!(report_ok.battery_change, Some((80, 79)));

        // Wall clock jumping far ahead of monotonic clock indicates system slept
        let report_slept = tracker.finish(
            Duration::from_secs(15),
            Duration::from_secs(30),
            Some(79),
            Some(7.5),
        );
        assert!(report_slept.slept);
    }

    #[test]
    fn breathe_pwm_step_curves_from_off_to_on_and_back() {
        let breath = Duration::from_millis(2400);
        let pwm = Duration::from_millis(14);
        let min_pulse = Duration::from_micros(1400);

        // At t=0 (bottom of cosine), LED holds off
        assert_eq!(
            compute_breathe_step(Duration::ZERO, breath, pwm, min_pulse),
            PwmStep::HoldOff(pwm)
        );

        // At peak (t=1200ms), LED holds full on
        assert_eq!(
            compute_breathe_step(Duration::from_millis(1200), breath, pwm, min_pulse),
            PwmStep::HoldOn(pwm)
        );

        // At quarter period (t=600ms), wave = 0.5, gamma duty = 0.25 -> pulse ~3.5ms on / ~10.5ms off
        match compute_breathe_step(Duration::from_millis(600), breath, pwm, min_pulse) {
            PwmStep::Pulse { on, off } => {
                assert!(on >= Duration::from_millis(3) && on <= Duration::from_millis(4));
                assert_eq!(on + off, pwm);
            }
            other => panic!("expected Pulse at quarter period, got {other:?}"),
        }
    }

    #[test]
    fn blink_phase_toggles_cleanly() {
        let cycle = Duration::from_millis(2000);
        assert!(compute_blink_on(Duration::from_millis(0), cycle));
        assert!(compute_blink_on(Duration::from_millis(999), cycle));
        assert!(!compute_blink_on(Duration::from_millis(1000), cycle));
        assert!(!compute_blink_on(Duration::from_millis(1999), cycle));
        assert!(compute_blink_on(Duration::from_millis(2000), cycle));
    }

    #[test]
    fn heartbeat_pattern_produces_double_pulse_and_pause() {
        assert!(compute_heartbeat_on(Duration::from_millis(0)));
        assert!(compute_heartbeat_on(Duration::from_millis(159)));
        assert!(!compute_heartbeat_on(Duration::from_millis(160)));
        assert!(!compute_heartbeat_on(Duration::from_millis(319)));
        assert!(compute_heartbeat_on(Duration::from_millis(320)));
        assert!(compute_heartbeat_on(Duration::from_millis(479)));
        assert!(!compute_heartbeat_on(Duration::from_millis(480)));
        assert!(!compute_heartbeat_on(Duration::from_millis(1999)));
        assert!(compute_heartbeat_on(Duration::from_millis(2000)));
    }
}
