-- Talently AI Cloudflare D1 (SQLite) Schema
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

-- Admin-curated LLM model catalog. Admins toggle which models regular users
-- can see in the desktop app; the worker seeds the builtin list on first use.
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

CREATE INDEX IF NOT EXISTS idx_llm_models_provider ON llm_models(provider, enabled);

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

-- Encrypted OAuth tokens for per-user cloud vault (Google Drive appDataFolder / GitHub private repo).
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

-- Metadata-only index of user vault files (max 10 per user; bytes live in user's Drive or private GitHub repo).
CREATE TABLE IF NOT EXISTS user_files (
  id TEXT PRIMARY KEY,
  user_id TEXT NOT NULL,
  provider TEXT NOT NULL,
  remote_id TEXT NOT NULL,
  filename TEXT NOT NULL,
  mime_type TEXT NOT NULL DEFAULT 'application/octet-stream',
  size_bytes INTEGER NOT NULL DEFAULT 0,
  sha256 TEXT NOT NULL DEFAULT '',
  created_at TEXT NOT NULL,
  FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_user_files_user ON user_files(user_id, created_at DESC);

INSERT OR IGNORE INTO app_config (key, value) VALUES
  ('latest_version', '2.0.0'),
  ('min_required_version', '2.0.0'),
  ('release_notes', 'Initial Talently AI release with Practice Studio, RAG Knowledge Base, and Camera Logo mode.'),
  ('win_exe_url', ''),
  ('win_msi_url', ''),
  ('mac_dmg_url', ''),
  ('updater_pub_date', ''),
  ('win_arm64_url', ''),
  ('mac_updater_url', ''),
  ('win_x64_sig', ''),
  ('win_arm64_sig', ''),
  ('mac_arm64_sig', ''),
  ('mac_x64_sig', ''),
  ('llm_auto_enable_new', 'true'),
  ('llm_catalog_updated_at', ''),
  ('free_daily_seconds', '600');
