// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Carlo Daniel Monjaraz Tec

//! `server_status`: what this server can do right now (solvers, cgx, models folder, jobs).
//! Never reports environment values or anything beyond variable names.

use crate::cgx_tools::CgxConfig;
use crate::folder::ModelsFolderOut;
use crate::jobs::{isolated_command, JobManager, Solver};
use schemars::JsonSchema;
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

/// How long `<solver> -v` may take.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Serialize, JsonSchema)]
pub struct ServerStatusOut {
    /// calculix-mcp version
    pub version: String,
    /// Configured solver binaries; the first is the default of ccx_solve
    pub solvers: Vec<SolverStatus>,
    pub cgx: CgxStatus,
    pub models_folder: ModelsFolderOut,
    pub jobs: JobCounts,
    /// Largest size in GiB a run directory may reach before the job is killed
    pub max_run_gb: f64,
    /// Names (never values) of the environment variables passed through to solver and cgx
    pub env_passthrough: Vec<String>,
    /// Problems and limitations, each with what to do about it; empty when everything is ready
    pub findings: Vec<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct SolverStatus {
    pub name: String,
    pub path: String,
    pub default: bool,
    /// The binary still exists
    pub found: bool,
    /// json: CalculiX MultiSolver telemetry (<job>.json); sta_cvg: stock ccx (<job>.sta/.cvg only)
    pub telemetry: &'static str,
    /// From `<binary> -v`, e.g. "Version 2.24; MultiSolver edition v2.24-multisolver-0.2"
    pub version: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct CgxStatus {
    /// cgx_run_batch is available
    pub enabled: bool,
    pub path: Option<String>,
    /// The binary still exists
    pub found: bool,
}

#[derive(Debug, Default, Serialize, JsonSchema)]
pub struct JobCounts {
    /// Jobs of the models folder plus those started in this session
    pub total: usize,
    /// Queued, starting, running or cancelling
    pub active: usize,
    /// Count per state, e.g. {"SUCCEEDED": 3, "RUNNING": 1}
    pub by_state: BTreeMap<String, usize>,
}

/// The version lines `ccx -v` prints, joined: "This is Version 2.24" and an optional edition line.
/// ccx exits non-zero after printing them, so the exit code is ignored.
pub fn parse_version(out: &str) -> Option<String> {
    let mut parts = Vec::new();
    for line in out.lines().map(str::trim) {
        if let Some(rest) = line.strip_prefix("This is ") {
            if rest.starts_with("Version") {
                parts.push(rest.to_string());
            }
        } else if line.contains("edition") && !parts.is_empty() {
            parts.push(line.to_string());
        }
    }
    (!parts.is_empty()).then(|| parts.join("; "))
}

/// Run `<binary> -v` isolated in a private empty directory, with a timeout.
pub async fn probe_version(binary: &Path, passthrough: &[String]) -> Option<String> {
    let dir = std::env::temp_dir().join(format!(
        "calculix-mcp-probe-{}-{}",
        std::process::id(),
        binary.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    ));
    std::fs::create_dir_all(&dir).ok()?;
    let mut cmd = isolated_command(binary, &dir, &dir, &[], passthrough);
    cmd.arg("-v").stdout(Stdio::piped()).stderr(Stdio::piped());
    let out = tokio::time::timeout(PROBE_TIMEOUT, cmd.output()).await;
    let _ = std::fs::remove_dir_all(&dir);
    let out = out.ok()?.ok()?;
    parse_version(&String::from_utf8_lossy(&out.stdout))
        .or_else(|| parse_version(&String::from_utf8_lossy(&out.stderr)))
}

/// Versions of all solvers, in order.
pub async fn probe_versions(solvers: &[Solver], passthrough: &[String]) -> Vec<Option<String>> {
    let mut versions = Vec::with_capacity(solvers.len());
    for s in solvers {
        versions.push(probe_version(&s.path, passthrough).await);
    }
    versions
}

/// Count jobs per state. Blocking (reads manifests on disk).
pub fn job_counts(jobs: &JobManager, root: Option<&Path>) -> JobCounts {
    let (all, total) = jobs.list(root, None, 0, usize::MAX);
    let mut counts = JobCounts { total, ..JobCounts::default() };
    for m in &all {
        if !m.state.terminal() {
            counts.active += 1;
        }
        let name = serde_json::to_value(m.state).ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_default();
        *counts.by_state.entry(name).or_default() += 1;
    }
    counts
}

pub fn status(
    jobs: &JobManager,
    versions: &[Option<String>],
    cgx: Option<&CgxConfig>,
    models_folder: ModelsFolderOut,
    counts: JobCounts,
) -> ServerStatusOut {
    let mut findings = Vec::new();
    let solvers: Vec<SolverStatus> = jobs
        .solvers()
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let found = s.path.is_file();
            let version = versions.get(i).cloned().flatten();
            if !found {
                findings.push(format!(
                    "Solver '{}' is missing at {}; restart the server with a valid --ccx {}=PATH.",
                    s.name,
                    s.path.display(),
                    s.name
                ));
            } else if version.is_none() {
                findings.push(format!(
                    "Solver '{}' did not report a version with -v; check that it runs (shared libraries may need --env-passthrough).",
                    s.name
                ));
            }
            if !s.json {
                findings.push(format!(
                    "Solver '{}' is stock ccx: ccx_diagnose works from .sta/.cvg only; CalculiX MultiSolver adds per-step convergence, timings and mode tables.",
                    s.name
                ));
            }
            SolverStatus {
                name: s.name.clone(),
                path: s.path.display().to_string(),
                default: i == 0,
                found,
                telemetry: if s.json { "json" } else { "sta_cvg" },
                version,
            }
        })
        .collect();
    if solvers.is_empty() {
        findings.push("No solver configured: ccx_solve is disabled. Restart the server with --ccx NAME=PATH.".into());
    }
    let cgx = match cgx {
        Some(c) => {
            let found = c.binary.is_file();
            if !found {
                findings.push(format!(
                    "cgx is missing at {}; restart the server with a valid --cgx PATH.",
                    c.binary.display()
                ));
            }
            CgxStatus { enabled: true, path: Some(c.binary.display().to_string()), found }
        }
        None => {
            findings.push("No cgx configured: cgx_run_batch is disabled. Restart the server with --cgx PATH.".into());
            CgxStatus { enabled: false, path: None, found: false }
        }
    };
    if models_folder.folders.is_empty() {
        findings.push(format!("No models folder: {}", models_folder.hint));
    }
    ServerStatusOut {
        version: env!("CARGO_PKG_VERSION").to_string(),
        solvers,
        cgx,
        models_folder,
        jobs: counts,
        max_run_gb: (jobs.max_run_bytes() as f64 / (1024.0 * 1024.0 * 1024.0) * 100.0).round() / 100.0,
        env_passthrough: jobs.env_passthrough().to_vec(),
        findings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_lines_are_joined() {
        let out = "\n This is Version 2.24\n MultiSolver edition v2.24-multisolver-0.2\n\n";
        assert_eq!(parse_version(out).as_deref(), Some("Version 2.24; MultiSolver edition v2.24-multisolver-0.2"));
        assert_eq!(parse_version("This is Version 2.21\n").as_deref(), Some("Version 2.21"));
        assert_eq!(parse_version("usage: ccx -i jobname\n"), None);
        assert_eq!(parse_version("some edition line first\n"), None, "an edition line alone is not a version");
    }

    fn manager(solvers: Vec<Solver>) -> JobManager {
        JobManager::detached(solvers, vec!["DYLD_LIBRARY_PATH".into()], Duration::from_millis(100))
    }

    fn no_folder() -> ModelsFolderOut {
        ModelsFolderOut {
            folders: Vec::new(),
            source: crate::folder::Source::None,
            fixed: false,
            hint: "call models_folder".into(),
        }
    }

    #[test]
    fn nothing_configured_is_reported_with_fixes() {
        let jobs = manager(Vec::new());
        let s = status(&jobs, &[], None, no_folder(), JobCounts::default());
        assert!(s.solvers.is_empty() && !s.cgx.enabled);
        assert_eq!(s.env_passthrough, vec!["DYLD_LIBRARY_PATH".to_string()]);
        let all = s.findings.join("\n");
        for needle in ["--ccx NAME=PATH", "--cgx PATH", "No models folder: call models_folder"] {
            assert!(all.contains(needle), "missing '{}' in:\n{}", needle, all);
        }
    }

    #[test]
    fn missing_and_stock_solvers_are_flagged() {
        let gone = Solver { name: "gone".into(), path: "/nonexistent/ccx".into(), json: false };
        let here = Solver { name: "here".into(), path: std::env::current_exe().unwrap(), json: true };
        let jobs = manager(vec![gone, here]);
        let cgx = CgxConfig {
            binary: "/nonexistent/cgx".into(),
            env_passthrough: Vec::new(),
            max_run_bytes: 1,
            grace: Duration::from_millis(1),
        };
        let s = status(&jobs, &[None, Some("Version 2.24".into())], Some(&cgx), no_folder(), JobCounts::default());
        assert!(s.solvers[0].default && !s.solvers[0].found && s.solvers[0].telemetry == "sta_cvg");
        assert!(!s.solvers[1].default && s.solvers[1].found && s.solvers[1].version.as_deref() == Some("Version 2.24"));
        assert!(s.cgx.enabled && !s.cgx.found);
        let all = s.findings.join("\n");
        assert!(all.contains("Solver 'gone' is missing"), "{}", all);
        assert!(all.contains("Solver 'gone' is stock ccx"), "{}", all);
        assert!(!all.contains("Solver 'here'"), "a found MultiSolver with a version has no findings:\n{}", all);
        assert!(all.contains("cgx is missing"), "{}", all);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn version_probe_reads_output_and_ignores_exit_code() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("calculix-mcp-status-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("fake_ccx");
        std::fs::write(&fake, "#!/bin/sh\necho ' This is Version 9.99'\nexit 201\n").unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(probe_version(&fake, &[]).await.as_deref(), Some("Version 9.99"));
        let silent = dir.join("silent");
        std::fs::write(&silent, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&silent, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(probe_version(&silent, &[]).await, None);
        assert_eq!(probe_version(&dir.join("absent"), &[]).await, None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
