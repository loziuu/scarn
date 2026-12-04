//! scarn's SQLite store, `~/.scarn/scarn.db`: one file for every project.
//! For now it keeps the chats: each conversation, its turns (compacted ones
//! included, so the whole conversation survives a `/compact`), and which
//! agent sessions it started. The chat folders stay as they are (prompts,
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
        assert_eq!(count(&db, "PRAGMA user_version"), 2);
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
                assert_eq!(count(db, "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'"), 3, "round {round}: the schema once");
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
}
