// Talently AI — Cloudflare Workers + D1 SQLite Auth, Tracked Downloads & Admin Portal
// Reuses ../portal/public/ (index.html, admin.html, assets/talently-logo.png) via Wrangler [assets].

const USER_COOKIE = 'talently_session';
const ADMIN_COOKIE = 'talently_admin';
const ONLINE_WINDOW_MS = 10 * 60 * 1000;
const FREE_DAILY_SECONDS_DEFAULT = 600;
const PBKDF2_ITERS = 100000;
const PLAN_CATALOG = {
  free: { id: 'free', label: 'Free', hours: 0, seconds: 600, neverExpires: false },
  standard: { id: 'standard', label: 'Standard', hours: 3, seconds: 10800, neverExpires: true },
  pro: { id: 'pro', label: 'Pro', hours: 7, seconds: 25200, neverExpires: true },
  pro_max: { id: 'pro_max', label: 'Pro Max', hours: 12, seconds: 43200, neverExpires: true }
};
const LLM_PROVIDER_ENV_KEY = {
  chatgpt: 'OPENAI_API_KEY',
  gemini: 'GEMINI_API_KEY',
  gemini2: 'GEMINI_API_KEY',
  deepseek: 'DEEPSEEK_API_KEY',
  sarvam: 'SARVAM_API_KEY',
  cerebras: 'CEREBRAS_API_KEY',
  groq: 'GROQ_API_KEY'
};
const SAFE_MODEL_ID_RE = /^[a-zA-Z0-9._:/-]{1,140}$/;

function getCloudKeysSummary(env) {
  const providers = [];
  for (const [prov, envName] of Object.entries(LLM_PROVIDER_ENV_KEY)) {
    if (String(env?.[envName] || '').trim()) providers.push(prov);
  }
  const stt = [];
  if (String(env?.DEEPGRAM_API_KEY || '').trim()) stt.push('deepgram');
  if (String(env?.GEMINI_API_KEY || '').trim()) stt.push('gemini');
  return { providers, stt };
}

function buildUpstreamLlmSpec(provider, model, { responsesApi = false, stream = true } = {}, env = {}) {
  const p = String(provider || '').trim().toLowerCase();
  const m = String(model || '').trim();
  const envName = LLM_PROVIDER_ENV_KEY[p];
  if (!envName) return { error: 'Unsupported provider', status: 400, code: 'UNSUPPORTED_PROVIDER' };
  if (!SAFE_MODEL_ID_RE.test(m) || m.includes('..')) {
    return { error: 'Invalid model identifier', status: 400, code: 'INVALID_MODEL' };
  }
  const apiKey = String(env?.[envName] || '').trim();
  if (!apiKey) {
    return { error: `Cloud key for ${p} is not configured on the server.`, status: 503, code: 'PROVIDER_KEY_NOT_CONFIGURED' };
  }
  if (p === 'gemini' || p === 'gemini2') {
    const action = stream ? 'streamGenerateContent?alt=sse' : 'generateContent';
    return {
      url: `https://generativelanguage.googleapis.com/v1beta/models/${encodeURIComponent(m)}:${action}`,
      headers: {
        'Content-Type': 'application/json',
        'x-goog-api-key': apiKey
      }
    };
  }
  const urlMap = {
    groq: 'https://api.groq.com/openai/v1/chat/completions',
    cerebras: 'https://api.cerebras.ai/v1/chat/completions',
    deepseek: 'https://api.deepseek.com/chat/completions',
    sarvam: 'https://api.sarvam.ai/v1/chat/completions',
    chatgpt: responsesApi ? 'https://api.openai.com/v1/responses' : 'https://api.openai.com/v1/chat/completions'
  };
  return {
    url: urlMap[p],
    headers: {
      'Content-Type': 'application/json',
      Authorization: `Bearer ${apiKey}`
    }
  };
}

function normalizeTierAccess(v) {
  const s = String(v || '').trim().toLowerCase();
  if (s === 'paid' || s === 'free') return s;
  return 'all';
}

