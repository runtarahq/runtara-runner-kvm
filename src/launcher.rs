// Copyright (C) 2026 SyncMyOrders Sp. z o.o.
// SPDX-License-Identifier: AGPL-3.0-or-later
//! Each run in a KVM virtual machine of its own: Fenders' `fenders-shim`
//! (its run contract, docs/RUN-CONTRACT.md in Fenders), started in a cgroup
//! scope of its own, which starts `launch` and runs `runtime.elf` and the
//! workflow in the VM.
//!
//! The shim is given a run channel of this runner's ([`crate::channel`]),
//! never the run's real one: the launch credential stays here.
//!
//! Rootless, every run's shim runs as the runner's own user, in the cgroup
//! subtree systemd delegates to that user. That is for a host whose runs all
//! belong to one owner (dev, CI, single-tenant): a uid of each run's own
//! needs root, which this runner does not hold itself.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use runtara_runner_sdk::protocol::{
    GuestLimits, Isolation, Registered, RunSpec, RunState, RunnerDescription, capability,
};
use runtara_runner_sdk::{Ended, Failure, Guest, Launcher, Relay, RunChannel, Work};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

use crate::cache::{Cache, Held};
use crate::channel::{Endpoint, Lease, ShimOutcome};

/// The prefix of every unit this runner starts.
pub const UNIT_PREFIX: &str = "runtara-kvm-";
/// The shim's log kept per run, for its end report.
const MAX_LOG_BYTES: u64 = 256 * 1024;
/// How long a stopped shim has to tear its VM down before it is killed.
const STOP_GRACE: Duration = Duration::from_secs(15);

const MIB: u64 = 1024 * 1024;
/// The longest a run that refuels may live: its lifetime, not its fuel,
/// bounds its work.
const MAX_REFUELLING_LIFETIME: u64 = 15 * 60;
/// Compiled code takes about five times its component's size in guest RAM;
/// this leaves a margin.
const CODE_PER_COMPONENT_BYTE: u64 = 6;

/// Fenders' sandbox: `fenders-shim`, `launch`, `runtime.elf` and `compile`.
#[derive(Clone, Debug)]
pub struct Sandbox {
    pub dir: PathBuf,
}

impl Sandbox {
    pub const FILES: [&str; 4] = ["fenders-shim", "launch", "runtime.elf", "compile"];

    pub fn shim(&self) -> PathBuf {
        self.dir.join("fenders-shim")
    }

    pub fn compile(&self) -> PathBuf {
        self.dir.join("compile")
    }
}

pub struct KvmLauncher {
    sandbox: Sandbox,
    cache: Cache,
    channel: Endpoint,
}

impl KvmLauncher {
    pub async fn new(sandbox: Sandbox, state: &Path) -> Result<Self, String> {
        let cache = Cache::new(state, &sandbox.compile())?;
        let channel = Endpoint::bind().await?;
        stop_left_behind().await;
        Ok(Self {
            sandbox,
            cache,
            channel,
        })
    }
}

/// `systemctl --user`, for units of the runner's own user.
fn systemctl() -> tokio::process::Command {
    let mut command = tokio::process::Command::new("systemctl");
    command
        .arg("--user")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    command
}

/// Stops the shims a runner before this one left running (it was killed):
/// their runs are reported lost by their servers, which place them again.
pub async fn stop_left_behind() {
    let Ok(listed) = systemctl()
        .args(["list-units", "--plain", "--no-legend", "--type=scope"])
        .arg(format!("{UNIT_PREFIX}*"))
        .output()
        .await
    else {
        return;
    };
    for unit in String::from_utf8_lossy(&listed.stdout)
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|unit| unit.starts_with(UNIT_PREFIX))
    {
        tracing::warn!(unit, "stopping a shim left behind");
        let _ = systemctl().args(["stop", unit]).status().await;
    }
}

/// A guest's memory in its VM: its WASM limit, and enough guest RAM for it
/// (twice, as a growing memory moves), for the compiled code of a component
/// of `component_bytes`, and for the runtime's 16 MiB. As MiB: the VM's, and
/// the guest's linear memory.
fn memory(limit_bytes: u64, component_bytes: u64) -> (u64, u64) {
    let wasm = limit_bytes.div_ceil(MIB).clamp(4, 504);
    let code = (component_bytes * CODE_PER_COMPONENT_BYTE).div_ceil(MIB);
    let guest = (wasm * 2 + 16 + code).max(64).next_multiple_of(2).min(1024);
    (
        guest,
        wasm.min((guest - 16 - code.min(guest - 16)) / 2).max(4),
    )
}

