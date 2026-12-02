//! Team control plane: teams, team keys, ingestion bookkeeping and audit trail.
//!
//! The control plane lives in its own SQLite database so that Team lifecycle
//! never shares a schema version with the retrieval index.
pub mod ingest;

#[cfg(test)]
#[path = "tests.rs"]
mod tests;

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use sag_protocol::teams::{
    AuditEntry, KeyStatus, Permissions, TeamAction, TeamInfo, TeamKeyInfo, TeamStatus,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use subtle::ConstantTimeEq;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS teams(
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  root TEXT NOT NULL UNIQUE,
  status TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS team_keys(
  id TEXT PRIMARY KEY,
  team_id TEXT NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
  name TEXT NOT NULL,
  prefix TEXT NOT NULL,
  digest BLOB NOT NULL,
  permissions TEXT NOT NULL,
  status TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  last_used_at INTEGER,
  disabled_at INTEGER,
  deleted_at INTEGER
);
CREATE INDEX IF NOT EXISTS team_keys_team ON team_keys(team_id);
CREATE TABLE IF NOT EXISTS ingestion_jobs(
  id TEXT PRIMARY KEY,
  team_id TEXT NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
  key_id TEXT NOT NULL,
  kind TEXT NOT NULL,
  logical_path TEXT NOT NULL,
  status TEXT NOT NULL,
  revision TEXT,
  error TEXT,
  created_at INTEGER NOT NULL,
  finished_at INTEGER
);
CREATE INDEX IF NOT EXISTS ingestion_jobs_team ON ingestion_jobs(team_id, created_at);
CREATE TABLE IF NOT EXISTS ingest_sources(
  logical_path TEXT NOT NULL,
  team_id TEXT NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
  kind TEXT NOT NULL,
  source_url TEXT,
  final_url TEXT,
  content_type TEXT,
  etag TEXT,
  last_modified TEXT,
  content_hash TEXT,
  fetched_at INTEGER,
  status TEXT NOT NULL,
  error TEXT,
  PRIMARY KEY(team_id, logical_path)
);
CREATE TABLE IF NOT EXISTS admin_credentials(
  id INTEGER PRIMARY KEY CHECK(id=1),
  salt BLOB NOT NULL,
  iterations INTEGER NOT NULL,
  hash BLOB NOT NULL,
  updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS admin_sessions(
  token_hash TEXT PRIMARY KEY,
  created_at INTEGER NOT NULL,
  expires_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS audit_log(
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  team_id TEXT,
  key_id TEXT,
  actor TEXT NOT NULL,
  action TEXT NOT NULL,
  target TEXT NOT NULL,
  detail TEXT NOT NULL DEFAULT '',
  created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS audit_log_team ON audit_log(team_id, created_at);
"#;

const PBKDF2_ITERATIONS: u32 = 210_000;
const ADMIN_SESSION_TTL_MS: i64 = 12 * 60 * 60 * 1000;

/// A Team together with the directory that bounds it.
#[derive(Clone, Debug)]
pub struct Team {
    pub id: String,
    pub name: String,
    pub root: PathBuf,
    pub status: TeamStatus,
    pub created_at: i64,
    pub updated_at: i64,
}

/// A TeamKey. The secret itself is never stored; only its digest is.
#[derive(Clone, Debug)]
pub struct TeamKey {
    pub id: String,
    pub team_id: String,
    pub name: String,
    pub prefix: String,
    pub digest: Vec<u8>,
    pub permissions: Permissions,
    pub status: KeyStatus,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
    pub disabled_at: Option<i64>,
    pub deleted_at: Option<i64>,
}

/// The authenticated identity behind one request.
#[derive(Clone, Debug)]
pub struct TeamSession {
    pub team_id: String,
    pub team_name: String,
    pub root: PathBuf,
    pub key_id: String,
    pub key_name: String,
    pub permissions: Permissions,
}

/// Lifecycle of one ingestion job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobStatus {
    Queued,
    Writing,
    Indexing,
    Ready,
    Unchanged,
    Conflict,
    Failed,
    Stale,
}

impl JobStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Writing => "writing",
            Self::Indexing => "indexing",
            Self::Ready => "ready",
            Self::Unchanged => "unchanged",
            Self::Conflict => "conflict",
            Self::Failed => "failed",
            Self::Stale => "stale",
        }
    }
    fn parse(value: &str) -> Self {
        match value {
            "writing" => Self::Writing,
            "indexing" => Self::Indexing,
            "ready" => Self::Ready,
            "unchanged" => Self::Unchanged,
            "conflict" => Self::Conflict,
            "failed" => Self::Failed,
            "stale" => Self::Stale,
            _ => Self::Queued,
        }
    }
    pub fn finished(&self) -> bool {
        matches!(
            self,
            Self::Ready | Self::Unchanged | Self::Conflict | Self::Failed | Self::Stale
        )
    }
}

/// The kind of work an ingestion job performs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobKind {
    File,
    Link,
    Delete,
}

