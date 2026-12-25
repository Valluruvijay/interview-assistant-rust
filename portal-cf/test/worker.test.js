import test from 'node:test';
import assert from 'node:assert/strict';
import { DatabaseSync } from 'node:sqlite';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { createWorkerHandler, createJwt, verifyJwt, encryptVaultToken, decryptVaultToken } from '../src/index.js';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const schemaSql = fs.readFileSync(path.join(__dirname, '..', 'schema.sql'), 'utf8');

function createMockD1() {
  const db = new DatabaseSync(':memory:');
  db.exec(schemaSql);
  return {
    prepare(sql) {
      let args = [];
      const api = {
        bind(...params) { args = params; return api; },
        async first() { return db.prepare(sql).get(...args) || null; },
        async all() { return { results: db.prepare(sql).all(...args) }; },
        async run() {
          const info = db.prepare(sql).run(...args);
          return { meta: { changes: Number(info.changes || 0), last_row_id: Number(info.lastInsertRowid || 0) } };
        }
      };
      return api;
    }
  };
}

function createMockAssets() {
  const pubDir = path.resolve(__dirname, '..', '..', 'portal', 'public');
  return {
    async fetch(req) {
      const u = new URL(req.url);
      const fp = path.join(pubDir, u.pathname.replace(/^\/+/, ''));
      if (!fs.existsSync(fp)) return new Response('Not found', { status: 404 });
      const ct = fp.endsWith('.html') ? 'text/html; charset=utf-8' : 'image/png';
      return new Response(fs.readFileSync(fp), { status: 200, headers: { 'Content-Type': ct } });
    }
  };
}

test('Worker WebCrypto JWT roundtrip and tampering rejection', async () => {
  const tok = await createJwt({ sub: 'u1', email: 'a@gmail.com' }, 'cf-secret-123', 60);
  const ok = await verifyJwt(tok, 'cf-secret-123');
  assert.equal(ok.sub, 'u1');
  assert.equal(await verifyJwt(tok + 'z', 'cf-secret-123'), null);
  assert.equal(await verifyJwt(tok, 'bad-secret'), null);
});

