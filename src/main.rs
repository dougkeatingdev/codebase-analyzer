mod mcp;
use anyhow::Result;
use clap::{Parser, Subcommand};
use codebase_graph::{Request, Workspace};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    version,
    about = "Build and query a local code graph. Results are compact JSON."
)]
struct Cli {
    /// Worktree to index or query.
    #[arg(long, short, global = true, default_value = ".")]
    root: PathBuf,
    /// Trusted path to typescript/lib/typescript.js. Used for indexing only.
    #[arg(long, global = true)]
    typescript: Option<PathBuf>,
    /// Require this published view for a read.
    #[arg(long, global = true)]
    view: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Publish a snapshot. Optional JSON file maps existing paths to unsaved source.
    Build {
        #[arg(long)]
        buffers: Option<PathBuf>,
        /// JSON test run matching this inventory's fingerprint.
        #[arg(long)]
        coverage: Option<PathBuf>,
    },
    /// Reconcile disk changes periodically. Writes a JSON line per publication.
    Watch,
    /// Serve the worktree over MCP stdio. By default build on startup and watch for edits.
    Mcp {
        /// Use an existing published index without starting a writer.
        #[arg(long)]
        snapshot: bool,
    },
    /// Print the machine-readable agent tool schemas.
    Schema,
    #[command(flatten)]
    Read(Request),
}
fn main() -> Result<()> {
    let cli = Cli::parse();
    if matches!(cli.command, Command::Schema) {
        println!("{}", serde_json::to_string(&mcp::tools())?);
        return Ok(());
    }
    let mut ws = Workspace::open(cli.root)?;
    ws.compiler = cli.typescript;
    match cli.command {
        Command::Schema => unreachable!(),
        Command::Mcp { snapshot } => mcp::serve(ws, snapshot)?,
        Command::Build { buffers, coverage } => {
            let buffers = match buffers {
                None => Default::default(),
                Some(path) => serde_json::from_slice(&std::fs::read(path)?)?,
            };
            let run = coverage
                .map(std::fs::read)
                .transpose()?
                .map(|raw| serde_json::from_slice(&raw))
                .transpose()?;
            println!(
                "{}",
                serde_json::to_string(&ws.publish_with_run(&buffers, run.as_ref())?)?
            );
        }
        Command::Watch => {
            let changes = codebase_graph::watch::Changes::subscribe(&ws);
            loop {
                let build = ws.build();
                match &build {
                    Ok(build) if build.published => println!("{}", serde_json::to_string(build)?),
                    Ok(_) => (),
                    Err(e) => eprintln!("index refresh: {e:#}"),
                }
                changes.wait(build.is_err());
            }
        }
        Command::Read(request) => {
            println!("{}", ws.reader()?.query(&request, cli.view.as_deref())?)
        }
    }
    Ok(())
}