/// The shim's spec for `spec`'s run of `held` (Fenders' run contract).
fn shim_spec(
    spec: &RunSpec,
    artifact: &str,
    limits: &GuestLimits,
    held: &Held,
    sandbox: &Sandbox,
    channel: Value,
) -> Value {
    let (guest, wasm) = memory(spec.wasm_memory_bytes, held.component_bytes);
    let mut run = json!({
        "execution": spec.run.execution,
        "generation": spec.run.generation,
    });
    if let Some(trace) = &spec.run.trace_id {
        run["trace_id"] = json!(trace);
    }
    let lifetime = spec.lifetime_seconds.clamp(1, 86_400);
    let mut made = json!({
        "protocol": 1,
        "run": run,
        "channel": channel,
        "artifact": {"component": held.compiled},
        "runtime": {"dir": sandbox.dir},
        "guest": {
            "artifact": artifact,
            "mode": "command",
            "cpu_percent": 100,
            "guest_memory_mib": guest,
            "host_memory_mib": guest + 32,
            "wasm_memory_mib": wasm,
            "lifetime_seconds": lifetime,
            // A composed workflow instantiates one core instance per agent
            // and shim.
            "instances": 1000,
            "tables": 1000,
            "memories": 1000,
            "table_elements": 1_000_000,
            "host_origin": "http://api.runtara.internal",
            "env": spec.env,
            "output": {"redact_env": []},
        },
    });
    // The server's own guests (its compiler, its validator): the stack they
    // need, and fuel refilled as they yield, bounded by their lifetime.
    if let Some(stack) = limits.wasm_stack_kib {
        made["guest"]["wasm_stack_kib"] = json!(stack);
    }
    if limits.refuel_on_yield {
        made["guest"]["fuel_refuel"] = json!("yield");
        made["guest"]["lifetime_seconds"] = json!(lifetime.min(MAX_REFUELLING_LIFETIME));
    }
    made
}

pub struct Ready {
    held: Held,
    artifact: String,
    limits: GuestLimits,
}

#[async_trait]
impl Launcher for KvmLauncher {
    type Ready = Ready;
    type Guest = Shim;

    fn describe(&self) -> RunnerDescription {
        RunnerDescription {
            kind: "kvm".to_owned(),
            version: Some(env!("CARGO_PKG_VERSION").to_owned()),
            isolation: Isolation::Vm,
            memory_mib: None,
            cpu_millis: None,
            capabilities: vec![
                capability::PREWARM.to_owned(),
                capability::STDERR.to_owned(),
            ],
        }
    }

    fn ready(&self, work: &Work<'_>) -> Option<Ready> {
        self.cache
            .get(work.tenant, work.artifact)
            .map(|held| Ready {
                held,
                artifact: work.artifact.to_owned(),
                limits: work.limits,
            })
    }

    async fn prepare(&self, work: &Work<'_>, channel: &RunChannel) -> Result<Ready, String> {
        let held = self
            .cache
            .ensure(work.tenant, work.artifact, channel.workflow(work.artifact))
            .await?;
        Ok(Ready {
            held,
            artifact: work.artifact.to_owned(),
            limits: work.limits,
        })
    }

    async fn start(&self, ready: Ready, spec: &RunSpec, relay: &Relay) -> std::io::Result<Shim> {
        if spec.dry_run.is_some() {
            // Fenders' runtime does not link runtara's dry-run mocks.
            return Err(std::io::Error::other(
                "a dry run is not run in a VM: place it on a process or OCI runner",
            ));
        }
        let lease = self
            .channel
            .lease(relay)
            .await
            .map_err(std::io::Error::other)?;
        let unit = format!("{UNIT_PREFIX}{}", uuid::Uuid::new_v4().simple());
        let shim_spec = shim_spec(
            spec,
            &ready.artifact,
            &ready.limits,
            &ready.held,
            &self.sandbox,
            lease.channel(),
        );
        let mut command = tokio::process::Command::new("systemd-run");
        command
            .args([
                "--user",
                "--scope",
                "--quiet",
                "--collect",
                "-p",
                "Delegate=yes",
            ])
            .arg(format!("--unit={unit}"))
            .arg("--")
            .arg(self.sandbox.shim())
            .env("FENDERS_LOG_FORMAT", "json")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command.spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            // The spec carries the run's credential: written, never logged.
            let mut bytes = shim_spec.to_string().into_bytes();
            let written = stdin.write_all(&bytes).await;
            bytes.fill(0);
            written?;
            // A run's spec ends with its input.
            drop(stdin);
        }
        let stdout = child.stdout.take();
        let words = tokio::spawn(async move {
            let mut words = Vec::new();
            if let Some(stdout) = stdout {
                let mut lines = tokio::io::BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    words.push(line);
                }
            }
            words
        });
        let stderr = child.stderr.take();
        let log = tokio::spawn(async move {
            let mut log = Vec::new();
            if let Some(stderr) = stderr {
                let _ = stderr.take(MAX_LOG_BYTES).read_to_end(&mut log).await;
            }
            log
        });
        Ok(Shim {
            child,
            unit,
            lease,
            words: Some(words),
            log: Some(log),
            execution: spec.run.execution.clone(),
        })
    }

    fn tenants_changed(&self, told: &Registered) {
        self.cache.keep_served(told);
    }
}

