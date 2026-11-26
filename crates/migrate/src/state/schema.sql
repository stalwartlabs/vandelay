CREATE TABLE IF NOT EXISTS meta (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    format_version INTEGER NOT NULL,
    project_id TEXT NOT NULL,
    scope TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    bound_target TEXT,
    bound_proxy TEXT,
    bound_source TEXT,
    bound_cutover TEXT,
    inventory_source TEXT
);

CREATE TABLE IF NOT EXISTS detections (
    id INTEGER PRIMARY KEY,
    key TEXT NOT NULL UNIQUE,
    value TEXT NOT NULL,
    origin TEXT NOT NULL,
    confidence INTEGER NOT NULL,
    at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS domains (
    id INTEGER PRIMARY KEY,
    source TEXT NOT NULL UNIQUE,
    target TEXT NOT NULL,
    aliases TEXT NOT NULL DEFAULT '[]',
    dkim_selectors TEXT NOT NULL DEFAULT '[]',
    state TEXT NOT NULL,
    mx_confirmed_at INTEGER,
    catch_all TEXT
);

CREATE TABLE IF NOT EXISTS principals (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    kind TEXT NOT NULL,
    address TEXT NOT NULL,
    display_name TEXT,
    size INTEGER,
    item_counts TEXT,
    aliases TEXT NOT NULL DEFAULT '[]',
    login_forms TEXT NOT NULL DEFAULT '[]',
    password_scheme TEXT,
    disabled INTEGER NOT NULL DEFAULT 0,
    seen_at INTEGER NOT NULL,
    extras TEXT NOT NULL DEFAULT '{}',
    target_address TEXT,
    quota INTEGER
);
CREATE INDEX IF NOT EXISTS principals_address ON principals (address);

CREATE TABLE IF NOT EXISTS members (
    principal INTEGER NOT NULL REFERENCES principals (id) ON DELETE CASCADE,
    member TEXT NOT NULL,
    PRIMARY KEY (principal, member)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS accounts (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    principal INTEGER NOT NULL REFERENCES principals (id),
    target_address TEXT NOT NULL UNIQUE,
    target_id TEXT,
    mode TEXT NOT NULL,
    state TEXT NOT NULL,
    hold TEXT NOT NULL DEFAULT '{}',
    failure TEXT,
    switch_started_at INTEGER,
    boundary_at INTEGER,
    last_delta_at INTEGER,
    last_import_at INTEGER
);
CREATE INDEX IF NOT EXISTS accounts_state ON accounts (state);

CREATE TABLE IF NOT EXISTS archives (
    account INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    n INTEGER NOT NULL,
    path TEXT NOT NULL UNIQUE,
    PRIMARY KEY (account, n)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS archive_trash (
    path TEXT PRIMARY KEY,
    account INTEGER REFERENCES accounts (id) ON DELETE SET NULL,
    at INTEGER NOT NULL
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS archive_trash_account ON archive_trash (account);

CREATE TABLE IF NOT EXISTS transitions (
    id INTEGER PRIMARY KEY,
    account INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    from_state TEXT NOT NULL,
    to_state TEXT NOT NULL,
    at INTEGER NOT NULL,
    actor TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS transitions_account ON transitions (account, at);

CREATE TABLE IF NOT EXISTS tasks (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    account_id INTEGER REFERENCES accounts (id) ON DELETE CASCADE,
    kind TEXT NOT NULL,
    priority INTEGER NOT NULL,
    requester TEXT NOT NULL,
    actor TEXT NOT NULL,
    not_before INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    status TEXT NOT NULL,
    retries INTEGER NOT NULL DEFAULT 0,
    pipeline INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS tasks_runnable ON tasks (status, priority DESC, not_before, id);
CREATE INDEX IF NOT EXISTS tasks_due ON tasks (status, not_before);

CREATE TABLE IF NOT EXISTS attempts (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
    started_at INTEGER NOT NULL,
    ended_at INTEGER,
    outcome TEXT,
    error_kind TEXT,
    error_text TEXT,
    summary TEXT,
    meter_bytes INTEGER NOT NULL DEFAULT 0,
    verdict TEXT
);
CREATE INDEX IF NOT EXISTS attempts_task ON attempts (task_id);

CREATE TABLE IF NOT EXISTS switch_steps (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    run INTEGER NOT NULL,
    flow TEXT NOT NULL,
    step TEXT NOT NULL,
    phase TEXT NOT NULL,
    at INTEGER NOT NULL,
    detail TEXT
);
CREATE INDEX IF NOT EXISTS switch_steps_account ON switch_steps (account_id, run, id);

CREATE TABLE IF NOT EXISTS provisioned (
    id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL,
    key TEXT NOT NULL,
    target_id TEXT,
    origin TEXT NOT NULL,
    at INTEGER NOT NULL,
    UNIQUE (kind, key)
);

CREATE TABLE IF NOT EXISTS conflicts (
    id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL,
    key TEXT NOT NULL,
    reason TEXT NOT NULL,
    detail TEXT,
    at INTEGER NOT NULL,
    UNIQUE (kind, key)
);

CREATE TABLE IF NOT EXISTS losses (
    id INTEGER PRIMARY KEY,
    account INTEGER REFERENCES accounts (id) ON DELETE CASCADE,
    category TEXT NOT NULL,
    detail TEXT NOT NULL,
    at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS losses_account ON losses (account);

CREATE TABLE IF NOT EXISTS server_changes (
    id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL,
    target_id TEXT NOT NULL,
    value TEXT,
    expires_at INTEGER,
    at INTEGER NOT NULL,
    reverted_at INTEGER
);

CREATE TABLE IF NOT EXISTS audit (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    at INTEGER NOT NULL,
    actor TEXT NOT NULL,
    action TEXT NOT NULL,
    object TEXT NOT NULL,
    detail TEXT
);

CREATE TRIGGER IF NOT EXISTS audit_no_update BEFORE UPDATE ON audit
BEGIN
    SELECT RAISE(ABORT, 'audit is append-only');
END;

CREATE TRIGGER IF NOT EXISTS audit_no_delete BEFORE DELETE ON audit
BEGIN
    SELECT RAISE(ABORT, 'audit is append-only');
END;
