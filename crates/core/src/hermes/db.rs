//! Read-only queries on Hermes' `state.db`.
//!
//! The database is opened read-only (Hermes keeps it in WAL mode, so readers
//! never block its writer) and every query tolerates a schema it does not
//! know: a missing table or column yields nothing, never an error.

use std::path::Path;

use rusqlite::{Connection, OpenFlags};

fn open(dir: &Path) -> Option<Connection> {
    let path = dir.join("state.db");
    if !path.exists() {
        return None;
    }
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    // Hermes holds write locks only briefly; wait rather than miss a read.
    let _ = db.busy_timeout(std::time::Duration::from_millis(500));
    Some(db)
}

/// A top-level session caught after exactly one main-task API call: its
/// prompt then was the whole start-up context.
#[derive(Clone, Debug, PartialEq)]
pub struct FirstCall {
    pub session_id: String,
    /// Unix seconds of the call.
    pub at: f64,
    /// input + cache read + cache write: Hermes' `prompt_tokens`.
    pub tokens: i64,
}

/// `session_model_usage` adds every call's delta to one row per
/// (session, model, task). A session whose main-task (`task = ''`) calls sum
/// to one has a single row holding exactly its first request. Rows for
/// auxiliary tasks (titles, compression, vision) are other requests.
pub fn first_calls(dir: &Path) -> Vec<FirstCall> {
    let Some(db) = open(dir) else { return vec![] };
    let sql = "SELECT u.session_id, u.first_seen,
                      u.input_tokens + u.cache_read_tokens + u.cache_write_tokens
               FROM session_model_usage u JOIN sessions s ON s.id = u.session_id
               WHERE s.parent_session_id IS NULL AND u.task = ''
                 AND u.api_call_count = 1 AND u.first_seen IS NOT NULL
                 AND (SELECT sum(api_call_count) FROM session_model_usage
                      WHERE session_id = u.session_id AND task = '') = 1";
    let Ok(mut stmt) = db.prepare(sql) else {
        return vec![];
    };
    let rows = stmt.query_map([], |r| {
        Ok(FirstCall {
            session_id: r.get(0)?,
            at: r.get(1)?,
            tokens: r.get(2)?,
        })
    });
    match rows {
        Ok(rows) => rows.flatten().collect(),
        Err(_) => vec![],
    }
}

/// What `top` shows of a session.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionInfo {
    pub id: String,
    pub session_key: Option<String>,
    pub title: Option<String>,
    pub cwd: Option<String>,
    pub model: Option<String>,
    pub last_activity: Option<f64>,
    /// A turn lease is held and not expired: the agent is working.
    pub busy: bool,
}

/// Sessions whose `id` or `session_key` is one of `keys`.
pub fn sessions(dir: &Path, keys: &[String], now: f64) -> Vec<SessionInfo> {
    let Some(db) = open(dir) else { return vec![] };
    if keys.is_empty() {
        return vec![];
    }
    let marks = vec!["?"; keys.len()].join(",");
    let sql = format!(
        "SELECT id, session_key, title, cwd, model, last_activity_at FROM sessions
         WHERE id IN ({marks}) OR session_key IN ({marks})"
    );
    let Ok(mut stmt) = db.prepare(&sql) else {
        return vec![];
    };
    let params: Vec<&dyn rusqlite::ToSql> = keys
        .iter()
        .chain(keys)
        .map(|k| k as &dyn rusqlite::ToSql)
        .collect();
    let rows = stmt.query_map(params.as_slice(), |r| {
        Ok(SessionInfo {
            id: r.get(0)?,
            session_key: r.get(1)?,
            title: r.get(2)?,
            cwd: r.get(3)?,
            model: r.get(4)?,
            last_activity: r.get(5)?,
            busy: false,
        })
    });
    let mut out: Vec<SessionInfo> = match rows {
        Ok(rows) => rows.flatten().collect(),
        Err(_) => return vec![],
    };
    let leased = |k: &str| -> bool {
        db.query_row(
            "SELECT 1 FROM session_turn_leases WHERE conversation_id = ?1 AND expires_at > ?2",
            rusqlite::params![k, now],
            |_| Ok(()),
        )
        .is_ok()
    };
    for s in &mut out {
        s.busy = leased(&s.id) || s.session_key.as_deref().is_some_and(leased);
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A `state.db` with the columns these queries read.
    pub(crate) fn make_db(dir: &Path, sql: &str) {
        let db = Connection::open(dir.join("state.db")).unwrap();
        db.execute_batch(
            "CREATE TABLE sessions(id TEXT PRIMARY KEY, session_key TEXT, parent_session_id TEXT,
               title TEXT, cwd TEXT, model TEXT, last_activity_at REAL);
             CREATE TABLE session_model_usage(session_id TEXT, model TEXT, task TEXT NOT NULL DEFAULT '',
               api_call_count INT, input_tokens INT, cache_read_tokens INT,
               cache_write_tokens INT, first_seen REAL);
             CREATE TABLE session_turn_leases(conversation_id TEXT PRIMARY KEY, holder TEXT,
               acquired_at REAL, expires_at REAL);",
        )
        .unwrap();
        db.execute_batch(sql).unwrap();
    }

    #[test]
    fn only_sessions_at_their_first_main_call_count() {
        let d = tempfile::tempdir().unwrap();
        make_db(
            d.path(),
            "INSERT INTO sessions(id, parent_session_id) VALUES
               ('one',NULL),('many',NULL),('sub','one'),('aux',NULL),('switched',NULL);
             INSERT INTO session_model_usage VALUES
               ('one','m','',1,40,20000,3000,100.0),
               ('one','m','title',1,500,0,0,101.0),
               ('many','m','',14,42,241523,47408,200.0),
               ('sub','m','',1,5,0,0,300.0),
               ('aux','m','title',1,9,0,0,400.0),
               ('switched','a','',1,10,0,0,500.0),('switched','b','',1,10,0,0,501.0);",
        );
        assert_eq!(
            first_calls(d.path()),
            [FirstCall {
                session_id: "one".into(),
                at: 100.0,
                tokens: 23040
            }]
        );
    }

    #[test]
    fn unknown_schema_or_missing_db_reads_nothing() {
        let d = tempfile::tempdir().unwrap();
        assert!(first_calls(d.path()).is_empty());
        Connection::open(d.path().join("state.db"))
            .unwrap()
            .execute_batch("CREATE TABLE other(x)")
            .unwrap();
        assert!(first_calls(d.path()).is_empty());
        assert!(sessions(d.path(), &["x".into()], 0.0).is_empty());
    }

    #[test]
    fn sessions_by_id_or_key_with_busy_lease() {
        let d = tempfile::tempdir().unwrap();
        make_db(
            d.path(),
            "INSERT INTO sessions(id, session_key, title, cwd) VALUES
               ('local-1','agent:main:1','ping','/w'),('cli-2',NULL,NULL,'/x'),('other',NULL,NULL,NULL);
             INSERT INTO session_turn_leases VALUES ('agent:main:1','h',0,100.0);",
        );
        let mut got = sessions(d.path(), &["agent:main:1".into(), "cli-2".into()], 50.0);
        got.sort_by(|a, b| a.id.cmp(&b.id));
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].id, "cli-2");
        assert!(!got[0].busy);
        assert_eq!(got[1].title.as_deref(), Some("ping"));
        assert!(got[1].busy);
        // an expired lease is not busy
        let later = sessions(d.path(), &["agent:main:1".into()], 150.0);
        assert!(!later[0].busy);
    }
}
