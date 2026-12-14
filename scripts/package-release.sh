#!/usr/bin/env bash
set -euo pipefail

usage() {
    cat <<'EOF'
Usage: package-release.sh VERSION TARGET BINARY [OUTPUT_DIR]

Package a Harness binary and its licenses as a versioned release archive.
VERSION must be a v-prefixed semantic version matching the binary version.
EOF
}

fail() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

if [[ "${1:-}" == "--help" || "${1:-}" == "-h" ]]; then
    usage
    exit 0
fi
if [[ $# -lt 3 || $# -gt 4 ]]; then
    usage >&2
    exit 2
fi

version="$1"
target="$2"
binary="$3"
root_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
output_dir="${4:-$root_dir/dist}"
version_pattern='^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-[0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*)?(\+[0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*)?$'

[[ "$version" =~ $version_pattern ]] || fail "invalid semantic version tag: $version"
[[ -f "$binary" ]] || fail "binary does not exist: $binary"

case "$target" in
    x86_64-unknown-linux-gnu | x86_64-apple-darwin | aarch64-apple-darwin)
        archive_name="harness-${version}-${target}.tar.gz"
        binary_name="harness"
        archive_kind="tar.gz"
        ;;
    x86_64-pc-windows-msvc)
        archive_name="harness-${version}-${target}.zip"
        binary_name="harness.exe"
        archive_kind="zip"
        ;;
    *)
        fail "unsupported release target: $target"
        ;;
esac

mkdir -p -- "$output_dir"
temp_root="${TMPDIR:-/tmp}"
staging_dir="$(mktemp -d "${temp_root%/}/harness-package.XXXXXX")"
trap 'rm -rf -- "$staging_dir"' EXIT

cp -- "$binary" "$staging_dir/$binary_name"
cp -- "$root_dir/README.md" "$root_dir/LICENSE-APACHE" "$root_dir/LICENSE-MIT" "$staging_dir/"
chmod 0755 "$staging_dir/$binary_name"
archive_path="$output_dir/$archive_name"

case "$archive_kind" in
    tar.gz)
        tar -czf "$archive_path" -C "$staging_dir" \
            "$binary_name" README.md LICENSE-APACHE LICENSE-MIT
        ;;
    zip)
        command -v python3 >/dev/null 2>&1 || fail "python3 is required to create Windows archives"
        python3 - "$archive_path" "$staging_dir" "$binary_name" <<'PY'
import sys
import zipfile
from pathlib import Path

archive_path, staging_dir, binary_name = sys.argv[1:]
with zipfile.ZipFile(archive_path, "w", compression=zipfile.ZIP_DEFLATED) as archive:
    for name in (binary_name, "README.md", "LICENSE-APACHE", "LICENSE-MIT"):
        archive.write(Path(staging_dir) / name, arcname=name)
PY
        ;;
esac

printf '%s\n' "$archive_path"
