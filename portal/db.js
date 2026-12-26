'use strict';

const fs = require('node:fs');
const path = require('node:path');
const crypto = require('node:crypto');
const { DatabaseSync } = require('node:sqlite');

// Built-in LLM catalog — mirrors the desktop app's PROVIDERS list so every fresh
// database starts with all known models enabled. Admins curate from here.
const BUILTIN_LLM_MODELS = [
  { provider: 'chatgpt', id: 'gpt-6-luna', label: 'GPT-6 Luna (Fast Tier · service_tier: fast)' },
  { provider: 'gemini', id: 'gemini-3.5-flash-lite', label: 'Gemini 3.5 Flash Lite (Default)' },
  { provider: 'gemini', id: 'gemini-3.1-flash-lite', label: 'Gemini 3.1 Flash Lite' },
  { provider: 'gemini2', id: 'gemini-4-hydrogen', label: 'Gemini 4 Hydrogen (Default)' },
  { provider: 'gemini2', id: 'gemini-3.7-flash', label: 'Gemini 3.7 Flash' },
  { provider: 'gemini2', id: 'gemini-3.6-flash', label: 'Gemini 3.6 Flash' },
  { provider: 'gemini2', id: 'gemini-2.5-flash', label: 'Gemini 2.5 Flash' },
  { provider: 'gemini2', id: 'gemini-3.5-flash-lite', label: 'Gemini 3.5 Flash Lite' },
  { provider: 'gemini2', id: 'gemini-3.1-flash-lite', label: 'Gemini 3.1 Flash Lite' },
  { provider: 'deepseek', id: 'deepseek-flash', label: 'DeepSeek V4.1 Flash 1214' },
  { provider: 'deepseek', id: 'deepseek-v4-pro', label: 'DeepSeek V4 Pro' },
  { provider: 'deepseek', id: 'deepseek-reasoner', label: 'DeepSeek Reasoner' },
  { provider: 'sarvam', id: 'deepseekv4.1-flash-1017-interactive', label: 'DeepSeek V4.1 Flash 1017 (200+ tps)' },
  { provider: 'sarvam', id: 'deepseekv4.1-flash-1017', label: 'DeepSeek V4.1 Flash 1017 (Standard)' },
  { provider: 'sarvam', id: 'sarvam-105b', label: 'Sarvam 105B (Reasoning & Code)' },
  { provider: 'sarvam', id: 'glm5.3-flash', label: 'Sarvam GLM 5.3 Flash' },
  { provider: 'sarvam', id: 'gemma4', label: 'Sarvam Gemma 4' },
  { provider: 'cerebras', id: 'qwen-3.8-27b', label: 'Qwen 3.8 27B (Fast Thinking)' },
  { provider: 'cerebras', id: 'gpt-oss-120b', label: 'GPT-OSS 120B (Deep Reasoning)' },
  { provider: 'groq', id: 'qwen/qwen3.8-27b', label: 'Qwen 3.8 27B (Vision & Code)' },
  { provider: 'groq', id: 'openai/gpt-oss-120b', label: 'OpenAI GPT OSS 120B' },
  { provider: 'groq', id: 'openai/gpt-oss-20b', label: 'OpenAI GPT OSS 20B (Ultra-Fast)' }
];

