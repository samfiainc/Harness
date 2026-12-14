#!/usr/bin/env bash
set -euo pipefail

usage() {
    cat <<'EOF'
Usage: install.sh --version VERSION [--target TARGET] [--install-dir DIR]

Install a checksum-verified Harness release on Linux or macOS.
The default installation directory is ~/.local/bin.
EOF
}

fail() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

detect_target() {
    case "$(uname -s):$(uname -m)" in
        Linux:x86_64 | Linux:amd64)
            printf '%s\n' x86_64-unknown-linux-gnu
            ;;
        Darwin:x86_64 | Darwin:amd64)
            printf '%s\n' x86_64-apple-darwin
            ;;
        Darwin:arm64 | Darwin:aarch64)
            printf '%s\n' aarch64-apple-darwin
            ;;
        *)
            fail "unsupported host; select a release archive manually for this platform"
            ;;
    esac
}

sha256() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | awk '{print $1}'
    elif command -v openssl >/dev/null 2>&1; then
        openssl dgst -sha256 "$1" | awk '{print $NF}'
    else
        fail "sha256sum, shasum, or openssl is required to verify downloads"
    fi
}

download() {
    local url="$1"
    local destination="$2"

    case "$url" in
        https://*)
            curl --fail --silent --show-error --location \
                --proto '=https' --proto-redir '=https' \
                --output "$destination" "$url"
            ;;
        file://*)
            # File URLs support offline mirrors and local release-script tests.
            curl --fail --silent --show-error --location \
                --proto '=file' --proto-redir '=file' \
                --output "$destination" "$url"
            ;;
        *)
            fail "release downloads must use HTTPS: $url"
            ;;
    esac
}

version=""
target=""
install_dir="${HARNESS_INSTALL_DIR:-}"
while [[ $# -gt 0 ]]; do
    case "$1" in
        --version)
            [[ $# -ge 2 ]] || fail "--version requires a value"
            version="$2"
            shift 2
            ;;
        --target)
            [[ $# -ge 2 ]] || fail "--target requires a value"
            target="$2"
            shift 2
            ;;
        --install-dir)
            [[ $# -ge 2 ]] || fail "--install-dir requires a value"
            install_dir="$2"
            shift 2
            ;;
        --help | -h)
            usage
            exit 0
            ;;
        *)
            usage >&2
            fail "unknown argument: $1"
            ;;
    esac
done

version_pattern='^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-[0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*)?(\+[0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*)?$'
[[ "$version" =~ $version_pattern ]] || fail "--version must be a v-prefixed semantic version"
if [[ -z "$target" ]]; then
    target="$(detect_target)"
fi
case "$target" in
    x86_64-unknown-linux-gnu | x86_64-apple-darwin | aarch64-apple-darwin) ;;
    *) fail "unsupported installer target: $target" ;;
esac
if [[ -z "$install_dir" ]]; then
    [[ -n "${HOME:-}" ]] || fail "set --install-dir when HOME is unavailable"
    install_dir="$HOME/.local/bin"
fi
command -v curl >/dev/null 2>&1 || fail "curl is required"
command -v tar >/dev/null 2>&1 || fail "tar is required"

archive_name="harness-${version}-${target}.tar.gz"
base_url="${HARNESS_RELEASE_BASE_URL:-https://github.com/samfiainc/Harness/releases/download}"
base_url="${base_url%/}"
temp_root="${TMPDIR:-/tmp}"
work_dir="$(mktemp -d "${temp_root%/}/harness-install.XXXXXX")"
temporary_binary=""
cleanup() {
    rm -rf -- "$work_dir"
    if [[ -n "$temporary_binary" ]]; then
        rm -f -- "$temporary_binary"
    fi
}
trap cleanup EXIT

download "$base_url/$version/SHA256SUMS" "$work_dir/SHA256SUMS"
download "$base_url/$version/$archive_name" "$work_dir/$archive_name"
expected_checksum="$(awk -v name="$archive_name" '$2 == name {print $1}' "$work_dir/SHA256SUMS")"
[[ "$expected_checksum" =~ ^[0-9a-f]{64}$ ]] || \
    fail "SHA256SUMS has no unique valid entry for $archive_name"
actual_checksum="$(sha256 "$work_dir/$archive_name")"
[[ "$actual_checksum" == "$expected_checksum" ]] || fail "checksum mismatch for $archive_name"

mkdir -p -- "$work_dir/extracted"
while IFS= read -r member; do
    case "$member" in
        harness | README.md | LICENSE-APACHE | LICENSE-MIT) ;;
        *) fail "unexpected archive member: $member" ;;
    esac
done < <(tar -tzf "$work_dir/$archive_name")
tar -xzf "$work_dir/$archive_name" -C "$work_dir/extracted"
[[ -f "$work_dir/extracted/harness" && ! -L "$work_dir/extracted/harness" ]] || \
    fail "release archive does not contain a regular harness binary"
reported_version="$("$work_dir/extracted/harness" --version)"
[[ "$reported_version" == "harness ${version#v}" ]] || \
    fail "binary reports an unexpected version: $reported_version"

mkdir -p -- "$install_dir"
temporary_binary="$install_dir/.harness.$$"
install -m 0755 "$work_dir/extracted/harness" "$temporary_binary"
mv -f -- "$temporary_binary" "$install_dir/harness"
temporary_binary=""
printf 'Installed %s to %s\n' "$reported_version" "$install_dir/harness"
