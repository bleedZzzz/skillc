//! Embedded persistence for `skillc` promoted skills and recorded traces.
//!
//! [`SkillStore`] is a pure, synchronous wrapper around a `redb` database —
//! an ACID embedded key-value store with zero C dependencies — holding two
//! typed tables:
//!
//! - **skills**, keyed by the structural BLAKE3 hash: the verified artifact
//!   (`skillc_verify::VerifiedSkill` payload: Wasm bytes, digest, SSA
//!   function, capability allowlist, run/fuel stats), promotion metadata
//!   (`name`, `promoted_at_unix`), and runtime telemetry (`hit_count`,
//!   `deopt_count`, `last_used_unix`).
//! - **traces**, keyed by the structural hash: an append-only audit log of
//!   the recorded `skillc_miner::Trace` runs behind each skill, each stamped
//!   with its own timestamp and hash for offline inspection.
//!
//! Integrity is enforced fail-closed in both directions: [`SkillStore::
//! promote_skill`] refuses to write unless `blake3(wasm_bytes)` matches the
//! supplied `wasm_hash`, and [`SkillStore::load_skill`] re-hashes the stored
//! bytes on every read, so a single corrupted or tampered byte on disk
//! surfaces as [`StoreError::IntegrityMismatch`] instead of ever reaching
//! the sandbox.
//!
//! All writes are atomic single `redb` transactions.

#![forbid(unsafe_code)]

use redb::{Database, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};
use skillc_miner::Trace;
use skillc_verify::VerifiedSkill;
use std::collections::BTreeSet;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// Promoted skills, keyed by canonical structural-hash hex.
const SKILLS: TableDefinition<&str, &[u8]> = TableDefinition::new("skills");
/// Append-only trace audit logs, keyed by canonical structural-hash hex.
const TRACES: TableDefinition<&str, &[u8]> = TableDefinition::new("traces");

/// A promoted skill as persisted: verified artifact, metadata, telemetry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SkillRecord {
    /// The raw `.wasm` bytes.
    pub wasm_bytes: Vec<u8>,
    /// Hex BLAKE3 digest of `wasm_bytes`, re-verified on every read.
    pub wasm_hash: String,
    /// The synthesized SSA function the skill was compiled from.
    pub function: skillc_ir::Function,
    /// The exact `(server, tool)` capability allowlist.
    pub allowed_tools: BTreeSet<(String, String)>,
    /// How many recorded traces were replayed successfully at verification.
    pub verified_runs: usize,
    /// The highest fuel consumption observed across the verification runs.
    pub max_fuel_used: u64,
    /// Optional human-readable name given at promotion.
    pub name: Option<String>,
    /// Unix seconds at promotion.
    pub promoted_at_unix: u64,
    /// Runtime telemetry, updated by [`SkillStore::record_execution`].
    pub hit_count: u64,
    pub deopt_count: u64,
    pub last_used_unix: Option<u64>,
}

/// Lightweight summary from [`SkillStore::list_skills`]: no Wasm bytes or
/// function bodies are decoded into it.
#[derive(Debug, Clone, PartialEq)]
pub struct SkillSummary {
    /// Canonical structural-hash hex (the table key).
    pub structural_hash: String,
    pub name: Option<String>,
    pub allowed_tools: BTreeSet<(String, String)>,
    pub verified_runs: usize,
    pub hit_count: u64,
    pub deopt_count: u64,
    pub last_used_unix: Option<u64>,
}

/// One appended trace with its audit stamp.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TraceRecord {
    /// Unix seconds at append time.
    pub recorded_at_unix: u64,
    /// The cluster's structural hash at append time, redundantly stored
    /// inside the record for auditability when records are exported.
    pub structural_hash: String,
    pub trace: Trace,
}

/// Maximum recorded traces retained per skill: the append-only audit log is
/// capped so sustained traffic cannot grow the database without bound; the
/// oldest records beyond the cap are dropped.
pub const MAX_TRACES_PER_SKILL: usize = 100;

/// Why a store operation failed.
#[derive(Debug)]
pub enum StoreError {
    /// redb storage failure (open, transaction, table access, commit).
    Db(String),
    /// Filesystem failure on the database file.
    Io(std::io::Error),
    /// The key does not exist.
    NotFound,
    /// A stored record failed to decode from MessagePack.
    Corrupt(String),
    /// A given structural hash is not a valid BLAKE3 hex digest.
    InvalidHash(String),
    /// `promote_skill` refused the write: `blake3(wasm_bytes)` did not
    /// match the supplied `wasm_hash`.
    HashMismatch { stored: String, computed: String },
    /// `load_skill` failed closed: the stored bytes no longer hash to the
    /// recorded digest — corrupted or tampered with on disk.
    IntegrityMismatch { stored: String, computed: String },
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Db(detail) => write!(f, "database error: {detail}"),
            Self::Io(error) => write!(f, "database file error: {error}"),
            Self::NotFound => write!(f, "no such key"),
            Self::Corrupt(detail) => write!(f, "stored record is corrupt: {detail}"),
            Self::InvalidHash(hash) => write!(f, "not a valid BLAKE3 hex hash: {hash}"),
            Self::HashMismatch { stored, computed } => {
                write!(
                    f,
                    "wasm hash mismatch: recorded {stored}, computed {computed}"
                )
            }
            Self::IntegrityMismatch { stored, computed } => {
                write!(
                    f,
                    "integrity check failed: stored bytes hash to {computed}, recorded {stored}"
                )
            }
        }
    }
}

