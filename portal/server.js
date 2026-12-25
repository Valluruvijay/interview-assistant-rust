'use strict';

const http = require('node:http');
const fs = require('node:fs');
const path = require('node:path');
const crypto = require('node:crypto');
const { createPortalDb } = require('./db');
const {
  createJwt,
  verifyJwt,
  safeEqual,
  parseCookies,
  buildCookie,
  compareSemver,
  csvCell,
  hashIp,
  hashPassword,
  verifyPassword,
  isValidEmail,
  exchangeGoogleCode,
  exchangeGitHubCode
} = require('./auth');

const USER_COOKIE = 'talently_session';
const ADMIN_COOKIE = 'talently_admin';
const PUBLIC_DIR = path.join(__dirname, 'public');
const DEFAULT_BUNDLE_DIR = path.resolve(__dirname, '..', 'src-tauri', 'target', 'release', 'bundle');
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

function getCloudKeysSummary(env = {}) {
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
      headers: { 'Content-Type': 'application/json', 'x-goog-api-key': apiKey }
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
    headers: { 'Content-Type': 'application/json', Authorization: `Bearer ${apiKey}` }
  };
}

function loadDotEnv(envPath) {
  if (!fs.existsSync(envPath)) return;
  const lines = fs.readFileSync(envPath, 'utf8').split(/\r?\n/);
  for (const line of lines) {
    const trimmed = line.trim();
    if (!trimmed || trimmed.startsWith('#')) continue;
    const eq = trimmed.indexOf('=');
    if (eq <= 0) continue;
    const key = trimmed.slice(0, eq).trim();
    let val = trimmed.slice(eq + 1).trim();
    if ((val.startsWith('"') && val.endsWith('"')) || (val.startsWith("'") && val.endsWith("'"))) {
      val = val.slice(1, -1);
    }
    if (process.env[key] === undefined) {
      process.env[key] = val;
    }
  }
}

function sendJson(res, status, data, extraHeaders = {}) {
  const body = JSON.stringify(data);
  res.writeHead(status, {
    'Content-Type': 'application/json; charset=utf-8',
    'X-Content-Type-Options': 'nosniff',
    'Cache-Control': 'no-store',
    ...extraHeaders
  });
  res.end(body);
}

function sendHtml(res, status, html, extraHeaders = {}) {
  res.writeHead(status, {
    'Content-Type': 'text/html; charset=utf-8',
    'X-Content-Type-Options': 'nosniff',
    'X-Frame-Options': 'DENY',
    'Referrer-Policy': 'strict-origin-when-cross-origin',
    ...extraHeaders
  });
  res.end(html);
}

function redirect(res, location, extraHeaders = {}) {
  res.writeHead(302, {
    Location: location,
    'Cache-Control': 'no-store',
    ...extraHeaders
  });
  res.end();
}

function readJsonBody(req, maxBytes = 64 * 1024) {
  return new Promise((resolve, reject) => {
    let size = 0;
    const chunks = [];
    req.on('data', (chunk) => {
      size += chunk.length;
      if (size > maxBytes) {
        reject(new Error('Request body too large'));
        req.destroy();
        return;
      }
      chunks.push(chunk);
    });
    req.on('end', () => {
      if (!chunks.length) return resolve({});
      try {
        resolve(JSON.parse(Buffer.concat(chunks).toString('utf8')));
      } catch {
        reject(new Error('Invalid JSON payload'));
      }
    });
    req.on('error', reject);
  });
}

function escHtml(s) {
  return String(s || '')
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;');
}

function messagePage(title, bodyHtml, linkHref = '/', linkText = '← Back to Talently AI') {
  return `<!DOCTYPE html>
<html lang="en"><head><meta charset="UTF-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>${escHtml(title)} — Talently AI</title>
<style>
  body { margin:0; min-height:100vh; display:flex; align-items:center; justify-content:center;
         background:#070a10; color:#f1f5f9; font-family:-apple-system,BlinkMacSystemFont,'Segoe UI',sans-serif; padding:24px; }
  .card { max-width:480px; width:100%; background:#0f1623; border:1px solid #243045; border-radius:16px; padding:28px; box-shadow:0 20px 60px rgba(0,0,0,.5); }
  h1 { font-size:20px; margin:0 0 10px; }
  p { color:#94a3b8; font-size:14px; line-height:1.6; margin:0 0 18px; }
  code { background:#1e293b; color:#67e8f9; padding:2px 6px; border-radius:5px; font-size:12.5px; }
  a.btn { display:inline-block; background:#10b981; color:#042f2e; font-weight:700; text-decoration:none; padding:10px 16px; border-radius:10px; font-size:13.5px; }
</style></head>
<body><div class="card"><h1>${escHtml(title)}</h1>${bodyHtml}<a class="btn" href="${escHtml(linkHref)}">${escHtml(linkText)}</a></div></body></html>`;
}

