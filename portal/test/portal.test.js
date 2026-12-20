'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const { createPortalServer } = require('../server');
const { createJwt, verifyJwt, csvCell, compareSemver } = require('../auth');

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
