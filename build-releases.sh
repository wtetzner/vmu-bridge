#!/usr/bin/env bash
set -euo pipefail

root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
cd "$root"

if [[ $# != 1 ]]; then
    echo "Usage: $0 {macos|linux|windows|dreamcast}" >&2
    exit 2
fi

case "$1" in
    macos) asset=vmu-bridge-macos-universal.tar.gz ;;
    linux) asset=vmu-bridge-linux-x86_64.tar.gz ;;
    windows) asset=vmu-bridge-windows-x86_64.zip ;;
    dreamcast) asset=vmu-bridge-dreamcast.zip ;;
    *) echo "Unknown release platform: $1" >&2; exit 2 ;;
esac

cargo_command=${CARGO:-cargo}
target_dir="$root/build/release-target"
release_dir="$root/build/release"
mkdir -p "$release_dir"
work=$(mktemp -d "$root/build/release-package.XXXXXX")
trap 'rm -rf -- "$work"' EXIT
package="$work/package"
mkdir -p "$package/notices"
cp LICENSE "$package/LICENSE"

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
    "$cargo_command" build --manifest-path client/Cargo.toml --target-dir "$target_dir" \
        --locked --release --target "$1"
    copy_client_dependency_notices "$1"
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
    local revision chain newlib_root gcc_root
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

    cp kos/doc/license/LICENSE.KOS "$package/notices/KallistiOS.txt"
    cp kos/doc/license/LICENSE.BSD "$package/notices/KallistiOS-BSD.txt"
    cp kos/AUTHORS "$package/notices/KallistiOS-authors.txt"
    cp "${boot_notices[0]}" "$package/notices/mkdcdisc.txt"
    newlib_root=$(basename "${newlib_archives[0]}" .tar.gz)
    gcc_root=$(basename "${gcc_archives[0]}" .tar.xz)
    tar -xOf "${newlib_archives[0]}" "$newlib_root/COPYING.NEWLIB" > "$package/notices/Newlib.txt"
    tar -xOf "${gcc_archives[0]}" "$gcc_root/COPYING3" > "$package/notices/GCC-GPL-3.0.txt"
    tar -xOf "${gcc_archives[0]}" "$gcc_root/COPYING.RUNTIME" > "$package/notices/GCC-Runtime-Exception.txt"
}

case "$1" in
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
        build_client x86_64-unknown-linux-musl
        cp "$target_dir/x86_64-unknown-linux-musl/release/vmu-bridge" "$package/vmu-bridge"
        copy_rust_notice
        ;;
    windows)
        build_client x86_64-pc-windows-msvc
        cp "$target_dir/x86_64-pc-windows-msvc/release/vmu-bridge.exe" "$package/vmu-bridge.exe"
        copy_rust_notice
        ;;
    dreamcast)
        "${MAKE:-make}" disc
        cp build/gdemu/disc.cdi "$package/disc.cdi"
        copy_dreamcast_notices
        ;;
esac

case "$asset" in
    *.tar.gz)
        tar -czf "$work/$asset" -C "$package" vmu-bridge LICENSE notices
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
