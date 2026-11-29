# Hushcast

**An open-source tool that turns your iPhone into wireless speaker for your Windows PC - with no iOS app required.**

---

## About

Hushcast streams everything playing on your PC straight to iPhone over your local Wi-Fi. Just run a single program on Windows, scan the QR code in the app, and open the URL it shows with private, encrypted audio and lock-screen controls.

---

## Key Features

- **No iOS App Needed:** Works directly in iPhone Safari-no App Store downloads, accounts, or sideloading required.
- **Zero-Install Windows App:** Runs from a single portable `hushcast.exe` file without cluttering your PC with extra dependencies.
- **Simple URL:** The pairing screen shows the exact `https://<PC-IP>:<port>/` link and a QR code — no account or app install.
- **Low-Latency Audio:** Streams crisp stereo audio in real time, with adjustable buffer modes so you can prioritize either rock-solid stability or minimal delay.
- **Private & Encrypted:** Keeps your audio locked to your own devices on your local network using end-to-end encryption and a pairing key that never leaves your phone.
- **Lock-Screen & Background Playback:** Keeps playing even when you lock your iPhone or switch apps, complete with Control Center playback controls and quick resume after phone calls.
- **PC-Side Controls:** Change phone volume or mute it, choose a buffer mode, temporarily disconnect phones (they stay paired), and apply codec changes from the desktop app or tray.
- **Automatic Reconnect:** Recovers automatically from brief Wi-Fi drops or Safari refreshes without making you re-scan the QR code.

---

## Screenshots

<img width="529" height="1002" alt="iPhone Screenshot" src="https://github.com/user-attachments/assets/a26301da-bb97-4ca8-b74d-c44442ac7de2" />

---

## Quick Start (Windows + iPhone)

### 1. Run Hushcast
```powershell
.\hushcast.exe
```

### 2. Connecting
1. In the desktop app, open **Settings → Pair new phone**, then scan the QR code with the iPhone Camera app. The QR encodes the PC's LAN URL (for example **`https://192.168.1.42:8443/`**); the same URL is shown so you can type it manually.
2. Enter PIN shown on desktop app
3. Tap **Tap to start** in Safari (required by iOS before audio playback can begin).

Both devices must be on the same Wi-Fi/LAN. If the URL does not load, allow inbound TCP on the chosen port (default `8443`) in Windows Firewall and check that the router does not isolate clients.

---

### Buffer mode

| Mode | Client Buffer Target | Server Send Queue Limit | Notes |
| --- | --- | --- | --- |
| `Auto (default)` | 400 ms -> 60 ms floor | 1000 ms | Grows in one jump on stalls; shrinks slowly on quiet links |
| `Low latency (40 ms)` | Fixed 40 ms | 100 ms | Best on a strong 5 GHz link |
| `Balanced (150 ms)` | Fixed 150 ms | 250 ms | Good Wi-Fi |
| `Smooth (400 ms)` | >= 400 ms | 1000 ms | Grows on stalls, never shrinks below 400 ms |

---

### PC Controls
- **Volume & mute** (Home or tray): adjusts every connected phone and is applied to new connections.
- **Buffer mode** (Home or tray): one click applies to connected phones immediately and becomes the mode used by new phones.
- **Codec** (Home): one click applies the preferred codec; connected phones reconnect if needed.
- **Disconnect / Disconnect all** (Settings → Phones): drops phones temporarily while keeping them paired. Reconnects are refused for the **Disconnect hold (s)** configured in Settings.

---

### Live Stats
- **Latency (`NNN ms`)**: Estimated end-to-end latency = half the smoothed WebSocket ping/pong RTT + current buffer target + ~26 ms Opus frame/decode overhead + `AudioContext` `outputLatency` (or `baseLatency`) + server `--capture-buffer-ms`.
  - *Note*: This is an estimate. When **Background mode** is enabled, the hidden `<audio>` element used for iOS background playback may add extra OS/media-pipeline latency that the browser cannot report.
- **Buffer (`NN ms`)**: Current audio buffered in the AudioWorklet ring buffer.
- **Drop (`0` or `N (Xs)`)**: Underrun count since playback started (and seconds since the last underrun), reset on Stop/Start.

---

## Performance Notes
The audio path is built to run at a steady 50 frames/sec with no per-frame allocations after warmup:

- **Shared capture buffers.** WASAPI loopback writes into a small reusable buffer pool. The audio callback never allocates in the steady state and uses `try_lock`, so it never blocks on the pool.
- **Single-pass resampling.** 48 kHz devices go straight to interleaved output; other rates use preallocated `rubato` buffers and in-place conversion.
- **Reused encode/crypto buffers.** Opus/PCM encoding and AES-256-GCM sealing reuse their scratch buffers, and the AES cipher is created once per session (rebuilt only on rekey) instead of per frame.
- **One packet per frame per codec.** Each encrypted wire packet is a single shared `Bytes` handed to every subscriber, so extra phones using the same codec do not duplicate encode/encrypt work.
- **Cheap UI snapshots.** The UI receives a 10 Hz `Arc` snapshot with `Arc` device lists; audio device enumeration happens only at startup, when the device menu opens, or after switching devices.
- **Bounded memory.** The rolling log keeps the last 10 minutes (hard-capped at 20,000 lines), and capture buffers are pooled rather than accumulated.

---

## Windows Firewall
Allow inbound TCP on your chosen port (default `8443`) on the **Private** network profile:
```powershell
New-NetFirewallRule -DisplayName "Hushcast HTTPS/WSS" -Direction Inbound -LocalPort 8443 -Protocol TCP -Action Allow -Profile Private
```
If Windows classifies your network as **Public**, either switch it to Private or use `-Profile Any` on the rule. Both devices must be on the same LAN.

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