async function checkModelAccessForUser(db, provider, model, isPaid) {
  await ensureLlmCatalogReady(db);
  const p = String(provider || '').trim().toLowerCase();
  const m = String(model || '').trim();
  const row = await db.prepare('SELECT enabled, tier_access FROM llm_models WHERE provider = ? AND model_id = ? LIMIT 1')
    .bind(p, m).first();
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

function bytesToHex(bytes) {
  return Array.from(bytes).map((b) => b.toString(16).padStart(2, '0')).join('');
}

function hexToBytes(hex) {
  const clean = String(hex || '').trim();
  if (clean.length % 2 !== 0) return new Uint8Array(0);
  const out = new Uint8Array(clean.length / 2);
  for (let i = 0; i < out.length; i++) out[i] = parseInt(clean.slice(i * 2, i * 2 + 2), 16) || 0;
  return out;
}

async function hashPassword(password) {
  const salt = new Uint8Array(16);
  crypto.getRandomValues(salt);
  const key = await crypto.subtle.importKey('raw', encoder.encode(String(password)), 'PBKDF2', false, ['deriveBits']);
  const bits = await crypto.subtle.deriveBits({ name: 'PBKDF2', hash: 'SHA-256', salt, iterations: PBKDF2_ITERS }, key, 256);
  return `pbkdf2$${PBKDF2_ITERS}$${bytesToHex(salt)}$${bytesToHex(new Uint8Array(bits))}`;
}

async function verifyPassword(password, stored) {
  const parts = String(stored || '').split('$');
  if (parts.length !== 4 || parts[0] !== 'pbkdf2') return false;
  const iters = parseInt(parts[1], 10);
  if (!Number.isInteger(iters) || iters < 1000 || iters > 200000) return false;
  const salt = hexToBytes(parts[2]);
  if (salt.length < 8) return false;
  const key = await crypto.subtle.importKey('raw', encoder.encode(String(password)), 'PBKDF2', false, ['deriveBits']);
  const bits = await crypto.subtle.deriveBits({ name: 'PBKDF2', hash: 'SHA-256', salt, iterations: iters }, key, 256);
  return constantTimeEqual(bytesToHex(new Uint8Array(bits)), parts[3]);
}

function isValidEmail(email) {
  return /^[^\s@]+@[^\s@]+\.[^\s@]+$/.test(String(email || '').trim());
}

function utcToday() {
  return new Date().toISOString().slice(0, 10);
}

async function ensureAuthAndQuotaReady(db) {
  await db.prepare(`
    CREATE TABLE IF NOT EXISTS auth_credentials (
      user_id TEXT PRIMARY KEY,
      email TEXT NOT NULL UNIQUE,
      password_hash TEXT NOT NULL,
      created_at TEXT NOT NULL,
      updated_at TEXT NOT NULL,
      FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
    )
  `).run();
  await db.prepare(`
    CREATE TABLE IF NOT EXISTS daily_usage (
      user_id TEXT NOT NULL,
      day TEXT NOT NULL,
      used_seconds INTEGER NOT NULL DEFAULT 0,
      updated_at TEXT NOT NULL,
      PRIMARY KEY (user_id, day),
      FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
    )
  `).run();
  await db.prepare(`
    CREATE TABLE IF NOT EXISTS user_plans (
      user_id TEXT PRIMARY KEY,
      plan_id TEXT NOT NULL DEFAULT 'free',
      purchased_seconds INTEGER NOT NULL DEFAULT 0,
      used_seconds INTEGER NOT NULL DEFAULT 0,
      purchased_at TEXT NULL,
      updated_at TEXT NOT NULL,
      FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
    )
  `).run();
  await db.prepare("INSERT OR IGNORE INTO app_config (key, value) VALUES ('free_daily_seconds', '600')").run();
}

async function getFreeDailyLimitSeconds(db) {
  await ensureAuthAndQuotaReady(db);
  const row = await db.prepare("SELECT value FROM app_config WHERE key = 'free_daily_seconds'").first();
  const n = parseInt(row?.value || '', 10);
  return Number.isFinite(n) && n >= 60 ? n : FREE_DAILY_SECONDS_DEFAULT;
}

async function getUserQuota(db, userId, isAdmin) {
  const limitSeconds = await getFreeDailyLimitSeconds(db);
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
  const planRow = await db.prepare('SELECT plan_id, purchased_seconds, used_seconds, purchased_at FROM user_plans WHERE user_id = ?').bind(String(userId)).first();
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
  const row = await db.prepare('SELECT used_seconds FROM daily_usage WHERE user_id = ? AND day = ?').bind(String(userId), day).first();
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

async function setUserPlan(db, userId, { planId = 'free', mode = 'set', customHours = null } = {}) {
  await ensureAuthAndQuotaReady(db);
  const id = String(planId || 'free').trim().toLowerCase();
  if (!PLAN_CATALOG[id]) throw new Error('Invalid planId');
  const now = new Date().toISOString();
  if (id === 'free' && mode !== 'add') {
    await db.prepare(`
      INSERT INTO user_plans (user_id, plan_id, purchased_seconds, used_seconds, purchased_at, updated_at)
      VALUES (?, 'free', 0, 0, NULL, ?)
      ON CONFLICT(user_id) DO UPDATE SET
        plan_id = 'free',
        purchased_seconds = 0,
        used_seconds = 0,
        purchased_at = NULL,
        updated_at = excluded.updated_at
    `).bind(String(userId), now).run();
    return getUserQuota(db, userId, false);
  }
  const meta = PLAN_CATALOG[id];
  const parsedCustom = customHours !== null && customHours !== undefined && customHours !== '' ? Number(customHours) : NaN;
  const grantSeconds = Number.isFinite(parsedCustom) && parsedCustom > 0
    ? Math.max(60, Math.min(360000, Math.round(parsedCustom * 3600)))
    : meta.seconds;
  if (mode === 'add') {
    const existing = await db.prepare('SELECT plan_id, purchased_seconds, used_seconds, purchased_at FROM user_plans WHERE user_id = ?').bind(String(userId)).first();
    const prevPlan = existing && existing.plan_id !== 'free' ? existing.plan_id : id;
    const prevPurchased = existing && existing.plan_id !== 'free' ? Math.max(0, Number(existing.purchased_seconds || 0)) : 0;
    const prevUsed = existing && existing.plan_id !== 'free' ? Math.max(0, Number(existing.used_seconds || 0)) : 0;
    const nextPlan = id !== 'free' ? id : prevPlan;
    const purchasedAt = (existing && existing.purchased_at) || now;
    await db.prepare(`
      INSERT INTO user_plans (user_id, plan_id, purchased_seconds, used_seconds, purchased_at, updated_at)
      VALUES (?, ?, ?, ?, ?, ?)
      ON CONFLICT(user_id) DO UPDATE SET
        plan_id = excluded.plan_id,
        purchased_seconds = excluded.purchased_seconds,
        used_seconds = excluded.used_seconds,
        purchased_at = excluded.purchased_at,
        updated_at = excluded.updated_at
    `).bind(String(userId), nextPlan, prevPurchased + grantSeconds, prevUsed, purchasedAt, now).run();
    return getUserQuota(db, userId, false);
  }
  await db.prepare(`
    INSERT INTO user_plans (user_id, plan_id, purchased_seconds, used_seconds, purchased_at, updated_at)
    VALUES (?, ?, ?, 0, ?, ?)
    ON CONFLICT(user_id) DO UPDATE SET
      plan_id = excluded.plan_id,
      purchased_seconds = excluded.purchased_seconds,
      used_seconds = 0,
      purchased_at = excluded.purchased_at,
      updated_at = excluded.updated_at
  `).bind(String(userId), id, grantSeconds, now, now).run();
  return getUserQuota(db, userId, false);
}

async function addUserUsageSeconds(db, userId, isAdmin, rawSeconds) {
  if (isAdmin) return getUserQuota(db, userId, true);
  const current = await getUserQuota(db, userId, false);
  const add = Math.max(0, Math.min(300, Math.round(Number(rawSeconds) || 0)));
  if (add > 0) {
    const now = new Date().toISOString();
    if (current.isPaid) {
      await db.prepare(`
        UPDATE user_plans
        SET used_seconds = MIN(purchased_seconds, used_seconds + ?), updated_at = ?
        WHERE user_id = ?
      `).bind(add, now, String(userId)).run();
    } else {
      const limitSeconds = current.limitSeconds;
      const day = utcToday();
      await db.prepare(`
        INSERT INTO daily_usage (user_id, day, used_seconds, updated_at)
        VALUES (?, ?, ?, ?)
        ON CONFLICT(user_id, day) DO UPDATE SET
          used_seconds = MIN(?, daily_usage.used_seconds + excluded.used_seconds),
          updated_at = excluded.updated_at
      `).bind(String(userId), day, Math.min(limitSeconds, add), now, limitSeconds).run();
    }
  }
  return getUserQuota(db, userId, false);
}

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

const encoder = new TextEncoder();
const decoder = new TextDecoder();

function b64uFromBytes(bytes) {
  let bin = '';
  for (let i = 0; i < bytes.length; i++) bin += String.fromCharCode(bytes[i]);
  return btoa(bin).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/g, '');
}

function bytesFromB64u(str) {
  const norm = String(str || '').replace(/-/g, '+').replace(/_/g, '/');
  const padded = norm + '='.repeat((4 - (norm.length % 4)) % 4);
  const bin = atob(padded);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
  return out;
}

function constantTimeEqual(a, b) {
  const ba = encoder.encode(String(a || ''));
  const bb = encoder.encode(String(b || ''));
  if (ba.length !== bb.length || ba.length === 0) return false;
  let diff = 0;
  for (let i = 0; i < ba.length; i++) diff |= ba[i] ^ bb[i];
  return diff === 0;
}

function randomToken(numBytes = 24) {
  const arr = new Uint8Array(numBytes);
  crypto.getRandomValues(arr);
  return b64uFromBytes(arr);
}

async function importHmacKey(secret) {
  return crypto.subtle.importKey(
    'raw',
    encoder.encode(String(secret)),
    { name: 'HMAC', hash: 'SHA-256' },
    false,
    ['sign', 'verify']
  );
}

export async function createJwt(payload, secret, ttlSeconds = 60 * 60 * 24 * 30) {
  const nowSec = Math.floor(Date.now() / 1000);
  const header = b64uFromBytes(encoder.encode(JSON.stringify({ alg: 'HS256', typ: 'JWT' })));
  const body = b64uFromBytes(encoder.encode(JSON.stringify({ ...payload, iat: nowSec, exp: nowSec + ttlSeconds })));
  const unsigned = `${header}.${body}`;
  const key = await importHmacKey(secret);
  const sig = await crypto.subtle.sign('HMAC', key, encoder.encode(unsigned));
  return `${unsigned}.${b64uFromBytes(new Uint8Array(sig))}`;
}

export async function verifyJwt(token, secret) {
  if (!token || typeof token !== 'string') return null;
  const parts = token.split('.');
  if (parts.length !== 3) return null;
  const [h, p, s] = parts;
  try {
    const key = await importHmacKey(secret);
    const sigBytes = bytesFromB64u(s);
    const ok = await crypto.subtle.verify('HMAC', key, sigBytes, encoder.encode(`${h}.${p}`));
    if (!ok) return null;
    const payload = JSON.parse(decoder.decode(bytesFromB64u(p)));
    if (payload.exp && Math.floor(Date.now() / 1000) > Number(payload.exp)) return null;
    return payload;
  } catch {
    return null;
  }
}

async function hashIp(ip, salt) {
  if (!ip) return '';
  const digest = await crypto.subtle.digest('SHA-256', encoder.encode(`${salt}:${ip}`));
  return Array.from(new Uint8Array(digest)).slice(0, 8).map((b) => b.toString(16).padStart(2, '0')).join('');
}

function parseCookies(cookieHeader) {
  const out = {};
  if (!cookieHeader) return out;
  for (const part of String(cookieHeader).split(';')) {
    const idx = part.indexOf('=');
    if (idx <= 0) continue;
    const k = part.slice(0, idx).trim();
    const v = part.slice(idx + 1).trim();
    try { out[k] = decodeURIComponent(v); } catch { out[k] = v; }
  }
  return out;
}

function buildCookie(name, value, { maxAge = 60 * 60 * 24 * 30, secure = true } = {}) {
  const parts = [`${name}=${encodeURIComponent(value)}`, 'Path=/', 'HttpOnly', 'SameSite=Lax', `Max-Age=${maxAge}`];
  if (secure) parts.push('Secure');
  return parts.join('; ');
}

function compareSemver(a, b) {
  const pa = String(a || '0.0.0').replace(/^v/i, '').split('.').map((n) => parseInt(n, 10) || 0);
  const pb = String(b || '0.0.0').replace(/^v/i, '').split('.').map((n) => parseInt(n, 10) || 0);
  for (let i = 0; i < 3; i++) {
    const da = pa[i] || 0;
    const db = pb[i] || 0;
    if (da > db) return 1;
    if (da < db) return -1;
  }
  return 0;
}

function csvCell(val) {
  const raw = String(val ?? '');
  const neutralized = /^[=+\-@\t\r]/.test(raw) ? `'${raw}` : raw;
  return `"${neutralized.replace(/"/g, '""')}"`;
}

function escHtml(s) {
  return String(s || '')
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;');
}

function jsonResp(data, status = 200, extraHeaders = {}) {
  const headers = new Headers({
    'Content-Type': 'application/json; charset=utf-8',
    'X-Content-Type-Options': 'nosniff',
    'Cache-Control': 'no-store'
  });
  for (const [k, v] of Object.entries(extraHeaders)) {
    if (Array.isArray(v)) v.forEach((x) => headers.append(k, x));
    else headers.set(k, v);
  }
  return new Response(JSON.stringify(data), { status, headers });
}

function htmlResp(html, status = 200) {
  return new Response(html, {
    status,
    headers: {
      'Content-Type': 'text/html; charset=utf-8',
      'X-Content-Type-Options': 'nosniff',
      'X-Frame-Options': 'DENY',
      'Referrer-Policy': 'strict-origin-when-cross-origin'
    }
  });
}

function redirectResp(location, setCookies = []) {
  const headers = new Headers({ Location: location, 'Cache-Control': 'no-store' });
  for (const c of setCookies) headers.append('Set-Cookie', c);
  return new Response(null, { status: 302, headers });
}

function messagePage(title, bodyHtml, linkHref = '/', linkText = '← Back to Talently AI') {
  return `<!DOCTYPE html><html lang="en"><head><meta charset="UTF-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>${escHtml(title)} — Talently AI</title>
<style>body{margin:0;min-height:100vh;display:flex;align-items:center;justify-content:center;background:#070a10;color:#f1f5f9;font-family:-apple-system,BlinkMacSystemFont,'Segoe UI',sans-serif;padding:24px;}
.card{max-width:480px;width:100%;background:#0f1623;border:1px solid #243045;border-radius:16px;padding:28px;box-shadow:0 20px 60px rgba(0,0,0,.5);}
h1{font-size:20px;margin:0 0 10px;}p{color:#94a3b8;font-size:14px;line-height:1.6;margin:0 0 18px;}
code{background:#1e293b;color:#67e8f9;padding:2px 6px;border-radius:5px;font-size:12.5px;}
a.btn{display:inline-block;background:#10b981;color:#042f2e;font-weight:700;text-decoration:none;padding:10px 16px;border-radius:10px;font-size:13.5px;}</style>
</head><body><div class="card"><h1>${escHtml(title)}</h1>${bodyHtml}<a class="btn" href="${escHtml(linkHref)}">${escHtml(linkText)}</a></div></body></html>`;
}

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

async function getConfig(db, env) {
  const { results } = await db.prepare('SELECT key, value FROM app_config').all();
  const map = {};
  for (const r of results || []) map[r.key] = r.value;
  return {
    latestVersion: map.latest_version || env.LATEST_VERSION || '2.0.0',
    minRequiredVersion: map.min_required_version || env.MIN_REQUIRED_VERSION || '2.0.0',
    releaseNotes: map.release_notes || '',
    updaterPubDate: map.updater_pub_date || '',
    winExeUrl: map.win_exe_url || env.WIN_EXE_URL || '',
    winMsiUrl: map.win_msi_url || env.WIN_MSI_URL || '',
    winArm64Url: map.win_arm64_url || env.WIN_ARM64_URL || '',
    macDmgUrl: map.mac_dmg_url || env.MAC_DMG_URL || '',
    macUpdaterUrl: map.mac_updater_url || env.MAC_UPDATER_URL || '',
    winX64Sig: map.win_x64_sig || '',
    winArm64Sig: map.win_arm64_sig || '',
    macArm64Sig: map.mac_arm64_sig || '',
    macX64Sig: map.mac_x64_sig || ''
  };
}

function buildTauriUpdaterPayload(cfg, target, arch, currentVersion) {
  if (compareSemver(cfg.latestVersion, currentVersion) <= 0) return null;
  const platKey = `${String(target || '').toLowerCase()}-${String(arch || '').toLowerCase()}`;
  const platMap = {
    'windows-x86_64': { url: cfg.winExeUrl, signature: cfg.winX64Sig },
    'windows-aarch64': { url: cfg.winArm64Url, signature: cfg.winArm64Sig },
    'darwin-aarch64': { url: cfg.macUpdaterUrl || cfg.macDmgUrl, signature: cfg.macArm64Sig },
    'darwin-x86_64': { url: cfg.macUpdaterUrl || cfg.macDmgUrl, signature: cfg.macX64Sig }
  };
  const entry = platMap[platKey];
  if (!entry) return null;
  const artifactUrl = String(entry.url || '').trim();
  const signature = String(entry.signature || '').trim();
  if (!artifactUrl || !(artifactUrl.startsWith('https://') || artifactUrl.startsWith('http://')) || !signature) {
    return null;
  }
  return {
    version: String(cfg.latestVersion).replace(/^v/i, '').trim(),
    notes: String(cfg.releaseNotes || ''),
    pub_date: String(cfg.updaterPubDate || new Date().toISOString()),
    platforms: {
      [platKey]: {
        url: artifactUrl,
        signature
      }
    }
  };
}

async function getUserById(db, id, adminEmails = null) {
  if (!id) return null;
  const row = await db.prepare(`
    SELECT u.*, (SELECT COUNT(*) FROM downloads d WHERE d.user_id = u.id) AS download_count
    FROM users u WHERE u.id = ?
  `).bind(String(id)).first();
  return row ? mapUser(row, adminEmails) : null;
}

// ── Admin-curated LLM model catalog ─────────────────────────────────────────
// D1 only allows one statement per prepare(), so the ensure/seed steps are split.
const llmTierMigratedDbs = new WeakSet();

async function ensureLlmCatalogReady(db) {
  await db.prepare(`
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
    )
  `).run();
  if (!llmTierMigratedDbs.has(db)) {
    try {
      await db.prepare("ALTER TABLE llm_models ADD COLUMN tier_access TEXT NOT NULL DEFAULT 'all'").run();
    } catch (_) { /* column already exists */ }
    llmTierMigratedDbs.add(db);
  }
  await db.prepare("INSERT OR IGNORE INTO app_config (key, value) VALUES ('llm_auto_enable_new', 'true')").run();
  await db.prepare("INSERT OR IGNORE INTO app_config (key, value) VALUES ('llm_catalog_updated_at', '')").run();
  const row = await db.prepare('SELECT COUNT(*) AS c FROM llm_models').first();
  if (Number(row?.c || 0) > 0) return;
  const now = new Date().toISOString();
  for (const m of BUILTIN_LLM_MODELS) {
    await db.prepare(`
      INSERT OR IGNORE INTO llm_models (provider, model_id, label, enabled, tier_access, source, created_at, updated_at)
      VALUES (?, ?, ?, 1, 'all', 'builtin', ?, ?)
    `).bind(m.provider, m.id, m.label, now, now).run();
  }
  await db.prepare("INSERT INTO app_config (key, value) VALUES ('llm_catalog_updated_at', ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value")
    .bind(new Date().toISOString()).run();
}

function mapLlmModelRow(r) {
  return {
    provider: r.provider,
    id: r.model_id,
    label: r.label || r.model_id,
    enabled: Number(r.enabled) === 1,
    tierAccess: normalizeTierAccess(r.tier_access),
    source: r.source || 'builtin'
  };
}

async function getLlmCatalogConfig(db) {
  const { results } = await db.prepare("SELECT key, value FROM app_config WHERE key IN ('llm_auto_enable_new', 'llm_catalog_updated_at')").all();
  const map = {};
  for (const r of results || []) {
    map[r.key === 'llm_auto_enable_new' ? 'auto' : 'updated'] = r.value;
  }
  return {
    autoEnableNew: (map.auto ?? 'true') === 'true',
    updatedAt: map.updated || ''
  };
}

async function buildLlmCatalogPayload(db, { adminView, cloudProviders = null, userTier = null } = {}) {
  await ensureLlmCatalogReady(db);
  const { results } = await db.prepare('SELECT * FROM llm_models ORDER BY provider ASC, id ASC').all();
  const cfg = await getLlmCatalogConfig(db);
  const all = (results || []).map(mapLlmModelRow);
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
      id: m.id,
      label: m.label,
      enabled: adminView ? m.enabled : true,
      tierAccess: m.tierAccess,
      locked: Boolean(!adminView && tierFilter === 'free' && m.tierAccess === 'paid'),
      source: m.source
    }))
  };
}

