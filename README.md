# Mei's Radio

<p align="center">
  <img src="resources/icon.png" alt="Mei's Radio Logo" width="128" height="128" />
</p>

<p align="center">
  <strong>A modern, audiophile-grade desktop music player blending refined visual elegance with bit-perfect audio precision and ultra-low native Rust resource usage.</strong>
</p>

<p align="center">
  <img src="https://img.shields.io/badge/Platform-Windows%2010%2F11%20(x64)-blue?style=flat-square&logo=windows" alt="Platform" />
  <img src="https://img.shields.io/badge/Tauri-2-FFC131?style=flat-square&logo=tauri" alt="Tauri v2" />
  <img src="https://img.shields.io/badge/Rust-2021-000000?style=flat-square&logo=rust" alt="Rust" />
  <img src="https://img.shields.io/badge/React-19-61DAFB?style=flat-square&logo=react" alt="React" />
  <img src="https://img.shields.io/badge/TypeScript-5.9-3178C6?style=flat-square&logo=typescript" alt="TypeScript" />
  <img src="https://img.shields.io/badge/Audio-BASS%20Native%20FFI-orange?style=flat-square" alt="Audio Engine" />
  <img src="https://img.shields.io/badge/Storage-SQLite%20WAL%20(rusqlite)-003B57?style=flat-square&logo=sqlite" alt="SQLite" />
</p>

---

## Overview

**Mei's Radio** (`meisradio`) is a native desktop media player built on **Tauri v2 + Rust** and **React 19 + WebView2**, engineered for music enthusiasts and audiophiles.

Most modern desktop music players force a compromise:

- **Commercial streaming apps** deliver sleek visuals and synchronized lyrics, but suffer from high memory consumption, limited local library support, and Windows Audio Mixer resampling.
- **Traditional audiophile players** offer bit-perfect playback and low latency, but often have dated user interfaces and minimal streaming integration.

**Mei's Radio** eliminates this divide: it pairs a **refined, responsive dark-mode WebView2 interface** with a **native Rust backend** (`src-tauri/`) featuring Bit-Perfect hardware access (WASAPI Exclusive & ASIO Native DSD via `libloading` FFI), an embedded Axum HTTP streaming & cover-art server, SQLite WAL storage (`rusqlite`), and unified search across local libraries, YouTube Music, SoundCloud, Google Drive, and the Soulseek P2P network.

---

## Key Highlights & Features

### 1. Dual-Engine Audio Pipeline

Mei's Radio provides two independent, high-fidelity playback pipelines:

- **Audiophile Bit-Perfect BASS Engine (via Rust `libloading` FFI):**
  - **WASAPI Exclusive Mode:** Bypasses the Windows Audio Engine mixer entirely (`WASAPIPROC_BASS = -1`) to deliver bit-accurate PCM audio directly to your DAC, with automatic Shared fallback.
  - **ASIO & Native 1-bit DSD:** Direct hardware streaming via ASIO with 4-tier negotiation (Native 1-bit DSD `.dsf`/`.dff` up to DSD512 via `BASS_DSD_RAW` → DoP → PCM → WASAPI fallback).
  - **Direct C-Level Stream Linking:** Audio channels are linked directly at native level (`BASS_ASIO_ChannelEnableBASS`), keeping sample transport off the UI thread.
  - **Gapless Playback:** Seamless track transitions with background preloading and epoch-safe stream cleanup.
  - **CUE Sheet & CD-DA RAW PCM (`.bin`) Support:** Decodes virtual tracks from CUE sheets (UTF-8, UTF-16, Shift-JIS, Windows-1252) with zero disk extraction using in-memory `BASS_StreamCreateFileUser` callbacks and synthetic 44-byte RIFF/WAV headers.
- **Standard Web Audio Engine:**
  - **10-Band Parametric Equalizer:** Real-time biquad filter chain with customizable frequency, gain, and Q-factor.
  - **AutoEQ & Peace EQ Presets:** Built-in headphone correction curves from the AutoEQ project, with import/export support.
  - **Anti-Clipping Protection:** Integrated `DynamicsCompressorNode` to prevent digital distortion when boosting frequencies.
  - **Perceptual Volume Curve:** Quadratic taper curve ($G = x^2$) for smooth, natural volume control.

---

### 2. Hybrid Music Ecosystem (Local + Online + Cloud + P2P)

- **Comprehensive Local Format Support:**
  - Lossless & Hi-Res: FLAC (up to 24-bit/192kHz), WAV, ALAC, AIFF, APE.
  - DSD Native: DSF, DFF (DSD64, DSD128, DSD256, DSD512).
  - Lossy: MP3, M4A/AAC, OGG Vorbis, OPUS, WMA.
  - Disc Images & Sheets: `.cue` sheets, `.bin` raw PCM audio.
