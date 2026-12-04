use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use zbus::blocking::Connection;
use zbus::zvariant::{OwnedFd, OwnedValue, Value};

use crate::common::{ActiveProtection, LidLedMode, SensorReading, WakeConfig};
use crate::state::{
    NetSample, PwmStep, compute_blink_on, compute_breathe_step, compute_heartbeat_on,
    parse_ip_route_dev, parse_ping_rtt_ms, parse_proc_net_route_default,
};

const LID_LED_NAME: &str = "tpacpi::lid_logo_dot";
const LID_LED_DIR: &str = "/sys/class/leds/tpacpi::lid_logo_dot";
const IBM_LED_PROC: &str = "/proc/acpi/ibm/led";

struct PowerProfileHold {
    dest: &'static str,
    path: &'static str,
    iface: &'static str,
    cookie: u32,
}

enum LidLedGuard {
    HardwareBlink {
        initial_on: bool,
    },
    Thread {
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    },
}

impl LidLedGuard {
    fn stop(&mut self) {
        match self {
            LidLedGuard::HardwareBlink { initial_on } => {
                let cmd = if *initial_on { "10 on\n" } else { "10 off\n" };
                let _ = fs::write(IBM_LED_PROC, cmd);
            }
            LidLedGuard::Thread { stop, handle } => {
                stop.store(true, Ordering::SeqCst);
                if let Some(h) = handle.take() {
                    let _ = h.join();
                }
            }
        }
    }
}

pub struct WakeGuard {
    cfg: WakeConfig,
    why: String,
    system_conn: Option<Connection>,
    session_conn: Option<Connection>,
    _login_inhibit_fd: Option<OwnedFd>,
    gnome_inhibit_cookie: Option<u32>,
    power_profile_hold: Option<PowerProfileHold>,
    lid_led_guard: Option<LidLedGuard>,
    closed_lid_engaged: bool,
    released: bool,
}

impl WakeGuard {
    pub fn acquire(cfg: WakeConfig, why: &str) -> Result<(Self, ActiveProtection), String> {
        let mut summary = Vec::new();
        let warnings = Vec::new();

        let system_conn = Connection::system()
            .map_err(|e| format!("Failed to connect to system D-Bus: {e}"))?;

        // 1. systemd-logind block inhibitor for lid-switch + sleep + idle
        let inhibit_reply = system_conn
            .call_method(
                Some("org.freedesktop.login1"),
                "/org/freedesktop/login1",
                Some("org.freedesktop.login1.Manager"),
                "Inhibit",
                &("handle-lid-switch:sleep:idle", "agentleman", why, "block"),
            )
            .map_err(|e| format!("systemd-logind Inhibit failed: {e}"))?;

        let login_fd: OwnedFd = inhibit_reply
            .body()
            .deserialize()
            .map_err(|e| format!("Failed to read inhibit file descriptor: {e}"))?;
        summary.push("systemd-logind (lid+sleep+idle)".to_string());

        // 2. GNOME SessionManager suspend inhibitor (best-effort; prevents GNOME's idle auto-suspend)
        let session_conn = Connection::session().ok();
        let mut gnome_cookie = None;
        if let Some(ref sconn) = session_conn {
            // Flag 4 = GSM_INHIBITOR_FLAG_SUSPEND (allows display dim/off while blocking suspend)
            match sconn.call_method(
                Some("org.gnome.SessionManager"),
                "/org/gnome/SessionManager",
                Some("org.gnome.SessionManager"),
                "Inhibit",
                &("agentleman", 0u32, why, 4u32),
            ) {
                Ok(reply) => {
                    if let Ok(cookie) = reply.body().deserialize::<u32>() {
                        gnome_cookie = Some(cookie);
                        summary.push("GNOME SessionManager (suspend)".to_string());
                    }
                }
                Err(_) => {
                    // Not running GNOME or session manager unavailable; login1 inhibitor still applies
                }
            }
        }

        let guard = Self {
            cfg,
            why: why.to_string(),
            system_conn: Some(system_conn),
            session_conn,
            _login_inhibit_fd: Some(login_fd),
            gnome_inhibit_cookie: gnome_cookie,
            power_profile_hold: None,
            lid_led_guard: None,
            closed_lid_engaged: false,
            released: false,
        };

        Ok((guard, ActiveProtection { summary, warnings }))
    }

