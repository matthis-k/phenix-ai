//! Explicit operator review. Reading a record never retries its tool calls.
use crate::options::RecoveryCommand;
use std::{error::Error, io};

pub fn run(command: RecoveryCommand) -> Result<(), Box<dyn Error + Send + Sync>> {
    let path = match &command {
        RecoveryCommand::List { database } | RecoveryCommand::Acknowledge { database, .. } => {
            database
        }
    };
    if path == ":memory:" || !std::fs::metadata(path)?.is_file() {
        return Err(io::Error::other("recovery requires an existing conversation database").into());
    }
    let (_, history) = super::open_history(path)?;
    let records = history.recoveries()?;
    match command {
        RecoveryCommand::List { .. } => {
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
        RecoveryCommand::Acknowledge {
            attempt: index,
            revision,
            note,
            ..
        } => {
            let record = records
                .iter()
                .find(|record| record.index == index)
                .ok_or_else(|| io::Error::other("interrupted attempt not found"))?;
            if hex(record.revision.as_bytes()) != revision {
                return Err(io::Error::other("recovery record changed; inspect it again").into());
            }
            history.acknowledge(record, note)?;
            println!("Reviewed attempt {index}; no tool was retried.");
        }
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
