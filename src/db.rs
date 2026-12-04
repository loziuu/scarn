//! scarn's SQLite store, `~/.scarn/scarn.db`: one file for every project.
//! For now it keeps the chats: each conversation, its turns (compacted ones
//! included, so the whole conversation survives a `/compact`), and which
//! agent sessions it started, with a full-text index over the turns that
//! `scarn mem` searches. The chat folders stay as they are (prompts,
//! outputs, agent memory); the database is the conversation's record.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::agent::Usage;
use crate::config::home;

/// Bump with a new entry in `MIGRATIONS` whenever the schema changes.
const MIGRATIONS: &[&str] = &[
    // 1: chats, turns, agent sessions.
    "CREATE TABLE chats (
        id          INTEGER PRIMARY KEY,
        project     TEXT NOT NULL,
        dir         TEXT NOT NULL UNIQUE,
        started_at  TEXT NOT NULL
    );
    CREATE INDEX chats_project ON chats(project, started_at);
    CREATE TABLE turns (
        id          INTEGER PRIMARY KEY,
        chat_id     INTEGER NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
        seq         INTEGER NOT NULL,
        role        TEXT NOT NULL,       -- user | assistant | summary
        who         TEXT NOT NULL,       -- you, or the agent's name
        text        TEXT NOT NULL,
        at          TEXT NOT NULL,       -- RFC 3339
        cost        REAL,                -- assistant and summary turns: what the run spent
        credits     REAL,
        input       INTEGER,
        output      INTEGER,
        cache_read  INTEGER,
        cache_write INTEGER,
        UNIQUE (chat_id, seq)
    );
    CREATE TABLE agent_sessions (
        chat_id     INTEGER NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
        agent       TEXT NOT NULL,
        session_id  TEXT NOT NULL,
        started_at  TEXT NOT NULL,       -- first seen
        PRIMARY KEY (chat_id, agent, session_id)
    );
    CREATE INDEX agent_sessions_id ON agent_sessions(session_id);",
    // 2: which agent session answered a turn (assistant and summary turns), so
    // a resumed chat can resume the agents' own sessions too.
    "ALTER TABLE turns ADD COLUMN session_id TEXT;",
    // 3: full-text index over the turns' text (`scarn mem`). External
    // content: the text stays in `turns` only; triggers keep the index in
    // step, deletes cascading from `chats` included. Porter stemming, and
    // diacritics folded, so `gesla` finds `gęślą` (`ł` has no
    // diacritic to fold: it stays `ł`).
    "CREATE VIRTUAL TABLE turns_fts USING fts5(
        text, content = 'turns', content_rowid = 'id',
        tokenize = 'porter unicode61 remove_diacritics 2'
    );
    CREATE TRIGGER turns_fts_insert AFTER INSERT ON turns BEGIN
        INSERT INTO turns_fts (rowid, text) VALUES (new.id, new.text);
    END;
    CREATE TRIGGER turns_fts_delete AFTER DELETE ON turns BEGIN
        INSERT INTO turns_fts (turns_fts, rowid, text) VALUES ('delete', old.id, old.text);
    END;
    CREATE TRIGGER turns_fts_update AFTER UPDATE OF text ON turns BEGIN
        INSERT INTO turns_fts (turns_fts, rowid, text) VALUES ('delete', old.id, old.text);
        INSERT INTO turns_fts (rowid, text) VALUES (new.id, new.text);
    END;
    INSERT INTO turns_fts (turns_fts) VALUES ('rebuild');",
];

pub fn path() -> PathBuf {
    home().join(".scarn/scarn.db")
}

pub struct Db {
    conn: Connection,
}

/// A turn as it goes into the database.
pub struct NewTurn<'a> {
    pub role: &'a str,
    pub who: &'a str,
    pub text: &'a str,
    pub usage: Option<&'a Usage>,
    /// The agent session that gave this answer, if any.
    pub session: Option<&'a str>,
}

/// A stored chat, as `/chats` lists it.
#[derive(Debug, Clone)]
pub struct ChatRow {
    pub id: i64,
    pub dir: PathBuf,
    /// The last turn's time (RFC 3339).
    pub last_at: String,
    /// How many turns it has.
    pub turns: i64,
    /// The first user message (the first turn's text if there's none), as stored.
    pub preview: String,
}

/// A turn as it comes back from the database.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredTurn {
    pub role: String,
    pub who: String,
    pub text: String,
    pub session_id: Option<String>,
}

/// A turn `Db::search` found.
#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub chat_id: i64,
    pub seq: i64,
    pub role: String,
    pub who: String,
    /// RFC 3339.
    pub at: String,
    /// The whole turn.
    pub text: String,
    /// The best-matching part of the turn (FTS5 `snippet`, at most
    /// `SNIPPET_TOKENS` tokens), matches between `«` and `»`, `…` where
    /// text was left out.
    pub snippet: String,
    /// BM25, higher is better.
    pub score: f64,
}

/// How many tokens a search hit's snippet holds at most (FTS5 allows 64).
pub const SNIPPET_TOKENS: i64 = 48;

/// Turns `from..=to` of a chat, counted by `seq` (from 1); no `to` means
/// to the last turn.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TurnRange {
    pub from: i64,
    pub to: Option<i64>,
}

impl std::fmt::Display for TurnRange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.to {
            Some(to) if to == self.from => write!(f, "{to}"),
            Some(to) => write!(f, "{}-{to}", self.from),
            None => write!(f, "{}-", self.from),
        }
    }
}

impl std::str::FromStr for TurnRange {
    type Err = String;

    /// `N`, `A-B` or `A-` (to the end), turns counted from 1.
    fn from_str(s: &str) -> Result<TurnRange, String> {
        let bad = || format!("`{s}` isn't a turn range: use N, A-B or A- (turns count from 1)");
        let num = |n: &str| n.trim().parse::<i64>().ok().filter(|&n| n >= 1).ok_or_else(bad);
        let r = match s.split_once('-') {
            None => {
                let n = num(s)?;
                TurnRange { from: n, to: Some(n) }
            }
            Some((a, b)) if b.trim().is_empty() => TurnRange { from: num(a)?, to: None },
            Some((a, b)) => TurnRange { from: num(a)?, to: Some(num(b)?) },
        };
        if r.to.is_some_and(|to| to < r.from) {
            return Err(format!("`{s}`: the range ends before it starts"));
        }
        Ok(r)
    }
}

/// A turn of one chat, as `scarn mem --chat` prints it.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnRow {
    pub seq: i64,
    pub role: String,
    pub who: String,
    /// RFC 3339.
    pub at: String,
    pub text: String,
}

/// What a read-only query (`readonly_query`) returned: its column names
/// and rows, each value as text (`None` for NULL).
#[derive(Debug, Clone, PartialEq)]
pub struct Table {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
    /// There were more rows than the limit.
    pub more: bool,
}

/// What `scarn mem --sql` queries, one project's copy of the store. The
/// tool's details repeat it for the agent.
pub const SANDBOX_SCHEMA: &str = "CREATE TABLE chats (
    id          INTEGER PRIMARY KEY,
    dir         TEXT NOT NULL,       -- the chat's folder
    started_at  TEXT NOT NULL        -- RFC 3339
);
CREATE TABLE turns (
    id          INTEGER PRIMARY KEY,
    chat_id     INTEGER NOT NULL,    -- chats.id
    seq         INTEGER NOT NULL,    -- 1, 2, … within the chat
    role        TEXT NOT NULL,       -- user | assistant | summary
    who         TEXT NOT NULL,       -- you, or the agent's name
    text        TEXT NOT NULL,
    at          TEXT NOT NULL,       -- RFC 3339
    cost        REAL,                -- assistant and summary turns: what the run spent
    credits     REAL,
    input       INTEGER,
    output      INTEGER,
    cache_read  INTEGER,
    cache_write INTEGER,
    session_id  TEXT
);
CREATE TABLE agent_sessions (
    chat_id     INTEGER NOT NULL,
    agent       TEXT NOT NULL,
    session_id  TEXT NOT NULL,
    started_at  TEXT NOT NULL
);
CREATE VIRTUAL TABLE turns_fts USING fts5(
    text, content = 'turns', content_rowid = 'id',
    tokenize = 'porter unicode61 remove_diacritics 2'
);";