- **Online Music Streaming:**
  - **YouTube Music:** Search, home dashboard, up-next radio, and streaming via InnerTube + `yt-dlp.exe`, with WebView2 OAuth login support.
  - **SoundCloud:** Trending charts, genre exploration, and progressive/HLS streaming via SoundCloud API v2 + `ffmpeg.exe`.
- **Music Download Engines:**
  - **Soulseek Lossless P2P:** Native async Rust TCP client (`tokio`) for searching and downloading lossless tracks directly from peers with queue management and slot control.
  - **YouTube & SoundCloud Downloader:** Offline extraction powered by `yt-dlp.exe` and `ffmpeg.exe`.
  - **Google Drive Cloud Sync:** Browse and download music directly from Google Drive (v3 API).

---

### 3. Visual Immersion & Refined User Experience

- **Dynamic 60-30-10 Adaptive Theming:**
  - Automatically samples dominant, secondary, and vibrant accent colors from album art using Rust 3-cluster k-means on 24×24 thumbnails.
- **Personalization Studio:**
  - **3 Accent Color Modes:** Dynamic track-based, background wallpaper-based, or custom user color.
  - **Custom Backgrounds & VFX:** Custom image/video wallpapers with adjustable blur/brightness, plus WebGL 2 particle VFX (`Snow`, `Embers`, `Bubbles`).
  - **Display Modes:** Toggle between **Classic Mode** (icons + labels) and **Sleek Mode** (icon-only with tooltips).
- **Multi-Source Synced Lyrics:**
  - Priority fallback across embedded tags (`USLT`/`SYLT`), companion `.lrc` files, **LRCLIB**, **NetEase Cloud Music**, **Kugou Music**, and **Musixmatch**.
  - SQLite caching for instant subsequent loads and per-track lyric offset adjustment.
  - Full-screen vinyl view with synchronized disc and karaoke highlighting.
- **Mei's Spotlight (`Ctrl + K` / `Cmd + K`):**
  - Fast-action command palette across tracks, artists, albums, playlists, DSP commands, and online sources.
- **Real-Time Visualizations:**
  - 60 FPS Canvas audio spectrum visualizer and WebGL Spectrogram modal (backed by zero-copy binary `tauri::ipc::Response` audio buffer transfers).
- **Mini-Player & Window Utilities:**
  - Frameless custom title bar with Win32 DWM integration, Picture-in-Picture mini-player (`400×120` Always-on-Top), and System Tray integration.

---

## Technical Architecture

```text
                    +---------------------------------------------------+
                    |        WebView2 Frontend (React 19 + TS)          |
                    |  - Zustand Stores & Custom Hooks                  |
                    |  - Virtualized Views (react-virtuoso)             |
                    |  - Tauri Bridge (src/renderer/src/bridge/)        |
                    +-------------------------+-------------------------+
                                              |
                            Tauri v2 IPC (invoke / listen / binary)
                                              |
                    +-------------------------v-------------------------+
                    |           Native Rust Backend (src-tauri/)        |
                    |  - Axum HTTP Server (127.0.0.1:49876)             |
                    |    /local-audio, /cover (SIMD LRU), /image, /play |
                    |  - Parallel Scanner (walkdir + rayon + lofty)     |
                    |  - Native Soulseek TCP, YTM, SoundCloud, Drive    |
                    |  - Win32 DPAPI, Job Objects, Memory Trimming      |
                    +-----------+-------------------------+-------------+
                                |                         |
                        libloading FFI              rusqlite (bundled)
                                |                         |
                    +-----------v-----------+   +---------v-------------+
                    |  BASS Audio C-API     |   |  SQLite3 WAL Database |
                    |  - bass.dll           |   |  - Track Metadata     |
                    |  - basswasapi.dll     |   |  - Theme Palettes     |
                    |  - bassasio.dll       |   |  - Playlists & Stats  |
                    |  - bassdsd/flac/opus  |   |  - Lyrics Cache       |
                    +-----------+-----------+   +-----------------------+
                                |
                   Direct Bitstream to Hardware
                                |
                    +-----------v-----------+
                    | DAC / Audio Endpoints |
                    | (WASAPI Exclusive /   |
                    |  ASIO Native DSD)     |
                    +-----------------------+
```

---

## Tech Stack

