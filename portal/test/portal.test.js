'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const { createPortalServer } = require('../server');
const { createJwt, verifyJwt, csvCell, compareSemver, encryptVaultToken, decryptVaultToken } = require('../auth');

test('JWT signing, tampering, and semver helpers', () => {
  const secret = 'test-secret-key-123456';
  const tok = createJwt({ sub: 'u1', email: 'a@gmail.com' }, secret, 60);
  const decoded = verifyJwt(tok, secret);
  assert.equal(decoded.sub, 'u1');
  assert.equal(decoded.email, 'a@gmail.com');
  assert.equal(verifyJwt(tok + 'x', secret), null);
  assert.equal(verifyJwt(tok, 'wrong-secret'), null);

  const expired = createJwt({ sub: 'u1' }, secret, -5);
  assert.equal(verifyJwt(expired, secret), null);

  assert.equal(compareSemver('2.0.1', '2.0.0'), 1);
  assert.equal(compareSemver('2.0.0', '2.0.0'), 0);
  assert.equal(compareSemver('1.9.9', '2.0.0'), -1);

  assert.equal(csvCell('=SUM(A1)'), '"\'=SUM(A1)"');
  assert.equal(csvCell('normal@gmail.com'), '"normal@gmail.com"');
});

test('Portal OAuth callbacks, downloads, heartbeat, blocking, admin auth & CSV export', async () => {
  const portal = createPortalServer({
    dbPath: ':memory:',
    baseUrl: 'http://127.0.0.1:0',
    sessionSecret: 'unit-test-secret-xyz',
    adminEmails: 'owner@gmail.com',
    adminAccessKey: 'super-admin-test-key',
    env: {
      GOOGLE_CLIENT_ID: 'gid',
      GOOGLE_CLIENT_SECRET: 'gsec',
      GITHUB_CLIENT_ID: 'ghid',
      GITHUB_CLIENT_SECRET: 'ghsec',
      WIN_EXE_URL: 'https://example.com/Talently-AI-setup.exe',
      MAC_DMG_URL: 'https://example.com/Talently-AI.dmg'
    },
    exchangeGoogle: async ({ code }) => ({
      provider: 'google',
      providerUserId: `g-${code}`,
      email: code === 'admin' ? 'owner@gmail.com' : 'alice@gmail.com',
      name: code === 'admin' ? 'Owner' : 'Alice',
      avatarUrl: ''
    }),
    exchangeGitHub: async ({ code }) => ({
      provider: 'github',
      providerUserId: `gh-${code}`,
      email: 'bob@users.noreply.github.com',
      name: 'Bob',
      avatarUrl: ''
    })
  });

  await new Promise((resolve) => portal.server.listen(0, '127.0.0.1', resolve));
  const port = portal.server.address().port;
  const base = `http://127.0.0.1:${port}`;

  try {
    // 1. Public login page & logo asset load
    const home = await fetch(`${base}/`);
    assert.equal(home.status, 200);
    const homeHtml = await home.text();
    assert.ok(homeHtml.includes('Continue with Google (Gmail)'));
    assert.ok(homeHtml.includes('Continue with GitHub'));

    const adminHtmlRes = await fetch(`${base}/admin`);
    assert.equal(adminHtmlRes.status, 200);
    const logoRes = await fetch(`${base}/assets/talently-logo.png`);
    assert.equal(logoRes.status, 200);

    // 2. Unauthenticated admin API rejected (401)
    const unauthOv = await fetch(`${base}/api/admin/overview`);
    assert.equal(unauthOv.status, 401);

    // 3. Google desktop OAuth redirect validates state & returns JWT to localhost callback
    const gStart = await fetch(`${base}/auth/google?flow=desktop&desktop_port=54321&desktop_state=nonce123`, { redirect: 'manual' });
    assert.equal(gStart.status, 302);
    const gLoc = new URL(gStart.headers.get('location'));
    const gState = gLoc.searchParams.get('state');
    assert.ok(gState);

    const gCb = await fetch(`${base}/auth/google/callback?code=alice&state=${encodeURIComponent(gState)}`, { redirect: 'manual' });
    assert.equal(gCb.status, 302);
    assert.ok((gCb.headers.get('set-cookie') || '').includes('talently_session='), 'desktop OAuth must also set web dashboard session cookie');
    const deskCb = new URL(gCb.headers.get('location'));
    assert.equal(deskCb.origin, 'http://127.0.0.1:54321');
    assert.equal(deskCb.searchParams.get('state'), 'nonce123');
    assert.equal(deskCb.searchParams.get('email'), 'alice@gmail.com');
    assert.equal(deskCb.searchParams.get('provider'), 'google');
    const aliceToken = deskCb.searchParams.get('token');
    assert.ok(aliceToken);

    // Reusing consumed CSRF state fails
    const replay = await fetch(`${base}/auth/google/callback?code=alice&state=${encodeURIComponent(gState)}`);
    assert.equal(replay.status, 400);

    // 4. GitHub web login sets HttpOnly cookie
    const ghStart = await fetch(`${base}/auth/github?flow=web&next=/`, { redirect: 'manual' });
    const ghState = new URL(ghStart.headers.get('location')).searchParams.get('state');
    const ghCb = await fetch(`${base}/auth/github/callback?code=bob&state=${encodeURIComponent(ghState)}`, { redirect: 'manual' });
    assert.equal(ghCb.status, 302);
    const bobCookie = ghCb.headers.get('set-cookie').split(';')[0];

    // Non-admin customer blocked from /api/admin/* (403)
    const bobAdmin = await fetch(`${base}/api/admin/overview`, { headers: { Cookie: bobCookie } });
    assert.equal(bobAdmin.status, 403);

    // 5. Tracked downloads (guest + signed-in Gmail + signed-in GitHub)
    const dlGuest = await fetch(`${base}/api/download/windows-exe`, { redirect: 'manual' });
    assert.equal(dlGuest.status, 302);
    const dlAlice = await fetch(`${base}/api/download/windows-exe`, {
      redirect: 'manual',
      headers: { Authorization: `Bearer ${aliceToken}` }
    });
    assert.equal(dlAlice.status, 302);
    const dlBob = await fetch(`${base}/api/download/mac-dmg`, {
      redirect: 'manual',
      headers: { Cookie: bobCookie }
    });
    assert.equal(dlBob.status, 302);

    // 6. Desktop heartbeat records version & OS and returns update info
    const hb = await fetch(`${base}/api/desktop/heartbeat`, {
      method: 'POST',
      headers: { Authorization: `Bearer ${aliceToken}`, 'Content-Type': 'application/json' },
      body: JSON.stringify({ appVersion: '2.0.0', os: 'windows' })
    });
    assert.equal(hb.status, 200);
    const hbData = await hb.json();
    assert.equal(hbData.ok, true);
    assert.equal(hbData.updateInfo.updateAvailable, false);

    // 6b. Admin Google login must NOT inflate customer metrics or appear in default list
    const ownerStart = await fetch(`${base}/auth/google?flow=desktop&desktop_port=54322&desktop_state=ownerSt`, { redirect: 'manual' });
    const ownerState = new URL(ownerStart.headers.get('location')).searchParams.get('state');
    const ownerCb = await fetch(`${base}/auth/google/callback?code=admin&state=${encodeURIComponent(ownerState)}`, { redirect: 'manual' });
    const ownerToken = new URL(ownerCb.headers.get('location')).searchParams.get('token');
    await fetch(`${base}/api/desktop/heartbeat`, {
      method: 'POST',
      headers: { Authorization: `Bearer ${ownerToken}`, 'Content-Type': 'application/json' },
      body: JSON.stringify({ appVersion: '2.0.0', os: 'windows' })
    });

    // 7. Admin login via ADMIN_ACCESS_KEY works
    const keyRes = await fetch(`${base}/api/admin/login`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ accessKey: 'super-admin-test-key' })
    });
    assert.equal(keyRes.status, 200);
    const adminCookie = keyRes.headers.get('set-cookie').split(';')[0];

    // Admin overview KPIs match exact customer-only counts (owner excluded)
    const ov = await (await fetch(`${base}/api/admin/overview`, { headers: { Cookie: adminCookie } })).json();
    assert.equal(ov.totalDownloads, 3);
    assert.equal(ov.downloadsByPlatform['windows-exe'], 2);
    assert.equal(ov.downloadsByPlatform['mac-dmg'], 1);
    assert.equal(ov.totalUsers, 2);
    assert.equal(ov.googleUsers, 1);
    assert.equal(ov.githubUsers, 1);
    assert.equal(ov.adminUsersCount, 1);
    assert.equal(ov.activeDesktopNow, 1);
    assert.equal(ov.activeDesktop24h, 1);

    // Admin users list & filter excludes admin by default; includeAdmins=1 exposes it
    const { users } = await (await fetch(`${base}/api/admin/users?provider=google`, { headers: { Cookie: adminCookie } })).json();
    assert.equal(users.length, 1);
    assert.equal(users[0].email, 'alice@gmail.com');
    assert.equal(users[0].downloadCount, 1);
    assert.equal(users[0].isOnline, true);
    const { users: allWithAdmins } = await (await fetch(`${base}/api/admin/users?includeAdmins=1`, { headers: { Cookie: adminCookie } })).json();
    const ownerRow = allWithAdmins.find((u) => u.email === 'owner@gmail.com');
    assert.ok(ownerRow && ownerRow.isAdmin === true);
    const blkOwner = await fetch(`${base}/api/admin/users/${ownerRow.id}`, {
      method: 'PATCH',
      headers: { Cookie: adminCookie, 'Content-Type': 'application/json' },
      body: JSON.stringify({ status: 'blocked' })
    });
    assert.equal(blkOwner.status, 400);

    // Admin updates release version -> desktop heartbeat detects updateAvailable & forceUpdate
    await fetch(`${base}/api/admin/config`, {
      method: 'PUT',
      headers: { Cookie: adminCookie, 'Content-Type': 'application/json' },
      body: JSON.stringify({ latestVersion: '2.1.0', minRequiredVersion: '2.0.5', releaseNotes: 'Faster RAG' })
    });
    // Tauri v2 updater returns 204 until signature is provided
    assert.equal((await fetch(`${base}/api/desktop/updater/windows/x86_64/2.0.0`)).status, 204);
    await fetch(`${base}/api/admin/config`, {
      method: 'PUT',
      headers: { Cookie: adminCookie, 'Content-Type': 'application/json' },
      body: JSON.stringify({ winX64Sig: 'dW50cnVzdGVkIGNvbW1lbnQ6IHNpZ25hdHVyZQo=' })
    });
    const updRes = await fetch(`${base}/api/desktop/updater/windows/x86_64/2.0.0`);
    assert.equal(updRes.status, 200);
    const updJson = await updRes.json();
    assert.equal(updJson.version, '2.1.0');
    assert.equal(updJson.platforms['windows-x86_64'].url, 'https://example.com/Talently-AI-setup.exe');
    assert.equal(updJson.platforms['windows-x86_64'].signature, 'dW50cnVzdGVkIGNvbW1lbnQ6IHNpZ25hdHVyZQo=');
    assert.equal((await fetch(`${base}/api/desktop/updater/windows/x86_64/2.1.0`)).status, 204);
    const hb2 = await (await fetch(`${base}/api/desktop/heartbeat`, {
      method: 'POST',
      headers: { Authorization: `Bearer ${aliceToken}`, 'Content-Type': 'application/json' },
      body: JSON.stringify({ appVersion: '2.0.0', os: 'windows' })
    })).json();
    assert.equal(hb2.updateInfo.updateAvailable, true);
    assert.equal(hb2.updateInfo.forceUpdate, true);

    // Admin blocks Alice -> heartbeat returns 403
    const blk = await fetch(`${base}/api/admin/users/${users[0].id}`, {
      method: 'PATCH',
      headers: { Cookie: adminCookie, 'Content-Type': 'application/json' },
      body: JSON.stringify({ status: 'blocked' })
    });
    assert.equal(blk.status, 200);
    const hbBlocked = await fetch(`${base}/api/desktop/heartbeat`, {
      method: 'POST',
      headers: { Authorization: `Bearer ${aliceToken}`, 'Content-Type': 'application/json' },
      body: JSON.stringify({ appVersion: '2.0.0', os: 'windows' })
    });
    assert.equal(hbBlocked.status, 403);

    // Admin CSV exports work cleanly and exclude admin by default
    const csvRes = await fetch(`${base}/api/admin/export/users.csv`, { headers: { Cookie: adminCookie } });
    assert.equal(csvRes.status, 200);
    const csvText = await csvRes.text();
    assert.ok(csvText.includes('alice@gmail.com'));
    assert.ok(csvText.includes('bob@users.noreply.github.com'));
    assert.ok(!csvText.includes('owner@gmail.com'));

    const dlCsvRes = await fetch(`${base}/api/admin/export/downloads.csv`, { headers: { Cookie: adminCookie } });
    assert.equal(dlCsvRes.status, 200);
    const dlCsvText = await dlCsvRes.text();
    assert.ok(dlCsvText.includes('windows-exe'));
    assert.ok(dlCsvText.includes('Guest'));
  } finally {
    await portal.close();
  }
});