impl JobKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Link => "link",
            Self::Delete => "delete",
        }
    }
    fn parse(value: &str) -> Self {
        match value {
            "link" => Self::Link,
            "delete" => Self::Delete,
            _ => Self::File,
        }
    }
}

/// One ingestion job as reported to callers.
#[derive(Clone, Debug)]
pub struct IngestionJob {
    pub id: String,
    pub team_id: String,
    pub key_id: String,
    pub kind: JobKind,
    pub logical_path: String,
    pub status: JobStatus,
    pub revision: Option<String>,
    pub error: Option<String>,
    pub created_at: i64,
    pub finished_at: Option<i64>,
}

/// Provenance of one ingested document.
#[derive(Clone, Debug)]
pub struct IngestSource {
    pub logical_path: String,
    pub team_id: String,
    pub kind: String,
    pub source_url: Option<String>,
    pub final_url: Option<String>,
    pub content_type: Option<String>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub content_hash: Option<String>,
    pub fetched_at: Option<i64>,
    pub status: String,
    pub error: Option<String>,
}

/// Control-plane storage.
pub struct Control {
    db: Mutex<Connection>,
    path: PathBuf,
}

fn status_text(status: TeamStatus) -> &'static str {
    match status {
        TeamStatus::Active => "active",
        TeamStatus::Archived => "archived",
    }
}
fn parse_team_status(value: &str) -> TeamStatus {
    match value {
        "archived" => TeamStatus::Archived,
        _ => TeamStatus::Active,
    }
}
fn key_status_text(status: KeyStatus) -> &'static str {
    match status {
        KeyStatus::Active => "active",
        KeyStatus::Disabled => "disabled",
        KeyStatus::Deleted => "deleted",
    }
}
fn parse_key_status(value: &str) -> KeyStatus {
    match value {
        "disabled" => KeyStatus::Disabled,
        "deleted" => KeyStatus::Deleted,
        _ => KeyStatus::Active,
    }
}
fn permissions_text(permissions: Permissions) -> String {
    json!({
        "read": permissions.read,
        "write": permissions.write,
        "delete": permissions.delete,
    })
    .to_string()
}
fn parse_permissions(value: &str) -> Permissions {
    serde_json::from_str(value).unwrap_or_default()
}
fn now() -> i64 {
    crate::store::now()
}

impl Control {
    /// Open (creating when needed) the control-plane database.
    pub fn open(data: &Path) -> Result<Arc<Self>> {
        std::fs::create_dir_all(data)?;
        let path = data.join("control.sqlite");
        let db = Connection::open(&path)
            .with_context(|| format!("无法打开控制面数据库：{}", path.display()))?;
        db.busy_timeout(std::time::Duration::from_secs(10))?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.pragma_update(None, "foreign_keys", "ON")?;
        db.execute_batch(SCHEMA)?;
        Ok(Arc::new(Self { db: Mutex::new(db), path }))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.db.lock().unwrap_or_else(|error| error.into_inner())
    }

    // ---------------------------------------------------------------- teams

    /// Base directory that holds every Team working directory.
    pub fn team_base_dir(data: &Path) -> PathBuf {
        match std::env::var_os("SAG_TEAM_BASE_DIR") {
            Some(value) if !value.is_empty() => PathBuf::from(value),
            _ => data.join("teams"),
        }
    }

