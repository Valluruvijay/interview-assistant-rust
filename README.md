# Interview Assistant — Native Rust & Tauri v2 Edition

A high-performance, native Windows desktop build of Interview Assistant written in **Rust (Tauri v2)** + lightweight **WebView2 UI**, engineered for ultra-low latency, near-zero idle memory overhead, and stall-free execution during long technical interviews.

## Architecture

- **Core Runtime (`src-tauri/src/`)**:
  - `win32_stealth.rs`: Direct Win32 `WDA_EXCLUDEFROMCAPTURE` screen-share exclusion on both Control and Overlay windows, `WS_EX_NOACTIVATE` Anti-Tab-Switch Shield, `WS_EX_LAYERED` / `WS_EX_TRANSPARENT` click-through stealth, and cursor-monitor JPEG BitBlt screen capture.
  - `audio_stt.rs`: Dedicated native **WASAPI (`cpal`)** dual capture thread (microphone + system desktop loopback without video capture overhead), lock-free atomic dBFS VU metering, linear 16kHz mono PCM resampling, and native `tokio-tungstenite` streaming WebSocket clients for **Gemini Transcribe Live 1 / 3.5 / 3.8** and **Deepgram Nova-3**.
  - `ai_stream.rs`: Native `reqwest` SSE streaming orchestrator for **OpenAI ChatGPT (GPT-6 Luna / Responses & Fast Service Tier)**, **Google Gemini / Gemini 2 (Gemini 4 Hydrogen)**, **DeepSeek (V4.1 Flash / Reasoner + `/tools/search` & `/tools/fetch`)**, **Sarvam AI**, **Cerebras**, and **Groq**, plus automatic multi-part Vision OCR fallback.
  - `mobile_mirror.rs`: Embedded **Axum** HTTP + WebSocket LAN server with SVG QR pairing, adapter selection, token regeneration, rate limiting, staged screenshot capture, and remote scroll/prompt controls.
  - `docs_parser.rs`, `storage.rs`, `export.rs`: In-memory PDF (`pdf-extract`), DOCX (`zip` + `quick-xml`), and TXT/code RAG chunking; atomic JSON persistence under `%APPDATA%\interview-assistant-rust`; TXT, HTML, and headless Edge PDF session exports.
- **UI (`ui/`)**: Zero-bundler WebView2 frontend (`control.html`, `overlay.html`, `mobile.html`, `markdownRenderer.js`) with Dark, Midnight, and high-contrast Light themes.

## Quick Start

1. Double-click `START.bat` (builds `src-tauri\target\release\interview-assistant-rust.exe` on first run and launches the app).
2. Or run from terminal inside `src-tauri`:
   ```powershell
   cargo build --release
   .\target\release\interview-assistant-rust.exe
   ```
3. Build Windows NSIS installer via Tauri CLI (if installed):
   ```powershell
   cargo tauri build
   ```

## Full-Feature Automated Verification (`VERIFY_ALL.bat`)

Run **`VERIFY_ALL.bat`** after any feature change or bug fix to automatically verify zero regressions and zero lag across the entire app:

```powershell
.\VERIFY_ALL.bat
```

It runs:
1. **`cargo test`** (unit tests + `src-tauri/src/regression_matrix.rs` cross-layer checks validating all UI `invoke()` / `listen()` / Mobile WS contracts, Audio & English STT configs, 0ms auto/pending dispatch, all 7 AI providers & HTTP 400 self-healing, DOCX/RAG parsing, storage/Electron key import, HTML/TXT export escaping, and live Mobile Mirror HTTP + WebSocket roundtrips).
2. **`cargo build --release`** verifying a clean native Windows release binary.
3. **Live Runtime & Win32 Stealth Probe** launching the built executable to confirm `Responding=True`, Control window visible, Overlay window hidden before Start Interview, and `WDA_EXCLUDEFROMCAPTURE` (`0x11`) active.

## Sync with Private GitHub Repository (`SYNC_GITHUB.bat`)

Run **`SYNC_GITHUB.bat`** anytime (and automatically after verified updates) to commit and push source/UI/rule changes to your private GitHub repository (`Valluruvijay/interview-assistant-rust`) while safely ignoring build caches (`src-tauri/target/`) and private runtime keys/sessions:

```powershell
.\SYNC_GITHUB.bat
```

## Keyboard Shortcuts

- `Ctrl+Shift+H` — Ghost Hide / Reveal Overlay
- `Ctrl+Shift+C` — Capture Active Screen & Open Pending Question Popup
- `Alt+S` — Quick Capture Screen & Solve Immediately
- `Alt+A` — Answer Pending Question / Current Speech
- `Alt+X` — Reject Pending Question or Stop Streaming Answer
- `Alt+P` — Mute / Resume Microphone
- `Alt+T` — Toggle Mouse Click-Through
- `Ctrl+Shift+Up/Down/Left/Right` — Nudge Overlay Position