impl std::error::Error for StoreError {}

fn db(error: impl std::fmt::Display) -> StoreError {
    StoreError::Db(error.to_string())
}

fn encode<T: Serialize>(value: &T) -> Vec<u8> {
    rmp_serde::to_vec(value).expect("MessagePack encoding of in-memory values cannot fail")
}

fn decode<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, StoreError> {
    rmp_serde::from_slice(bytes).map_err(|error| StoreError::Corrupt(error.to_string()))
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock before epoch")
        .as_secs()
}

/// Canonicalize a user-supplied hash: parse as BLAKE3 hex, re-emit lowercase.
fn canonical_hash(hash: &str) -> Result<String, StoreError> {
    let parsed =
        blake3::Hash::from_hex(hash).map_err(|_| StoreError::InvalidHash(hash.to_owned()))?;
    Ok(parsed.to_hex().to_string())
}

/// Embedded store over one `redb` database file.
pub struct SkillStore {
    db: Database,
}

impl SkillStore {
    /// Open (creating if absent) the database file and its tables.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let db = Database::create(path).map_err(db)?;
        Self::init(db)
    }

    fn init(database: Database) -> Result<Self, StoreError> {
        let txn = database.begin_write().map_err(db)?;
        txn.open_table(SKILLS).map_err(db)?;
        txn.open_table(TRACES).map_err(db)?;
        txn.commit().map_err(db)?;
        Ok(Self { db: database })
    }

    /// Persist a verified skill in one atomic transaction.
    ///
    /// Fails with [`StoreError::HashMismatch`] unless
    /// `blake3(skill.wasm_bytes) == skill.wasm_hash`. Re-promoting an
    /// existing hash updates the artifact in place while preserving the
    /// accumulated telemetry; the name is replaced when `name` is given,
    /// otherwise the existing name is kept.
    pub fn promote_skill(
        &self,
        skill: &VerifiedSkill,
        name: Option<&str>,
    ) -> Result<(), StoreError> {
        let computed = blake3::hash(&skill.wasm_bytes);
        if computed != skill.wasm_hash {
            return Err(StoreError::HashMismatch {
                stored: skill.wasm_hash.to_hex().to_string(),
                computed: computed.to_hex().to_string(),
            });
        }
        let key = skill.structural_hash.to_hex().to_string();
        let txn = self.db.begin_write().map_err(db)?;
        {
            let mut table = txn.open_table(SKILLS).map_err(db)?;
            let previous: Option<SkillRecord> = table
                .get(key.as_str())
                .map_err(db)?
                .map(|guard| decode(guard.value()))
                .transpose()?;
            let (hit_count, deopt_count, last_used_unix, existing_name) = previous
                .map(|record| {
                    (
                        record.hit_count,
                        record.deopt_count,
                        record.last_used_unix,
                        record.name,
                    )
                })
                .unwrap_or((0, 0, None, None));
            let record = SkillRecord {
                wasm_bytes: skill.wasm_bytes.clone(),
                wasm_hash: skill.wasm_hash.to_hex().to_string(),
                function: skill.function.clone(),
                allowed_tools: skill.allowed_tools.clone(),
                verified_runs: skill.verified_runs,
                max_fuel_used: skill.max_fuel_used,
                name: name.map(str::to_owned).or(existing_name),
                promoted_at_unix: now_unix(),
                hit_count,
                deopt_count,
                last_used_unix,
            };
            table
                .insert(key.as_str(), encode(&record).as_slice())
                .map_err(db)?;
        }
        txn.commit().map_err(db)?;
        Ok(())
    }

    /// Load one promoted skill, failing closed on any integrity breach.
    ///
    /// The stored `wasm_bytes` are re-hashed with BLAKE3 and compared
    /// against the recorded `wasm_hash` before the record is returned;
    /// a single corrupted or tampered byte yields
    /// [`StoreError::IntegrityMismatch`] instead of ever reaching the sandbox.
    pub fn load_skill(&self, structural_hash: &str) -> Result<SkillRecord, StoreError> {
        let key = canonical_hash(structural_hash)?;
        let txn = self.db.begin_read().map_err(db)?;
        let table = txn.open_table(SKILLS).map_err(db)?;
        let Some(guard) = table.get(key.as_str()).map_err(db)? else {
            return Err(StoreError::NotFound);
        };
        let record: SkillRecord = decode(guard.value())?;
        let computed = blake3::hash(&record.wasm_bytes);
        if computed.to_hex().as_str() != record.wasm_hash {
            return Err(StoreError::IntegrityMismatch {
                stored: record.wasm_hash.clone(),
                computed: computed.to_hex().to_string(),
            });
        }
        Ok(record)
    }

    /// Every promoted skill as a lightweight summary — no Wasm bytes or
    /// function bodies are loaded.
    pub fn list_skills(&self) -> Result<Vec<SkillSummary>, StoreError> {
        let txn = self.db.begin_read().map_err(db)?;
        let table = txn.open_table(SKILLS).map_err(db)?;
        let mut summaries = Vec::new();
        for entry in table.iter().map_err(db)? {
            let (key, value) = entry.map_err(db)?;
            let record: SkillRecord = decode(value.value())?;
            summaries.push(SkillSummary {
                structural_hash: key.value().to_owned(),
                name: record.name,
                allowed_tools: record.allowed_tools,
                verified_runs: record.verified_runs,
                hit_count: record.hit_count,
                deopt_count: record.deopt_count,
                last_used_unix: record.last_used_unix,
            });
        }
        Ok(summaries)
    }

    /// Count one execution of the skill — a hit or a deopt — and stamp
    /// `last_used_unix`, atomically. [`StoreError::NotFound`] for unknown
    /// hashes.
    pub fn record_execution(&self, structural_hash: &str, deopted: bool) -> Result<(), StoreError> {
        let key = canonical_hash(structural_hash)?;
        let txn = self.db.begin_write().map_err(db)?;
        {
            let mut table = txn.open_table(SKILLS).map_err(db)?;
            let Some(guard) = table.get(key.as_str()).map_err(db)? else {
                return Err(StoreError::NotFound);
            };
            let mut record: SkillRecord = decode(guard.value())?;
            // The guard borrows the table; release it before the write-back.
            drop(guard);
            if deopted {
                record.deopt_count += 1;
            } else {
                record.hit_count += 1;
            }
            record.last_used_unix = Some(now_unix());
            table
                .insert(key.as_str(), encode(&record).as_slice())
                .map_err(db)?;
        }
        txn.commit().map_err(db)?;
        Ok(())
    }

    /// Delete a promoted skill and its recorded trace log. [`StoreError::
    /// NotFound`] if absent. Traces are purged with the skill so a revoked
    /// skill leaves no unbounded, uncapped history behind.
    pub fn revoke_skill(&self, structural_hash: &str) -> Result<(), StoreError> {
        let key = canonical_hash(structural_hash)?;
        let txn = self.db.begin_write().map_err(db)?;
        {
            let mut table = txn.open_table(SKILLS).map_err(db)?;
            if table.remove(key.as_str()).map_err(db)?.is_none() {
                return Err(StoreError::NotFound);
            }
            // Purge the trace audit log with the skill.
            txn.open_table(TRACES)
                .map_err(db)?
                .remove(key.as_str())
                .map_err(db)?;
        }
        txn.commit().map_err(db)?;
        Ok(())
    }

    /// Append one recorded trace to the skill's audit log in one atomic
    /// transaction.
    pub fn append_trace(&self, structural_hash: &str, trace: &Trace) -> Result<(), StoreError> {
        let key = canonical_hash(structural_hash)?;
        let txn = self.db.begin_write().map_err(db)?;
        {
            let mut table = txn.open_table(TRACES).map_err(db)?;
            let mut records: Vec<TraceRecord> = table
                .get(key.as_str())
                .map_err(db)?
                .map(|guard| decode(guard.value()))
                .transpose()?
                .unwrap_or_default();
            records.push(TraceRecord {
                recorded_at_unix: now_unix(),
                structural_hash: key.clone(),
                trace: trace.clone(),
            });
            // Cap the log per hash: drop the oldest records beyond the cap.
            if records.len() > MAX_TRACES_PER_SKILL {
                let excess = records.len() - MAX_TRACES_PER_SKILL;
                records.drain(..excess);
            }
            table
                .insert(key.as_str(), encode(&records).as_slice())
                .map_err(db)?;
        }
        txn.commit().map_err(db)?;
        Ok(())
    }

    /// The skill's recorded traces, oldest first, at most the `limit` most
    /// recent ones. An unknown hash yields an empty log.
    pub fn list_traces(
        &self,
        structural_hash: &str,
        limit: usize,
    ) -> Result<Vec<TraceRecord>, StoreError> {
        let key = canonical_hash(structural_hash)?;
        let txn = self.db.begin_read().map_err(db)?;
        let table = txn.open_table(TRACES).map_err(db)?;
        let records: Vec<TraceRecord> = table
            .get(key.as_str())
            .map_err(db)?
            .map(|guard| decode(guard.value()))
            .transpose()?
            .unwrap_or_default();
        let start = records.len().saturating_sub(limit);
        Ok(records[start..].to_vec())
    }
}

#[cfg(test)]
impl SkillStore {
    /// A temp-file-backed store for tests. The caller drops the `TempDir`
    /// last so the database file outlives the store.
    fn ephemeral() -> (tempfile::TempDir, Self) {
        let dir = tempfile::tempdir().expect("tempdir creation cannot fail");
        let store =
            Self::open(dir.path().join("skills.redb")).expect("ephemeral store cannot fail");
        (dir, store)
    }
}

#[cfg(test)]
mod tests;
