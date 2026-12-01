use phenix_agent::frontend::TurnLimits;
use phenix_provider_openai::Limits;
use std::{collections::BTreeSet, io, str::FromStr, time::Duration};

pub const HELP: &str = "Optional limits before the command (all disabled by default):
  --max-output-bytes=N  --max-tool-calls=N  --max-jobs-without-progress=N  --max-jobs=N
  --provider-max-tokens=N  --provider-request-bytes=N  --provider-response-bytes=N  --provider-timeout-seconds=N";

#[derive(Default)]
pub struct RunOptions {
    pub turn: TurnLimits,
    pub provider: Limits,
}

fn number<T: FromStr>(name: &str, value: &str) -> io::Result<T> {
    value
        .parse()
        .map_err(|_| io::Error::other(format!("invalid limit for {name}")))
}

pub fn parse(mut args: &[String]) -> io::Result<(RunOptions, &[String])> {
    let mut options = RunOptions::default();
    let mut seen = BTreeSet::new();
    while let Some((arg, rest)) = args.split_first()
        && arg.starts_with("--")
    {
        let (name, value) = arg.split_once('=').ok_or_else(|| io::Error::other(HELP))?;
        if !seen.insert(name) {
            return Err(io::Error::other(format!("duplicate option {name}")));
        }
        match name {
            "--max-output-bytes" => options.turn.max_output_bytes = Some(number(name, value)?),
            "--max-tool-calls" => options.turn.max_tool_calls = Some(number(name, value)?),
            "--max-jobs-without-progress" => {
                options.turn.max_jobs_without_progress = Some(number(name, value)?)
            }
            "--max-jobs" => options.turn.max_jobs = Some(number(name, value)?),
            "--provider-max-tokens" => {
                options.provider.completion_tokens = Some(number(name, value)?)
            }
            "--provider-request-bytes" => {
                options.provider.request_bytes = Some(number(name, value)?)
            }
            "--provider-response-bytes" => {
                options.provider.response_bytes = Some(number(name, value)?)
            }
            "--provider-timeout-seconds" => {
                options.provider.timeout = Some(Duration::from_secs(number(name, value)?))
            }
            _ => return Err(io::Error::other(HELP)),
        }
        args = rest;
    }
    Ok((options, args))
}
