#!/bin/bash
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
linker=${1:-"$here/cc-rust-lld"}

if [[ "$(uname -s)" != Linux || "$(uname -m)" != aarch64 ]]; then
    printf '%s\n' "cc-rust-lld: skipping Linux aarch64 link check on $(uname -s)/$(uname -m)"
    exit 0
fi

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# 1. Missing bundled rust-lld fails loudly with exit 125 (never falls back to GNU ld).
cat > "$tmp/fake-rustc" <<EOF
#!/bin/sh
printf '%s\n' "$tmp/empty-sysroot"
EOF
chmod +x "$tmp/fake-rustc"
status=0
err=$(RUSTC="$tmp/fake-rustc" "$linker" --version 2>&1) || status=$?
if [[ "$status" != 125 ]] || [[ "$err" != *"bundled rust-lld not found"* ]]; then
    printf 'cc-rust-lld: expected exit 125 on missing ld.lld, got status=%s err=%s\n' "$status" "$err" >&2
    exit 1
fi

# 2. Real rustc link succeeds, runs cleanly, and records LLD in ELF .comment.
cat > "$tmp/hello.rs" <<'EOF'
fn main() {
    println!("cc-rust-lld-ok");
}
EOF
rustc -C "linker=$linker" "$tmp/hello.rs" -o "$tmp/hello"
out=$("$tmp/hello")
if [[ "$out" != "cc-rust-lld-ok" ]]; then
    printf 'cc-rust-lld: linked binary printed %q, expected cc-rust-lld-ok\n' "$out" >&2
    exit 1
fi

comment=$(readelf -p .comment "$tmp/hello")
if [[ "$comment" != *"Linker: LLD"* ]]; then
    printf 'cc-rust-lld: ELF .comment did not show LLD:\n%s\n' "$comment" >&2
    exit 1
fi

printf '%s\n' 'cc-rust-lld missing-lld guard, execution, and ELF LLD checks passed'