test('Cloudflare Worker + D1 full OAuth, downloads, heartbeat, blocking & admin CSV flow', async () => {
  const worker = createWorkerHandler({
    exchangeGoogle: async ({ code }) => ({
      provider: 'google',
      providerUserId: `g-${code}`,
      email: code === 'admin' ? 'boss@gmail.com' : 'cust@gmail.com',
      name: code === 'admin' ? 'Boss' : 'Customer',
      avatarUrl: ''
    }),
    exchangeGitHub: async ({ code }) => ({
      provider: 'github',
      providerUserId: `gh-${code}`,
      email: 'dev@users.noreply.github.com',
      name: 'Dev User',
      avatarUrl: ''
    })
  });

  const env = {
    DB: createMockD1(),
    ASSETS: createMockAssets(),
    BASE_URL: 'https://talently.example.workers.dev',
    SESSION_SECRET: 'cf-unit-test-secret-abc',
    ADMIN_EMAILS: 'boss@gmail.com',
    ADMIN_ACCESS_KEY: 'cf-admin-key',
    GOOGLE_CLIENT_ID: 'gid',
    GOOGLE_CLIENT_SECRET: 'gsec',
    GITHUB_CLIENT_ID: 'ghid',
    GITHUB_CLIENT_SECRET: 'ghsec',
    WIN_EXE_URL: 'https://releases.example.com/Talently-AI-setup.exe',
    MAC_DMG_URL: 'https://releases.example.com/Talently-AI.dmg'
  };

  // Static pages served via ASSETS binding
  assert.equal((await worker.fetch(new Request('https://talently.example.workers.dev/'), env)).status, 200);
  assert.equal((await worker.fetch(new Request('https://talently.example.workers.dev/admin'), env)).status, 200);
  assert.equal((await worker.fetch(new Request('https://talently.example.workers.dev/assets/talently-logo.png'), env)).status, 200);

  // Admin API blocked when logged out
  assert.equal((await worker.fetch(new Request('https://talently.example.workers.dev/api/admin/overview'), env)).status, 401);

  // Google desktop OAuth loopback flow
  const gStart = await worker.fetch(new Request('https://talently.example.workers.dev/auth/google?flow=desktop&desktop_port=51234&desktop_state=st1'), env);
  assert.equal(gStart.status, 302);
  const gState = new URL(gStart.headers.get('location')).searchParams.get('state');
  const gCb = await worker.fetch(new Request(`https://talently.example.workers.dev/auth/google/callback?code=cust&state=${encodeURIComponent(gState)}`), env);
  assert.equal(gCb.status, 302);
  assert.ok((gCb.headers.get('set-cookie') || '').includes('talently_session='), 'desktop OAuth must also set web dashboard session cookie');
  const deskCb = new URL(gCb.headers.get('location'));
  assert.equal(deskCb.searchParams.get('email'), 'cust@gmail.com');
  const custToken = deskCb.searchParams.get('token');
  assert.ok(custToken);

  // CSRF replay blocked
  assert.equal((await worker.fetch(new Request(`https://talently.example.workers.dev/auth/google/callback?code=cust&state=${encodeURIComponent(gState)}`), env)).status, 400);

  // GitHub web login
  const ghStart = await worker.fetch(new Request('https://talently.example.workers.dev/auth/github?flow=web&next=/'), env);
  const ghState = new URL(ghStart.headers.get('location')).searchParams.get('state');
  const ghCb = await worker.fetch(new Request(`https://talently.example.workers.dev/auth/github/callback?code=dev&state=${encodeURIComponent(ghState)}`), env);
  assert.equal(ghCb.status, 302);
  const devCookie = ghCb.headers.get('set-cookie').split(';')[0];

  // Tracked downloads
  assert.equal((await worker.fetch(new Request('https://talently.example.workers.dev/api/download/windows-exe'), env)).status, 302);
  assert.equal((await worker.fetch(new Request('https://talently.example.workers.dev/api/download/windows-exe', {
    headers: { Authorization: `Bearer ${custToken}` }
  }), env)).status, 302);
  assert.equal((await worker.fetch(new Request('https://talently.example.workers.dev/api/download/mac-dmg', {
    headers: { Cookie: devCookie }
  }), env)).status, 302);

  // Admin Google login (must NOT be counted as a customer or blockable by mistake)
  const aStart = await worker.fetch(new Request('https://talently.example.workers.dev/auth/google?flow=desktop&desktop_port=51235&desktop_state=stA'), env);
  const aState = new URL(aStart.headers.get('location')).searchParams.get('state');
  const aCb = await worker.fetch(new Request(`https://talently.example.workers.dev/auth/google/callback?code=admin&state=${encodeURIComponent(aState)}`), env);
  const adminDeskToken = new URL(aCb.headers.get('location')).searchParams.get('token');
  await worker.fetch(new Request('https://talently.example.workers.dev/api/desktop/heartbeat', {
    method: 'POST',
    headers: { Authorization: `Bearer ${adminDeskToken}`, 'Content-Type': 'application/json' },
    body: JSON.stringify({ appVersion: '2.0.0', os: 'windows' })
  }), env);

  // Admin key login + overview
  const admLogin = await worker.fetch(new Request('https://talently.example.workers.dev/api/admin/login', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ accessKey: 'cf-admin-key' })
  }), env);
  assert.equal(admLogin.status, 200);
  const admCookie = admLogin.headers.get('set-cookie').split(';')[0];

  const ov = await (await worker.fetch(new Request('https://talently.example.workers.dev/api/admin/overview', {
    headers: { Cookie: admCookie }
  }), env)).json();
  assert.equal(ov.totalDownloads, 3);
  assert.equal(ov.totalUsers, 2);
  assert.equal(ov.googleUsers, 1);
  assert.equal(ov.githubUsers, 1);
  assert.equal(ov.adminUsersCount, 1);
  assert.equal(ov.activeDesktopNow, 0);
  assert.equal(ov.activeDesktop24h, 0);

  // Release config update triggers forceUpdate on desktop heartbeat
  await worker.fetch(new Request('https://talently.example.workers.dev/api/admin/config', {
    method: 'PUT',
    headers: { Cookie: admCookie, 'Content-Type': 'application/json' },
    body: JSON.stringify({ latestVersion: '2.2.0', minRequiredVersion: '2.1.0', releaseNotes: 'Signed auto-update' })
  }), env);

  // Tauri v2 updater returns 204 when missing signature or when already up to date
  assert.equal((await worker.fetch(new Request('https://talently.example.workers.dev/api/desktop/updater/windows/x86_64/2.0.0'), env)).status, 204);

  // Once Ed25519 signature is saved, updater returns 200 JSON for older versions and 204 for current/newer
  await worker.fetch(new Request('https://talently.example.workers.dev/api/admin/config', {
    method: 'PUT',
    headers: { Cookie: admCookie, 'Content-Type': 'application/json' },
    body: JSON.stringify({ winX64Sig: 'dW50cnVzdGVkIGNvbW1lbnQ6IHNpZ25hdHVyZQo=' })
  }), env);
  const updRes = await worker.fetch(new Request('https://talently.example.workers.dev/api/desktop/updater/windows/x86_64/2.0.0'), env);
  assert.equal(updRes.status, 200);
  const updJson = await updRes.json();
  assert.equal(updJson.version, '2.2.0');
  assert.equal(updJson.notes, 'Signed auto-update');
  assert.ok(updJson.pub_date && !Number.isNaN(Date.parse(updJson.pub_date)));
  assert.equal(updJson.platforms['windows-x86_64'].url, 'https://releases.example.com/Talently-AI-setup.exe');
  assert.equal(updJson.platforms['windows-x86_64'].signature, 'dW50cnVzdGVkIGNvbW1lbnQ6IHNpZ25hdHVyZQo=');
  assert.equal((await worker.fetch(new Request('https://talently.example.workers.dev/api/desktop/updater/windows/x86_64/2.2.0'), env)).status, 204);
  assert.equal((await worker.fetch(new Request('https://talently.example.workers.dev/api/desktop/updater/darwin/aarch64/2.0.0'), env)).status, 204);

  const hb = await (await worker.fetch(new Request('https://talently.example.workers.dev/api/desktop/heartbeat', {
    method: 'POST',
    headers: { Authorization: `Bearer ${custToken}`, 'Content-Type': 'application/json' },
    body: JSON.stringify({ appVersion: '2.0.0', os: 'windows' })
  }), env)).json();
  assert.equal(hb.updateInfo.updateAvailable, true);
  assert.equal(hb.updateInfo.forceUpdate, true);
  assert.equal(hb.user.isOnline, true);

  const ovLive = await (await worker.fetch(new Request('https://talently.example.workers.dev/api/admin/overview', {
    headers: { Cookie: admCookie }
  }), env)).json();
  assert.equal(ovLive.activeDesktopNow, 1);
  assert.equal(ovLive.activeDesktop24h, 1);

  // Default users list hides admin; includeAdmins=1 shows it & blocking admin is rejected
  const { users } = await (await worker.fetch(new Request('https://talently.example.workers.dev/api/admin/users?provider=google', {
    headers: { Cookie: admCookie }
  }), env)).json();
  assert.equal(users.length, 1);
  assert.equal(users[0].email, 'cust@gmail.com');
  assert.equal(users[0].isOnline, true);
  const { users: withAdmins } = await (await worker.fetch(new Request('https://talently.example.workers.dev/api/admin/users?includeAdmins=1', {
    headers: { Cookie: admCookie }
  }), env)).json();
  const bossRow = withAdmins.find((u) => u.email === 'boss@gmail.com');
  assert.ok(bossRow && bossRow.isAdmin === true);
  assert.equal((await worker.fetch(new Request(`https://talently.example.workers.dev/api/admin/users/${bossRow.id}`, {
    method: 'PATCH',
    headers: { Cookie: admCookie, 'Content-Type': 'application/json' },
    body: JSON.stringify({ status: 'blocked' })
  }), env)).status, 400);

  await worker.fetch(new Request(`https://talently.example.workers.dev/api/admin/users/${users[0].id}`, {
    method: 'PATCH',
    headers: { Cookie: admCookie, 'Content-Type': 'application/json' },
    body: JSON.stringify({ status: 'blocked' })
  }), env);
  assert.equal((await worker.fetch(new Request('https://talently.example.workers.dev/api/desktop/heartbeat', {
    method: 'POST',
    headers: { Authorization: `Bearer ${custToken}`, 'Content-Type': 'application/json' },
    body: JSON.stringify({ appVersion: '2.0.0', os: 'windows' })
  }), env)).status, 403);

  // CSV export excludes admin by default
  const csv = await (await worker.fetch(new Request('https://talently.example.workers.dev/api/admin/export/users.csv', {
    headers: { Cookie: admCookie }
  }), env)).text();
  assert.ok(csv.includes('cust@gmail.com'));
  assert.ok(csv.includes('dev@users.noreply.github.com'));
  assert.ok(!csv.includes('boss@gmail.com'));
});