function createPortalDb(dbPath, defaults = {}) {
  if (dbPath !== ':memory:') {
    fs.mkdirSync(path.dirname(path.resolve(dbPath)), { recursive: true });
  }
  const db = new DatabaseSync(dbPath);
  db.exec('PRAGMA journal_mode = WAL;');
  db.exec('PRAGMA foreign_keys = ON;');

  db.exec(`
    CREATE TABLE IF NOT EXISTS users (
      id TEXT PRIMARY KEY,
      provider TEXT NOT NULL,
      provider_user_id TEXT NOT NULL,
      email TEXT NOT NULL DEFAULT '',
      name TEXT NOT NULL DEFAULT '',
      avatar_url TEXT NOT NULL DEFAULT '',
      status TEXT NOT NULL DEFAULT 'active',
      first_login_at TEXT NOT NULL,
      last_login_at TEXT NOT NULL,
      login_count INTEGER NOT NULL DEFAULT 1,
      desktop_version TEXT NOT NULL DEFAULT '',
      desktop_os TEXT NOT NULL DEFAULT '',
      desktop_last_seen_at TEXT NOT NULL DEFAULT '',
      UNIQUE(provider, provider_user_id)
    );

    CREATE TABLE IF NOT EXISTS downloads (
      id INTEGER PRIMARY KEY AUTOINCREMENT,
      user_id TEXT NULL,
      platform TEXT NOT NULL,
      ip_hash TEXT NOT NULL DEFAULT '',
      user_agent TEXT NOT NULL DEFAULT '',
      referer TEXT NOT NULL DEFAULT '',
      created_at TEXT NOT NULL,
      FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE SET NULL
    );

    CREATE INDEX IF NOT EXISTS idx_downloads_created ON downloads(created_at DESC);
    CREATE INDEX IF NOT EXISTS idx_downloads_user ON downloads(user_id);
    CREATE INDEX IF NOT EXISTS idx_users_last_login ON users(last_login_at DESC);

    CREATE TABLE IF NOT EXISTS oauth_states (
      state TEXT PRIMARY KEY,
      provider TEXT NOT NULL,
      flow TEXT NOT NULL DEFAULT 'web',
      next_path TEXT NOT NULL DEFAULT '/',
      desktop_port INTEGER NULL,
      desktop_state TEXT NULL,
      created_at_ms INTEGER NOT NULL
    );

    CREATE TABLE IF NOT EXISTS app_config (
      key TEXT PRIMARY KEY,
      value TEXT NOT NULL
    );

    CREATE TABLE IF NOT EXISTS llm_models (
      id INTEGER PRIMARY KEY AUTOINCREMENT,
      provider TEXT NOT NULL,
      model_id TEXT NOT NULL,
      label TEXT NOT NULL DEFAULT '',
      enabled INTEGER NOT NULL DEFAULT 1,
      tier_access TEXT NOT NULL DEFAULT 'all',
      source TEXT NOT NULL DEFAULT 'builtin',
      created_at TEXT NOT NULL,
      updated_at TEXT NOT NULL,
      UNIQUE(provider, model_id)
    );

    CREATE TABLE IF NOT EXISTS auth_credentials (
      user_id TEXT PRIMARY KEY,
      email TEXT NOT NULL UNIQUE,
      password_hash TEXT NOT NULL,
      created_at TEXT NOT NULL,
      updated_at TEXT NOT NULL,
      FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
    );

    CREATE TABLE IF NOT EXISTS daily_usage (
      user_id TEXT NOT NULL,
      day TEXT NOT NULL,
      used_seconds INTEGER NOT NULL DEFAULT 0,
      updated_at TEXT NOT NULL,
      PRIMARY KEY (user_id, day),
      FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
    );

    CREATE TABLE IF NOT EXISTS user_plans (
      user_id TEXT PRIMARY KEY,
      plan_id TEXT NOT NULL DEFAULT 'free',
      purchased_seconds INTEGER NOT NULL DEFAULT 0,
      used_seconds INTEGER NOT NULL DEFAULT 0,
      purchased_at TEXT NULL,
      updated_at TEXT NOT NULL,
      FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
    );

    CREATE TABLE IF NOT EXISTS user_storage_tokens (
      user_id TEXT PRIMARY KEY,
      provider TEXT NOT NULL,
      encrypted_token TEXT NOT NULL,
      token_kind TEXT NOT NULL DEFAULT 'access',
      repo_owner TEXT NOT NULL DEFAULT '',
      repo_name TEXT NOT NULL DEFAULT '',
      scope TEXT NOT NULL DEFAULT '',
      updated_at TEXT NOT NULL,
      FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
    );

    CREATE TABLE IF NOT EXISTS user_files (
      id TEXT PRIMARY KEY,
      user_id TEXT NOT NULL,
      provider TEXT NOT NULL,
      remote_id TEXT NOT NULL,
      filename TEXT NOT NULL,
      folder TEXT NOT NULL DEFAULT 'doc',
      mime_type TEXT NOT NULL DEFAULT 'application/octet-stream',
      size_bytes INTEGER NOT NULL DEFAULT 0,
      sha256 TEXT NOT NULL DEFAULT '',
      created_at TEXT NOT NULL,
      FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
    );

    CREATE INDEX IF NOT EXISTS idx_user_files_user ON user_files(user_id, created_at DESC);
  `);
  try { db.exec("ALTER TABLE user_files ADD COLUMN folder TEXT NOT NULL DEFAULT 'doc'"); } catch {}

  const seedConfig = db.prepare('INSERT OR IGNORE INTO app_config (key, value) VALUES (?, ?)');
  seedConfig.run('latest_version', defaults.latestVersion || '2.0.0');
  seedConfig.run('min_required_version', defaults.minRequiredVersion || '2.0.0');
  seedConfig.run('release_notes', defaults.releaseNotes || 'Initial Talently AI release with Practice Studio, RAG Knowledge Base, and Camera Logo mode.');
  seedConfig.run('win_exe_url', defaults.winExeUrl || '');
  seedConfig.run('win_msi_url', defaults.winMsiUrl || '');
  seedConfig.run('mac_dmg_url', defaults.macDmgUrl || '');
  seedConfig.run('updater_pub_date', defaults.updaterPubDate || '');
  seedConfig.run('win_arm64_url', defaults.winArm64Url || '');
  seedConfig.run('mac_updater_url', defaults.macUpdaterUrl || '');
  seedConfig.run('win_x64_sig', defaults.winX64Sig || '');
  seedConfig.run('win_arm64_sig', defaults.winArm64Sig || '');
  seedConfig.run('mac_arm64_sig', defaults.macArm64Sig || '');
  seedConfig.run('mac_x64_sig', defaults.macX64Sig || '');
  seedConfig.run('llm_auto_enable_new', 'true');
  seedConfig.run('llm_catalog_updated_at', '');
  seedConfig.run('free_daily_seconds', String(defaults.freeDailySeconds || 600));

  // ── Admin-curated LLM model catalog ─────────────────────────────────────
  function normalizeTierAccess(v) {
    const s = String(v || '').trim().toLowerCase();
    if (s === 'paid' || s === 'free') return s;
    return 'all';
  }

  function ensureLlmModelsSeeded() {
    const cols = db.prepare('PRAGMA table_info(llm_models)').all().map((c) => c.name);
    if (!cols.includes('tier_access')) {
      db.exec("ALTER TABLE llm_models ADD COLUMN tier_access TEXT NOT NULL DEFAULT 'all';");
    }
    const count = Number(db.prepare('SELECT COUNT(*) AS c FROM llm_models').get().c || 0);
    if (count > 0) return;
    const now = new Date().toISOString();
    const ins = db.prepare(`
      INSERT OR IGNORE INTO llm_models (provider, model_id, label, enabled, tier_access, source, created_at, updated_at)
      VALUES (?, ?, ?, 1, 'all', 'builtin', ?, ?)
    `);
    for (const m of BUILTIN_LLM_MODELS) {
      ins.run(m.provider, m.id, m.label, now, now);
    }
    db.prepare("INSERT INTO app_config (key, value) VALUES ('llm_catalog_updated_at', ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value")
      .run(new Date().toISOString());
  }
  ensureLlmModelsSeeded();

  function mapLlmModelRow(r) {
    return {
      id: Number(r.id),
      provider: r.provider,
      modelId: r.model_id,
      label: r.label || r.model_id,
      enabled: Number(r.enabled) === 1,
      tierAccess: normalizeTierAccess(r.tier_access),
      source: r.source || 'builtin',
      updatedAt: r.updated_at
    };
  }

  function listLlmModels() {
    ensureLlmModelsSeeded();
    const rows = db.prepare('SELECT * FROM llm_models ORDER BY provider ASC, id ASC').all();
    return rows.map(mapLlmModelRow);
  }

  function getLlmCatalogConfig() {
    const rows = db.prepare("SELECT key, value FROM app_config WHERE key IN ('llm_auto_enable_new', 'llm_catalog_updated_at')").all();
    const map = Object.fromEntries(rows.map((r) => [r.key === 'llm_auto_enable_new' ? 'auto' : 'updated', r.value]));
    return {
      autoEnableNew: (map.auto ?? 'true') === 'true',
      updatedAt: map.updated || ''
    };
  }

  function touchLlmCatalogUpdatedAt() {
    db.prepare("INSERT INTO app_config (key, value) VALUES ('llm_catalog_updated_at', ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value")
      .run(new Date().toISOString());
  }

  /**
   * Upsert the given entries, remove the explicitly listed ones, optionally
   * flip the auto-enable-new policy. Never silently deletes rows: removal is
   * explicit via `remove: [{ provider, id }]` so concurrent discoveries from
   * other machines are never lost.
   */
  function saveLlmCatalog({ models = [], remove = [], autoEnableNew = null } = {}) {
    ensureLlmModelsSeeded();
    const now = new Date().toISOString();
    const upsert = db.prepare(`
      INSERT INTO llm_models (provider, model_id, label, enabled, tier_access, source, created_at, updated_at)
      VALUES (?, ?, ?, ?, ?, 'custom', ?, ?)
      ON CONFLICT(provider, model_id) DO UPDATE SET
        label = CASE WHEN excluded.label != '' THEN excluded.label ELSE llm_models.label END,
        enabled = excluded.enabled,
        tier_access = CASE WHEN ? = 1 THEN excluded.tier_access ELSE llm_models.tier_access END,
        source = CASE WHEN llm_models.source = 'builtin' THEN llm_models.source ELSE excluded.source END,
        updated_at = excluded.updated_at
    `);
    let changed = 0;
    for (const m of models) {
      const provider = String(m.provider || '').trim().toLowerCase().slice(0, 40);
      const modelId = String(m.id || m.modelId || '').trim().slice(0, 120);
      if (!provider || !modelId) continue;
      const hasTier = m.tierAccess !== undefined || m.tier_access !== undefined;
      const tierAccess = normalizeTierAccess(m.tierAccess ?? m.tier_access);
      const info = upsert.run(
        provider,
        modelId,
        String(m.label || '').trim().slice(0, 160),
        m.enabled === false ? 0 : 1,
        tierAccess,
        now,
        now,
        hasTier ? 1 : 0
      );
      changed += Number(info.changes || 0);
    }
    if (Array.isArray(remove) && remove.length) {
      const del = db.prepare('DELETE FROM llm_models WHERE provider = ? AND model_id = ?');
      for (const r of remove) {
        const provider = String(r.provider || '').trim().toLowerCase();
        const modelId = String(r.id || r.modelId || '').trim();
        if (!provider || !modelId) continue;
        const info = del.run(provider, modelId);
        changed += Number(info.changes || 0);
      }
    }
    if (autoEnableNew === true || autoEnableNew === false) {
      db.prepare("INSERT INTO app_config (key, value) VALUES ('llm_auto_enable_new', ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value")
        .run(autoEnableNew ? 'true' : 'false');
      changed += 1;
    }
    if (changed > 0) touchLlmCatalogUpdatedAt();
    return buildLlmCatalogPayload({ adminView: true });
  }

  /**
   * Register models discovered live from provider APIs. Existing rows keep
   * their admin-curated state; brand new rows follow the auto-enable policy.
   */
  function addDiscoveredLlmModels(models = []) {
    ensureLlmModelsSeeded();
    const { autoEnableNew } = getLlmCatalogConfig();
    const now = new Date().toISOString();
    const ins = db.prepare(`
      INSERT OR IGNORE INTO llm_models (provider, model_id, label, enabled, source, created_at, updated_at)
      VALUES (?, ?, ?, ?, 'discovered', ?, ?)
    `);
    let added = 0;
    for (const m of models) {
      const provider = String(m.provider || '').trim().toLowerCase().slice(0, 40);
      const modelId = String(m.id || m.modelId || '').trim().slice(0, 120);
      if (!provider || !modelId) continue;
      const info = ins.run(
        provider,
        modelId,
        String(m.label || modelId).trim().slice(0, 160),
        autoEnableNew ? 1 : 0,
        now,
        now
      );
      added += Number(info.changes || 0);
    }
    if (added > 0) touchLlmCatalogUpdatedAt();
    const payload = buildLlmCatalogPayload({ adminView: true });
    return { added, ...payload };
  }

  /**
   * Catalog payload consumed by desktop apps. Admins receive every entry with
   * its toggle state; regular users receive ONLY the enabled entries, so a
   * disabled model never even reaches a user's machine.
   */
  function buildLlmCatalogPayload({ adminView, cloudProviders = null, userTier = null } = {}) {
    const all = listLlmModels();
    const cfg = getLlmCatalogConfig();
    const cloudSet = Array.isArray(cloudProviders) && cloudProviders.length > 0
      ? new Set(cloudProviders.map((p) => String(p).trim().toLowerCase()))
      : null;
    const tierFilter = (!adminView && (userTier === 'free' || userTier === 'paid')) ? userTier : null;
    const models = adminView
      ? all
      : all.filter((m) => (
        m.enabled
        && (!cloudSet || cloudSet.has(String(m.provider || '').toLowerCase()))
        && (tierFilter !== 'paid' || m.tierAccess === 'all' || m.tierAccess === 'paid')
      ));
    return {
      adminView: Boolean(adminView),
      autoEnableNew: cfg.autoEnableNew,
      updatedAt: cfg.updatedAt,
      models: models.map((m) => ({
        provider: m.provider,
        id: m.modelId,
        label: m.label,
        enabled: adminView ? m.enabled : true,
        tierAccess: m.tierAccess,
        locked: Boolean(!adminView && tierFilter === 'free' && m.tierAccess === 'paid'),
        source: m.source
      }))
    };
  }

  function checkModelAccess(provider, modelId, isPaid) {
    ensureLlmModelsSeeded();
    const m = String(modelId || '').trim();
    const row = db.prepare('SELECT enabled, tier_access FROM llm_models WHERE provider = ? AND model_id = ? LIMIT 1')
      .get(String(provider || '').trim().toLowerCase(), m);
    if (!row || Number(row.enabled) !== 1) {
      return { ok: false, status: 403, code: 'MODEL_DISABLED', error: `Model "${m}" is not enabled by the administrator.` };
    }
    const tier = normalizeTierAccess(row.tier_access);
    if (tier === 'paid' && !isPaid) {
      return { ok: false, status: 403, code: 'PLAN_UPGRADE_REQUIRED', error: `Model "${m}" requires a paid plan. Upgrade your plan to use it.` };
    }
    if (tier === 'free' && isPaid) {
      return { ok: false, status: 403, code: 'MODEL_TIER_MISMATCH', error: `Model "${m}" is reserved for the Free tier.` };
    }
    return { ok: true, tier };
  }

  function isModelEnabled(provider, modelId) {
    ensureLlmModelsSeeded();
    const row = db.prepare('SELECT enabled FROM llm_models WHERE provider = ? AND model_id = ? LIMIT 1')
      .get(String(provider || '').trim().toLowerCase(), String(modelId || '').trim());
    return Boolean(row && Number(row.enabled) === 1);
  }

  function getConfig() {
    const rows = db.prepare('SELECT key, value FROM app_config').all();
    const map = {};
    for (const r of rows) map[r.key] = r.value;
    return {
      latestVersion: map.latest_version || '2.0.0',
      minRequiredVersion: map.min_required_version || '2.0.0',
      releaseNotes: map.release_notes || '',
      updaterPubDate: map.updater_pub_date || '',
      winExeUrl: map.win_exe_url || '',
      winMsiUrl: map.win_msi_url || '',
      winArm64Url: map.win_arm64_url || '',
      macDmgUrl: map.mac_dmg_url || '',
      macUpdaterUrl: map.mac_updater_url || '',
      winX64Sig: map.win_x64_sig || '',
      winArm64Sig: map.win_arm64_sig || '',
      macArm64Sig: map.mac_arm64_sig || '',
      macX64Sig: map.mac_x64_sig || ''
    };
  }

  function updateConfig(patch) {
    const prevCfg = getConfig();
    const stmt = db.prepare(
      'INSERT INTO app_config (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value'
    );
    const allowed = {
      latestVersion: 'latest_version',
      minRequiredVersion: 'min_required_version',
      releaseNotes: 'release_notes',
      updaterPubDate: 'updater_pub_date',
      winExeUrl: 'win_exe_url',
      winMsiUrl: 'win_msi_url',
      winArm64Url: 'win_arm64_url',
      macDmgUrl: 'mac_dmg_url',
      macUpdaterUrl: 'mac_updater_url',
      winX64Sig: 'win_x64_sig',
      winArm64Sig: 'win_arm64_sig',
      macArm64Sig: 'mac_arm64_sig',
      macX64Sig: 'mac_x64_sig'
    };
    for (const [k, dbKey] of Object.entries(allowed)) {
      if (typeof patch[k] === 'string') {
        stmt.run(dbKey, patch[k].trim().slice(0, 4000));
      }
    }
    const nextLatest = typeof patch.latestVersion === 'string' ? patch.latestVersion.trim() : prevCfg.latestVersion;
    const explicitPubDate = typeof patch.updaterPubDate === 'string' ? patch.updaterPubDate.trim() : '';
    if (!explicitPubDate && (!prevCfg.updaterPubDate || nextLatest !== prevCfg.latestVersion)) {
      stmt.run('updater_pub_date', new Date().toISOString());
    }
    return getConfig();
  }

  function utcToday() {
    return new Date().toISOString().slice(0, 10);
  }

  function getFreeDailyLimitSeconds() {
    const row = db.prepare("SELECT value FROM app_config WHERE key = 'free_daily_seconds'").get();
    const n = parseInt(row?.value || '', 10);
    return Number.isFinite(n) && n >= 60 ? n : 600;
  }

  const PLAN_CATALOG = {
    free: { id: 'free', label: 'Free', hours: 0, seconds: 600, neverExpires: false },
    standard: { id: 'standard', label: 'Standard', hours: 3, seconds: 10800, neverExpires: true },
    pro: { id: 'pro', label: 'Pro', hours: 7, seconds: 25200, neverExpires: true },
    pro_max: { id: 'pro_max', label: 'Pro Max', hours: 12, seconds: 43200, neverExpires: true }
  };

  function getUserQuota(userId, isAdmin) {
    const limitSeconds = getFreeDailyLimitSeconds();
    const day = utcToday();
    if (isAdmin) {
      return {
        planId: 'admin',
        planName: 'Admin',
        isPaid: false,
        neverExpires: true,
        day,
        limitSeconds,
        purchasedSeconds: 0,
        usedSeconds: 0,
        remainingSeconds: null,
        purchasedAt: null,
        unlimited: true,
        exhausted: false
      };
    }
    const planRow = db.prepare('SELECT plan_id, purchased_seconds, used_seconds, purchased_at FROM user_plans WHERE user_id = ?').get(String(userId));
    const rawPlanId = String(planRow?.plan_id || 'free');
    const purchasedSeconds = Math.max(0, Number(planRow?.purchased_seconds || 0));
    if (planRow && rawPlanId !== 'free' && purchasedSeconds > 0 && PLAN_CATALOG[rawPlanId]) {
      const meta = PLAN_CATALOG[rawPlanId];
      const usedSeconds = Math.max(0, Math.min(purchasedSeconds, Number(planRow.used_seconds || 0)));
      const remainingSeconds = Math.max(0, purchasedSeconds - usedSeconds);
      return {
        planId: meta.id,
        planName: meta.label,
        isPaid: true,
        neverExpires: true,
        day,
        limitSeconds: purchasedSeconds,
        purchasedSeconds,
        usedSeconds,
        remainingSeconds,
        purchasedAt: planRow.purchased_at || null,
        unlimited: false,
        exhausted: remainingSeconds <= 0
      };
    }
    const row = db.prepare('SELECT used_seconds FROM daily_usage WHERE user_id = ? AND day = ?').get(String(userId), day);
    const usedSeconds = Math.max(0, Number(row?.used_seconds || 0));
    const remainingSeconds = Math.max(0, limitSeconds - usedSeconds);
    return {
      planId: 'free',
      planName: 'Free',
      isPaid: false,
      neverExpires: false,
      day,
      limitSeconds,
      purchasedSeconds: 0,
      usedSeconds,
      remainingSeconds,
      purchasedAt: null,
      unlimited: false,
      exhausted: remainingSeconds <= 0
    };
  }

  function setUserPlan(userId, { planId = 'free', mode = 'set', customHours = null } = {}) {
    const id = String(planId || 'free').trim().toLowerCase();
    if (!PLAN_CATALOG[id]) throw new Error('Invalid planId');
    const now = new Date().toISOString();
    if (id === 'free' && mode !== 'add') {
      db.prepare(`
        INSERT INTO user_plans (user_id, plan_id, purchased_seconds, used_seconds, purchased_at, updated_at)
        VALUES (?, 'free', 0, 0, NULL, ?)
        ON CONFLICT(user_id) DO UPDATE SET
          plan_id = 'free',
          purchased_seconds = 0,
          used_seconds = 0,
          purchased_at = NULL,
          updated_at = excluded.updated_at
      `).run(String(userId), now);
      return getUserQuota(userId, false);
    }
    const meta = PLAN_CATALOG[id];
    const parsedCustom = customHours !== null && customHours !== undefined && customHours !== '' ? Number(customHours) : NaN;
    const grantSeconds = Number.isFinite(parsedCustom) && parsedCustom > 0
      ? Math.max(60, Math.min(360000, Math.round(parsedCustom * 3600)))
      : meta.seconds;
    if (mode === 'add') {
      const existing = db.prepare('SELECT plan_id, purchased_seconds, used_seconds, purchased_at FROM user_plans WHERE user_id = ?').get(String(userId));
      const prevPlan = existing && existing.plan_id !== 'free' ? existing.plan_id : id;
      const prevPurchased = existing && existing.plan_id !== 'free' ? Math.max(0, Number(existing.purchased_seconds || 0)) : 0;
      const prevUsed = existing && existing.plan_id !== 'free' ? Math.max(0, Number(existing.used_seconds || 0)) : 0;
      const nextPlan = id !== 'free' ? id : prevPlan;
      const purchasedAt = (existing && existing.purchased_at) || now;
      db.prepare(`
        INSERT INTO user_plans (user_id, plan_id, purchased_seconds, used_seconds, purchased_at, updated_at)
        VALUES (?, ?, ?, ?, ?, ?)
        ON CONFLICT(user_id) DO UPDATE SET
          plan_id = excluded.plan_id,
          purchased_seconds = excluded.purchased_seconds,
          used_seconds = excluded.used_seconds,
          purchased_at = excluded.purchased_at,
          updated_at = excluded.updated_at
      `).run(String(userId), nextPlan, prevPurchased + grantSeconds, prevUsed, purchasedAt, now);
      return getUserQuota(userId, false);
    }
    db.prepare(`
      INSERT INTO user_plans (user_id, plan_id, purchased_seconds, used_seconds, purchased_at, updated_at)
      VALUES (?, ?, ?, 0, ?, ?)
      ON CONFLICT(user_id) DO UPDATE SET
        plan_id = excluded.plan_id,
        purchased_seconds = excluded.purchased_seconds,
        used_seconds = 0,
        purchased_at = excluded.purchased_at,
        updated_at = excluded.updated_at
    `).run(String(userId), id, grantSeconds, now, now);
    return getUserQuota(userId, false);
  }

  function addUserUsageSeconds(userId, isAdmin, rawSeconds) {
    if (isAdmin) return getUserQuota(userId, true);
    const current = getUserQuota(userId, false);
    const add = Math.max(0, Math.min(300, Math.round(Number(rawSeconds) || 0)));
    if (add > 0) {
      const now = new Date().toISOString();
      if (current.isPaid) {
        db.prepare(`
          UPDATE user_plans
          SET used_seconds = MIN(purchased_seconds, used_seconds + ?), updated_at = ?
          WHERE user_id = ?
        `).run(add, now, String(userId));
      } else {
        const limitSeconds = current.limitSeconds;
        const day = utcToday();
        db.prepare(`
          INSERT INTO daily_usage (user_id, day, used_seconds, updated_at)
          VALUES (?, ?, ?, ?)
          ON CONFLICT(user_id, day) DO UPDATE SET
            used_seconds = MIN(?, daily_usage.used_seconds + excluded.used_seconds),
            updated_at = excluded.updated_at
        `).run(String(userId), day, Math.min(limitSeconds, add), now, limitSeconds);
      }
    }
    return getUserQuota(userId, false);
  }

  function findUserByEmail(email) {
    const clean = String(email || '').trim().toLowerCase();
    if (!clean) return null;
    return db.prepare(`
      SELECT u.*, (SELECT COUNT(*) FROM downloads d WHERE d.user_id = u.id) AS download_count
      FROM users u
      WHERE LOWER(u.email) = ?
      ORDER BY CASE WHEN u.provider = 'email' THEN 0 ELSE 1 END
      LIMIT 1
    `).get(clean) || null;
  }

  function createEmailUser({ email, name, passwordHash }) {
    const now = new Date().toISOString();
    const clean = String(email || '').trim().toLowerCase();
    const id = crypto.randomUUID();
    db.prepare(`
      INSERT INTO users (id, provider, provider_user_id, email, name, avatar_url, status, first_login_at, last_login_at, login_count)
      VALUES (?, 'email', ?, ?, ?, '', 'active', ?, ?, 1)
    `).run(id, clean, clean, String(name || '').trim() || clean.split('@')[0], now, now);
    db.prepare(`
      INSERT INTO auth_credentials (user_id, email, password_hash, created_at, updated_at)
      VALUES (?, ?, ?, ?, ?)
    `).run(id, clean, passwordHash, now, now);
    return getUserById(id);
  }

  function getPasswordHash(userId) {
    const row = db.prepare('SELECT password_hash FROM auth_credentials WHERE user_id = ?').get(String(userId));
    return row ? row.password_hash : null;
  }

  function recordUserLogin(userId) {
    const now = new Date().toISOString();
    db.prepare('UPDATE users SET last_login_at = ?, login_count = login_count + 1 WHERE id = ?').run(now, String(userId));
    return getUserById(userId);
  }

  function upsertOAuthUser({ provider, providerUserId, email, name, avatarUrl }) {
    const now = new Date().toISOString();
    const existing = db
      .prepare('SELECT * FROM users WHERE provider = ? AND provider_user_id = ?')
      .get(provider, String(providerUserId));

    if (existing) {
      db.prepare(`
        UPDATE users
        SET email = ?, name = ?, avatar_url = ?, last_login_at = ?, login_count = login_count + 1
        WHERE id = ?
      `).run(
        String(email || existing.email || '').trim().toLowerCase(),
        String(name || existing.name || '').trim(),
        String(avatarUrl || existing.avatar_url || '').trim(),
        now,
        existing.id
      );
      return getUserById(existing.id);
    }

    const id = crypto.randomUUID();
    db.prepare(`
      INSERT INTO users (id, provider, provider_user_id, email, name, avatar_url, status, first_login_at, last_login_at, login_count)
      VALUES (?, ?, ?, ?, ?, ?, 'active', ?, ?, 1)
    `).run(
      id,
      provider,
      String(providerUserId),
      String(email || '').trim().toLowerCase(),
      String(name || '').trim(),
      String(avatarUrl || '').trim(),
      now,
      now
    );
    return getUserById(id);
  }

  function getUserById(id) {
    if (!id) return null;
    const r = db.prepare(`
      SELECT u.*, (SELECT COUNT(*) FROM downloads d WHERE d.user_id = u.id) AS download_count
      FROM users u
      WHERE u.id = ?
    `).get(String(id));
    return r ? mapUser(r) : null;
  }

  const ONLINE_WINDOW_MS = 10 * 60 * 1000;

  function isUserOnline(lastSeenIso, nowMs = Date.now()) {
    if (!lastSeenIso) return false;
    const ts = Date.parse(lastSeenIso);
    return Number.isFinite(ts) && (nowMs - ts) <= ONLINE_WINDOW_MS;
  }

  function mapUser(r, adminEmails = null) {
    const email = String(r.email || '').toLowerCase();
    const desktopLastSeenAt = r.desktop_last_seen_at || '';
    return {
      id: r.id,
      provider: r.provider,
      providerUserId: r.provider_user_id,
      email: r.email,
      name: r.name,
      avatarUrl: r.avatar_url,
      status: r.status,
      isAdmin: adminEmails ? adminEmails.has(email) : false,
      isOnline: isUserOnline(desktopLastSeenAt),
      firstLoginAt: r.first_login_at,
      lastLoginAt: r.last_login_at,
      loginCount: Number(r.login_count || 0),
      desktopVersion: r.desktop_version || '',
      desktopOs: r.desktop_os || '',
      desktopLastSeenAt,
      downloadCount: Number(r.download_count || 0)
    };
  }

  function setUserStatus(id, status) {
    if (status !== 'active' && status !== 'blocked') {
      throw new Error('Invalid status');
    }
    const info = db.prepare('UPDATE users SET status = ? WHERE id = ?').run(status, String(id));
    if (info.changes === 0) return null;
    return getUserById(id);
  }

  function recordDesktopHeartbeat(id, version, os) {
    const now = new Date().toISOString();
    db.prepare(`
      UPDATE users
      SET desktop_version = ?, desktop_os = ?, desktop_last_seen_at = ?
      WHERE id = ?
    `).run(
      String(version || '').trim().slice(0, 64),
      String(os || '').trim().slice(0, 64),
      now,
      String(id)
    );
    return getUserById(id);
  }

  function recordDownload({ userId, platform, ipHash, userAgent, referer }) {
    const now = new Date().toISOString();
    const info = db.prepare(`
      INSERT INTO downloads (user_id, platform, ip_hash, user_agent, referer, created_at)
      VALUES (?, ?, ?, ?, ?, ?)
    `).run(
      userId || null,
      String(platform || ''),
      String(ipHash || '').slice(0, 32),
      String(userAgent || '').slice(0, 260),
      String(referer || '').slice(0, 260),
      now
    );
    return { id: Number(info.lastInsertRowid), createdAt: now };
  }

  function createOAuthState({ state, provider, flow, nextPath, desktopPort, desktopState }) {
    const cutoff = Date.now() - 15 * 60 * 1000;
    db.prepare('DELETE FROM oauth_states WHERE created_at_ms < ?').run(cutoff);
    db.prepare(`
      INSERT INTO oauth_states (state, provider, flow, next_path, desktop_port, desktop_state, created_at_ms)
      VALUES (?, ?, ?, ?, ?, ?, ?)
    `).run(
      state,
      provider,
      flow === 'desktop' ? 'desktop' : 'web',
      typeof nextPath === 'string' && nextPath.startsWith('/') && !nextPath.startsWith('//') ? nextPath : '/',
      Number.isInteger(desktopPort) ? desktopPort : null,
      desktopState ? String(desktopState).slice(0, 128) : null,
      Date.now()
    );
  }

  function consumeOAuthState(state, expectedProvider) {
    const row = db
      .prepare('SELECT * FROM oauth_states WHERE state = ? AND provider = ?')
      .get(String(state || ''), expectedProvider);
    if (!row) return null;
    db.prepare('DELETE FROM oauth_states WHERE state = ?').run(row.state);
    if (Date.now() - Number(row.created_at_ms) > 10 * 60 * 1000) return null;
    return {
      provider: row.provider,
      flow: row.flow,
      nextPath: row.next_path,
      desktopPort: row.desktop_port ? Number(row.desktop_port) : null,
      desktopState: row.desktop_state || ''
    };
  }

  function listUsers({ search = '', provider = '', status = '', includeAdmins = false, adminEmails = null } = {}) {
    const adminList = adminEmails ? Array.from(adminEmails).map((s) => s.toLowerCase()).filter(Boolean) : [];
    const clauses = [];
    const params = [];
    if (!includeAdmins && adminList.length) {
      clauses.push(`LOWER(u.email) NOT IN (${adminList.map(() => '?').join(',')})`);
      params.push(...adminList);
    }
    if (provider === 'google' || provider === 'github' || provider === 'email') {
      clauses.push('u.provider = ?');
      params.push(provider);
    }
    if (status === 'active' || status === 'blocked') {
      clauses.push('u.status = ?');
      params.push(status);
    }
    const q = String(search || '').trim().toLowerCase();
    if (q) {
      clauses.push('(LOWER(u.email) LIKE ? OR LOWER(u.name) LIKE ?)');
      params.push(`%${q}%`, `%${q}%`);
    }
    const where = clauses.length ? `WHERE ${clauses.join(' AND ')}` : '';
    const rows = db.prepare(`
      SELECT u.*, (SELECT COUNT(*) FROM downloads d WHERE d.user_id = u.id) AS download_count
      FROM users u
      ${where}
      ORDER BY u.last_login_at DESC
      LIMIT 500
    `).all(...params);
    return rows.map((r) => {
      const u = mapUser(r, adminEmails);
      return { ...u, quota: getUserQuota(u.id, u.isAdmin) };
    });
  }

  function listDownloads(limit = 150) {
    const safeLimit = Math.max(1, Math.min(1000, Number(limit) || 150));
    const rows = db.prepare(`
      SELECT d.id, d.platform, d.ip_hash, d.user_agent, d.referer, d.created_at,
             u.email AS user_email, u.name AS user_name, u.provider AS user_provider
      FROM downloads d
      LEFT JOIN users u ON u.id = d.user_id
      ORDER BY d.id DESC
      LIMIT ?
    `).all(safeLimit);
    return rows.map((r) => ({
      id: Number(r.id),
      platform: r.platform,
      ipHash: r.ip_hash,
      userAgent: r.user_agent,
      referer: r.referer,
      createdAt: r.created_at,
      userEmail: r.user_email || '',
      userName: r.user_name || '',
      userProvider: r.user_provider || ''
    }));
  }

  function getOverview(adminEmails = null) {
    const adminList = adminEmails ? Array.from(adminEmails).map((s) => s.toLowerCase()).filter(Boolean) : [];
    const exSql = adminList.length ? `LOWER(email) NOT IN (${adminList.map(() => '?').join(',')})` : '';
    const whereEx = exSql ? ` WHERE ${exSql}` : '';
    const andEx = exSql ? ` AND ${exSql}` : '';

    const totalDownloads = Number(db.prepare('SELECT COUNT(*) AS c FROM downloads').get().c || 0);
    const byPlatformRows = db.prepare('SELECT platform, COUNT(*) AS c FROM downloads GROUP BY platform').all();
    const downloadsByPlatform = { 'windows-exe': 0, 'windows-msi': 0, 'mac-dmg': 0 };
    for (const r of byPlatformRows) {
      downloadsByPlatform[r.platform] = Number(r.c || 0);
    }

    const totalUsers = Number(db.prepare(`SELECT COUNT(*) AS c FROM users${whereEx}`).get(...adminList).c || 0);
    const googleUsers = Number(db.prepare(`SELECT COUNT(*) AS c FROM users WHERE provider = 'google'${andEx}`).get(...adminList).c || 0);
    const githubUsers = Number(db.prepare(`SELECT COUNT(*) AS c FROM users WHERE provider = 'github'${andEx}`).get(...adminList).c || 0);
    const emailUsers = Number(db.prepare(`SELECT COUNT(*) AS c FROM users WHERE provider = 'email'${andEx}`).get(...adminList).c || 0);
    const blockedUsers = Number(db.prepare(`SELECT COUNT(*) AS c FROM users WHERE status = 'blocked'${andEx}`).get(...adminList).c || 0);
    const adminUsersCount = adminList.length
      ? Number(db.prepare(`SELECT COUNT(*) AS c FROM users WHERE LOWER(email) IN (${adminList.map(() => '?').join(',')})`).get(...adminList).c || 0)
      : 0;

    const nowMs = Date.now();
    const sinceNow = new Date(nowMs - ONLINE_WINDOW_MS).toISOString();
    const since24h = new Date(nowMs - 24 * 3600 * 1000).toISOString();
    const activeDesktopNow = Number(
      db.prepare(`SELECT COUNT(*) AS c FROM users WHERE status = 'active' AND desktop_last_seen_at >= ?${andEx}`).get(sinceNow, ...adminList).c || 0
    );
    const activeDesktop24h = Number(
      db.prepare(`SELECT COUNT(*) AS c FROM users WHERE desktop_last_seen_at >= ?${andEx}`).get(since24h, ...adminList).c || 0
    );

    const days = [];
    for (let i = 13; i >= 0; i--) {
      const d = new Date(nowMs - i * 86400 * 1000);
      days.push(d.toISOString().slice(0, 10));
    }
    const dlRows = db.prepare(`
      SELECT SUBSTR(created_at, 1, 10) AS day, COUNT(*) AS c
      FROM downloads
      WHERE created_at >= ?
      GROUP BY day
    `).all(days[0] + 'T00:00:00.000Z');
    const dlMap = Object.fromEntries(dlRows.map((r) => [r.day, Number(r.c || 0)]));

    const usrRows = db.prepare(`
      SELECT SUBSTR(first_login_at, 1, 10) AS day, COUNT(*) AS c
      FROM users
      WHERE first_login_at >= ?${andEx}
      GROUP BY day
    `).all(days[0] + 'T00:00:00.000Z', ...adminList);
    const usrMap = Object.fromEntries(usrRows.map((r) => [r.day, Number(r.c || 0)]));

    return {
      totalDownloads,
      downloadsByPlatform,
      totalUsers,
      googleUsers,
      githubUsers,
      emailUsers,
      blockedUsers,
      adminUsersCount,
      activeDesktopNow,
      activeDesktop24h,
      onlineWindowMinutes: Math.round(ONLINE_WINDOW_MS / 60000),
      daily: days.map((day) => ({
        day,
        downloads: dlMap[day] || 0,
        signups: usrMap[day] || 0
      })),
      appConfig: getConfig()
    };
  }

  function saveStorageToken(userId, { provider, encryptedToken, tokenKind = 'access', repoOwner = '', repoName = '', scope = '' }) {
    if (!userId || !encryptedToken) return;
    const now = new Date().toISOString();
    const existing = db.prepare('SELECT token_kind, encrypted_token FROM user_storage_tokens WHERE user_id = ?').get(String(userId));
    // Never overwrite a Google refresh token with a short-lived access token
    if (provider === 'google' && tokenKind !== 'refresh' && existing && existing.token_kind === 'refresh') {
      return;
    }
    db.prepare(`
      INSERT INTO user_storage_tokens (user_id, provider, encrypted_token, token_kind, repo_owner, repo_name, scope, updated_at)
      VALUES (?, ?, ?, ?, ?, ?, ?, ?)
      ON CONFLICT(user_id) DO UPDATE SET
        provider = excluded.provider,
        encrypted_token = excluded.encrypted_token,
        token_kind = excluded.token_kind,
        repo_owner = CASE WHEN excluded.repo_owner != '' THEN excluded.repo_owner ELSE user_storage_tokens.repo_owner END,
        repo_name = CASE WHEN excluded.repo_name != '' THEN excluded.repo_name ELSE user_storage_tokens.repo_name END,
        scope = excluded.scope,
        updated_at = excluded.updated_at
    `).run(String(userId), String(provider), String(encryptedToken), String(tokenKind), String(repoOwner || ''), String(repoName || ''), String(scope || ''), now);
  }

  function getStorageToken(userId) {
    if (!userId) return null;
    const row = db.prepare('SELECT * FROM user_storage_tokens WHERE user_id = ?').get(String(userId));
    return row || null;
  }

  function mapUserFile(r) {
    return {
      id: r.id,
      provider: r.provider,
      remoteId: r.remote_id,
      filename: r.filename,
      folder: r.folder === 'resume' ? 'resume' : 'doc',
      mimeType: r.mime_type || 'application/octet-stream',
      sizeBytes: Number(r.size_bytes || 0),
      sha256: r.sha256 || '',
      createdAt: r.created_at
    };
  }

  function listUserFiles(userId) {
    if (!userId) return [];
    return db.prepare('SELECT * FROM user_files WHERE user_id = ? ORDER BY created_at DESC').all(String(userId)).map(mapUserFile);
  }

  function getUserFileById(userId, fileId) {
    const row = db.prepare('SELECT * FROM user_files WHERE id = ? AND user_id = ? LIMIT 1').get(String(fileId), String(userId));
    return row ? mapUserFile(row) : null;
  }

  function getUserFileByName(userId, filename) {
    const row = db.prepare('SELECT * FROM user_files WHERE user_id = ? AND LOWER(filename) = LOWER(?) LIMIT 1').get(String(userId), String(filename));
    return row ? mapUserFile(row) : null;
  }

  function upsertUserFile(userId, { id, provider, remoteId, filename, folder, mimeType, sizeBytes, sha256 }) {
    const now = new Date().toISOString();
    const normFolder = folder === 'resume' ? 'resume' : 'doc';
    db.prepare(`
      INSERT INTO user_files (id, user_id, provider, remote_id, filename, folder, mime_type, size_bytes, sha256, created_at)
      VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
      ON CONFLICT(id) DO UPDATE SET
        remote_id = excluded.remote_id,
        filename = excluded.filename,
        folder = excluded.folder,
        mime_type = excluded.mime_type,
        size_bytes = excluded.size_bytes,
        sha256 = excluded.sha256,
        created_at = excluded.created_at
    `).run(String(id), String(userId), String(provider), String(remoteId), String(filename), normFolder, String(mimeType || 'application/octet-stream'), Number(sizeBytes || 0), String(sha256 || ''), now);
    return getUserFileById(userId, id);
  }

  function deleteUserFileRow(userId, fileId) {
    db.prepare('DELETE FROM user_files WHERE id = ? AND user_id = ?').run(String(fileId), String(userId));
  }

  return {
    db,
    getConfig,
    updateConfig,
    upsertOAuthUser,
    findUserByEmail,
    createEmailUser,
    getPasswordHash,
    recordUserLogin,
    getUserQuota,
    setUserPlan,
    addUserUsageSeconds,
    saveStorageToken,
    getStorageToken,
    listUserFiles,
    getUserFileById,
    getUserFileByName,
    upsertUserFile,
    deleteUserFileRow,
    getUserById,
    setUserStatus,
    recordDesktopHeartbeat,
    recordDownload,
    createOAuthState,
    consumeOAuthState,
    listUsers,
    listDownloads,
    getOverview,
    listLlmModels,
    getLlmCatalogConfig,
    saveLlmCatalog,
    addDiscoveredLlmModels,
    buildLlmCatalogPayload,
    checkModelAccess,
    isModelEnabled,
    close: () => db.close()
  };
}

module.exports = { createPortalDb };