test('Portal email signup/login, password check & 10-min/day quota enforcement', async () => {
  const portal = createPortalServer({
    dbPath: ':memory:',
    baseUrl: 'http://127.0.0.1:0',
    sessionSecret: 'portal-email-quota-secret',
    adminEmails: 'owner@gmail.com'
  });
  await new Promise((resolve) => portal.server.listen(0, '127.0.0.1', resolve));
  const base = `http://127.0.0.1:${portal.server.address().port}`;
  try {
    assert.equal((await fetch(`${base}/signup`)).status, 200);
    const missing = await fetch(`${base}/auth/login`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ email: 'u@example.com', password: 'Password123!' })
    });
    assert.equal(missing.status, 404);
    assert.equal((await missing.json()).code, 'USER_NOT_FOUND');

    const su = await fetch(`${base}/auth/signup`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ name: 'Test User', email: 'u@example.com', password: 'Password123!' })
    });
    assert.equal(su.status, 201);
    const cookie = su.headers.get('set-cookie').split(';')[0];
    assert.equal((await su.json()).quota.remainingSeconds, 600);

    const bad = await fetch(`${base}/auth/login`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ email: 'u@example.com', password: 'WrongPassword' })
    });
    assert.equal(bad.status, 401);

    const ok = await fetch(`${base}/auth/login`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ email: 'u@example.com', password: 'Password123!' })
    });
    assert.equal(ok.status, 200);

    let last = null;
    for (let i = 0; i < 6; i++) {
      const r = await fetch(`${base}/api/desktop/usage`, {
        method: 'POST',
        headers: { Cookie: cookie, 'Content-Type': 'application/json' },
        body: JSON.stringify({ seconds: 120 })
      });
      last = (await r.json()).quota;
    }
    assert.equal(last.exhausted, true);
    assert.equal(last.remainingSeconds, 0);
    assert.equal(last.planId, 'free');

    // Admin assigns Standard (3h = 10800s) -> usage deducts from purchased balance
    const admKeyRes = await fetch(`${base}/api/admin/login`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ accessKey: '' })
    });
    assert.equal(admKeyRes.status, 400);
    const listDirect = portal.db.listUsers({ includeAdmins: true });
    const uRow = listDirect.find((x) => x.email === 'u@example.com');
    const std = portal.db.setUserPlan(uRow.id, { planId: 'standard', mode: 'set' });
    assert.equal(std.planId, 'standard');
    assert.equal(std.isPaid, true);
    assert.equal(std.purchasedSeconds, 10800);
    assert.equal(std.remainingSeconds, 10800);
    const afterUse = (await (await fetch(`${base}/api/desktop/usage`, {
      method: 'POST',
      headers: { Cookie: cookie, 'Content-Type': 'application/json' },
      body: JSON.stringify({ seconds: 180 })
    })).json()).quota;
    assert.equal(afterUse.planId, 'standard');
    assert.equal(afterUse.usedSeconds, 180);
    assert.equal(afterUse.remainingSeconds, 10620);
    assert.equal(afterUse.exhausted, false);

    // Top-up Pro (+7h = +25200s) keeps usedSeconds and adds balance
    const topped = portal.db.setUserPlan(uRow.id, { planId: 'pro', mode: 'add' });
    assert.equal(topped.planId, 'pro');
    assert.equal(topped.purchasedSeconds, 36000);
    assert.equal(topped.usedSeconds, 180);
    assert.equal(topped.remainingSeconds, 35820);
  } finally {
    await portal.close();
  }
});

