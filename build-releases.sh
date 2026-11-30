#!/usr/bin/env bash
set -euo pipefail

root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
cd "$root"

if [[ $# -gt 1 ]]; then
    echo "Usage: $0 [macos|linux|windows]" >&2
    exit 2
fi

platform=${1:-all}
case "$platform" in
    all|--prepare-receiver) ;;
    macos) asset=vmu-bridge-macos-universal.tar.gz ;;
    linux) asset=vmu-bridge-linux-x86_64.tar.gz ;;
    windows) asset=vmu-bridge-windows-x86_64.zip ;;
    *) echo "Unknown release platform: $platform" >&2; exit 2 ;;
esac

cargo_command=${CARGO:-cargo}
target_dir="$root/build/release-target"
release_dir="$root/build/release"
mkdir -p "$root/build"
work=$(mktemp -d "$root/build/release-package.XXXXXX")
trap 'rm -rf -- "$work"' EXIT

copy_client_dependency_notices() {
    local metadata="$work/cargo-metadata.json"
    "$cargo_command" metadata --manifest-path client/Cargo.toml --format-version 1 \
        --locked --filter-platform "$1" > "$metadata"
    "${PYTHON:-python3}" - "$metadata" "$package/notices" <<'PY'
import json
from pathlib import Path
from shutil import copyfile
import sys

metadata = json.loads(Path(sys.argv[1]).read_text(encoding="utf-8"))
destination = Path(sys.argv[2])
resolved = {node["id"] for node in metadata["resolve"]["nodes"]}
dependencies = resolved.difference(metadata["workspace_members"])
notice_prefixes = ("LICENSE", "LICENCE", "COPYING", "COPYRIGHT", "NOTICE")

for crate in metadata["packages"]:
    if crate["id"] not in dependencies:
        continue
    source = Path(crate["manifest_path"]).parent
    notices = {
        path for path in source.iterdir()
        if path.is_file() and path.name.upper().startswith(notice_prefixes)
    }
    if crate["license_file"]:
        notices.add(source / crate["license_file"])
    if not notices:
        raise SystemExit(f"No license or notice files found for {crate['name']} {crate['version']}")
    folder = destination / f"{crate['name']}-{crate['version']}"
    folder.mkdir(exist_ok=True)
    for notice in sorted(notices):
        copyfile(notice, folder / notice.name)
PY
}

build_client() {
    local target=$1 builder=${2:-$cargo_command}
    "$builder" build --manifest-path client/Cargo.toml --target-dir "$target_dir" \
        --locked --release --target "$target"
    copy_client_dependency_notices "$target"
}

copy_rust_notice() {
    local sysroot notice
    sysroot=$(rustc --print sysroot)
    if command -v cygpath >/dev/null; then
        sysroot=$(cygpath -u "$sysroot")
    fi
    notice="$sysroot/share/doc/rust/COPYRIGHT-library.html"
    if [[ ! -f "$notice" ]]; then
        echo "Rust library notices are missing. Run rustup component add rust-docs." >&2
        return 1
    fi
    cp "$notice" "$package/notices/Rust-library.html"
}

