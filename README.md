# Dreamcast VMU Game Transfer

Leave the receiver running on the Dreamcast while you test standalone VMU
games. The screen shows the current IPv4 address and the two VMU slots on
each of controller ports A through D. The list
refreshes when Maple detects a controller or VMU change or a write completes.

## Build

Run this from the repository root.

```sh
make -C transfer -j8
```

The Makefile initializes the KallistiOS Git submodule, builds its stable
SH-4 and ARM toolchains from source with `kos-chain`, and builds the KOS
kernel and receiver. It then packages a self-boot CDI and builds the Rust
upload client. The first build needs internet access, GNU Make, Bash, Git,
the usual host C/C++ build tools, and Cargo. The image packager is built from
pinned mkdcdisc and libisofs sources. The Rust client has no crate dependencies.
Later builds reuse the toolchains, SDK, and disc tools.
See the pinned SDK’s host prerequisite notes if a system utility is missing.
[KallistiOS toolchain builder](kos/utils/kos-chain/README.md)

The installed compilers, dependencies, and outputs all live under
the ignored `build/vmu-transfer/` directory. No shell environment setup is
required.

- `gdemu/disc.cdi` for GDEMU.
- `vmu-push` for uploading VMS files from the host.
- `vmu-transfer.elf` for a loader such as dcload-ip.
- `vmu-transfer.bin` for loaders that take an unscrambled raw binary.
- `1ST_READ.BIN` for packaging into a bootable MIL-CD image.

Use `make -C transfer disc` to build only the Dreamcast image or
`make -C transfer client` to build only the uploader.

## Boot with GDEMU

