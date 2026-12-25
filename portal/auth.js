'use strict';

const crypto = require('node:crypto');

function b64uEncode(input) {
  return Buffer.from(input)
    .toString('base64')
    .replace(/\+/g, '-')
    .replace(/\//g, '_')
    .replace(/=+$/g, '');
}

function b64uDecode(str) {
  const norm = String(str || '').replace(/-/g, '+').replace(/_/g, '/');
  const padded = norm + '='.repeat((4 - (norm.length % 4)) % 4);
  return Buffer.from(padded, 'base64');
}

function createJwt(payload, secret, ttlSeconds = 60 * 60 * 24 * 30) {
  const header = { alg: 'HS256', typ: 'JWT' };
  const nowSec = Math.floor(Date.now() / 1000);
  const fullPayload = { ...payload, iat: nowSec, exp: nowSec + ttlSeconds };
  const unsigned = `${b64uEncode(JSON.stringify(header))}.${b64uEncode(JSON.stringify(fullPayload))}`;
  const sig = crypto
    .createHmac('sha256', secret)
    .update(unsigned)
    .digest('base64')
    .replace(/\+/g, '-')
    .replace(/\//g, '_')
    .replace(/=+$/g, '');
  return `${unsigned}.${sig}`;
}

function verifyJwt(token, secret) {
  if (!token || typeof token !== 'string') return null;
  const parts = token.split('.');
  if (parts.length !== 3) return null;
  const [h, p, s] = parts;
  const expected = crypto
    .createHmac('sha256', secret)
    .update(`${h}.${p}`)
    .digest('base64')
    .replace(/\+/g, '-')
    .replace(/\//g, '_')
    .replace(/=+$/g, '');
  const a = Buffer.from(s);
  const b = Buffer.from(expected);
  if (a.length !== b.length || !crypto.timingSafeEqual(a, b)) return null;
  try {
    const payload = JSON.parse(b64uDecode(p).toString('utf8'));
    if (payload.exp && Math.floor(Date.now() / 1000) > Number(payload.exp)) return null;
    return payload;
  } catch {
    return null;
  }
}

function safeEqual(a, b) {
  if (!a || !b) return false;
  const ba = Buffer.from(String(a));
  const bb = Buffer.from(String(b));
  if (ba.length !== bb.length) return false;
  return crypto.timingSafeEqual(ba, bb);
}

function parseCookies(cookieHeader) {
  const out = {};
  if (!cookieHeader) return out;
  for (const part of String(cookieHeader).split(';')) {
    const idx = part.indexOf('=');
    if (idx <= 0) continue;
    const k = part.slice(0, idx).trim();
    const v = part.slice(idx + 1).trim();
    try {
      out[k] = decodeURIComponent(v);
    } catch {
      out[k] = v;
    }
  }
  return out;
}

function buildCookie(name, value, { maxAge = 60 * 60 * 24 * 30, secure = false } = {}) {
  const parts = [
    `${name}=${encodeURIComponent(value)}`,
    'Path=/',
    'HttpOnly',
    'SameSite=Lax',
    `Max-Age=${maxAge}`
  ];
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

function hashIp(ip, salt) {
  if (!ip) return '';
  return crypto.createHash('sha256').update(`${salt}:${ip}`).digest('hex').slice(0, 16);
}

const PBKDF2_ITERS = 100000;

function hashPassword(password) {
  const salt = crypto.randomBytes(16);
  const derived = crypto.pbkdf2Sync(String(password), salt, PBKDF2_ITERS, 32, 'sha256');
  return `pbkdf2$${PBKDF2_ITERS}$${salt.toString('hex')}$${derived.toString('hex')}`;
}

function verifyPassword(password, stored) {
  const parts = String(stored || '').split('$');
  if (parts.length !== 4 || parts[0] !== 'pbkdf2') return false;
  const iters = parseInt(parts[1], 10);
  if (!Number.isInteger(iters) || iters < 1000 || iters > 200000) return false;
  const salt = Buffer.from(parts[2], 'hex');
  if (salt.length < 8) return false;
  const derived = crypto.pbkdf2Sync(String(password), salt, iters, 32, 'sha256').toString('hex');
  return safeEqual(derived, parts[3]);
}

function isValidEmail(email) {
  return /^[^\s@]+@[^\s@]+\.[^\s@]+$/.test(String(email || '').trim());
}

function deriveVaultKey(secret) {
  return crypto.createHash('sha256').update(`talently-vault-key:${String(secret || '')}`).digest();
}

function encryptVaultToken(plaintext, secret) {
  if (!plaintext || !secret) return '';
  const iv = crypto.randomBytes(12);
  const cipher = crypto.createCipheriv('aes-256-gcm', deriveVaultKey(secret), iv);
  const enc = Buffer.concat([cipher.update(String(plaintext), 'utf8'), cipher.final()]);
  const tag = cipher.getAuthTag();
  return `v1:${iv.toString('hex')}:${Buffer.concat([enc, tag]).toString('hex')}`;
}

function decryptVaultToken(blob, secret) {
  try {
    const parts = String(blob || '').split(':');
    if (parts.length !== 3 || parts[0] !== 'v1' || !secret) return null;
    const iv = Buffer.from(parts[1], 'hex');
    const combined = Buffer.from(parts[2], 'hex');
    if (iv.length !== 12 || combined.length < 17) return null;
    const data = combined.subarray(0, combined.length - 16);
    const tag = combined.subarray(combined.length - 16);
    const decipher = crypto.createDecipheriv('aes-256-gcm', deriveVaultKey(secret), iv);
    decipher.setAuthTag(tag);
    return Buffer.concat([decipher.update(data), decipher.final()]).toString('utf8');
  } catch {
    return null;
  }
}

async function exchangeGoogleCode({ code, clientId, clientSecret, redirectUri }) {
  const tokenRes = await fetch('https://oauth2.googleapis.com/token', {
    method: 'POST',
    headers: { 'Content-Type': 'application/x-www-form-urlencoded' },
    body: new URLSearchParams({
      code,
      client_id: clientId,
      client_secret: clientSecret,
      redirect_uri: redirectUri,
      grant_type: 'authorization_code'
    })
  });
  if (!tokenRes.ok) {
    const txt = await tokenRes.text().catch(() => '');
    throw new Error(`Google token exchange failed (HTTP ${tokenRes.status}): ${txt.slice(0, 200)}`);
  }
  const tok = await tokenRes.json();
  const profileRes = await fetch('https://openidconnect.googleapis.com/v1/userinfo', {
    headers: { Authorization: `Bearer ${tok.access_token}` }
  });
  if (!profileRes.ok) {
    throw new Error(`Google profile lookup failed (HTTP ${profileRes.status})`);
  }
  const profile = await profileRes.json();
  if (!profile.sub || !profile.email) {
    throw new Error('Google account did not return an email address.');
  }
  return {
    provider: 'google',
    providerUserId: String(profile.sub),
    email: String(profile.email).toLowerCase(),
    name: String(profile.name || profile.email.split('@')[0]),
    avatarUrl: String(profile.picture || ''),
    storageToken: String(tok.refresh_token || tok.access_token || ''),
    storageTokenKind: tok.refresh_token ? 'refresh' : 'access',
    storageScope: String(tok.scope || '')
  };
}

async function exchangeGitHubCode({ code, clientId, clientSecret, redirectUri }) {
  const tokenRes = await fetch('https://github.com/login/oauth/access_token', {
    method: 'POST',
    headers: {
      Accept: 'application/json',
      'Content-Type': 'application/json',
      'User-Agent': 'Talently-AI-Portal'
    },
    body: JSON.stringify({
      client_id: clientId,
      client_secret: clientSecret,
      code,
      redirect_uri: redirectUri
    })
  });
  if (!tokenRes.ok) {
    throw new Error(`GitHub token exchange failed (HTTP ${tokenRes.status})`);
  }
  const tok = await tokenRes.json();
  if (!tok.access_token) {
    throw new Error(`GitHub OAuth error: ${tok.error_description || tok.error || 'missing token'}`);
  }
  const headers = {
    Authorization: `Bearer ${tok.access_token}`,
    Accept: 'application/vnd.github+json',
    'User-Agent': 'Talently-AI-Portal'
  };
  const userRes = await fetch('https://api.github.com/user', { headers });
  if (!userRes.ok) {
    throw new Error(`GitHub user lookup failed (HTTP ${userRes.status})`);
  }
  const user = await userRes.json();
  let email = String(user.email || '').trim().toLowerCase();
  if (!email) {
    const emailsRes = await fetch('https://api.github.com/user/emails', { headers });
    if (emailsRes.ok) {
      const emails = await emailsRes.json();
      if (Array.isArray(emails)) {
        const primaryVerified = emails.find((e) => e.primary && e.verified);
        const anyVerified = emails.find((e) => e.verified);
        email = String((primaryVerified || anyVerified || emails[0])?.email || '').trim().toLowerCase();
      }
    }
  }
  return {
    provider: 'github',
    providerUserId: String(user.id),
    email: email || `${user.login}@users.noreply.github.com`,
    name: String(user.name || user.login || 'GitHub User'),
    avatarUrl: String(user.avatar_url || ''),
    storageToken: String(tok.access_token || ''),
    storageTokenKind: 'access',
    storageScope: String(tok.scope || ''),
    repoOwner: String(user.login || '')
  };
}

module.exports = {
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
  encryptVaultToken,
  decryptVaultToken,
  exchangeGoogleCode,
  exchangeGitHubCode
};
