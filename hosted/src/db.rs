//! SQLite storage. One table, one row per monetised API.

use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Mutex;

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// Live on the gateway.
    Active,
    /// Paused by its owner: the gateway answers 503.
    Paused,
    /// Taken offline by an admin or by the safety re-check: the gateway answers 404.
    Disabled,
}

impl Status {
    fn as_str(&self) -> &'static str {
        match self {
            Status::Active => "active",
            Status::Paused => "paused",
            Status::Disabled => "disabled",
        }
    }
    fn parse(s: &str) -> Status {
        match s {
            "active" => Status::Active,
            "paused" => Status::Paused,
            _ => Status::Disabled,
        }
    }
}

/// What sits behind the paid URL.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// Any HTTP API: every request under the URL costs `price_sats`.
    #[default]
    Http,
    /// A Streamable HTTP MCP server: each tool call is priced on its own.
    Mcp,
}

impl Kind {
    fn as_str(&self) -> &'static str {
        match self {
            Kind::Http => "http",
            Kind::Mcp => "mcp",
        }
    }
    fn parse(s: &str) -> Kind {
        if s == "mcp" {
            Kind::Mcp
        } else {
            Kind::Http
        }
    }
}

/// One MCP tool's own price. `price_sats: None` means free.
/// Tools without an entry cost the API's `price_sats`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolPrice {
    pub name: String,
    pub price_sats: Option<i64>,
}

#[derive(Clone, Debug)]
pub struct ApiRecord {
    pub slug: String,
    pub name: String,
    /// Normalised upstream URL, always ending in `/`.
    pub upstream_url: String,
    /// Public IP the gateway connects to (pinned at validation time).
    pub pinned_ip: String,
    pub price_sats: i64,
    pub lightning_address: String,
    pub origin_secret: String,
    pub manage_token_hash: String,
    pub status: Status,
    pub status_reason: Option<String>,
    pub created_ip: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub kind: Kind,
    pub tools: Vec<ToolPrice>,
    /// The MCP server rejected a header/body mismatch when we last checked.
    pub headers_enforced: bool,
    /// The upstream accepted this API's gateway secret and refused requests
    /// without it, which only someone who runs it can arrange. Until then the
    /// gateway doesn't forward or charge for anything.
    pub verified: bool,
}

pub struct Db {
    conn: Mutex<Connection>,
}

const COLUMNS: &str = "slug, name, upstream_url, pinned_ip, price_sats, lightning_address, \
     origin_secret, manage_token_hash, status, status_reason, created_ip, created_at, updated_at, \
     kind, tools_json, headers_enforced, verified";

fn from_row(r: &Row) -> rusqlite::Result<ApiRecord> {
    Ok(ApiRecord {
        slug: r.get(0)?,
        name: r.get(1)?,
        upstream_url: r.get(2)?,
        pinned_ip: r.get(3)?,
        price_sats: r.get(4)?,
        lightning_address: r.get(5)?,
        origin_secret: r.get(6)?,
        manage_token_hash: r.get(7)?,
        status: Status::parse(&r.get::<_, String>(8)?),
        status_reason: r.get(9)?,
        created_ip: r.get(10)?,
        created_at: r.get(11)?,
        updated_at: r.get(12)?,
        kind: Kind::parse(&r.get::<_, String>(13)?),
        tools: serde_json::from_str(&r.get::<_, String>(14)?).unwrap_or_default(),
        headers_enforced: r.get::<_, i64>(15)? != 0,
        verified: r.get::<_, i64>(16)? != 0,
    })
}

fn tools_json(t: &[ToolPrice]) -> String {
    serde_json::to_string(t).unwrap_or_else(|_| "[]".into())
}

pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

