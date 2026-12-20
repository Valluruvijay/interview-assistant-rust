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
  ('mac_x64_sig', '');
