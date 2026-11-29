// neo-local
use crate::{db::Database, error::AppResult};
use sea_orm::{ConnectionTrait, DatabaseBackend, QueryResult, Statement, TransactionTrait, Value};

pub const KIND_CURRENT: &str = "current";
pub const KIND_HISTORY: &str = "history";

/// One saved snapshot row. `json` is a serialized `ProfileSnapshot`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotRow {
    pub id: i64,
    pub profile_key: String,
    pub kind: String,
    pub taken_at_ms: i64,
    pub json: String,
}

impl SnapshotRow {
    fn from_row(row: &QueryResult) -> AppResult<Self> {
        Ok(Self {
            id: row.try_get("", "id")?,
            profile_key: row.try_get("", "profile_key")?,
            kind: row.try_get("", "kind")?,
            taken_at_ms: row.try_get("", "taken_at_ms")?,
            json: row.try_get("", "json")?,
        })
    }
}

const COLUMNS: &str = "id, profile_key, kind, taken_at_ms, json";

/// The tab keeper's saved windows: one `current` row and a short `history` per browser profile.
#[derive(Clone)]
pub struct TabSnapshotsRepository {
    db: Database,
}

impl TabSnapshotsRepository {
    #[must_use]
    pub fn new(db: Database) -> Self {
        Self { db }
    }