function findLocalBundleFile(platform, bundleDir = DEFAULT_BUNDLE_DIR) {
  const dirMap = {
    'windows-exe': { sub: 'nsis', ext: '.exe' },
    'windows-msi': { sub: 'msi', ext: '.msi' },
    'mac-dmg': { sub: 'dmg', ext: '.dmg' }
  };
  const spec = dirMap[platform];
  if (!spec) return null;
  const fullDir = path.join(bundleDir, spec.sub);
  if (!fs.existsSync(fullDir)) return null;
  const entries = fs.readdirSync(fullDir)
    .filter((f) => f.toLowerCase().endsWith(spec.ext))
    .map((f) => {
      const p = path.join(fullDir, f);
      return { name: f, path: p, mtime: fs.statSync(p).mtimeMs };
    })
    .sort((a, b) => b.mtime - a.mtime);
  return entries[0] || null;
}

function createPortalServer(options = {}) {
  const env = options.env || process.env;
  const baseUrl = String(options.baseUrl || env.BASE_URL || `http://localhost:${env.PORT || 3456}`).replace(/\/+$/, '');
  const isHttps = baseUrl.startsWith('https://');
  const sessionSecret = options.sessionSecret || env.SESSION_SECRET || crypto.randomBytes(32).toString('hex');
  if (!options.sessionSecret && !env.SESSION_SECRET) {
    console.warn('[talently-portal] SESSION_SECRET not set — using ephemeral secret for this run. Set SESSION_SECRET in .env for production.');
  }
  const ipSalt = crypto.createHash('sha256').update(`ip:${sessionSecret}`).digest('hex').slice(0, 16);

  const adminEmails = new Set(
    String(options.adminEmails ?? env.ADMIN_EMAILS ?? '')
      .split(',')
      .map((s) => s.trim().toLowerCase())
      .filter(Boolean)
  );
  const adminAccessKey = String(options.adminAccessKey ?? env.ADMIN_ACCESS_KEY ?? '').trim();

  const googleClientId = String(env.GOOGLE_CLIENT_ID || '').trim();
  const googleClientSecret = String(env.GOOGLE_CLIENT_SECRET || '').trim();
  const githubClientId = String(env.GITHUB_CLIENT_ID || '').trim();
  const githubClientSecret = String(env.GITHUB_CLIENT_SECRET || '').trim();

  const allowDevSimulation = env.ALLOW_DEV_SIMULATION === 'true' || options.allowDevSimulation === true;
  const bundleDir = options.bundleDir || DEFAULT_BUNDLE_DIR;

  const db = createPortalDb(options.dbPath || env.DB_PATH || path.join(__dirname, 'data', 'talently.sqlite'), {
    latestVersion: env.LATEST_VERSION || '2.0.0',
    minRequiredVersion: env.MIN_REQUIRED_VERSION || '2.0.0',
    winExeUrl: env.WIN_EXE_URL || '',
    winMsiUrl: env.WIN_MSI_URL || '',
    winArm64Url: env.WIN_ARM64_URL || '',
    macDmgUrl: env.MAC_DMG_URL || '',
    macUpdaterUrl: env.MAC_UPDATER_URL || ''
  });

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

  function getAuthUser(req) {
    const cookies = parseCookies(req.headers.cookie);
    let token = '';
    const authHdr = String(req.headers.authorization || '');
    if (authHdr.toLowerCase().startsWith('bearer ')) {
      token = authHdr.slice(7).trim();
    } else if (cookies[USER_COOKIE]) {
      token = cookies[USER_COOKIE];
    }
    if (!token) return null;
    const payload = verifyJwt(token, sessionSecret);
    if (!payload || !payload.sub) return null;
    return db.getUserById(payload.sub);
  }

  function checkIsAdmin(req, user) {
    if (user && user.status === 'active' && adminEmails.has(String(user.email || '').toLowerCase())) {
      return { ok: true, via: 'oauth', email: user.email };
    }
    const cookies = parseCookies(req.headers.cookie);
    const hdrKey = String(req.headers['x-admin-key'] || '').trim();
    if (adminAccessKey && hdrKey && safeEqual(hdrKey, adminAccessKey)) {
      return { ok: true, via: 'key', email: 'admin-key' };
    }
    if (cookies[ADMIN_COOKIE]) {
      const p = verifyJwt(cookies[ADMIN_COOKIE], sessionSecret);
      if (p && p.role === 'admin' && adminAccessKey) {
        return { ok: true, via: 'key-cookie', email: 'admin' };
      }
    }
    return { ok: false, via: '', email: '' };
  }

  function buildUpdateInfo(currentVersion = '0.0.0') {
    const cfg = db.getConfig();
    const updateAvailable = compareSemver(cfg.latestVersion, currentVersion) > 0;
    const forceUpdate = compareSemver(cfg.minRequiredVersion, currentVersion) > 0;
    return {
      latestVersion: cfg.latestVersion,
      minRequiredVersion: cfg.minRequiredVersion,
      updateAvailable,
      forceUpdate,
      releaseNotes: cfg.releaseNotes,
      downloadUrls: {
        windowsExe: `${baseUrl}/api/download/windows-exe`,
        windowsMsi: `${baseUrl}/api/download/windows-msi`,
        macDmg: `${baseUrl}/api/download/mac-dmg`
      }
    };
  }

  function serveStatic(res, filePath, contentType) {
    if (!fs.existsSync(filePath)) return sendJson(res, 404, { error: 'Not found' });
    const data = fs.readFileSync(filePath);
    res.writeHead(200, {
      'Content-Type': contentType,
      'X-Content-Type-Options': 'nosniff',
      'Cache-Control': filePath.endsWith('.html') ? 'no-cache' : 'public, max-age=3600'
    });
    res.end(data);
  }

  const exchangeGoogle = options.exchangeGoogle || exchangeGoogleCode;
  const exchangeGitHub = options.exchangeGitHub || exchangeGitHubCode;

  async function handleOAuthStart(req, res, urlObj, provider) {
    const isGoogle = provider === 'google';
    const configured = isGoogle ? Boolean(googleClientId && googleClientSecret) : Boolean(githubClientId && githubClientSecret);
    const flow = urlObj.searchParams.get('flow') === 'desktop' ? 'desktop' : 'web';
    const nextPath = urlObj.searchParams.get('next') || '/';
    const desktopPortRaw = parseInt(urlObj.searchParams.get('desktop_port') || '', 10);
    const desktopPort = flow === 'desktop' && Number.isInteger(desktopPortRaw) && desktopPortRaw >= 1024 && desktopPortRaw <= 65535
      ? desktopPortRaw
      : null;
    const desktopState = flow === 'desktop' ? String(urlObj.searchParams.get('desktop_state') || '').slice(0, 128) : '';

    if (flow === 'desktop' && !desktopPort) {
      return sendHtml(res, 400, messagePage('Invalid Desktop Callback', '<p>Missing valid localhost callback port from the Talently AI desktop app.</p>'));
    }

    if (!configured) {
      const label = isGoogle ? 'Google (Gmail)' : 'GitHub';
      const envHint = isGoogle ? '<code>GOOGLE_CLIENT_ID</code> and <code>GOOGLE_CLIENT_SECRET</code>' : '<code>GITHUB_CLIENT_ID</code> and <code>GITHUB_CLIENT_SECRET</code>';
      const cbUri = `${baseUrl}/auth/${provider}/callback`;
      return sendHtml(
        res,
        503,
        messagePage(
          `${label} OAuth Not Configured Yet`,
          `<p>Add ${envHint} inside <code>portal/.env</code> and restart the portal server.</p><p>Authorized Redirect / Callback URL:<br><code>${escHtml(cbUri)}</code></p>`
        )
      );
    }

    const state = crypto.randomBytes(24).toString('base64url');
    db.createOAuthState({ state, provider, flow, nextPath, desktopPort, desktopState });
    const redirectUri = `${baseUrl}/auth/${provider}/callback`;

    if (isGoogle) {
      const authUrl = new URL('https://accounts.google.com/o/oauth2/v2/auth');
      authUrl.searchParams.set('client_id', googleClientId);
      authUrl.searchParams.set('redirect_uri', redirectUri);
      authUrl.searchParams.set('response_type', 'code');
      authUrl.searchParams.set('scope', 'openid email profile');
      authUrl.searchParams.set('state', state);
      authUrl.searchParams.set('prompt', 'select_account');
      return redirect(res, authUrl.toString());
    }

    const ghUrl = new URL('https://github.com/login/oauth/authorize');
    ghUrl.searchParams.set('client_id', githubClientId);
    ghUrl.searchParams.set('redirect_uri', redirectUri);
    ghUrl.searchParams.set('scope', 'read:user user:email');
    ghUrl.searchParams.set('state', state);
    return redirect(res, ghUrl.toString());
  }

  async function handleOAuthCallback(req, res, urlObj, provider) {
    const errParam = urlObj.searchParams.get('error');
    if (errParam) {
      return sendHtml(res, 400, messagePage('Sign-In Cancelled', `<p>Provider returned: <code>${escHtml(errParam)}</code></p>`));
    }
    const code = urlObj.searchParams.get('code') || '';
    const state = urlObj.searchParams.get('state') || '';
    const saved = db.consumeOAuthState(state, provider);
    if (!code || !saved) {
      return sendHtml(res, 400, messagePage('Invalid or Expired Sign-In Session', '<p>Please return to the login page and try signing in again.</p>'));
    }

    try {
      const redirectUri = `${baseUrl}/auth/${provider}/callback`;
      const profile = provider === 'google'
        ? await exchangeGoogle({ code, clientId: googleClientId, clientSecret: googleClientSecret, redirectUri })
        : await exchangeGitHub({ code, clientId: githubClientId, clientSecret: githubClientSecret, redirectUri });

      const user = db.upsertOAuthUser(profile);
      if (user.status === 'blocked') {
        return sendHtml(res, 403, messagePage('Account Blocked', '<p>Your Talently AI account has been paused by the administrator.</p>'));
      }

      const token = createJwt({ sub: user.id, email: user.email, provider: user.provider }, sessionSecret);
      if (saved.flow === 'desktop' && saved.desktopPort) {
        const cb = new URL(`http://127.0.0.1:${saved.desktopPort}/callback`);
        cb.searchParams.set('token', token);
        cb.searchParams.set('state', saved.desktopState || '');
        cb.searchParams.set('email', user.email);
        cb.searchParams.set('name', user.name);
        cb.searchParams.set('provider', user.provider);
        cb.searchParams.set('avatar', user.avatarUrl || '');
        return redirect(res, cb.toString());
      }

      return redirect(res, saved.nextPath || '/', {
        'Set-Cookie': buildCookie(USER_COOKIE, token, { secure: isHttps })
      });
    } catch (err) {
      return sendHtml(res, 502, messagePage('OAuth Sign-In Failed', `<p>${escHtml(err.message)}</p>`));
    }
  }

  const server = http.createServer(async (req, res) => {
    try {
      const urlObj = new URL(req.url || '/', baseUrl);
      const pathname = urlObj.pathname;
      const method = (req.method || 'GET').toUpperCase();

      // Static pages & brand logo
      if (method === 'GET' && (pathname === '/' || pathname === '/login' || pathname === '/signup')) {
        return serveStatic(res, path.join(PUBLIC_DIR, 'index.html'), 'text/html; charset=utf-8');
      }
      if (method === 'GET' && pathname === '/admin') {
        return serveStatic(res, path.join(PUBLIC_DIR, 'admin.html'), 'text/html; charset=utf-8');
      }
      if (method === 'GET' && pathname === '/assets/talently-logo.png') {
        return serveStatic(res, path.join(PUBLIC_DIR, 'assets', 'talently-logo.png'), 'image/png');
      }

      // Auth status & OAuth routes
      if (method === 'GET' && pathname === '/auth/status') {
        const user = getAuthUser(req);
        const admin = checkIsAdmin(req, user);
        return sendJson(res, 200, {
          googleConfigured: Boolean(googleClientId && googleClientSecret),
          githubConfigured: Boolean(githubClientId && githubClientSecret),
          adminKeyConfigured: Boolean(adminAccessKey),
          devSimulationEnabled: allowDevSimulation,
          user: user && user.status === 'active' ? user : null,
          quota: user && user.status === 'active' ? db.getUserQuota(user.id, admin.ok) : null,
          isAdmin: admin.ok,
          adminVia: admin.via,
          cloudKeys: getCloudKeysSummary(options.env || process.env),
          installers: {
            windowsExeAvailable: Boolean(db.getConfig().winExeUrl || findLocalBundleFile('windows-exe', bundleDir)),
            windowsMsiAvailable: Boolean(db.getConfig().winMsiUrl || findLocalBundleFile('windows-msi', bundleDir)),
            macDmgAvailable: Boolean(db.getConfig().macDmgUrl || findLocalBundleFile('mac-dmg', bundleDir))
          },
          appConfig: {
            latestVersion: db.getConfig().latestVersion,
            releaseNotes: db.getConfig().releaseNotes
          }
        });
      }
      if (method === 'GET' && pathname === '/auth/google') return handleOAuthStart(req, res, urlObj, 'google');
      if (method === 'GET' && pathname === '/auth/github') return handleOAuthStart(req, res, urlObj, 'github');
      if (method === 'GET' && pathname === '/auth/google/callback') return handleOAuthCallback(req, res, urlObj, 'google');
      if (method === 'GET' && pathname === '/auth/github/callback') return handleOAuthCallback(req, res, urlObj, 'github');
      // Email + Password Sign Up
      if (method === 'POST' && pathname === '/auth/signup') {
        const body = await readJsonBody(req);
        const email = String(body.email || '').trim().toLowerCase();
        const password = String(body.password || '');
        const name = String(body.name || '').trim().slice(0, 80) || email.split('@')[0];
        if (!isValidEmail(email)) return sendJson(res, 400, { error: 'Please enter a valid email address.', code: 'INVALID_EMAIL' });
        if (password.length < 8) return sendJson(res, 400, { error: 'Password must be at least 8 characters.', code: 'WEAK_PASSWORD' });
        if (adminEmails.has(email)) {
          return sendJson(res, 403, { error: 'Administrator accounts must sign in with Google or GitHub.', code: 'ADMIN_OAUTH_ONLY' });
        }
        const existing = db.findUserByEmail(email);
        if (existing) {
          if (existing.provider !== 'email') {
            return sendJson(res, 409, {
              error: `This email is already registered with ${existing.provider === 'google' ? 'Google' : 'GitHub'}. Please sign in with that button.`,
              code: 'OAUTH_ACCOUNT_EXISTS',
              provider: existing.provider
            });
          }
          return sendJson(res, 409, { error: 'An account with this email already exists. Please log in instead.', code: 'EMAIL_EXISTS' });
        }
        const user = db.createEmailUser({ email, name, passwordHash: hashPassword(password) });
        const token = createJwt({ sub: user.id, email: user.email, provider: 'email' }, sessionSecret);
        const isAdm = adminEmails.has(email);
        const portRaw = parseInt(body.desktop_port || '', 10);
        if (body.flow === 'desktop' && Number.isInteger(portRaw) && portRaw >= 1024 && portRaw <= 65535) {
          const cb = new URL(`http://127.0.0.1:${portRaw}/callback`);
          cb.searchParams.set('token', token);
          cb.searchParams.set('state', String(body.desktop_state || '').slice(0, 128));
          cb.searchParams.set('email', user.email);
          cb.searchParams.set('name', user.name);
          cb.searchParams.set('provider', 'email');
          cb.searchParams.set('avatar', '');
          cb.searchParams.set('is_admin', String(isAdm));
          return sendJson(res, 201, { ok: true, user, redirectUrl: cb.toString() });
        }
        return sendJson(res, 201, { ok: true, user, quota: db.getUserQuota(user.id, isAdm) }, {
          'Set-Cookie': buildCookie(USER_COOKIE, token, { secure: isHttps })
        });
      }

      // Email + Password Login
      if (method === 'POST' && pathname === '/auth/login') {
        const body = await readJsonBody(req);
        const email = String(body.email || '').trim().toLowerCase();
        const password = String(body.password || '');
        if (!isValidEmail(email)) return sendJson(res, 400, { error: 'Please enter a valid email address.', code: 'INVALID_EMAIL' });
        const existing = db.findUserByEmail(email);
        if (!existing) {
          return sendJson(res, 404, { error: 'No account found with this email. Please sign up first.', code: 'USER_NOT_FOUND' });
        }
        const pwHash = db.getPasswordHash(existing.id);
        if (!pwHash) {
          return sendJson(res, 409, {
            error: `This email uses ${existing.provider === 'google' ? 'Google' : 'GitHub'} sign-in. Please click that button.`,
            code: 'USE_OAUTH',
            provider: existing.provider
          });
        }
        if (existing.status === 'blocked') {
          return sendJson(res, 403, { error: 'Your Talently AI account has been paused by the administrator.', code: 'BLOCKED' });
        }
        if (!verifyPassword(password, pwHash)) {
          return sendJson(res, 401, { error: 'Incorrect password. Please try again.', code: 'INVALID_PASSWORD' });
        }
        const user = db.recordUserLogin(existing.id);
        const token = createJwt({ sub: user.id, email: user.email, provider: user.provider }, sessionSecret);
        const isAdm = adminEmails.has(email);
        const portRaw = parseInt(body.desktop_port || '', 10);
        if (body.flow === 'desktop' && Number.isInteger(portRaw) && portRaw >= 1024 && portRaw <= 65535) {
          const cb = new URL(`http://127.0.0.1:${portRaw}/callback`);
          cb.searchParams.set('token', token);
          cb.searchParams.set('state', String(body.desktop_state || '').slice(0, 128));
          cb.searchParams.set('email', user.email);
          cb.searchParams.set('name', user.name);
          cb.searchParams.set('provider', user.provider);
          cb.searchParams.set('avatar', user.avatarUrl || '');
          cb.searchParams.set('is_admin', String(isAdm));
          return sendJson(res, 200, { ok: true, user, redirectUrl: cb.toString() });
        }
        return sendJson(res, 200, { ok: true, user, quota: db.getUserQuota(user.id, isAdm) }, {
          'Set-Cookie': buildCookie(USER_COOKIE, token, { secure: isHttps })
        });
      }

      if (method === 'POST' && pathname === '/auth/logout') {
        return sendJson(res, 200, { ok: true }, {
          'Set-Cookie': [
            buildCookie(USER_COOKIE, '', { maxAge: 0, secure: isHttps }),
            buildCookie(ADMIN_COOKIE, '', { maxAge: 0, secure: isHttps })
          ]
        });
      }

      // Customer profile
      if (method === 'GET' && pathname === '/api/me') {
        const user = getAuthUser(req);
        if (!user) return sendJson(res, 401, { error: 'Not signed in' });
        if (user.status === 'blocked') return sendJson(res, 403, { error: 'Account blocked by administrator' });
        const admin = checkIsAdmin(req, user);
        return sendJson(res, 200, { user, quota: db.getUserQuota(user.id, admin.ok), updateInfo: buildUpdateInfo() });
      }

      // Tracked downloads
      const dlMatch = pathname.match(/^\/api\/download\/(windows-exe|windows-msi|mac-dmg)$/);
      if (method === 'GET' && dlMatch) {
        const platform = dlMatch[1];
        const user = getAuthUser(req);
        if (user && user.status === 'blocked') {
          return sendJson(res, 403, { error: 'Account blocked by administrator' });
        }
        const cfg = db.getConfig();
        const remoteMap = {
          'windows-exe': cfg.winExeUrl,
          'windows-msi': cfg.winMsiUrl,
          'mac-dmg': cfg.macDmgUrl
        };
        const remoteUrl = remoteMap[platform];
        const localFile = !remoteUrl ? findLocalBundleFile(platform, bundleDir) : null;
        if (!remoteUrl && !localFile) {
          return sendJson(res, 404, {
            error: `Installer for ${platform} is not uploaded yet. Set its download URL inside /admin or build the bundle locally.`
          });
        }

        const remoteIp = String(req.headers['x-forwarded-for'] || req.socket.remoteAddress || '').split(',')[0].trim();
        db.recordDownload({
          userId: user ? user.id : null,
          platform,
          ipHash: hashIp(remoteIp, ipSalt),
          userAgent: String(req.headers['user-agent'] || ''),
          referer: String(req.headers.referer || '')
        });

        if (remoteUrl) {
          return redirect(res, remoteUrl);
        }
        const stat = fs.statSync(localFile.path);
        res.writeHead(200, {
          'Content-Type': 'application/octet-stream',
          'Content-Disposition': `attachment; filename="${localFile.name.replace(/"/g, '')}"`,
          'Content-Length': stat.size,
          'X-Content-Type-Options': 'nosniff',
          'Cache-Control': 'no-store'
        });
        fs.createReadStream(localFile.path).pipe(res);
        return;
      }

      // Desktop app heartbeat & update feed
      if (method === 'POST' && pathname === '/api/desktop/heartbeat') {
        const user = getAuthUser(req);
        if (!user) return sendJson(res, 401, { error: 'Invalid or expired session token' });
        if (user.status === 'blocked') return sendJson(res, 403, { error: 'Account blocked by administrator' });
        const body = await readJsonBody(req);
        const updated = db.recordDesktopHeartbeat(user.id, body.appVersion || '', body.os || '');
        const admin = checkIsAdmin(req, updated);
        const quota = db.getUserQuota(user.id, admin.ok);
        return sendJson(res, 200, {
          ok: true,
          user: updated,
          updateInfo: buildUpdateInfo(body.appVersion || '0.0.0'),
          quota,
          cloudKeys: getCloudKeysSummary(options.env || process.env),
          // Admin-curated LLM catalog: admins get every entry with toggle state,
          // users get only enabled models backed by a configured cloud key and matching their tier.
          llmModels: db.buildLlmCatalogPayload({
            adminView: admin.ok,
            cloudProviders: getCloudKeysSummary(options.env || process.env).providers,
            userTier: admin.ok ? null : (quota.isPaid ? 'paid' : 'free')
          })
        });
      }

      // Cloud AI Streaming Relay (/api/ai/stream) — same 3-step gate as Cloudflare Worker
      if (method === 'POST' && pathname === '/api/ai/stream') {
        const user = getAuthUser(req);
        if (!user) return sendJson(res, 401, { error: 'Invalid or expired session token', code: 'UNAUTHORIZED' });
        if (user.status === 'blocked') return sendJson(res, 403, { error: 'Account blocked by administrator', code: 'BLOCKED' });
        const admin = checkIsAdmin(req, user);
        const quota = admin.ok ? null : db.getUserQuota(user.id, false);
        if (!admin.ok && quota.exhausted) {
          const msg = quota.isPaid
            ? `Your ${quota.planName} plan balance is used up (0:00 remaining).`
            : 'Daily 10-minute free limit reached for today. Resets at 00:00 UTC.';
          return sendJson(res, 402, { error: msg, code: 'QUOTA_EXHAUSTED', quota });
        }
        const reqBody = await readJsonBody(req, 4 * 1024 * 1024);
        const provider = String(reqBody.provider || '').trim().toLowerCase();
        const model = String(reqBody.model || '').trim();
        const upstreamBody = reqBody.body;
        const responsesApi = Boolean(reqBody.responsesApi);
        const stream = reqBody.stream !== false;
        if (!upstreamBody || typeof upstreamBody !== 'object') {
          return sendJson(res, 400, { error: 'Missing provider request body', code: 'BAD_REQUEST' });
        }
        if (!LLM_PROVIDER_ENV_KEY[provider]) {
          return sendJson(res, 400, { error: `Unsupported provider: ${provider}`, code: 'UNSUPPORTED_PROVIDER' });
        }
        if (!admin.ok) {
          const access = db.checkModelAccess(provider, model, Boolean(quota && quota.isPaid));
          if (!access.ok) {
            return sendJson(res, access.status || 403, { error: access.error, code: access.code });
          }
        }
        const spec = buildUpstreamLlmSpec(provider, model, { responsesApi, stream }, options.env || process.env);
        if (spec.error) {
          return sendJson(res, spec.status || 400, { error: spec.error, code: spec.code });
        }
        const fetchImpl = options.fetch || fetch;
        const upstream = await fetchImpl(spec.url, {
          method: 'POST',
          headers: spec.headers,
          body: JSON.stringify(upstreamBody)
        });
        const ct = upstream.headers.get('content-type') || (stream ? 'text/event-stream; charset=utf-8' : 'application/json');
        res.writeHead(upstream.status, {
          'Content-Type': ct,
          'Cache-Control': 'no-cache, no-store',
          'X-Talently-Relay': '1'
        });
        if (!upstream.body) { res.end(); return; }
        const reader = upstream.body.getReader();
        while (true) {
          const { done, value } = await reader.read();
          if (done) break;
          res.write(Buffer.from(value));
        }
        res.end();
        return;
      }

      if (method === 'GET' && pathname === '/api/stt/ws') {
        return sendJson(res, 501, { error: 'WebSocket STT relay runs on Cloudflare Workers (portal-cf).', code: 'WS_UNSUPPORTED_LOCAL' });
      }

      // Daily 10-minute free quota (admins bypass with unlimited: true)
      if (method === 'GET' && pathname === '/api/desktop/quota') {
        const user = getAuthUser(req);
        if (!user) return sendJson(res, 401, { error: 'Invalid or expired session token' });
        if (user.status === 'blocked') return sendJson(res, 403, { error: 'Account blocked by administrator' });
        const admin = checkIsAdmin(req, user);
        return sendJson(res, 200, { quota: db.getUserQuota(user.id, admin.ok) });
      }

      if (method === 'POST' && pathname === '/api/desktop/usage') {
        const user = getAuthUser(req);
        if (!user) return sendJson(res, 401, { error: 'Invalid or expired session token' });
        if (user.status === 'blocked') return sendJson(res, 403, { error: 'Account blocked by administrator' });
        const body = await readJsonBody(req);
        const admin = checkIsAdmin(req, user);
        return sendJson(res, 200, { quota: db.addUserUsageSeconds(user.id, admin.ok, body.seconds) });
      }

      // Desktop LLM catalog fetch — same shape as the heartbeat piggyback so the
      // Rust client uses one parser for both. Users receive enabled models only.
      if (method === 'GET' && pathname === '/api/desktop/llm-models') {
        const user = getAuthUser(req);
        if (!user) return sendJson(res, 401, { error: 'Invalid or expired session token' });
        if (user.status === 'blocked') return sendJson(res, 403, { error: 'Account blocked by administrator' });
        const admin = checkIsAdmin(req, user);
        const userTier = admin.ok ? null : (db.getUserQuota(user.id, false).isPaid ? 'paid' : 'free');
        return sendJson(res, 200, {
          llmModels: db.buildLlmCatalogPayload({
            adminView: admin.ok,
            cloudProviders: getCloudKeysSummary(options.env || process.env).providers,
            userTier
          })
        });
      }

      if (method === 'GET' && pathname === '/api/desktop/updates') {
        const cur = urlObj.searchParams.get('currentVersion') || '0.0.0';
        return sendJson(res, 200, buildUpdateInfo(cur));
      }

      // Tauri v2 dynamic updater endpoint (Ed25519 signature required)
      const updaterMatch = pathname.match(/^\/api\/desktop\/updater\/([^/]+)\/([^/]+)\/([^/]+)$/);
      if (method === 'GET' && updaterMatch) {
        const cfg = db.getConfig();
        const payload = buildTauriUpdaterPayload(
          cfg,
          decodeURIComponent(updaterMatch[1]),
          decodeURIComponent(updaterMatch[2]),
          decodeURIComponent(updaterMatch[3])
        );
        if (!payload) {
          res.writeHead(204, { 'Cache-Control': 'no-store' });
          res.end();
          return;
        }
        return sendJson(res, 200, payload);
      }

      // Admin login (optional secret key when configured)
      if (method === 'POST' && pathname === '/api/admin/login') {
        if (!adminAccessKey) {
          return sendJson(res, 400, { error: 'ADMIN_ACCESS_KEY is not configured. Sign in with an allowed Google/GitHub admin email.' });
        }
        const body = await readJsonBody(req);
        if (!safeEqual(String(body.accessKey || '').trim(), adminAccessKey)) {
          return sendJson(res, 401, { error: 'Invalid admin access key.' });
        }
        const adminTok = createJwt({ role: 'admin' }, sessionSecret, 60 * 60 * 24 * 7);
        return sendJson(res, 200, { ok: true }, {
          'Set-Cookie': buildCookie(ADMIN_COOKIE, adminTok, { maxAge: 60 * 60 * 24 * 7, secure: isHttps })
        });
      }

      // Protected Admin API routes
      if (pathname.startsWith('/api/admin/')) {
        const user = getAuthUser(req);
        const admin = checkIsAdmin(req, user);
        if (!admin.ok) {
          return sendJson(res, user ? 403 : 401, { error: user ? 'Admin access required' : 'Admin sign-in required' });
        }

        if (method === 'GET' && pathname === '/api/admin/overview') {
          return sendJson(res, 200, db.getOverview(adminEmails));
        }
        if (method === 'GET' && pathname === '/api/admin/users') {
          const users = db.listUsers({
            search: urlObj.searchParams.get('search') || '',
            provider: urlObj.searchParams.get('provider') || '',
            status: urlObj.searchParams.get('status') || '',
            includeAdmins: urlObj.searchParams.get('includeAdmins') === '1',
            adminEmails
          });
          return sendJson(res, 200, { users });
        }
        const planMatch = pathname.match(/^\/api\/admin\/users\/([^/]+)\/plan$/);
        if (method === 'PUT' && planMatch) {
          const body = await readJsonBody(req);
          const id = decodeURIComponent(planMatch[1]);
          const target = db.getUserById(id);
          if (!target) return sendJson(res, 404, { error: 'User not found' });
          if (adminEmails.has(String(target.email || '').toLowerCase())) {
            return sendJson(res, 400, { error: 'Administrator accounts already have unlimited access.' });
          }
          try {
            const quota = db.setUserPlan(id, {
              planId: body.planId,
              mode: body.mode === 'add' ? 'add' : 'set',
              customHours: body.customHours
            });
            return sendJson(res, 200, { ok: true, user: { ...target, quota }, quota });
          } catch (e) {
            return sendJson(res, 400, { error: e.message || 'Invalid plan' });
          }
        }
        const patchMatch = pathname.match(/^\/api\/admin\/users\/([^/]+)$/);
        if (method === 'PATCH' && patchMatch) {
          const body = await readJsonBody(req);
          const id = decodeURIComponent(patchMatch[1]);
          const target = db.getUserById(id);
          if (!target) return sendJson(res, 404, { error: 'User not found' });
          if (body.status === 'blocked' && adminEmails.has(String(target.email || '').toLowerCase())) {
            return sendJson(res, 400, { error: 'Cannot block an administrator account.' });
          }
          const updated = db.setUserStatus(id, body.status);
          if (!updated) return sendJson(res, 404, { error: 'User not found' });
          return sendJson(res, 200, { user: { ...updated, isAdmin: adminEmails.has(String(updated.email || '').toLowerCase()) } });
        }
        if (method === 'GET' && pathname === '/api/admin/downloads') {
          const limit = urlObj.searchParams.get('limit') || 150;
          return sendJson(res, 200, { downloads: db.listDownloads(limit) });
        }

        // ── Admin-curated LLM model catalog ────────────────────────────────
        if (method === 'GET' && pathname === '/api/admin/llm-models') {
          return sendJson(res, 200, { llmModels: db.buildLlmCatalogPayload({ adminView: true }) });
        }
        if (method === 'PUT' && pathname === '/api/admin/llm-models') {
          const body = await readJsonBody(req, 128 * 1024);
          const hasModels = Array.isArray(body.models);
          const hasRemove = Array.isArray(body.remove);
          const hasPolicy = typeof body.autoEnableNew === 'boolean';
          if (!hasModels && !hasRemove && !hasPolicy) {
            return sendJson(res, 400, { error: 'Provide "models" array, "remove" array, and/or "autoEnableNew" boolean.' });
          }
          const llmModels = db.saveLlmCatalog({
            models: hasModels ? body.models.slice(0, 400) : [],
            remove: hasRemove ? body.remove.slice(0, 400) : [],
            autoEnableNew: hasPolicy ? body.autoEnableNew : null
          });
          return sendJson(res, 200, { llmModels });
        }
        if (method === 'POST' && pathname === '/api/admin/llm-models/discovered') {
          const body = await readJsonBody(req, 128 * 1024);
          if (!Array.isArray(body.models) || body.models.length === 0) {
            return sendJson(res, 400, { error: 'Provide a non-empty "models" array.' });
          }
          const result = db.addDiscoveredLlmModels(body.models.slice(0, 400));
          const { added, adminView, autoEnableNew, updatedAt, models } = result;
          return sendJson(res, 200, { added, llmModels: { adminView, autoEnableNew, updatedAt, models } });
        }
        if (method === 'PUT' && pathname === '/api/admin/config') {
          const body = await readJsonBody(req);
          const appConfig = db.updateConfig(body);
          return sendJson(res, 200, { appConfig });
        }
        if (method === 'GET' && pathname === '/api/admin/export/users.csv') {
          const includeAdmins = urlObj.searchParams.get('includeAdmins') === '1';
          const users = db.listUsers({ includeAdmins, adminEmails });
          const header = ['Name', 'Email', 'Provider', 'Role', 'Status', 'Online', 'Logins', 'Downloads', 'DesktopVersion', 'DesktopOS', 'FirstLogin', 'LastLogin'];
          const lines = [header.map(csvCell).join(',')];
          for (const u of users) {
            lines.push([u.name, u.email, u.provider, u.isAdmin ? 'admin' : 'customer', u.status, u.isOnline ? 'yes' : 'no', u.loginCount, u.downloadCount, u.desktopVersion, u.desktopOs, u.firstLoginAt, u.lastLoginAt].map(csvCell).join(','));
          }
          res.writeHead(200, {
            'Content-Type': 'text/csv; charset=utf-8',
            'Content-Disposition': 'attachment; filename="talently-users.csv"',
            'X-Content-Type-Options': 'nosniff'
          });
          return res.end(lines.join('\n'));
        }
        if (method === 'GET' && pathname === '/api/admin/export/downloads.csv') {
          const dls = db.listDownloads(1000);
          const header = ['ID', 'Timestamp', 'Platform', 'Email', 'Provider', 'Referer', 'UserAgent'];
          const lines = [header.map(csvCell).join(',')];
          for (const d of dls) {
            lines.push([d.id, d.createdAt, d.platform, d.userEmail || 'Guest', d.userProvider || '-', d.referer, d.userAgent].map(csvCell).join(','));
          }
          res.writeHead(200, {
            'Content-Type': 'text/csv; charset=utf-8',
            'Content-Disposition': 'attachment; filename="talently-downloads.csv"',
            'X-Content-Type-Options': 'nosniff'
          });
          return res.end(lines.join('\n'));
        }
      }

      return sendJson(res, 404, { error: 'Not found' });
    } catch (err) {
      console.error('[talently-portal] Error:', err);
      if (!res.headersSent) {
        return sendJson(res, 500, { error: 'Internal server error' });
      }
      res.end();
    }
  });

  return { server, db, baseUrl, close: () => new Promise((resolve) => { server.close(() => { db.close(); resolve(); }); }) };
}

if (require.main === module) {
  loadDotEnv(path.join(__dirname, '.env'));
  const port = Number(process.env.PORT || 3456);
  const { server, baseUrl } = createPortalServer();
  server.listen(port, '0.0.0.0', () => {
    console.log(`\n  Talently AI Auth & Admin Portal running!`);
    console.log(`  Customer Login & Downloads : ${baseUrl}/`);
    console.log(`  Admin Dashboard            : ${baseUrl}/admin\n`);
  });
}

module.exports = { createPortalServer };
