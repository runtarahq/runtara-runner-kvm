# runtara-runner-kvm

A [runtara](https://github.com/runtarahq/runtara) runner that runs each
workflow in a KVM virtual machine of its own, by
[Fenders](https://github.com/runtarahq/fenders)' sandbox: `fenders-shim`
starts `launch`, which runs `runtime.elf` and the workflow in the VM.

- **One VM per run,** with its memory held by the cgroup scope it starts in,
  and the VMM confined (seccomp, Landlock).
- **The launch credential never reaches the VM or the shim.** Each shim is
  given a run channel of the runner's: an HTTPS endpoint on loopback, under
  a CA made at start, with a credential minted for that run alone. The
  runner relays the guest's workflow API calls to the run's real channel
  with the launch's credential, keeps the guest's standard error, and turns
  the shim's report into how the run ended. Guests have no network of their
  own: the spec gives them none.
- **Workflows are compiled once per tenant,** by the sandbox's `compile`,
  and kept per tenant and per `compile`. What is held for a tenant goes when
  the runner stops serving it.
- **runtara's executor protocol:** it listens for placements, or asks for
  them (`RUNTARA_EXECUTOR_PULL=true`), and serves only the tenants its
  servers' placement groups give it.

## Rootless, for now

It never runs as root. Today every run's shim runs as the runner's own user,
in the cgroup subtree systemd delegates to that user. The VM and the VMM's
confinement are the same, but every run shares one uid. That suits a host
whose runs all belong to one owner (dev, CI, a single tenant), and is asked
for by name: `RUNTARA_RUNNER_KVM_ROOTLESS=true`. A uid of each run's own, for
hosts shared by tenants, is to come.

## Run it

Linux x86-64 with `/dev/kvm` (the runner's user in the `kvm` group), cgroup
v2, Landlock, and a systemd user manager for that user (`loginctl
enable-linger`).

```sh
RUNTARA_EXECUTOR_SERVER_URL=https://runtara:7444 \
RUNTARA_EXECUTOR_TLS_DIR=/etc/runtara-runner/tls \
RUNTARA_EXECUTOR_STATE_DIR=/var/lib/runtara-runner \
RUNTARA_RUNNER_KVM_SANDBOX=/opt/fenders-sandbox \
RUNTARA_RUNNER_KVM_ROOTLESS=true \
    runtara-runner-kvm
```

It takes every runtara runner's settings (`RUNTARA_EXECUTOR_*`, as in
runtarahq/runtara-runner-process), and:

| Variable | Meaning |
|---|---|
| `RUNTARA_EXECUTOR_STATE_DIR` | Where compiled workflows are kept |
| `RUNTARA_RUNNER_KVM_SANDBOX` | Fenders' sandbox: `fenders-shim`, `launch`, `runtime.elf`, `compile`, and `SHA256SUMS`, which is checked |
| `RUNTARA_RUNNER_KVM_ROOTLESS` | `true`: every run as the runner's own user |

The sandbox is Fenders' `fenders-sandbox-<commit>.tar.gz`, of the commit
`FENDERS_SANDBOX_REF` names (`revisions.env`).

At start it checks `/dev/kvm`, the sandbox and the systemd user manager, and
stops shims a runner before it left running. On stopping it stops its own.

A dry run is refused: Fenders' runtime does not link runtara's dry-run
mocks. Place dry runs on a process or OCI runner.

## Build and test

```sh
cargo build --release
cargo test
e2e/test_with_runtara.sh RUNTARA_CHECKOUT SANDBOX_DIR
```

The last runs runtara's own executor suites with this runner in the
executor's place, on a host as above.

## License

AGPL-3.0-or-later, as runtara.