async function saveLlmCatalog(db, { models = [], remove = [], autoEnableNew = null } = {}) {
  await ensureLlmCatalogReady(db);
  const now = new Date().toISOString();
  let changed = 0;
  for (const m of models) {
    const provider = String(m.provider || '').trim().toLowerCase().slice(0, 40);
    const modelId = String(m.id || '').trim().slice(0, 120);
    if (!provider || !modelId) continue;
    const hasTier = m.tierAccess !== undefined || m.tier_access !== undefined;
    const tierAccess = normalizeTierAccess(m.tierAccess ?? m.tier_access);
    const info = await db.prepare(`
      INSERT INTO llm_models (provider, model_id, label, enabled, tier_access, source, created_at, updated_at)
      VALUES (?, ?, ?, ?, ?, 'custom', ?, ?)
      ON CONFLICT(provider, model_id) DO UPDATE SET
        label = CASE WHEN excluded.label != '' THEN excluded.label ELSE llm_models.label END,
        enabled = excluded.enabled,
        tier_access = CASE WHEN ? = 1 THEN excluded.tier_access ELSE llm_models.tier_access END,
        source = CASE WHEN llm_models.source = 'builtin' THEN llm_models.source ELSE excluded.source END,
        updated_at = excluded.updated_at
    `).bind(
      provider,
      modelId,
      String(m.label || '').trim().slice(0, 160),
      m.enabled === false ? 0 : 1,
      tierAccess,
      now,
      now,
      hasTier ? 1 : 0
    ).run();
    changed += Number(info?.meta?.changes || 0);
  }
  for (const r of remove) {
    const provider = String(r.provider || '').trim().toLowerCase();
    const modelId = String(r.id || '').trim();
    if (!provider || !modelId) continue;
    const info = await db.prepare('DELETE FROM llm_models WHERE provider = ? AND model_id = ?')
      .bind(provider, modelId).run();
    changed += Number(info?.meta?.changes || 0);
  }
  if (autoEnableNew === true || autoEnableNew === false) {
    await db.prepare("INSERT INTO app_config (key, value) VALUES ('llm_auto_enable_new', ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value")
      .bind(autoEnableNew ? 'true' : 'false').run();
    changed += 1;
  }
  if (changed > 0) {
    await db.prepare("INSERT INTO app_config (key, value) VALUES ('llm_catalog_updated_at', ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value")
      .bind(new Date().toISOString()).run();
  }
  return buildLlmCatalogPayload(db, { adminView: true });
}

async function addDiscoveredLlmModels(db, models = []) {
  await ensureLlmCatalogReady(db);
  const cfg = await getLlmCatalogConfig(db);
  const now = new Date().toISOString();
  let added = 0;
  for (const m of models) {
    const provider = String(m.provider || '').trim().toLowerCase().slice(0, 40);
    const modelId = String(m.id || '').trim().slice(0, 120);
    if (!provider || !modelId) continue;
    const info = await db.prepare(`
      INSERT OR IGNORE INTO llm_models (provider, model_id, label, enabled, source, created_at, updated_at)
      VALUES (?, ?, ?, ?, 'discovered', ?, ?)
    `).bind(
      provider,
      modelId,
      String(m.label || modelId).trim().slice(0, 160),
      cfg.autoEnableNew ? 1 : 0,
      now,
      now
    ).run();
    added += Number(info?.meta?.changes || 0);
  }
  if (added > 0) {
    await db.prepare("INSERT INTO app_config (key, value) VALUES ('llm_catalog_updated_at', ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value")
      .bind(new Date().toISOString()).run();
  }
  const payload = await buildLlmCatalogPayload(db, { adminView: true });
  return { added, ...payload };
}

