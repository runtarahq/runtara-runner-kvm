# runtara-runner-kvm agent guide

A runtara runner: each workflow run is a KVM virtual machine of its own, by
Fenders' sandbox (`fenders-shim`, per its run contract,
`docs/RUN-CONTRACT.md` in runtarahq/fenders). It is runtara's runner SDK
(`runtara-runner-sdk`) with a KVM launcher:
- `src/launcher.rs`: the shim's spec, its scope, how a run ended;
- `src/channel.rs`: the run channel each shim is given;
- `src/cache.rs`: compiled workflows, per tenant;
- `src/bin/runtara-runner-kvm-helper.rs`: the root helper, a uid per run,
  and `src/fds.rs`, how runner and helper talk.

## Rules

- Upstream first. What another runner or runtara itself would use goes to
  runtarahq/runtara. What the sandbox or its contract needs goes to
  runtarahq/fenders. Both by pull request.
- Pins: `revisions.env` names runtara (`RUNTARA_REF`, the same commit as the
  `rev` in `Cargo.toml`) and Fenders' sandbox (`FENDERS_SANDBOX_REF`).
- Credentials never enter WASM, the VM or the shim. A shim gets a credential
  minted for its run, on this runner's own endpoint. The launch credential
  stays in the runner.
- A guest gets no network of its own: the spec never carries `tcp_allow`,
  `http_allow`, `http_public_targets`, `dns_server` or `egress_budget`, and
  the endpoint refuses `/v1/run/egress`.
- It never runs as root. Root is the helper's alone, and the helper does
  only what needs it: never a uid, a path or a sandbox the runner names, no
  network for a guest, and stops only for units it started. Keep it so, and
  keep it small. Rootless (one uid for every run) is asked for by name, for
  hosts whose runs all belong to one owner.
- Never print, log or commit credential values. The shim's spec carries the
  run's credential: it is written to the shim, never logged.

## Verification

- `cargo fmt --all -- --check`
- `cargo clippy --workspace --all-targets --locked -- -D warnings`
- `cargo test --workspace --locked`
- `scripts/build-sandbox.sh OUT`: on Linux x86-64, with the musl target
- `e2e/test_with_runtara.sh RUNTARA_CHECKOUT SANDBOX_DIR`: on Linux x86-64
  with `/dev/kvm` and a systemd user manager, with Postgres and docker as
  runtara's suites need.