Copy `build/vmu-transfer/gdemu/disc.cdi` to the next available numbered folder
on your GDEMU SD card and keep the filename `disc.cdi`. On a card with
GDMenu in `01` and no other entries, that would be `02/disc.cdi`. Select
**VMU Game Transfer** in your menu or switch to that image with the
GDEMU button. [GDEMU image layout](https://gdemu.wordpress.com/details/gdemu-details/)

## Boot with a loader

On a Dreamcast running dcload-ip, launch the ELF with your existing loader.
For example, `dc-tool-ip -t LOADER_IP -x build/vmu-transfer/vmu-transfer.elf`.
On a normal boot, KOS requests DHCP when it has no static adapter configuration.
A dcload-ip launch can hand its address to KOS. Allow time for the initial
DHCP request before diagnosing a blank or missing address.

## Push a game

From the repository root, run `make push` in a terminal to see a numbered
experiment list with statuses and descriptions. Enter the number of the
experiment to build and upload, or `q` to cancel. To skip the picker, use
`make list-experiments` to find an ID and specify the full ID or its catalog
number. For example, `0001` and `1` both select LCD capture calibration.

```sh
make push EXPERIMENT=0001
```

Experiment pushes use a VMU filename such as `EXP0001` and replace the
installed game by default. Add `REPLACE=0` to keep an installed game.
To upload an existing file, specify its VMS path and add `REPLACE=1` if
you want to replace the installed game.

```sh
make push VMS=game.vms
```

Boot the updated disc image for automatic Dreamcast and VMU selection. The
uploader looks for receivers on the local IPv4 network, then asks the selected
Dreamcast which VMU slots are occupied. It automatically uses the only
receiver or slot it finds. If there are several choices, enter the number
beside the matching IP address or controller slot, or enter `q` to cancel.
A Dreamcast with no VMUs connected produces an error before any upload.

To specify the address or slot directly, add `HOST=192.168.1.42` or `SLOT=A1`.
Use these overrides in scripts when there are multiple choices and when
using an older disc image that lacks discovery or slot selection.

The target builds the Rust uploader on demand. Supply `NAME=MYGAME` for a
custom on-card filename. Discovery uses UDP. Slot queries and uploads use
TCP. Both use port 17421 by default,
and `PORT` overrides the port the client uses. When running
`make -C transfer push`, use an absolute VMS path or one relative to `transfer/`.

You can also run the uploader directly.

```sh
build/vmu-transfer/vmu-push game.vms
```

Add a slot from `A1` through `D2` before the VMS path to specify the physical
controller port and accessory slot. Use `--host` to supply the address.
The receiver reports a missing controller or VMU to the client. The file sent
is the raw, block-aligned standalone game VMS. The VMI sidecar is unnecessary.
Direct VMS uploads default to the on-card filename `VMUGAME`. Use `--name`
for a filename of up to 12 ASCII characters. The dashboard shows the short
title from the VMS header when available, such as `0001 LCD Card`.

Add `--replace` when deliberately replacing the game on that VMU, regardless
of its current filename. A VMU game needs contiguous blocks starting at
block 0. The receiver checks the directory and FAT before writing and will
refuse an allocation that overlaps a save. It checks each written block
before replying. Back up the VMU before replacing a game and wait for
confirmation before removing it. VMU replacement writes to the same flash
blocks, so an interrupted transfer can leave a game incomplete.

Keep the receiver on your trusted LAN. Any device that can reach its TCP
port 17421 can send an upload.

## Push several experiments

Pass a space-separated list of experiment IDs or numbers from
`make list-experiments`.

```sh
make push EXPERIMENTS='1 0010 0020-return-stack'
```

The batch builds all the experiments and selects one Dreamcast using the
usual discovery or `HOST` override. It assigns the listed experiments to
occupied VMU slots in A1, A2, B1, B2, C1, C2, D1, D2 order, skipping empty
slots and leaving any extra VMUs alone. Omit `SLOT` when running a batch.

A batch requires enough connected VMUs for the entire list. Experiment
pushes use their numbered filenames and replace installed games by default.
`REPLACE=0` keeps installed games. If an upload fails, the batch reports
that slot and continues with the remaining assignments. It prints the final
success and failure counts and exits with an error if any transfer failed.

## Pull experiment results

Build and boot the updated receiver and use the updated host client. Install
experiment `0060` with `make push EXPERIMENT=0060 SLOT=A1`. Launch it
undocked and wait for its result card. A `+` in the lower right means the
BIOS verified the flash write. Exit with MODE, redock it in a controller, and
run this on the host:

```sh
build/vmu-transfer/vmu-push pull-results A1 --output build/vmu-results
```

Slot and receiver discovery work the same way as for uploads. Use `--host`
or `--port` for an explicit receiver. The client retains the raw result block,
payload, and JSON in a new directory. Collect the record before replacing the
game. For physical evidence, retain the original VMS and VMI, notes on the
device and power state, and the run metadata with the result files. To recover
the exact installed starting image, copy bytes 8–19 of `record.bin` into the
same offsets in the original VMS's final block. These are the only bytes the
uploader stamps.

The pull request is read-only. It fetches the final 512-byte block of the
installed experiment game. Its versioned header identifies the experiment,
the uploaded build, the installation, and the run sequence. The client checks
the length and payload CRC, rejects an empty or damaged result, and recognizes
a repeated pull into the same output directory. Each upload of a fresh
instrumented game starts a new installation identity. The VMU holds a single
result record, so pull it before running the probe again if you need both
observations.

### Result block format

All multibyte fields are big-endian. Version 1 uses the following layout
within the 512-byte block.

| Offset | Field |
| ---: | --- |
| 0–3 | ASCII `VMUR` |
| 4 | Format version, currently 1 |
| 5 | State, 0 empty or 1 complete |
| 6–7 | Experiment number |
| 8–11 | CRC-32 of the original, unstamped VMS |
| 12–19 | Installation nonce stamped by the uploader |
| 20–23 | Run sequence, starting at 1 |
| 24–25 | Payload length, 1–144 for a completed record |
| 26–27 | CRC-16/CCITT-FALSE of the payload |
| 28 onward | Raw experiment bytes followed by padding |

The client sends `VMUR` followed by the version, zero-based controller
port, one-based VMU slot, and a reserved zero byte over the existing TCP
port. The receiver replies with `OK results` and a newline, then the block,
or with an `ERR` status line.

## Verify

```sh
make -C transfer check
```

The host tests exercise discovery, receiver and VMU selection, argument validation,
exact request bytes, and server response handling. To check a physical setup,
push to an empty slot, verify its game appears, undock and launch the game,
then exit it and reinsert the VMU while the receiver is still running.
Push again with `--replace` and try a missing slot to verify the error path.