    /// Engages closed-lid protections (power-saver profile hold and ThinkPad lid LED pulse).
    /// Idempotent if already engaged.
    pub fn engage_closed_lid(&mut self) -> ActiveProtection {
        let mut summary = Vec::new();
        let mut warnings = Vec::new();
        if self.released || self.closed_lid_engaged {
            return ActiveProtection { summary, warnings };
        }
        self.closed_lid_engaged = true;

        if self.cfg.power_saver {
            if let Some(ref conn) = self.system_conn {
                match hold_power_saver(conn, &self.why) {
                    Ok(hold) => {
                        self.power_profile_hold = Some(hold);
                        summary.push("power-saver".to_string());
                    }
                    Err(e) => {
                        warnings.push(format!("Could not enable power-saver profile: {e}"));
                    }
                }
            }
        }

        if self.cfg.lid_led != LidLedMode::Off && Path::new(LID_LED_DIR).is_dir() {
            match start_lid_led(self.cfg.lid_led) {
                Ok((led_guard, label, note)) => {
                    self.lid_led_guard = Some(led_guard);
                    summary.push(label);
                    if let Some(w) = note {
                        warnings.push(w);
                    }
                }
                Err(e) => {
                    warnings.push(format!("Could not pulse ThinkPad lid LED: {e}"));
                }
            }
        }

        ActiveProtection { summary, warnings }
    }

    /// Disengages closed-lid protections (restores previous power profile and lid LED).
    /// Idempotent if not currently engaged.
    pub fn disengage_closed_lid(&mut self) {
        if !self.closed_lid_engaged {
            return;
        }
        self.closed_lid_engaged = false;

        if let Some(mut led) = self.lid_led_guard.take() {
            led.stop();
        }

        if let (Some(conn), Some(hold)) =
            (self.system_conn.as_ref(), self.power_profile_hold.take())
        {
            let _ = conn.call_method(
                Some(hold.dest),
                hold.path,
                Some(hold.iface),
                "ReleaseProfile",
                &(hold.cookie,),
            );
        }
    }

    pub fn release(mut self) {
        self.release_inner();
    }

    fn release_inner(&mut self) {
        if self.released {
            return;
        }
        self.disengage_closed_lid();
        self.released = true;

        if let (Some(sconn), Some(cookie)) =
            (self.session_conn.as_ref(), self.gnome_inhibit_cookie.take())
        {
            let _ = sconn.call_method(
                Some("org.gnome.SessionManager"),
                "/org/gnome/SessionManager",
                Some("org.gnome.SessionManager"),
                "Uninhibit",
                &(cookie,),
            );
        }

        // Explicitly close login1 inhibitor FD and D-Bus connections before returning
        self._login_inhibit_fd.take();
        self.session_conn.take();
        self.system_conn.take();
    }
}

impl Drop for WakeGuard {
    fn drop(&mut self) {
        self.release_inner();
    }
}

fn hold_power_saver(conn: &Connection, reason: &str) -> Result<PowerProfileHold, String> {
    let candidates = [
        (
            "org.freedesktop.UPower.PowerProfiles",
            "/org/freedesktop/UPower/PowerProfiles",
            "org.freedesktop.UPower.PowerProfiles",
        ),
        (
            "net.hadess.PowerProfiles",
            "/net/hadess/PowerProfiles",
            "net.hadess.PowerProfiles",
        ),
    ];

    let mut last_err = String::new();
    for (dest, path, iface) in candidates {
        match conn.call_method(
            Some(dest),
            path,
            Some(iface),
            "HoldProfile",
            &("power-saver", reason, "agentleman"),
        ) {
            Ok(reply) => {
                let cookie: u32 = reply
                    .body()
                    .deserialize()
                    .map_err(|e| format!("Failed to read HoldProfile reply: {e}"))?;
                return Ok(PowerProfileHold {
                    dest,
                    path,
                    iface,
                    cookie,
                });
            }
            Err(e) => {
                last_err = e.to_string();
            }
        }
    }

    Err(last_err)
}

