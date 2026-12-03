//! Oversized complete results are version-frozen artifacts, not truncated memories.
use agentlaw_contracts::{DomainError, Result};
use serde_json::{json, Value};
use std::{
    io::{self, Write},
    path::Path,
};

struct Count(u64);
impl Write for Count {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self
            .0
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| io::Error::other("Size overflow"))?;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
#[derive(Clone, Copy)]
pub enum Operation {
    Read,
    StateChanging,
}

#[cfg(test)]
fn adapt(value: Value, state: &Path, limit: usize) -> Result<Value> {
    adapt_for_operation(value, state, limit, Operation::Read)
}

pub fn adapt_for_operation(
    value: Value,
    state: &Path,
    limit: usize,
    operation: Operation,
) -> Result<Value> {
    adapt_result(value, state, limit).map_err(|error| {
        error.with_next_action(match operation {
            Operation::Read => "Restore write access and sufficient space in the response-artifact directory, then repeat the original read.",
            Operation::StateChanging => "Check current state or the existing work reference before resubmitting. Restore write access and sufficient space in the response-artifact directory.",
        })
    })
}

fn adapt_result(mut value: Value, state: &Path, limit: usize) -> Result<Value> {
    let config_path = std::path::absolute(state.join("config.json")).map_err(|_| failure())?;
    if let Some(notice) = value
        .get_mut("response_limit")
        .and_then(Value::as_object_mut)
    {
        notice.insert("config_file".into(), json!(config_path));
    }
    if value.get("code").and_then(Value::as_str) == Some("complete_content_in_file") {
        return Ok(value);
    }
    let mut size = Count(0);
    serde_json::to_writer(&mut size, &value).map_err(|_| failure())?;
    if size.0 <= limit as u64 {
        return Ok(value);
    }
    let directory = state.join("response-artifacts");
    let artifact = (|| {
        let mut writer = agentlaw_flows::artifacts::ArtifactWriter::create(&directory)?;
        serde_json::to_writer(&mut writer, &value).map_err(|error| {
            DomainError::new(
                "result_delivery_failed",
                format!(
                    "Could not write the result file in {}: {error}",
                    directory.display()
                ),
            )
        })?;
        writer.finish()
    })()?;
    let mut envelope = json!({
        "code":"complete_content_in_file",
        "content_read":false,
        "artifact":artifact,
        "response_limit_bytes":limit,
        "config_path":config_path,
        "next_action":"The full acquired result, including every selected memory and required reference, is preserved in this file. Its contents have NOT been delivered into your context. Use your harness file-reading tool to read the complete result and follow any required-memory instructions before relying on it. This is a path on the Agentlaw Runtime host; if your harness cannot access that filesystem, explain the access limitation in the user's language and request file transfer. Do not infer an empty result, summarize unread content, or treat file creation as completed reading. The file is retained until the indicated expiry (at least seven days); after expiry, repeat the read to acquire current state, which may be a different version. The response limit can be changed in the indicated config file."
    });
    if let Some(status) = value.get("status") {
        envelope["operation_status"] = status.clone();
    }
    if let Some(cleanup) = value.get("rule_cleanup") {
        envelope["rule_cleanup"] = cleanup.clone();
    }
    if let Some(instruction) = value.get("turn_instruction") {
        envelope["turn_instruction"] = instruction.clone();
    }
    Ok(envelope)
}
fn failure() -> DomainError {
    DomainError::new("result_delivery_failed", "The complete result could not be delivered. Do not assume a mutating operation was rolled back; inspect current state before submitting a new write.")
}

#[cfg(test)]
mod tests;