/// How long a read-only query may run before it's stopped.
const QUERY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(if cfg!(test) { 1 } else { 10 });

/// Runs one read-only SQL query over `project`'s chats in the store at
/// `file`, returning at most `max_rows` rows.
///
/// The query never sees the store. The project's rows are copied into an
/// in-memory database (`SANDBOX_SCHEMA`) through a read-only attachment,
/// which is detached before the query is prepared. The query then runs
/// under further locks: `query_only`, no attachments, an authorizer that
/// allows only reading (SELECT, reads, functions, recursive CTEs), a
/// statement SQLite itself calls read-only, one statement only, and a
/// time limit.
pub fn readonly_query(file: &Path, project: &Path, sql: &str, max_rows: usize) -> Result<Table> {
    use rusqlite::OpenFlags;
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use rusqlite::limits::Limit;

    if !file.exists() {
        anyhow::bail!("no chats are stored yet ({} doesn't exist)", file.display());
    }
    let mut conn = Connection::open_with_flags(
        ":memory:",
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    conn.execute("ATTACH DATABASE ?1 AS store", [format!("file:{}?mode=ro", uri_path(file))])
        .with_context(|| format!("opening {} read-only", file.display()))?;
    conn.execute_batch(SANDBOX_SCHEMA)?;
    {
        // One read transaction over the store: a consistent snapshot.
        let tx = conn.transaction()?;
        let p = project.to_string_lossy();
        tx.execute("INSERT INTO chats (id, dir, started_at) SELECT id, dir, started_at FROM store.chats WHERE project = ?1", [&p])?;
        tx.execute(
            "INSERT INTO turns (id, chat_id, seq, role, who, text, at, cost, credits, input, output, cache_read, cache_write, session_id)
             SELECT t.id, t.chat_id, t.seq, t.role, t.who, t.text, t.at, t.cost, t.credits, t.input, t.output, t.cache_read, t.cache_write, t.session_id
             FROM store.turns t JOIN store.chats c ON c.id = t.chat_id WHERE c.project = ?1",
            [&p],
        )?;
        tx.execute(
            "INSERT INTO agent_sessions (chat_id, agent, session_id, started_at)
             SELECT s.chat_id, s.agent, s.session_id, s.started_at
             FROM store.agent_sessions s JOIN store.chats c ON c.id = s.chat_id WHERE c.project = ?1",
            [&p],
        )?;
        tx.execute("INSERT INTO turns_fts (turns_fts) VALUES ('rebuild')", [])?;
        tx.commit()?;
    }
    conn.execute("DETACH DATABASE store", [])?;

    conn.pragma_update(None, "query_only", true)?;
    conn.set_limit(Limit::SQLITE_LIMIT_ATTACHED, 0)?;
    conn.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
        AuthAction::Select | AuthAction::Read { .. } | AuthAction::Function { .. } | AuthAction::Recursive => Authorization::Allow,
        // FTS5 reads it to see whether its cache is stale.
        AuthAction::Pragma { pragma_name: "data_version", pragma_value: None } => Authorization::Allow,
        _ => Authorization::Deny,
    }))?;
    let started = std::time::Instant::now();
    conn.progress_handler(10_000, Some(move || started.elapsed() > QUERY_TIMEOUT))?;

    let readonly_only = "only one read-only query runs: SELECT, WITH … SELECT or VALUES";
    let mut stmt = conn.prepare(sql).map_err(|e| match e {
        rusqlite::Error::MultipleStatement => anyhow::anyhow!("{readonly_only}, not several statements"),
        e if e.to_string().contains("not authorized") => anyhow::anyhow!("{readonly_only} ({e})"),
        e => anyhow::Error::from(e).context("preparing the query"),
    })?;
    if !stmt.readonly() {
        anyhow::bail!("{readonly_only}");
    }
    if stmt.column_count() == 0 {
        anyhow::bail!("the query returns no columns: {readonly_only}");
    }
    let columns: Vec<String> = stmt.column_names().map(str::to_string).collect();
    let n = columns.len();
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    let mut more = false;
    loop {
        let row = match rows.next() {
            Ok(Some(row)) => row,
            Ok(None) => break,
            Err(e) if e.sqlite_error_code() == Some(rusqlite::ErrorCode::OperationInterrupted) => {
                anyhow::bail!("the query ran longer than {}s and was stopped", QUERY_TIMEOUT.as_secs())
            }
            Err(e) => return Err(e.into()),
        };
        if out.len() == max_rows {
            more = true;
            break;
        }
        out.push((0..n).map(|i| value_text(row.get_ref(i))).collect::<rusqlite::Result<Vec<_>>>()?);
    }
    Ok(Table { columns, rows: out, more })
}

fn value_text(v: rusqlite::Result<rusqlite::types::ValueRef<'_>>) -> rusqlite::Result<Option<String>> {
    use rusqlite::types::ValueRef;
    Ok(match v? {
        ValueRef::Null => None,
        ValueRef::Integer(i) => Some(i.to_string()),
        ValueRef::Real(r) => Some(r.to_string()),
        ValueRef::Text(t) => Some(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) => Some(format!("<blob, {} bytes>", b.len())),
    })
}