enum LedWriter {
    Sysfs(File),
    Logind(Connection),
}

impl LedWriter {
    fn set(&self, value: u32) -> Result<(), String> {
        match self {
            LedWriter::Sysfs(file) => {
                let text = value.to_string();
                file.write_at(text.as_bytes(), 0)
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            }
            LedWriter::Logind(conn) => set_led_brightness_logind(conn, value),
        }
    }
}

fn set_led_brightness_logind(conn: &Connection, value: u32) -> Result<(), String> {
    conn.call_method(
        Some("org.freedesktop.login1"),
        "/org/freedesktop/login1/session/auto",
        Some("org.freedesktop.login1.Session"),
        "SetBrightness",
        &("leds", LID_LED_NAME, value),
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}

fn start_lid_led(mode: LidLedMode) -> Result<(LidLedGuard, String, Option<String>), String> {
    let dir = Path::new(LID_LED_DIR);
    let max_brightness = fs::read_to_string(dir.join("max_brightness"))
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(255);
    let initial_brightness = fs::read_to_string(dir.join("brightness"))
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(max_brightness);

    // Hardware blink via /proc/acpi/ibm/led when Blink is requested and writable (0% CPU)
    if mode == LidLedMode::Blink && fs::write(IBM_LED_PROC, "10 blink\n").is_ok() {
        return Ok((
            LidLedGuard::HardwareBlink {
                initial_on: initial_brightness > 0,
            },
            "lid-led (hw blink)".to_string(),
            None,
        ));
    }

    // Prefer direct sysfs write if permitted (root or udev rule), else rootless logind SetBrightness
    let mut effective_mode = mode;
    let mut note = None;

    let writer = match OpenOptions::new().write(true).open(dir.join("brightness")) {
        Ok(file) => LedWriter::Sysfs(file),
        Err(_) => {
            if mode == LidLedMode::Breathe {
                effective_mode = LidLedMode::Heartbeat;
                note = Some(format!(
                    "lid-led breathe requires direct write access to {LID_LED_DIR}/brightness; using heartbeat instead"
                ));
            }
            let conn = Connection::system()
                .map_err(|e| format!("system D-Bus connection failed: {e}"))?;
            // Verify SetBrightness works in the current session before spawning the thread
            set_led_brightness_logind(&conn, initial_brightness)
                .map_err(|e| format!("logind SetBrightness failed: {e}"))?;
            LedWriter::Logind(conn)
        }
    };

    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);

    let handle = thread::Builder::new()
        .name("lid-led".to_string())
        .spawn(move || {
            run_lid_led_loop(
                writer,
                effective_mode,
                max_brightness,
                initial_brightness,
                stop_bg,
            );
        })
        .map_err(|e| format!("failed to spawn lid-led thread: {e}"))?;

    Ok((
        LidLedGuard::Thread {
            stop,
            handle: Some(handle),
        },
        format!("lid-led ({})", effective_mode.as_str()),
        note,
    ))
}