async function upsertOAuthUser(db, { provider, providerUserId, email, name, avatarUrl }) {
  const now = new Date().toISOString();
  const existing = await db.prepare('SELECT id, email, name, avatar_url FROM users WHERE provider = ? AND provider_user_id = ?')
    .bind(provider, String(providerUserId)).first();
  if (existing) {
    await db.prepare(`
      UPDATE users SET email = ?, name = ?, avatar_url = ?, last_login_at = ?, login_count = login_count + 1 WHERE id = ?
    `).bind(
      String(email || existing.email || '').trim().toLowerCase(),
      String(name || existing.name || '').trim(),
      String(avatarUrl || existing.avatar_url || '').trim(),
      now,
      existing.id
    ).run();
    return getUserById(db, existing.id);
  }
  const id = crypto.randomUUID();
  await db.prepare(`
    INSERT INTO users (id, provider, provider_user_id, email, name, avatar_url, status, first_login_at, last_login_at, login_count)
    VALUES (?, ?, ?, ?, ?, ?, 'active', ?, ?, 1)
  `).bind(
    id,
    provider,
    String(providerUserId),
    String(email || '').trim().toLowerCase(),
    String(name || '').trim(),
    String(avatarUrl || '').trim(),
    now,
    now
  ).run();
  return getUserById(db, id);
}

async function exchangeGoogleCode(fetchImpl, { code, clientId, clientSecret, redirectUri }) {
  const tokenRes = await fetchImpl('https://oauth2.googleapis.com/token', {
    method: 'POST',
    headers: { 'Content-Type': 'application/x-www-form-urlencoded' },
    body: new URLSearchParams({ code, client_id: clientId, client_secret: clientSecret, redirect_uri: redirectUri, grant_type: 'authorization_code' })
  });
  if (!tokenRes.ok) throw new Error(`Google token exchange failed (HTTP ${tokenRes.status})`);
  const tok = await tokenRes.json();
  const profileRes = await fetchImpl('https://openidconnect.googleapis.com/v1/userinfo', {
    headers: { Authorization: `Bearer ${tok.access_token}` }
  });
  if (!profileRes.ok) throw new Error(`Google profile lookup failed (HTTP ${profileRes.status})`);
  const profile = await profileRes.json();
  if (!profile.sub || !profile.email) throw new Error('Google account did not return an email address.');
  return {
    provider: 'google',
    providerUserId: String(profile.sub),
    email: String(profile.email).toLowerCase(),
    name: String(profile.name || profile.email.split('@')[0]),
    avatarUrl: String(profile.picture || '')
  };
}

async function exchangeGitHubCode(fetchImpl, { code, clientId, clientSecret, redirectUri }) {
  const tokenRes = await fetchImpl('https://github.com/login/oauth/access_token', {
    method: 'POST',
    headers: { Accept: 'application/json', 'Content-Type': 'application/json', 'User-Agent': 'Talently-AI-Portal' },
    body: JSON.stringify({ client_id: clientId, client_secret: clientSecret, code, redirect_uri: redirectUri })
  });
  if (!tokenRes.ok) throw new Error(`GitHub token exchange failed (HTTP ${tokenRes.status})`);
  const tok = await tokenRes.json();
  if (!tok.access_token) throw new Error(`GitHub OAuth error: ${tok.error_description || tok.error || 'missing token'}`);
  const headers = { Authorization: `Bearer ${tok.access_token}`, Accept: 'application/vnd.github+json', 'User-Agent': 'Talently-AI-Portal' };
  const userRes = await fetchImpl('https://api.github.com/user', { headers });
  if (!userRes.ok) throw new Error(`GitHub user lookup failed (HTTP ${userRes.status})`);
  const user = await userRes.json();
  let email = String(user.email || '').trim().toLowerCase();
  if (!email) {
    const emailsRes = await fetchImpl('https://api.github.com/user/emails', { headers });
    if (emailsRes.ok) {
      const emails = await emailsRes.json();
      if (Array.isArray(emails)) {
        const chosen = emails.find((e) => e.primary && e.verified) || emails.find((e) => e.verified) || emails[0];
        email = String(chosen?.email || '').trim().toLowerCase();
      }
    }
  }
  return {
    provider: 'github',
    providerUserId: String(user.id),
    email: email || `${user.login}@users.noreply.github.com`,
    name: String(user.name || user.login || 'GitHub User'),
    avatarUrl: String(user.avatar_url || '')
  };
}

