#!/usr/bin/env bash
# Frees disk space used by Cargo build artifacts in both workspaces (the server in the
# repo root, the clients in ./clients). Build output is fully regenerable; the cost is a
# slower next build.
#
#   scripts/clean-target.sh                # remove stale incremental caches & artifacts (>14 days)
#   scripts/clean-target.sh --incremental  # remove all debug incremental caches (keeps deps/release)
#   scripts/clean-target.sh --all          # remove the whole dev profile (no extra tools needed)
#
# Install cargo-sweep with `cargo install cargo-sweep` to also prune old deps/artifacts in the
# default mode.
set -euo pipefail

cd "$(dirname "$0")/.."

days=14
mode=sweep
case "${1:-}" in
    "") ;;
    --incremental) mode=incremental ;;
    --all) mode=all ;;
    *)
        echo "usage: $0 [--incremental | --all]" >&2
        exit 2
        ;;
esac

echo "before:"
du -sh target clients/target 2>/dev/null || true

has_sweep=0
if command -v cargo-sweep >/dev/null; then
    has_sweep=1
fi

if [[ $mode == sweep && $has_sweep -eq 0 ]]; then
    echo "note: cargo-sweep not installed; pruning only incremental caches older than ${days} days" >&2
fi

for dir in . clients; do
    inc="$dir/target/debug/incremental"
    case $mode in
        all)
            (cd "$dir" && cargo clean --profile dev)
            ;;
        incremental)
            rm -rf "$inc"
            ;;
        sweep)
            # cargo-sweep does not prune debug/incremental/<crate>-<hash> directories,
            # which make up the bulk of target/ bloat.
            if [[ -d "$inc" ]]; then
                find "$inc" -mindepth 1 -maxdepth 1 -type d -mmin "+$((days * 24 * 60))" -exec rm -rf {} +
            fi
            if [[ $has_sweep -eq 1 ]]; then
                (cd "$dir" && cargo sweep --time "$days")
            fi
            ;;
    esac
done

echo "after:"
du -sh target clients/target 2>/dev/null || true