    pub async fn current(&self, profile: &str) -> AppResult<Option<SnapshotRow>> {
        let row = self
            .db
            .connection()
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                format!("SELECT {COLUMNS} FROM tab_snapshots WHERE profile_key = ? AND kind = ?"),
                [Value::from(profile.to_string()), Value::from(KIND_CURRENT)],
            ))
            .await?;
        row.as_ref().map(SnapshotRow::from_row).transpose()
    }

    /// History rows of a profile, newest first.
    pub async fn history(&self, profile: &str, limit: i64) -> AppResult<Vec<SnapshotRow>> {
        let rows = self
            .db
            .connection()
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                format!(
                    "SELECT {COLUMNS} FROM tab_snapshots WHERE profile_key = ? AND kind = ? \
                     ORDER BY taken_at_ms DESC, id DESC LIMIT ?"
                ),
                [
                    Value::from(profile.to_string()),
                    Value::from(KIND_HISTORY),
                    Value::from(limit),
                ],
            ))
            .await?;
        rows.iter().map(SnapshotRow::from_row).collect()
    }

    pub async fn get(&self, id: i64) -> AppResult<Option<SnapshotRow>> {
        let row = self
            .db
            .connection()
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                format!("SELECT {COLUMNS} FROM tab_snapshots WHERE id = ?"),
                [Value::from(id)],
            ))
            .await?;
        row.as_ref().map(SnapshotRow::from_row).transpose()
    }

    /// Profiles that have a saved current snapshot.
    pub async fn profiles(&self) -> AppResult<Vec<String>> {
        let rows = self
            .db
            .connection()
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                "SELECT DISTINCT profile_key FROM tab_snapshots WHERE kind = ? ORDER BY profile_key",
                [Value::from(KIND_CURRENT)],
            ))
            .await?;
        rows.iter()
            .map(|row| Ok(row.try_get("", "profile_key")?))
            .collect()
    }

    pub async fn count(&self) -> AppResult<i64> {
        let row = self
            .db
            .connection()
            .query_one(Statement::from_string(
                DatabaseBackend::Sqlite,
                "SELECT COUNT(*) AS n FROM tab_snapshots",
            ))
            .await?;
        match row {
            Some(row) => Ok(row.try_get("", "n")?),
            None => Ok(0),
        }
    }

    pub async fn meta(&self, key: &str) -> AppResult<Option<String>> {
        let row = self
            .db
            .connection()
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                "SELECT value FROM tab_keeper_meta WHERE key = ?",
                [Value::from(key.to_string())],
            ))
            .await?;
        row.map(|row| Ok(row.try_get("", "value")?)).transpose()
    }

    pub async fn set_meta(&self, key: &str, value: &str) -> AppResult<()> {
        self.db
            .connection()
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                "INSERT INTO tab_keeper_meta (key, value) VALUES (?, ?) \
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                [Value::from(key.to_string()), Value::from(value.to_string())],
            ))
            .await?;
        Ok(())
    }

    /// Replaces the profile's current snapshot. With `push_history_at_ms` set, the snapshot being
    /// replaced first moves to history, `last_push_ms:<profile>` is set to that time, and history
    /// is cut to `history_max` entries. All in one transaction.
    pub async fn replace_current(
        &self,
        profile: &str,
        taken_at_ms: i64,
        json: &str,
        push_history_at_ms: Option<i64>,
        history_max: i64,
    ) -> AppResult<()> {
        let txn = self.db.connection().begin().await?;
        let sql = |sql: &str, values: Vec<Value>| {
            Statement::from_sql_and_values(DatabaseBackend::Sqlite, sql, values)
        };
        let profile_value = || Value::from(profile.to_string());
        if let Some(pushed_at) = push_history_at_ms {
            txn.execute(sql(
                "INSERT INTO tab_snapshots (profile_key, kind, taken_at_ms, json) \
                 SELECT profile_key, ?, taken_at_ms, json FROM tab_snapshots \
                 WHERE profile_key = ? AND kind = ?",
                vec![
                    Value::from(KIND_HISTORY),
                    profile_value(),
                    Value::from(KIND_CURRENT),
                ],
            ))
            .await?;
            txn.execute(sql(
                "DELETE FROM tab_snapshots WHERE profile_key = ? AND kind = ? AND id NOT IN ( \
                 SELECT id FROM tab_snapshots WHERE profile_key = ? AND kind = ? \
                 ORDER BY taken_at_ms DESC, id DESC LIMIT ?)",
                vec![
                    profile_value(),
                    Value::from(KIND_HISTORY),
                    profile_value(),
                    Value::from(KIND_HISTORY),
                    Value::from(history_max),
                ],
            ))
            .await?;
            txn.execute(sql(
                "INSERT INTO tab_keeper_meta (key, value) VALUES (?, ?) \
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                vec![
                    Value::from(format!("last_push_ms:{profile}")),
                    Value::from(pushed_at.to_string()),
                ],
            ))
            .await?;
        }
        txn.execute(sql(
            "DELETE FROM tab_snapshots WHERE profile_key = ? AND kind = ?",
            vec![profile_value(), Value::from(KIND_CURRENT)],
        ))
        .await?;
        txn.execute(sql(
            "INSERT INTO tab_snapshots (profile_key, kind, taken_at_ms, json) VALUES (?, ?, ?, ?)",
            vec![
                profile_value(),
                Value::from(KIND_CURRENT),
                Value::from(taken_at_ms),
                Value::from(json.to_string()),
            ],
        ))
        .await?;
        txn.commit().await?;
        Ok(())
    }

    /// Every saved row, oldest first.
    pub async fn all_rows(&self) -> AppResult<Vec<SnapshotRow>> {
        let rows = self
            .db
            .connection()
            .query_all(Statement::from_string(
                DatabaseBackend::Sqlite,
                format!("SELECT {COLUMNS} FROM tab_snapshots ORDER BY taken_at_ms, id"),
            ))
            .await?;
        rows.iter().map(SnapshotRow::from_row).collect()
    }

    /// Replaces every row of `sources` (and of `target`) with `rows`, all under `target`: `(kind,
    /// taken_at_ms, json)`. The `last_push_ms:<source>` entries go, and `last_push_ms:<target>`
    /// becomes `last_push_ms`. One transaction.
    pub async fn merge_profiles(
        &self,
        sources: &[String],
        target: &str,
        rows: &[(String, i64, String)],
        last_push_ms: Option<i64>,
    ) -> AppResult<()> {
        let txn = self.db.connection().begin().await?;
        let sql = |sql: &str, values: Vec<Value>| {
            Statement::from_sql_and_values(DatabaseBackend::Sqlite, sql, values)
        };
        for key in sources.iter().map(String::as_str).chain([target]) {
            txn.execute(sql(
                "DELETE FROM tab_snapshots WHERE profile_key = ?",
                vec![Value::from(key.to_string())],
            ))
            .await?;
        }
        for (kind, taken_at_ms, json) in rows {
            txn.execute(sql(
                "INSERT INTO tab_snapshots (profile_key, kind, taken_at_ms, json) VALUES (?, ?, ?, ?)",
                vec![
                    Value::from(target.to_string()),
                    Value::from(kind.clone()),
                    Value::from(*taken_at_ms),
                    Value::from(json.clone()),
                ],
            ))
            .await?;
        }
        for key in sources {
            txn.execute(sql(
                "DELETE FROM tab_keeper_meta WHERE key = ?",
                vec![Value::from(format!("last_push_ms:{key}"))],
            ))
            .await?;
        }
        if let Some(at) = last_push_ms {
            txn.execute(sql(
                "INSERT INTO tab_keeper_meta (key, value) VALUES (?, ?) \
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                vec![
                    Value::from(format!("last_push_ms:{target}")),
                    Value::from(at.to_string()),
                ],
            ))
            .await?;
        }
        txn.commit().await?;
        Ok(())
    }

    /// Adds a history row as is. Used by the one-time import.
    pub async fn insert_history(
        &self,
        profile: &str,
        taken_at_ms: i64,
        json: &str,
    ) -> AppResult<i64> {
        let result = self
            .db
            .connection()
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                "INSERT INTO tab_snapshots (profile_key, kind, taken_at_ms, json) VALUES (?, ?, ?, ?)",
                [
                    Value::from(profile.to_string()),
                    Value::from(KIND_HISTORY),
                    Value::from(taken_at_ms),
                    Value::from(json.to_string()),
                ],
            ))
            .await?;
        Ok(i64::try_from(result.last_insert_id()).unwrap_or(0))
    }
}