fn run_lid_led_loop(
    writer: LedWriter,
    mode: LidLedMode,
    max_brightness: u32,
    initial_brightness: u32,
    stop: Arc<AtomicBool>,
) {
    let started = Instant::now();
    let mut current_on: Option<bool> = None;

    let set_state = |on: bool, current: &mut Option<bool>| -> bool {
        if *current == Some(on) {
            return true;
        }
        let val = if on { max_brightness } else { 0 };
        if writer.set(val).is_ok() {
            *current = Some(on);
            true
        } else {
            false
        }
    };

    match mode {
        LidLedMode::Heartbeat => {
            while !stop.load(Ordering::Relaxed) {
                let on = compute_heartbeat_on(started.elapsed());
                if !set_state(on, &mut current_on) {
                    sleep_interruptible(Duration::from_millis(500), &stop);
                    continue;
                }
                sleep_interruptible(Duration::from_millis(30), &stop);
            }
        }
        LidLedMode::Blink => {
            let cycle = Duration::from_millis(2000);
            while !stop.load(Ordering::Relaxed) {
                let on = compute_blink_on(started.elapsed(), cycle);
                if !set_state(on, &mut current_on) {
                    sleep_interruptible(Duration::from_millis(500), &stop);
                    continue;
                }
                sleep_interruptible(Duration::from_millis(50), &stop);
            }
        }
        LidLedMode::Breathe => {
            // Measure actual direct sysfs write speed to pick a flicker-free PWM period
            let cal_start = Instant::now();
            let mut toggles: u32 = 0;
            while cal_start.elapsed() < Duration::from_millis(250) && !stop.load(Ordering::Relaxed)
            {
                let _ = writer.set(if (toggles & 1) == 0 { max_brightness } else { 0 });
                toggles += 1;
            }
            let per_toggle = cal_start.elapsed() / toggles.max(1);
            let pwm_period = (per_toggle * 12).max(Duration::from_millis(10));
            let min_pulse = (per_toggle * 2).max(Duration::from_micros(500));
            let breath_period = Duration::from_millis(2400);

            while !stop.load(Ordering::Relaxed) {
                match compute_breathe_step(started.elapsed(), breath_period, pwm_period, min_pulse)
                {
                    PwmStep::HoldOff(d) => {
                        if !set_state(false, &mut current_on) {
                            sleep_interruptible(Duration::from_millis(500), &stop);
                            continue;
                        }
                        thread::sleep(d);
                    }
                    PwmStep::HoldOn(d) => {
                        if !set_state(true, &mut current_on) {
                            sleep_interruptible(Duration::from_millis(500), &stop);
                            continue;
                        }
                        thread::sleep(d);
                    }
                    PwmStep::Pulse { on, off } => {
                        if !set_state(true, &mut current_on) {
                            sleep_interruptible(Duration::from_millis(500), &stop);
                            continue;
                        }
                        thread::sleep(on);
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        if !set_state(false, &mut current_on) {
                            sleep_interruptible(Duration::from_millis(500), &stop);
                            continue;
                        }
                        thread::sleep(off);
                    }
                }
            }
        }
        LidLedMode::Off => {}
    }

    // Restore original LED brightness before returning
    let _ = writer.set(initial_brightness);
}

fn sleep_interruptible(total: Duration, stop: &AtomicBool) {
    let end = Instant::now() + total;
    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        if now >= end {
            break;
        }
        let step = (end - now).min(Duration::from_millis(40));
        thread::sleep(step);
    }
}

fn read_lid_led_on() -> Option<bool> {
    let raw = fs::read_to_string(Path::new(LID_LED_DIR).join("brightness")).ok()?;
    let val = raw.trim().parse::<u32>().ok()?;
    Some(val > 0)
}

pub fn read_default_net_iface() -> Option<String> {
    let content = fs::read_to_string("/proc/net/route").ok()?;
    parse_proc_net_route_default(&content)
}

fn read_route_iface(host: &str) -> Option<String> {
    if let Ok(out) = Command::new("ip")
        .args(["-o", "route", "get", host])
        .output()
    {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            if let Some(dev) = parse_ip_route_dev(&text) {
                return Some(dev);
            }
        }
    }
    read_default_net_iface()
}