/// One run's shim, in its scope.
pub struct Shim {
    child: tokio::process::Child,
    unit: String,
    lease: Lease,
    words: Option<tokio::task::JoinHandle<Vec<String>>>,
    log: Option<tokio::task::JoinHandle<Vec<u8>>>,
    execution: String,
}

/// The shim's end report: its `run ended` log line.
fn end_report(log: &[u8]) -> Option<Value> {
    String::from_utf8_lossy(log)
        .lines()
        .rev()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|line| line["message"] == "run ended")
}

/// The codes Fenders' shim reports, as runtara's failures carry them.
fn code(code: &str) -> &'static str {
    match code {
        "STOPPED" => "STOPPED",
        "OUT_OF_MEMORY" => "OUT_OF_MEMORY",
        "GUEST_KILLED" => "GUEST_KILLED",
        "NO_OUTCOME" => "NO_OUTCOME",
        "GUEST_VIOLATION" => "GUEST_VIOLATION",
        "LAUNCH_FAILED" => "LAUNCH_FAILED",
        _ => "GUEST_FAILED",
    }
}

/// How a run ended, from the shim's exit status, its end report and the
/// failed outcome it posted, if any.
fn ended(status: Option<i32>, report: Option<&Value>, posted: Option<ShimOutcome>) -> Ended {
    // Exit 0: the guest posted its outcome.
    if status == Some(0) {
        return Ended {
            state: RunState::Exited { code: 0 },
            failure: None,
        };
    }
    let reason = report
        .and_then(|report| report["reason"].as_str())
        .map(str::to_owned);
    let failure = match (posted, report) {
        (Some(posted), _) => Failure::permanent(code(&posted.code), posted.message),
        (None, Some(report)) => Failure::permanent(
            code(report["code"].as_str().unwrap_or_default()),
            reason
                .clone()
                .unwrap_or_else(|| "the guest failed".to_owned()),
        ),
        (None, None) => Failure::permanent(
            "LAUNCH_FAILED",
            match status {
                Some(2) => "the sandbox refused the run's spec",
                _ => "the sandbox ended without reporting the run",
            },
        ),
    };
    let state = match report {
        Some(report) if report["state"] == "exited" => RunState::Exited {
            code: report["exit_code"].as_i64().unwrap_or(0),
        },
        _ => RunState::Failed {
            reason: reason.unwrap_or_else(|| failure.message.clone()),
        },
    };
    Ended {
        state,
        failure: Some(failure),
    }
}

impl Shim {
    async fn reports(&mut self) -> (Vec<String>, Vec<u8>) {
        let words = match self.words.take() {
            Some(words) => words.await.unwrap_or_default(),
            None => Vec::new(),
        };
        let log = match self.log.take() {
            Some(log) => log.await.unwrap_or_default(),
            None => Vec::new(),
        };
        (words, log)
    }
}

#[async_trait]
impl Guest for Shim {
    async fn ended(&mut self) -> Ended {
        let status = self
            .child
            .wait()
            .await
            .ok()
            .and_then(|status| status.code());
        let (_, log) = self.reports().await;
        let report = end_report(&log);
        if report.is_none() {
            tracing::warn!(
                execution = %self.execution,
                status = ?status,
                log = %String::from_utf8_lossy(&log[log.len().saturating_sub(2048)..]),
                "the shim ended without its end report"
            );
        }
        ended(status, report.as_ref(), self.lease.outcome())
    }

