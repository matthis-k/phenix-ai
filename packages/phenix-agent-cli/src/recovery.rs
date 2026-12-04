//! Explicit operator review. Reading a record never retries its tool calls.
use std::{error::Error, io};

pub fn run(args: &[String]) -> Result<(), Box<dyn Error + Send + Sync>> {
    let (action, path) = match args {
        [action, path, ..] if matches!(action.as_str(), "list" | "acknowledge") => (action, path),
        _ => return Err(io::Error::other(super::USAGE).into()),
    };
    if path == ":memory:" || !std::fs::metadata(path)?.is_file() {
        return Err(io::Error::other("recovery requires an existing conversation database").into());
    }
    let history = super::history(path, None, false)?;
    let records = history.recoveries()?;
    match (action.as_str(), args) {
        ("list", [_, _]) => {
            for record in records {
                println!(
                    "attempt={} revision={}\n{}",
                    record.index,
                    hex(record.revision.as_bytes()),
                    record.summary()
                );
                for (index, tool) in record.attempt.tools.iter().enumerate() {
                    print_value(index, "arguments", &tool.call.arguments);
                    if let Some(output) = tool.outcome.as_ref().and_then(|outcome| outcome.output())
                    {
                        print_value(index, "output", output);
                    }
                }
            }
        }
        ("acknowledge", [_, _, index, revision, note]) => {
            let index: usize = index.parse()?;
            let record = records
                .iter()
                .find(|record| record.index == index)
                .ok_or_else(|| io::Error::other("interrupted attempt not found"))?;
            if &hex(record.revision.as_bytes()) != revision {
                return Err(io::Error::other("recovery record changed; inspect it again").into());
            }
            history.acknowledge(record, note.clone())?;
            println!("Reviewed attempt {index}; no tool was retried.");
        }
        _ => return Err(io::Error::other(super::USAGE).into()),
    }
    Ok(())
}

fn print_value(index: usize, field: &str, value: &phenix_agent::ToolValue) {
    match value.as_text() {
        Some(text) => println!("tool={index} {field}={text:?}"),
        None => println!(
            "tool={index} {field}-schema={:?} native-bytes={}",
            value.schema(),
            hex(value.bytes())
        ),
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