test('Cloudflare Worker email signup/login, admin hijack guard & 10-min/day quota enforcement', async () => {
  const worker = createWorkerHandler();
  const env = {
    DB: createMockD1(),
    ASSETS: createMockAssets(),
    BASE_URL: 'https://talently.example.workers.dev',
    SESSION_SECRET: 'cf-email-quota-secret-123',
    ADMIN_EMAILS: 'boss@gmail.com',
    ADMIN_ACCESS_KEY: 'cf-admin-key'
  };

  // /signup page served
  assert.equal((await worker.fetch(new Request('https://talently.example.workers.dev/signup'), env)).status, 200);

  // Unregistered user login returns 404 USER_NOT_FOUND
  const missing = await worker.fetch(new Request('https://talently.example.workers.dev/auth/login', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ email: 'newuser@example.com', password: 'Password123!' })
  }), env);
  assert.equal(missing.status, 404);
  assert.equal((await missing.json()).code, 'USER_NOT_FOUND');

  // Admin email hijack blocked on email/password signup
  const hijack = await worker.fetch(new Request('https://talently.example.workers.dev/auth/signup', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ name: 'Hacker', email: 'boss@gmail.com', password: 'Password123!' })
  }), env);
  assert.equal(hijack.status, 403);

  // Valid signup creates user & returns 600s daily free quota
  const su = await worker.fetch(new Request('https://talently.example.workers.dev/auth/signup', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ name: 'New User', email: 'newuser@example.com', password: 'Password123!' })
  }), env);
  assert.equal(su.status, 201);
  const suCookie = su.headers.get('set-cookie').split(';')[0];
  const suJson = await su.json();
  assert.equal(suJson.user.provider, 'email');
  assert.equal(suJson.quota.limitSeconds, 600);
  assert.equal(suJson.quota.remainingSeconds, 600);

  // Duplicate signup blocked (409 EMAIL_EXISTS)
  const dup = await worker.fetch(new Request('https://talently.example.workers.dev/auth/signup', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ email: 'newuser@example.com', password: 'Password123!' })
  }), env);
  assert.equal(dup.status, 409);

  // Wrong password rejected (401)
  const badPw = await worker.fetch(new Request('https://talently.example.workers.dev/auth/login', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ email: 'newuser@example.com', password: 'WrongPassword!' })
  }), env);
  assert.equal(badPw.status, 401);

  // Correct login works (200)
  const okLogin = await worker.fetch(new Request('https://talently.example.workers.dev/auth/login', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ email: 'newuser@example.com', password: 'Password123!' })
  }), env);
  assert.equal(okLogin.status, 200);

  // Consume 10 min (600s) in 120s chunks until exhausted
  let lastQuota = null;
  for (let i = 0; i < 6; i++) {
    const uRes = await worker.fetch(new Request('https://talently.example.workers.dev/api/desktop/usage', {
      method: 'POST',
      headers: { Cookie: suCookie, 'Content-Type': 'application/json' },
      body: JSON.stringify({ seconds: 120 })
    }), env);
    assert.equal(uRes.status, 200);
    lastQuota = (await uRes.json()).quota;
  }
  assert.equal(lastQuota.usedSeconds, 600);
  assert.equal(lastQuota.remainingSeconds, 0);
  assert.equal(lastQuota.exhausted, true);

  // Admin account bypasses quota (unlimited: true)
  const adminTok = await createJwt({ sub: 'admin-sub', email: 'boss@gmail.com', provider: 'google' }, env.SESSION_SECRET, 300);
  await env.DB.prepare("INSERT INTO users (id, provider, provider_user_id, email, name, avatar_url, status, first_login_at, last_login_at, login_count) VALUES ('admin-sub','google','g-admin','boss@gmail.com','Boss','','active','2026-01-01','2026-01-01',1)").run();
  const aq = await (await worker.fetch(new Request('https://talently.example.workers.dev/api/desktop/quota', {
    headers: { Authorization: `Bearer ${adminTok}` }
  }), env)).json();
  assert.equal(aq.quota.unlimited, true);
  assert.equal(aq.quota.exhausted, false);
  assert.equal(aq.quota.planId, 'admin');

  // Admin assigns Standard (3h = 10800s) via PUT /api/admin/users/:id/plan
  const admKeyRes = await worker.fetch(new Request('https://talently.example.workers.dev/api/admin/login', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ accessKey: 'cf-admin-key' })
  }), env);
  assert.equal(admKeyRes.status, 200);
  const admCookie = admKeyRes.headers.get('set-cookie').split(';')[0];
  const userId = suJson.user.id;

  const setPlan = await worker.fetch(new Request(`https://talently.example.workers.dev/api/admin/users/${userId}/plan`, {
    method: 'PUT',
    headers: { Cookie: admCookie, 'Content-Type': 'application/json' },
    body: JSON.stringify({ planId: 'standard', mode: 'set' })
  }), env);
  assert.equal(setPlan.status, 200);
  const spJson = await setPlan.json();
  assert.equal(spJson.quota.planId, 'standard');
  assert.equal(spJson.quota.isPaid, true);
  assert.equal(spJson.quota.purchasedSeconds, 10800);
  assert.equal(spJson.quota.remainingSeconds, 10800);
  assert.ok(spJson.quota.purchasedAt);

  // Interview usage deducts from purchased balance without resetting daily
  const useRes = await worker.fetch(new Request('https://talently.example.workers.dev/api/desktop/usage', {
    method: 'POST',
    headers: { Cookie: suCookie, 'Content-Type': 'application/json' },
    body: JSON.stringify({ seconds: 240 })
  }), env);
  assert.equal(useRes.status, 200);
  const afterPaidUse = (await useRes.json()).quota;
  assert.equal(afterPaidUse.planId, 'standard');
  assert.equal(afterPaidUse.usedSeconds, 240);
  assert.equal(afterPaidUse.remainingSeconds, 10560);
  assert.equal(afterPaidUse.exhausted, false);

  // Admin top-up adds Pro (7h = +25200s) and preserves usedSeconds
  const addPlan = await worker.fetch(new Request(`https://talently.example.workers.dev/api/admin/users/${userId}/plan`, {
    method: 'PUT',
    headers: { Cookie: admCookie, 'Content-Type': 'application/json' },
    body: JSON.stringify({ planId: 'pro', mode: 'add' })
  }), env);
  assert.equal(addPlan.status, 200);
  const apJson = await addPlan.json();
  assert.equal(apJson.quota.planId, 'pro');
  assert.equal(apJson.quota.purchasedSeconds, 36000);
  assert.equal(apJson.quota.usedSeconds, 240);
  assert.equal(apJson.quota.remainingSeconds, 35760);

  // Admin list returns user quota alongside user row
  const usersList = await (await worker.fetch(new Request('https://talently.example.workers.dev/api/admin/users', {
    headers: { Cookie: admCookie }
  }), env)).json();
  const listedUser = usersList.users.find((u) => u.id === userId);
  assert.ok(listedUser && listedUser.quota && listedUser.quota.planId === 'pro');
});

