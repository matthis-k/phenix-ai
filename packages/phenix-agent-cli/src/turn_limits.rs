use phenix_agent::frontend::TurnLimits;
use std::{collections::BTreeSet, io};

pub const HELP: &str = "Turn limits for native and ACP sessions, before the command:\n  --max-output-bytes=N  --max-tool-calls=N  --max-jobs-without-progress=N  --max-jobs=N";

pub fn parse(mut args: &[String]) -> io::Result<(TurnLimits, &[String])> {
    let mut limits = TurnLimits::default();
    let mut seen = BTreeSet::new();
    while let Some((arg, rest)) = args.split_first()
        && arg.starts_with("--")
    {
        let (name, value) = arg.split_once('=').ok_or_else(|| io::Error::other(HELP))?;
        let limit: usize = value
            .parse()
            .map_err(|_| io::Error::other(format!("invalid turn limit for {name}")))?;
        if !seen.insert(name) {
            return Err(io::Error::other(format!("duplicate turn limit {name}")));
        }
        match name {
            "--max-output-bytes" => limits.max_output_bytes = limit,
            "--max-tool-calls" => limits.max_tool_calls = limit,
            "--max-jobs-without-progress" => limits.max_jobs_without_progress = limit,
            "--max-jobs" => limits.max_jobs = Some(limit),
            _ => return Err(io::Error::other(HELP)),
        }
        args = rest;
    }
    Ok((limits, args))
}
