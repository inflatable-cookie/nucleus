use rusqlite::{OptionalExtension, params};
use serde::Serialize;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::{Store, StoreError};

pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS mcp_tokens (
 id TEXT PRIMARY KEY, name TEXT NOT NULL, token_hash BLOB NOT NULL,
 created_at_ms INTEGER NOT NULL, last_used_at_ms INTEGER, revoked_at_ms INTEGER
) STRICT;
CREATE UNIQUE INDEX IF NOT EXISTS mcp_tokens_active_name ON mcp_tokens(name) WHERE revoked_at_ms IS NULL;";

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpToken {
    pub id: String,
    pub name: String,
    pub created_at_ms: i64,
    pub last_used_at_ms: Option<i64>,
    pub revoked_at_ms: Option<i64>,
}

#[derive(Serialize)]
pub struct CreatedMcpToken {
    #[serde(flatten)]
    pub metadata: McpToken,
    pub token: String,
}

fn row(row: &rusqlite::Row<'_>) -> rusqlite::Result<McpToken> {
    Ok(McpToken {
        id: row.get(0)?,
        name: row.get(1)?,
        created_at_ms: row.get(2)?,
        last_used_at_ms: row.get(3)?,
        revoked_at_ms: row.get(4)?,
    })
}

impl Store {
    /// Create a named token and return its plaintext once.
    ///
    /// # Errors
    /// Returns an error for an invalid or duplicate name, entropy failure, or database failure.
    pub fn create_mcp_token(&self, name: &str, now: i64) -> Result<CreatedMcpToken, StoreError> {
        let name = name.trim();
        if name.is_empty() {
            return Err(StoreError::PlanningInput(
                crate::planning::INVALID_PLANNING_INPUT,
            ));
        }
        let mut random = [0u8; 32];
        getrandom::fill(&mut random).map_err(|_| StoreError::McpTokenEntropy)?;
        let token = format!("nmcp_{}", hex::encode(random));
        let id = uuid::Uuid::new_v4().to_string();
        let hash = Sha256::digest(token.as_bytes());
        self.connection
            .execute(
                "INSERT INTO mcp_tokens(id,name,token_hash,created_at_ms) VALUES (?1,?2,?3,?4)",
                params![id, name, hash.as_slice(), now],
            )
            .map_err(|error| match error {
                rusqlite::Error::SqliteFailure(ref code, _)
                    if code.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE =>
                {
                    StoreError::McpTokenNameConflict
                }
                other => StoreError::Sqlite(other),
            })?;
        Ok(CreatedMcpToken {
            metadata: McpToken {
                id,
                name: name.into(),
                created_at_ms: now,
                last_used_at_ms: None,
                revoked_at_ms: None,
            },
            token,
        })
    }
    /// List token metadata without credentials.
    ///
    /// # Errors
    /// Returns an error if the database cannot be read.
    pub fn list_mcp_tokens(&self) -> Result<Vec<McpToken>, StoreError> {
        let mut query = self.connection.prepare("SELECT id,name,created_at_ms,last_used_at_ms,revoked_at_ms FROM mcp_tokens ORDER BY created_at_ms,id")?;
        Ok(query.query_map([], row)?.collect::<Result<_, _>>()?)
    }
    /// Verify a token and record its use.
    ///
    /// # Errors
    /// Returns an error if the database cannot be read or updated.
    pub fn authenticate_mcp_token(
        &self,
        token: &str,
        now: i64,
    ) -> Result<Option<McpToken>, StoreError> {
        let hash = Sha256::digest(token.as_bytes());
        let mut query = self.connection.prepare("SELECT id,name,created_at_ms,last_used_at_ms,revoked_at_ms,token_hash FROM mcp_tokens WHERE revoked_at_ms IS NULL")?;
        let mut rows = query.query([])?;
        let mut found = None;
        while let Some(r) = rows.next()? {
            let stored: Vec<u8> = r.get(5)?;
            if bool::from(hash.as_slice().ct_eq(&stored)) {
                found = Some(row(r)?);
            }
        }
        drop(rows);
        drop(query);
        if let Some(ref mut token) = found {
            let changed = self.connection.execute(
                "UPDATE mcp_tokens SET last_used_at_ms=?1 WHERE id=?2 AND revoked_at_ms IS NULL",
                params![now, token.id],
            )?;
            if changed == 0 {
                return Ok(None);
            }
            token.last_used_at_ms = Some(now);
        }
        Ok(found)
    }
    /// Revoke an active token by ID or name.
    ///
    /// # Errors
    /// Returns an error if the database cannot be read or updated.
    pub fn revoke_mcp_token(
        &self,
        reference: &str,
        now: i64,
    ) -> Result<Option<McpToken>, StoreError> {
        let id: Option<String> = self.connection.query_row("SELECT id FROM mcp_tokens WHERE revoked_at_ms IS NULL AND (id=?1 OR name=?1) ORDER BY (id=?1) DESC LIMIT 1", [reference], |r| r.get(0)).optional()?;
        let Some(id) = id else {
            return Ok(None);
        };
        self.connection.execute(
            "UPDATE mcp_tokens SET revoked_at_ms=?1 WHERE id=?2 AND revoked_at_ms IS NULL",
            params![now, id],
        )?;
        Ok(self.connection.query_row("SELECT id,name,created_at_ms,last_used_at_ms,revoked_at_ms FROM mcp_tokens WHERE id=?1", [id], row).optional()?)
    }
}