test('Cloudflare Worker admin-curated LLM catalog: seed, user filtering, discovery policy', async () => {
  const worker = createWorkerHandler({
    exchangeGoogle: async ({ code }) => ({
      provider: 'google',
      providerUserId: `g-${code}`,
      email: code === 'boss' ? 'chief@gmail.com' : 'member@gmail.com',
      name: code === 'boss' ? 'Chief' : 'Member',
      avatarUrl: ''
    })
  });

  const env = {
    DB: createMockD1(),
    ASSETS: createMockAssets(),
    BASE_URL: 'https://talently.example.workers.dev',
    SESSION_SECRET: 'cf-catalog-test-secret',
    ADMIN_EMAILS: 'chief@gmail.com',
    GOOGLE_CLIENT_ID: 'gid',
    GOOGLE_CLIENT_SECRET: 'gsec'
  };

  const loginDesktop = async (code, port) => {
    const start = await worker.fetch(new Request(`https://talently.example.workers.dev/auth/google?flow=desktop&desktop_port=${port}&desktop_state=s${port}`), env);
    const state = new URL(start.headers.get('location')).searchParams.get('state');
    const cb = await worker.fetch(new Request(`https://talently.example.workers.dev/auth/google/callback?code=${code}&state=${encodeURIComponent(state)}`), env);
    return new URL(cb.headers.get('location')).searchParams.get('token');
  };

  const userToken = await loginDesktop('user', 57001);
  const adminToken = await loginDesktop('boss', 57002);

  // 1. Fresh D1 seeds builtin catalog; user heartbeat carries enabled-only view
  const hb = await (await worker.fetch(new Request('https://talently.example.workers.dev/api/desktop/heartbeat', {
    method: 'POST',
    headers: { Authorization: `Bearer ${userToken}`, 'Content-Type': 'application/json' },
    body: JSON.stringify({ appVersion: '2.0.0', os: 'windows' })
  }), env)).json();
  assert.equal(hb.llmModels.adminView, false);
  assert.ok(hb.llmModels.models.length >= 20, 'builtin catalog must be seeded lazily');
  assert.ok(hb.llmModels.models.every((m) => m.enabled === true));
  assert.ok(hb.llmModels.updatedAt);

  // 2. Admin disables a builtin model + adds a custom one via admin API
  const put = await (await worker.fetch(new Request('https://talently.example.workers.dev/api/admin/llm-models', {
    method: 'PUT',
    headers: { Authorization: `Bearer ${adminToken}`, 'Content-Type': 'application/json' },
    body: JSON.stringify({
      models: [
        { provider: 'deepseek', id: 'deepseek-flash', enabled: false },
        { provider: 'groq', id: 'llama-4-scout', label: 'Llama 4 Scout (Custom)', enabled: true }
      ]
    })
  }), env)).json();
  assert.equal(put.llmModels.adminView, true);
  assert.equal(put.llmModels.models.find((m) => m.id === 'deepseek-flash').enabled, false);
  assert.ok(put.llmModels.models.some((m) => m.id === 'llama-4-scout' && m.source === 'custom'));

  // 3. User catalog endpoint hides the disabled model
  const userCat = await (await worker.fetch(new Request('https://talently.example.workers.dev/api/desktop/llm-models', {
    headers: { Authorization: `Bearer ${userToken}` }
  }), env)).json();
  assert.ok(!userCat.llmModels.models.some((m) => m.id === 'deepseek-flash'));
  assert.ok(userCat.llmModels.models.some((m) => m.id === 'llama-4-scout'));
  assert.ok(!userCat.llmModels.models.some((m) => m.enabled === false));

  // 4. Discovery push dedupes and follows the auto-enable policy
  const disc = await (await worker.fetch(new Request('https://talently.example.workers.dev/api/admin/llm-models/discovered', {
    method: 'POST',
    headers: { Authorization: `Bearer ${adminToken}`, 'Content-Type': 'application/json' },
    body: JSON.stringify({ models: [{ provider: 'deepseek', id: 'deepseek-flash' }, { provider: 'groq', id: 'llama-5-atlas' }] })
  }), env)).json();
  assert.equal(disc.added, 1);
  assert.equal(disc.llmModels.models.find((m) => m.id === 'deepseek-flash').enabled, false);
  assert.equal(disc.llmModels.models.find((m) => m.id === 'llama-5-atlas').enabled, true);

  // 5. autoEnableNew=false hides future discoveries from users until enabled
  await worker.fetch(new Request('https://talently.example.workers.dev/api/admin/llm-models', {
    method: 'PUT',
    headers: { Authorization: `Bearer ${adminToken}`, 'Content-Type': 'application/json' },
    body: JSON.stringify({ autoEnableNew: false })
  }), env);
  const disc2 = await (await worker.fetch(new Request('https://talently.example.workers.dev/api/admin/llm-models/discovered', {
    method: 'POST',
    headers: { Authorization: `Bearer ${adminToken}`, 'Content-Type': 'application/json' },
    body: JSON.stringify({ models: [{ provider: 'cerebras', id: 'qwen-4-turbo' }] })
  }), env)).json();
  assert.equal(disc2.llmModels.models.find((m) => m.id === 'qwen-4-turbo').enabled, false);

  // 6. Non-admin locked out of admin catalog API; unauthenticated desktop fetch rejected
  assert.equal((await worker.fetch(new Request('https://talently.example.workers.dev/api/admin/llm-models', {
    headers: { Authorization: `Bearer ${userToken}` }
  }), env)).status, 403);
  assert.equal((await worker.fetch(new Request('https://talently.example.workers.dev/api/desktop/llm-models'), env)).status, 401);

  // 7. Remove-only payload is valid; custom model gets deleted
  const rm = await worker.fetch(new Request('https://talently.example.workers.dev/api/admin/llm-models', {
    method: 'PUT',
    headers: { Authorization: `Bearer ${adminToken}`, 'Content-Type': 'application/json' },
    body: JSON.stringify({ remove: [{ provider: 'groq', id: 'llama-4-scout' }] })
  }), env);
  assert.equal(rm.status, 200);
  assert.ok(!((await rm.json()).llmModels.models.some((m) => m.id === 'llama-4-scout')));
});