pub fn ping_once(host: &str) -> NetSample {
    let iface = read_route_iface(host);
    let Ok(out) = Command::new("ping")
        .args(["-n", "-c", "1", "-W", "3", host])
        .output()
    else {
        return NetSample {
            ok: false,
            rtt_ms: None,
            iface,
        };
    };

    if out.status.success() {
        let text = String::from_utf8_lossy(&out.stdout);
        NetSample {
            ok: true,
            rtt_ms: parse_ping_rtt_ms(&text),
            iface,
        }
    } else {
        NetSample {
            ok: false,
            rtt_ms: None,
            iface,
        }
    }
}

pub fn read_sensors() -> SensorReading {
    let (temp_c, temp_source) = read_temperature();
    let (battery_pct, battery_status, power_watts) = read_battery();
    let lid_closed = read_lid_closed();
    let (display_on, display_detail) = read_internal_display();
    let power_profile = read_power_profile();
    let lid_led_on = read_lid_led_on();
    let net_iface = read_default_net_iface();

    SensorReading {
        temp_c,
        temp_source,
        battery_pct,
        battery_status,
        power_watts,
        lid_closed,
        display_on,
        display_detail,
        power_profile,
        lid_led_on,
        net_iface,
    }
}

fn read_temperature() -> (Option<f32>, Option<String>) {
    let thermal_dir = Path::new("/sys/class/thermal");
    let Ok(entries) = fs::read_dir(thermal_dir) else {
        return (None, None);
    };

    let mut zones: Vec<(String, f32)> = Vec::new();

    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if !name_str.starts_with("thermal_zone") {
            continue;
        }
        let path = entry.path();
        let Ok(ztype) = fs::read_to_string(path.join("type")) else {
            continue;
        };
        let Ok(temp_raw) = fs::read_to_string(path.join("temp")) else {
            continue;
        };
        let ztype = ztype.trim().to_string();
        let Ok(millic) = temp_raw.trim().parse::<i64>() else {
            continue;
        };
        if millic <= 0 || millic > 150_000 {
            continue;
        }
        zones.push((ztype, millic as f32 / 1000.0));
    }

    // Priority order for CPU / package sensors
    let preferred = [
        "x86_pkg_temp",
        "TCPU",
        "coretemp",
        "k10temp",
        "zenpower",
        "cpu-thermal",
        "acpitz",
    ];

    for want in preferred {
        if let Some((ztype, temp)) = zones.iter().find(|(t, _)| t.eq_ignore_ascii_case(want)) {
            return (Some(*temp), Some(ztype.clone()));
        }
    }

    // Fallback: hottest valid thermal zone (ignoring dummy INT3400 Thermal)
    zones
        .into_iter()
        .filter(|(t, _)| !t.eq_ignore_ascii_case("INT3400 Thermal"))
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(t, v)| (Some(v), Some(t)))
        .unwrap_or((None, None))
}

fn read_battery() -> (Option<u8>, Option<String>, Option<f32>) {
    let ps_dir = Path::new("/sys/class/power_supply");
    let Ok(entries) = fs::read_dir(ps_dir) else {
        return (None, None, None);
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let is_battery = fs::read_to_string(path.join("type"))
            .map(|s| s.trim().eq_ignore_ascii_case("battery"))
            .unwrap_or(false);
        if !is_battery {
            continue;
        }
        let pct = fs::read_to_string(path.join("capacity"))
            .ok()
            .and_then(|s| s.trim().parse::<u8>().ok());
        let status = fs::read_to_string(path.join("status"))
            .ok()
            .map(|s| s.trim().to_string());
        let power_watts = fs::read_to_string(path.join("power_now"))
            .ok()
            .and_then(|s| s.trim().parse::<f64>().ok())
            .map(|uw| (uw.abs() / 1_000_000.0) as f32)
            .or_else(|| {
                let ua = fs::read_to_string(path.join("current_now"))
                    .ok()?
                    .trim()
                    .parse::<f64>()
                    .ok()?;
                let uv = fs::read_to_string(path.join("voltage_now"))
                    .ok()?
                    .trim()
                    .parse::<f64>()
                    .ok()?;
                Some(((ua.abs() * uv.abs()) / 1_000_000_000_000.0) as f32)
            });
        if pct.is_some() || status.is_some() {
            return (pct, status, power_watts);
        }
    }

    (None, None, None)
}

