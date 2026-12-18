#!/usr/bin/env bash
# Builds the sandbox the runner runs workflows in, into OUT:
#   fenders-shim  one per run: starts its VM and relays its calls (shim/)
#   compile       checks a workflow's component and compiles it (compile/)
#   runtime.elf   the guest runtime that runs it in the VM (guest/)
# and writes OUT/SHA256SUMS over the sandbox's files OUT then holds. On
# Linux x86-64, with the musl target (rustup target add
# x86_64-unknown-linux-musl).
#
#   scripts/build-sandbox.sh OUT
set -euo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
out=${1:?usage: $0 OUT}
[[ $(uname -sm) == 'Linux x86_64' ]] || { echo 'Build on Linux x86-64.' >&2; exit 2; }
mkdir -p "$out"
out=$(cd "$out" && pwd)
target=x86_64-unknown-linux-musl
cd "$here"

cargo build --locked --release -p runtara-kvm-compile -p runtara-kvm-shim
install -m 0755 target/release/compile "$out/compile"
install -m 0755 target/release/shim "$out/fenders-shim"

# Static, not position-independent: the VM loads it where it was linked.
cargo rustc --locked --profile guest -p runtara-kvm-guest --bin runtime --target "$target" \
    -- -C relocation-model=static
install -m 0755 "target/$target/guest/runtime" "$out/runtime.elf"

cd "$out"
files=()
for file in fenders-shim launch runtime.elf compile; do
    [ -e "$file" ] && files+=("$file")
done
sha256sum "${files[@]}" > SHA256SUMS
cat SHA256SUMS
