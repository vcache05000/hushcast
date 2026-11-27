# Hushcast

**An open-source tool that turns your iPhone into wireless speaker for your Windows PC - with no iOS app required.**

---

## About

Hushcast streams everything playing on your PC straight to iPhone over your local Wi-Fi. Just run a single program on Windows, scan the QR code in your terminal, and start listening with private, encrypted audio and lock-screen controls.

---

## Key Features

- **No iOS App Needed:** Works directly in iPhone Safari—no App Store downloads, accounts, or sideloading required.
- **Zero-Install Windows App:** Runs from a single portable `hushcast.exe` file without cluttering your PC with extra dependencies.
- **Low-Latency Audio:** Streams crisp stereo audio in real time, with adjustable buffer modes so you can prioritize either rock-solid stability or minimal delay.
- **Private & Encrypted:** Keeps your audio locked to your own devices on your local network using end-to-end encryption and a pairing key that never leaves your phone.
- **Lock-Screen & Background Playback:** Keeps playing even when you lock your iPhone or switch apps, complete with Control Center playback controls and quick resume after phone calls.
- **Automatic Reconnect:** Recovers automatically from brief Wi-Fi drops or Safari refreshes without making you re-scan the QR code.

---

## Quick Start (Windows + iPhone)

### 1. First-Time iPhone Certificate Setup
iOS Safari requires a trusted HTTPS origin for Web Crypto (`crypto.subtle`), AudioWorklet, Media Session, and Wake Lock. Do this once per iPhone:

1. Start Hushcast with `--ca-port 8080` (or AirDrop/transfer `%APPDATA%\hushcast\certs\hushcast-ca.mobileconfig` or `hushcast-ca.crt` to your iPhone):
   ```powershell
   .\hushcast.exe --ca-port 8080
   ```
2. Open `http://<LAN_IP>:8080/` in iPhone Safari, verify the **SHA-256 fingerprint** matches the terminal output, and tap **Install Hushcast CA Profile**.
3. On your iPhone:
   - **Settings > Profile Downloaded** -> install the profile.
   - **Settings > General > About > Certificate Trust Settings** -> enable full trust for **Hushcast Local CA**.
4. Stop Hushcast (`q` + Enter) and start it normally without `--ca-port`.

### 2. Run Hushcast
```powershell
# Start streaming the default output device (Opus, port 8443)
.\hushcast.exe

# List available audio output devices
.\hushcast.exe --list-devices

# Select a specific device
.\hushcast.exe --device "Speakers"
```

### Interactive Terminal Commands
While Hushcast is running, type a key and press Enter:
- `p` — Re-open the 2-minute pairing window and print a new QR code
- `k` — Kick all connected clients, revoke all resume secrets, and rotate keys
- `q` — Quit

---

## Connecting & Controls
1. Start Hushcast on your PC and scan the terminal QR code with the iPhone Camera app.
2. Tap **Tap to start** in Safari (required by iOS before audio playback can begin).
3. Choose a **Buffer Mode** (saved locally; updates both the client jitter buffer and the server's per-client send queue without resetting the codec):

| Mode | Client Buffer Target | Server Send Queue Limit | Notes |
| --- | --- | --- | --- |
| `Auto (default)` | 400 ms -> 60 ms floor | 1000 ms | Grows in one jump on stalls; shrinks slowly on quiet links |
| `Stable (400 ms)` | >= 400 ms | 1000 ms | Grows on stalls, never shrinks below 400 ms |
| `Low (150 ms)` | Fixed 150 ms | 250 ms |  Good Wi-Fi only |
| `Very low (80 ms)` | Fixed 80 ms | 150 ms | Good Wi-Fi only |
| `Minimum (40 ms)` | Fixed 40 ms | 100 ms | Good Wi-Fi only |

### Live Stats
- **Latency (`NNN ms`)**: Estimated end-to-end latency = half the smoothed WebSocket ping/pong RTT + current buffer target + ~26 ms Opus frame/decode overhead + `AudioContext` `outputLatency` (or `baseLatency`) + server `--capture-buffer-ms`.
  - *Note*: This is an estimate. When **Background mode** is enabled, the hidden `<audio>` element used for iOS background playback may add extra OS/media-pipeline latency that the browser cannot report.
- **Buffer (`NN ms`)**: Current audio buffered in the AudioWorklet ring buffer.
- **Drop (`0` or `N (Xs)`)**: Underrun count since playback started (and seconds since the last underrun), reset on Stop/Start.

---

## CLI Options
| Flag | Default | Description |
| --- | --- | --- |
| `--list-devices` | `false` | List audio output devices and exit |
| `-d, --device <NAME_OR_IDX>` | default device | Output device substring or index |
| `-c, --config <PATH>` | `%APPDATA%\hushcast\config.toml` | Path to TOML configuration file |
| `--bind <IP>` | LAN IP | Bind IP address |
| `-p, --port <PORT>` | `8443` | HTTPS/WSS listening port |
| `--ca-port <PORT>` | disabled | HTTP port for iPhone CA certificate setup |
| `--codec <opus\|pcm>` | `opus` | Preferred audio codec |
| `--max-clients <N>` | `1` | Maximum simultaneous connected clients |
| `--grace-minutes <N>` | `10` | Session resume grace period after disconnect |
| `--capture-buffer-ms <MS>` | `30` | Server capture smoothing buffer in ms |
| `--notify` | `false` | Print console notification when a client connects |
| `--simulate-jitter <MS>` | `0` | Dev-only: simulate network jitter |
| `--simulate-loss <PCT>` | `0` | Dev-only: simulate packet drop percentage |
| `--simulate-stall <MS>` | `0` | Dev-only: simulate periodic TCP stall bursts |

---

## Windows Firewall
Allow inbound TCP on your chosen port (default `8443`) on the **Private** network profile:
```powershell
New-NetFirewallRule -DisplayName "Hushcast HTTPS/WSS" -Direction Inbound -LocalPort 8443 -Protocol TCP -Action Allow -Profile Private
```

---

## Building from Source (Windows)
Prerequisites:
- Rust (`stable-x86_64-pc-windows-gnullvm` with `llvm-mingw`, or `msvc` with VS C++ Build Tools)
- CMake (for building `libopus` via `audiopus_sys`)

```powershell
cargo build --release
cargo clippy --all-targets -- -D warnings
cargo test
```

---

## Security & Known Limitations
- **Protected**: Passive Wi-Fi eavesdropping (TLS 1.3 + AES-256-GCM), rogue CA abuse (X.509 Name Constraints + discarded CA key), unauthorized LAN access (`Origin` check + constant-time pairing token / resume secret), and frame replay/tampering (AAD + monotonic counters).
- **Audio Feedback**: Never play the Hushcast stream on a device whose speaker feeds back into the captured Windows playback device.
- **iOS User Gesture**: Safari requires a tap on **Tap to start** (and **Tap to resume** if iOS blocks background auto-resume after a call or Siri interruption).