pub fn read_internal_display() -> (Option<bool>, Option<String>) {
    let mut drm_on: Option<bool> = None;
    let mut details = Vec::new();

    if let Ok(entries) = fs::read_dir("/sys/class/drm") {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            // Internal laptop panel connectors: eDP-* or LVDS-* or DSI-*
            if !(name_str.contains("-eDP-")
                || name_str.contains("-LVDS-")
                || name_str.contains("-DSI-"))
            {
                continue;
            }
            let path = entry.path();
            let dpms = fs::read_to_string(path.join("dpms"))
                .ok()
                .map(|s| s.trim().to_string());
            let enabled = fs::read_to_string(path.join("enabled"))
                .ok()
                .map(|s| s.trim().to_string());

            let dpms_on = dpms.as_deref().map(|s| s.eq_ignore_ascii_case("on"));
            let enabled_on = enabled
                .as_deref()
                .map(|s| s.eq_ignore_ascii_case("enabled"));

            if dpms_on.is_some() || enabled_on.is_some() {
                let is_on = dpms_on.unwrap_or(true) && enabled_on.unwrap_or(true);
                drm_on = Some(is_on);
                if let Some(d) = dpms {
                    details.push(format!("dpms={d}"));
                }
                if let Some(e) = enabled {
                    details.push(format!("panel={e}"));
                }
                break;
            }
        }
    }

    let mut bl_on: Option<bool> = None;
    if let Ok(entries) = fs::read_dir("/sys/class/backlight") {
        if let Some(entry) = entries.flatten().next() {
            let path = entry.path();
            let actual = fs::read_to_string(path.join("actual_brightness"))
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok());
            let max = fs::read_to_string(path.join("max_brightness"))
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok());
            let bl_power = fs::read_to_string(path.join("bl_power"))
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok());

            if actual.is_some() || bl_power.is_some() {
                let powered = bl_power.map(|p| p == 0).unwrap_or(true);
                let lit = actual.map(|b| b > 0).unwrap_or(true);
                bl_on = Some(powered && lit);
                if let (Some(a), Some(m)) = (actual, max) {
                    let pct = if m > 0 { (a * 100) / m } else { 0 };
                    details.push(format!("backlight={pct}%"));
                } else if let Some(a) = actual {
                    details.push(format!("backlight={a}"));
                }
                if let Some(p) = bl_power {
                    if p != 0 {
                        details.push(format!("bl_power={p}"));
                    }
                }
            }
        }
    }

    let is_on = match (drm_on, bl_on) {
        (Some(d), Some(b)) => Some(d && b),
        (Some(d), None) => Some(d),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };

    let detail = if details.is_empty() {
        None
    } else {
        Some(details.join(", "))
    };

    (is_on, detail)
}

pub fn read_lid_closed() -> Option<bool> {
    // Fast path: /proc/acpi/button/lid/*/state
    if let Ok(entries) = fs::read_dir("/proc/acpi/button/lid") {
        for entry in entries.flatten() {
            if let Ok(content) = fs::read_to_string(entry.path().join("state")) {
                let lower = content.to_ascii_lowercase();
                if lower.contains("closed") {
                    return Some(true);
                } else if lower.contains("open") {
                    return Some(false);
                }
            }
        }
    }

    // Fallback: UPower D-Bus property LidIsClosed
    let conn = Connection::system().ok()?;
    let reply = conn
        .call_method(
            Some("org.freedesktop.UPower"),
            "/org/freedesktop/UPower",
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.freedesktop.UPower", "LidIsClosed"),
        )
        .ok()?;
    let val: OwnedValue = reply.body().deserialize().ok()?;
    bool::try_from(val).ok()
}