/// A path for a `file:` URI: every byte but unreserved ones and `/`
/// percent-encoded, so `?`, `#` and `%` in folder names stay part of the path.
fn uri_path(path: &Path) -> String {
    let mut out = String::new();
    for &b in path.as_os_str().as_encoded_bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// A free-text query as an FTS5 expression: each word a quoted phrase
/// (so `"`, `*`, `-`, `NEAR` and the like are just text), any of them may
/// match; BM25 ranks turns with more and rarer matches first. `None`
/// when there's no word to look for.
pub fn fts_query(query: &str) -> Option<String> {
    let words: Vec<String> = query.split_whitespace().map(|w| format!("\"{}\"", w.replace('"', "\"\""))).collect();
    (!words.is_empty()).then(|| words.join(" OR "))
}

fn now() -> String {
    chrono::Local::now().to_rfc3339()
}

impl Db {
    /// Opens (creating if needed) `~/.scarn/scarn.db`.
    pub fn open() -> Result<Db> {
        Db::open_at(&path())
    }

    pub fn open_at(file: &Path) -> Result<Db> {
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let conn = Connection::open(file).with_context(|| format!("opening {}", file.display()))?;
        Db::init(conn).with_context(|| format!("setting up {}", file.display()))
    }

    #[cfg(test)]
    pub fn memory() -> Db {
        Db::init(Connection::open_in_memory().unwrap()).unwrap()
    }

    /// A chat's turns as (role, who, text), in order, and its session ids.
    #[cfg(test)]
    pub fn dump(&self, chat: i64) -> (Vec<(String, String, String)>, Vec<String>) {
        let mut q = self.conn.prepare("SELECT role, who, text FROM turns WHERE chat_id = ?1 ORDER BY seq").unwrap();
        let turns = q.query_map([chat], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().map(|r| r.unwrap()).collect();
        let mut q = self.conn.prepare("SELECT session_id FROM agent_sessions WHERE chat_id = ?1 ORDER BY started_at, session_id").unwrap();
        let sessions = q.query_map([chat], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect();
        (turns, sessions)
    }

    /// Every stored chat's folder, oldest first.
    #[cfg(test)]
    pub fn chat_dirs(&self) -> Vec<String> {
        let mut q = self.conn.prepare("SELECT dir FROM chats ORDER BY id").unwrap();
        q.query_map([], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect()
    }

    /// A chat's turns as (role, cost), in order.
    #[cfg(test)]
    pub fn costs(&self, chat: i64) -> Vec<(String, Option<f64>)> {
        let mut q = self.conn.prepare("SELECT role, cost FROM turns WHERE chat_id = ?1 ORDER BY seq").unwrap();
        q.query_map([chat], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(|r| r.unwrap()).collect()
    }

    fn init(conn: Connection) -> Result<Db> {
        // Several scarn processes may share the file: WAL lets readers go on
        // while one writes, and a writer waits for another instead of failing.
        let wait = std::time::Duration::from_secs(5);
        conn.busy_timeout(wait)?;
        // Switching a new file to WAL doesn't wait on the busy timeout when
        // another process is opening it too: SQLite says busy at once. Try
        // again for as long as the timeout would have waited.
        let until = std::time::Instant::now() + wait;
        loop {
            match conn.pragma_update(None, "journal_mode", "WAL") {
                Err(e) if e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy) && std::time::Instant::now() < until => {
                    std::thread::sleep(std::time::Duration::from_millis(10))
                }
                r => break r?,
            }
        }
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let mut db = Db { conn };
        db.migrate()?;
        Ok(db)
    }

    /// Brings the schema up to date. The version is read inside a write
    /// transaction (taken up front, so another process migrating at the same
    /// time is waited for, not failed on) and only ever raised: a database a
    /// newer scarn already moved on is left as it is.
    fn migrate(&mut self) -> Result<()> {
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version >= MIGRATIONS.len() as i64 {
            return Ok(());
        }
        for (i, sql) in MIGRATIONS.iter().enumerate().skip(version.max(0) as usize) {
            tx.execute_batch(sql).with_context(|| format!("migration {}", i + 1))?;
        }
        tx.pragma_update(None, "user_version", MIGRATIONS.len() as i64)?;
        tx.commit()?;
        Ok(())
    }

    /// The chat stored for a conversation folder, created if it isn't yet.
    pub fn chat(&self, project: &Path, dir: &Path) -> Result<i64> {
        let dir = dir.to_string_lossy();
        if let Some(id) = self.conn.query_row("SELECT id FROM chats WHERE dir = ?1", [&dir], |r| r.get(0)).optional()? {
            return Ok(id);
        }
        self.conn.execute(
            "INSERT INTO chats (project, dir, started_at) VALUES (?1, ?2, ?3)",
            params![project.to_string_lossy(), dir, now()],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Appends turns to a chat, in order, in one transaction. The write lock
    /// is taken up front: a read that later turns into a write can't wait for
    /// another process's write, it fails at once.
    pub fn add_turns(&mut self, chat: i64, turns: &[NewTurn]) -> Result<()> {
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut seq: i64 = tx.query_row("SELECT COALESCE(MAX(seq), 0) FROM turns WHERE chat_id = ?1", [chat], |r| r.get(0))?;
        for t in turns {
            seq += 1;
            let u = t.usage;
            tx.execute(
                "INSERT INTO turns (chat_id, seq, role, who, text, at, cost, credits, input, output, cache_read, cache_write, session_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![
                    chat,
                    seq,
                    t.role,
                    t.who,
                    t.text,
                    now(),
                    u.map(|u| u.cost),
                    u.map(|u| u.credits),
                    u.map(|u| u.input as i64),
                    u.map(|u| u.output as i64),
                    u.map(|u| u.cache_read as i64),
                    u.map(|u| u.cache_write as i64),
                    t.session,
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Records that `agent`'s session `id` ran in this chat (once per id).
    pub fn add_session(&self, chat: i64, agent: &str, id: &str) -> Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO agent_sessions (chat_id, agent, session_id, started_at) VALUES (?1, ?2, ?3, ?4)",
            params![chat, agent, id, now()],
        )?;
        Ok(())
    }

    /// A project's chats that have turns, the one with the latest turn first
    /// (ties: the newer row first, so pages don't shift), leaving out `skip`
    /// (the chat you're in). One page: `limit` rows from `offset`.
    pub fn chats(&self, project: &Path, skip: Option<i64>, limit: i64, offset: i64) -> Result<Vec<ChatRow>> {
        let mut q = self.conn.prepare(
            "SELECT c.id, c.dir, MAX(t.at), COUNT(t.id),
                    COALESCE((SELECT u.text FROM turns u WHERE u.chat_id = c.id AND u.role = 'user' ORDER BY u.seq LIMIT 1),
                             (SELECT u.text FROM turns u WHERE u.chat_id = c.id ORDER BY u.seq LIMIT 1))
             FROM chats c JOIN turns t ON t.chat_id = c.id
             WHERE c.project = ?1 AND c.id IS NOT ?2
             GROUP BY c.id
             ORDER BY MAX(t.at) DESC, c.id DESC
             LIMIT ?3 OFFSET ?4",
        )?;
        let rows = q.query_map(params![project.to_string_lossy(), skip, limit, offset], |r| {
            Ok(ChatRow { id: r.get(0)?, dir: PathBuf::from(r.get::<_, String>(1)?), last_at: r.get(2)?, turns: r.get(3)?, preview: r.get(4)? })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// How many chats `chats` would list over all its pages.
    pub fn chat_count(&self, project: &Path, skip: Option<i64>) -> Result<i64> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM chats c WHERE c.project = ?1 AND c.id IS NOT ?2 AND EXISTS (SELECT 1 FROM turns t WHERE t.chat_id = c.id)",
            params![project.to_string_lossy(), skip],
            |r| r.get(0),
        )?)
    }

    /// A chat's turns, in order.
    pub fn turns(&self, chat: i64) -> Result<Vec<StoredTurn>> {
        let mut q = self.conn.prepare("SELECT role, who, text, session_id FROM turns WHERE chat_id = ?1 ORDER BY seq")?;
        let rows = q.query_map([chat], |r| Ok(StoredTurn { role: r.get(0)?, who: r.get(1)?, text: r.get(2)?, session_id: r.get(3)? }))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Whether a project has at least one stored turn.
    pub fn has_turns(&self, project: &Path) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM chats c JOIN turns t ON t.chat_id = c.id WHERE c.project = ?1)",
            [project.to_string_lossy()],
            |r| r.get(0),
        )?)
    }

    /// A project's turns matching `query` (any of its words, see
    /// `fts_query`), best first, at most `limit`.
    pub fn search(&self, project: &Path, query: &str, limit: i64) -> Result<Vec<Hit>> {
        let Some(expr) = fts_query(query) else { return Ok(vec![]) };
        let mut q = self.conn.prepare(
            "SELECT t.chat_id, t.seq, t.role, t.who, t.at, t.text, -bm25(turns_fts) AS score,
                    snippet(turns_fts, 0, '«', '»', '…', ?4)
             FROM turns_fts JOIN turns t ON t.id = turns_fts.rowid JOIN chats c ON c.id = t.chat_id
             WHERE turns_fts MATCH ?1 AND c.project = ?2
             ORDER BY score DESC, t.id DESC
             LIMIT ?3",
        )?;
        let rows = q.query_map(params![expr, project.to_string_lossy(), limit, SNIPPET_TOKENS], |r| {
            Ok(Hit { chat_id: r.get(0)?, seq: r.get(1)?, role: r.get(2)?, who: r.get(3)?, at: r.get(4)?, text: r.get(5)?, score: r.get(6)?, snippet: r.get(7)? })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// A chat's turns in `range` (all of them without one), in order, and
    /// how many turns the chat has, when the chat is one of `project`'s;
    /// `None` when it isn't (or doesn't exist).
    pub fn chat_turns(&self, project: &Path, chat: i64, range: Option<TurnRange>) -> Result<Option<(Vec<TurnRow>, i64)>> {
        let ours: bool = self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM chats WHERE id = ?1 AND project = ?2)",
            params![chat, project.to_string_lossy()],
            |r| r.get(0),
        )?;
        if !ours {
            return Ok(None);
        }
        let total: i64 = self.conn.query_row("SELECT COUNT(*) FROM turns WHERE chat_id = ?1", [chat], |r| r.get(0))?;
        let (from, to) = range.map_or((1, None), |r| (r.from, r.to));
        let mut q = self.conn.prepare(
            "SELECT seq, role, who, at, text FROM turns
             WHERE chat_id = ?1 AND seq >= ?2 AND (?3 IS NULL OR seq <= ?3)
             ORDER BY seq",
        )?;
        let rows = q.query_map(params![chat, from, to], |r| Ok(TurnRow { seq: r.get(0)?, role: r.get(1)?, who: r.get(2)?, at: r.get(3)?, text: r.get(4)? }))?;
        Ok(Some((rows.collect::<rusqlite::Result<_>>()?, total)))
    }

    /// Forgets a chat: its turns and sessions go with it.
    pub fn delete_chat(&self, chat: i64) -> Result<()> {
        self.conn.execute("DELETE FROM chats WHERE id = ?1", [chat])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn count(db: &Db, sql: &str) -> i64 {
        db.conn.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn a_chat_keeps_its_turns_in_order_and_its_sessions_once() {
        let mut db = Db::memory();
        let c = db.chat(Path::new("/repo"), Path::new("/w/chats/1")).unwrap();
        assert_eq!(db.chat(Path::new("/repo"), Path::new("/w/chats/1")).unwrap(), c, "one row per folder");
        let usage = Usage { cost: 0.5, input: 10, output: 20, ..Default::default() };
        db.add_turns(c, &[NewTurn { role: "user", who: "you", text: "hi", usage: None, session: None }, NewTurn { role: "assistant", who: "claude", text: "hello", usage: Some(&usage), session: None }])
            .unwrap();
        db.add_turns(c, &[NewTurn { role: "summary", who: "claude", text: "they said hi", usage: None, session: None }]).unwrap();
        let rows: Vec<(i64, String, Option<f64>)> = db
            .conn
            .prepare("SELECT seq, text, cost FROM turns WHERE chat_id = ?1 ORDER BY seq")
            .unwrap()
            .query_map([c], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(rows, vec![(1, "hi".into(), None), (2, "hello".into(), Some(0.5)), (3, "they said hi".into(), None)]);

        db.add_session(c, "claude", "abc").unwrap();
        db.add_session(c, "claude", "abc").unwrap();
        db.add_session(c, "claude", "def").unwrap();
        assert_eq!(count(&db, "SELECT COUNT(*) FROM agent_sessions"), 2);
    }

    #[test]
    fn deleting_a_chat_takes_its_turns_and_sessions() {
        let mut db = Db::memory();
        let keep = db.chat(Path::new("/repo"), Path::new("/w/chats/1")).unwrap();
        let gone = db.chat(Path::new("/repo"), Path::new("/w/chats/2")).unwrap();
        for c in [keep, gone] {
            db.add_turns(c, &[NewTurn { role: "user", who: "you", text: "hi", usage: None, session: None }]).unwrap();
            db.add_session(c, "claude", &format!("s{c}")).unwrap();
        }
        db.delete_chat(gone).unwrap();
        assert_eq!(count(&db, "SELECT COUNT(*) FROM chats"), 1);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM turns"), 1);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM agent_sessions"), 1);
    }

    #[test]
    fn reopening_a_file_keeps_the_data_and_the_schema_version() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sub/scarn.db");
        let c = Db::open_at(&file).unwrap().chat(Path::new("/repo"), Path::new("/w/chats/1")).unwrap();
        let db = Db::open_at(&file).unwrap();
        assert_eq!(db.chat(Path::new("/repo"), Path::new("/w/chats/1")).unwrap(), c);
        assert_eq!(count(&db, "PRAGMA user_version"), MIGRATIONS.len() as i64);
    }

    #[test]
    fn a_newer_schema_version_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("scarn.db");
        let newer = MIGRATIONS.len() as i64 + 3;
        Db::open_at(&file).unwrap().conn.pragma_update(None, "user_version", newer).unwrap();
        let mut db = Db::open_at(&file).unwrap();
        assert_eq!(count(&db, "PRAGMA user_version"), newer, "an older scarn lowered a newer database's version");
        let c = db.chat(Path::new("/repo"), Path::new("/w/chats/1")).unwrap();
        db.add_turns(c, &[NewTurn { role: "user", who: "you", text: "hi", usage: None, session: None }]).unwrap();
    }

    #[test]
    fn a_newer_schema_is_not_migrated_again_on_each_open() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("scarn.db");
        let newer = MIGRATIONS.len() as i64 + 1;
        let mut db = Db::open_at(&file).unwrap();
        let c = db.chat(Path::new("/repo"), Path::new("/w/chats/1")).unwrap();
        db.add_turns(c, &[NewTurn { role: "user", who: "you", text: "before", usage: None, session: None }]).unwrap();
        db.conn.pragma_update(None, "user_version", newer).unwrap();
        drop(db);
        for _ in 0..2 {
            let db = Db::open_at(&file).unwrap();
            assert_eq!(count(&db, "PRAGMA user_version"), newer);
            assert_eq!(db.dump(c).0, vec![("user".into(), "you".into(), "before".into())], "the data stays");
        }
    }

    #[test]
    fn non_ascii_text_and_folders_round_trip_exactly() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("scarn.db");
        let text = "zażółć gęślą jaźń · 日本語 · 🦀👩‍💻 · e\u{301} · tab\there\r\nnul\0end ";
        let folder = Path::new("/w/chats/łódź-🦀");
        let mut db = Db::open_at(&file).unwrap();
        let c = db.chat(Path::new("/repo/żółw"), folder).unwrap();
        db.add_turns(c, &[NewTurn { role: "user", who: "you", text, usage: None, session: None }]).unwrap();
        db.add_session(c, "claude", "sesja-ż").unwrap();
        drop(db);
        let db = Db::open_at(&file).unwrap();
        assert_eq!(db.chat(Path::new("/repo/żółw"), folder).unwrap(), c, "the folder finds its row again");
        let (turns, sessions) = db.dump(c);
        assert_eq!(turns[0].2, text);
        assert_eq!(turns[0].2.len(), text.len());
        assert_eq!(sessions, vec!["sesja-ż"]);
        assert_eq!(db.chat_dirs(), vec!["/w/chats/łódź-🦀"]);
    }

    fn turn<'a>(text: &'a str) -> NewTurn<'a> {
        NewTurn { role: "user", who: "you", text, usage: None, session: None }
    }

    #[test]
    fn chats_lists_a_projects_chats_with_turns_latest_turn_first() {
        let mut db = Db::memory();
        let at = |db: &Db, c: i64, t: &str| db.conn.execute("UPDATE turns SET at = ?2 WHERE chat_id = ?1", params![c, t]).unwrap();
        let old = db.chat(Path::new("/repo"), Path::new("/w/chats/old")).unwrap();
        let mid = db.chat(Path::new("/repo"), Path::new("/w/chats/mid")).unwrap();
        let _empty = db.chat(Path::new("/repo"), Path::new("/w/chats/empty")).unwrap();
        let other = db.chat(Path::new("/elsewhere"), Path::new("/w2/chats/x")).unwrap();
        let skipped = db.chat(Path::new("/repo"), Path::new("/w/chats/now")).unwrap();
        db.add_turns(old, &[NewTurn { role: "assistant", who: "claude", text: "hello", usage: None, session: Some("s1") }, turn("first question"), turn("second")]).unwrap();
        at(&db, old, "2026-12-04T10:00:00+01:00");
        db.add_turns(mid, &[turn("mid question")]).unwrap();
        at(&db, mid, "2026-12-03T10:00:00+01:00");
        for c in [other, skipped] {
            db.add_turns(c, &[turn("hi")]).unwrap();
        }
        let rows = db.chats(Path::new("/repo"), Some(skipped), 10, 0).unwrap();
        let ids: Vec<i64> = rows.iter().map(|r| r.id).collect();
        assert_eq!(ids, vec![old, mid], "the older row with the newer turn first; no empty, other-project or skipped chat");
        assert_eq!(rows[0].dir, PathBuf::from("/w/chats/old"));
        assert_eq!(rows[0].last_at, "2026-12-04T10:00:00+01:00");
        assert_eq!(rows[0].turns, 3);
        assert_eq!(rows[0].preview, "first question", "the first user message");
        assert_eq!(db.chat_count(Path::new("/repo"), Some(skipped)).unwrap(), 2);
        assert_eq!(db.chat_count(Path::new("/repo"), None).unwrap(), 3);
        let turns = db.turns(old).unwrap();
        assert_eq!(turns[0], StoredTurn { role: "assistant".into(), who: "claude".into(), text: "hello".into(), session_id: Some("s1".into()) });
        assert_eq!(turns[1].session_id, None);
    }

    #[test]
    fn chats_come_in_pages() {
        let mut db = Db::memory();
        let mut ids = vec![];
        for i in 0..25 {
            let c = db.chat(Path::new("/repo"), Path::new(&format!("/w/chats/{i}"))).unwrap();
            db.add_turns(c, &[turn("hi")]).unwrap();
            db.conn.execute("UPDATE turns SET at = '2026-12-04T10:00:00+01:00' WHERE chat_id = ?1", [c]).unwrap();
            ids.push(c);
        }
        ids.reverse();
        let page = |o| db.chats(Path::new("/repo"), None, 10, o).unwrap().into_iter().map(|r| r.id).collect::<Vec<_>>();
        assert_eq!(page(0), ids[..10], "same time: the newer row first");
        assert_eq!(page(10), ids[10..20]);
        assert_eq!(page(20), ids[20..]);
        assert!(page(30).is_empty());
        assert_eq!(db.chat_count(Path::new("/repo"), None).unwrap(), 25);
    }

    #[test]
    fn migration_2_keeps_a_version_1_file_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("scarn.db");
        let conn = Connection::open(&file).unwrap();
        conn.execute_batch(MIGRATIONS[0]).unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();
        conn.execute("INSERT INTO chats (project, dir, started_at) VALUES ('/repo', '/w/chats/1', 'then')", []).unwrap();
        conn.execute("INSERT INTO turns (chat_id, seq, role, who, text, at) VALUES (1, 1, 'assistant', 'claude', 'hello', 'then')", []).unwrap();
        drop(conn);
        let db = Db::open_at(&file).unwrap();
        assert_eq!(count(&db, "PRAGMA user_version"), MIGRATIONS.len() as i64);
        assert_eq!(db.turns(1).unwrap(), vec![StoredTurn { role: "assistant".into(), who: "claude".into(), text: "hello".into(), session_id: None }]);
        assert_eq!(db.chat_dirs(), vec!["/w/chats/1"]);
    }

    #[test]
    fn two_processes_can_open_a_fresh_file_at_once() {
        for round in 0..20 {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("scarn.db");
            let barrier = std::sync::Barrier::new(2);
            let opened: Vec<Result<Db>> = std::thread::scope(|s| {
                let hs: Vec<_> = (0..2)
                    .map(|_| {
                        s.spawn(|| {
                            barrier.wait();
                            Db::open_at(&file)
                        })
                    })
                    .collect();
                hs.into_iter().map(|h| h.join().unwrap()).collect()
            });
            for r in &opened {
                assert!(r.is_ok(), "round {round}: {:#}", r.as_ref().err().unwrap());
            }
            for db in opened.iter().map(|r| r.as_ref().unwrap()) {
                assert_eq!(count(db, "PRAGMA user_version"), MIGRATIONS.len() as i64);
                assert_eq!(count(db, "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'turns_fts%'"), 3, "round {round}: the schema once");
                assert_eq!(count(db, "SELECT COUNT(*) FROM sqlite_master WHERE name = 'turns_fts'"), 1, "round {round}: the index once");
            }
        }
    }

    #[test]
    fn two_processes_can_append_to_their_own_chats_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("scarn.db");
        // Opened one after the other: only the writes overlap.
        let dbs: Vec<Db> = (0..2).map(|_| Db::open_at(&file).unwrap()).collect();
        let barrier = std::sync::Barrier::new(2);
        let results: Vec<Result<()>> = std::thread::scope(|s| {
            let hs: Vec<_> = dbs
                .into_iter()
                .enumerate()
                .map(|(i, mut db)| {
                    let barrier = &barrier;
                    s.spawn(move || {
                        let c = db.chat(Path::new("/repo"), Path::new(&format!("/w/chats/{i}"))).unwrap();
                        barrier.wait();
                        for n in 0..300 {
                            let text = format!("turn {n}");
                            db.add_turns(c, &[NewTurn { role: "user", who: "you", text: &text, usage: None, session: None }, NewTurn { role: "assistant", who: "sh", text: &text, usage: None, session: None }])?;
                        }
                        Ok(())
                    })
                })
                .collect();
            hs.into_iter().map(|h| h.join().unwrap()).collect()
        });
        for r in &results {
            assert!(r.is_ok(), "{:#}", r.as_ref().err().unwrap());
        }
        let db = Db::open_at(&file).unwrap();
        for i in 0..2 {
            let c = db.chat(Path::new("/repo"), Path::new(&format!("/w/chats/{i}"))).unwrap();
            let turns = db.dump(c).0;
            assert_eq!(turns.len(), 600, "every turn of chat {i} stored");
            assert_eq!(turns[599].2, "turn 299");
        }
    }

    #[test]
    fn search_finds_whole_turns_of_the_project_best_first() {
        let mut db = Db::memory();
        let a = db.chat(Path::new("/repo"), Path::new("/w/chats/a")).unwrap();
        let b = db.chat(Path::new("/repo"), Path::new("/w/chats/b")).unwrap();
        let other = db.chat(Path::new("/elsewhere"), Path::new("/w2/chats/x")).unwrap();
        db.add_turns(a, &[turn("how is pagination done?"), NewTurn { role: "assistant", who: "claude", text: "Pagination uses offset and limit.\nCursors would be better.", usage: None, session: None }])
            .unwrap();
        db.add_turns(b, &[turn("the weather is nice"), turn("paginating cursors again")]).unwrap();
        db.add_turns(other, &[turn("pagination cursors elsewhere")]).unwrap();

        let hits = db.search(Path::new("/repo"), "pagination cursors", 10).unwrap();
        let found: Vec<(i64, i64)> = hits.iter().map(|h| (h.chat_id, h.seq)).collect();
        assert_eq!(found.len(), 3, "any word matches, stemmed (paginating), never another project: {hits:#?}");
        assert!(!found.contains(&(b, 1)));
        assert_eq!(found[2], (a, 1), "one word only: last");
        let full = hits.iter().find(|h| (h.chat_id, h.seq) == (a, 2)).unwrap();
        assert_eq!(full.text, "Pagination uses offset and limit.\nCursors would be better.", "the whole turn");
        assert_eq!((full.role.as_str(), full.who.as_str()), ("assistant", "claude"));
        assert!(hits.windows(2).all(|w| w[0].score >= w[1].score), "best first: {hits:#?}");
        assert_eq!(db.search(Path::new("/repo"), "pagination cursors", 1).unwrap().len(), 1, "the limit");
        assert!(db.search(Path::new("/repo"), "   ", 10).unwrap().is_empty());
        assert!(db.search(Path::new("/repo"), "nothing-like-it", 10).unwrap().is_empty());
        assert!(db.has_turns(Path::new("/repo")).unwrap());
        assert!(!db.has_turns(Path::new("/nowhere")).unwrap());
    }

    #[test]
    fn search_takes_any_text_and_folds_diacritics() {
        let mut db = Db::memory();
        let c = db.chat(Path::new("/repo"), Path::new("/w/chats/a")).unwrap();
        db.add_turns(c, &[turn("zażółć gęślą jaźń"), turn("run `cargo test -- --nocapture` NEAR(x)")]).unwrap();
        for q in ["\"", "*", "-x", "NEAR(", "AND OR NOT", "a\"b", "(", ":"] {
            assert!(db.search(Path::new("/repo"), q, 10).is_ok(), "{q}");
        }
        assert_eq!(db.search(Path::new("/repo"), "gesla", 10).unwrap().len(), 1);
        assert_eq!(db.search(Path::new("/repo"), "--nocapture", 10).unwrap().len(), 1);
        assert_eq!(fts_query("a \"b\" c*").unwrap(), "\"a\" OR \"\"\"b\"\"\" OR \"c*\"");
    }

    #[test]
    fn the_index_follows_deletes_and_edits() {
        let mut db = Db::memory();
        let keep = db.chat(Path::new("/repo"), Path::new("/w/chats/1")).unwrap();
        let gone = db.chat(Path::new("/repo"), Path::new("/w/chats/2")).unwrap();
        db.add_turns(keep, &[turn("apples")]).unwrap();
        db.add_turns(gone, &[turn("apples and pears")]).unwrap();
        db.delete_chat(gone).unwrap();
        let hits = db.search(Path::new("/repo"), "apples pears", 10).unwrap();
        assert_eq!(hits.iter().map(|h| h.chat_id).collect::<Vec<_>>(), [keep]);
        db.conn.execute("UPDATE turns SET text = 'bananas' WHERE chat_id = ?1", [keep]).unwrap();
        assert!(db.search(Path::new("/repo"), "apples", 10).unwrap().is_empty());
        assert_eq!(db.search(Path::new("/repo"), "bananas", 10).unwrap().len(), 1);
        db.conn.execute("INSERT INTO turns_fts (turns_fts) VALUES ('integrity-check')", []).unwrap();
    }

    #[test]
    fn queries_of_only_punctuation_or_fts_syntax_find_nothing() {
        let mut db = Db::memory();
        let c = db.chat(Path::new("/repo"), Path::new("/w/chats/a")).unwrap();
        db.add_turns(c, &[turn("NOT this -- or *** that \"\" () : NEAR(a b)")]).unwrap();
        for q in ["--", "***", "\"\"", "()", ":", "-", "^", "\"", "+", ". , ;", "{}", "--  ***"] {
            let hits = db.search(Path::new("/repo"), q, 10);
            assert!(hits.as_ref().is_ok_and(|h| h.is_empty()), "{q}: {hits:?}");
        }
        for q in ["NOT", "AND", "OR", "NEAR", "near(a"] {
            assert!(db.search(Path::new("/repo"), q, 10).is_ok(), "{q}: an operator word is just a word");
        }
        assert_eq!(db.search(Path::new("/repo"), "NOT", 10).unwrap().len(), 1, "found as text");
        let clean = db.chat(Path::new("/clean"), Path::new("/w/chats/clean")).unwrap();
        db.add_turns(clean, &[turn("plain words only")]).unwrap();
        for q in ["NOT", "AND", "OR", "NEAR", "NOT words", "-- words", "\"\" words"] {
            let hits = db.search(Path::new("/clean"), q, 10);
            let want = usize::from(q.contains("words"));
            assert!(hits.as_ref().is_ok_and(|h| h.len() == want), "{q}: an operator is a word, not an operator: {hits:?}");
        }
    }

    #[test]
    fn search_ignores_case_and_takes_a_star_as_text() {
        let mut db = Db::memory();
        let c = db.chat(Path::new("/repo"), Path::new("/w/chats/a")).unwrap();
        db.add_turns(c, &[turn("pagination"), turn("cursors and paginglobal")]).unwrap();
        assert_eq!(db.search(Path::new("/repo"), "PAGINATION", 10).unwrap().len(), 1, "case");
        assert_eq!(db.search(Path::new("/repo"), "Cursors", 10).unwrap().len(), 1, "case");
        assert!(db.search(Path::new("/repo"), "curs*", 10).unwrap().is_empty(), "no prefix match on cursors");
        let pagin = db.search(Path::new("/repo"), "pagin*", 10).unwrap();
        assert_eq!(pagin.iter().map(|h| h.text.as_str()).collect::<Vec<_>>(), ["pagination"], "same stem only, no prefix match on paginglobal");
    }

    #[test]
    fn search_scopes_to_the_exact_project_path() {
        let mut db = Db::memory();
        let odd = Path::new("/home/me/my repo/zażółć 日本");
        for (project, dir) in [("/repo", "a"), ("/repo2", "b"), ("/repo/sub", "c"), ("/rep", "d"), ("/repo/", "e")] {
            let c = db.chat(Path::new(project), Path::new(&format!("/w/chats/{dir}"))).unwrap();
            db.add_turns(c, &[turn(&format!("shared word from {project}"))]).unwrap();
        }
        let c = db.chat(odd, Path::new("/w/chats/odd")).unwrap();
        db.add_turns(c, &[turn("shared word, odd path")]).unwrap();
        let texts = |p: &Path| db.search(p, "shared", 10).unwrap().into_iter().map(|h| h.text).collect::<Vec<_>>();
        assert_eq!(texts(Path::new("/repo")), ["shared word from /repo"]);
        assert_eq!(texts(odd), ["shared word, odd path"]);
        assert!(db.has_turns(odd).unwrap());
        assert!(texts(Path::new("/re%")).is_empty(), "no LIKE pattern");
    }

    #[test]
    fn summaries_are_found_ties_list_the_newer_turn_first_and_long_queries_work() {
        let mut db = Db::memory();
        let c = db.chat(Path::new("/repo"), Path::new("/w/chats/a")).unwrap();
        db.add_turns(c, &[turn("same words here"), turn("same words here")]).unwrap();
        db.add_turns(c, &[NewTurn { role: "summary", who: "claude", text: "they compacted the talk about kiwis", usage: None, session: None }]).unwrap();
        let hits = db.search(Path::new("/repo"), "kiwis", 10).unwrap();
        assert_eq!(hits.iter().map(|h| (h.seq, h.role.as_str())).collect::<Vec<_>>(), [(3, "summary")]);
        let tie = db.search(Path::new("/repo"), "same words", 10).unwrap();
        assert_eq!(tie.iter().map(|h| h.seq).collect::<Vec<_>>(), [2, 1], "{tie:#?}");
        assert_eq!(tie[0].score, tie[1].score);
        let long = ["same", "words", "kiwis", "x"].iter().cycle().take(500).copied().collect::<Vec<_>>().join(" ");
        assert_eq!(db.search(Path::new("/repo"), &long, 10).unwrap().len(), 3);
    }

    #[test]
    fn the_index_holds_through_raw_inserts_summaries_and_deletes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("scarn.db");
        let db = Db::open_at(&file).unwrap();
        let c = db.chat(Path::new("/repo"), Path::new("/w/chats/1")).unwrap();
        drop(db);
        // An older scarn writes without knowing the index: the triggers in the file keep it current.
        let conn = Connection::open(&file).unwrap();
        conn.execute("INSERT INTO turns (chat_id, seq, role, who, text, at) VALUES (?1, 1, 'user', 'you', 'written by an older scarn', 'then')", [c]).unwrap();
        drop(conn);
        let mut db = Db::open_at(&file).unwrap();
        assert_eq!(db.search(Path::new("/repo"), "older", 10).unwrap().len(), 1);
        let check = |db: &Db| db.conn.execute("INSERT INTO turns_fts (turns_fts) VALUES ('integrity-check')", []).unwrap();
        db.add_turns(c, &[turn("one"), turn("two")]).unwrap();
        check(&db);
        db.add_turns(c, &[NewTurn { role: "summary", who: "claude", text: "a summary", usage: None, session: None }]).unwrap();
        check(&db);
        let gone = db.chat(Path::new("/repo"), Path::new("/w/chats/2")).unwrap();
        db.add_turns(gone, &[turn("one more")]).unwrap();
        db.delete_chat(gone).unwrap();
        check(&db);
        assert_eq!(db.search(Path::new("/repo"), "one", 10).unwrap().iter().map(|h| h.chat_id).collect::<Vec<_>>(), [c]);
    }

    #[test]
    fn a_search_runs_while_another_handle_writes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("scarn.db");
        let mut writer = Db::open_at(&file).unwrap();
        let reader = Db::open_at(&file).unwrap();
        let c = writer.chat(Path::new("/repo"), Path::new("/w/chats/1")).unwrap();
        let barrier = std::sync::Barrier::new(2);
        let (wrote, searched) = std::thread::scope(|s| {
            let barrier = &barrier;
            let w = s.spawn(move || {
                barrier.wait();
                (0..300).try_for_each(|n| writer.add_turns(c, &[turn(&format!("needle {n}"))]))
            });
            let r = s.spawn(move || {
                barrier.wait();
                (0..300).map(|_| reader.search(Path::new("/repo"), "needle", 5).map(|h| h.len())).collect::<Result<Vec<_>>>()
            });
            (w.join().unwrap(), r.join().unwrap())
        });
        assert!(wrote.is_ok(), "{:#}", wrote.unwrap_err());
        assert!(searched.is_ok(), "{:#}", searched.unwrap_err());
        assert_eq!(Db::open_at(&file).unwrap().search(Path::new("/repo"), "needle", 500).unwrap().len(), 300);
    }

    #[test]
    fn migration_3_indexes_the_turns_already_stored() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("scarn.db");
        let conn = Connection::open(&file).unwrap();
        conn.execute_batch(MIGRATIONS[0]).unwrap();
        conn.execute_batch(MIGRATIONS[1]).unwrap();
        conn.pragma_update(None, "user_version", 2).unwrap();
        conn.execute("INSERT INTO chats (project, dir, started_at) VALUES ('/repo', '/w/chats/1', 'then')", []).unwrap();
        conn.execute("INSERT INTO turns (chat_id, seq, role, who, text, at) VALUES (1, 1, 'user', 'you', 'an old question', 'then')", []).unwrap();
        drop(conn);
        let db = Db::open_at(&file).unwrap();
        let hits = db.search(Path::new("/repo"), "question", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!((hits[0].text.as_str(), hits[0].at.as_str()), ("an old question", "then"));
    }

    /// A store file with two projects' chats: (file, the /repo chat ids).
    fn sandbox_store(dir: &Path) -> (PathBuf, i64, i64) {
        let file = dir.join("scarn.db");
        let mut db = Db::open_at(&file).unwrap();
        let a = db.chat(Path::new("/repo"), Path::new("/w/chats/a")).unwrap();
        let b = db.chat(Path::new("/repo"), Path::new("/w/chats/b")).unwrap();
        let other = db.chat(Path::new("/elsewhere"), Path::new("/w/chats/x")).unwrap();
        db.add_turns(a, &[turn("how is pagination done?"), NewTurn { role: "assistant", who: "claude", text: "Offsets.\nCursors later.", usage: None, session: Some("s1") }]).unwrap();
        db.add_turns(b, &[turn("the weather")]).unwrap();
        db.add_turns(other, &[turn("secret pagination elsewhere")]).unwrap();
        db.add_session(a, "claude", "s1").unwrap();
        db.add_session(other, "claude", "s9").unwrap();
        (file, a, b)
    }

    fn q(file: &Path, sql: &str) -> Result<Table> {
        readonly_query(file, Path::new("/repo"), sql, 100)
    }

    #[test]
    fn chat_turns_are_whole_in_order_and_only_the_projects() {
        let dir = tempfile::tempdir().unwrap();
        let (file, a, _) = sandbox_store(dir.path());
        let db = Db::open_at(&file).unwrap();
        let (turns, total) = db.chat_turns(Path::new("/repo"), a, None).unwrap().unwrap();
        assert_eq!(turns.iter().map(|t| (t.seq, t.role.as_str(), t.text.as_str())).collect::<Vec<_>>(), [(1, "user", "how is pagination done?"), (2, "assistant", "Offsets.\nCursors later.")]);
        assert_eq!(total, 2);
        assert_eq!(db.chat_turns(Path::new("/elsewhere"), a, None).unwrap(), None, "another project's chat");
        assert_eq!(db.chat_turns(Path::new("/repo"), 999, None).unwrap(), None);
    }

    #[test]
    fn chat_turns_take_a_range_of_turns() {
        let mut db = Db::memory();
        let c = db.chat(Path::new("/repo"), Path::new("/w/chats/a")).unwrap();
        let texts: Vec<String> = (1..=6).map(|i| format!("turn {i}")).collect();
        db.add_turns(c, &texts.iter().map(|t| turn(t)).collect::<Vec<_>>()).unwrap();
        let seqs = |r: &str| {
            let (turns, total) = db.chat_turns(Path::new("/repo"), c, Some(r.parse().unwrap())).unwrap().unwrap();
            assert_eq!(total, 6);
            turns.iter().map(|t| t.seq).collect::<Vec<_>>()
        };
        assert_eq!(seqs("2-4"), [2, 3, 4]);
        assert_eq!(seqs("5"), [5]);
        assert_eq!(seqs("5-"), [5, 6]);
        assert_eq!(seqs("4-99"), [4, 5, 6], "past the end: up to the last");
        assert!(seqs("7-9").is_empty());
        assert_eq!(db.chat_turns(Path::new("/elsewhere"), c, Some("1".parse().unwrap())).unwrap(), None);
    }

    #[test]
    fn turn_ranges_parse_and_print() {
        let r = |s: &str| s.parse::<TurnRange>();
        assert_eq!(r("3"), Ok(TurnRange { from: 3, to: Some(3) }));
        assert_eq!(r("3-8"), Ok(TurnRange { from: 3, to: Some(8) }));
        assert_eq!(r(" 3 - 8 "), Ok(TurnRange { from: 3, to: Some(8) }));
        assert_eq!(r("3-"), Ok(TurnRange { from: 3, to: None }));
        for bad in ["", "0", "-3", "x", "3-x", "1-2-3", "3..8", "-", "0-2"] {
            assert!(r(bad).is_err(), "{bad}");
        }
        assert!(r("8-3").unwrap_err().contains("ends before it starts"));
        for s in ["3", "3-8", "3-"] {
            assert_eq!(r(s).unwrap().to_string(), s);
        }
    }

    #[test]
    fn search_hits_carry_a_snippet_of_the_best_part() {
        let mut db = Db::memory();
        let c = db.chat(Path::new("/repo"), Path::new("/w/chats/a")).unwrap();
        let long = format!("{} the cursor pagination answer {}", "filler ".repeat(200), "more ".repeat(200));
        db.add_turns(c, &[turn("short cursor note"), turn(&long)]).unwrap();
        let hits = db.search(Path::new("/repo"), "cursor", 10).unwrap();
        let short = hits.iter().find(|h| h.seq == 1).unwrap();
        assert_eq!(short.snippet, "short «cursor» note", "a short turn: all of it");
        let big = hits.iter().find(|h| h.seq == 2).unwrap();
        assert_eq!(big.text, long, "the whole turn is still there");
        assert!(big.snippet.contains("«cursor»") && big.snippet.starts_with('…') && big.snippet.ends_with('…'), "{}", big.snippet);
        assert!(big.snippet.split_whitespace().count() <= SNIPPET_TOKENS as usize + 2, "{}", big.snippet);
    }

    #[test]
    fn a_readonly_query_sees_only_the_projects_rows() {
        let dir = tempfile::tempdir().unwrap();
        let (file, a, b) = sandbox_store(dir.path());
        let t = q(&file, "SELECT chat_id, seq, role, text, cost FROM turns ORDER BY id").unwrap();
        assert_eq!(t.columns, ["chat_id", "seq", "role", "text", "cost"]);
        assert_eq!(t.rows.len(), 3, "{t:?}");
        assert_eq!(t.rows[1], [Some(a.to_string()), Some("2".into()), Some("assistant".into()), Some("Offsets.\nCursors later.".into()), None]);
        assert!(!t.more);
        assert_eq!(q(&file, "SELECT id FROM chats ORDER BY id").unwrap().rows, [[Some(a.to_string())], [Some(b.to_string())]]);
        assert_eq!(q(&file, "SELECT session_id FROM agent_sessions").unwrap().rows, [[Some("s1".to_string())]]);
        let fts = q(&file, "SELECT t.text FROM turns_fts JOIN turns t ON t.id = turns_fts.rowid WHERE turns_fts MATCH 'paginating' ORDER BY bm25(turns_fts)").unwrap();
        assert_eq!(fts.rows, [[Some("how is pagination done?".to_string())]], "full-text search works, other projects' turns aren't there");
        let names = q(&file, "SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'turns_fts_%' ORDER BY name").unwrap();
        assert_eq!(names.rows.concat(), [Some("agent_sessions".to_string()), Some("chats".into()), Some("turns".into()), Some("turns_fts".into())]);
        let recursive = q(&file, "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 3) SELECT x, NULL, 1.5, x'00ff' FROM n").unwrap();
        assert_eq!(recursive.rows[0], [Some("1".to_string()), None, Some("1.5".into()), Some("<blob, 2 bytes>".into())]);
        assert_eq!(q(&file, "VALUES (1), (2)").unwrap().rows.len(), 2);
        let capped = readonly_query(&file, Path::new("/repo"), "SELECT * FROM turns", 2).unwrap();
        assert_eq!((capped.rows.len(), capped.more), (2, true));
        let exact = readonly_query(&file, Path::new("/repo"), "SELECT * FROM turns", 3).unwrap();
        assert_eq!((exact.rows.len(), exact.more), (3, false));
        assert!(q(&file, "SELECT * FROM chats WHERE 0").unwrap().rows.is_empty());
    }

    #[test]
    fn a_readonly_query_can_change_nothing_and_reach_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let (file, _, _) = sandbox_store(dir.path());
        let elsewhere = dir.path().join("other.db");
        let sneaky = dir.path().join("made-by-attach.db");
        Connection::open(&elsewhere).unwrap().execute_batch("CREATE TABLE s (x); INSERT INTO s VALUES ('other file')").unwrap();
        let writes = [
            "DELETE FROM turns".to_string(),
            "UPDATE turns SET text = 'x'".into(),
            "INSERT INTO chats (id, dir, started_at) VALUES (99, 'd', 'a')".into(),
            "DROP TABLE turns".into(),
            "CREATE TABLE t (x)".into(),
            "CREATE TEMP TABLE t (x)".into(),
            "CREATE TEMP VIEW v AS SELECT 1".into(),
            "ALTER TABLE turns ADD COLUMN y".into(),
            "INSERT INTO turns_fts (turns_fts) VALUES ('delete-all')".into(),
            "PRAGMA query_only = OFF".into(),
            "PRAGMA journal_mode".into(),
            "PRAGMA data_version = 1".into(),
            "PRAGMA main.data_version = 1".into(),
            "VACUUM".into(),
            format!("VACUUM INTO '{}'", dir.path().join("copy.db").display()),
            format!("ATTACH DATABASE '{}' AS o", elsewhere.display()),
            format!("ATTACH DATABASE '{}' AS o", sneaky.display()),
            format!("ATTACH DATABASE '{}' AS store", file.display()),
            "DETACH DATABASE main".into(),
            "BEGIN".into(),
            "SAVEPOINT x".into(),
            "ANALYZE".into(),
            "REINDEX".into(),
            "WITH x AS (SELECT 1) DELETE FROM turns".into(),
            "SELECT 1; DELETE FROM turns".into(),
            "SELECT 1; SELECT 2".into(),
            "SELECT load_extension('x')".into(),
            "SELECT * FROM store.turns".into(),
            "SELECT * FROM o.s".into(),
            "".into(),
            "   -- only a comment".into(),
            "not sql at all".into(),
        ];
        for sql in &writes {
            assert!(q(&file, sql).is_err(), "{sql} ran");
        }
        assert!(!sneaky.exists() && !dir.path().join("copy.db").exists(), "no file was made");
        let before = std::fs::read(&file).unwrap();
        // The store is as it was: every turn there, of both projects.
        let db = Db::open_at(&file).unwrap();
        assert_eq!(count(&db, "SELECT COUNT(*) FROM turns"), 4);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM chats"), 3);
        drop(db);
        q(&file, "SELECT * FROM turns").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), before, "a query doesn't touch the file");
        let msg = q(&file, "DELETE FROM turns").unwrap_err().to_string();
        assert!(msg.contains("only one read-only query runs"), "{msg}");
        let msg = q(&file, "SELECT 1; SELECT 2").unwrap_err().to_string();
        assert!(msg.contains("not several statements"), "{msg}");
    }

    #[test]
    fn a_readonly_query_is_stopped_when_it_runs_too_long_and_needs_a_store() {
        let dir = tempfile::tempdir().unwrap();
        let (file, _, _) = sandbox_store(dir.path());
        let started = std::time::Instant::now();
        let msg = q(&file, "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n) SELECT count(*) FROM n").unwrap_err().to_string();
        assert!(msg.contains("was stopped"), "{msg}");
        assert!(started.elapsed() < QUERY_TIMEOUT + std::time::Duration::from_secs(5));
        let missing = dir.path().join("none.db");
        assert!(q(&missing, "SELECT 1").is_err());
        assert!(!missing.exists(), "not created");
    }

    #[test]
    fn a_store_in_an_odd_folder_opens_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let odd = dir.path().join("a ?b#c%20 zażółć");
        std::fs::create_dir_all(&odd).unwrap();
        let (file, _, _) = sandbox_store(&odd);
        assert_eq!(q(&file, "SELECT COUNT(*) FROM turns").unwrap().rows, [[Some("3".to_string())]]);
        assert!(uri_path(Path::new("/a b/?#%")).ends_with("/a%20b/%3F%23%25"));
    }
}
