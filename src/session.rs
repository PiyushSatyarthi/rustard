//! Persistent, branching session history in SQLite (`~/.rustard/history.db`).
//!
//! A conversation is a tree of message nodes. The active conversation is the path from the
//! root to the session's `head`. Rewinding moves `head` back; new messages then fork a branch,
//! so nothing is ever lost. File checkpoints let a rewind also restore files.

use crate::config::home;
use crate::message::{Message, Role};
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS sessions(
  id TEXT PRIMARY KEY, title TEXT NOT NULL, project TEXT NOT NULL,
  created INTEGER NOT NULL, updated INTEGER NOT NULL,
  pinned INTEGER NOT NULL DEFAULT 0, head TEXT);
CREATE TABLE IF NOT EXISTS nodes(
  id TEXT PRIMARY KEY, session_id TEXT NOT NULL, parent_id TEXT,
  role TEXT NOT NULL, msg TEXT NOT NULL, ts INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS nodes_session ON nodes(session_id);
CREATE INDEX IF NOT EXISTS nodes_parent ON nodes(parent_id);
CREATE TABLE IF NOT EXISTS branches(
  session_id TEXT NOT NULL, name TEXT NOT NULL, node_id TEXT NOT NULL,
  PRIMARY KEY(session_id, name));
CREATE TABLE IF NOT EXISTS checkpoints(
  node_id TEXT NOT NULL, path TEXT NOT NULL, before TEXT, after TEXT);
CREATE INDEX IF NOT EXISTS checkpoints_node ON checkpoints(node_id);
CREATE VIRTUAL TABLE IF NOT EXISTS nodes_fts USING fts5(node_id UNINDEXED, session_id UNINDEXED, content);
";

pub fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// Random-enough 12-hex-char id without an RNG dependency.
pub fn new_id() -> String {
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos()));
    h.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
    format!("{:012x}", h.finish() & 0xffff_ffff_ffff)
}

pub fn ago(ts: i64) -> String {
    let d = (now() - ts).max(0);
    match d {
        0..60 => "just now".into(),
        60..3600 => format!("{}m ago", d / 60),
        3600..86_400 => format!("{}h ago", d / 3600),
        _ => format!("{}d ago", d / 86_400),
    }
}

#[derive(Clone, Debug)]
pub struct SessionInfo {
    pub id: String,
    pub title: String,
    pub project: String,
    pub updated: i64,
    pub pinned: bool,
    pub head: Option<String>,
    pub count: i64,
}

#[derive(Clone, Debug)]
pub struct Leaf {
    pub id: String,
    pub messages: usize,
    pub last_user: String,
    pub ts: i64,
}

pub struct Store {
    conn: Connection,
}

impl Store {
    pub fn open() -> Result<Self> {
        std::fs::create_dir_all(home())?;
        Self::open_at(&home().join("history.db"))
    }

    pub fn open_at(path: &Path) -> Result<Self> {
        let conn = Connection::open(path).with_context(|| format!("cannot open {}", path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "OFF")?;
        conn.execute_batch(SCHEMA)?;
        Ok(Self { conn })
    }

    pub fn create_session(&self, project: &str, title: &str) -> Result<String> {
        let id = new_id();
        let t = now();
        self.conn
            .execute("INSERT INTO sessions(id,title,project,created,updated) VALUES(?1,?2,?3,?4,?4)", params![id, title, project, t])?;
        Ok(id)
    }

    pub fn append(&self, session: &str, parent: Option<&str>, msg: &Message) -> Result<String> {
        let id = new_id();
        let t = now();
        let role = serde_json::to_value(msg.role)?.as_str().unwrap_or("user").to_string();
        self.conn.execute(
            "INSERT INTO nodes(id,session_id,parent_id,role,msg,ts) VALUES(?1,?2,?3,?4,?5,?6)",
            params![id, session, parent, role, serde_json::to_string(msg)?, t],
        )?;
        if matches!(msg.role, Role::User | Role::Assistant) && !msg.content.trim().is_empty() {
            self.conn.execute("INSERT INTO nodes_fts(node_id,session_id,content) VALUES(?1,?2,?3)", params![id, session, msg.content])?;
        }
        self.conn.execute("UPDATE sessions SET head=?1, updated=?2 WHERE id=?3", params![id, t, session])?;
        Ok(id)
    }

    pub fn set_head(&self, session: &str, head: Option<&str>) -> Result<()> {
        self.conn.execute("UPDATE sessions SET head=?1, updated=?2 WHERE id=?3", params![head, now(), session])?;
        Ok(())
    }

    pub fn rename(&self, session: &str, title: &str) -> Result<()> {
        self.conn.execute("UPDATE sessions SET title=?1 WHERE id=?2", params![title, session])?;
        Ok(())
    }

    pub fn toggle_pin(&self, session: &str) -> Result<bool> {
        self.conn.execute("UPDATE sessions SET pinned = 1 - pinned WHERE id=?1", params![session])?;
        Ok(self.conn.query_row("SELECT pinned FROM sessions WHERE id=?1", params![session], |r| r.get::<_, i64>(0))? == 1)
    }

    pub fn delete(&self, session: &str) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute("DELETE FROM checkpoints WHERE node_id IN (SELECT id FROM nodes WHERE session_id=?1)", params![session])?;
        tx.execute("DELETE FROM nodes_fts WHERE session_id=?1", params![session])?;
        tx.execute("DELETE FROM nodes WHERE session_id=?1", params![session])?;
        tx.execute("DELETE FROM branches WHERE session_id=?1", params![session])?;
        tx.execute("DELETE FROM sessions WHERE id=?1", params![session])?;
        tx.commit()?;
        Ok(())
    }