impl Db {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA busy_timeout = 5000;
             CREATE TABLE IF NOT EXISTS apis (
                 slug               TEXT PRIMARY KEY,
                 name               TEXT NOT NULL,
                 upstream_url       TEXT NOT NULL,
                 pinned_ip          TEXT NOT NULL,
                 price_sats         INTEGER NOT NULL,
                 lightning_address  TEXT NOT NULL,
                 origin_secret      TEXT NOT NULL,
                 manage_token_hash  TEXT NOT NULL,
                 status             TEXT NOT NULL,
                 status_reason      TEXT,
                 created_ip         TEXT NOT NULL,
                 created_at         INTEGER NOT NULL,
                 updated_at         INTEGER NOT NULL
             );",
        )?;
        // Columns added after the first release.
        let have: Vec<String> = conn
            .prepare("SELECT name FROM pragma_table_info('apis')")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for (col, def) in [
            ("kind", "TEXT NOT NULL DEFAULT 'http'"),
            ("tools_json", "TEXT NOT NULL DEFAULT '[]'"),
            ("headers_enforced", "INTEGER NOT NULL DEFAULT 0"),
            ("verified", "INTEGER NOT NULL DEFAULT 0"),
            // Set by `update` when an API stops being verified.
            ("was_verified", "INTEGER NOT NULL DEFAULT 0"),
        ] {
            if !have.iter().any(|h| h == col) {
                conn.execute_batch(&format!("ALTER TABLE apis ADD COLUMN {col} {def};"))?;
            }
        }
        Ok(Db {
            conn: Mutex::new(conn),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        // A panic while holding the lock can't leave SQLite half-written,
        // so a poisoned lock is safe to keep using.
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn insert(&self, a: &ApiRecord) -> anyhow::Result<()> {
        self.lock().execute(
            &format!(
                "INSERT INTO apis ({COLUMNS}) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17)"
            ),
            params![
                a.slug,
                a.name,
                a.upstream_url,
                a.pinned_ip,
                a.price_sats,
                a.lightning_address,
                a.origin_secret,
                a.manage_token_hash,
                a.status.as_str(),
                a.status_reason,
                a.created_ip,
                a.created_at,
                a.updated_at,
                a.kind.as_str(),
                tools_json(&a.tools),
                a.headers_enforced as i64,
                a.verified as i64
            ],
        )?;
        Ok(())
    }

    pub fn update(&self, a: &ApiRecord) -> anyhow::Result<()> {
        let rows = self.lock().execute(
            "UPDATE apis SET name=?2, upstream_url=?3, pinned_ip=?4, price_sats=?5,
                 lightning_address=?6, status=?7, status_reason=?8, updated_at=?9,
                 kind=?10, tools_json=?11, headers_enforced=?12, verified=?13,
                 was_verified=MAX(was_verified, verified) -- `verified` as it was
             WHERE slug=?1",
            params![
                a.slug,
                a.name,
                a.upstream_url,
                a.pinned_ip,
                a.price_sats,
                a.lightning_address,
                a.status.as_str(),
                a.status_reason,
                now(),
                a.kind.as_str(),
                tools_json(&a.tools),
                a.headers_enforced as i64,
                a.verified as i64
            ],
        )?;
        anyhow::ensure!(rows == 1, "{} is not in the database", a.slug);
        Ok(())
    }

    pub fn delete(&self, slug: &str) -> anyhow::Result<()> {
        self.lock()
            .execute("DELETE FROM apis WHERE slug=?1", params![slug])?;
        Ok(())
    }

    pub fn get(&self, slug: &str) -> anyhow::Result<Option<ApiRecord>> {
        Ok(self
            .lock()
            .query_row(
                &format!("SELECT {COLUMNS} FROM apis WHERE slug=?1"),
                params![slug],
                from_row,
            )
            .optional()?)
    }

    pub fn all(&self) -> anyhow::Result<Vec<ApiRecord>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(&format!(
            "SELECT {COLUMNS} FROM apis ORDER BY created_at DESC"
        ))?;
        let rows = stmt
            .query_map([], from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// How many APIs are in use (verified or not). Disabled ones don't count.
    pub fn count(&self, verified: bool) -> anyhow::Result<i64> {
        Ok(self.lock().query_row(
            "SELECT COUNT(*) FROM apis WHERE verified = ?1 AND status != 'disabled'",
            params![verified as i64],
            |r| r.get(0),
        )?)
    }

    /// APIs that were never verified and haven't changed since `before`.
    pub fn stale_unverified(&self, before: i64) -> anyhow::Result<Vec<String>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT slug FROM apis WHERE verified = 0 AND was_verified = 0 AND updated_at < ?1",
        )?;
        let rows = stmt
            .query_map(params![before], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_api_that_was_live_does_not_expire() {
        let db = Db::open(Path::new(":memory:")).unwrap();
        let mut api = ApiRecord {
            slug: "was-live".into(),
            name: "Weather".into(),
            upstream_url: "https://api.example.com/".into(),
            pinned_ip: "93.184.216.34".into(),
            price_sats: 10,
            lightning_address: "alice@getalby.com".into(),
            origin_secret: "f00d".into(),
            manage_token_hash: String::new(),
            status: Status::Active,
            status_reason: None,
            created_ip: "1.2.3.4".into(),
            created_at: 0,
            updated_at: 0,
            kind: Kind::Http,
            tools: vec![],
            headers_enforced: false,
            verified: false,
        };
        db.insert(&api).unwrap();
        db.insert(&ApiRecord {
            slug: "never-live".into(),
            ..api.clone()
        })
        .unwrap();
        for verified in [true, false] {
            api.verified = verified;
            db.update(&api).unwrap();
        }
        assert_eq!(db.stale_unverified(i64::MAX).unwrap(), ["never-live"]);
    }
}