test('Admin-curated LLM model catalog: seeding, toggles, discovery policy & user filtering', async () => {
  const portal = createPortalServer({
    dbPath: ':memory:',
    baseUrl: 'http://127.0.0.1:0',
    sessionSecret: 'catalog-test-secret-1',
    adminEmails: 'boss@gmail.com',
    env: {
      GOOGLE_CLIENT_ID: 'gid',
      GOOGLE_CLIENT_SECRET: 'gsec'
    },
    exchangeGoogle: async ({ code }) => ({
      provider: 'google',
      providerUserId: `g-${code}`,
      email: code === 'admin' ? 'boss@gmail.com' : 'user@gmail.com',
      name: code === 'admin' ? 'Boss' : 'User',
      avatarUrl: ''
    })
  });

  await new Promise((resolve) => portal.server.listen(0, '127.0.0.1', resolve));
  const base = `http://127.0.0.1:${portal.server.address().port}`;

  const loginDesktop = async (code, port) => {
    const start = await fetch(`${base}/auth/google?flow=desktop&desktop_port=${port}&desktop_state=s${port}`, { redirect: 'manual' });
    const state = new URL(start.headers.get('location')).searchParams.get('state');
    const cb = await fetch(`${base}/auth/google/callback?code=${code}&state=${encodeURIComponent(state)}`, { redirect: 'manual' });
    return new URL(cb.headers.get('location')).searchParams.get('token');
  };

  try {
    const userToken = await loginDesktop('user', 55901);
    const adminToken = await loginDesktop('admin', 55902);

    // 1. Fresh database seeds the builtin catalog; user heartbeat gets only enabled models
    const userHb = await (await fetch(`${base}/api/desktop/heartbeat`, {
      method: 'POST',
      headers: { Authorization: `Bearer ${userToken}`, 'Content-Type': 'application/json' },
      body: JSON.stringify({ appVersion: '2.0.0', os: 'windows' })
    })).json();
    assert.equal(userHb.llmModels.adminView, false);
    assert.ok(userHb.llmModels.models.length >= 20, 'builtin catalog must be seeded');
    assert.ok(userHb.llmModels.models.every((m) => m.enabled === true));
    assert.ok(userHb.llmModels.models.some((m) => m.provider === 'deepseek' && m.id === 'deepseek-flash'));
    assert.ok(userHb.llmModels.updatedAt, 'catalog updatedAt must be set after seeding');

    // 2. Admin heartbeat sees the full admin view
    const adminHb = await (await fetch(`${base}/api/desktop/heartbeat`, {
      method: 'POST',
      headers: { Authorization: `Bearer ${adminToken}`, 'Content-Type': 'application/json' },
      body: JSON.stringify({ appVersion: '2.0.0', os: 'windows' })
    })).json();
    assert.equal(adminHb.llmModels.adminView, true);
    assert.equal(adminHb.llmModels.autoEnableNew, true);

    // 3. Non-admin is locked out of the admin catalog API
    assert.equal((await fetch(`${base}/api/admin/llm-models`, { headers: { Authorization: `Bearer ${userToken}` } })).status, 403);
    assert.equal((await fetch(`${base}/api/admin/llm-models`, {
      method: 'PUT',
      headers: { Authorization: `Bearer ${userToken}`, 'Content-Type': 'application/json' },
      body: JSON.stringify({ models: [] })
    })).status, 403);

    // 4. Admin disables deepseek-flash and adds a custom model
    const putRes = await fetch(`${base}/api/admin/llm-models`, {
      method: 'PUT',
      headers: { Authorization: `Bearer ${adminToken}`, 'Content-Type': 'application/json' },
      body: JSON.stringify({
        models: [
          { provider: 'deepseek', id: 'deepseek-flash', enabled: false },
          { provider: 'groq', id: 'llama-x-99b', label: 'Llama X 99B (Custom)', enabled: true }
        ]
      })
    });
    assert.equal(putRes.status, 200);
    const putJson = await putRes.json();
    assert.equal(putJson.llmModels.adminView, true);
    const dsFlash = putJson.llmModels.models.find((m) => m.provider === 'deepseek' && m.id === 'deepseek-flash');
    assert.equal(dsFlash.enabled, false);

    // 5. User catalog no longer contains the disabled model; custom model visible
    const userCat = await (await fetch(`${base}/api/desktop/llm-models`, { headers: { Authorization: `Bearer ${userToken}` } })).json();
    assert.ok(!userCat.llmModels.models.some((m) => m.id === 'deepseek-flash'));
    assert.ok(userCat.llmModels.models.some((m) => m.id === 'llama-x-99b' && m.enabled === true));
    assert.ok(!userCat.llmModels.models.some((m) => m.enabled === false));

    // 6. Discovered models: deduped against catalog, new ones auto-enabled
    const discRes = await (await fetch(`${base}/api/admin/llm-models/discovered`, {
      method: 'POST',
      headers: { Authorization: `Bearer ${adminToken}`, 'Content-Type': 'application/json' },
      body: JSON.stringify({
        models: [
          { provider: 'deepseek', id: 'deepseek-flash' },
          { provider: 'groq', id: 'llama-4-maverick' },
          { provider: 'chatgpt', id: 'gpt-7-sprint' }
        ]
      })
    })).json();
    assert.equal(discRes.added, 2, 'existing deepseek-flash must be deduped');
    assert.ok(discRes.llmModels.models.some((m) => m.id === 'llama-4-maverick' && m.enabled === true && m.source === 'discovered'));
    // Disabled builtin stays disabled after discovery
    assert.equal(discRes.llmModels.models.find((m) => m.id === 'deepseek-flash').enabled, false);

    // 7. autoEnableNew=false -> newly discovered models start hidden from users
    await fetch(`${base}/api/admin/llm-models`, {
      method: 'PUT',
      headers: { Authorization: `Bearer ${adminToken}`, 'Content-Type': 'application/json' },
      body: JSON.stringify({ autoEnableNew: false })
    });
    const disc2 = await (await fetch(`${base}/api/admin/llm-models/discovered`, {
      method: 'POST',
      headers: { Authorization: `Bearer ${adminToken}`, 'Content-Type': 'application/json' },
      body: JSON.stringify({ models: [{ provider: 'cerebras', id: 'qwen-4-72b' }] })
    })).json();
    assert.equal(disc2.added, 1);
    assert.equal(disc2.llmModels.models.find((m) => m.id === 'qwen-4-72b').enabled, false);
    const userCat2 = await (await fetch(`${base}/api/desktop/llm-models`, { headers: { Authorization: `Bearer ${userToken}` } })).json();
    assert.ok(!userCat2.llmModels.models.some((m) => m.id === 'qwen-4-72b'));

    // 8. Admin re-enables it later; user sees it on the next sync
    await fetch(`${base}/api/admin/llm-models`, {
      method: 'PUT',
      headers: { Authorization: `Bearer ${adminToken}`, 'Content-Type': 'application/json' },
      body: JSON.stringify({ models: [{ provider: 'cerebras', id: 'qwen-4-72b', enabled: true }] })
    });
    const userCat3 = await (await fetch(`${base}/api/desktop/llm-models`, { headers: { Authorization: `Bearer ${userToken}` } })).json();
    assert.ok(userCat3.llmModels.models.some((m) => m.id === 'qwen-4-72b'));

    // 9. Explicit removal deletes a non-builtin entry (builtin can only be disabled)
    const rmRes = await fetch(`${base}/api/admin/llm-models`, {
      method: 'PUT',
      headers: { Authorization: `Bearer ${adminToken}`, 'Content-Type': 'application/json' },
      body: JSON.stringify({ remove: [{ provider: 'groq', id: 'llama-x-99b' }] })
    });
    assert.equal(rmRes.status, 200);
    const adminCatFinal = (await rmRes.json()).llmModels;
    assert.ok(!adminCatFinal.models.some((m) => m.id === 'llama-x-99b'));

    // 10. Invalid payloads rejected cleanly
    assert.equal((await fetch(`${base}/api/admin/llm-models`, {
      method: 'PUT',
      headers: { Authorization: `Bearer ${adminToken}`, 'Content-Type': 'application/json' },
      body: JSON.stringify({})
    })).status, 400);
    assert.equal((await fetch(`${base}/api/admin/llm-models/discovered`, {
      method: 'POST',
      headers: { Authorization: `Bearer ${adminToken}`, 'Content-Type': 'application/json' },
      body: JSON.stringify({ models: [] })
    })).status, 400);

    // 11. Unauthenticated desktop catalog fetch rejected
    assert.equal((await fetch(`${base}/api/desktop/llm-models`)).status, 401);
  } finally {
    await portal.close();
  }
});