    async fn kill(&mut self) {
        // The shim tears its VM down on SIGTERM; one that does not in time is
        // killed with everything in its scope.
        if let Some(pid) = self.child.id() {
            // SAFETY: a signal to the shim this runner started.
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGTERM);
            }
        }
        if tokio::time::timeout(STOP_GRACE, self.child.wait())
            .await
            .is_err()
        {
            let _ = systemctl()
                .args(["kill", "--signal=KILL"])
                .arg(format!("{}.scope", self.unit))
                .status()
                .await;
            let _ = self.child.start_kill();
            let _ = self.child.wait().await;
        }
        let _ = self.reports().await;
    }

    async fn output(&mut self) -> bytes::Bytes {
        self.lease.output()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_ram_covers_the_wasm_limit_and_the_code() {
        assert_eq!(memory(4 * MIB, 0), (64, 4));
        assert_eq!(memory(100 * MIB, 0), (216, 100));
        assert_eq!(memory(u64::MAX, 0), (1024, 504));
        assert_eq!(memory(16 * MIB, 5_833_255), (82, 16));
    }

    #[test]
    fn a_run_ends_as_its_guest_or_its_shim_said() {
        let posted = ended(Some(0), None, None);
        assert_eq!(posted.state, RunState::Exited { code: 0 });
        assert!(posted.failure.is_none());

        let report = json!({"message": "run ended", "state": "failed", "code": "OUT_OF_MEMORY",
            "reason": "the run ran out of memory", "outcome": "host"});
        let oom = ended(
            Some(1),
            Some(&report),
            Some(ShimOutcome {
                code: "OUT_OF_MEMORY".into(),
                message: "the run ran out of memory".into(),
            }),
        );
        assert_eq!(
            oom.state,
            RunState::Failed {
                reason: "the run ran out of memory".into()
            }
        );
        assert_eq!(oom.failure.unwrap().code, "OUT_OF_MEMORY");

        let quiet = json!({"message": "run ended", "state": "exited", "code": "NO_OUTCOME",
            "exit_code": 0, "reason": "the guest exited without posting an outcome"});
        let quiet = ended(Some(1), Some(&quiet), None);
        assert_eq!(quiet.state, RunState::Exited { code: 0 });
        assert_eq!(quiet.failure.unwrap().code, "NO_OUTCOME");

        let refused = ended(Some(2), None, None);
        assert_eq!(refused.failure.unwrap().code, "LAUNCH_FAILED");
    }

    #[test]
    fn the_end_report_is_the_last_run_ended_line() {
        let log = b"{\"message\":\"launcher\"}\nnot json\n{\"message\":\"run ended\",\"state\":\"stopped\"}\n";
        assert_eq!(end_report(log).unwrap()["state"], "stopped");
        assert!(end_report(b"{\"message\":\"launcher\"}\n").is_none());
    }

    #[test]
    fn a_shims_spec_has_no_way_out_but_the_workflow_api() {
        let spec: RunSpec = serde_json::from_value(json!({
            "protocol": 1,
            "run": {"execution": "e-1", "generation": 2},
            "channel": {"endpoint": "https://runtara:7444", "credential": "secret",
                        "trust": {"ca_pem": "x"}},
            "wasm_memory_bytes": 64 * MIB,
            "lifetime_seconds": 30,
            "env": {"A": "b"},
        }))
        .unwrap_or_else(|error| panic!("{error}"));
        let held = Held {
            compiled: "/state/c.cwasm".into(),
            component_bytes: 1000,
        };
        let sandbox = Sandbox {
            dir: "/sandbox".into(),
        };
        let made = shim_spec(
            &spec,
            &"a".repeat(64),
            &GuestLimits::default(),
            &held,
            &sandbox,
            json!({"endpoint": "x"}),
        );
        let guest = &made["guest"];
        for absent in [
            "tcp_allow",
            "http_allow",
            "http_public_targets",
            "egress_budget",
            "dns_server",
        ] {
            assert!(guest.get(absent).is_none(), "{absent}");
        }
        assert_eq!(guest["wasm_memory_mib"], 64);
        assert_eq!(guest["env"]["A"], "b");
        assert_eq!(made["channel"]["endpoint"], "x");
        // The runtara credential is not in the shim's spec.
        assert!(!made.to_string().contains("secret"));
        // A tenant's run has the sandbox's fuel and stack.
        assert!(guest.get("fuel_refuel").is_none());
        assert!(guest.get("wasm_stack_kib").is_none());
        // The server's own guests refuel as they yield, for at most 15 minutes.
        let platform = GuestLimits {
            wasm_stack_kib: Some(8192),
            refuel_on_yield: true,
        };
        let mut long = spec;
        long.lifetime_seconds = 3600;
        let made = shim_spec(
            &long,
            &"a".repeat(64),
            &platform,
            &held,
            &sandbox,
            json!({}),
        );
        assert_eq!(made["guest"]["fuel_refuel"], "yield");
        assert_eq!(made["guest"]["wasm_stack_kib"], 8192);
        assert_eq!(made["guest"]["lifetime_seconds"], 900);
    }
}
