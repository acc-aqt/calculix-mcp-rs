// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Carlo Daniel Monjaraz Tec

//! `calculix-mcp`: native MCP server for CalculiX decks, solver telemetry and results.
//!
//! stdout carries JSON-RPC only; all diagnostics go to stderr.
#![deny(clippy::print_stdout)]

mod cad_tools;
mod ccx_tools;
mod cgx_tools;
mod contact_tools;
mod edit_tools;
mod error;
mod folder;
mod frd_tools;
mod gmsh_msh;
mod inp_tools;
mod jobs;
mod mesh_tools;
mod occ_face;
mod paths;
mod runs;
mod server;

use clap::Parser;
use rmcp::ServiceExt;
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(version, about)]
struct Args {
    /// Pin the models folder for the whole session (repeatable; models_folder can then only narrow to a folder inside one). Default: the client's workspace folders, else the current directory
    #[arg(long = "root", value_name = "DIR")]
    roots: Vec<PathBuf>,

    /// Restrict where models_folder (and the client's workspace folders) may point: only inside one of these folders. Repeatable. Default: anywhere except the file-system root, the home folder itself and system folders
    #[arg(long = "allow", value_name = "DIR")]
    allow: Vec<PathBuf>,

    /// Solver binary as <name>=<path>, e.g. --ccx mumps=/opt/ccx/build_mumps/CalculiX or --ccx ccx=/usr/bin/ccx. Stock ccx and CalculiX MultiSolver both work (MultiSolver adds JSON telemetry). Repeatable; the first is the default
    #[arg(long = "ccx", value_name = "NAME=PATH")]
    ccx: Vec<String>,

    /// Environment variable to pass through to the solver (e.g. DYLD_LIBRARY_PATH). Repeatable
    #[arg(long = "env-passthrough", value_name = "NAME")]
    env_passthrough: Vec<String>,

    /// Largest size in GiB a job's run directory may reach before the job is killed with DISK_QUOTA
    #[arg(long = "max-run-gb", value_name = "GIB", default_value_t = 50.0)]
    max_run_gb: f64,

    /// CalculiX GraphiX binary for cgx_run_batch (runs scripts with -bg). Without it the tool is disabled
    #[arg(long = "cgx", value_name = "PATH")]
    cgx: Option<PathBuf>,

    /// Gmsh binary for cad_mesh (meshes STEP files, run as a separate process). Without it the tool is disabled
    #[arg(long = "gmsh", value_name = "PATH")]
    gmsh: Option<PathBuf>,
}

/// Validate a `--cgx PATH` or `--gmsh PATH` binary: it must exist; it is stored canonicalised.
fn parse_binary(flag: &str, path: &std::path::Path) -> anyhow::Result<PathBuf> {
    let binary = path.canonicalize().map_err(|e| anyhow::anyhow!("{} {}: {}", flag, path.display(), e))?;
    anyhow::ensure!(binary.is_file(), "{} {} is not a file", flag, binary.display());
    Ok(binary)
}