test('Portal /api/ai/stream relay enforces auth, quota, and admin model gates', async () => {
  const seen = [];
  const portal = createPortalServer({
    dbPath: ':memory:',
    baseUrl: 'http://127.0.0.1:0',
    sessionSecret: 'portal-relay-secret-1',
    adminEmails: 'boss@gmail.com',
    env: { OPENAI_API_KEY: 'sk-node-secret', GEMINI_API_KEY: 'gm-node-secret' },
    fetch: async (targetUrl, opts = {}) => {
      seen.push({ url: String(targetUrl), headers: opts.headers || {} });
      return new Response('data: {"ok":true}\n\n', {
        status: 200,
        headers: { 'Content-Type': 'text/event-stream; charset=utf-8' }
      });
    }
  });
  await new Promise((resolve) => portal.server.listen(0, '127.0.0.1', resolve));
  const base = `http://127.0.0.1:${portal.server.address().port}`;
  try {
    const su = await fetch(`${base}/auth/signup`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ name: 'R', email: 'r@example.com', password: 'Password123!' })
    });
    const cookie = su.headers.get('set-cookie').split(';')[0];

    const st = await (await fetch(`${base}/auth/status`)).json();
    assert.deepEqual(st.cloudKeys.providers.sort(), ['chatgpt', 'gemini', 'gemini2']);
    assert.deepEqual(st.cloudKeys.stt, ['gemini']);

    assert.equal((await fetch(`${base}/api/ai/stream`, { method: 'POST', body: '{}' })).status, 401);

    const ok = await fetch(`${base}/api/ai/stream`, {
      method: 'POST',
      headers: { Cookie: cookie, 'Content-Type': 'application/json' },
      body: JSON.stringify({ provider: 'chatgpt', model: 'gpt-6-luna', body: { model: 'gpt-6-luna' } })
    });
    assert.equal(ok.status, 200);
    assert.equal(ok.headers.get('x-talently-relay'), '1');
    assert.equal(seen[0].headers.Authorization, 'Bearer sk-node-secret');

    const miss = await fetch(`${base}/api/ai/stream`, {
      method: 'POST',
      headers: { Cookie: cookie, 'Content-Type': 'application/json' },
      body: JSON.stringify({ provider: 'groq', model: 'openai/gpt-oss-120b', body: {} })
    });
    assert.equal(miss.status, 503);
  } finally {
    await portal.close();
  }
});