fn read_power_profile() -> Option<String> {
    let conn = Connection::system().ok()?;
    let candidates = [
        (
            "org.freedesktop.UPower.PowerProfiles",
            "/org/freedesktop/UPower/PowerProfiles",
            "org.freedesktop.UPower.PowerProfiles",
        ),
        (
            "net.hadess.PowerProfiles",
            "/net/hadess/PowerProfiles",
            "net.hadess.PowerProfiles",
        ),
    ];

    for (dest, path, iface) in candidates {
        if let Ok(reply) = conn.call_method(
            Some(dest),
            path,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &(iface, "ActiveProfile"),
        ) {
            if let Ok(val) = reply.body().deserialize::<OwnedValue>() {
                if let Ok(profile) = String::try_from(val) {
                    return Some(profile);
                }
            }
        }
    }
    None
}

pub fn lock_screen() -> Result<(), String> {
    if let Ok(sconn) = Connection::session() {
        if sconn
            .call_method(
                Some("org.gnome.ScreenSaver"),
                "/org/gnome/ScreenSaver",
                Some("org.gnome.ScreenSaver"),
                "Lock",
                &(),
            )
            .is_ok()
        {
            return Ok(());
        }
    }

    // Fallback: loginctl lock-session
    let status = Command::new("loginctl")
        .arg("lock-session")
        .status()
        .map_err(|e| format!("loginctl lock-session failed: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("loginctl lock-session exited with: {status}"))
    }
}

fn is_screen_locked() -> bool {
    let Ok(sconn) = Connection::session() else {
        return false;
    };
    let Ok(reply) = sconn.call_method(
        Some("org.gnome.ScreenSaver"),
        "/org/gnome/ScreenSaver",
        Some("org.gnome.ScreenSaver"),
        "GetActive",
        &(),
    ) else {
        return false;
    };
    reply.body().deserialize::<bool>().unwrap_or(false)
}

#[repr(C)]
struct InputId {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
}

#[repr(C)]
struct UinputSetup {
    id: InputId,
    name: [u8; 80],
    ff_effects_max: u32,
}

#[repr(C)]
struct InputEvent {
    time: libc::timeval,
    type_: u16,
    code: u16,
    value: i32,
}

/// Dismisses GNOME's lock-screen clock curtain when the lid opens so the password
/// and fingerprint prompt are immediately active without an extra keypress.
/// Uses a temporary `/dev/uinput` keyboard to tap `KEY_LEFTCTRL` only while
/// `org.gnome.ScreenSaver.GetActive` is true. Silently skipped if `/dev/uinput`
/// is not writable.
pub fn wake_unlock_prompt() -> Result<(), String> {
    if !is_screen_locked() {
        return Ok(());
    }

    let mut file = match OpenOptions::new().write(true).open("/dev/uinput") {
        Ok(f) => f,
        Err(_) => return Ok(()),
    };

    const UI_SET_EVBIT: libc::Ioctl = 0x4004_5564_u32 as libc::Ioctl;
    const UI_SET_KEYBIT: libc::Ioctl = 0x4004_5565_u32 as libc::Ioctl;
    const UI_DEV_SETUP: libc::Ioctl = 0x405c_5503_u32 as libc::Ioctl;
    const UI_DEV_CREATE: libc::Ioctl = 0x0000_5501_u32 as libc::Ioctl;
    const UI_DEV_DESTROY: libc::Ioctl = 0x0000_5502_u32 as libc::Ioctl;

    const EV_SYN: u16 = 0;
    const EV_KEY: u16 = 1;
    const SYN_REPORT: u16 = 0;
    const KEY_LEFTCTRL: u16 = 29;

    let fd = file.as_raw_fd();

    let mut name = [0u8; 80];
    let label = b"agentleman-wake";
    name[..label.len()].copy_from_slice(label);
    let setup = UinputSetup {
        id: InputId {
            bustype: 0x03, // BUS_USB
            vendor: 0x1234,
            product: 0x5678,
            version: 1,
        },
        name,
        ff_effects_max: 0,
    };

    unsafe {
        if libc::ioctl(fd, UI_SET_EVBIT, EV_KEY as libc::c_int) < 0 {
            return Err("uinput UI_SET_EVBIT failed".to_string());
        }
        if libc::ioctl(fd, UI_SET_KEYBIT, KEY_LEFTCTRL as libc::c_int) < 0 {
            return Err("uinput UI_SET_KEYBIT failed".to_string());
        }
        if libc::ioctl(fd, UI_DEV_SETUP, &setup as *const UinputSetup) < 0 {
            return Err("uinput UI_DEV_SETUP failed".to_string());
        }
        if libc::ioctl(fd, UI_DEV_CREATE) < 0 {
            return Err("uinput UI_DEV_CREATE failed".to_string());
        }
    }

    let send_ev = |f: &mut File, type_: u16, code: u16, value: i32| {
        let ev = InputEvent {
            time: libc::timeval {
                tv_sec: 0,
                tv_usec: 0,
            },
            type_,
            code,
            value,
        };
        let bytes = unsafe {
            std::slice::from_raw_parts(
                (&ev as *const InputEvent) as *const u8,
                std::mem::size_of::<InputEvent>(),
            )
        };
        let _ = f.write_all(bytes);
    };

    let tap_ctrl = |f: &mut File| {
        send_ev(f, EV_KEY, KEY_LEFTCTRL, 1);
        send_ev(f, EV_SYN, SYN_REPORT, 0);
        thread::sleep(Duration::from_millis(20));
        send_ev(f, EV_KEY, KEY_LEFTCTRL, 0);
        send_ev(f, EV_SYN, SYN_REPORT, 0);
    };

    // Wait briefly for libinput/Mutter to register the virtual device and the panel to wake up
    let wait_start = Instant::now();
    thread::sleep(Duration::from_millis(200));
    while wait_start.elapsed() < Duration::from_millis(900) {
        if read_internal_display().0 == Some(true) {
            thread::sleep(Duration::from_millis(120));
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }

    // Tap 1: wake lightbox / lift clock curtain; Tap 2: lift curtain if tap 1 only woke lightbox.
    // GNOME ignores KEY_LEFTCTRL when the unlock prompt is already open.
    if is_screen_locked() {
        tap_ctrl(&mut file);
        thread::sleep(Duration::from_millis(250));
        if is_screen_locked() {
            tap_ctrl(&mut file);
        }
    }

    thread::sleep(Duration::from_millis(40));
    unsafe {
        let _ = libc::ioctl(fd, UI_DEV_DESTROY);
    }

    Ok(())
}

pub fn suspend_system() -> Result<(), String> {
    let conn =
        Connection::system().map_err(|e| format!("Failed to connect to system D-Bus: {e}"))?;
    conn.call_method(
        Some("org.freedesktop.login1"),
        "/org/freedesktop/login1",
        Some("org.freedesktop.login1.Manager"),
        "Suspend",
        &(false,),
    )
    .map_err(|e| format!("systemd-logind Suspend failed: {e}"))?;
    Ok(())
}

pub fn notify(summary: &str, body: &str, critical: bool) {
    let Ok(sconn) = Connection::session() else {
        return;
    };
    let mut hints: HashMap<&str, Value<'_>> = HashMap::new();
    let urgency: u8 = if critical { 2 } else { 1 };
    hints.insert("urgency", Value::U8(urgency));
    let actions: Vec<&str> = Vec::new();
    let _ = sconn.call_method(
        Some("org.freedesktop.Notifications"),
        "/org/freedesktop/Notifications",
        Some("org.freedesktop.Notifications"),
        "Notify",
        &(
            "agentleman",
            0u32,
            "computer",
            summary,
            body,
            actions,
            hints,
            -1i32,
        ),
    );
}
