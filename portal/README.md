# Talently AI — Customer Login & Admin Portal

Zero-dependency Node.js (`>= 22.5`, built-in `node:sqlite`) web server providing:
- **Customer Login & Download Page (`/`):** Real Google (Gmail) & GitHub OAuth 2.0 sign-in + tracked installer downloads (`.exe`, `.msi`, `.dmg`).
- **Admin Dashboard (`/admin`):** Total downloads, Gmail vs. GitHub user breakdown, active desktop installs (24h), 14-day chart, searchable user table with Block/Unblock, CSV export, and release/update configuration.
- **Desktop App Integration:** Loopback OAuth callback (`http://127.0.0.1:<port>/callback`), signed JWT session tokens, heartbeat check-ins, and update-available notices on restart.

## 1. Quick Start (Local)
```powershell
cd D:\Interview-Assistant-Rust\portal
Copy-Item .env.example .env
# Edit .env with your SESSION_SECRET, ADMIN_EMAILS, Google & GitHub OAuth keys
node server.js
```
Open:
- Customer Login & Downloads: `http://localhost:3456/`
- Admin Dashboard: `http://localhost:3456/admin`

## 2. Create Google (Gmail) OAuth Credentials (Free)
1. Go to Google Cloud Console → **APIs & Services → Credentials → Create Credentials → OAuth client ID** (`Web application`).
2. Add Authorized redirect URI:
   - Local: `http://localhost:3456/auth/google/callback`
   - Production: `https://YOUR-DOMAIN/auth/google/callback`
3. Copy **Client ID** and **Client Secret** into `GOOGLE_CLIENT_ID` and `GOOGLE_CLIENT_SECRET`.

## 3. Create GitHub OAuth App (Free)
1. Go to GitHub → **Settings → Developer settings → OAuth Apps → New OAuth App**.
2. Set Authorization callback URL:
   - Local: `http://localhost:3456/auth/github/callback`
   - Production: `https://YOUR-DOMAIN/auth/github/callback`
3. Copy **Client ID** and generate a **Client Secret**, then paste into `GITHUB_CLIENT_ID` and `GITHUB_CLIENT_SECRET`.

## 4. Deploy to Render / Railway / VPS
- Start command: `node server.js`
- Persist `./data/talently.sqlite` on a mounted disk/volume (`DB_PATH=/data/talently.sqlite`).
- Set `BASE_URL`, `SESSION_SECRET`, `ADMIN_EMAILS`, `GOOGLE_CLIENT_ID`, `GOOGLE_CLIENT_SECRET`, `GITHUB_CLIENT_ID`, `GITHUB_CLIENT_SECRET`, and installer URLs (`WIN_EXE_URL`, `WIN_MSI_URL`, `MAC_DMG_URL`).

## 5. Run Portal Tests
```powershell
cd D:\Interview-Assistant-Rust\portal
node --test test/portal.test.js
```