test('Portal model relabeling and Free/Paid tier locking', async () => {
  const portal = createPortalServer({
    dbPath: ':memory:',
    baseUrl: 'http://127.0.0.1:0',
    sessionSecret: 'portal-tier-lock-secret',
    adminEmails: 'boss@gmail.com',
    env: { GOOGLE_CLIENT_ID: 'gid', GOOGLE_CLIENT_SECRET: 'gsec', GEMINI_API_KEY: 'gm-node-tier-secret' },
    exchangeGoogle: async () => ({
      provider: 'google',
      providerUserId: 'g-adm',
      email: 'boss@gmail.com',
      name: 'Boss',
      avatarUrl: ''
    }),
    fetch: async () => new Response('data: {"ok":true}\n\n', {
      status: 200,
      headers: { 'Content-Type': 'text/event-stream; charset=utf-8' }
    })
  });
  await new Promise((resolve) => portal.server.listen(0, '127.0.0.1', resolve));
  const base = `http://127.0.0.1:${portal.server.address().port}`;
  try {
    const start = await fetch(`${base}/auth/google?flow=desktop&desktop_port=55991&desktop_state=s1`, { redirect: 'manual' });
    const state = new URL(start.headers.get('location')).searchParams.get('state');
    const cb = await fetch(`${base}/auth/google/callback?code=adm&state=${encodeURIComponent(state)}`, { redirect: 'manual' });
    const admTok = new URL(cb.headers.get('location')).searchParams.get('token');

    const suFree = await fetch(`${base}/auth/signup`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ name: 'FreeUser', email: 'f@example.com', password: 'Password123!' })
    });
    const freeCookie = suFree.headers.get('set-cookie').split(';')[0];

    const suPaid = await fetch(`${base}/auth/signup`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ name: 'PaidUser', email: 'p@example.com', password: 'Password123!' })
    });
    const paidJson = await suPaid.json();
    const paidCookie = suPaid.headers.get('set-cookie').split(';')[0];
    await fetch(`${base}/api/admin/users/${paidJson.user.id}/plan`, {
      method: 'PUT',
      headers: { Authorization: `Bearer ${admTok}`, 'Content-Type': 'application/json' },
      body: JSON.stringify({ planId: 'standard', mode: 'set' })
    });

    await fetch(`${base}/api/admin/llm-models`, {
      method: 'PUT',
      headers: { Authorization: `Bearer ${admTok}`, 'Content-Type': 'application/json' },
      body: JSON.stringify({
        models: [
          { provider: 'gemini', id: 'gemini-3.5-flash-lite', label: 'Daily Fast', enabled: true, tierAccess: 'free' },
          { provider: 'gemini2', id: 'gemini-4-hydrogen', label: 'Pro Brain', enabled: true, tierAccess: 'paid' }
        ]
      })
    });

    const freeCat = await (await fetch(`${base}/api/desktop/llm-models`, { headers: { Cookie: freeCookie } })).json();
    const freeFlash = freeCat.llmModels.models.find((m) => m.provider === 'gemini' && m.id === 'gemini-3.5-flash-lite');
    const freePaid = freeCat.llmModels.models.find((m) => m.provider === 'gemini2' && m.id === 'gemini-4-hydrogen');
    assert.equal(freeFlash.label, 'Daily Fast');
    assert.equal(freeFlash.locked, false);
    assert.ok(freePaid && freePaid.locked === true && freePaid.tierAccess === 'paid' && freePaid.label === 'Pro Brain');

    const paidCat = await (await fetch(`${base}/api/desktop/llm-models`, { headers: { Cookie: paidCookie } })).json();
    const paidPro = paidCat.llmModels.models.find((m) => m.provider === 'gemini2' && m.id === 'gemini-4-hydrogen');
    assert.equal(paidPro.label, 'Pro Brain');
    assert.equal(paidPro.locked, false);
    assert.ok(!paidCat.llmModels.models.some((m) => m.provider === 'gemini' && m.id === 'gemini-3.5-flash-lite'));

    const blockedFree = await fetch(`${base}/api/ai/stream`, {
      method: 'POST',
      headers: { Cookie: freeCookie, 'Content-Type': 'application/json' },
      body: JSON.stringify({ provider: 'gemini2', model: 'gemini-4-hydrogen', body: {} })
    });
    assert.equal(blockedFree.status, 403);
    assert.equal((await blockedFree.json()).code, 'PLAN_UPGRADE_REQUIRED');

    const blockedPaid = await fetch(`${base}/api/ai/stream`, {
      method: 'POST',
      headers: { Cookie: paidCookie, 'Content-Type': 'application/json' },
      body: JSON.stringify({ provider: 'gemini', model: 'gemini-3.5-flash-lite', body: {} })
    });
    assert.equal(blockedPaid.status, 403);
    assert.equal((await blockedPaid.json()).code, 'MODEL_TIER_MISMATCH');

    const okPaid = await fetch(`${base}/api/ai/stream`, {
      method: 'POST',
      headers: { Cookie: paidCookie, 'Content-Type': 'application/json' },
      body: JSON.stringify({ provider: 'gemini2', model: 'gemini-4-hydrogen', body: {} })
    });
    assert.equal(okPaid.status, 200);
  } finally {
    await portal.close();
  }
});