    pub fn list_teams(&self) -> Result<Vec<Team>> {
        let db = self.lock();
        let mut statement = db.prepare(
            "SELECT id,name,root,status,created_at,updated_at FROM teams ORDER BY created_at",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(Team {
                id: row.get(0)?,
                name: row.get(1)?,
                root: PathBuf::from(row.get::<_, String>(2)?),
                status: parse_team_status(&row.get::<_, String>(3)?),
                created_at: row.get(4)?,
                updated_at: row.get(5)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    pub fn team(&self, id: &str) -> Result<Option<Team>> {
        let db = self.lock();
        db.query_row(
            "SELECT id,name,root,status,created_at,updated_at FROM teams WHERE id=?",
            [id],
            |row| {
                Ok(Team {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    root: PathBuf::from(row.get::<_, String>(2)?),
                    status: parse_team_status(&row.get::<_, String>(3)?),
                    created_at: row.get(4)?,
                    updated_at: row.get(5)?,
                })
            },
        )
        .optional()
        .map_err(Into::into)
    }

    /// Create a Team with a server-generated UUID and its working directory.
    pub fn create_team(&self, name: &str, base: &Path) -> Result<Team> {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > 100 {
            bail!("Team 名称需为 1–100 个字符");
        }
        if name.chars().any(|c| c.is_control()) {
            bail!("Team 名称不能包含控制字符");
        }
        let id = uuid::Uuid::new_v4().to_string();
        let root = base.join(&id);
        std::fs::create_dir_all(base)
            .with_context(|| format!("无法创建 Team 根目录：{}", base.display()))?;
        if root.symlink_metadata().is_ok() {
            bail!("Team 根目录已存在");
        }
        std::fs::create_dir_all(&root)
            .with_context(|| format!("无法创建 Team 根目录：{}", root.display()))?;
        let canonical = root
            .canonicalize()
            .with_context(|| format!("无法解析 Team 根目录：{}", root.display()))?;
        if canonical.symlink_metadata().map(|m| m.file_type().is_symlink()).unwrap_or(false) {
            bail!("Team 根目录不能是符号链接");
        }
        let created_at = now();
        {
            let db = self.lock();
            db.execute(
                "INSERT INTO teams(id,name,root,status,created_at,updated_at) VALUES(?,?,?,?,?,?)",
                params![
                    id,
                    name,
                    crate::store::path_text(&canonical)?,
                    status_text(TeamStatus::Active),
                    created_at,
                    created_at
                ],
            )?;
        }
        self.audit(Some(&id), None, "admin", "team.create", &id, name)?;
        Ok(Team {
            id,
            name: name.to_owned(),
            root: canonical,
            status: TeamStatus::Active,
            created_at,
            updated_at: created_at,
        })
    }

    pub fn rename_team(&self, id: &str, name: &str) -> Result<()> {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > 100 {
            bail!("Team 名称需为 1–100 个字符");
        }
        let changed = {
            let db = self.lock();
            db.execute(
                "UPDATE teams SET name=?,updated_at=? WHERE id=?",
                params![name, now(), id],
            )?
        };
        if changed == 0 {
            bail!("Team 不存在");
        }
        self.audit(None, None, "admin", "team.rename", id, name)?;
        Ok(())
    }

    pub fn set_team_status(&self, id: &str, status: TeamStatus) -> Result<()> {
        let changed = {
            let db = self.lock();
            db.execute(
                "UPDATE teams SET status=?,updated_at=? WHERE id=?",
                params![status_text(status), now(), id],
            )?
        };
        if changed == 0 {
            bail!("Team 不存在");
        }
        self.audit(None, None, "admin", "team.status", id, status_text(status))?;
        Ok(())
    }

    // ----------------------------------------------------------------- keys

    pub fn list_keys(&self, team_id: &str) -> Result<Vec<TeamKey>> {
        let db = self.lock();
        let mut statement = db.prepare(
            "SELECT id,team_id,name,prefix,digest,permissions,status,created_at,last_used_at,disabled_at,deleted_at
             FROM team_keys WHERE team_id=? ORDER BY created_at",
        )?;
        let rows = statement.query_map([team_id], |row| {
            Ok(TeamKey {
                id: row.get(0)?,
                team_id: row.get(1)?,
                name: row.get(2)?,
                prefix: row.get(3)?,
                digest: row.get(4)?,
                permissions: parse_permissions(&row.get::<_, String>(5)?),
                status: parse_key_status(&row.get::<_, String>(6)?),
                created_at: row.get(7)?,
                last_used_at: row.get(8)?,
                disabled_at: row.get(9)?,
                deleted_at: row.get(10)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    /// Create a TeamKey. The plaintext secret is returned once and never stored.
    pub fn create_key(
        &self,
        team_id: &str,
        name: &str,
        permissions: Permissions,
    ) -> Result<(TeamKey, String)> {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > 100 {
            bail!("Key 名称需为 1–100 个字符");
        }
        if !permissions.effective_read() {
            bail!("Key 至少需要 read、write、delete 中的一项权限");
        }
        if self.team(team_id)?.is_none() {
            bail!("Team 不存在");
        }
        let secret = format!(
            "sagt_{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let key = TeamKey {
            id: uuid::Uuid::new_v4().to_string(),
            team_id: team_id.to_owned(),
            name: name.to_owned(),
            prefix: format!("{}…{}", &secret[..12], &secret[secret.len() - 4..]),
            digest: Sha256::digest(secret.as_bytes()).to_vec(),
            permissions,
            status: KeyStatus::Active,
            created_at: now(),
            last_used_at: None,
            disabled_at: None,
            deleted_at: None,
        };
        {
            let db = self.lock();
            db.execute(
                "INSERT INTO team_keys(id,team_id,name,prefix,digest,permissions,status,created_at,last_used_at,disabled_at,deleted_at)
                 VALUES(?,?,?,?,?,?,?,?,?,?,?)",
                params![
                    key.id,
                    key.team_id,
                    key.name,
                    key.prefix,
                    key.digest,
                    permissions_text(key.permissions),
                    key_status_text(key.status),
                    key.created_at,
                    key.last_used_at,
                    key.disabled_at,
                    key.deleted_at
                ],
            )?;
        }
        self.audit(
            Some(team_id),
            Some(&key.id),
            "admin",
            "key.create",
            &key.id,
            &permissions_text(key.permissions),
        )?;
        Ok((key, secret))
    }

    pub fn set_key_status(&self, key_id: &str, status: KeyStatus) -> Result<TeamKey> {
        let stamp = now();
        let changed = {
            let db = self.lock();
            match status {
                KeyStatus::Active => db.execute(
                    "UPDATE team_keys SET status=?,disabled_at=NULL,deleted_at=NULL WHERE id=?",
                    params![key_status_text(status), key_id],
                )?,
                KeyStatus::Disabled => db.execute(
                    "UPDATE team_keys SET status=?,disabled_at=? WHERE id=? AND status<>'deleted'",
                    params![key_status_text(status), stamp, key_id],
                )?,
                KeyStatus::Deleted => db.execute(
                    "UPDATE team_keys SET status=?,deleted_at=? WHERE id=?",
                    params![key_status_text(status), stamp, key_id],
                )?,
            }
        };
        if changed == 0 {
            bail!("Key 不存在或不可变更");
        }
        let key = self.key(key_id)?.context("Key 不存在")?;
        self.audit(
            Some(&key.team_id),
            Some(key_id),
            "admin",
            "key.status",
            key_id,
            key_status_text(status),
        )?;
        Ok(key)
    }

    pub fn key(&self, key_id: &str) -> Result<Option<TeamKey>> {
        let db = self.lock();
        db.query_row(
            "SELECT id,team_id,name,prefix,digest,permissions,status,created_at,last_used_at,disabled_at,deleted_at
             FROM team_keys WHERE id=?",
            [key_id],
            |row| {
                Ok(TeamKey {
                    id: row.get(0)?,
                    team_id: row.get(1)?,
                    name: row.get(2)?,
                    prefix: row.get(3)?,
                    digest: row.get(4)?,
                    permissions: parse_permissions(&row.get::<_, String>(5)?),
                    status: parse_key_status(&row.get::<_, String>(6)?),
                    created_at: row.get(7)?,
                    last_used_at: row.get(8)?,
                    disabled_at: row.get(9)?,
                    deleted_at: row.get(10)?,
                })
            },
        )
        .optional()
        .map_err(Into::into)
    }

    /// Resolve a bearer secret to an active Team session.
    pub fn authenticate(&self, secret: &str) -> Result<Option<TeamSession>> {
        if secret.is_empty() {
            return Ok(None);
        }
        let digest = Sha256::digest(secret.as_bytes());
        // Every active key is compared, so a Team may hold many keys and each
        // one resolves to its own identity.
        let candidates = {
            let db = self.lock();
            let mut statement = db.prepare(
                "SELECT id,team_id,name,prefix,digest,permissions,status,created_at,last_used_at,disabled_at,deleted_at
                 FROM team_keys",
            )?;
            let rows = statement.query_map([], |row| {
                Ok(TeamKey {
                    id: row.get(0)?,
                    team_id: row.get(1)?,
                    name: row.get(2)?,
                    prefix: row.get(3)?,
                    digest: row.get(4)?,
                    permissions: parse_permissions(&row.get::<_, String>(5)?),
                    status: parse_key_status(&row.get::<_, String>(6)?),
                    created_at: row.get(7)?,
                    last_used_at: row.get(8)?,
                    disabled_at: row.get(9)?,
                    deleted_at: row.get(10)?,
                })
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let Some(key) = candidates
            .into_iter()
            .find(|key| bool::from(key.digest.ct_eq(digest.as_slice())))
        else {
            return Ok(None);
        };
        if key.status != KeyStatus::Active {
            return Ok(None);
        }
        let Some(team) = self.team(&key.team_id)? else {
            return Ok(None);
        };
        if team.status != TeamStatus::Active {
            return Ok(None);
        }
        {
            let db = self.lock();
            db.execute(
                "UPDATE team_keys SET last_used_at=? WHERE id=?",
                params![now(), key.id],
            )?;
        }
        Ok(Some(TeamSession {
            team_id: team.id,
            team_name: team.name,
            root: team.root,
            key_id: key.id,
            key_name: key.name,
            permissions: key.permissions,
        }))
    }

    // ----------------------------------------------------------------- jobs

    pub fn create_job(
        &self,
        team_id: &str,
        key_id: &str,
        kind: JobKind,
        logical_path: &str,
    ) -> Result<IngestionJob> {
        let job = IngestionJob {
            id: uuid::Uuid::new_v4().to_string(),
            team_id: team_id.to_owned(),
            key_id: key_id.to_owned(),
            kind,
            logical_path: logical_path.to_owned(),
            status: JobStatus::Queued,
            revision: None,
            error: None,
            created_at: now(),
            finished_at: None,
        };
        {
            let db = self.lock();
            db.execute(
                "INSERT INTO ingestion_jobs(id,team_id,key_id,kind,logical_path,status,revision,error,created_at,finished_at)
                 VALUES(?,?,?,?,?,?,?,?,?,?)",
                params![
                    job.id,
                    job.team_id,
                    job.key_id,
                    job.kind.as_str(),
                    job.logical_path,
                    job.status.as_str(),
                    job.revision,
                    job.error,
                    job.created_at,
                    job.finished_at
                ],
            )?;
        }
        Ok(job)
    }

    pub fn update_job(
        &self,
        job_id: &str,
        status: JobStatus,
        revision: Option<&str>,
        error: Option<&str>,
    ) -> Result<()> {
        let finished_at = status.finished().then(now);
        let db = self.lock();
        db.execute(
            "UPDATE ingestion_jobs SET status=?,revision=COALESCE(?,revision),error=?,finished_at=COALESCE(?,finished_at) WHERE id=?",
            params![
                status.as_str(),
                revision,
                error,
                finished_at,
                job_id
            ],
        )?;
        Ok(())
    }

    pub fn job(&self, job_id: &str) -> Result<Option<IngestionJob>> {
        let db = self.lock();
        db.query_row(
            "SELECT id,team_id,key_id,kind,logical_path,status,revision,error,created_at,finished_at FROM ingestion_jobs WHERE id=?",
            [job_id],
            |row| {
                Ok(IngestionJob {
                    id: row.get(0)?,
                    team_id: row.get(1)?,
                    key_id: row.get(2)?,
                    kind: JobKind::parse(&row.get::<_, String>(3)?),
                    logical_path: row.get(4)?,
                    status: JobStatus::parse(&row.get::<_, String>(5)?),
                    revision: row.get(6)?,
                    error: row.get(7)?,
                    created_at: row.get(8)?,
                    finished_at: row.get(9)?,
                })
            },
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn recent_jobs(&self, team_id: &str, limit: usize) -> Result<Vec<IngestionJob>> {
        let db = self.lock();
        let mut statement = db.prepare(
            "SELECT id,team_id,key_id,kind,logical_path,status,revision,error,created_at,finished_at
             FROM ingestion_jobs WHERE team_id=? ORDER BY created_at DESC LIMIT ?",
        )?;
        let rows = statement.query_map(params![team_id, limit as i64], |row| {
            Ok(IngestionJob {
                id: row.get(0)?,
                team_id: row.get(1)?,
                key_id: row.get(2)?,
                kind: JobKind::parse(&row.get::<_, String>(3)?),
                logical_path: row.get(4)?,
                status: JobStatus::parse(&row.get::<_, String>(5)?),
                revision: row.get(6)?,
                error: row.get(7)?,
                created_at: row.get(8)?,
                finished_at: row.get(9)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    // -------------------------------------------------------------- sources

    pub fn upsert_source(&self, source: &IngestSource) -> Result<()> {
        let db = self.lock();
        db.execute(
            "INSERT INTO ingest_sources(logical_path,team_id,kind,source_url,final_url,content_type,etag,last_modified,content_hash,fetched_at,status,error)
             VALUES(?,?,?,?,?,?,?,?,?,?,?,?)
             ON CONFLICT(team_id,logical_path) DO UPDATE SET
               kind=excluded.kind,source_url=excluded.source_url,final_url=excluded.final_url,
               content_type=excluded.content_type,etag=excluded.etag,last_modified=excluded.last_modified,
               content_hash=excluded.content_hash,fetched_at=excluded.fetched_at,status=excluded.status,error=excluded.error",
            params![
                source.logical_path,
                source.team_id,
                source.kind,
                source.source_url,
                source.final_url,
                source.content_type,
                source.etag,
                source.last_modified,
                source.content_hash,
                source.fetched_at,
                source.status,
                source.error
            ],
        )?;
        Ok(())
    }

    pub fn source(&self, team_id: &str, logical_path: &str) -> Result<Option<IngestSource>> {
        let db = self.lock();
        db.query_row(
            "SELECT logical_path,team_id,kind,source_url,final_url,content_type,etag,last_modified,content_hash,fetched_at,status,error
             FROM ingest_sources WHERE team_id=? AND logical_path=?",
            params![team_id, logical_path],
            |row| {
                Ok(IngestSource {
                    logical_path: row.get(0)?,
                    team_id: row.get(1)?,
                    kind: row.get(2)?,
                    source_url: row.get(3)?,
                    final_url: row.get(4)?,
                    content_type: row.get(5)?,
                    etag: row.get(6)?,
                    last_modified: row.get(7)?,
                    content_hash: row.get(8)?,
                    fetched_at: row.get(9)?,
                    status: row.get(10)?,
                    error: row.get(11)?,
                })
            },
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn remove_source(&self, team_id: &str, logical_path: &str) -> Result<()> {
        let db = self.lock();
        db.execute(
            "DELETE FROM ingest_sources WHERE team_id=? AND logical_path=?",
            params![team_id, logical_path],
        )?;
        Ok(())
    }

    // ---------------------------------------------------------------- audit

    pub fn audit(
        &self,
        team_id: Option<&str>,
        key_id: Option<&str>,
        actor: &str,
        action: &str,
        target: &str,
        detail: &str,
    ) -> Result<()> {
        let db = self.lock();
        db.execute(
            "INSERT INTO audit_log(team_id,key_id,actor,action,target,detail,created_at) VALUES(?,?,?,?,?,?,?)",
            params![team_id, key_id, actor, action, target, detail, now()],
        )?;
        Ok(())
    }

    pub fn audit_entries(
        &self,
        team_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<AuditEntry>> {
        let db = self.lock();
        let mut statement = db.prepare(
            "SELECT id,team_id,key_id,actor,action,target,detail,created_at FROM audit_log
             WHERE (?1 IS NULL OR team_id=?1) ORDER BY id DESC LIMIT ?2",
        )?;
        let rows = statement.query_map(params![team_id, limit as i64], |row| {
            Ok(AuditEntry {
                id: row.get(0)?,
                team_id: row.get(1)?,
                key_id: row.get(2)?,
                actor: row.get(3)?,
                action: row.get(4)?,
                target: row.get(5)?,
                detail: row.get(6)?,
                created_at: row.get(7)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    // ---------------------------------------------------------------- admin

    pub fn admin_password_configured(&self) -> Result<bool> {
        let db = self.lock();
        Ok(db
            .query_row("SELECT 1 FROM admin_credentials WHERE id=1", [], |_| Ok(()))
            .optional()?
            .is_some())
    }

    pub fn set_admin_password(&self, password: &str) -> Result<()> {
        if password.chars().count() < 10 {
            bail!("管理员密码至少需要 10 个字符");
        }
        if password.chars().count() > 256 {
            bail!("管理员密码不能超过 256 个字符");
        }
        let salt = random_bytes(16);
        let hash = pbkdf2(password.as_bytes(), &salt, PBKDF2_ITERATIONS);
        let db = self.lock();
        db.execute(
            "INSERT INTO admin_credentials(id,salt,iterations,hash,updated_at) VALUES(1,?,?,?,?)
             ON CONFLICT(id) DO UPDATE SET salt=excluded.salt,iterations=excluded.iterations,hash=excluded.hash,updated_at=excluded.updated_at",
            params![salt, PBKDF2_ITERATIONS as i64, hash, now()],
        )?;
        // Existing sessions are invalidated whenever the password changes.
        db.execute("DELETE FROM admin_sessions", [])?;
        Ok(())
    }

    pub fn verify_admin_password(&self, password: &str) -> Result<bool> {
        let record = {
            let db = self.lock();
            db.query_row(
                "SELECT salt,iterations,hash FROM admin_credentials WHERE id=1",
                [],
                |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, i64>(1)?, row.get::<_, Vec<u8>>(2)?)),
            )
            .optional()?
        };
        let Some((salt, iterations, expected)) = record else {
            return Ok(false);
        };
        let actual = pbkdf2(password.as_bytes(), &salt, iterations as u32);
        Ok(bool::from(actual.ct_eq(&expected)))
    }

    pub fn create_admin_session(&self) -> Result<(String, i64)> {
        let token = random_token();
        let expires_at = now() + ADMIN_SESSION_TTL_MS;
        let db = self.lock();
        db.execute(
            "INSERT INTO admin_sessions(token_hash,created_at,expires_at) VALUES(?,?,?)",
            params![session_hash(&token), now(), expires_at],
        )?;
        Ok((token, expires_at))
    }

    pub fn validate_admin_session(&self, token: &str) -> Result<bool> {
        if token.is_empty() {
            return Ok(false);
        }
        let hash = session_hash(token);
        let db = self.lock();
        let record = db
            .query_row(
                "SELECT expires_at FROM admin_sessions WHERE token_hash=?",
                [&hash],
                |row| row.get::<_, i64>(0),
            )
            .optional()?;
        Ok(match record {
            Some(expires_at) if expires_at > now() => true,
            Some(_) => {
                db.execute("DELETE FROM admin_sessions WHERE token_hash=?", [&hash])?;
                false
            }
            None => false,
        })
    }

    pub fn delete_admin_session(&self, token: &str) -> Result<()> {
        let db = self.lock();
        db.execute(
            "DELETE FROM admin_sessions WHERE token_hash=?",
            [session_hash(token)],
        )?;
        Ok(())
    }

    pub fn purge_expired_sessions(&self) -> Result<()> {
        let db = self.lock();
        db.execute("DELETE FROM admin_sessions WHERE expires_at<=?", [now()])?;
        Ok(())
    }
}

/// Cryptographically secure random bytes. `uuid` v4 draws from the OS CSPRNG.
fn random_bytes(count: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(count + 16);
    while bytes.len() < count {
        bytes.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    }
    bytes.truncate(count);
    bytes
}

fn random_token() -> String {
    random_bytes(32).iter().map(|byte| format!("{byte:02x}")).collect()
}

fn session_hash(token: &str) -> String {
    crate::store::hash(token.as_bytes())
}

/// PBKDF2-HMAC-SHA256 with a 32 byte output.
pub fn pbkdf2(password: &[u8], salt: &[u8], iterations: u32) -> Vec<u8> {
    let mut output = vec![0u8; 32];
    let mut block = Vec::with_capacity(salt.len() + 4);
    let mut previous;
    for (index, chunk) in output.chunks_mut(32).enumerate() {
        block.clear();
        block.extend_from_slice(salt);
        block.extend_from_slice(&((index + 1) as u32).to_be_bytes());
        previous = hmac_sha256(password, &block);
        let mut accumulator = previous.clone();
        for _ in 1..iterations {
            previous = hmac_sha256(password, &previous);
            for (slot, value) in accumulator.iter_mut().zip(previous.iter()) {
                *slot ^= value;
            }
        }
        chunk.copy_from_slice(&accumulator);
    }
    output
}

fn hmac_sha256(key: &[u8], message: &[u8]) -> Vec<u8> {
    const BLOCK: usize = 64;
    let mut padded = [0u8; BLOCK];
    if key.len() > BLOCK {
        padded[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        padded[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(padded.iter().map(|byte| byte ^ 0x36).collect::<Vec<u8>>());
    inner.update(message);
    let inner = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(padded.iter().map(|byte| byte ^ 0x5c).collect::<Vec<u8>>());
    outer.update(inner);
    outer.finalize().to_vec()
}

/// Administrative view helpers used by the management API.
pub fn team_info(team: &Team, key_count: usize, document_count: usize) -> TeamInfo {
    TeamInfo {
        id: team.id.clone(),
        name: team.name.clone(),
        root: team.root.to_string_lossy().into_owned(),
        status: team.status,
        created_at: team.created_at,
        updated_at: team.updated_at,
        key_count,
        document_count,
    }
}

pub fn key_info(key: &TeamKey) -> TeamKeyInfo {
    TeamKeyInfo {
        id: key.id.clone(),
        team_id: key.team_id.clone(),
        name: key.name.clone(),
        prefix: key.prefix.clone(),
        permissions: key.permissions,
        status: key.status,
        created_at: key.created_at,
        last_used_at: key.last_used_at,
        disabled_at: key.disabled_at,
        deleted_at: key.deleted_at,
    }
}

pub fn job_value(job: &IngestionJob) -> Value {
    json!({
        "job_id": job.id,
        "team_id": job.team_id,
        "kind": job.kind.as_str(),
        "logical_path": job.logical_path,
        "status": job.status.as_str(),
        "revision": job.revision,
        "error": job.error,
        "created_at": job.created_at,
        "finished_at": job.finished_at,
    })
}

/// Count indexed documents that belong to a Team working directory.
pub fn document_count(store: &crate::store::Store, root: &Path) -> usize {
    store
        .files()
        .map(|files| {
            files
                .iter()
                .filter(|file| {
                    let source = Path::new(file.source_path.as_deref().unwrap_or(&file.path));
                    source.starts_with(root)
                })
                .count()
        })
        .unwrap_or(0)
}

/// Execute one management-plane action.
pub fn act(
    control: &Control,
    service: &crate::service::Service,
    action: TeamAction,
) -> Result<Value> {
    match action {
        TeamAction::AdminStatus => Ok(json!({
            "configured": control.admin_password_configured()?,
        })),
        TeamAction::SetAdminPassword { password } => {
            control.set_admin_password(&password)?;
            Ok(json!({"updated": true}))
        }
        TeamAction::List => {
            let teams = control.list_teams()?;
            let mut values = Vec::new();
            for team in teams {
                let keys = control.list_keys(&team.id)?.len();
                let documents = crate::teams::document_count(&service.store, &team.root);
                values.push(json!(team_info(&team, keys, documents)));
            }
            Ok(json!({"teams": values}))
        }
        TeamAction::Create { name } => {
            let base = Control::team_base_dir(&service.data_dir);
            let team = control.create_team(&name, &base)?;
            // Register the Team directory as a knowledge-base root so every
            // existing and future file inside it is indexed and searchable.
            crate::indexer::add_root(&service.store, &service.scan, &team.root)?;
            Ok(json!(team_info(&team, 0, 0)))
        }
        TeamAction::Rename { id, name } => {
            control.rename_team(&id, &name)?;
            Ok(json!({"updated": true}))
        }
        TeamAction::Archive { id } => {
            control.set_team_status(&id, TeamStatus::Archived)?;
            Ok(json!({"updated": true}))
        }
        TeamAction::ListKeys { team_id } => {
            let keys = control.list_keys(&team_id)?;
            Ok(json!({"keys": keys.iter().map(key_info).collect::<Vec<_>>()}))
        }
        TeamAction::CreateKey { team_id, name, permissions } => {
            let (key, secret) = control.create_key(&team_id, &name, permissions)?;
            let mut value = serde_json::to_value(key_info(&key))?;
            value["key"] = json!(secret);
            Ok(value)
        }
        TeamAction::SetKeyStatus { key_id, status } => {
            let key = control.set_key_status(&key_id, status)?;
            Ok(json!(key_info(&key)))
        }
        TeamAction::RevokeKey { key_id } => {
            let key = control.set_key_status(&key_id, KeyStatus::Deleted)?;
            Ok(json!(key_info(&key)))
        }
        TeamAction::Audit { team_id, limit } => {
            let entries = control.audit_entries(team_id.as_deref(), limit.unwrap_or(100))?;
            Ok(json!({"entries": entries}))
        }
    }
}
