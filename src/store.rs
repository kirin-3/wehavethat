//! Keeps every vector ever computed in one SQLite file, by a hash of the code it is for.
//! Repos, branches and worktrees share it, so the same code is never embedded twice.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use rusqlite::{Connection, TransactionBehavior, params};

use crate::embed::DIMS;
use crate::parse::Hash;

pub type Vector = Arc<[f32]>;

/// Vectors nobody asked for in this many days are dropped.
const KEEP_DAYS: i64 = 90;

pub struct Store {
    db: Connection,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let db =
            Connection::open(path).with_context(|| format!("could not open {}", path.display()))?;
        db.busy_timeout(Duration::from_secs(10))?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.pragma_update(None, "synchronous", "NORMAL")?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS vectors (
                key BLOB PRIMARY KEY, vec BLOB NOT NULL, used INTEGER NOT NULL
            ) WITHOUT ROWID",
        )?;
        Ok(Self { db })
    }

    /// The stored vectors among these keys.
    pub fn get(&mut self, keys: &[Hash]) -> Result<HashMap<Hash, Vector>> {
        let today = today();
        let mut found = HashMap::with_capacity(keys.len());
        let mut old = vec![];
        {
            let mut select = self
                .db
                .prepare_cached("SELECT vec, used FROM vectors WHERE key = ?")?;
            for key in keys {
                let mut rows = select.query(params![key])?;
                let Some(row) = rows.next()? else { continue };
                let bytes = row.get_ref(0)?.as_blob()?;
                if bytes.len() != DIMS * 4 {
                    continue;
                }
                let numbers = bytes.as_chunks::<4>().0.iter();
                found.insert(*key, numbers.map(|b| f32::from_le_bytes(*b)).collect());
                // Once a week is enough to know what is still in use.
                if row.get::<_, i64>(1)? < today - 7 {
                    old.push(key);
                }
            }
        }
        // If another process is writing right now, the next time is early enough.
        let _ = self.touch(&old, today);
        Ok(found)
    }

    fn touch(&mut self, keys: &[&Hash], today: i64) -> rusqlite::Result<()> {
        if keys.is_empty() {
            return Ok(());
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        for key in keys {
            tx.prepare_cached("UPDATE vectors SET used = ? WHERE key = ?")?
                .execute(params![today, key])?;
        }
        tx.commit()
    }

    pub fn put(&mut self, items: &[(Hash, Vector)]) -> Result<()> {
        let today = today();
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut insert =
                tx.prepare_cached("INSERT OR REPLACE INTO vectors VALUES (?, ?, ?)")?;
            for (key, vec) in items {
                let bytes: Vec<u8> = vec.iter().flat_map(|x| x.to_le_bytes()).collect();
                insert.execute(params![key, bytes, today])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn drop_unused(&self) -> Result<()> {
        self.db.execute(
            "DELETE FROM vectors WHERE used < ?",
            params![today() - KEEP_DAYS],
        )?;
        Ok(())
    }
}

fn today() -> i64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.unwrap_or_default().as_secs() as i64 / 86_400
}
