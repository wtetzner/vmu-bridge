# VMU Bridge

VMU Bridge installs standalone VMU games from your computer over a networked
Dreamcast. It can also retrieve result records written by VMU programs that
use the format below. It includes a Dreamcast receiver and a Rust command-line
client.

Connect a Dreamcast Broadband Adapter and your computer to the same IPv4 LAN.
Leave the receiver running on the Dreamcast and plug your VMU into a
controller. The receiver shows its IP address and the VMUs in slots A1 through
D2.

## Build

From the repository root, run:

```sh
make -j8
```

The first build needs internet access, GNU Make, Bash, Git, curl, a host C/C++
toolchain, and Rust 1.74 or later with Cargo. The build initializes the pinned
KallistiOS submodule, builds the SH-4 and ARM toolchains, and uses pinned
mkdcdisc and libisofs sources to package the receiver. Later builds reuse the
toolchains, SDK, and disc tools under `build/`. The Rust client has no crate
dependencies. [KallistiOS toolchain prerequisites](kos/utils/kos-chain/README.md)

| Output | Use |
| --- | --- |
| `build/vmu-bridge` | Host command-line client |
| `build/gdemu/disc.cdi` | Self-boot disc image |
| `build/vmu-bridge.elf` | Receiver for loaders such as dcload-ip |
| `build/vmu-bridge.bin` | Unscrambled raw receiver binary |
| `build/1ST_READ.BIN` | Scrambled binary for MIL-CD packaging |

Use `make client` for the host client alone or `make disc` for the receiver and
disc image.

## Start the receiver

For GDEMU, copy `build/gdemu/disc.cdi` to the next available numbered folder
on the SD card and keep the filename `disc.cdi`. Select **VMU Bridge** in your
menu or switch to that image with the GDEMU button.
[GDEMU image layout](https://gdemu.wordpress.com/details/gdemu-details/)

With dcload-ip, run `dc-tool-ip -t DREAMCAST_IP -x build/vmu-bridge.elf`, using
the loader's address for `DREAMCAST_IP`. Wait until the receiver shows an IPv4
address before using the client.

Use a trusted LAN. A device that can reach the receiver's TCP port can send an
upload request.

## Install a VMU game

Use the raw, block-aligned standalone game `.vms` file. The client discovers
receivers and occupied VMU slots on the LAN. When several are available, it
prompts you to select one.

```sh
build/vmu-bridge game.vms
build/vmu-bridge --host 192.168.1.42 A1 game.vms --name MYGAME
make push VMS=game.vms SLOT=A1
```

Omit the slot for automatic selection. Use `--host` or `HOST` to select a
Dreamcast by IPv4 address or hostname. Discovery uses UDP, while slot
queries and transfers use TCP. Both use port 17421 by default. The client
accepts `--port` and `make push` accepts `PORT` to select a port.

The on-card filename defaults to `VMUGAME`. Use `--name` or `NAME` for a name
of up to 12 ASCII letters, digits, periods, underscores, or hyphens. The
receiver displays the short title from the game's VMS header.

To replace an installed game, use `--replace` or `REPLACE=1`. Back up the VMU
before replacing its game and wait for the write to finish before removing it.
Standalone games use contiguous blocks starting at block zero. The receiver
checks the directory and FAT before writing and verifies each block. An
interrupted replacement can leave the game incomplete.

### Install several games

```sh
build/vmu-bridge --batch -- GAME1 game1.vms GAME2 game2.vms
```

Provide one on-card filename per VMS. The client assigns games to occupied
slots in A1, A2, B1, B2, C1, C2, D1, D2 order. It reports each result and
returns an error if any upload fails. Add `--replace` before `--` to allow
replacement across the batch.

## Pull results from an instrumented game

Install a game with a compatible result block using VMU Bridge, run it
undocked, and let it finish saving results. Exit the game, redock the VMU,
then run:

```sh
build/vmu-bridge pull-results A1
```

The read-only request fetches the final 512-byte block of the installed
game. Slot selection and `--host` or `--port` work the same way as for
uploads. The client verifies the record and saves `record.bin`,
`payload.bin`, and `result.json` under `build/vmu-results/` by default.
Use `--output DIR` to choose another directory. It identifies repeat pulls
by installation nonce and run sequence.

Pull a result before running the game again or replacing it if you want to
keep that run. The VMU holds one result record per installed game.

### Result block format

A compatible VMS reserves its last 512-byte block for a version 1 record.
The initial block contains the magic, version, and a nonzero experiment
number. Every other byte starts at zero. The uploader stamps the build and
installation fields. The game preserves them, starts its sequence at 1, and
increments it for each new result.

All multibyte fields are big-endian.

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

To reconstruct the exact image transferred to the VMU before the game ran,
copy bytes 8–19 from `record.bin` into the corresponding offsets of the
original VMS's final block.

For readback, the client sends `VMUR` followed by four bytes containing the
version, zero-based controller port, one-based VMU slot, and a reserved zero.
The receiver sends `OK results` and a newline followed by the 512-byte
block, or an `ERR` status line.

## Test

```sh
make check
```

The host tests cover discovery, slot selection, argument parsing, request and
response handling, and result validation. They run without a Dreamcast or
VMU connected.

## License

Copyright 2026 Walter Tetzner. VMU Bridge is licensed under the
[Apache License, Version 2.0](LICENSE).

See the [KallistiOS license information](kos/doc/LICENSE.md) for the SDK.
