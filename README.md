# agentleman

**A gentleman carries his laptop closed.**

![A gentleman carrying a closed Lenovo ThinkPad X1 Carbon past developers balancing open laptops](assets/agentleman.svg)

`agentleman` is a lightweight Rust CLI that keeps your laptop awake with the lid closed so your background AI agents, builds, and long-running tasks can finish while you walk to a meeting or commute, protected by automatic screen locking, power-saver throttling, and thermal/battery safety guards.

## Features

While the lid is **open**, `agentleman` stays quietly armed (only holding sleep/lid inhibitors) so your laptop runs at full performance and never suspends unexpectedly in front of you. The moment you **close the lid**, it engages closed-lid mode, and restores everything cleanly when you reopen it:

- **Linux (systemd / GNOME):**
  - Inhibits lid-switch suspend, sleep, and idle suspend (`systemd-logind` + `GNOME SessionManager`) without root privileges.
  - Locks the screen automatically the moment the lid closes (`org.gnome.ScreenSaver.Lock` with `loginctl lock-session` fallback), and dismisses the GNOME lock-screen clock curtain when the lid reopens so the password and fingerprint prompt are immediately ready (via `/dev/uinput` when writable).
  - Holds the `power-saver` profile (`UPower.PowerProfiles.HoldProfile`) while the lid is closed to reduce backpack heat, and restores the previous profile immediately when the lid opens or on exit.
  - **Closed-lid radio & peripheral power saving:** automatically powers off Bluetooth (only when no device is connected, so headphones stay connected), turns off the keyboard backlight (`UPower.KbdBacklight`), and disables idle Wi-Fi scanning when traffic is already routed over WWAN or Ethernet (`NetworkManager`), restoring every setting when the lid reopens.
  - **ThinkPad lid LED pulse:** pulses the red ThinkPad lid logo dot (`tpacpi::lid_logo_dot`) in a calm heartbeat while the lid is closed without root (via `systemd-logind` `SetBrightness`) and restores it when the lid opens or on exit. Also supports `blink` (EC hardware blink when writable) and `breathe` (smooth software PWM when sysfs is directly writable via a udev rule). Silently skipped on non-ThinkPad hardware.
  - **ThinkPad dual-color USB-C side LED:** when `acpi_call` (`/proc/acpi/call`) is writable (or passwordless `sudo -n blinkpad` is configured), pulses the side LED in exact lockstep with the lid heartbeat in **white** (`EC LED 2`) while healthy and switches to **orange** (`EC LED 1`) if network pings fail, CPU overheats, or battery gets low (`--side-led auto|white|orange|off`).
  - **Closed-lid network instrumentation:** pings a target host (default `1.1.1.1` every `30s`) while the lid is closed, tracks RTT (min/avg/max), packet loss, longest outage streak, and outgoing interface handoffs (e.g. `wlp0s20f3 -> wwan0`), and prints a clean divider-separated summary with battery/watts/peak-temp stats when the lid reopens.
  - **Audible feedback & media fade-out:** when you close the lid, smoothly fades out and pauses any playing MPRIS media (Spotify, browsers, etc., leaving it paused when you reopen the lid), then plays a quiet warm rising-fifth chime (`C5 -> G5`) even if muted (restoring your exact volume/mute state afterward). Also plays a gentle descending chime before normal suspend and three alert beeps before thermal/battery safety suspend (disable with `--no-beep` / `--no-pause-media`).
  - **Thermal guard:** releases inhibitors, plays audible warning beeps, and suspends the laptop if CPU temperature stays at or above the threshold while the lid is closed (default `85 °C` for `15s`).
  - **Battery guard:** releases inhibitors, plays audible warning beeps, and suspends if the battery discharges to or below the threshold while the lid is closed (default `5%`).
  - **Command wrapper:** `agentleman -- <command>` stays awake until the command exits; if the lid is still closed when it finishes, it plays two gentle beeps and suspends automatically.
  - **Interactive verification:** `agentleman --test` lets you close and reopen your lid and prints a full report (awake time, clock drift, screen lock, internal display panel off state, wattage delta, CPU temperature, and battery delta).
- **macOS:** compiles from the same codebase using `caffeinate`, `pmset`, and `ioreg`.

## Usage

```bash
agentleman                     # stay awake until Ctrl+C
agentleman --test              # close/open lid test with full telemetry report
agentleman --for 2h            # stay awake for 2 hours, then suspend if lid is closed
agentleman -- claude           # stay awake while an agent or command runs
agentleman --status            # show current sensors (temp, battery, lid, display, profile)
agentleman --help              # show all flags
```

### Options

| Flag | Default | Description |
| --- | --- | --- |
| `--max-temp <C>` | `85.0` | Maximum CPU temperature in Celsius before suspending (`0` disables) |
| `--temp-grace <SEC>` | `15` | Seconds CPU must remain at/above `--max-temp` before suspending |
| `--min-battery <PCT>` | `5` | Minimum battery percentage while discharging before suspending (`0` disables) |
| `--for <DURATION>` | none | Automatic time limit (examples: `30m`, `2h`, `1h30m`) |
| `--no-power-saver` | off | Do not hold the `power-saver` profile |
| `--no-bluetooth-off` | off | Do not turn off idle Bluetooth adapters when the lid closes |
| `--no-kbd-off` | off | Do not turn off the keyboard backlight when the lid closes |
| `--no-wifi-off` | off | Do not disable idle Wi-Fi when the lid closes on WWAN/Ethernet |
| `--no-lock-on-lid` | off | Do not lock the screen automatically when the lid closes |
| `--no-wake-prompt` | off | Do not wake the lock-screen password/fingerprint prompt when the lid opens |
| `--no-suspend` | off | Release inhibitors on exit/trip without calling suspend |
| `--no-beep` | off | Do not play audible sounds (lid-close chime and pre-suspend beeps) |
| `--no-pause-media` | off | Do not fade out and pause playing media (Spotify, browsers, etc.) on lid close |
| `--lid-led <MODE>` | `heartbeat` | ThinkPad lid logo dot LED mode: `heartbeat`, `blink`, `breathe`, or `off` |
| `--side-led <MODE>` | `auto` | ThinkPad USB-C side LED mode while closed: `auto` (white OK / orange alert), `white`, `orange`, or `off` |
| `--ping-host <HOST>` | `1.1.1.1` | Host to ping while the lid is closed to measure network connectivity |
| `--ping-interval <SEC>` | `30` | Seconds between closed-lid pings (`0` disables) |
| `--status` | off | Print current sensor readings and exit |
| `--test` | off | Run interactive lid-close verification test |
| `-q, --quiet` | off | Suppress live status bar |

### Exit codes

- `0`: Stopped normally (`Ctrl+C`, `--for` timeout, or wrapped command exited `0`)
- `2`: Invalid CLI arguments (such as malformed `--for` duration)
- `3`: Thermal guard tripped
- `4`: Battery guard tripped
- `127`: Wrapped command failed to start
- `<code & 0xff>`: Exit code of wrapped command

## Installation

### From source (Rust / Cargo)

```bash
cargo install --git https://github.com/matti/agentleman
```

Or build locally:

```bash
git clone https://github.com/matti/agentleman.git
cd agentleman
cargo build --release
install -Dm755 target/release/agentleman ~/.local/bin/agentleman
```

### Linux via Podman (no host Rust toolchain required)

```bash
podman build -t agentleman-builder .
podman run --rm -v "$PWD:/src:Z" agentleman-builder cargo build --release
install -Dm755 target/release/agentleman ~/.local/bin/agentleman
```

## License

MIT. See [LICENSE](LICENSE).
