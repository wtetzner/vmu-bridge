# VMU Bridge

VMU Bridge transfers standalone games and save data between your computer and
VMUs connected to a networked Dreamcast. It includes a Dreamcast receiver and
a Rust command-line client.

## Release downloads

Extract the archive for your computer. Each archive includes the client,
`disc.cdi` for the Dreamcast, and `vmu-bridge.elf` for loaders such as dcload-ip.

| Release asset | Contents |
| --- | --- |
| `vmu-bridge-macos-universal.tar.gz` | `vmu-bridge` for Apple Silicon and Intel Macs |
| `vmu-bridge-linux-x86_64.tar.gz` | `vmu-bridge` for x86-64 Linux, statically linked with musl |
| `vmu-bridge-windows-x86_64.zip` | `vmu-bridge.exe` for x86-64 Windows |

## Start the receiver

Connect the Dreamcast Broadband Adapter and your computer to the same IPv4
LAN. Plug your VMU into a controller.

For GDEMU, copy `disc.cdi` to the next available numbered folder
on the SD card and keep the filename `disc.cdi`. Select **VMU Bridge** in your
menu or switch to that image with the GDEMU button.
[GDEMU image layout](https://gdemu.wordpress.com/details/gdemu-details/)

With dcload-ip, run `dc-tool-ip -t DREAMCAST_IP -x vmu-bridge.elf` from the
extracted archive directory, using the loader's address for `DREAMCAST_IP`.
For a source build, use the receiver paths in [Build](#build).

Leave the receiver running. It shows its IPv4 address and the VMUs in slots
A1 through D2. Wait for the address to appear before using the client.

Use a trusted LAN. A device that can reach the receiver's TCP port can read
and write VMU files.

## Use the client

Run these examples from the directory containing the executable. On Windows,
use `.\vmu-bridge.exe` in PowerShell. Run `./vmu-bridge --help` for the command
list or `./vmu-bridge push --help` for a command's options.

### Upload a game or save

Give `push` a raw `.vms` file made of complete 512-byte blocks. Append a
slot such as `:B2` to choose the VMU. With a single file and no slot, the
client uses the sole occupied slot or prompts you to choose one.

```sh
./vmu-bridge push game.vms
./vmu-bridge push game.vms:B2
./vmu-bridge push --data save.vms:A1
./vmu-bridge push --no-replace game.vms:B2
```

From a source checkout, you can also upload with Make.

```sh
make push VMS=game.vms SLOT=A1
make push VMS=save.vms SLOT=A1 DATA=1
```

The VMS header contains the display title. The VMU directory stores a
separate filename, which defaults to the local basename without `.vms`,
converted to a safe name of up to 12 bytes. For a single upload, use
`--name` or `NAME` to override it, for example when a game expects a
particular save filename. Quote names that contain spaces.

Uploads install a standalone game by default. Use `--data` for a save or
other data file. A push replaces the installed game or a data file with the
same name. Use `--no-replace` or `REPLACE=0` with Make to fail on an existing
file and leave it intact. Standalone games occupy contiguous blocks starting
at block zero. The receiver checks the directory and FAT before writing and
verifies each block. Wait for the transfer to finish before removing the VMU.

Use `--host` or `HOST` to specify the Dreamcast address. The client discovers
receivers on the LAN when you omit the address. Use `--port` or `PORT` to
change the default network port of 17421. Discovery uses UDP. Slot queries,
file listings, and transfers use TCP.

### Transfer a batch

```sh
./vmu-bridge push foo.vms bar.vms baz.vms:C2
./vmu-bridge pull first.vms:A1 second.vms:B2
```

Pass several paths to `push` or `pull` to transfer them in argument order.
The client reserves any slots you specify, then assigns the remaining paths
to occupied slots in A1, A2, B1, B2, C1, C2, D1, D2 order. Each path uses a
different slot. `--no-replace` protects existing files across a push batch.
The client reports collisions and continues with the remaining slots.

### List and download files

```sh
./vmu-bridge list A1
./vmu-bridge pull downloaded.vms:A1
./vmu-bridge pull --name 'USER SAVE' backup.vms:A1
```

`list` shows on-card filenames, file types, and block counts. `pull`
downloads the installed game by default. Use `--name` for a specific game
or save. For a raw name that cannot be typed as text, use the `--name-hex`
value shown by `list`. Slot selection and host options work the same way
as for uploads.

The receiver follows the file's FAT chain and returns every block in
file order. The client checks the length and CRC and saves the complete
VMS. Omit the destination path to save using the on-card filename with
a `.vms` extension. Existing local files are protected from overwrites.

## Build

From the repository root, run:

```sh
make -j8
```

The first build needs internet access, GNU Make, Bash, Git, curl, a host C/C++
toolchain, and Rust 1.85 or later with Cargo. The build initializes the pinned
KallistiOS submodule, builds the SH-4 and ARM toolchains, and uses pinned
mkdcdisc and libisofs sources to package the receiver. Later builds reuse the
toolchains, SDK, and disc tools under `build/`. Cargo fetches the client's
dependencies on the first build. [KallistiOS toolchain prerequisites](kos/utils/kos-chain/README.md)

| Output | Use |
| --- | --- |
| `vmu-bridge` (`vmu-bridge.exe` on Windows) | Host command-line client in the repository root |
| `build/gdemu/disc.cdi` | Self-boot disc image |
| `build/vmu-bridge.elf` | Receiver for loaders such as dcload-ip |
| `build/vmu-bridge.bin` | Unscrambled raw receiver binary |
| `build/1ST_READ.BIN` | Scrambled binary for MIL-CD packaging |

Use `make client` for the host client alone or `make disc` for the receiver and
disc image.

## Test

```sh
make check
```

The host tests cover discovery, slot selection, argument parsing, request and
response handling, and whole-file download validation. They run without a Dreamcast or
VMU connected.

## Build release assets

The **Release builds** GitHub Actions workflow runs on a `v*` tag push or
when started manually. Download its `release-assets` artifact and attach
the three platform archives and `SHA256SUMS` to the GitHub release.

Run `./build-releases.sh` to build the Dreamcast receiver once and bundle it
with all three clients under `build/release/`. The script attempts every
client build and reports any failures at the end. To build one archive, pass
`macos`, `linux`, or `windows`, for example `./build-releases.sh macos`.
CI builds the receiver on Linux and shares it with the client build jobs.

Client packages require the corresponding Rust target and the `rust-docs`
component for the library notices. The release script includes notices from
the locked Cargo dependencies. macOS requires both Apple Rust targets
and `lipo`. The Linux package uses `x86_64-unknown-linux-musl` and defaults
to Rust's bundled linker on macOS. The Windows client uses
`x86_64-pc-windows-msvc`. On macOS, it builds with `cross` and the local
`ghcr.io/cross-rs/x86_64-pc-windows-msvc-cross:local` image, which provides
the MSVC linker and Windows SDK. Set
`CROSS_TARGET_X86_64_PC_WINDOWS_MSVC_IMAGE` to use an existing image with
another tag or ID. Native Windows CI uses its installed MSVC toolchain.

The receiver build runs `make disc` with the pinned KallistiOS toolchain.
Each archive includes the receiver and client license notices. Release
packaging uses Python 3.

## License

Copyright 2026 Walter Tetzner. VMU Bridge is licensed under the
[Apache License, Version 2.0](LICENSE).

See the [KallistiOS license information](kos/doc/LICENSE.md) for the SDK.
