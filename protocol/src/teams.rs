//! Wire types for the Team control plane.
//!
//! A Team is a directory and permission boundary. A TeamKey is an Agent identity
//! inside one Team and carries an explicit read/write/delete grant set.
use serde::{Deserialize, Serialize};

/// Capability set granted to a TeamKey.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Permissions {
    #[serde(default)]
    pub read: bool,
    #[serde(default)]
    pub write: bool,
    #[serde(default)]
    pub delete: bool,
}

impl Permissions {
    pub const fn none() -> Self {
        Self { read: false, write: false, delete: false }
    }
    pub const fn read_only() -> Self {
        Self { read: true, write: false, delete: false }
    }
    pub const fn can_read(&self) -> bool {
        self.read
    }
    pub const fn can_write(&self) -> bool {
        self.write
    }
    pub const fn can_delete(&self) -> bool {
        self.delete
    }
    /// Every grant implies the ability to read what the key itself wrote.
    pub const fn effective_read(&self) -> bool {
        self.read || self.write || self.delete
    }
}

/// Lifecycle of a TeamKey.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum KeyStatus {
    Active,
    Disabled,
    Deleted,
}

/// Lifecycle of a Team.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TeamStatus {
    Active,
    Archived,
}

/// Management-plane operations. These are never reachable through MCP.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum TeamAction {
    /// Report whether an administrator password has been configured.
    AdminStatus,
    /// Set or rotate the administrator password. Local bootstrap only.
    SetAdminPassword { password: String },
    List,
    Create { name: String },
    Rename { id: String, name: String },
    Archive { id: String },
    ListKeys { team_id: String },
    CreateKey { team_id: String, name: String, permissions: Permissions },
    SetKeyStatus { key_id: String, status: KeyStatus },
    RevokeKey { key_id: String },
    Audit { team_id: Option<String>, limit: Option<usize> },
}

/// Public view of a Team.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TeamInfo {
    pub id: String,
    pub name: String,
    pub root: String,
    pub status: TeamStatus,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(default)]
    pub key_count: usize,
    #[serde(default)]
    pub document_count: usize,
}

/// Public view of a TeamKey. The secret is never part of this structure.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TeamKeyInfo {
    pub id: String,
    pub team_id: String,
    pub name: String,
    pub prefix: String,
    pub permissions: Permissions,
    pub status: KeyStatus,
    pub created_at: i64,
    #[serde(default)]
    pub last_used_at: Option<i64>,
    #[serde(default)]
    pub disabled_at: Option<i64>,
    #[serde(default)]
    pub deleted_at: Option<i64>,
}

/// One audit trail entry.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AuditEntry {
    pub id: i64,
    pub team_id: Option<String>,
    pub key_id: Option<String>,
    pub actor: String,
    pub action: String,
    pub target: String,
    #[serde(default)]
    pub detail: String,
    pub created_at: i64,
}
