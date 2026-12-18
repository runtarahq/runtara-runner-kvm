// Copyright (C) 2026 SyncMyOrders Sp. z o.o.
// SPDX-License-Identifier: AGPL-3.0-or-later
//! `runtara-runner-kvm`: a runtara runner that runs each workflow in a KVM
//! virtual machine of its own ([`launcher`]), by its sandbox (shim/, vmm/,
//! guest/, compile/).
//!
//! It is runtara's runner SDK (`runtara-runner-sdk`: registration with its
//! servers, the placement API over mutual TLS or pulled, placement groups,
//! the run channel and the launch's credential) with a KVM launcher.
//!
//! ```text
//! runtara-runner-kvm
//!     serve, configured as every runtara runner is (RUNTARA_EXECUTOR_SERVER_URL,
//!     RUNTARA_EXECUTOR_TLS_DIR, RUNTARA_EXECUTOR_LISTEN, RUNTARA_EXECUTOR_ADVERTISE_URL,
//!     RUNTARA_EXECUTOR_MAX_RUNS, RUNTARA_EXECUTOR_NAME, RUNTARA_EXECUTOR_PULL), and
//!     RUNTARA_EXECUTOR_STATE_DIR     where compiled workflows are kept
//!     RUNTARA_RUNNER_KVM_SANDBOX     the sandbox: fenders-shim, launch,
//!                                    runtime.elf, compile (and SHA256SUMS)
//!     RUNTARA_RUNNER_KVM_HELPER_SOCKET  runtara-runner-kvm-helper's socket:
//!                                    each run a uid of its own
//!     RUNTARA_RUNNER_KVM_MIN_FREE_MIB  free space a workflow is compiled with
//!                                    (default 2048); short of it, a run is
//!                                    refused as lost, placed again elsewhere
//!     RUNTARA_RUNNER_KVM_ROOTLESS    true, without a helper: every run as this
//!                                    runner's own user
//! ```
//!
//! It never runs as root. With the helper (root, and nothing but starting
//! shims), each run's shim and VM are a uid of that run's own: the way for
//! hosts shared by tenants. Rootless is for a host whose runs all belong to
//! one owner (dev, CI, single-tenant), and is asked for by name.

mod cache;
mod channel;
// Its receiving half, and the peer check, are the helper's.
#[allow(dead_code)]
mod fds;
mod launcher;

use std::path::{Path, PathBuf};

use launcher::{KvmLauncher, Mode, Sandbox};
use runtara_runner_sdk::{Node, NodeConfig};
use sha2::{Digest, Sha256};

/// Checks that runs can start here, and says what does not hold.
fn check_host(sandbox: &Sandbox, rootless: bool) -> Result<(), String> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .map_err(|error| format!("/dev/kvm: {error} (the runner's user needs the kvm group)"))?;
    for file in Sandbox::FILES {
        let path = sandbox.dir.join(file);
        if !path.is_file() {
            return Err(format!("the sandbox has no {}", path.display()));
        }
    }
    let sums = sandbox.dir.join("SHA256SUMS");
    if let Ok(sums) = std::fs::read_to_string(&sums) {
        for line in sums.lines() {
            let Some((digest, file)) = line.split_once("  ") else {
                continue;
            };
            let bytes = std::fs::read(sandbox.dir.join(file))
                .map_err(|error| format!("the sandbox's {file}: {error}"))?;
            if cache::hex(&Sha256::digest(bytes)) != digest {
                return Err(format!("the sandbox's {file} is not what SHA256SUMS says"));
            }
        }
    }
    if !rootless {
        return Ok(());
    }
    let manager = std::process::Command::new("systemctl")
        .args(["--user", "is-system-running"])
        .output()
        .map_err(|error| format!("systemctl: {error}"))?;
    let state = String::from_utf8_lossy(&manager.stdout);
    if !matches!(state.trim(), "running" | "degraded") {
        return Err(format!(
            "the user's systemd manager is {}: runs are started in scopes it delegates \
             (loginctl enable-linger)",
            state.trim()
        ));
    }
    Ok(())
}

