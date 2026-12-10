//! `skillc` CLI implementation.
//!
//! Everything the thin `main.rs` dispatches to lives here in a library crate
//! so integration tests can drive the exact same code paths, including the
//! self-contained `demo` showcase.

#![forbid(unsafe_code)]

pub mod demo;
pub mod wrap;

use skillc_ir::{Function, IrOp};
use skillc_store::{SkillRecord, SkillStore};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Default on-disk skill store.
pub const DEFAULT_DB: &str = ".skillc/store.redb";

/// Open (creating parent directories) the skill store at `db`.
///
/// # Errors
///
/// A string describing the failure when the directory or database file
/// cannot be created or opened.
pub fn open_store(db: &Path) -> Result<SkillStore, String> {
    if let Some(parent) = db.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
        }
    }
    SkillStore::open(db).map_err(|error| format!("cannot open store {}: {error}", db.display()))
}

/// The 12-hex-char short form of a structural hash.
pub fn short_hash(hash: &str) -> &str {
    &hash[..hash.len().min(12)]
}

/// Resolve an exact structural hash or an unambiguous prefix of one.
///
/// # Errors
///
/// A message naming every match when the prefix is ambiguous, or stating
/// that nothing matches.
pub fn resolve_hash(store: &SkillStore, input: &str) -> Result<String, String> {
    let skills = store.list_skills().map_err(|error| error.to_string())?;
    let matches: Vec<&str> = skills
        .iter()
        .map(|skill| skill.structural_hash.as_str())
        .filter(|hash| hash.starts_with(input))
        .collect();
    match matches.len() {
        0 => Err(format!("no promoted skill matches '{input}'")),
        1 => Ok(matches[0].to_owned()),
        _ => Err(format!(
            "ambiguous prefix '{input}' matches {} skills: {}",
            matches.len(),
            matches
                .iter()
                .map(|hash| short_hash(hash))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// Render the `skillc list` table of promoted skills.
///
/// # Errors
///
/// A string describing a store failure.
pub fn list_skills(store: &SkillStore) -> Result<String, String> {
    let skills = store.list_skills().map_err(|error| error.to_string())?;
    if skills.is_empty() {
        return Ok("no promoted skills".to_owned());
    }
    let rows: Vec<[String; 6]> = skills
        .iter()
        .map(|skill| {
            [
                short_hash(&skill.structural_hash).to_owned(),
                skill.name.clone().unwrap_or_else(|| "-".into()),
                describe_tools(&skill.allowed_tools),
                skill.verified_runs.to_string(),
                skill.hit_count.to_string(),
                skill.deopt_count.to_string(),
            ]
        })
        .collect();
    let mut table = format_table(
        ["HASH", "NAME", "ALLOWED TOOLS", "RUNS", "HITS", "DEOPTS"],
        rows,
    );
    table.push_str(&format!("\n{} skill(s) promoted\n", skills.len()));
    Ok(table)
}

/// Render the `skillc inspect` report for one skill.
///
/// # Errors
///
/// Prefix resolution and store failures, as strings.
pub fn inspect_skill(store: &SkillStore, input: &str) -> Result<String, String> {
    let hash = resolve_hash(store, input)?;
    let record = store.load_skill(&hash).map_err(|error| error.to_string())?;
    Ok(describe_record(&hash, &record, store))
}

/// Revoke one skill (exact hash or unambiguous prefix) from the store.
///
/// # Errors
///
/// Prefix resolution and store failures, as strings.
pub fn revoke_skill(store: &SkillStore, input: &str) -> Result<String, String> {
    let hash = resolve_hash(store, input)?;
    let name = store.load_skill(&hash).ok().and_then(|record| record.name);
    store
        .revoke_skill(&hash)
        .map_err(|error| error.to_string())?;
    let named = name.map_or_else(String::new, |name| format!(" ({name})"));
    Ok(format!("revoked skill {}{named}", short_hash(&hash)))
}

fn describe_record(hash: &str, record: &SkillRecord, store: &SkillStore) -> String {
    let traces = store
        .list_traces(hash, 1_000)
        .map(|traces| traces.len())
        .unwrap_or(0);
    let last_used = record
        .last_used_unix
        .map_or_else(|| "never".to_owned(), |unix| format!("unix {unix}"));
    format!(
        "skill {}{}\n\
         structural hash : {hash}\n\
         wasm hash       : {} (blake3)\n\
         wasm size       : {} bytes\n\
         allowlist       : {}\n\
         ir ops          : {}\n\
         verified runs   : {} (max fuel {})\n\
         executions      : {} hits, {} deopts, last used {last_used}\n\
         traces recorded : {traces}\n\
         promoted at     : unix {}\n",
        short_hash(hash),
        record
            .name
            .clone()
            .map_or_else(String::new, |name| format!(" ({name})")),
        record.wasm_hash,
        record.wasm_bytes.len(),
        describe_tools(&record.allowed_tools),
        op_summary(&record.function),
        record.verified_runs,
        record.max_fuel_used,
        record.hit_count,
        record.deopt_count,
        record.promoted_at_unix,
    )
}

/// `server/tool` chain, ` -> `-joined in allowlist order.
fn describe_tools(tools: &BTreeSet<(String, String)>) -> String {
    tools
        .iter()
        .map(|(server, tool)| format!("{server}/{tool}"))
        .collect::<Vec<_>>()
        .join(" -> ")
}

/// Counts of each IR op kind, `name count` pairs joined by commas.
fn op_summary(function: &Function) -> String {
    let mut counts: BTreeMap<&'static str, usize> = BTreeMap::new();
    for op in function.blocks.iter().flat_map(|block| &block.ops) {
        let name = match op {
            IrOp::Param { .. } => "param",
            IrOp::CallTool { .. } => "call_tool",
            IrOp::JsonExtract { .. } => "json_extract",
            IrOp::FormatString { .. } => "format_string",
            IrOp::Guard { .. } => "guard",
            IrOp::Branch { .. } => "branch",
            IrOp::Return { .. } => "return",
        };
        *counts.entry(name).or_default() += 1;
    }
    counts
        .iter()
        .map(|(name, count)| format!("{count} {name}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Left-aligned fixed-width table with two-space gutters.
fn format_table<const N: usize>(headers: [&str; N], rows: Vec<[String; N]>) -> String {
    let mut widths: [usize; N] = headers.map(str::len);
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.len());
        }
    }
    let render = |cells: [&str; N]| {
        cells
            .iter()
            .zip(widths)
            .map(|(cell, width)| format!("{cell:<width$}"))
            .collect::<Vec<_>>()
            .join("  ")
    };
    let mut out = render(headers);
    out.push('\n');
    for row in rows {
        let borrowed: [&str; N] = std::array::from_fn(|index| row[index].as_str());
        out.push_str(&render(borrowed));
        out.push('\n');
    }
    out
}