test('Cloudflare Worker cloud AI/STT relays enforce auth, blocked, quota, and admin model gates', async () => {
  const seenCalls = [];
  const makeFakeWs = () => {
    const handlers = {};
    return {
      sent: [],
      accepted: false,
      closed: null,
      accept() { this.accepted = true; },
      send(data) { this.sent.push(data); },
      close(code, reason) { this.closed = { code, reason }; if (handlers.close) handlers.close({ code, reason }); },
      addEventListener(ev, fn) { handlers[ev] = fn; },
      emitMessage(data) { if (handlers.message) handlers.message({ data }); }
    };
  };
  let lastPair = null;
  let lastUpstreamWs = null;

  const worker = createWorkerHandler({
    fetch: async (targetUrl, opts = {}) => {
      seenCalls.push({ url: String(targetUrl), headers: opts.headers || {}, body: opts.body });
      if (String(opts.headers?.Upgrade || '').toLowerCase() === 'websocket') {
        lastUpstreamWs = makeFakeWs();
        return { status: 101, webSocket: lastUpstreamWs };
      }
      return new Response('data: {"choices":[{"delta":{"content":"Hi"}}]}\n\n', {
        status: 200,
        headers: { 'Content-Type': 'text/event-stream; charset=utf-8' }
      });
    },
    createWsPair: () => {
      lastPair = [makeFakeWs(), makeFakeWs()];
      return { 0: lastPair[0], 1: lastPair[1] };
    }
  });

  const env = {
    DB: createMockD1(),
    ASSETS: createMockAssets(),
    BASE_URL: 'https://talently.example.workers.dev',
    SESSION_SECRET: 'cf-relay-test-secret',
    ADMIN_EMAILS: 'boss@gmail.com',
    OPENAI_API_KEY: 'sk-test-server-only-openai',
    GEMINI_API_KEY: 'gm-test-server-only-gemini',
    DEEPGRAM_API_KEY: 'dg-test-server-only-deepgram'
  };

  // Seed active user, blocked user, and admin
  await env.DB.prepare("INSERT INTO users (id, provider, provider_user_id, email, name, avatar_url, status, first_login_at, last_login_at, login_count) VALUES ('u1','email','u1@x.com','u1@x.com','U1','','active','2026-01-01','2026-01-01',1)").run();
  await env.DB.prepare("INSERT INTO users (id, provider, provider_user_id, email, name, avatar_url, status, first_login_at, last_login_at, login_count) VALUES ('ub','email','ub@x.com','ub@x.com','UB','','blocked','2026-01-01','2026-01-01',1)").run();
  await env.DB.prepare("INSERT INTO users (id, provider, provider_user_id, email, name, avatar_url, status, first_login_at, last_login_at, login_count) VALUES ('adm','google','g-adm','boss@gmail.com','Boss','','active','2026-01-01','2026-01-01',1)").run();

  const uTok = await createJwt({ sub: 'u1', email: 'u1@x.com', provider: 'email' }, env.SESSION_SECRET, 300);
  const bTok = await createJwt({ sub: 'ub', email: 'ub@x.com', provider: 'email' }, env.SESSION_SECRET, 300);
  const aTok = await createJwt({ sub: 'adm', email: 'boss@gmail.com', provider: 'google' }, env.SESSION_SECRET, 300);

  // /auth/status advertises configured key names only (never values)
  const stRes = await worker.fetch(new Request('https://talently.example.workers.dev/auth/status'), env);
  const stText = await stRes.text();
  assert.ok(!stText.includes('sk-test-server-only-openai'));
  assert.ok(!stText.includes('dg-test-server-only-deepgram'));
  const stJson = JSON.parse(stText);
  assert.deepEqual(stJson.cloudKeys.providers.sort(), ['chatgpt', 'gemini', 'gemini2']);
  assert.deepEqual(stJson.cloudKeys.stt.sort(), ['deepgram', 'gemini']);

  // Non-admin /api/desktop/llm-models only exposes models backed by Cloudflare secrets (excludes deepseek)
  const uCat = await (await worker.fetch(new Request('https://talently.example.workers.dev/api/desktop/llm-models', {
    headers: { Authorization: `Bearer ${uTok}` }
  }), env)).json();
  assert.ok(uCat.llmModels.models.some((m) => m.provider === 'gemini'));
  assert.ok(!uCat.llmModels.models.some((m) => m.provider === 'deepseek'));
  assert.ok(!uCat.llmModels.models.some((m) => m.provider === 'groq'));

  // Gate 1: unauthorized & blocked rejected before touching upstream
  assert.equal((await worker.fetch(new Request('https://talently.example.workers.dev/api/ai/stream', { method: 'POST', body: '{}' }), env)).status, 401);
  assert.equal((await worker.fetch(new Request('https://talently.example.workers.dev/api/ai/stream', {
    method: 'POST',
    headers: { Authorization: `Bearer ${bTok}`, 'Content-Type': 'application/json' },
    body: JSON.stringify({ provider: 'chatgpt', model: 'gpt-6-luna', body: { model: 'gpt-6-luna' } })
  }), env)).status, 403);
  assert.equal(seenCalls.length, 0);

  // Gate 3: admin disables gpt-6-luna -> regular user gets 403 MODEL_DISABLED, admin bypasses
  await worker.fetch(new Request('https://talently.example.workers.dev/api/admin/llm-models', {
    method: 'PUT',
    headers: { Authorization: `Bearer ${aTok}`, 'Content-Type': 'application/json' },
    body: JSON.stringify({ models: [{ provider: 'chatgpt', id: 'gpt-6-luna', enabled: false }] })
  }), env);
  const disabledRes = await worker.fetch(new Request('https://talently.example.workers.dev/api/ai/stream', {
    method: 'POST',
    headers: { Authorization: `Bearer ${uTok}`, 'Content-Type': 'application/json' },
    body: JSON.stringify({ provider: 'chatgpt', model: 'gpt-6-luna', body: { model: 'gpt-6-luna' } })
  }), env);
  assert.equal(disabledRes.status, 403);
  assert.equal((await disabledRes.json()).code, 'MODEL_DISABLED');
  assert.equal(seenCalls.length, 0);

  // Admin can still call disabled model with server secret injected
  const admStream = await worker.fetch(new Request('https://talently.example.workers.dev/api/ai/stream', {
    method: 'POST',
    headers: { Authorization: `Bearer ${aTok}`, 'Content-Type': 'application/json' },
    body: JSON.stringify({ provider: 'chatgpt', model: 'gpt-6-luna', responsesApi: true, body: { model: 'gpt-6-luna' } })
  }), env);
  assert.equal(admStream.status, 200);
  assert.equal(admStream.headers.get('x-talently-relay'), '1');
  assert.equal(seenCalls[0].url, 'https://api.openai.com/v1/responses');
  assert.equal(seenCalls[0].headers.Authorization, 'Bearer sk-test-server-only-openai');

  // Unconfigured provider returns 503 PROVIDER_KEY_NOT_CONFIGURED (triggers BYOK fallback on client)
  await worker.fetch(new Request('https://talently.example.workers.dev/api/admin/llm-models', {
    method: 'PUT',
    headers: { Authorization: `Bearer ${aTok}`, 'Content-Type': 'application/json' },
    body: JSON.stringify({ models: [{ provider: 'chatgpt', id: 'gpt-6-luna', enabled: true }] })
  }), env);
  const missingKeyRes = await worker.fetch(new Request('https://talently.example.workers.dev/api/ai/stream', {
    method: 'POST',
    headers: { Authorization: `Bearer ${uTok}`, 'Content-Type': 'application/json' },
    body: JSON.stringify({ provider: 'deepseek', model: 'deepseek-flash', body: { model: 'deepseek-flash' } })
  }), env);
  assert.equal(missingKeyRes.status, 503);
  assert.equal((await missingKeyRes.json()).code, 'PROVIDER_KEY_NOT_CONFIGURED');

  // Valid user request streams back with Gemini x-goog-api-key injected
  const okGem = await worker.fetch(new Request('https://talently.example.workers.dev/api/ai/stream', {
    method: 'POST',
    headers: { Authorization: `Bearer ${uTok}`, 'Content-Type': 'application/json' },
    body: JSON.stringify({ provider: 'gemini', model: 'gemini-3.5-flash-lite', body: { contents: [] } })
  }), env);
  assert.equal(okGem.status, 200);
  const lastCall = seenCalls[seenCalls.length - 1];
  assert.ok(lastCall.url.includes('generativelanguage.googleapis.com'));
  assert.equal(lastCall.headers['x-goog-api-key'], 'gm-test-server-only-gemini');

  // Gate 2: exhausted quota blocks both /api/ai/stream and /api/stt/ws with 402
  const today = new Date().toISOString().slice(0, 10);
  await env.DB.prepare('INSERT INTO daily_usage (user_id, day, used_seconds, updated_at) VALUES (?, ?, 600, ?)')
    .bind('u1', today, '2026-01-01').run();
  const q402 = await worker.fetch(new Request('https://talently.example.workers.dev/api/ai/stream', {
    method: 'POST',
    headers: { Authorization: `Bearer ${uTok}`, 'Content-Type': 'application/json' },
    body: JSON.stringify({ provider: 'gemini', model: 'gemini-3.5-flash-lite', body: { contents: [] } })
  }), env);
  assert.equal(q402.status, 402);
  assert.equal((await q402.json()).code, 'QUOTA_EXHAUSTED');

  const ws402 = await worker.fetch(new Request('https://talently.example.workers.dev/api/stt/ws?engine=deepgram', {
    headers: { Authorization: `Bearer ${uTok}`, Upgrade: 'websocket' }
  }), env);
  assert.equal(ws402.status, 402);

  // Admin WebSocket STT relay connects with server Deepgram Token & bridges messages
  // Wait: Node's Response doesn't accept status 101, so assert it tried upstream with Token header & pair accepted
  await assert.rejects(
    worker.fetch(new Request('https://talently.example.workers.dev/api/stt/ws?engine=deepgram', {
      headers: { Authorization: `Bearer ${aTok}`, Upgrade: 'websocket' }
    }), env)
  );
  const dgCall = seenCalls.find((c) => c.url.includes('api.deepgram.com'));
  assert.ok(dgCall);
  assert.equal(dgCall.headers.Authorization, 'Token dg-test-server-only-deepgram');
  assert.ok(lastPair && lastPair[1].accepted && lastUpstreamWs.accepted);
  lastPair[1].emitMessage('audio-chunk');
  assert.deepEqual(lastUpstreamWs.sent, ['audio-chunk']);
  lastUpstreamWs.emitMessage('{"channel":{}}');
  assert.deepEqual(lastPair[1].sent, ['{"channel":{}}']);
});

