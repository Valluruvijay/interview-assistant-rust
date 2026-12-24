# Deploy Talently AI Portal to Cloudflare Workers + D1 (`$0/mo`, Always-On)

Serves your **Customer Login Page (`/`)**, **Admin Dashboard (`/admin`)**, **Tracked Downloads**, **Desktop OAuth Callback**, and **Update Notices** from **one permanent HTTPS URL** — free tier, zero sleep, no GitHub Pages limitations.

*(This bundle reuses `../portal/public/` directly so the UI never drifts between local and cloud.)*

## Step 1 — Sign in to Cloudflare & Create the D1 SQLite Database
```powershell
cd D:\Interview-Assistant-Rust\portal-cf
npx wrangler login
npx wrangler d1 create talently-ai-db
```
Copy the printed `database_id` UUID and paste it into `wrangler.toml`:
```toml
database_id = "YOUR_COPIED_UUID"
```

## Step 2 — Initialize Database Tables
```powershell
npx wrangler d1 execute talently-ai-db --remote --file=./schema.sql
```

> **Already deployed?** Nothing to redo for the LLM model catalog: the worker lazily creates the
> `llm_models` table (and seeds the builtin model list) on the first catalog request, so existing
> databases pick the feature up automatically. Running the updated `schema.sql` again is also safe
> (`CREATE TABLE IF NOT EXISTS` + `INSERT OR IGNORE`).

## Step 3 — Add Your Secrets (Never Stored in Git)
```powershell
# Generate a strong random secret:
node -e "console.log(require('crypto').randomBytes(48).toString('hex'))"

npx wrangler secret put SESSION_SECRET
npx wrangler secret put ADMIN_ACCESS_KEY
npx wrangler secret put GOOGLE_CLIENT_ID
npx wrangler secret put GOOGLE_CLIENT_SECRET
npx wrangler secret put GITHUB_CLIENT_ID
npx wrangler secret put GITHUB_CLIENT_SECRET
```
Also edit `[vars]` in `wrangler.toml` to add your admin email (`ADMIN_EMAILS = "you@gmail.com"`) and installer download URLs (`WIN_EXE_URL`, `WIN_MSI_URL`, `MAC_DMG_URL` — e.g. from Cloudflare R2 or a public releases repo).

## Step 4 — Deploy!
```powershell
npx wrangler deploy
```
You'll get a permanent HTTPS URL like:
- `https://talently-ai-portal.<your-subdomain>.workers.dev/` *(Customer Login & Downloads)*
- `https://talently-ai-portal.<your-subdomain>.workers.dev/admin` *(Admin Dashboard)*

## Step 5 — Register OAuth Callback URLs
- **Google Cloud Console (Web OAuth Client):**
  `https://talently-ai-portal.<your-subdomain>.workers.dev/auth/google/callback`
- **GitHub OAuth App:**
  `https://talently-ai-portal.<your-subdomain>.workers.dev/auth/github/callback`

*(Optional: Connect your private GitHub repo inside Cloudflare Dashboard → Workers & Pages → Builds with Root Directory `portal-cf` to auto-deploy on every push!)*

## Step 6 — Lock Your Desktop App to Your Live URL
Set your live `https://...workers.dev` URL inside **Talently AI → 🎨 Look & History → Account & Auth Portal** (or send it to me and I'll bake it in as the default inside `models.rs` and rebuild installers so every customer sees the Login Page immediately on launch).