    fn info_row(r: &rusqlite::Row) -> rusqlite::Result<SessionInfo> {
        Ok(SessionInfo {
            id: r.get(0)?,
            title: r.get(1)?,
            project: r.get(2)?,
            updated: r.get(3)?,
            pinned: r.get::<_, i64>(4)? == 1,
            head: r.get(5)?,
            count: r.get(6)?,
        })
    }

    /// Sessions for `project` first, then everything else; pinned and recent first.
    pub fn list(&self, project: &str, limit: usize) -> Result<Vec<SessionInfo>> {
        let mut st = self.conn.prepare(
            "SELECT s.id, s.title, s.project, s.updated, s.pinned, s.head,
                    (SELECT COUNT(*) FROM nodes n WHERE n.session_id = s.id)
             FROM sessions s
             ORDER BY (s.project = ?1) DESC, s.pinned DESC, s.updated DESC LIMIT ?2",
        )?;
        let rows = st.query_map(params![project, limit as i64], Self::info_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn latest(&self, project: &str) -> Result<Option<SessionInfo>> {
        Ok(self.list(project, 1)?.into_iter().find(|s| s.project == project))
    }

    pub fn get(&self, prefix: &str) -> Result<SessionInfo> {
        let mut st = self.conn.prepare(
            "SELECT s.id, s.title, s.project, s.updated, s.pinned, s.head,
                    (SELECT COUNT(*) FROM nodes n WHERE n.session_id = s.id)
             FROM sessions s WHERE s.id LIKE ?1 || '%' LIMIT 2",
        )?;
        let found: Vec<SessionInfo> = st.query_map(params![prefix], Self::info_row)?.collect::<rusqlite::Result<_>>()?;
        match found.len() {
            0 => bail!("no session matches \"{prefix}\""),
            1 => Ok(found.into_iter().next().unwrap()),
            _ => bail!("\"{prefix}\" matches several sessions; use more characters"),
        }
    }

    /// Messages from the root to `node`, in order.
    pub fn path_to(&self, node: &str) -> Result<Vec<(String, Message)>> {
        let mut st = self.conn.prepare(
            "WITH RECURSIVE p(id, parent_id, msg, depth) AS (
               SELECT id, parent_id, msg, 0 FROM nodes WHERE id = ?1
               UNION ALL
               SELECT n.id, n.parent_id, n.msg, p.depth + 1 FROM nodes n JOIN p ON n.id = p.parent_id)
             SELECT id, msg FROM p ORDER BY depth DESC",
        )?;
        let rows = st.query_map(params![node], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        let mut out = vec![];
        for row in rows {
            let (id, json) = row?;
            out.push((id, serde_json::from_str(&json)?));
        }
        Ok(out)
    }

    pub fn leaves(&self, session: &str) -> Result<Vec<Leaf>> {
        let mut st = self.conn.prepare(
            "SELECT id, ts FROM nodes WHERE session_id = ?1
               AND id NOT IN (SELECT parent_id FROM nodes WHERE session_id = ?1 AND parent_id IS NOT NULL)
             ORDER BY ts",
        )?;
        let ids: Vec<(String, i64)> = st.query_map(params![session], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
        let mut out = vec![];
        for (id, ts) in ids {
            let path = self.path_to(&id)?;
            let last_user = path.iter().rev().find(|(_, m)| m.role == Role::User).map(|(_, m)| m.content.clone()).unwrap_or_default();
            out.push(Leaf { id, messages: path.len(), last_user, ts });
        }
        Ok(out)
    }

    /// A branch name or a node-id prefix within the session.
    pub fn resolve_node(&self, session: &str, target: &str) -> Result<String> {
        let named: Option<String> = self
            .conn
            .query_row("SELECT node_id FROM branches WHERE session_id=?1 AND name=?2", params![session, target], |r| r.get(0))
            .optional()?;
        if let Some(n) = named {
            return Ok(n);
        }
        let mut st = self.conn.prepare("SELECT id FROM nodes WHERE session_id=?1 AND id LIKE ?2 || '%' LIMIT 2")?;
        let found: Vec<String> = st.query_map(params![session, target], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        match found.len() {
            0 => bail!("no branch or node \"{target}\" in this session (see /tree)"),
            1 => Ok(found.into_iter().next().unwrap()),
            _ => bail!("\"{target}\" is ambiguous; use more characters"),
        }
    }

    pub fn set_branch(&self, session: &str, name: &str, node: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO branches(session_id,name,node_id) VALUES(?1,?2,?3)
             ON CONFLICT(session_id,name) DO UPDATE SET node_id=excluded.node_id",
            params![session, name, node],
        )?;
        Ok(())
    }

    pub fn branches(&self, session: &str) -> Result<Vec<(String, String)>> {
        let mut st = self.conn.prepare("SELECT name, node_id FROM branches WHERE session_id=?1 ORDER BY name")?;
        let rows = st.query_map(params![session], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn add_checkpoint(&self, node: &str, path: &Path, before: Option<&str>, after: Option<&str>) -> Result<()> {
        self.conn.execute(
            "INSERT INTO checkpoints(node_id,path,before,after) VALUES(?1,?2,?3,?4)",
            params![node, path.to_string_lossy(), before, after],
        )?;
        Ok(())
    }

    /// File states to restore when discarding `nodes`, newest change first.
    pub fn checkpoints_for(&self, nodes: &[String]) -> Result<Vec<(String, Option<String>)>> {
        let mut out = vec![];
        let mut st = self.conn.prepare("SELECT path, before FROM checkpoints WHERE node_id=?1 ORDER BY rowid DESC")?;
        for n in nodes.iter().rev() {
            let rows = st.query_map(params![n], |r| Ok((r.get(0)?, r.get(1)?)))?;
            for row in rows {
                out.push(row?);
            }
        }
        Ok(out)
    }

    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<(String, String, String)>> {
        let q = format!("\"{}\"", query.replace('"', "\"\""));
        let mut st = self.conn.prepare(
            "SELECT f.session_id, COALESCE(s.title, ''), snippet(nodes_fts, 2, '[', ']', '…', 12)
             FROM nodes_fts f LEFT JOIN sessions s ON s.id = f.session_id
             WHERE nodes_fts MATCH ?1 ORDER BY rank LIMIT ?2",
        )?;
        let rows = st.query_map(params![q, limit as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tree_rewind_fork_search() {
        let dir = std::env::temp_dir().join(format!("rustard-test-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let st = Store::open_at(&dir.join("t.db")).unwrap();
        let s = st.create_session("/proj", "test").unwrap();
        let a = st.append(&s, None, &Message::user("first question about tokio")).unwrap();
        let b = st.append(&s, Some(&a), &Message::assistant("answer one")).unwrap();
        let c = st.append(&s, Some(&b), &Message::user("second question")).unwrap();
        // fork from b
        let d = st.append(&s, Some(&b), &Message::user("alternative question")).unwrap();
        assert_eq!(st.path_to(&c).unwrap().len(), 3);
        assert_eq!(st.path_to(&d).unwrap().last().unwrap().1.content, "alternative question");
        let leaves = st.leaves(&s).unwrap();
        assert_eq!(leaves.len(), 2);
        st.set_branch(&s, "alt", &d).unwrap();
        assert_eq!(st.resolve_node(&s, "alt").unwrap(), d);
        let hits = st.search("tokio", 5).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(st.get(&s[..6]).unwrap().head.as_deref(), Some(d.as_str()));
        st.add_checkpoint(&c, Path::new("x.txt"), Some("old"), Some("new")).unwrap();
        assert_eq!(st.checkpoints_for(&[c.clone()]).unwrap()[0].1.as_deref(), Some("old"));
        drop(st);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
