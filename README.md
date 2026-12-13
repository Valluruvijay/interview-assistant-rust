# Interview Assistant — Native Rust & Tauri v2 Edition

A high-performance, native desktop build of Interview Assistant written in **Rust (Tauri v2)** + lightweight native WebView UI (`WebView2` on Windows, `WKWebView` on macOS), engineered for ultra-low latency, near-zero idle memory overhead, and stall-free execution during long technical interviews.

## Installable Download Links (Windows & macOS — All Versions)

Download ready-to-install packages from **GitHub Releases**:

- **All Releases / Latest Installers**: https://github.com/Valluruvijay/interview-assistant-rust/releases/latest
- *(Note: Because this repository is private, sign in to GitHub as `Valluruvijay` or an invited collaborator to access the release download links.)*

| OS & Version Coverage | Installer File | Notes |
| --- | --- | --- |
| **Windows 11, 10, 8.1, 8, 7 SP1 (64-bit x64)** | `*_x64-setup.exe` or `*_x64_en-US.msi` | Supports per-user (no admin) & system install; includes embedded WebView2 bootstrapper for Windows 7/8/10 |
| **Windows 11 ARM64 (Snapdragon / Surface ARM)** | `*_arm64-setup.exe` or `*_arm64_en-US.msi` | Native ARM64 binary & installer |
| **macOS 10.15 Catalina -> macOS 15+ Sequoia (Apple Silicon M1/M2/M3/M4 & Intel)** | `*_universal.dmg` | Single Universal binary supporting both Apple Silicon & Intel Macs |

### macOS First-Launch Tips
1. Open the downloaded `.dmg` and drag **AMD Audio Service** (Interview Copilot) into **Applications**.
2. On first launch, if macOS Gatekeeper asks about an unidentified developer, **Right-click (or Control-click) the app -> Open -> Open**.
3. Grant **Microphone** and **Screen Recording** access under **System Settings -> Privacy & Security** when prompted.
4. *(Optional for speaker-only capture on macOS)*: Install free **BlackHole 2ch** so Real Interview mode captures meeting audio directly without picking up room noise; otherwise Interview Copilot automatically falls back to your Mac mic cleanly.

## Architecture

- **Core Runtime (`src-tauri/src/`)**:
  - `win32_stealth.rs`: Screen-share exclusion on **Windows 10/11 (`WDA_EXCLUDEFROMCAPTURE`)**, **Windows 7/8/older 10 (`WDA_MONITOR`)**, and **macOS (`NSWindow.setSharingType(.none)`)**; focus-steal protection; click-through; keep-awake (`SetThreadExecutionState` / `caffeinate`); and native screen capture (`BitBlt` / `screencapture`).
  - `audio_stt.rs`: Dedicated native `cpal` audio capture thread (WASAPI loopback on Windows, CoreAudio/virtual loopback on macOS), lock-free atomic dBFS VU metering, linear 16kHz mono PCM resampling, and streaming `tokio-tungstenite` WebSocket clients for **Gemini Transcribe Live 1 / 3.5 / 3.8** (with `sessionResumption` + `goAway` handling) and **Deepgram Nova-3**.
  - `ai_stream.rs`: Native `reqwest` SSE streaming orchestrator + Hybrid Enterprise RAG (`rag_engine.rs` + multi-format `docs_parser.rs`) across all 7 AI providers (**ChatGPT GPT-6 Luna**, **Google Gemini 4 Hydrogen / 3.5**, **DeepSeek**, **Sarvam AI**, **Cerebras**, and **Groq**).
  - `mobile_mirror.rs`: Embedded **Axum** HTTP + WebSocket LAN server with SVG QR pairing and remote controls.
  - `storage.rs`, `export.rs`: Persistent atomic JSON storage (`settings.json`, `sessions.json`, `knowledge_base.json`), Chrome/Edge PDF + HTML + TXT exports.
- **UI (`ui/`)**: Clean 3-tab WebView frontend (`control.html`, `overlay.html`, `mobile.html`, `markdownRenderer.js`) with Dark, Midnight, and high-contrast Light themes.

## Local Build & Verification

1. Double-click `START.bat` on Windows to build and run the desktop binary directly.
2. Double-click `BUILD_INSTALLER.bat` to package local Windows `.exe` / `.msi` installers.
3. Run **`VERIFY_ALL.bat`** after any code change to run `cargo test`, `cargo build --release`, and live Win32 stealth probe.
4. Run **`SYNC_GITHUB.bat`** to commit & push changes to `Valluruvijay/interview-assistant-rust`.
5. Push a version tag (`git tag v2.0.1 && git push origin v2.0.1`) or click **Actions -> Build & Publish Windows + macOS Installers -> Run workflow** on GitHub to publish updated `.dmg`, `.exe`, and `.msi` download links.
