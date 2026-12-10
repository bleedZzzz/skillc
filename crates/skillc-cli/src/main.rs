//! `skillc` — command-line entrypoint for the Trace-JIT compiler for MCP
//! agent tool trajectories. A thin clap front over the `skillc-cli` library.

#![forbid(unsafe_code)]

use clap::{Parser, Subcommand};
use skillc_cli::{demo, inspect_skill, list_skills, open_store, revoke_skill, wrap, DEFAULT_DB};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "skillc",
    version,
    about = "Trace-JIT compiler for MCP agent tool trajectories"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Watch MCP tool trajectories compile into WebAssembly, live (no API keys).
    Demo,
    /// Wrap real upstream MCP servers with the wiretap proxy on stdin/stdout.
    Wrap {
        /// Upstream server, repeatable: `name:command [args...]`.
        #[arg(long = "server")]
        servers: Vec<String>,
        /// Skill store path.
        #[arg(long, default_value = DEFAULT_DB)]
        db: PathBuf,
        /// Commit an idle trace session after this many milliseconds.
        #[arg(long)]
        idle_ms: Option<u64>,
    },
    /// List promoted skills.
    List {
        /// Skill store path.
        #[arg(long, default_value = DEFAULT_DB)]
        db: PathBuf,
    },
    /// Inspect one promoted skill by exact hash or unambiguous prefix.
    Inspect {
        /// Structural hash (or unique prefix) of the skill.
        hash_or_prefix: String,
        /// Skill store path.
        #[arg(long, default_value = DEFAULT_DB)]
        db: PathBuf,
    },
    /// Revoke one promoted skill by exact hash or unambiguous prefix.
    Revoke {
        /// Structural hash (or unique prefix) of the skill.
        hash_or_prefix: String,
        /// Skill store path.
        #[arg(long, default_value = DEFAULT_DB)]
        db: PathBuf,
    },
}

#[tokio::main]
async fn main() {
    if let Err(error) = dispatch(Cli::parse()).await {
        eprintln!("error: {error}");
        std::process::exit(1);
    }
}

async fn dispatch(cli: Cli) -> Result<(), String> {
    match cli.command {
        Command::Demo => println!("{}", demo::run().await?),
        Command::Wrap {
            servers,
            db,
            idle_ms,
        } => {
            let specs = servers
                .iter()
                .map(|spec| wrap::parse_server_spec(spec))
                .collect::<Result<Vec<_>, _>>()?;
            if specs.is_empty() {
                return Err("no upstream servers: pass at least one --server name:command".into());
            }
            wrap::run(&specs, &db, idle_ms).await?;
        }
        Command::List { db } => println!("{}", list_skills(&open_store(&db)?)?),
        Command::Inspect { hash_or_prefix, db } => {
            println!("{}", inspect_skill(&open_store(&db)?, &hash_or_prefix)?);
        }
        Command::Revoke { hash_or_prefix, db } => {
            println!("{}", revoke_skill(&open_store(&db)?, &hash_or_prefix)?);
        }
    }
    Ok(())
}