test('Cloudflare Worker model relabeling and Free/Paid tier locking', async () => {
  const seenCalls = [];
  const worker = createWorkerHandler({
    fetch: async (targetUrl, opts = {}) => {
      seenCalls.push({ url: String(targetUrl), headers: opts.headers || {} });
      return new Response('data: {"ok":true}\n\n', {
        status: 200,
        headers: { 'Content-Type': 'text/event-stream; charset=utf-8' }
      });
    }
  });
  const env = {
    DB: createMockD1(),
    ASSETS: createMockAssets(),
    BASE_URL: 'https://talently.example.workers.dev',
    SESSION_SECRET: 'cf-tier-lock-secret',
    ADMIN_EMAILS: 'boss@gmail.com',
    GEMINI_API_KEY: 'gm-tier-secret'
  };

  await env.DB.prepare("INSERT INTO users (id, provider, provider_user_id, email, name, avatar_url, status, first_login_at, last_login_at, login_count) VALUES ('free1','email','free1@x.com','free1@x.com','Free','','active','2026-01-01','2026-01-01',1)").run();
  await env.DB.prepare("INSERT INTO users (id, provider, provider_user_id, email, name, avatar_url, status, first_login_at, last_login_at, login_count) VALUES ('paid1','email','paid1@x.com','paid1@x.com','Paid','','active','2026-01-01','2026-01-01',1)").run();
  await env.DB.prepare("INSERT INTO users (id, provider, provider_user_id, email, name, avatar_url, status, first_login_at, last_login_at, login_count) VALUES ('adm','google','g-adm','boss@gmail.com','Boss','','active','2026-01-01','2026-01-01',1)").run();
  await env.DB.prepare("INSERT INTO user_plans (user_id, plan_id, purchased_seconds, used_seconds, purchased_at, updated_at) VALUES ('paid1','pro',25200,0,'2026-01-01','2026-01-01')").run();

  const freeTok = await createJwt({ sub: 'free1', email: 'free1@x.com', provider: 'email' }, env.SESSION_SECRET, 300);
  const paidTok = await createJwt({ sub: 'paid1', email: 'paid1@x.com', provider: 'email' }, env.SESSION_SECRET, 300);
  const admTok = await createJwt({ sub: 'adm', email: 'boss@gmail.com', provider: 'google' }, env.SESSION_SECRET, 300);

  // Admin relabels Gemini 3.5 Flash Lite -> "Starter Fast", locks 3.1 to Free Only, locks Gemini 4 Hydrogen to Paid Only
  const putRes = await worker.fetch(new Request('https://talently.example.workers.dev/api/admin/llm-models', {
    method: 'PUT',
    headers: { Authorization: `Bearer ${admTok}`, 'Content-Type': 'application/json' },
    body: JSON.stringify({
      models: [
        { provider: 'gemini', id: 'gemini-3.5-flash-lite', label: 'Starter Fast', enabled: true, tierAccess: 'all' },
        { provider: 'gemini', id: 'gemini-3.1-flash-lite', label: 'Free Starter', enabled: true, tierAccess: 'free' },
        { provider: 'gemini2', id: 'gemini-4-hydrogen', label: 'Talently Pro Max', enabled: true, tierAccess: 'paid' }
      ]
    })
  }), env);
  assert.equal(putRes.status, 200);
  const putJson = await putRes.json();
  assert.equal(putJson.llmModels.models.find((m) => m.id === 'gemini-4-hydrogen').tierAccess, 'paid');
  assert.equal(putJson.llmModels.models.find((m) => m.id === 'gemini-4-hydrogen').label, 'Talently Pro Max');

  // Toggling enabled without passing tierAccess preserves existing tier lock
  await worker.fetch(new Request('https://talently.example.workers.dev/api/admin/llm-models', {
    method: 'PUT',
    headers: { Authorization: `Bearer ${admTok}`, 'Content-Type': 'application/json' },
    body: JSON.stringify({ models: [{ provider: 'gemini2', id: 'gemini-4-hydrogen', enabled: true }] })
  }), env);
  const admCat = await (await worker.fetch(new Request('https://talently.example.workers.dev/api/admin/llm-models', {
    headers: { Authorization: `Bearer ${admTok}` }
  }), env)).json();
  assert.equal(admCat.llmModels.models.find((m) => m.id === 'gemini-4-hydrogen').tierAccess, 'paid');

  // Free user sees relabeled "all" + "free" unlocked, and "paid" marked locked: true
  const freeCat = await (await worker.fetch(new Request('https://talently.example.workers.dev/api/desktop/llm-models', {
    headers: { Authorization: `Bearer ${freeTok}` }
  }), env)).json();
  const freeFlash = freeCat.llmModels.models.find((m) => m.provider === 'gemini' && m.id === 'gemini-3.5-flash-lite');
  const freeOnly = freeCat.llmModels.models.find((m) => m.provider === 'gemini' && m.id === 'gemini-3.1-flash-lite');
  const freePaid = freeCat.llmModels.models.find((m) => m.provider === 'gemini2' && m.id === 'gemini-4-hydrogen');
  assert.equal(freeFlash.label, 'Starter Fast');
  assert.equal(freeFlash.locked, false);
  assert.ok(freeOnly && freeOnly.locked === false);
  assert.ok(freePaid && freePaid.locked === true && freePaid.tierAccess === 'paid' && freePaid.label === 'Talently Pro Max');

  // Paid user sees relabeled "all" + "paid" unlocked, NOT "free"
  const paidCat = await (await worker.fetch(new Request('https://talently.example.workers.dev/api/desktop/llm-models', {
    headers: { Authorization: `Bearer ${paidTok}` }
  }), env)).json();
  const paidPro = paidCat.llmModels.models.find((m) => m.provider === 'gemini2' && m.id === 'gemini-4-hydrogen');
  assert.equal(paidPro.label, 'Talently Pro Max');
  assert.equal(paidPro.locked, false);
  assert.ok(!paidCat.llmModels.models.some((m) => m.provider === 'gemini' && m.id === 'gemini-3.1-flash-lite'));

  // Free user blocked from calling Paid-only model (403 PLAN_UPGRADE_REQUIRED)
  const freePaidErr = await worker.fetch(new Request('https://talently.example.workers.dev/api/ai/stream', {
    method: 'POST',
    headers: { Authorization: `Bearer ${freeTok}`, 'Content-Type': 'application/json' },
    body: JSON.stringify({ provider: 'gemini2', model: 'gemini-4-hydrogen', body: { contents: [] } })
  }), env);
  assert.equal(freePaidErr.status, 403);
  assert.equal((await freePaidErr.json()).code, 'PLAN_UPGRADE_REQUIRED');
  assert.equal(seenCalls.length, 0);

  // Paid user blocked from calling Free-only model (403 MODEL_TIER_MISMATCH)
  const paidFreeErr = await worker.fetch(new Request('https://talently.example.workers.dev/api/ai/stream', {
    method: 'POST',
    headers: { Authorization: `Bearer ${paidTok}`, 'Content-Type': 'application/json' },
    body: JSON.stringify({ provider: 'gemini', model: 'gemini-3.1-flash-lite', body: { contents: [] } })
  }), env);
  assert.equal(paidFreeErr.status, 403);
  assert.equal((await paidFreeErr.json()).code, 'MODEL_TIER_MISMATCH');
  assert.equal(seenCalls.length, 0);

  // Paid user succeeds on Paid-only model; Admin bypasses all tier locks
  const paidOk = await worker.fetch(new Request('https://talently.example.workers.dev/api/ai/stream', {
    method: 'POST',
    headers: { Authorization: `Bearer ${paidTok}`, 'Content-Type': 'application/json' },
    body: JSON.stringify({ provider: 'gemini2', model: 'gemini-4-hydrogen', body: { contents: [] } })
  }), env);
  assert.equal(paidOk.status, 200);
  const admFreeOk = await worker.fetch(new Request('https://talently.example.workers.dev/api/ai/stream', {
    method: 'POST',
    headers: { Authorization: `Bearer ${admTok}`, 'Content-Type': 'application/json' },
    body: JSON.stringify({ provider: 'gemini', model: 'gemini-3.1-flash-lite', body: { contents: [] } })
  }), env);
  assert.equal(admFreeOk.status, 200);
  assert.equal(seenCalls.length, 2);
});

