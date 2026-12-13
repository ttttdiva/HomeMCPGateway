//! 既存の手動登録ツール・旧版と共用する SQLite 形式。
//! コードと同意の消費、発行、失効はそれぞれ一つの即時トランザクション内で行う。

use anyhow::Result;
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde_json::Value;
use std::{
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub(super) fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

pub(super) fn transaction<R>(path: &Path, f: impl FnOnce(&Connection) -> Result<R>) -> Result<R> {
    let mut conn =
        Connection::open_with_flags(path, OpenFlags::default() | OpenFlags::SQLITE_OPEN_NOFOLLOW)?;
    conn.busy_timeout(Duration::from_secs(10))?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let result = f(&tx)?;
    tx.commit()?;
    Ok(result)
}

pub(super) fn init(path: &Path, revoke_all: bool) -> Result<()> {
    transaction(path, |db| {
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS oauth (
            kind TEXT NOT NULL, key TEXT NOT NULL, payload TEXT NOT NULL,
            expires INTEGER NOT NULL, family TEXT NOT NULL, PRIMARY KEY (kind, key));
            CREATE INDEX IF NOT EXISTS oauth_family ON oauth(family);",
        )?;
        if revoke_all {
            db.execute("DELETE FROM oauth", [])?;
        }
        Ok(())
    })
}

pub(super) fn lookup(db: &Connection, kind: &str, key: &str) -> Result<Option<(Value, String)>> {
    let row = db
        .query_row(
            "SELECT payload, family FROM oauth WHERE kind=? AND key=? AND (expires=0 OR expires>?)",
            params![kind, key, now()],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?;
    row.map(|(payload, family)| Ok((serde_json::from_str(&payload)?, family)))
        .transpose()
}

pub(super) fn save(
    db: &Connection,
    kind: &str,
    key: &str,
    payload: &Value,
    expires: i64,
    family: &str,
) -> Result<()> {
    db.execute(
        "INSERT INTO oauth(kind,key,payload,expires,family) VALUES(?,?,?,?,?)
        ON CONFLICT(kind,key) DO UPDATE SET payload=excluded.payload,
        expires=excluded.expires, family=excluded.family",
        params![kind, key, serde_json::to_string(payload)?, expires, family],
    )?;
    Ok(())
}

pub(super) fn prune(db: &Connection) -> Result<()> {
    db.execute("DELETE FROM oauth WHERE expires>0 AND expires<=?", [now()])?;
    Ok(())
}

pub(super) fn at_limit(db: &Connection, kind: &str) -> Result<bool> {
    prune(db)?;
    Ok(db.query_row(
        "SELECT COUNT(*)>=256 FROM oauth WHERE kind=? AND expires>0",
        [kind],
        |r| r.get(0),
    )?)
}
