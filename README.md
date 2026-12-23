# RustPlay — Open-Source AirPlay Screen Mirroring Receiver for Windows

Mirror your iPhone, iPad, or Mac screen and audio to your Windows PC over local Wi-Fi using Apple's built-in AirPlay.

- **No Bonjour or iTunes required** — AirPlay discovery (`mDNS`) is built right in.
- **No ads, no watermarks, no registration or accounts** — 100% open source.
- **Works out of the box** — install `RustPlay-Setup.exe`, open **Screen Mirroring** on your Apple device, and select **RustPlay PC**.
- **100% local network** — no extra iOS/macOS app needed, and nothing leaves your Wi-Fi.

![RustPlay — Open-Source AirPlay Screen Mirroring Receiver for Windows](assets/preview.png)

## Download

- **[Download RustPlay for Windows (`RustPlay-Setup.exe`)](https://github.com/napaDD/rust-air-play/releases/latest/download/RustPlay-Setup.exe)**
- All versions: [GitHub Releases](https://github.com/napaDD/rust-air-play/releases/latest)

Run the installer to install RustPlay, add a Start Menu shortcut, and configure the Windows Firewall rule automatically. Because this is an unsigned open-source app, Windows SmartScreen may show a warning the first time you run it—click **More info → Run anyway** to continue.

## What It Does

- **Wireless Screen & Audio**: Shows your Apple device's screen and plays its sound on Windows in smooth 1080p at 60 fps (with optional 4K mode).
- **App-Only Volume Control**: Built-in slider, mute button, and live audio bar appear at the bottom of the window. Adjusting volume here only changes RustPlay—never your main Windows volume—and stays in sync with your iPhone's side volume buttons.
- **Smooth Fullscreen Viewing**: Clean native window with crisp scaling, one-key fullscreen, and an option to snap the window to your device's exact resolution.
- **Stays Connected on Weak Wi-Fi**: If your signal drops briefly, RustPlay temporarily softens picture sharpness and adds a little audio buffer to avoid disconnects, then switches back to full sharpness once the connection clears up.
- **Automatic Update Check**: Checks GitHub Releases in the background when launched and offers to download, verify (SHA-256), and install new versions automatically.

## Quick Start

1. Download and run [`RustPlay-Setup.exe`](https://github.com/napaDD/rust-air-play/releases/latest/download/RustPlay-Setup.exe) (or see [Building from Source](#building-from-source-windows) below).
2. Connect your Windows PC and Apple device to the **same Wi-Fi/LAN** (make sure the Windows network profile is set to **Private** so AirPlay can be discovered).
3. On your iPhone, iPad, or Mac, open **Control Center → Screen Mirroring** and select **RustPlay PC**.

## Controls

| Input | Action |
| --- | --- |
| Hover bottom edge | Show the volume bar (clickable mute button, draggable slider, live level meter) |
| `MouseWheel` | Adjust volume by `±5%` |
| `Shift + MouseWheel` | Fine-tune volume by `±2%` |
| `ArrowUp` / `+` / `=` | Increase volume by `+5%` |
| `ArrowDown` / `-` | Decrease volume by `-5%` |
| `M` | Toggle mute |
| `V` | Pin / unpin the volume bar |
| `F11` or `Alt+Enter` | Toggle borderless fullscreen |
| `S` | Toggle sharpening (on by default on clean links) |
| `1` | Resize window to `1:1` physical pixels of the incoming stream (clamped to monitor size) |

---

## Technical Details

Pure-Rust AirPlay Screen Mirroring & RAOP Audio Receiver for Windows, built with `winit`, `wgpu`, FFmpeg D3D11VA / OpenH264, and `cpal` WASAPI.

### Architecture & Highlights

- **Low-Latency Screen Mirroring**: Pure-Rust mDNS, RTSP, Pair-Verify, NTP timing, and H.264 mirror TCP receiver supporting 1080p@60, 4K UHD (`--4k`), and custom display geometries.
- **Hardware & Software Video Decoding**: Automatic FFmpeg D3D11VA hardware acceleration with software fallback, plus a zero-setup Cisco OpenH264 build mode (`--no-default-features --features openh264`).
- **GPU YUV-to-RGB Renderer**: Native `wgpu` shader pipeline with toggleable Contrast Adaptive Sharpening (CAS), `1:1` physical pixel sizing, and borderless fullscreen.
- **Unified App-Only Volume Mixer & GPU OSD**: Smooth perceptual DSP volume control (zero OS system volume side effects), live VU level meter, clickable mute & draggable slider in a bottom-center GPU OSD pill, synchronized with iPhone/iPad/Mac AirPlay `SET_PARAMETER` / `GET_PARAMETER` volume updates.
- **Adaptive Wi-Fi Resilience**: Automatic RTCP NACK packet recovery and dynamic audio jitter buffer scaling (`50 -> 100 -> 160 ms`) with graceful GPU scaling (`[Adaptive]` / `[Weak Wi-Fi]` status in window title), restoring `High` quality after 5 clean seconds. For best throughput, connect the PC via Ethernet and the Apple sender to 5 GHz / Wi-Fi 6.
- **Safe Rust Architecture**: `#![forbid(unsafe_code)]` across 5 workspace crates (`airplay-core`, `airplay-fairplay`, `airplay-protocol`, `airplay-ui`, `airplay-app`) and `#![deny(unsafe_code)]` with localized `#[expect(unsafe_code)]` for FFmpeg FFI in `airplay-media`.

| Crate | Purpose | License |
| --- | --- | --- |
| `crates/airplay-core` | Device configuration, decoded frame DTOs, `VolumeControl`, packet types, `MediaSink` trait, and core errors | `MIT` |
| `crates/airplay-fairplay` | Optional pure-Rust FairPlay v3 (`/fp-setup`) handshake and `ekey` unwrapping | `LGPL-3.0-or-later` |
| `crates/airplay-protocol` | Pure-Rust mDNS (`_airplay._tcp` / `_raop._tcp`), RTSP server, Pair-Verify, NTP timing, RAOP RTP/RTCP, and mirror TCP receiver | `MIT` |
| `crates/airplay-media` | FFmpeg (D3D11VA + software) and OpenH264 video decoders, FFmpeg audio decoder (AAC-ELD / AAC-LC / ALAC / PCM), DSP volume mixer, lock-free SPSC `cpal` playback, `TeeMediaSink`, and `H264FileSink` | `MIT` |
| `crates/airplay-ui` | Native `winit` + `wgpu` YUV-to-RGB GPU renderer, CAS sharpening, and unified volume OSD (zero dependency on `airplay-media` or `tokio`) | `MIT` |
| `crates/airplay-app` | CLI and GUI receiver binary (`--headless` capture or native GPU window) | `MIT` |

### Building from Source (Windows)

#### Option A: Full Build (FFmpeg D3D11VA Video + AAC-ELD Audio)

1. **LLVM / `libclang`**: Required by `bindgen` for `ffmpeg-sys-next`. Install LLVM (default path: `C:\Program Files\LLVM\bin`).
2. **FFmpeg dev SDK**: Place shared FFmpeg development binaries (`bin/*.dll`, `include/`, `lib/`) under `third_party/ffmpeg/` (gitignored).
3. **Local Cargo config**: Copy [`.cargo/config.toml.example`](.cargo/config.toml.example) to `.cargo/config.toml` and verify `FFMPEG_DIR` and `LIBCLANG_PATH`.

```powershell
Copy-Item .cargo\config.toml.example .cargo\config.toml
cargo run -p airplay-app
```

#### Option B: Zero-Setup Build (OpenH264 Video-Only, No FFmpeg SDK)

```powershell
cargo run -p airplay-app --no-default-features --features openh264
```

#### Windows Firewall

Ensure your Wi-Fi/LAN network profile is set to **Private** and allow the following inbound ports:

- `UDP 5353` (mDNS discovery)
- `TCP 7000` (RTSP control)
- `TCP 7100` (Mirroring video stream)
- `UDP 7101` (RAOP audio stream)
- `UDP 7010` (NTP timing synchronization)

### Building the Windows Installer

Building `dist\RustPlay-Setup.exe` locally requires [Inno Setup 6](https://jrsoftware.org/isinfo.php) (`winget install JRSoftware.InnoSetup`):

```powershell
.\scripts\build-installer.ps1
```

Pushing a version tag (for example, `git tag v0.1.0 && git push origin v0.1.0`) automatically builds `RustPlay-Setup.exe` and publishes it via [`.github/workflows/release.yml`](.github/workflows/release.yml).

### CLI Usage & Options

```powershell
# Run GUI receiver (default: 1920x1080 @ 60 fps, 100% app volume)
cargo run -p airplay-app

# Enable 4K UHD mode (3840x2160 @ 60 fps) with 75% initial app volume
cargo run -p airplay-app -- --4k --volume 75

# Start muted with low-bandwidth preset
cargo run -p airplay-app -- --quality low --muted

# Custom advertised display geometry
cargo run -p airplay-app -- --width 2560 --height 2560 --fps 60

# Run headless H.264 capture
cargo run -p airplay-app -- --headless --dump-h264 capture.h264

# Run all workspace unit & integration tests
cargo test --workspace
```

<details>
<summary>Full CLI Reference</summary>

| Flag | Default | Description |
| --- | --- | --- |
| `--name <NAME>` | `RustPlay PC` | Advertised device name shown in iOS/macOS Screen Mirroring |
| `--rtsp-port <PORT>` | `7000` | TCP port for the RTSP control server |
| `--mirror-port <PORT>` | `7100` | TCP port for the mirroring video stream |
| `--audio-port <PORT>` | `7101` | UDP port for the RAOP audio stream |
| `--timing-port <PORT>` | `7010` | UDP port for NTP timing synchronization |
| `--quality <PRESET>` | `balanced` | Display preset: `balanced` (`1080p@60`), `4k` (`2160p@60`), or `low` (`720p@30`) |
| `--4k` | `false` | Shorthand to enable 4K UHD (`3840x2160 @ 60`) advertised display resolution |
| `--width <PX>` | Preset | Override advertised display width in pixels |
| `--height <PX>` | Preset | Override advertised display height in pixels |
| `--fps <FPS>` | Preset | Override advertised refresh rate / max FPS |
| `--decoder <BACKEND>` | `auto` | Video decoder backend (`auto` prefers FFmpeg D3D11VA with OpenH264 fallback) |
| `--volume <0..=100>` | `100` | Initial app-only audio volume percentage (`0` to `100`) |
| `--muted` | `false` | Start with app audio muted |
| `--no-audio` | `false` | Disable audio playback output completely |
| `--dump-h264 <PATH>` | `None` (`capture.h264` in `--headless`) | Tee raw Annex-B H.264 video stream to a file |
| `--headless` | `false` | Run without a GUI window (captures H.264 stream to disk until `Ctrl+C`) |
| `--no-update-check` | `false` | Disable automatic update check on startup |
| `--check-updates` | `false` | Force update check on startup (including in debug builds) |
| `--log-level <LEVEL>` | `info` | Log filter level (`error`, `warn`, `info`, `debug`, `trace`) |

</details>

### Licensing

- **Workspace crates** (`airplay-core`, `airplay-protocol`, `airplay-media`, `airplay-ui`, `airplay-app`): [`MIT`](LICENSE).
- **`airplay-fairplay`**: [`LGPL-3.0-or-later`](crates/airplay-fairplay/LICENSE) (see [`crates/airplay-fairplay/PROVENANCE.md`](crates/airplay-fairplay/PROVENANCE.md)). Optional in `airplay-protocol` via the default `fairplay` feature; disable with `--no-default-features` (falls back to `501 Not Implemented` on `/fp-setup`).
- **FFmpeg** (external, excluded from this repo under `third_party/ffmpeg/`): `LGPL v2.1+` or `GPL v2/v3` depending on how your local binaries were built. If redistributing compiled binaries with FFmpeg DLLs, verify `third_party/ffmpeg/LICENSE.txt` and follow the applicable LGPL/GPL obligations.
- **Cisco OpenH264** (optional via `--features openh264`): `BSD-2-Clause`.