test('Portal cloud vault: AES-GCM tokens, /dashboard, Drive appDataFolder, GitHub private repo, 10-file cap', async () => {
  const enc = encryptVaultToken('node-refresh-123', 'node-vault-sec');
  assert.ok(enc.startsWith('v1:') && !enc.includes('node-refresh-123'));
  assert.equal(decryptVaultToken(enc, 'node-vault-sec'), 'node-refresh-123');
  assert.equal(decryptVaultToken(enc, 'bad-secret'), null);

  const driveFiles = new Map();
  let driveSeq = 1;
  let lastDriveUpload = '';
  const portal = createPortalServer({
    dbPath: ':memory:',
    baseUrl: 'http://127.0.0.1:0',
    sessionSecret: 'node-vault-sec',
    env: { GOOGLE_CLIENT_ID: 'gid', GOOGLE_CLIENT_SECRET: 'gsec' },
    exchangeGoogle: async () => ({
      provider: 'google',
      providerUserId: 'g-node-v1',
      email: 'nv@gmail.com',
      name: 'NodeV',
      avatarUrl: '',
      storageToken: 'g-ref-node',
      storageTokenKind: 'refresh',
      storageScope: 'openid email profile https://www.googleapis.com/auth/drive.appdata'
    }),
    fetch: async (targetUrl, opts = {}) => {
      const u = String(targetUrl);
      const m = String(opts.method || 'GET').toUpperCase();
      if (u === 'https://oauth2.googleapis.com/token') {
        return new Response(JSON.stringify({ access_token: 'g-acc' }), { status: 200, headers: { 'Content-Type': 'application/json' } });
      }
      if (u.startsWith('https://www.googleapis.com/upload/drive/v3/files')) {
        lastDriveUpload = Buffer.from(opts.body).toString('utf8');
        const id = `drv_${driveSeq++}`;
        driveFiles.set(id, Buffer.from('node-resume-ok'));
        return new Response(JSON.stringify({ id }), { status: 200, headers: { 'Content-Type': 'application/json' } });
      }
      const match = u.match(/^https:\/\/www\.googleapis\.com\/drive\/v3\/files\/([^?]+)/);
      if (match) {
        const id = decodeURIComponent(match[1]);
        if (m === 'DELETE') { driveFiles.delete(id); return new Response('', { status: 204 }); }
        return new Response(driveFiles.get(id), { status: driveFiles.has(id) ? 200 : 404 });
      }
      throw new Error(`Unexpected fetch ${m} ${u}`);
    }
  });
  await new Promise((resolve) => portal.server.listen(0, '127.0.0.1', resolve));
  const base = `http://127.0.0.1:${portal.server.address().port}`;
  try {
    assert.equal((await fetch(`${base}/dashboard`)).status, 200);
    const start = await fetch(`${base}/auth/google?flow=web&next=/`, { redirect: 'manual' });
    const gLoc = new URL(start.headers.get('location'));
    assert.ok(gLoc.searchParams.get('scope').includes('drive.appdata'));
    const cb = await fetch(`${base}/auth/google/callback?code=c&state=${encodeURIComponent(gLoc.searchParams.get('state'))}`, { redirect: 'manual' });
    assert.equal(cb.headers.get('location'), '/dashboard');
    const cookie = cb.headers.get('set-cookie').split(';')[0];

    const up = await fetch(`${base}/api/user/files`, {
      method: 'POST',
      headers: { Cookie: cookie, 'Content-Type': 'application/json' },
      body: JSON.stringify({ filename: 'cv.pdf', base64Data: Buffer.from('node-resume-ok').toString('base64') })
    });
    assert.equal(up.status, 201);
    assert.ok(lastDriveUpload.includes('"parents":["appDataFolder"]'));
    const f1 = (await up.json()).file.id;

    for (let i = 2; i <= 10; i++) {
      const r = await fetch(`${base}/api/user/files`, {
        method: 'POST',
        headers: { Cookie: cookie, 'Content-Type': 'application/json' },
        body: JSON.stringify({ filename: `n${i}.txt`, base64Data: Buffer.from(`x${i}`).toString('base64') })
      });
      assert.equal(r.status, 201);
    }
    const over = await fetch(`${base}/api/user/files`, {
      method: 'POST',
      headers: { Cookie: cookie, 'Content-Type': 'application/json' },
      body: JSON.stringify({ filename: 'n11.txt', base64Data: Buffer.from('x11').toString('base64') })
    });
    assert.equal(over.status, 409);

    const dl = await (await fetch(`${base}/api/user/files/${f1}?format=json`, { headers: { Cookie: cookie } })).json();
    assert.equal(Buffer.from(dl.base64Data, 'base64').toString('utf8'), 'node-resume-ok');
    assert.equal((await fetch(`${base}/api/user/files/${f1}`, { method: 'DELETE', headers: { Cookie: cookie } })).status, 200);
  } finally {
    await portal.close();
  }
});
