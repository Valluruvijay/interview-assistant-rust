# Engineering & Verification Protocol (`Interview-Assistant-Rust`)

1. Before editing any code, list every subsystem affected across UI IPC (`control.html`, `overlay.html`, `mobile.html`), Audio/STT (`audio_stt.rs`), AI Orchestration (`ai_stream.rs`), Docs/Storage/Export (`docs_parser.rs`, `storage.rs`, `export.rs`), Mobile Mirror (`mobile_mirror.rs`), and Win32 Stealth (`win32_stealth.rs`, `lib.rs`).
2. Never remove or rename a `#[tauri::command]`, UI `invoke()` arg key, `emit()`/`listen()` event, or Mobile WebSocket action without updating both ends and passing `contract_ui_commands_args_events_and_mobile_actions_match_rust`.
3. Never introduce blocking I/O or sleep delays on UI/audio hot paths; keep dispatch lag tests green (`feature_stt_instant_dispatch_no_lag_and_clean_header`).
4. Before reporting ANY feature or fix done, execute `.\VERIFY_ALL.bat` from the repository root and confirm **ALL checks pass (0 failed, 0 skipped)** including the release build and live Win32 stealth probe.
5. After `VERIFY_ALL.bat` passes, run `.\SYNC_GITHUB.bat` to keep the private GitHub remote (`Valluruvijay/interview-assistant-rust`) continuously synced without committing build caches or API keys.
