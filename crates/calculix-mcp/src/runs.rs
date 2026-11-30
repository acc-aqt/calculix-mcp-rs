// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Carlo Daniel Monjaraz Tec

//! Plumbing for tools that run an external program to completion inside the tool call (`cgx_run_batch`, `cad_mesh`):
//! a private run directory, the `timeout_s` input, and waiting for the program's process group with a timeout.

use crate::error::ToolError;
use crate::jobs::{kill_group, terminate_group};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The largest `timeout_s` a tool accepts.
pub(crate) const MAX_TIMEOUT_S: u64 = 3600;

/// `timeout_s` as a duration: `default_s` when absent, 1..=3600 s otherwise.
pub(crate) fn timeout(t: Option<u64>, default_s: u64) -> Result<Duration, ToolError> {
    match t.unwrap_or(default_s) {
        s @ 1..=MAX_TIMEOUT_S => Ok(Duration::from_secs(s)),
        s => Err(ToolError::invalid(format!("timeout_s must be between 1 and {}, got {}", MAX_TIMEOUT_S, s))),
    }
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Create `<root>/.calculix-mcp/<tool>/<run_id>/` with a private `tmp/`.
pub(crate) fn new_run_dir(root: &Path, tool: &str) -> Result<(String, PathBuf), ToolError> {
    let base = root.join(".calculix-mcp").join(tool);
    std::fs::create_dir_all(&base).map_err(ToolError::internal)?;
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
    for salt in 0..100u32 {
        let id = format!("g{}-{:04x}", now_secs(), (nanos ^ std::process::id()).wrapping_add(salt) & 0xffff);
        let dir = base.join(&id);
        if std::fs::create_dir(&dir).is_ok() {
            std::fs::create_dir(dir.join("tmp")).map_err(ToolError::internal)?;
            return Ok((id, dir));
        }
    }
    Err(ToolError::internal(format!("could not allocate a {} run id", tool)))
}

/// Kills the run's process group if the tool call is dropped (client cancel, server shutdown).
struct GroupGuard(Option<u32>);

impl Drop for GroupGuard {
    fn drop(&mut self) {
        kill_group(self.0);
    }
}

/// How a run ended.
pub(crate) enum Waited<T> {
    /// The program exited by itself.
    Exited(std::io::Result<ExitStatus>),
    /// The timeout passed; the process group was stopped (exit status if known).
    TimedOut(Option<ExitStatus>),
    /// `stop_when` finished first with this value; the process group was stopped.
    Stopped(T, Option<ExitStatus>),
}

/// Wait for `child` (leader of its own process group) until it exits, `timeout` passes or `stop_when` finishes.
/// On timeout or stop the group gets SIGTERM, `grace`, then SIGKILL. The group is also killed if this future is dropped.
pub(crate) async fn wait_or_stop<T>(mut child: tokio::process::Child, timeout: Duration, grace: Duration, stop_when: impl Future<Output = T>) -> Waited<T> {
    let pid = child.id();
    let _guard = GroupGuard(pid);
    let stopped = tokio::select! {
        status = child.wait() => return Waited::Exited(status),
        _ = tokio::time::sleep(timeout) => None,
        value = stop_when => Some(value),
    };
    let status = terminate_group(&mut child, pid, grace).await;
    match stopped {
        None => Waited::TimedOut(status),
        Some(value) => Waited::Stopped(value, status),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_defaults_per_tool_and_is_limited_to_an_hour() {
        assert_eq!(timeout(None, 300).unwrap(), Duration::from_secs(300));
        assert_eq!(timeout(None, 600).unwrap(), Duration::from_secs(600));
        assert_eq!(timeout(Some(3600), 300).unwrap(), Duration::from_secs(3600));
        assert_eq!(timeout(Some(0), 300).unwrap_err().code, "INVALID_ARGUMENT");
        assert_eq!(timeout(Some(3601), 300).unwrap_err().code, "INVALID_ARGUMENT");
    }
}