| Domain                   | Technology / Library                                                              |
| :----------------------- | :-------------------------------------------------------------------------------- |
| **Desktop Framework**    | Tauri `v2` (`tauri`, `dialog`, `opener`, `global-shortcut`, `updater`, `process`, `single-instance`) |
| **Backend Runtime**      | Rust (2021 edition), `tokio`, `axum`, `tower-http`, `reqwest` (`rustls-tls`)      |
| **Frontend & UI**        | React `19`, TypeScript `5.9`, Tailwind CSS `v4`, Vite `7`, Lucide React, Motion   |
| **Audio Core**           | BASS Audio Library (WASAPI, ASIO, DSD, FLAC, OPUS, ALAC via `libloading`), Web Audio API |
| **Embedded Database**    | SQLite3 WAL (`rusqlite` bundled)                                                  |
| **Metadata & Graphics**  | `lofty`, custom DSF/DFF ID3v2 parser/writer, `walkdir`, `rayon`, `image`, `fast_image_resize` |
| **State & Virtualization**| `zustand`, `react-virtuoso`, `@dnd-kit/core`, `@dnd-kit/sortable`                |
| **Integrations**         | `discord-rich-presence`, `yt-dlp.exe`, `ffmpeg.exe`, Win32 DPAPI (`windows`)      |

---

## Getting Started

### Prerequisites

- **Operating System:** Windows 10 or Windows 11 (64-bit, required for WASAPI Exclusive / ASIO / WebView2 / Win32 APIs).
- **Node.js:** Node.js LTS version 20.x or higher (with `npm`).
- **Rust Toolchain:** Latest stable `rustc` & `cargo` via [rustup](https://rustup.rs/).
- **WebView2 Runtime:** Microsoft Edge WebView2 (pre-installed on Windows 10/11).
- **NSIS (optional, for installer builds):** Required only when building the Windows NSIS installer (`npm run build:win`).
- **External Native Binaries (`resources/bin/`):** Not committed to Git due to binary size/licensing. Place them in `resources/bin/` before running or bundling:
  - `resources/bin/ffmpeg.exe`
  - `resources/bin/yt-dlp.exe`
  - `resources/bin/bass/`: `bass.dll`, `basswasapi.dll`, `bassasio.dll`, `bassdsd.dll`, `bassflac.dll`, `bassopus.dll`, `bassalac.dll`

### Installation

1. **Clone the repository:**

   ```bash
   git clone https://github.com/subzerofroze/meisradio.git
   cd meisradio
   ```

2. **Install Node dependencies:**

   ```bash
   npm install
   ```

3. **Launch in development mode (Vite HMR + Tauri Rust backend):**

   ```bash
   npm run dev
   ```

---

## Available Scripts

| Command             | Description                                                                   |
| :------------------ | :---------------------------------------------------------------------------- |
| `npm run dev`       | Starts the Tauri v2 desktop app in development mode (`tauri dev` + Vite HMR). |
| `npm run dev:web`   | Starts only the Vite frontend dev server (`http://localhost:5173`).           |
| `npm run build`     | Runs frontend typecheck and builds the Vite bundle into `dist-web/`.          |
| `npm run build:win` | Runs typecheck and packages the Windows NSIS installer via `tauri build`.     |
| `npm run typecheck` | Validates TypeScript types (`tsc --noEmit -p tsconfig.web.json`).             |
| `npm test`          | Runs frontend Vitest suite and Rust `cargo test`.                             |
| `npm run lint`      | Lints the frontend codebase with ESLint 9.                                    |
| `npm run format`    | Formats code files with Prettier.                                             |

---

## Keyboard Shortcuts

| Shortcut                           | Action                                         |
| :--------------------------------- | :--------------------------------------------- |
| `Space`                            | Play / Pause                                   |
| `Ctrl + Right Arrow` / `MediaNext` | Next Track                                     |
| `Ctrl + Left Arrow` / `MediaPrev`  | Previous Track                                 |
| `Ctrl + Up Arrow`                  | Increase Volume (+5%)                          |
| `Ctrl + Down Arrow`                | Decrease Volume (-5%)                          |
| `Ctrl + K` / `Cmd + K`             | Open Spotlight Command Palette                 |
| `Ctrl + S`                         | Toggle Shuffle                                 |
| `Ctrl + R`                         | Cycle Repeat Mode (Off / All / One)            |
| `Ctrl + M`                         | Toggle Mute                                    |
| `Ctrl + L`                         | Toggle Fullscreen Lyrics & Vinyl View          |
| `Escape`                           | Close active modal, popup, or full-screen view |

---

## Author & Acknowledgements

- **Developer:** [subzerofroze](https://github.com/subzerofroze)
- **Audio Decoding:** [Un4seen Developments](http://www.un4seen.com/) (BASS Audio Library)
- **Lyrics Providers:** [LRCLIB](https://lrclib.net/), NetEase Cloud Music, Kugou Music, Musixmatch
- **Headphone Profiles:** [AutoEQ](https://github.com/jaakkopasanen/AutoEq) by Jaakko Pasanen