async fn serve() -> Result<(), String> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();
    let var = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        return Err("it does not run as root".into());
    }
    let mode = match var("RUNTARA_RUNNER_KVM_HELPER_SOCKET") {
        Some(socket) => Mode::Helper(socket.into()),
        None if var("RUNTARA_RUNNER_KVM_ROOTLESS").as_deref() == Some("true") => Mode::Rootless,
        None => {
            return Err("each run a uid of its own needs runtara-runner-kvm-helper \
                        (RUNTARA_RUNNER_KVM_HELPER_SOCKET); without it every run would be this \
                        runner's own user, which a host whose runs all belong to one owner asks \
                        for with RUNTARA_RUNNER_KVM_ROOTLESS=true"
                .into());
        }
    };
    if var("XDG_RUNTIME_DIR").is_none() {
        // SAFETY: getuid has no preconditions.
        let uid = unsafe { libc::getuid() };
        // SAFETY: set before any thread that reads the environment.
        unsafe { std::env::set_var("XDG_RUNTIME_DIR", format!("/run/user/{uid}")) };
    }
    let config = NodeConfig::from_env()?;
    let state: PathBuf = var("RUNTARA_EXECUTOR_STATE_DIR")
        .ok_or("RUNTARA_EXECUTOR_STATE_DIR is required")?
        .into();
    let sandbox = Sandbox {
        dir: var("RUNTARA_RUNNER_KVM_SANDBOX")
            .ok_or("RUNTARA_RUNNER_KVM_SANDBOX is required")?
            .into(),
    };
    check_host(&sandbox, matches!(mode, Mode::Rootless))?;
    if let Mode::Helper(socket) = &mode {
        // Its runtime must load what this runner's compile makes.
        let theirs = launcher::helper_sandbox(socket).await?;
        let ours = launcher::sandbox_digest(&sandbox).map_err(|error| error.to_string())?;
        if theirs != ours {
            return Err(
                "the helper's sandbox is not this runner's: both must be the same build".into(),
            );
        }
    }
    // Disk admission: what must stay free for a workflow to be compiled.
    let min_free_mib: u64 = match var("RUNTARA_RUNNER_KVM_MIN_FREE_MIB") {
        Some(mib) => mib
            .parse()
            .map_err(|_| "RUNTARA_RUNNER_KVM_MIN_FREE_MIB is a number")?,
        None => 2048,
    };
    let launcher = KvmLauncher::new(
        sandbox.clone(),
        Path::new(&state).join("kvm").as_path(),
        mode.clone(),
        min_free_mib * 1024 * 1024,
    )
    .await?;
    let node = Node::bind(&config, launcher).await?;
    tracing::info!(
        address = %node.address(),
        max_runs = config.max_runs,
        server = %config.server_url,
        name = ?config.name,
        pull = config.pull,
        sandbox = %sandbox.dir.display(),
        uid_per_run = matches!(mode, Mode::Helper(_)),
        "runtara-runner-kvm listening"
    );
    let registrar = node.registrar();
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|error| error.to_string())?;
    tokio::select! {
        () = node.serve() => {}
        _ = terminate.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
    // Its runs end with it; told, the server recovers them at once.
    if matches!(mode, Mode::Rootless) {
        launcher::stop_left_behind().await;
    }
    registrar.leave().await;
    Ok(())
}

#[tokio::main]
async fn main() {
    let result = match std::env::args().nth(1).as_deref() {
        None | Some("serve") => serve().await,
        Some("--version") => {
            println!("runtara-runner-kvm {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some(_) => Err("usage: runtara-runner-kvm [serve | --version]".to_owned()),
    };
    if let Err(error) = result {
        eprintln!("runtara-runner-kvm: {error}");
        std::process::exit(2);
    }
}
