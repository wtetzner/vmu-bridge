#!/usr/bin/env bash
set -euo pipefail

here=$(cd -- "$(dirname -- "$0")" && pwd)
build=$(cd -- "$here/.." && pwd)/build/vmu-transfer
make_command=${1:-make}
tools="$build/disc-tools"
image="$build/gdemu"
export TMPDIR="$build/tmp"
mkdir -p "$tools" "$image" "$TMPDIR"

# Pin both packaging inputs. The native build uses the host C/C++ compiler
# and a static libisofs, without a preinstalled mkdcdisc or pkg-config.
mkdcdisc_revision=5f9e14f9d62236ebe0a3b620a97e7e61d85ef74c
mkdcdisc="$tools/mkdcdisc-$mkdcdisc_revision"
libisofs="$tools/libisofs-1.5.8"

verify_sha256() {
    local file=$1 expected=$2 actual
    if command -v sha256sum >/dev/null 2>&1; then
        actual=$(sha256sum < "$file")
    else
        actual=$(shasum -a 256 < "$file")
    fi
    [[ ${actual%% *} == "$expected" ]]
}

extract_archive() {
    local url=$1 expected=$2 destination=$3
    local archive="$tools/${url##*/}"
    if [[ ! -f "$archive" ]] || ! verify_sha256 "$archive" "$expected"; then
        curl --fail --location --silent --show-error --retry 2 --output "$archive.part" "$url"
        if ! verify_sha256 "$archive.part" "$expected"; then
            echo "Checksum mismatch for $url" >&2
            exit 1
        fi
        mv "$archive.part" "$archive"
    fi
    mkdir -p "$destination"
    tar -xzf "$archive" -C "$destination" --strip-components=1
}

if [[ ! -f "$libisofs/libisofs/.libs/libisofs.a" ]]; then
    if [[ ! -f "$libisofs/Makefile" ]]; then
        extract_archive \
            https://files.libburnia-project.org/releases/libisofs-1.5.8.pl02.tar.gz \
            10bd584d8f00d8091e814902b9f0a3e209f16e938f510fc23ba05f3fa469db5a "$libisofs"
        (cd "$libisofs" && CFLAGS=${CFLAGS:--O2 -std=gnu17} ./configure --disable-shared --enable-static \
            --disable-libjte --disable-zlib --disable-libacl --disable-xattr)
    fi
    "$make_command" -C "$libisofs" libisofs/libisofs.la
fi

if [[ ! -x "$mkdcdisc/mkdcdisc" ]]; then
    extract_archive "https://gitlab.com/simulant/mkdcdisc/-/archive/$mkdcdisc_revision/mkdcdisc-$mkdcdisc_revision.tar.gz" \
        3b93e5da84be00226c57a2b48a953e9c10838763dc334dd15fc7d9f866330e35 "$mkdcdisc"
    objects=()
    for source in disc_image/{cdi,mds,disc_image}.c disc_image/edc/{libedc,patch,edc_ecc}.c; do
        object="$mkdcdisc/${source##*/}.o"
        "${CC:-cc}" -O2 -std=gnu17 -c "$mkdcdisc/src/$source" -o "$object"
        objects+=("$object")
    done
    libraries=(-pthread)
    if [[ $(uname -s) == Darwin ]]; then
        libraries+=(-liconv)
    fi
    "${CXX:-c++}" -O2 -std=c++17 -I "$libisofs/libisofs" "$mkdcdisc"/src/{main,scramble,elf_parser}.cpp \
        "${objects[@]}" "$libisofs/libisofs/.libs/libisofs.a" "${libraries[@]}" -o "$mkdcdisc/mkdcdisc.new"
    mv "$mkdcdisc/mkdcdisc.new" "$mkdcdisc/mkdcdisc"
fi

scratch=$(mktemp -d "$TMPDIR/disc.XXXXXX")
trap 'rm -f "$scratch/PAD.BIN" "$scratch/disc.cdi"; rmdir "$scratch"' EXIT

# Keep a small stand-alone image with a data track of at least four seconds.
dd if=/dev/zero of="$scratch/PAD.BIN" bs=2048 count=300 2>/dev/null
(
    cd "$scratch"
    # This mkdcdisc revision leaves the template IP.BIN checksum in place.
    "$mkdcdisc/mkdcdisc" -e "$build/vmu-transfer.elf" -n "VMU Game Transfer" \
        -a "VMU Experiments" -s T0000 -f PAD.BIN -m -N -o disc.cdi
)
test -s "$scratch/disc.cdi"
mv "$scratch/disc.cdi" "$image/disc.cdi"
printf 'Built %s\n' "$image/disc.cdi"
