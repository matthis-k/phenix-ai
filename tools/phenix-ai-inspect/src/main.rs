//! Operate and inspect Phenix AI from outside, over ACP.
//!
//! Phenix AI is the subject here, not the caller: this process starts it with
//! the offline provider, prompts it and reports what it did. An agent drives
//! this through MCP. CI plays the scenario files such sessions leave behind,
//! without any model.
use clap::Parser;
use rmcp::ServiceExt;
use std::{path::PathBuf, process::ExitCode};

mod agent;
mod expect;
mod scenario;
mod server;
mod session;

#[derive(Parser)]
#[command(about = "Serve MCP on stdio, or play scenario files")]
struct Args {
    /// The phenix-agent executable under test. The last one given counts, so
    /// the packaged command can be pointed at another build.
    #[arg(long, overrides_with = "agent")]
    agent: PathBuf,
    /// Where scenarios are read and saved.
    #[arg(long, default_value = "scenarios")]
    scenarios: PathBuf,
    /// Play this file instead of serving MCP (repeatable).
    #[arg(long)]
    scenario: Vec<PathBuf>,
}

type Error = Box<dyn std::error::Error + Send + Sync>;

#[tokio::main]
async fn main() -> Result<ExitCode, Error> {
    let args = Args::parse();
    // The subject starts in a temporary directory.
    let agent = args.agent.canonicalize()?;
    if args.scenario.is_empty() {
        let service = server::Inspector::new(agent, args.scenarios)
            .serve(rmcp::transport::stdio())
            .await?;
        service.waiting().await?;
        return Ok(ExitCode::SUCCESS);
    }
    let mut failed = false;
    for path in args.scenario {
        let report = scenario::play_file(&agent, &path).await;
        println!("{}", report.log);
        failed |= !report.passed;
    }
    Ok(ExitCode::from(u8::from(failed)))
}