copy_dreamcast_notices() {
    local notices=$1 revision chain newlib_root gcc_root
    local -a newlib_archives gcc_archives boot_notices
    revision=$(git -C kos rev-parse HEAD)
    chain="$root/build/kos-chain/$revision/dreamcast/utils/kos-chain"
    shopt -s nullglob
    newlib_archives=("$chain"/newlib-*.tar.gz)
    gcc_archives=("$chain"/gcc-*.tar.xz)
    boot_notices=("$root"/build/disc-tools/mkdcdisc-*/LICENSE)
    shopt -u nullglob
    if [[ ${#newlib_archives[@]} != 1 || ${#gcc_archives[@]} != 1 || ${#boot_notices[@]} != 1 ]]; then
        echo "Expected the SH-4 Newlib and GCC source archives and the mkdcdisc license from make disc." >&2
        return 1
    fi

    cp kos/doc/license/LICENSE.KOS "$notices/KallistiOS.txt"
    cp kos/doc/license/LICENSE.BSD "$notices/KallistiOS-BSD.txt"
    cp kos/AUTHORS "$notices/KallistiOS-authors.txt"
    cp "${boot_notices[0]}" "$notices/mkdcdisc.txt"
    newlib_root=$(basename "${newlib_archives[0]}" .tar.gz)
    gcc_root=$(basename "${gcc_archives[0]}" .tar.xz)
    tar -xOf "${newlib_archives[0]}" "$newlib_root/COPYING.NEWLIB" > "$notices/Newlib.txt"
    tar -xOf "${gcc_archives[0]}" "$gcc_root/COPYING3" > "$notices/GCC-GPL-3.0.txt"
    tar -xOf "${gcc_archives[0]}" "$gcc_root/COPYING.RUNTIME" > "$notices/GCC-Runtime-Exception.txt"
}

prepare_receiver() {
    local destination=$1
    "${MAKE:-make}" disc
    mkdir -p "$destination/notices"
    cp build/vmu-bridge.elf build/gdemu/disc.cdi "$destination/"
    copy_dreamcast_notices "$destination/notices"
}

if [[ "$platform" == --prepare-receiver ]]; then
    prepare_receiver "$root/build/release-receiver"
    exit 0
fi

receiver_dir=${VMU_BRIDGE_RECEIVER_DIR:-}
if [[ -z "$receiver_dir" ]]; then
    receiver_dir="$work/receiver"
    prepare_receiver "$receiver_dir"
fi
if [[ ! -s "$receiver_dir/disc.cdi" || ! -s "$receiver_dir/vmu-bridge.elf" ||
      ! -d "$receiver_dir/notices" ]]; then
    echo "Incomplete Dreamcast receiver in $receiver_dir. Expected disc.cdi, vmu-bridge.elf, and notices." >&2
    exit 1
fi

if [[ "$platform" == all ]]; then
    failed=()
    for platform in macos linux windows; do
        printf '\nBuilding %s release...\n' "$platform"
        if ! VMU_BRIDGE_RECEIVER_DIR="$receiver_dir" "$BASH" "$root/${BASH_SOURCE[0]##*/}" "$platform"; then
            failed+=("$platform")
        fi
    done
    if (( ${#failed[@]} )); then
        printf 'Failed release targets: %s\n' "${failed[*]}" >&2
        exit 1
    fi
    exit 0
fi

package="$work/package"
mkdir -p "$release_dir" "$package/notices"
cp LICENSE "$receiver_dir/disc.cdi" "$receiver_dir/vmu-bridge.elf" "$package/"
cp -R "$receiver_dir/notices/." "$package/notices/"

case "$platform" in
    macos)
        build_client aarch64-apple-darwin
        build_client x86_64-apple-darwin
        lipo -create -output "$package/vmu-bridge" \
            "$target_dir/aarch64-apple-darwin/release/vmu-bridge" \
            "$target_dir/x86_64-apple-darwin/release/vmu-bridge"
        lipo "$package/vmu-bridge" -verify_arch arm64 x86_64
        chmod +x "$package/vmu-bridge"
        copy_rust_notice
        ;;
    linux)
        # macOS's default C linker cannot link the Rust musl target's ELF objects.
        if [[ $(uname -s) == Darwin &&
              -z ${CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER:-} &&
              -z ${CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS:-} &&
              -z ${RUSTFLAGS:-} && -z ${CARGO_ENCODED_RUSTFLAGS:-} ]]; then
            export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS='-C linker-flavor=ld.lld'
        fi
        build_client x86_64-unknown-linux-musl
        cp "$target_dir/x86_64-unknown-linux-musl/release/vmu-bridge" "$package/vmu-bridge"
        copy_rust_notice
        ;;
    windows)
        if [[ $(uname -s) == Darwin && -z ${CARGO:-} &&
              -z ${CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER:-} ]]; then
            if ! command -v cross >/dev/null; then
                echo "The Windows build on macOS needs cross and its MSVC container image." >&2
                exit 1
            fi
            build_client x86_64-pc-windows-msvc cross
        else
            build_client x86_64-pc-windows-msvc
        fi
        cp "$target_dir/x86_64-pc-windows-msvc/release/vmu-bridge.exe" "$package/vmu-bridge.exe"
        copy_rust_notice
        ;;
esac

case "$asset" in
    *.tar.gz)
        tar -czf "$work/$asset" -C "$package" vmu-bridge vmu-bridge.elf disc.cdi LICENSE notices
        ;;
    *.zip)
        "${PYTHON:-python3}" - "$package" "$work/$asset" <<'PY'
from pathlib import Path
import sys
from zipfile import ZIP_DEFLATED, ZipFile

package = Path(sys.argv[1])
with ZipFile(sys.argv[2], "w", ZIP_DEFLATED) as archive:
    for entry in sorted(package.rglob("*")):
        if entry.is_file():
            archive.write(entry, entry.relative_to(package).as_posix())
PY
        ;;
esac

mv -- "$work/$asset" "$release_dir/$asset"
printf 'Built %s\n' "$release_dir/$asset"
