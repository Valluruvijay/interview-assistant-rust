# ARCHITECTURE — Talently AI (`interview-assistant-rust`)

> **Purpose of this file:** the single source of truth for how this app works. Read it before
> editing code, adding features, or diagnosing problems (especially RAM usage and "background
> processes"). It was written by auditing every module at `main @ 2930e09` (v2.0.1) — keep it
> updated when the architecture changes so nobody has to re-search the codebase.
>
> **App:** "Talently AI" — a native **Rust (Tauri v2)** desktop build of Interview Assistant.
> Identifier `com.interviewassistant.rust`. Windows 7 SP1 → 11 (x64 + ARM64), macOS 10.15 → 15+ (Universal).

---

## 1. What this app does (60-second version)

A **real-time interview copilot** that runs invisibly beside a video call:

1. **Listens** to the interview — microphone (you) + system audio loopback (the interviewer).
2. **Transcribes live** via streaming WebSocket STT (Gemini Transcribe Live 1/3.5/3.8 or Deepgram Nova-3).
3. **Detects a finished question** using silence detection (default −45 dB for 700 ms), then auto-asks the AI.
4. **Retrieves knowledge** from your uploaded resume/reference docs using a local Hybrid RAG
   (SQLite FTS5 + BM25+ + offline FastEmbed vectors — no cloud embedding calls). Docs also sync
   two-way to a personal **cloud vault** (Google Drive appDataFolder / GitHub private repo).
5. **Streams answers** from 7 AI providers (ChatGPT/Gemini/DeepSeek/Sarvam/Cerebras/Groq) into an
   **overlay window that is excluded from screen capture** (invisible to Zoom/Meet/Teams).
6. **Mirrors to your phone** over LAN (QR pairing, WebSocket remote control).
7. **Records everything** into sessions with delivery analytics (WPM, filler words, pauses) and
   optional camera-based body-language analysis (local ONNX vision models), exportable to PDF/HTML/TXT.
8. **Practice Studio** — mock questions, answer grading, session reports (LLM-generated).

Two windows, driven by one Rust process + separate WebView processes:
`control.html` (setup/history) and `overlay.html` (the stealth answer window). `mobile.html` is
served to phones by an embedded HTTP server.

---

## 2. Bird's-eye view

```mermaid
flowchart TB
    subgraph AUDIO["Capture (audio_stt.rs)"]
        M["Microphone (cpal)"]
        LB["System loopback (WASAPI / CoreAudio)"]
    end
    subgraph CORE["Rust core process (src-tauri)"]
        RES["LinearResampler -> 16 kHz mono, 20 ms chunks"]
        Q["Bounded mpsc channels (96)"]
        STT["STT WebSocket clients (Gemini / Deepgram)"]
        SD["Silence detect (-45 dB / 700 ms) -> question finalize"]
        RAG["rag_engine.rs Hybrid RAG (FTS5 + BM25+ + FastEmbed)"]
        AI["ai_stream.rs AiOrchestrator (7 providers, SSE)"]
        DB[("knowledge_base.db (SQLite + FTS5)")]
        JSON[("settings.json / sessions/<id>.json + index.json (atomic)")]
        MOB["mobile_mirror.rs Axum server :47832"]
        AN["analytics.rs delivery + vision ONNX"]
        ST["win32_stealth.rs capture exclusion / click-through"]
    end
    subgraph UI["WebView processes"]
        CTRL["control.html (setup, history, practice)"]
        OV["overlay.html (always-on-top, stealth, markdown answers)"]
    end
    PHONE["Phone browser (LAN, QR + token)"]

    M --> RES
    LB --> RES
    RES --> Q --> STT --> SD --> RAG
    DB --> RAG
    RAG --> AI
    AI -- "answer-chunk / answer-done events" --> OV
    AI -- "mirrored events" --> MOB
    CTRL <-->|"Tauri command IPC"| CORE
    OV <-->|"events + invoke"| CORE
    PHONE <-- "WebSocket" --> MOB
    MOB -- "scroll / ask / capture actions" --> OV
    ST -.->|"WDA_EXCLUDEFROMCAPTURE"| OV
    AN --> JSON
    AI --> JSON
```

---

## 3. Process & thread model — what is *actually* running

When the app runs, Task Manager shows **several processes, not one**. This is normal and is the
#1 source of "some application is using large RAM" confusion:

| Process / thread | What it is | RAM notes |
|---|---|---|
| `Talently AI` (main Rust) | Tauri core: commands, STT, RAG, orchestrator | Bounded audio queues (~120 KB); grows with RAG corpus + ONNX |
| `msedgewebview2.exe` / `WebKitWebView` (×2+) | **The two UI windows are separate OS processes.** `overlay.html` DOM grows during long sessions | Usually the biggest RAM consumer — see §10/§11 |
| cpal audio callback thread | Real-time mic/loopback capture; never blocks (lock-free atomics for VU meter) | Tiny (640 B chunks) |
| Tokio async runtime | STT WebSocket loops, SSE answer streams, Axum mobile server, timeouts | Grows with concurrent streams |
| `spawn_blocking` ONNX workers | FastEmbed embeddings + UltraFace/PFLD-68 vision inference | Model weights are resident once loaded |
| Rayon pool | Parallel corpus index build + vector scan | Transient spikes |
| OS audio device threads | WASAPI / CoreAudio device callbacks | Owned by cpal |

**Background jobs that spawn (and when):**

| Job | Trigger | Cost |
|---|---|---|
| `prewarm_corpus_cache_async` | App start (if RAG enabled) | Parallel tokenize of all chunks (Rayon) |
| `prewarm_local_embedder_async` | App start / first question | Loads ONNX weights into RAM (first run **downloads ~23 MB once**) |
| `index_storage_embeddings` | Doc upload / reindex command; **never on launch** ("NEVER regenerate embeddings on app launch") | Batch-32 ONNX, incremental SQLite writes |
| Vision model download + inference | Practice mode camera on | UltraFace RFB-320 + PFLD-68, RAM-only frames |
| `spawn_mobile_action_pump` | App start | Forwards mobile WS actions into overlay |
| Keep-awake (`SetThreadExecutionState` / `caffeinate`) | Session active | None |
| Updater check | Manual / `check_and_download_update` | Network only |

---

## 4. Startup sequence (`lib.rs run()` → `Builder.setup()`)

1. `ensure_tls_crypto_provider()` → `tauri_plugin_single_instance` (re-launch reopens from logo) → dialog plugin.
2. `setup()`: register `tauri_plugin_updater` (desktop); `manage(PendingUpdateState)`.
3. Resolve `app.path().app_data_dir()` (fallback temp dir) → `Arc<StorageManager>` (creates
   `screenshots/`, `fastembed_cache/`, SQLite `knowledge_base.db`); `prune_old_screenshots(120)`.
4. Build `AiOrchestrator`, `MobileMirror`, `AudioSttEngine`, `AnalyticsEngine` (+ attach speech tracker).
5. `set_auto_ask_handler` — the WASAPI silence → auto-ask hook.
6. Load settings → `ai.warm_provider()` (HEAD `/models` pings).
7. If `rag_enabled`: `prewarm_corpus_cache_async` + `prewarm_local_embedder_async` (background).
8. `manage(AppState)`; sync mobile settings.
9. Configure `control` window (fit to work area, content protection, skip taskbar, camera/mic
   permission handler, top-center anchor) and `overlay` window (restore bounds,
   `set_overlay_no_activate`, opacity + click-through).
10. `set_keep_awake(true)`, `set_overlay_dot_mode`, `register_global_shortcuts` (Alt+D collapse,
    Alt+S solve, Ctrl+Alt+←/→ card paging), `spawn_mobile_action_pump`.
11. Close handler: stop audio → stop mobile → checkpoint KB → exit.

`AppState` (managed) holds: `storage: Arc<StorageManager>`, orchestrator, mobile, audio, analytics,
overlay flags (atomics), quota fields, screenshot sequence. Global singletons live in
`rag_engine.rs` (`LOCAL_EMBEDDER`, `SHARED_ORT_ENV`, `QUERY_VECTOR_CACHE`, `CORPUS_CACHE`).

---

## 5. Live pipeline — how one question becomes an answer

1. **Capture** (`audio_stt.rs`): cpal builds input streams for mic + system device; callback
   downmixes to mono, `LinearResampler` produces 16 kHz PCM, flushed every `CHUNK_SAMPLES = 320`
   (20 ms → 640 bytes) into bounded `mpsc::channel(96)` per source. **If the channel is full the
   chunk is silently dropped** (`let _ = tx.try_send(chunk)`) — audio never buffers unboundedly.
2. **STT** (`audio_stt.rs`): WS loops coalesce up to 8 KB per message to Gemini Transcribe Live /
   Deepgram Nova-3. Handles `sessionResumption` + `goAway`, reconnects up to **12 times** with
   backoff, `flush_stale_audio` drains stale chunks on every reconnect, 50 ms silent-PCM keepalive
   during handshake. Transcripts merged with overlap dedup, capped at `MAX_TRANSCRIPT_CHARS = 8000`.
   While paused, the callback early-returns (audio discarded).
3. **Question finalize**: silence below `silence_threshold_db` (−45 dB) for `silence_delay_ms`
   (700 ms) finalizes the interviewer utterance → `trigger_ai_ask` (if `auto_send`).
4. **Hybrid RAG** (`rag_engine.rs`): SQLite FTS5 scores + in-memory BM25+ (term-interned corpus
   index, Rayon-built, cached ×4) + FastEmbed query vector (cached ×64) fused with RRF. Strict
   relevance gate (BM25 ≥ 0.85 or cosine ≥ 0.36) — irrelevant questions intentionally return
   `confidence: "none"` / `ai_knowledge_fallback`. Context block capped at 7500 chars, per-doc
   diversity cap, `rag_top_k` default 6 (clamp 2–10).
5. **Prompt build** (`ai_stream.rs`): system prompt = role + techs + style + company + JD (clip
   1800) + resume highlights (5500-char budget) + answer-depth policy; user message = optional
   follow-up + RAG evidence block + question; history = last 2 QA pairs (clipped 450/1100).
   Text-only providers get screenshots OCR'd first (Groq qwen / Gemini Flash).
6. **Stream**: `execute_streaming_with_fallback()` tries the model chain with 4.5/8 s per-model
   timeouts (32 s last), auto-heals HTTP 400 via `strip_unsupported_param`, filters `–
   reasoning into separate `reasoning-status` events. Deltas emit **`answer-chunk`** to overlay
   (+ mirrored to mobile), final **`answer-done`**.
7. **Render** (`overlay.html`): `markdownRenderer.js` renders incrementally; answer cards pager.
8. **Persist** (`storage.rs`): QA item (question/answer/RAG hits/screenshot data-URI) appended to
   the session; a save writes just that one `sessions/<id>.json` + tiny `index.json` (≤40 sessions
   × ≤300 QA — see §7/§11) via atomic temp-file + rename (3 retries).
9. **Analytics** (`analytics.rs`): `SpeechDeliveryTracker` accumulates per-answer delivery
   (WPM ideal 115–165, fillers, pauses ≥1.5 s, dB stability, db samples capped 1200); optional
   `VideoBehaviorTracker` runs ONNX face/landmark analysis per frame.
10. **Mobile mirror** (`mobile_mirror.rs`): Axum on `0.0.0.0:47832`; QR = `http://{LAN-IP}:47832/?token={random}`;
    constant-time token check, 25 failed attempts/min/IP → 429, 12 s pings. Caps: `MAX_PAIRS=40`,
    `MAX_SHOT_PAIRS=8`, `MAX_CLIENTS=10`, `MAX_STAGED_SHOTS=6`, answers clipped at 48 KB.

---

## 6. Module map (`src-tauri/src/`)

| File | Owns | Key entry points |
|---|---|---|
| `lib.rs` (~3.5k lines) | App wiring, 86 Tauri commands (+ ~12 more in module files), windows, shortcuts, auto-ask, quota | `run()`, `AppState`, `ask_ai`, `start_listening` |
| `audio_stt.rs` (2.4k) | cpal capture, resampling, STT WS clients, VU meter, reconnect logic | `build_typed_input_stream`, `append_capped`, `flush_stale_audio` |
| `ai_stream.rs` (1.6k) | 7-provider SSE orchestrator, prompt builder, fallback, think-filter, OCR | `AiOrchestrator`, `execute_streaming_with_fallback`, `build_system_prompt_with_intent` |
| `rag_engine.rs` (1.5k) | Hybrid retrieval, FastEmbed local embeddings, corpus cache, indexing jobs | `retrieve_enterprise_rag_refs`, `index_storage_embeddings`, `build_corpus_index` |
| `docs_parser.rs` (1.1k) | PDF/DOCX/PPTX/XLSX/HTML/XML/CSV/TSV/MD/TXT parsing (25 MB limit), chunking 950/180 (large 1450/220), ≤2400 chunks/doc | `parse_reference_bytes`, `chunk_structured_sections` |
| `storage.rs` | Atomic JSON persistence, per-session files + summary index, session pruning, doc enable/disable | `write_file_atomic_sync`, `get_session_qa_by_id`, `load_session_summaries` |
| `kb_db.rs` | SQLite KB (WAL): `kb_docs`, `kb_chunks` (embedding BLOB), `kb_chunks_fts` (FTS5 porter) | `KbDatabase::db_path_for`, `apply_doc_embeddings` |
| `cloud_vault.rs` | Two-way doc sync with the portal's cloud vault (Google Drive appDataFolder / GitHub private repo); 10-file & 5 MB caps; uploads parse straight into the local KB | `list_cloud_files`, `upload_cloud_file_base64`, `sync_cloud_files_to_kb` |
| `win32_stealth.rs` | Capture exclusion, no-activate, click-through, keep-awake, BitBlt/screencapture | `apply_content_protection`, `capture_screen_to_jpeg` |
| `mobile_mirror.rs` | Axum LAN server, QR, WS protocol, mobile actions | `MobileAction`, `parse_mobile_action` |
| `analytics.rs` (1.5k) | Delivery metrics, speech tracker, vision tracker, LLM reports | `compute_delivery_metrics_pure`, `generate_session_report_with_ai` |
| `model_catalog.rs` | Admin-curated model catalog sync + `enforce_catalog` rerouting | `refresh_llm_catalog`, `discover_live_models` |
| `export.rs` | TXT/HTML (embedded screenshots ≤30 img/15 MB)/PDF via headless Edge/Chrome | `export_session_to_path` |
| `regression_matrix.rs` | Contract + regression tests (UI/IPC/audio/STT contract) | `contract_ui_commands_args_events_and_mobile_actions_match_rust` |
| `models.rs` | All serde models (`AppSettings`, `ParsedReferenceDoc`, `SessionQaItem`, …) | — |

**UI (`ui/`):** `control.html` — tabs: Live (▶ Interview, mode cards, doc drop-zones), Practice
Studio, AI Models & STT (admin), History + themes, Analytics (scores, mobile QR, RAG chunk viewer).
`overlay.html` — drag bar, model picker, opacity, collapse-to-dot, live speech strip, Q&A card
pager, depth buttons (Balanced/Cues/STAR/Full), ⚡ Solve Now, staged screenshots.
`mobile.html` — phone mirror. `markdownRenderer.js` — shared markdown/code/table renderer.
Root `index.html` → `marketing/` is the public landing page (GitHub Pages), not part of the app
(`frontendDist` is `ui/`).

**Portal:** `portal-cf/` (Cloudflare Worker + D1, deployed at
`https://talently-ai-portal.talently-ai.workers.dev`) and `portal/` (Node ≥22.5 `node:sqlite`
equivalent). OAuth (Google/GitHub) + email auth, JWT, desktop heartbeat/quota metering,
admin LLM catalog + user management. **No payments.**

**Event names you will see while debugging:** `answer-chunk`, `answer-done`, `show-question`,
`reasoning-status`, `ai-status`, `rag-sources`, `transcript-update`, `stt-status`, `audio-level`,
`pending-*`, `rag-index-status`, `docs-updated`, `cloud-files-synced`, `session-ended`, `settings-updated`,
`updater-status`, `quota-*`, `auth-state-changed`, `mobile-clients-changed`, `overlay-collapsed`,
`ghost-mode-changed`, `overlay-scroll`, `mobile-scroll`.

---

## 7. Storage & persistence

Data dir = Tauri `app_data_dir()` + `interview-assistant-rust/` (Windows:
`%APPDATA%/com.interviewassistant.rust/...`):

| Path | Contents | Bounds |
|---|---|---|
| `settings.json` | `AppSettings` (keys, role/JD, theme, RAG flags, catalog cache) | Atomic write |
| `sessions.json` | Legacy; migrated to per-session files then renamed `.migrated` | Read-only |
| `sessions/` | Per-session `<id>.json` + summary `index.json`; RAM keeps summaries only | Atomic write per session (`name.pid.seq.tmp` + rename, 3 retries); ≤ **40** sessions; each ≤ **300** QA items (oldest drained first) |
| `knowledge_base.db` | SQLite WAL: `kb_docs`, `kb_chunks` (`text`, `text_lower`, `chunk_hash`, `embedding` BLOB), `kb_chunks_fts` (FTS5, `porter unicode61`) | Incremental, crash-safe batch writes |
| `knowledge_base.json` | Legacy; migrated to SQLite then renamed `.migrated` | Read-only |
| `fastembed_cache/` | MiniLM-L6-q ONNX weights (~23 MB, downloaded once) | — |
| `screenshots/` | JPEG captures, resized ≤1024 px | Kept ≤ **120** |

**Doc lifecycle:** upload (base64/file picker, 25 MB) → `docs_parser` chunking → SQLite rows →
background `index_storage_embeddings` fills `embedding` BLOBs (batch 32, single ONNX session
shared, `INDEX_EMBED_WORKERS_MAX = 1`) → progress on `rag-index-status`.

**Cloud vault** (`cloud_vault.rs`): docs also sync two-way with the web portal (`/api/user/files`
→ Google Drive appDataFolder or GitHub private repo) — **10 files, 5 MB each**. Works only for
Google/GitHub OAuth sign-ins with a live session token; offline ⇒ local-only with a warning;
UI refreshes on `cloud-files-synced`.

---

## 8. External services

| Service | Endpoint | Use |
|---|---|---|
| Gemini Transcribe Live 1/3.5/3.8 | `generativelanguage.googleapis.com` WS | STT (default engine) |
| Deepgram Nova-3 | Deepgram WS | STT option |
| ChatGPT | `api.openai.com /v1/chat/completions` or `/v1/responses` | Answers |
| Gemini 3.5/4 | `generativelanguage.googleapis.com/v1beta/...:streamGenerateContent?alt=sse` | Answers |
| DeepSeek | `api.deepseek.com/chat` (+ `/v1/tools/search` web context) | Answers |
| Sarvam / Cerebras / Groq | OpenAI-compatible `/chat/completions` | Answers (legacy `zai` → Cerebras) |
| Auth portal | `talently-ai-portal.talently-ai.workers.dev` | Auth, heartbeat, quota, admin model catalog, updates, cloud vault (`/api/user/files`) |
| FastEmbed model + vision models | GitHub download | One-time local model files |
| Updater | Tauri updater endpoint | App updates |

**Embeddings and vision run 100% locally (ONNX); only STT + LLM + portal leave the machine.**

---

## 9. Where it breaks — diagnostic matrix

Read this section top-down when something misbehaves. Symptom → root cause → code location → fix.

| Symptom | Root cause | Look at | Fix / mitigation |
|---|---|---|---|
| **"Some application is using large RAM"** | The two **WebView processes** (overlay DOM grows per answer card; `activeAnswerRaw` accumulates) plus resident ONNX models + RAG corpus. It is *not* the audio pipeline (hard-bounded ~120 KB). | Task Manager process names (`msedgewebview2`/`WebKitWebView` vs `Talently AI`); `overlay.html` card appends | Prune old overlay cards / cap rendered markdown; see §11 memory list |
| RAM grows during long interviews, main process | RAG corpus resident copies (`chunks` + 384-dim f32 embeddings ≈ 1.5 KB/chunk ×4 corpus cache); the lowercase `chunks_lower` duplicate is **no longer kept resident** (query-time bigram scan lowercases term-touched chunks on the fly) | `models.rs ParsedReferenceDoc`, `rag_engine.rs CorpusCache` | Disable `rag_use_ai_embeddings` to use FTS5+BM25 only; unload unused docs |
| "STT reconnecting (n/12)" toast | WS drop / network blip | `audio_stt.rs` backoff loop, `sessionResumption`/`goAway` | Self-heals; check network if frequent |
| "STT disconnected after retries" | Bad/missing STT API key or exhausted quota | `settings.stt_engine`, `gemini_stt_api_key` / `deepgram_api_key` | Re-enter key in Models & STT tab |
| First question slow / no vector hits (`strategy: bm25_plus_structural`) | FastEmbed ONNX still warming (non-blocking `try_read`), or first-run 23 MB model download. Q1 answers via FTS5+BM25 by design | `rag_engine.rs is_local_embedder_loaded`, `prewarm_local_embedder_async` | Wait one question; ensure `fastembed_cache/` downloaded |
| RAG confidence "none" on-topic questions | Strict gate (BM25 < 0.85 and cosine < 0.36) — KB doesn't cover the topic | `retrieve_with_optional_query_vector_refs` | Add/enable reference docs; this fallback is intentional |
| Provider HTTP 400 | Unsupported param/model | `ai_stream.rs strip_unsupported_param`, fallback chain | Auto-healed; verify model catalog |
| Model silently different from selection | `enforce_catalog` reroutes non-admin users off admin-disabled models | `model_catalog.rs` | Admin re-enables model in portal |
| Answer stream stalls then dies | Per-model timeout (4.5/8 s, 32 s last) | `execute_streaming_with_fallback`, `ai-status` event | `abort_ai`; switch provider/model |
| Mobile shows "token-expired" | Token rotated/app restart | `regenerate_mobile_token` | Rescan QR |
| Mobile connect → 429 | >25 failed token attempts/min/IP | `mobile_mirror.rs` rate limiter | Wait a minute, rescan |
| PDF export saves HTML instead | No Chrome/Edge found for headless print | `export.rs` browser discovery | Install Edge/Chrome; HTML fallback always works |
| Overlay visible in screen share | Win10 <2004 uses `WDA_MONITOR` (black rect); macOS missing Screen Recording permission | `win32_stealth.rs apply_content_protection` | Update Windows / grant permission; verify with `VERIFY_ALL.bat` stealth probe |
| No interviewer audio on macOS | No loopback device (macOS has none by default) | README BlackHole note | Install BlackHole 2ch; otherwise falls back to mic |
| Reasoning models "hang" | Hidden `–
 blocks streamed but filtered — UI shows `reasoning-status` | `consume_sse_stream` think-state machine | Normal; watch reasoning pill |
| Session save lag spike | **Fixed** — saves write one `sessions/<id>.json` + tiny `index.json`; the old whole-40-session re-serialization per turn is gone | `storage.rs save_session` | Only relevant for ancient builds |
| Second app instance does nothing | Single-instance plugin forwards to first | `tauri_plugin_single_instance` | Focus existing window |
| Cloud file "Saved locally (cloud sync offline)" or vault empty | Portal unreachable, or signed in with email (vault needs Google/GitHub OAuth + session token) | `cloud_vault.rs can_use_cloud_vault`, `spawn_vault_upload` | Re-sign-in with Google/GitHub; retry `sync_cloud_files_to_kb` — local KB keeps working either way |
| "Maximum 10 files allowed" | Vault cap (`MAX_VAULT_FILES = 10`, 5 MB/file) | `cloud_vault.rs` | Delete a file first (deleting also removes it from the local KB) |

---

## 10. Memory profile — what uses RAM and why (ranked)

1. **WebView renderer processes** (biggest during long sessions): every answer adds a card +
   raw text; no DOM pruning in `overlay.html`. Lives in `msedgewebview2`/`WebKitWebView`, *not*
   the Rust process — which is why it looks like "another application".
2. **RAG corpus in RAM**: per doc: `chunks` + `chunk_embeddings` (384 × f32 ≈ 1.5 KB/chunk)
   + term/posting corpus index ×4 cache. The `chunks_lower` lowercase duplicate was removed
   from RAM (recomputed transiently for term-touched chunks at query time).
3. **ONNX weights**: FastEmbed MiniLM (≈23 MB file, larger resident), shared ORT environment,
   vision models when camera on.
4. **Session persistence churn**: **removed** — RAM holds only summaries (a few KB); a save
   serializes just that one session file, so the old multi-MB all-sessions transient string
   per turn no longer exists.
5. **Per-answer buffers**: `raw_answer` + `raw_reasoning` unbounded within a single generation
   (reasoning models emit large hidden text); `final_segments` grows until session end.

**Already-bounded things (do not chase these):** audio channels (96 chunks ≈ 60 KB each),
transcript (8 000 chars), `pending_pcm` (drained 64 K→32 K), sessions (40), QA items (300),
screenshots (120), query vector cache (64), corpus cache (4), db samples (1200), mobile pairs
(40)/answers (48 KB)/staged shots (6). Audio chunks are *dropped, not buffered*, when full.

---

## 11. Build, test, release

- `START.bat` — build + run desktop binary. `BUILD_INSTALLER.bat` — local `.exe`/`.msi`.
- `VERIFY_ALL.bat` — **mandatory before any "done"**: `cargo test`, release build, live Win32
  stealth probe (0 failed, 0 skipped).
- `SYNC_GITHUB.bat` — commit + push (never build caches / API keys).
- CI (`.github/workflows/release.yml`): on `v*` tag push (or manual `workflow_dispatch`) →
  `tauri-action` matrix — Windows x64 + ARM64 (`cargo test --locked` on x64), macOS ARM64 —
  publishes `.exe`/`.msi`/`.dmg` to Releases; on tag runs the `publish-public-updater` job
  then mirrors installers + signatures to `Valluruvijay/talently-ai-releases` and syncs the
  portal auto-updater config. **To cut a release: `git tag v<version-from-tauri.conf.json>
  && git push origin v<same tag>`** (e.g. `v2.0.2`), or run the workflow from the Actions tab.
- `sync-check.yml` — manual sync status / release tagger.

**Guardrails (from `AGENTS.md`):** never remove/rename a `#[tauri::command]`, `invoke()` arg,
`emit()`/`listen()` event, or mobile WS action without updating both ends and passing
`contract_ui_commands_args_events_and_mobile_actions_match_rust`; never introduce blocking I/O
on UI/audio hot paths.

---

## 12. Constants cheat sheet

| Constant | Value | Where |
|---|---|
| `CHUNK_SAMPLES` | 320 (20 ms @16 kHz, 640 B) | `audio_stt.rs` |
| STT reconnects | 12 | `audio_stt.rs` |
| `MAX_TRANSCRIPT_CHARS` | 8 000 | `audio_stt.rs` |
| Silence defaults | −45 dB / 700 ms | `AppSettings` |
| Chunking | 950 chars / 180 overlap (large: 1450/220), ≤2400/doc, 25 MB file | `docs_parser.rs` |
| `MAX_CONTEXT_CHARS` | 7 500 | `rag_engine.rs` |
| Relevance gate | BM25 ≥ 0.85, cosine ≥ 0.36 | `rag_engine.rs` |
| `rag_top_k` | 6 (clamp 2–10), max/doc = ceil(k/2) | `rag_engine.rs` |
| Embeddings | MiniLM-L6-q, 384-dim, batch 32, ≥85% coverage to trust vectors | `rag_engine.rs` |
| LLM history | last 2 QA, 450/1100-char clips; JD 1800; resume 5500 | `ai_stream.rs` |
| Provider timeouts | 4.5 / 8 / 32 s | `ai_stream.rs` |
| Mobile port / caps | 47832; pairs 40, clients 10, answers 48 KB, 429 @25 fails/min | `mobile_mirror.rs` |
| Sessions / QA | 40 sessions / 300 QA | `storage.rs` |
| Screenshots | ≤120 kept, ≤1024 px JPEG | `win32_stealth.rs` |
| WPM ideal / pause | 115–165 / ≥1.5 s | `analytics.rs` |
| Cloud vault | 10 files, 5 MB/file | `cloud_vault.rs` |

---

*Maintained as the map of the system. If you change architecture, update this file in the same
commit — future you (and AI assistants) should never have to re-search the codebase to answer
"what does this do, how does it work, what process is that, and where did it break".*