test('Cloudflare Worker cloud vault: AES-GCM tokens, Drive appDataFolder, GitHub private repo, 10-file cap', async () => {
  // Token encryption roundtrip & tamper rejection
  const enc = await encryptVaultToken('refresh-token-xyz', 'vault-secret-1');
  assert.ok(enc.startsWith('v1:') && !enc.includes('refresh-token-xyz'));
  assert.equal(await decryptVaultToken(enc, 'vault-secret-1'), 'refresh-token-xyz');
  assert.equal(await decryptVaultToken(enc, 'wrong-secret'), null);

  const driveFiles = new Map();
  const ghFiles = new Map();
  let ghRepoExists = false;
  let ghCreatedPrivate = null;
  let lastDriveUploadBody = '';
  let driveSeq = 1;

  const worker = createWorkerHandler({
    exchangeGoogle: async () => ({
      provider: 'google',
      providerUserId: 'g-vault-1',
      email: 'guser@gmail.com',
      name: 'GUser',
      avatarUrl: '',
      storageToken: 'g-refresh-123',
      storageTokenKind: 'refresh',
      storageScope: 'openid email profile https://www.googleapis.com/auth/drive.appdata'
    }),
    exchangeGitHub: async () => ({
      provider: 'github',
      providerUserId: 'gh-vault-1',
      email: 'ghuser@users.noreply.github.com',
      name: 'GHUser',
      avatarUrl: '',
      storageToken: 'gh-tok-abc',
      storageTokenKind: 'access',
      storageScope: 'read:user user:email repo',
      repoOwner: 'ghuser'
    }),
    fetch: async (targetUrl, opts = {}) => {
      const u = String(targetUrl);
      const m = String(opts.method || 'GET').toUpperCase();
      if (u === 'https://oauth2.googleapis.com/token') {
        return new Response(JSON.stringify({ access_token: 'g-access-fresh' }), { status: 200, headers: { 'Content-Type': 'application/json' } });
      }
      if (u.startsWith('https://www.googleapis.com/upload/drive/v3/files')) {
        lastDriveUploadBody = new TextDecoder().decode(opts.body);
        const id = `drv_${driveSeq++}`;
        driveFiles.set(id, new TextEncoder().encode('resume-bytes-hello'));
        return new Response(JSON.stringify({ id, name: 'doc.pdf' }), { status: 200, headers: { 'Content-Type': 'application/json' } });
      }
      const drvMatch = u.match(/^https:\/\/www\.googleapis\.com\/drive\/v3\/files\/([^?]+)/);
      if (drvMatch) {
        const id = decodeURIComponent(drvMatch[1]);
        if (m === 'DELETE') { driveFiles.delete(id); return new Response('', { status: 204 }); }
        if (!driveFiles.has(id)) return new Response('not found', { status: 404 });
        return new Response(driveFiles.get(id), { status: 200 });
      }
      if (u === 'https://api.github.com/repos/ghuser/talently-ai-vault') {
        return new Response('{}', { status: ghRepoExists ? 200 : 404 });
      }
      if (u === 'https://api.github.com/user/repos' && m === 'POST') {
        const body = JSON.parse(opts.body);
        ghRepoExists = true;
        ghCreatedPrivate = body.private === true;
        return new Response(JSON.stringify({ name: body.name, private: true }), { status: 201, headers: { 'Content-Type': 'application/json' } });
      }
      const ghContent = u.match(/^https:\/\/api\.github\.com\/repos\/ghuser\/talently-ai-vault\/contents\/(.+)$/);
      if (ghContent) {
        const key = decodeURIComponent(ghContent[1]);
        if (m === 'PUT') {
          const body = JSON.parse(opts.body);
          ghFiles.set(key, { content: body.content, sha: `sha_${key}` });
          return new Response(JSON.stringify({ content: { sha: `sha_${key}` } }), { status: 201, headers: { 'Content-Type': 'application/json' } });
        }
        if (m === 'DELETE') { ghFiles.delete(key); return new Response('{}', { status: 200 }); }
        if (!ghFiles.has(key)) return new Response('{}', { status: 404 });
        return new Response(JSON.stringify(ghFiles.get(key)), { status: 200, headers: { 'Content-Type': 'application/json' } });
      }
      throw new Error(`Unexpected fetch: ${m} ${u}`);
    }
  });

  const env = {
    DB: createMockD1(),
    ASSETS: createMockAssets(),
    BASE_URL: 'https://talently.example.workers.dev',
    SESSION_SECRET: 'vault-secret-1',
    GOOGLE_CLIENT_ID: 'gid',
    GOOGLE_CLIENT_SECRET: 'gsec',
    GITHUB_CLIENT_ID: 'ghid',
    GITHUB_CLIENT_SECRET: 'ghsec'
  };

  assert.equal((await worker.fetch(new Request('https://talently.example.workers.dev/dashboard'), env)).status, 200);

  const gStart = await worker.fetch(new Request('https://talently.example.workers.dev/auth/google?flow=web&next=/'), env);
  const gLoc = new URL(gStart.headers.get('location'));
  assert.ok(gLoc.searchParams.get('scope').includes('https://www.googleapis.com/auth/drive.appdata'));
  assert.equal(gLoc.searchParams.get('access_type'), 'offline');
  assert.ok(gLoc.searchParams.get('prompt').includes('consent'));
  const gCb = await worker.fetch(new Request(`https://talently.example.workers.dev/auth/google/callback?code=c&state=${encodeURIComponent(gLoc.searchParams.get('state'))}`), env);
  assert.equal(gCb.headers.get('location'), '/dashboard');
  const gCookie = gCb.headers.get('set-cookie').split(';')[0];

  const ghStart = await worker.fetch(new Request('https://talently.example.workers.dev/auth/github?flow=web&next=/'), env);
  const ghLoc = new URL(ghStart.headers.get('location'));
  assert.ok(ghLoc.searchParams.get('scope').split(/\s+/).includes('repo'));
  const ghCb = await worker.fetch(new Request(`https://talently.example.workers.dev/auth/github/callback?code=c&state=${encodeURIComponent(ghLoc.searchParams.get('state'))}`), env);
  assert.equal(ghCb.headers.get('location'), '/dashboard');
  const ghCookie = ghCb.headers.get('set-cookie').split(';')[0];

  assert.equal((await worker.fetch(new Request('https://talently.example.workers.dev/api/user/files', {
    method: 'POST',
    headers: { Cookie: gCookie, 'Content-Type': 'application/json' },
    body: JSON.stringify({ filename: 'evil.exe', base64Data: btoa('x') })
  }), env)).status, 400);

  const up1 = await worker.fetch(new Request('https://talently.example.workers.dev/api/user/files', {
    method: 'POST',
    headers: { Cookie: gCookie, 'Content-Type': 'application/json' },
    body: JSON.stringify({ filename: 'resume.txt', base64Data: btoa('resume-bytes-hello') })
  }), env);
  assert.equal(up1.status, 201);
  assert.ok(lastDriveUploadBody.includes('"parents":["appDataFolder"]'));
  const up1Json = await up1.json();
  const f1Id = up1Json.file.id;
  assert.equal(up1Json.storage.appOnly, true);

  const rep1 = await worker.fetch(new Request('https://talently.example.workers.dev/api/user/files', {
    method: 'POST',
    headers: { Cookie: gCookie, 'Content-Type': 'application/json' },
    body: JSON.stringify({ filename: 'resume.txt', base64Data: btoa('updated-resume') })
  }), env);
  assert.equal(rep1.status, 200);
  assert.equal((await rep1.json()).files.length, 1);

  for (let i = 2; i <= 10; i++) {
    const r = await worker.fetch(new Request('https://talently.example.workers.dev/api/user/files', {
      method: 'POST',
      headers: { Cookie: gCookie, 'Content-Type': 'application/json' },
      body: JSON.stringify({ filename: `note${i}.md`, base64Data: btoa(`doc-${i}`) })
    }), env);
    assert.equal(r.status, 201);
  }
  const over = await worker.fetch(new Request('https://talently.example.workers.dev/api/user/files', {
    method: 'POST',
    headers: { Cookie: gCookie, 'Content-Type': 'application/json' },
    body: JSON.stringify({ filename: 'note11.md', base64Data: btoa('doc-11') })
  }), env);
  assert.equal(over.status, 409);
  assert.equal((await over.json()).code, 'FILE_LIMIT_REACHED');

  assert.equal((await worker.fetch(new Request(`https://talently.example.workers.dev/api/user/files/${f1Id}`, { headers: { Cookie: ghCookie } }), env)).status, 404);
  assert.equal((await worker.fetch(new Request(`https://talently.example.workers.dev/api/user/files/${f1Id}`, { method: 'DELETE', headers: { Cookie: ghCookie } }), env)).status, 404);

  const dlJson = await (await worker.fetch(new Request(`https://talently.example.workers.dev/api/user/files/${f1Id}?format=json`, { headers: { Cookie: gCookie } }), env)).json();
  assert.equal(atob(dlJson.base64Data), 'resume-bytes-hello');
  const del = await worker.fetch(new Request(`https://talently.example.workers.dev/api/user/files/${f1Id}`, { method: 'DELETE', headers: { Cookie: gCookie } }), env);
  assert.equal(del.status, 200);
  assert.equal((await del.json()).files.length, 9);

  const ghUp = await worker.fetch(new Request('https://talently.example.workers.dev/api/user/files', {
    method: 'POST',
    headers: { Cookie: ghCookie, 'Content-Type': 'application/json' },
    body: JSON.stringify({ filename: 'gh-resume.pdf', base64Data: btoa('gh-pdf-data') })
  }), env);
  assert.equal(ghUp.status, 201);
  assert.equal(ghCreatedPrivate, true);
  assert.equal(ghFiles.size, 1);
  const ghFid = (await ghUp.json()).file.id;
  const ghDl = await (await worker.fetch(new Request(`https://talently.example.workers.dev/api/user/files/${ghFid}?format=json`, { headers: { Cookie: ghCookie } }), env)).json();
  assert.equal(atob(ghDl.base64Data), 'gh-pdf-data');
  assert.equal((await worker.fetch(new Request(`https://talently.example.workers.dev/api/user/files/${ghFid}`, { method: 'DELETE', headers: { Cookie: ghCookie } }), env)).status, 200);
  assert.equal(ghFiles.size, 0);
});
