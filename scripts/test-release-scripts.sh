#!/usr/bin/env bash
set -euo pipefail

root_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
temp_root="${TMPDIR:-/tmp}"
work_dir="$(mktemp -d "${temp_root%/}/harness-release-test.XXXXXX")"
trap 'rm -rf -- "$work_dir"' EXIT

fail() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

sha256() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    else
        shasum -a 256 "$1" | awk '{print $1}'
    fi
}

case "$(uname -s):$(uname -m)" in
    Linux:x86_64 | Linux:amd64)
        target="x86_64-unknown-linux-gnu"
        ;;
    Darwin:x86_64 | Darwin:amd64)
        target="x86_64-apple-darwin"
        ;;
    Darwin:arm64 | Darwin:aarch64)
        target="aarch64-apple-darwin"
        ;;
    *)
        fail "unsupported test host"
        ;;
esac

version="v0.1.0"
fake_binary="$work_dir/harness"
cat >"$fake_binary" <<'EOF'
#!/usr/bin/env bash
if [[ "${1:-}" == "--version" ]]; then
    printf '%s\n' 'harness 0.1.0'
else
    exit 2
fi
EOF
chmod 0755 "$fake_binary"

release_root="$work_dir/releases"
release_dir="$release_root/$version"
mkdir -p -- "$release_dir"
archive="$("$root_dir/scripts/package-release.sh" \
    "$version" "$target" "$fake_binary" "$release_dir")"
archive_name="$(basename "$archive")"
(
    cd "$release_dir"
    printf '%s  %s\n' "$(sha256 "$archive_name")" "$archive_name" >SHA256SUMS
)

install_dir="$work_dir/install"
HARNESS_RELEASE_BASE_URL="file://$release_root" \
    "$root_dir/scripts/install.sh" --version "$version" --target "$target" --install-dir "$install_dir"
[[ "$("$install_dir/harness" --version)" == "harness 0.1.0" ]] || \
    fail "installed binary failed its version check"

printf 'corruption' >>"$archive"
tampered_install_dir="$work_dir/tampered-install"
if HARNESS_RELEASE_BASE_URL="file://$release_root" \
    "$root_dir/scripts/install.sh" --version "$version" --target "$target" \
    --install-dir "$tampered_install_dir" >/dev/null 2>&1; then
    fail "installer accepted an archive with an invalid checksum"
fi
[[ ! -e "$tampered_install_dir/harness" ]] || fail "tampered archive left an installed binary"

windows_dir="$work_dir/windows"
windows_archive="$("$root_dir/scripts/package-release.sh" \
    "$version" x86_64-pc-windows-msvc "$fake_binary" "$windows_dir")"
python3 - "$windows_archive" <<'PY'
import sys
import zipfile

with zipfile.ZipFile(sys.argv[1]) as archive:
    assert archive.namelist() == ["harness.exe", "README.md", "LICENSE-APACHE", "LICENSE-MIT"]
PY

if "$root_dir/scripts/package-release.sh" "not-a-version" "$target" \
    "$fake_binary" "$work_dir/invalid" >/dev/null 2>&1; then
    fail "packager accepted an invalid version"
fi

printf 'Release script tests passed for %s.\n' "$target"