/// Parse and validate `--ccx name=path`: the binary must exist; it is stored canonicalised.
fn parse_solvers(specs: &[String]) -> anyhow::Result<Vec<jobs::Solver>> {
    specs
        .iter()
        .map(|spec| {
            let (name, path) = spec.split_once('=').ok_or_else(|| anyhow::anyhow!("--ccx expects NAME=PATH, got '{}'", spec))?;
            let binary = PathBuf::from(path).canonicalize().map_err(|e| anyhow::anyhow!("solver '{}': {}: {}", name, path, e))?;
            anyhow::ensure!(binary.is_file(), "solver '{}': {} is not a file", name, binary.display());
            anyhow::ensure!(!name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'), "bad solver name '{}'", name);
            let json = advertises_json(&binary);
            Ok(jobs::Solver { name: name.to_string(), path: binary, json })
        })
        .collect()
}

/// Startup classification: MultiSolver builds contain the `CCX_JSON` marker string (the
/// environment variable that also switches JSON telemetry on); stock ccx does not. A wrapper
/// script around a MultiSolver build would not contain it and is therefore treated as stock.
fn advertises_json(path: &std::path::Path) -> bool {
    std::fs::read(path).map(|b| b.windows(8).any(|w| w == b"CCX_JSON")).unwrap_or(false)
}

/// The one-line stderr description of a classified solver.
fn solver_line(s: &jobs::Solver) -> String {
    if s.json {
        format!("solver '{}': CalculiX MultiSolver (JSON telemetry via -j)", s.name)
    } else {
        format!("solver '{}': stock CalculiX (no JSON telemetry; CalculiX MultiSolver adds per-step convergence, timings and mode tables)", s.name)
    }
}

/// Resolves when the process is asked to stop (Ctrl-C, or SIGTERM on Unix).
async fn stop_signal() {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let folder = folder::ModelsFolder::new(args.roots.clone(), args.allow.clone(), std::env::current_dir().ok(), paths::home_dir())?;
    eprintln!("calculix-mcp {}: serving on stdio", env!("CARGO_PKG_VERSION"));
    let start = folder.view();
    if start.folders.is_empty() {
        eprintln!("models folder: none ({})", start.hint);
    } else {
        eprintln!("models folder: {} [source {}]", start.folders.join(", "), folder::source_name(start.source));
    }
    let folder = std::sync::Arc::new(folder);

    let solvers = parse_solvers(&args.ccx)?;
    if solvers.is_empty() {
        eprintln!("solvers: none (ccx_solve disabled; pass --ccx NAME=PATH)");
    }
    for s in &solvers {
        eprintln!("{}", solver_line(s));
    }
    anyhow::ensure!(args.max_run_gb.is_finite() && args.max_run_gb > 0.0, "--max-run-gb must be a positive number");
    let max_run_bytes = (args.max_run_gb * 1024.0 * 1024.0 * 1024.0) as u64;
    let jobs = jobs::JobManager::detached(solvers, args.env_passthrough.clone(), std::time::Duration::from_secs(5))
        .with_disk_limit(max_run_bytes, std::time::Duration::from_secs(10));
    // The reaper runs for the folder known at startup, and later for each newly active folder.
    if let Ok(roots) = folder.current() {
        jobs.activate(roots.first());
    }

    let mut server = server::CalculixServer::new(folder, jobs.clone());
    match &args.cgx {
        Some(path) => {
            let binary = parse_binary("--cgx", path)?;
            eprintln!("cgx: {}", binary.display());
            server = server.with_cgx(cgx_tools::CgxConfig {
                binary,
                env_passthrough: args.env_passthrough.clone(),
                max_run_bytes,
                grace: std::time::Duration::from_secs(5),
            });
        }
        None => eprintln!("cgx: none (cgx_run_batch disabled; pass --cgx PATH)"),
    }
    match &args.gmsh {
        Some(path) => {
            let binary = parse_binary("--gmsh", path)?;
            eprintln!("gmsh: {}", binary.display());
            server = server.with_gmsh(cad_tools::GmshConfig {
                binary,
                env_passthrough: args.env_passthrough.clone(),
                grace: std::time::Duration::from_secs(5),
            });
        }
        None => eprintln!("gmsh: none (cad_mesh disabled; pass --gmsh PATH)"),
    }
    let service = server.serve(rmcp::transport::stdio()).await?;
    // Stop on client disconnect (stdin EOF) or a termination signal; never leave a solver behind.
    tokio::select! {
        _ = service.waiting() => {}
        _ = stop_signal() => {}
    }
    jobs.shutdown().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn solvers_are_classified_by_the_json_marker() {
        let dir = std::env::temp_dir().join(format!("calculix-mcp-main-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (multi, stock) = (dir.join("multi"), dir.join("stock"));
        std::fs::write(&multi, b"\x7fELF....getenv CCX_JSON ....").unwrap();
        std::fs::write(&stock, b"\x7fELF....nothing special....").unwrap();
        let specs = [format!("m={}", multi.display()), format!("s={}", stock.display())];
        let solvers = parse_solvers(&specs).unwrap();
        assert_eq!((solvers[0].json, solvers[1].json), (true, false));
        assert!(solver_line(&solvers[1]).starts_with("solver 's': stock CalculiX (no JSON telemetry;"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_binary_flag_must_name_an_existing_file() {
        let dir = std::env::temp_dir().join(format!("calculix-mcp-main-bin-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let missing = parse_binary("--gmsh", &dir.join("no-gmsh")).unwrap_err().to_string();
        assert!(missing.starts_with("--gmsh "), "{}", missing);
        assert!(parse_binary("--gmsh", &dir).unwrap_err().to_string().ends_with("is not a file"));
        std::fs::write(dir.join("gmsh"), "").unwrap();
        assert_eq!(parse_binary("--gmsh", &dir.join("./gmsh")).unwrap(), dir.canonicalize().unwrap().join("gmsh"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
