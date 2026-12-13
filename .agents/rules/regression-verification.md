---
trigger: always_on
---

# Mandatory Full-Feature Impact Analysis & Regression Verification Rule

Whenever ANY feature is developed, modified, refactored, or ANY bug is fixed in `Interview-Assistant-Rust` (or its Electron companion):

1. **Cross-Feature Impact Mapping Before Editing**:
   - Identify every downstream feature touched by the change across the 8 coupled subsystems:
     1. **UI <-> Rust IPC & Events**: `tauri::generate_handler![]`, camelCase invoke params, `.emit()` <-> `listen()` names, and `mobile.html` WebSocket `sendAction` handlers.
     2. **Audio & Real-Time STT**: WASAPI 20ms chunks, `Deepgram nova-3` (`endpointing=150`, `language=en-US`), `Gemini Transcribe Live 1` (`VERBATIM`, `languageCodes: ["en-US"]`, 250ms VAD), zero-lag `Auto: ON` dispatch, live `Auto: OFF` pending banner, and clean header turn strip.
     3. **All 7 AI Providers & HTTP 400 Healing**: `chatgpt` (`gpt-6-luna` / `gpt-5` Responses API + fast tier + omitted temperature), `gemini`, `gemini2` (`thinkingConfig`), `deepseek` (`reasoner` / `chat`), `sarvam`, `cerebras`, `groq` (`qwen` `reasoning_effort: "none"`), Vision multi-part image schema, custom prompt + Company/JD/Resume preservation, and automatic 400 retry stripping.
     4. **Docs, Storage, Migration & Exports**: `DOCX`/`PDF`/TXT RAG parsing, atomic JSON persistence, Company + Day + Time session naming, Electron `%APPDATA%\interviewai-pro\settings.json` key migration, and XSS-safe HTML/TXT exports.
     5. **Mobile Mirror**: LAN HTTP token gate, QR SVG rendering, and bidirectional WebSocket state sync & action routing.
     6. **Win32 Stealth & Capture**: `WDA_EXCLUDEFROMCAPTURE` (`0x11`), `WS_EX_NOACTIVATE` shield, taskbar hiding during interview, and Control-only startup (Overlay hidden until Start Interview).

2. **Expand Tests When Adding Functionality**:
   - Whenever adding a new Tauri command, event, AI provider/model parameter rule, STT config, or mobile WS action, add or update a test assertion inside `src-tauri/src/regression_matrix.rs` covering it.

3. **Mandatory Full Gate Before Reporting Complete**:
   - After final edits, ALWAYS run `VERIFY_ALL.bat` (or `powershell -NoProfile -ExecutionPolicy Bypass -File verify_all.ps1`) in `D:\Interview-Assistant-Rust`.
   - Do NOT declare a task complete if any unit/contract test fails, is skipped, if `cargo build --release` fails, or if the live Win32 stealth probe (`ControlVisible=True`, `OverlayHidden=True`, `DisplayAffinity=0x11`, `Responding=True`) fails.
4. **Maintain Sync with Private GitHub Repo**:
   - After `VERIFY_ALL.bat` passes cleanly, run `.\SYNC_GITHUB.bat` inside `D:\Interview-Assistant-Rust` to keep the private GitHub repository (`Valluruvijay/interview-assistant-rust`) automatically synced (excluding `src-tauri/target/`, logs, and secret runtime data).