export function createWorkerHandler(deps = {}) {
  const fetchImpl = deps.fetch || fetch;
  const exchangeGoogle = deps.exchangeGoogle || ((args) => exchangeGoogleCode(fetchImpl, args));
  const exchangeGitHub = deps.exchangeGitHub || ((args) => exchangeGitHubCode(fetchImpl, args));

  return {
    async fetch(request, env) {
      const url = new URL(request.url);
      const pathname = url.pathname;
      const method = request.method.toUpperCase();
      const baseUrl = String(env.BASE_URL || url.origin).replace(/\/+$/, '');
      const isHttps = baseUrl.startsWith('https://');
      const secret = String(env.SESSION_SECRET || '').trim();
      const db = env.DB;

      // Static frontend pages & round circular logo via Workers Assets binding
      if (method === 'GET' && (pathname === '/' || pathname === '/login' || pathname === '/signup')) {
        return env.ASSETS.fetch(new Request(new URL('/index.html', url.origin), request));
      }
      if (method === 'GET' && pathname === '/admin') {
        return env.ASSETS.fetch(new Request(new URL('/admin.html', url.origin), request));
      }
      if (method === 'GET' && pathname.startsWith('/assets/')) {
        return env.ASSETS.fetch(request);
      }

      if (!secret) {
        return jsonResp({ error: 'SESSION_SECRET Worker secret is not configured yet. Run: wrangler secret put SESSION_SECRET' }, 500);
      }
      if (!db) {
        return jsonResp({ error: 'D1 database binding DB is missing in wrangler.toml.' }, 500);
      }

      const adminEmails = new Set(
        String(env.ADMIN_EMAILS || '').split(',').map((s) => s.trim().toLowerCase()).filter(Boolean)
      );
      const adminEmailList = Array.from(adminEmails);
      function notAdminSql(col = 'email') {
        if (!adminEmailList.length) return { sql: '', binds: [] };
        return {
          sql: `LOWER(${col}) NOT IN (${adminEmailList.map(() => '?').join(',')})`,
          binds: [...adminEmailList]
        };
      }
      async function scalarCount(sql, binds = []) {
        const stmt = db.prepare(sql);
        const row = binds.length ? await stmt.bind(...binds).first() : await stmt.first();
        return Number(row?.c || 0);
      }
      const adminAccessKey = String(env.ADMIN_ACCESS_KEY || '').trim();
      const googleConfigured = Boolean(env.GOOGLE_CLIENT_ID && env.GOOGLE_CLIENT_SECRET);
      const githubConfigured = Boolean(env.GITHUB_CLIENT_ID && env.GITHUB_CLIENT_SECRET);

      async function getAuthUser({ allowQueryToken = false } = {}) {
        const cookies = parseCookies(request.headers.get('cookie'));
        const authHdr = String(request.headers.get('authorization') || '');
        const queryTok = allowQueryToken ? String(url.searchParams.get('token') || '').trim() : '';
        const token = authHdr.toLowerCase().startsWith('bearer ')
          ? authHdr.slice(7).trim()
          : (queryTok || cookies[USER_COOKIE] || '');
        if (!token) return null;
        const payload = await verifyJwt(token, secret);
        if (!payload || !payload.sub) return null;
        return getUserById(db, payload.sub);
      }

      async function checkIsAdmin(user) {
        if (user && user.status === 'active' && adminEmails.has(String(user.email || '').toLowerCase())) {
          return { ok: true, via: 'oauth' };
        }
        const hdrKey = String(request.headers.get('x-admin-key') || '').trim();
        if (adminAccessKey && hdrKey && constantTimeEqual(hdrKey, adminAccessKey)) {
          return { ok: true, via: 'key' };
        }
        const cookies = parseCookies(request.headers.get('cookie'));
        if (adminAccessKey && cookies[ADMIN_COOKIE]) {
          const p = await verifyJwt(cookies[ADMIN_COOKIE], secret);
          if (p && p.role === 'admin') return { ok: true, via: 'key-cookie' };
        }
        return { ok: false, via: '' };
      }

      async function buildUpdateInfo(currentVersion = '0.0.0') {
        const cfg = await getConfig(db, env);
        return {
          latestVersion: cfg.latestVersion,
          minRequiredVersion: cfg.minRequiredVersion,
          updateAvailable: compareSemver(cfg.latestVersion, currentVersion) > 0,
          forceUpdate: compareSemver(cfg.minRequiredVersion, currentVersion) > 0,
          releaseNotes: cfg.releaseNotes,
          downloadUrls: {
            windowsExe: `${baseUrl}/api/download/windows-exe`,
            windowsMsi: `${baseUrl}/api/download/windows-msi`,
            macDmg: `${baseUrl}/api/download/mac-dmg`
          }
        };
      }

      // Auth status
      if (method === 'GET' && pathname === '/auth/status') {
        const user = await getAuthUser();
        const admin = await checkIsAdmin(user);
        const cfg = await getConfig(db, env);
        return jsonResp({
          googleConfigured,
          githubConfigured,
          adminKeyConfigured: Boolean(adminAccessKey),
          user: user && user.status === 'active' ? user : null,
          quota: user && user.status === 'active' ? await getUserQuota(db, user.id, admin.ok) : null,
          isAdmin: admin.ok,
          adminVia: admin.via,
          cloudKeys: getCloudKeysSummary(env),
          installers: {
            windowsExeAvailable: Boolean(cfg.winExeUrl),
            windowsMsiAvailable: Boolean(cfg.winMsiUrl),
            macDmgAvailable: Boolean(cfg.macDmgUrl)
          },
          appConfig: { latestVersion: cfg.latestVersion, releaseNotes: cfg.releaseNotes }
        });
      }

      // OAuth Start
      const startMatch = method === 'GET' && pathname.match(/^\/auth\/(google|github)$/);
      if (startMatch) {
        const provider = startMatch[1];
        const isGoogle = provider === 'google';
        const configured = isGoogle ? googleConfigured : githubConfigured;
        const flow = url.searchParams.get('flow') === 'desktop' ? 'desktop' : 'web';
        const rawNext = url.searchParams.get('next') || '/';
        const nextPath = rawNext.startsWith('/') && !rawNext.startsWith('//') ? rawNext : '/';
        const portRaw = parseInt(url.searchParams.get('desktop_port') || '', 10);
        const desktopPort = flow === 'desktop' && Number.isInteger(portRaw) && portRaw >= 1024 && portRaw <= 65535 ? portRaw : null;
        const desktopState = flow === 'desktop' ? String(url.searchParams.get('desktop_state') || '').slice(0, 128) : '';

        if (flow === 'desktop' && !desktopPort) {
          return htmlResp(messagePage('Invalid Desktop Callback', '<p>Missing valid localhost port from Talently AI.</p>'), 400);
        }
        if (!configured) {
          const cbUri = `${baseUrl}/auth/${provider}/callback`;
          return htmlResp(messagePage(
            `${isGoogle ? 'Google (Gmail)' : 'GitHub'} OAuth Not Configured`,
            `<p>Add Worker secrets for <code>${isGoogle ? 'GOOGLE_CLIENT_ID / GOOGLE_CLIENT_SECRET' : 'GITHUB_CLIENT_ID / GITHUB_CLIENT_SECRET'}</code>.</p><p>Callback URL:<br><code>${escHtml(cbUri)}</code></p>`
          ), 503);
        }

        const state = randomToken(24);
        const cutoff = Date.now() - 15 * 60 * 1000;
        await db.prepare('DELETE FROM oauth_states WHERE created_at_ms < ?').bind(cutoff).run();
        await db.prepare(`
          INSERT INTO oauth_states (state, provider, flow, next_path, desktop_port, desktop_state, created_at_ms)
          VALUES (?, ?, ?, ?, ?, ?, ?)
        `).bind(state, provider, flow, nextPath, desktopPort, desktopState, Date.now()).run();

        const redirectUri = `${baseUrl}/auth/${provider}/callback`;
        if (isGoogle) {
          const u = new URL('https://accounts.google.com/o/oauth2/v2/auth');
          u.searchParams.set('client_id', env.GOOGLE_CLIENT_ID);
          u.searchParams.set('redirect_uri', redirectUri);
          u.searchParams.set('response_type', 'code');
          u.searchParams.set('scope', 'openid email profile');
          u.searchParams.set('state', state);
          u.searchParams.set('prompt', 'select_account');
          return redirectResp(u.toString());
        }
        const u = new URL('https://github.com/login/oauth/authorize');
        u.searchParams.set('client_id', env.GITHUB_CLIENT_ID);
        u.searchParams.set('redirect_uri', redirectUri);
        u.searchParams.set('scope', 'read:user user:email');
        u.searchParams.set('state', state);
        return redirectResp(u.toString());
      }

      // OAuth Callback
      const cbMatch = method === 'GET' && pathname.match(/^\/auth\/(google|github)\/callback$/);
      if (cbMatch) {
        const provider = cbMatch[1];
        const errParam = url.searchParams.get('error');
        if (errParam) {
          return htmlResp(messagePage('Sign-In Cancelled', `<p>Provider returned: <code>${escHtml(errParam)}</code></p>`), 400);
        }
        const code = url.searchParams.get('code') || '';
        const state = url.searchParams.get('state') || '';
        const saved = await db.prepare('SELECT * FROM oauth_states WHERE state = ? AND provider = ?')
          .bind(state, provider).first();
        if (!code || !saved) {
          return htmlResp(messagePage('Invalid or Expired Sign-In', '<p>Please return and try signing in again.</p>'), 400);
        }
        await db.prepare('DELETE FROM oauth_states WHERE state = ?').bind(state).run();
        if (Date.now() - Number(saved.created_at_ms) > 10 * 60 * 1000) {
          return htmlResp(messagePage('Sign-In Session Expired', '<p>Please try signing in again.</p>'), 400);
        }

        try {
          const redirectUri = `${baseUrl}/auth/${provider}/callback`;
          const profile = provider === 'google'
            ? await exchangeGoogle({ code, clientId: env.GOOGLE_CLIENT_ID, clientSecret: env.GOOGLE_CLIENT_SECRET, redirectUri })
            : await exchangeGitHub({ code, clientId: env.GITHUB_CLIENT_ID, clientSecret: env.GITHUB_CLIENT_SECRET, redirectUri });
          const user = await upsertOAuthUser(db, profile);
          if (user.status === 'blocked') {
            return htmlResp(messagePage('Account Blocked', '<p>Your Talently AI account has been paused by the administrator.</p>'), 403);
          }
          const token = await createJwt({ sub: user.id, email: user.email, provider: user.provider }, secret);
          const adminEmailSet = new Set(
            String(env.ADMIN_EMAILS || '').split(',').map((s) => s.trim().toLowerCase()).filter(Boolean)
          );
          if (saved.flow === 'desktop' && saved.desktop_port) {
            const cb = new URL(`http://127.0.0.1:${saved.desktop_port}/callback`);
            cb.searchParams.set('token', token);
            cb.searchParams.set('state', saved.desktop_state || '');
            cb.searchParams.set('email', user.email);
            cb.searchParams.set('name', user.name);
            cb.searchParams.set('provider', user.provider);
            cb.searchParams.set('avatar', user.avatarUrl || '');
            cb.searchParams.set('is_admin', String(adminEmailSet.has(String(user.email || '').toLowerCase())));
            return redirectResp(cb.toString());
          }
          return redirectResp(saved.next_path || '/', [buildCookie(USER_COOKIE, token, { secure: isHttps })]);
        } catch (err) {
          return htmlResp(messagePage('OAuth Sign-In Failed', `<p>${escHtml(err.message)}</p>`), 502);
        }
      }

      // Email + Password Sign Up (creates account in DB if not already registered)
      if (method === 'POST' && pathname === '/auth/signup') {
        await ensureAuthAndQuotaReady(db);
        const body = await request.json().catch(() => ({}));
        const email = String(body.email || '').trim().toLowerCase();
        const password = String(body.password || '');
        const name = String(body.name || '').trim().slice(0, 80) || email.split('@')[0];
        if (!isValidEmail(email)) return jsonResp({ error: 'Please enter a valid email address.', code: 'INVALID_EMAIL' }, 400);
        if (password.length < 8) return jsonResp({ error: 'Password must be at least 8 characters.', code: 'WEAK_PASSWORD' }, 400);
        if (adminEmails.has(email)) {
          return jsonResp({ error: 'Administrator accounts must sign in with Google or GitHub.', code: 'ADMIN_OAUTH_ONLY' }, 403);
        }
        const existing = await db.prepare('SELECT id, provider FROM users WHERE LOWER(email) = ? LIMIT 1').bind(email).first();
        if (existing) {
          if (existing.provider !== 'email') {
            return jsonResp({
              error: `This email is already registered with ${existing.provider === 'google' ? 'Google' : 'GitHub'}. Please sign in with that button.`,
              code: 'OAUTH_ACCOUNT_EXISTS',
              provider: existing.provider
            }, 409);
          }
          return jsonResp({ error: 'An account with this email already exists. Please log in instead.', code: 'EMAIL_EXISTS' }, 409);
        }
        const now = new Date().toISOString();
        const id = crypto.randomUUID();
        const pwHash = await hashPassword(password);
        await db.prepare(`
          INSERT INTO users (id, provider, provider_user_id, email, name, avatar_url, status, first_login_at, last_login_at, login_count)
          VALUES (?, 'email', ?, ?, ?, '', 'active', ?, ?, 1)
        `).bind(id, email, email, name, now, now).run();
        await db.prepare(`
          INSERT INTO auth_credentials (user_id, email, password_hash, created_at, updated_at)
          VALUES (?, ?, ?, ?, ?)
        `).bind(id, email, pwHash, now, now).run();

        const user = await getUserById(db, id, adminEmails);
        const token = await createJwt({ sub: user.id, email: user.email, provider: 'email' }, secret);
        const flow = body.flow === 'desktop' ? 'desktop' : 'web';
        const portRaw = parseInt(body.desktop_port || '', 10);
        if (flow === 'desktop' && Number.isInteger(portRaw) && portRaw >= 1024 && portRaw <= 65535) {
          const cb = new URL(`http://127.0.0.1:${portRaw}/callback`);
          cb.searchParams.set('token', token);
          cb.searchParams.set('state', String(body.desktop_state || '').slice(0, 128));
          cb.searchParams.set('email', user.email);
          cb.searchParams.set('name', user.name);
          cb.searchParams.set('provider', 'email');
          cb.searchParams.set('avatar', '');
          cb.searchParams.set('is_admin', String(adminEmails.has(email)));
          return jsonResp({ ok: true, user, redirectUrl: cb.toString() }, 201);
        }
        return jsonResp({ ok: true, user, quota: await getUserQuota(db, user.id, adminEmails.has(email)) }, 201, {
          'Set-Cookie': buildCookie(USER_COOKIE, token, { secure: isHttps })
        });
      }

      // Email + Password Login (registered DB users log in; unregistered prompt Sign Up)
      if (method === 'POST' && pathname === '/auth/login') {
        await ensureAuthAndQuotaReady(db);
        const body = await request.json().catch(() => ({}));
        const email = String(body.email || '').trim().toLowerCase();
        const password = String(body.password || '');
        if (!isValidEmail(email)) return jsonResp({ error: 'Please enter a valid email address.', code: 'INVALID_EMAIL' }, 400);
        const row = await db.prepare('SELECT id, provider, status FROM users WHERE LOWER(email) = ? ORDER BY CASE WHEN provider = \'email\' THEN 0 ELSE 1 END LIMIT 1').bind(email).first();
        if (!row) {
          return jsonResp({ error: 'No account found with this email. Please sign up first.', code: 'USER_NOT_FOUND' }, 404);
        }
        const cred = await db.prepare('SELECT password_hash FROM auth_credentials WHERE user_id = ?').bind(row.id).first();
        if (!cred) {
          return jsonResp({
            error: `This email uses ${row.provider === 'google' ? 'Google' : 'GitHub'} sign-in. Please click that button.`,
            code: 'USE_OAUTH',
            provider: row.provider
          }, 409);
        }
        if (row.status === 'blocked') {
          return jsonResp({ error: 'Your Talently AI account has been paused by the administrator.', code: 'BLOCKED' }, 403);
        }
        const ok = await verifyPassword(password, cred.password_hash);
        if (!ok) {
          return jsonResp({ error: 'Incorrect password. Please try again.', code: 'INVALID_PASSWORD' }, 401);
        }
        const now = new Date().toISOString();
        await db.prepare('UPDATE users SET last_login_at = ?, login_count = login_count + 1 WHERE id = ?').bind(now, row.id).run();
        const user = await getUserById(db, row.id, adminEmails);
        const token = await createJwt({ sub: user.id, email: user.email, provider: user.provider }, secret);
        const isAdm = adminEmails.has(email);
        const flow = body.flow === 'desktop' ? 'desktop' : 'web';
        const portRaw = parseInt(body.desktop_port || '', 10);
        if (flow === 'desktop' && Number.isInteger(portRaw) && portRaw >= 1024 && portRaw <= 65535) {
          const cb = new URL(`http://127.0.0.1:${portRaw}/callback`);
          cb.searchParams.set('token', token);
          cb.searchParams.set('state', String(body.desktop_state || '').slice(0, 128));
          cb.searchParams.set('email', user.email);
          cb.searchParams.set('name', user.name);
          cb.searchParams.set('provider', user.provider);
          cb.searchParams.set('avatar', user.avatarUrl || '');
          cb.searchParams.set('is_admin', String(isAdm));
          return jsonResp({ ok: true, user, redirectUrl: cb.toString() }, 200);
        }
        return jsonResp({ ok: true, user, quota: await getUserQuota(db, user.id, isAdm) }, 200, {
          'Set-Cookie': buildCookie(USER_COOKIE, token, { secure: isHttps })
        });
      }

      if (method === 'POST' && pathname === '/auth/logout') {
        return jsonResp({ ok: true }, 200, {
          'Set-Cookie': [
            buildCookie(USER_COOKIE, '', { maxAge: 0, secure: isHttps }),
            buildCookie(ADMIN_COOKIE, '', { maxAge: 0, secure: isHttps })
          ]
        });
      }

      if (method === 'GET' && pathname === '/api/me') {
        const user = await getAuthUser();
        if (!user) return jsonResp({ error: 'Not signed in' }, 401);
        if (user.status === 'blocked') return jsonResp({ error: 'Account blocked by administrator' }, 403);
        const admin = await checkIsAdmin(user);
        return jsonResp({ user, quota: await getUserQuota(db, user.id, admin.ok), updateInfo: await buildUpdateInfo() });
      }

      // Tracked Downloads
      const dlMatch = method === 'GET' && pathname.match(/^\/api\/download\/(windows-exe|windows-msi|mac-dmg)$/);
      if (dlMatch) {
        const platform = dlMatch[1];
        const user = await getAuthUser();
        if (user && user.status === 'blocked') return jsonResp({ error: 'Account blocked by administrator' }, 403);
        const cfg = await getConfig(db, env);
        const remoteMap = { 'windows-exe': cfg.winExeUrl, 'windows-msi': cfg.winMsiUrl, 'mac-dmg': cfg.macDmgUrl };
        const targetUrl = remoteMap[platform];
        if (!targetUrl || !(targetUrl.startsWith('https://') || targetUrl.startsWith('http://'))) {
          return jsonResp({ error: `Download URL for ${platform} is not set yet. Set it inside /admin -> Auto-Update Notice & Download URLs.` }, 404);
        }
        const ip = String(request.headers.get('cf-connecting-ip') || request.headers.get('x-forwarded-for') || '').split(',')[0].trim();
        await db.prepare(`
          INSERT INTO downloads (user_id, platform, ip_hash, user_agent, referer, created_at)
          VALUES (?, ?, ?, ?, ?, ?)
        `).bind(
          user ? user.id : null,
          platform,
          await hashIp(ip, secret),
          String(request.headers.get('user-agent') || '').slice(0, 260),
          String(request.headers.get('referer') || '').slice(0, 260),
          new Date().toISOString()
        ).run();
        return redirectResp(targetUrl);
      }

      // Desktop Heartbeat & Update Feed
      if (method === 'POST' && pathname === '/api/desktop/heartbeat') {
        const user = await getAuthUser();
        if (!user) return jsonResp({ error: 'Invalid or expired session token' }, 401);
        if (user.status === 'blocked') return jsonResp({ error: 'Account blocked by administrator' }, 403);
        const body = await request.json().catch(() => ({}));
        const now = new Date().toISOString();
        await db.prepare('UPDATE users SET desktop_version = ?, desktop_os = ?, desktop_last_seen_at = ? WHERE id = ?')
          .bind(String(body.appVersion || '').slice(0, 64), String(body.os || '').slice(0, 64), now, user.id).run();
        const adminEmailSet = new Set(
          String(env.ADMIN_EMAILS || '').split(',').map((s) => s.trim().toLowerCase()).filter(Boolean)
        );
        const admin = await checkIsAdmin(user);
        const quota = await getUserQuota(db, user.id, admin.ok);
        return jsonResp({
          ok: true,
          user: await getUserById(db, user.id, adminEmailSet),
          updateInfo: await buildUpdateInfo(body.appVersion || '0.0.0'),
          quota,
          cloudKeys: getCloudKeysSummary(env),
          // Admin-curated LLM catalog: admins get every entry with toggle state,
          // users get only enabled models backed by a configured cloud key and matching their tier.
          llmModels: await buildLlmCatalogPayload(db, {
            adminView: admin.ok,
            cloudProviders: getCloudKeysSummary(env).providers,
            userTier: admin.ok ? null : (quota.isPaid ? 'paid' : 'free')
          })
        });
      }

      // ── Cloud AI Streaming Relay (/api/ai/stream) ─────────────────────────
      // Automatic 3-step gate: (1) signed in & not blocked, (2) minutes left
      // (unless admin), (3) requested model enabled & tier-allowed by Admin.
      if (method === 'POST' && pathname === '/api/ai/stream') {
        const user = await getAuthUser();
        if (!user) return jsonResp({ error: 'Invalid or expired session token', code: 'UNAUTHORIZED' }, 401);
        if (user.status === 'blocked') return jsonResp({ error: 'Account blocked by administrator', code: 'BLOCKED' }, 403);
        const admin = await checkIsAdmin(user);
        const quota = admin.ok ? null : await getUserQuota(db, user.id, false);
        if (!admin.ok && quota.exhausted) {
          const msg = quota.isPaid
            ? `Your ${quota.planName} plan balance is used up (0:00 remaining).`
            : 'Daily 10-minute free limit reached for today. Resets at 00:00 UTC.';
          return jsonResp({ error: msg, code: 'QUOTA_EXHAUSTED', quota }, 402);
        }
        const reqBody = await request.json().catch(() => null);
        if (!reqBody || typeof reqBody !== 'object') {
          return jsonResp({ error: 'Invalid JSON request body', code: 'BAD_REQUEST' }, 400);
        }
        const provider = String(reqBody.provider || '').trim().toLowerCase();
        const model = String(reqBody.model || '').trim();
        const upstreamBody = reqBody.body;
        const responsesApi = Boolean(reqBody.responsesApi);
        const stream = reqBody.stream !== false;
        if (!upstreamBody || typeof upstreamBody !== 'object') {
          return jsonResp({ error: 'Missing provider request body', code: 'BAD_REQUEST' }, 400);
        }
        if (!LLM_PROVIDER_ENV_KEY[provider]) {
          return jsonResp({ error: `Unsupported provider: ${provider}`, code: 'UNSUPPORTED_PROVIDER' }, 400);
        }
        if (!admin.ok) {
          const access = await checkModelAccessForUser(db, provider, model, Boolean(quota && quota.isPaid));
          if (!access.ok) {
            return jsonResp({ error: access.error, code: access.code }, access.status || 403);
          }
        }
        const spec = buildUpstreamLlmSpec(provider, model, { responsesApi, stream }, env);
        if (spec.error) {
          return jsonResp({ error: spec.error, code: spec.code }, spec.status || 400);
        }
        const upstream = await fetchImpl(spec.url, {
          method: 'POST',
          headers: spec.headers,
          body: JSON.stringify(upstreamBody)
        });
        const ct = upstream.headers.get('content-type') || (stream ? 'text/event-stream; charset=utf-8' : 'application/json');
        return new Response(upstream.body, {
          status: upstream.status,
          headers: {
            'Content-Type': ct,
            'Cache-Control': 'no-cache, no-store',
            'X-Talently-Relay': '1'
          }
        });
      }

      // ── Cloud STT WebSocket Relay (/api/stt/ws) ───────────────────────────
      // Relays Deepgram Nova-3 / Gemini Live audio with server-side keys.
      if (method === 'GET' && pathname === '/api/stt/ws') {
        const user = await getAuthUser({ allowQueryToken: true });
        if (!user) return jsonResp({ error: 'Invalid or expired session token', code: 'UNAUTHORIZED' }, 401);
        if (user.status === 'blocked') return jsonResp({ error: 'Account blocked by administrator', code: 'BLOCKED' }, 403);
        const admin = await checkIsAdmin(user);
        if (!admin.ok) {
          const quota = await getUserQuota(db, user.id, false);
          if (quota.exhausted) {
            const msg = quota.isPaid
              ? `Your ${quota.planName} plan balance is used up (0:00 remaining).`
              : 'Daily 10-minute free limit reached for today. Resets at 00:00 UTC.';
            return jsonResp({ error: msg, code: 'QUOTA_EXHAUSTED', quota }, 402);
          }
        }
        const upgradeHdr = String(request.headers.get('upgrade') || '').toLowerCase();
        if (upgradeHdr !== 'websocket') {
          return jsonResp({ error: 'Expected WebSocket Upgrade header', code: 'UPGRADE_REQUIRED' }, 426);
        }
        const engine = String(url.searchParams.get('engine') || 'deepgram').trim().toLowerCase();
        let upstreamUrl = '';
        let upstreamHeaders = { Upgrade: 'websocket' };
        if (engine === 'gemini') {
          const key = String(env.GEMINI_API_KEY || '').trim();
          if (!key) return jsonResp({ error: 'Gemini STT key is not configured on the server.', code: 'STT_KEY_NOT_CONFIGURED' }, 503);
          upstreamUrl = `https://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent?key=${encodeURIComponent(key)}`;
        } else if (engine === 'deepgram') {
          const key = String(env.DEEPGRAM_API_KEY || '').trim();
          if (!key) return jsonResp({ error: 'Deepgram STT key is not configured on the server.', code: 'STT_KEY_NOT_CONFIGURED' }, 503);
          upstreamUrl = 'https://api.deepgram.com/v1/listen?model=nova-3&language=en&smart_format=true&punctuate=true&interim_results=true&endpointing=250&utterance_end_ms=1000&encoding=linear16&sample_rate=16000&channels=1';
          upstreamHeaders.Authorization = `Token ${key}`;
        } else {
          return jsonResp({ error: `Unsupported STT engine: ${engine}`, code: 'UNSUPPORTED_STT' }, 400);
        }

        const upResp = await fetchImpl(upstreamUrl, { headers: upstreamHeaders });
        const upstreamWs = upResp && upResp.webSocket;
        if (!upstreamWs) {
          return jsonResp({ error: `Upstream ${engine} WebSocket handshake failed (HTTP ${upResp?.status || 502})`, code: 'UPSTREAM_WS_FAILED' }, 502);
        }
        // eslint-disable-next-line no-undef
        const pair = deps.createWsPair ? deps.createWsPair() : new WebSocketPair();
        const [clientWs, serverWs] = Object.values(pair);
        serverWs.accept();
        upstreamWs.accept();

        const safeClose = (ws, code = 1000, reason = '') => {
          try { ws.close(code, String(reason || '').slice(0, 120)); } catch (_) {}
        };
        serverWs.addEventListener('message', (ev) => {
          try { upstreamWs.send(ev.data); } catch (_) { safeClose(upstreamWs, 1011, 'relay error'); }
        });
        upstreamWs.addEventListener('message', (ev) => {
          try { serverWs.send(ev.data); } catch (_) { safeClose(serverWs, 1011, 'relay error'); }
        });
        serverWs.addEventListener('close', (ev) => safeClose(upstreamWs, ev.code || 1000, ev.reason || 'client closed'));
        upstreamWs.addEventListener('close', (ev) => safeClose(serverWs, ev.code || 1000, ev.reason || 'upstream closed'));
        serverWs.addEventListener('error', () => safeClose(upstreamWs, 1011, 'client error'));
        upstreamWs.addEventListener('error', () => safeClose(serverWs, 1011, 'upstream error'));

        return new Response(null, { status: 101, webSocket: clientWs });
      }

      // Daily 10-minute free quota (admins bypass with unlimited: true)
      if (method === 'GET' && pathname === '/api/desktop/quota') {
        const user = await getAuthUser();
        if (!user) return jsonResp({ error: 'Invalid or expired session token' }, 401);
        if (user.status === 'blocked') return jsonResp({ error: 'Account blocked by administrator' }, 403);
        const admin = await checkIsAdmin(user);
        return jsonResp({ quota: await getUserQuota(db, user.id, admin.ok) });
      }

      if (method === 'POST' && pathname === '/api/desktop/usage') {
        const user = await getAuthUser();
        if (!user) return jsonResp({ error: 'Invalid or expired session token' }, 401);
        if (user.status === 'blocked') return jsonResp({ error: 'Account blocked by administrator' }, 403);
        const body = await request.json().catch(() => ({}));
        const admin = await checkIsAdmin(user);
        return jsonResp({ quota: await addUserUsageSeconds(db, user.id, admin.ok, body.seconds) });
      }

      // Desktop LLM catalog fetch — same shape as the heartbeat piggyback so the
      // Rust client uses one parser for both. Users receive enabled models only.
      if (method === 'GET' && pathname === '/api/desktop/llm-models') {
        const user = await getAuthUser();
        if (!user) return jsonResp({ error: 'Invalid or expired session token' }, 401);
        if (user.status === 'blocked') return jsonResp({ error: 'Account blocked by administrator' }, 403);
        const admin = await checkIsAdmin(user);
        const userTier = admin.ok ? null : ((await getUserQuota(db, user.id, false)).isPaid ? 'paid' : 'free');
        return jsonResp({
          llmModels: await buildLlmCatalogPayload(db, {
            adminView: admin.ok,
            cloudProviders: getCloudKeysSummary(env).providers,
            userTier
          })
        });
      }

      if (method === 'GET' && pathname === '/api/desktop/updates') {
        return jsonResp(await buildUpdateInfo(url.searchParams.get('currentVersion') || '0.0.0'));
      }

      // Tauri v2 dynamic updater endpoint (Ed25519 signature required)
      const updaterMatch = method === 'GET' && pathname.match(/^\/api\/desktop\/updater\/([^/]+)\/([^/]+)\/([^/]+)$/);
      if (updaterMatch) {
        const cfg = await getConfig(db, env);
        const target = decodeURIComponent(updaterMatch[1]);
        const arch = decodeURIComponent(updaterMatch[2]);
        const currentVersion = decodeURIComponent(updaterMatch[3]);
        const payload = buildTauriUpdaterPayload(cfg, target, arch, currentVersion);
        if (!payload) {
          return new Response(null, { status: 204, headers: { 'Cache-Control': 'no-store' } });
        }
        return jsonResp(payload, 200);
      }

      // Admin Key Login
      if (method === 'POST' && pathname === '/api/admin/login') {
        if (!adminAccessKey) {
          return jsonResp({ error: 'ADMIN_ACCESS_KEY is not configured. Sign in with an allowed Google/GitHub admin email.' }, 400);
        }
        const body = await request.json().catch(() => ({}));
        if (!constantTimeEqual(String(body.accessKey || '').trim(), adminAccessKey)) {
          return jsonResp({ error: 'Invalid admin access key.' }, 401);
        }
        const tok = await createJwt({ role: 'admin' }, secret, 60 * 60 * 24 * 7);
        return jsonResp({ ok: true }, 200, {
          'Set-Cookie': buildCookie(ADMIN_COOKIE, tok, { maxAge: 60 * 60 * 24 * 7, secure: isHttps })
        });
      }

      // Protected Admin APIs
      if (pathname.startsWith('/api/admin/')) {
        const user = await getAuthUser();
        const admin = await checkIsAdmin(user);
        if (!admin.ok) return jsonResp({ error: user ? 'Admin access required' : 'Admin sign-in required' }, user ? 403 : 401);

        if (method === 'GET' && pathname === '/api/admin/overview') {
          const totalDownloads = await scalarCount('SELECT COUNT(*) AS c FROM downloads');
          const bpRows = (await db.prepare('SELECT platform, COUNT(*) AS c FROM downloads GROUP BY platform').all()).results || [];
          const downloadsByPlatform = { 'windows-exe': 0, 'windows-msi': 0, 'mac-dmg': 0 };
          for (const r of bpRows) downloadsByPlatform[r.platform] = Number(r.c || 0);

          const ex = notAdminSql('email');
          const andEx = ex.sql ? ` AND ${ex.sql}` : '';
          const whereEx = ex.sql ? ` WHERE ${ex.sql}` : '';
          const totalUsers = await scalarCount(`SELECT COUNT(*) AS c FROM users${whereEx}`, ex.binds);
          const googleUsers = await scalarCount(`SELECT COUNT(*) AS c FROM users WHERE provider = 'google'${andEx}`, ex.binds);
          const githubUsers = await scalarCount(`SELECT COUNT(*) AS c FROM users WHERE provider = 'github'${andEx}`, ex.binds);
          const emailUsers = await scalarCount(`SELECT COUNT(*) AS c FROM users WHERE provider = 'email'${andEx}`, ex.binds);
          const blockedUsers = await scalarCount(`SELECT COUNT(*) AS c FROM users WHERE status = 'blocked'${andEx}`, ex.binds);
          const adminUsersCount = adminEmailList.length
            ? await scalarCount(`SELECT COUNT(*) AS c FROM users WHERE LOWER(email) IN (${adminEmailList.map(() => '?').join(',')})`, adminEmailList)
            : 0;
          const nowMs = Date.now();
          const sinceNow = new Date(nowMs - ONLINE_WINDOW_MS).toISOString();
          const since24h = new Date(nowMs - 24 * 3600 * 1000).toISOString();
          const activeDesktopNow = await scalarCount(
            `SELECT COUNT(*) AS c FROM users WHERE status = 'active' AND desktop_last_seen_at >= ?${andEx}`,
            [sinceNow, ...ex.binds]
          );
          const activeDesktop24h = await scalarCount(
            `SELECT COUNT(*) AS c FROM users WHERE desktop_last_seen_at >= ?${andEx}`,
            [since24h, ...ex.binds]
          );

          const days = [];
          for (let i = 13; i >= 0; i--) days.push(new Date(nowMs - i * 86400 * 1000).toISOString().slice(0, 10));
          const dlRows = (await db.prepare('SELECT SUBSTR(created_at, 1, 10) AS day, COUNT(*) AS c FROM downloads WHERE created_at >= ? GROUP BY day').bind(days[0] + 'T00:00:00.000Z').all()).results || [];
          const usrRows = (await db.prepare(`SELECT SUBSTR(first_login_at, 1, 10) AS day, COUNT(*) AS c FROM users WHERE first_login_at >= ?${andEx} GROUP BY day`).bind(days[0] + 'T00:00:00.000Z', ...ex.binds).all()).results || [];
          const dlMap = Object.fromEntries(dlRows.map((r) => [r.day, Number(r.c || 0)]));
          const usrMap = Object.fromEntries(usrRows.map((r) => [r.day, Number(r.c || 0)]));

          return jsonResp({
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
            daily: days.map((day) => ({ day, downloads: dlMap[day] || 0, signups: usrMap[day] || 0 })),
            appConfig: await getConfig(db, env)
          });
        }

        if (method === 'GET' && pathname === '/api/admin/users') {
          const clauses = [];
          const binds = [];
          const includeAdmins = url.searchParams.get('includeAdmins') === '1';
          if (!includeAdmins) {
            const ex = notAdminSql('u.email');
            if (ex.sql) { clauses.push(ex.sql); binds.push(...ex.binds); }
          }
          const prov = url.searchParams.get('provider') || '';
          const status = url.searchParams.get('status') || '';
          const q = (url.searchParams.get('search') || '').trim().toLowerCase();
          if (prov === 'google' || prov === 'github' || prov === 'email') { clauses.push('u.provider = ?'); binds.push(prov); }
          if (status === 'active' || status === 'blocked') { clauses.push('u.status = ?'); binds.push(status); }
          if (q) { clauses.push('(LOWER(u.email) LIKE ? OR LOWER(u.name) LIKE ?)'); binds.push(`%${q}%`, `%${q}%`); }
          const where = clauses.length ? `WHERE ${clauses.join(' AND ')}` : '';
          const stmt = db.prepare(`
            SELECT u.*, (SELECT COUNT(*) FROM downloads d WHERE d.user_id = u.id) AS download_count
            FROM users u ${where} ORDER BY u.last_login_at DESC LIMIT 500
          `);
          const res = binds.length ? await stmt.bind(...binds).all() : await stmt.all();
          const users = await Promise.all((res.results || []).map(async (r) => {
            const u = mapUser(r, adminEmails);
            return { ...u, quota: await getUserQuota(db, u.id, u.isAdmin) };
          }));
          return jsonResp({ users });
        }

        const planMatch = method === 'PUT' && pathname.match(/^\/api\/admin\/users\/([^/]+)\/plan$/);
        if (planMatch) {
          const body = await request.json().catch(() => ({}));
          const id = decodeURIComponent(planMatch[1]);
          const target = await getUserById(db, id, adminEmails);
          if (!target) return jsonResp({ error: 'User not found' }, 404);
          if (target.isAdmin) {
            return jsonResp({ error: 'Administrator accounts already have unlimited access.' }, 400);
          }
          try {
            const quota = await setUserPlan(db, id, {
              planId: body.planId,
              mode: body.mode === 'add' ? 'add' : 'set',
              customHours: body.customHours
            });
            return jsonResp({ ok: true, user: { ...target, quota }, quota });
          } catch (e) {
            return jsonResp({ error: e.message || 'Invalid plan' }, 400);
          }
        }

        const patchMatch = method === 'PATCH' && pathname.match(/^\/api\/admin\/users\/([^/]+)$/);
        if (patchMatch) {
          const body = await request.json().catch(() => ({}));
          if (body.status !== 'active' && body.status !== 'blocked') return jsonResp({ error: 'Invalid status' }, 400);
          const id = decodeURIComponent(patchMatch[1]);
          const target = await getUserById(db, id);
          if (!target) return jsonResp({ error: 'User not found' }, 404);
          if (body.status === 'blocked' && adminEmails.has(String(target.email || '').toLowerCase())) {
            return jsonResp({ error: 'Cannot block an administrator account.' }, 400);
          }
          await db.prepare('UPDATE users SET status = ? WHERE id = ?').bind(body.status, id).run();
          const updated = await getUserById(db, id);
          return jsonResp({ user: updated ? { ...updated, isAdmin: adminEmails.has(String(updated.email || '').toLowerCase()) } : null });
        }

        if (method === 'GET' && pathname === '/api/admin/downloads') {
          const lim = Math.max(1, Math.min(1000, Number(url.searchParams.get('limit')) || 150));
          const rows = (await db.prepare(`
            SELECT d.id, d.platform, d.ip_hash, d.user_agent, d.referer, d.created_at,
                   u.email AS user_email, u.name AS user_name, u.provider AS user_provider
            FROM downloads d LEFT JOIN users u ON u.id = d.user_id ORDER BY d.id DESC LIMIT ?
          `).bind(lim).all()).results || [];
          return jsonResp({
            downloads: rows.map((r) => ({
              id: Number(r.id), platform: r.platform, ipHash: r.ip_hash, userAgent: r.user_agent,
              referer: r.referer, createdAt: r.created_at, userEmail: r.user_email || '',
              userName: r.user_name || '', userProvider: r.user_provider || ''
            }))
          });
        }

        // ── Admin-curated LLM model catalog ──────────────────────────────
        if (method === 'GET' && pathname === '/api/admin/llm-models') {
          return jsonResp({ llmModels: await buildLlmCatalogPayload(db, { adminView: true }) });
        }
        if (method === 'PUT' && pathname === '/api/admin/llm-models') {
          const body = await request.json().catch(() => ({}));
          const hasModels = Array.isArray(body.models);
          const hasRemove = Array.isArray(body.remove);
          const hasPolicy = typeof body.autoEnableNew === 'boolean';
          if (!hasModels && !hasRemove && !hasPolicy) {
            return jsonResp({ error: 'Provide "models" array, "remove" array, and/or "autoEnableNew" boolean.' }, 400);
          }
          const llmModels = await saveLlmCatalog(db, {
            models: hasModels ? body.models.slice(0, 400) : [],
            remove: hasRemove ? body.remove.slice(0, 400) : [],
            autoEnableNew: hasPolicy ? body.autoEnableNew : null
          });
          return jsonResp({ llmModels });
        }
        if (method === 'POST' && pathname === '/api/admin/llm-models/discovered') {
          const body = await request.json().catch(() => ({}));
          if (!Array.isArray(body.models) || body.models.length === 0) {
            return jsonResp({ error: 'Provide a non-empty "models" array.' }, 400);
          }
          const result = await addDiscoveredLlmModels(db, body.models.slice(0, 400));
          const { added, adminView, autoEnableNew, updatedAt, models } = result;
          return jsonResp({ added, llmModels: { adminView, autoEnableNew, updatedAt, models } });
        }

        if (method === 'PUT' && pathname === '/api/admin/config') {
          const body = await request.json().catch(() => ({}));
          const prevCfg = await getConfig(db, env);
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
            if (typeof body[k] === 'string') {
              await db.prepare('INSERT INTO app_config (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value')
                .bind(dbKey, body[k].trim().slice(0, 4000)).run();
            }
          }
          const nextLatest = typeof body.latestVersion === 'string' ? body.latestVersion.trim() : prevCfg.latestVersion;
          const explicitPubDate = typeof body.updaterPubDate === 'string' ? body.updaterPubDate.trim() : '';
          if (!explicitPubDate && (!prevCfg.updaterPubDate || nextLatest !== prevCfg.latestVersion)) {
            await db.prepare('INSERT INTO app_config (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value')
              .bind('updater_pub_date', new Date().toISOString()).run();
          }
          return jsonResp({ appConfig: await getConfig(db, env) });
        }

        if (method === 'GET' && pathname === '/api/admin/export/users.csv') {
          const includeAdmins = url.searchParams.get('includeAdmins') === '1';
          const ex = !includeAdmins ? notAdminSql('u.email') : { sql: '', binds: [] };
          const where = ex.sql ? `WHERE ${ex.sql}` : '';
          const stmt = db.prepare(`
            SELECT u.*, (SELECT COUNT(*) FROM downloads d WHERE d.user_id = u.id) AS download_count
            FROM users u ${where} ORDER BY u.last_login_at DESC LIMIT 1000
          `);
          const rows = (ex.binds.length ? await stmt.bind(...ex.binds).all() : await stmt.all()).results || [];
          const header = ['Name', 'Email', 'Provider', 'Role', 'Status', 'Online', 'Logins', 'Downloads', 'DesktopVersion', 'DesktopOS', 'FirstLogin', 'LastLogin'];
          const lines = [header.map(csvCell).join(',')];
          for (const r of rows) {
            const u = mapUser(r, adminEmails);
            lines.push([u.name, u.email, u.provider, u.isAdmin ? 'admin' : 'customer', u.status, u.isOnline ? 'yes' : 'no', u.loginCount, u.downloadCount, u.desktopVersion, u.desktopOs, u.firstLoginAt, u.lastLoginAt].map(csvCell).join(','));
          }
          return new Response(lines.join('\n'), {
            headers: { 'Content-Type': 'text/csv; charset=utf-8', 'Content-Disposition': 'attachment; filename="talently-users.csv"', 'X-Content-Type-Options': 'nosniff' }
          });
        }

        if (method === 'GET' && pathname === '/api/admin/export/downloads.csv') {
          const rows = (await db.prepare(`
            SELECT d.id, d.platform, d.referer, d.user_agent, d.created_at, u.email AS user_email, u.provider AS user_provider
            FROM downloads d LEFT JOIN users u ON u.id = d.user_id ORDER BY d.id DESC LIMIT 1000
          `).all()).results || [];
          const header = ['ID', 'Timestamp', 'Platform', 'Email', 'Provider', 'Referer', 'UserAgent'];
          const lines = [header.map(csvCell).join(',')];
          for (const r of rows) {
            lines.push([r.id, r.created_at, r.platform, r.user_email || 'Guest', r.user_provider || '-', r.referer, r.user_agent].map(csvCell).join(','));
          }
          return new Response(lines.join('\n'), {
            headers: { 'Content-Type': 'text/csv; charset=utf-8', 'Content-Disposition': 'attachment; filename="talently-downloads.csv"', 'X-Content-Type-Options': 'nosniff' }
          });
        }
      }

      return jsonResp({ error: 'Not found' }, 404);
    }
  };
}

export default createWorkerHandler();
