mod discovery;
mod results;

use std::env;
use std::ffi::OsString;
use std::fmt;
use std::fs::File;
use std::io::{self, BufRead, BufReader, IsTerminal, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

const USAGE: &str = "\
Copy a standalone VMS game to a Dreamcast VMU or collect experiment results.

Usage: vmu-bridge [--host HOST] [SLOT] FILE.vms [--name NAME] [--replace] [--port PORT]
       vmu-bridge HOST SLOT FILE.vms [--name NAME] [--replace] [--port PORT]
       vmu-bridge --batch [--host HOST] [--replace] [--port PORT] -- NAME FILE.vms [NAME FILE.vms ...]
       vmu-bridge pull-results [SLOT] [--host HOST] [--port PORT] [--output DIR]

--host     Dreamcast IPv4 address or hostname (omit for LAN discovery)
SLOT       Controller port and VMU slot, A1 through D2 (omit to select a connected VMU)
--name     File name on the VMU (default VMUGAME, up to 12 ASCII characters)
--batch    Assign the listed games to occupied VMU slots in port and slot order
--replace  Allow replacing the installed game
--port     Discovery and transfer port (default 17421)
--output   Directory for collected results (default build/vmu-results)";
const DEFAULT_PORT: u16 = 17421;
const PROTOCOL_VERSION: u8 = 2;
const HEADER_SIZE: usize = 28;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(120);
const BLOCK_SIZE: usize = 512;
const MAX_GAME_SIZE: usize = 128 * BLOCK_SIZE;
const MAX_REPLY_SIZE: usize = 512;
const MAX_VMUS: usize = 8;

#[derive(Debug)]
struct Command {
    host: Option<String>,
    port: u16,
    replace: bool,
    transfer: Transfer,
}

#[derive(Debug)]
enum Transfer {
    Single { slot: Option<Slot>, game: Game },
    Batch(Vec<Game>),
    PullResults { slot: Option<Slot>, output: PathBuf },
}

#[derive(Debug)]
struct Game {
    path: PathBuf,
    name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Slot {
    controller: u8,
    number: u8,
}

impl Slot {
    fn parse(arg: &OsString) -> Result<Self, &'static str> {
        let target = arg.to_str().unwrap_or_default().to_ascii_uppercase();
        let [controller @ b'A'..=b'D', number @ b'1'..=b'2'] = target.as_bytes() else {
            return Err("expected a VMU slot from A1 through D2");
        };
        Ok(Self {
            controller: controller - b'A',
            number: number - b'0',
        })
    }
}

impl fmt::Display for Slot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}", char::from(b'A' + self.controller), self.number)
    }
}

fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name.len() > 12
        || matches!(name, "." | "..")
        || !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
    {
        return Err("expected 1–12 ASCII letters, digits, '.', '_' or '-' as the VMU name".into());
    }
    Ok(())
}

fn parse_args(args: impl IntoIterator<Item = OsString>) -> Result<Option<Command>, String> {
    let mut args = args.into_iter().peekable();
    let pulling_results = args.next_if(|arg| arg == "pull-results").is_some();
    let mut positional = Vec::new();
    let mut host = None;
    let mut port = DEFAULT_PORT;
    let mut name = None;
    let mut output = None;
    let mut batch = false;
    let mut replace = false;
    let mut positional_only = false;
    while let Some(arg) = args.next() {
        if !positional_only {
            match arg.to_str() {
                Some("-h" | "--help") => return Ok(None),
                Some("--") => {
                    positional_only = true;
                    continue;
                }
                Some("--replace") if !pulling_results => {
                    replace = true;
                    continue;
                }
                Some("--batch") if !pulling_results => {
                    batch = true;
                    continue;
                }
                Some(flag) if flag.starts_with('-') => {
                    let (key, inline) = match flag.split_once('=') {
                        Some((key, value)) => (key, Some(OsString::from(value))),
                        None => (flag, None),
                    };
                    if key == "--output" && pulling_results {
                        let path = inline
                            .or_else(|| args.next())
                            .filter(|path| !path.is_empty())
                            .ok_or("--output requires a directory")?;
                        output = Some(PathBuf::from(path));
                        continue;
                    }
                    if !matches!(key, "--host" | "--port") && (pulling_results || key != "--name") {
                        return Err(format!("unknown option {flag}"));
                    }
                    let value = inline
                        .or_else(|| args.next())
                        .and_then(|value| value.into_string().ok())
                        .ok_or_else(|| format!("{key} requires a text value"))?;
                    match key {
                        "--host" => {
                            if value.is_empty() {
                                return Err("--host requires a nonempty address".into());
                            }
                            host = Some(value);
                        }
                        "--port" => {
                            port = value
                                .parse::<u16>()
                                .ok()
                                .filter(|&port| port != 0)
                                .ok_or("expected a port from 1 through 65535")?;
                        }
                        "--name" => {
                            validate_name(&value)?;
                            name = Some(value);
                        }
                        _ => unreachable!(),
                    }
                    continue;
                }
                _ => {}
            }
        }
        positional.push(arg);
    }

    let transfer = if pulling_results {
        let slot = match positional.as_slice() {
            [] => None,
            [slot] => Some(Slot::parse(slot)?),
            _ => return Err("expected pull-results [SLOT]".into()),
        };
        Transfer::PullResults {
            slot,
            output: output.unwrap_or_else(|| PathBuf::from("build/vmu-results")),
        }
    } else if batch {
        if name.is_some() {
            return Err("supply a filename with each VMS in batch mode".into());
        }
        if positional.is_empty() || positional.len() % 2 != 0 || positional.len() > 2 * MAX_VMUS {
            return Err(format!("expected 1–{MAX_VMUS} NAME FILE.vms pairs"));
        }
        let mut games = Vec::with_capacity(positional.len() / 2);
        for pair in positional.chunks_exact(2) {
            let name = pair[0].to_str().ok_or("VMU name must be valid text")?;
            validate_name(name)?;
            games.push(Game {
                name: name.to_owned(),
                path: (&pair[1]).into(),
            });
        }
        Transfer::Batch(games)
    } else {
        let (slot, path) = match positional.as_slice() {
            [path] => (None, path),
            [slot, path] => (Some(Slot::parse(slot)?), path),
            [address, slot, path] if host.is_none() => {
                host = Some(
                    address
                        .to_str()
                        .ok_or("HOST must be valid text")?
                        .to_owned(),
                );
                (Some(Slot::parse(slot)?), path)
            }
            _ => return Err("expected [--host HOST] [SLOT] FILE.vms".into()),
        };
        Transfer::Single {
            slot,
            game: Game {
                path: path.into(),
                name: name.unwrap_or_else(|| "VMUGAME".into()),
            },
        }
    };
    Ok(Some(Command {
        host,
        port,
        replace,
        transfer,
    }))
}

fn read_game(path: &Path) -> Result<Vec<u8>, String> {
    let mut game = Vec::new();
    File::open(path)
        .and_then(|file| file.take((MAX_GAME_SIZE + 1) as u64).read_to_end(&mut game))
        .map_err(|error| format!("{}: {error}", path.display()))?;
    if !(2 * BLOCK_SIZE..=MAX_GAME_SIZE).contains(&game.len()) || game.len() % BLOCK_SIZE != 0 {
        return Err(format!(
            "{}: expected a raw VMS game of 2–128 complete 512-byte blocks",
            path.display()
        ));
    }
    results::stamp_install(&mut game);
    Ok(game)
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for byte in data {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn request_header(slot: Slot, name: &str, replace: bool, game: &[u8]) -> [u8; HEADER_SIZE] {
    let mut header = [0; HEADER_SIZE];
    header[..4].copy_from_slice(b"VMUP");
    header[4..8].copy_from_slice(&[
        PROTOCOL_VERSION,
        slot.controller,
        slot.number,
        u8::from(replace),
    ]);
    header[8..12].copy_from_slice(&(game.len() as u32).to_be_bytes());
    header[12..16].copy_from_slice(&crc32(game).to_be_bytes());
    header[16..16 + name.len()].copy_from_slice(name.as_bytes());
    header
}

struct Selection {
    item: &'static str,
    variable: &'static str,
    empty_message: &'static str,
}

const RECEIVER: Selection = Selection {
    item: "Dreamcast",
    variable: "HOST",
    empty_message:
        "no Dreamcast receivers found on the local network. Boot the updated transfer image or supply HOST explicitly.",
};

const VMU: Selection = Selection {
    item: "VMU",
    variable: "SLOT",
    empty_message: "no VMUs connected. Insert a VMU and retry.",
};

fn choose<T: Copy + fmt::Display>(
    choices: &[T],
    selection: &Selection,
    interactive: bool,
    mut input: impl BufRead,
    mut output: impl Write,
) -> io::Result<T> {
    match choices {
        [] => return Err(io::Error::other(selection.empty_message)),
        [only] => return Ok(*only),
        _ => {}
    }

    writeln!(output, "Found multiple {}s", selection.item)?;
    for (index, choice) in choices.iter().enumerate() {
        writeln!(output, "  {}) {choice}", index + 1)?;
    }
    if !interactive {
        return Err(io::Error::other(format!(
            "set {} to choose a {} without a terminal",
            selection.variable, selection.item
        )));
    }

    let mut line = String::new();
    loop {
        write!(
            output,
            "Choose a {} (1–{}, q to cancel): ",
            selection.item,
            choices.len()
        )?;
        output.flush()?;
        line.clear();
        if input.read_line(&mut line)? == 0 || line.trim().eq_ignore_ascii_case("q") {
            return Err(io::Error::other("selection cancelled"));
        }
        if let Ok(choice) = line.trim().parse::<usize>() {
            if (1..=choices.len()).contains(&choice) {
                return Ok(choices[choice - 1]);
            }
        }
        writeln!(output, "Enter one of the listed numbers.")?;
    }
}

fn pick<T: Copy + fmt::Display>(choices: &[T], selection: &Selection) -> Result<T, String> {
    let input = io::stdin();
    choose(
        choices,
        selection,
        input.is_terminal(),
        input.lock(),
        io::stderr().lock(),
    )
    .map_err(|error| error.to_string())
}

fn connect(host: &str, port: u16) -> Result<TcpStream, String> {
    let addresses = (host, port)
        .to_socket_addrs()
        .map_err(|error| format!("could not resolve {host}: {error}"))?;
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    let mut last_error = None;
    for address in addresses.filter(|address| address.is_ipv4()) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match TcpStream::connect_timeout(&address, remaining) {
            Ok(stream) => return Ok(stream),
            Err(error) => last_error = Some(error),
        }
    }
    let reason = last_error.map_or_else(
        || String::from("no usable IPv4 address"),
        |error| error.to_string(),
    );
    Err(format!("could not connect to {host}:{port}: {reason}"))
}

fn read_reply(input: impl BufRead) -> Result<String, String> {
    let mut bytes = Vec::new();
    input
        .take(MAX_REPLY_SIZE as u64)
        .read_until(b'\n', &mut bytes)
        .map_err(|error| format!("receiving reply: {error}"))?;
    if bytes.pop() != Some(b'\n') {
        return Err(String::from(
            "Dreamcast returned a missing, incomplete, or oversized response",
        ));
    }
    let line = String::from_utf8(bytes).map_err(|_| "Dreamcast returned invalid UTF-8")?;
    match line.split_once(' ') {
        Some(("OK", message)) if !message.is_empty() => Ok(message.to_owned()),
        Some(("ERR", message)) if !message.is_empty() => Err(message.to_owned()),
        _ => Err(String::from("Dreamcast returned an invalid status line")),
    }
}

fn parse_slot_mask(reply: &str) -> Result<Vec<Slot>, String> {
    if reply.len() != 2 || !reply.bytes().all(|digit| digit.is_ascii_hexdigit()) {
        return Err("Dreamcast returned an invalid VMU slot list".into());
    }
    let mask = u8::from_str_radix(reply, 16).map_err(|error| error.to_string())?;
    Ok((0..MAX_VMUS as u8)
        .filter(|index| mask & (1 << index) != 0)
        .map(|index| Slot {
            controller: index / 2,
            number: index % 2 + 1,
        })
        .collect())
}

fn query_slots(host: &str, port: u16, help: &str) -> Result<(SocketAddr, Vec<Slot>), String> {
    let mut connection = connect(host, port)?;
    let peer = connection
        .peer_addr()
        .map_err(|error| format!("getting the Dreamcast address: {error}"))?;
    connection
        .set_read_timeout(Some(TRANSFER_TIMEOUT))
        .and_then(|()| connection.set_write_timeout(Some(CONNECT_TIMEOUT)))
        .and_then(|()| connection.write_all(b"VMUS"))
        // An older receiver expects a full upload header. Close the write
        // half so it can reply immediately instead of waiting for more bytes.
        .and_then(|()| connection.shutdown(Shutdown::Write))
        .map_err(|error| format!("requesting VMU slots: {error}"))?;
    let reply = read_reply(BufReader::new(connection))
        .map_err(|error| format!("could not list VMUs: {error}. {help}"))?;
    Ok((peer, parse_slot_mask(&reply)?))
}

fn select_host(command: &Command) -> Result<String, String> {
    match &command.host {
        Some(host) => Ok(host.clone()),
        None => {
            let addresses = discovery::discover(command.port)?;
            let address = pick(&addresses, &RECEIVER)?;
            eprintln!("Using Dreamcast at {address}");
            Ok(address.to_string())
        }
    }
}

fn connect_to_peer(peer: SocketAddr) -> Result<TcpStream, String> {
    // Use the receiver that supplied the list, even when a hostname has
    // several addresses.
    TcpStream::connect_timeout(&peer, CONNECT_TIMEOUT)
        .map_err(|error| format!("could not connect to {peer}: {error}"))
}

fn send_game(
    mut connection: TcpStream,
    slot: Slot,
    name: &str,
    replace: bool,
    game: &[u8],
) -> Result<String, String> {
    connection
        .set_read_timeout(Some(TRANSFER_TIMEOUT))
        .and_then(|()| connection.set_write_timeout(Some(TRANSFER_TIMEOUT)))
        .map_err(|error| format!("configuring timeouts: {error}"))?;
    connection
        .write_all(&request_header(slot, name, replace, game))
        .and_then(|()| connection.write_all(game))
        .map_err(|error| format!("sending upload: {error}"))?;
    read_reply(BufReader::new(connection))
}

fn connect_to_slot(command: &Command, slot: Option<Slot>) -> Result<(TcpStream, Slot), String> {
    let host = select_host(command)?;
    if let Some(slot) = slot {
        return Ok((connect(&host, command.port)?, slot));
    }
    let (peer, slots) = query_slots(
        &host,
        command.port,
        "Boot the updated transfer image or supply SLOT explicitly.",
    )?;
    let slot = pick(&slots, &VMU)?;
    eprintln!("Using VMU in slot {slot}");
    Ok((connect_to_peer(peer)?, slot))
}

fn execute(command: &Command) -> Result<ExitCode, String> {
    match &command.transfer {
        Transfer::Single { slot, game } => {
            let bytes = read_game(&game.path)?;
            let (connection, slot) = connect_to_slot(command, *slot)?;
            let message = send_game(connection, slot, &game.name, command.replace, &bytes)?;
            println!("{message}");
            Ok(ExitCode::SUCCESS)
        }
        Transfer::Batch(games) => push_batch(command, games),
        Transfer::PullResults { slot, output } => {
            let (connection, slot) = connect_to_slot(command, *slot)?;
            let path = results::pull(connection, slot, output)?;
            println!("Saved VMU results to {}", path.display());
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn push_batch(upload: &Command, games: &[Game]) -> Result<ExitCode, String> {
    let bytes = games
        .iter()
        .map(|game| read_game(&game.path))
        .collect::<Result<Vec<_>, _>>()?;
    let host = select_host(upload)?;
    let (peer, slots) = query_slots(&host, upload.port, "Boot the updated transfer image.")?;
    let total = games.len();
    if slots.len() < total {
        return Err(format!(
            "batch needs {total} VMU slots, but only {} are occupied",
            slots.len()
        ));
    }

    let mut failed = 0;
    for ((game, bytes), slot) in games.iter().zip(bytes).zip(slots) {
        let path = game.path.display();
        eprintln!("Uploading {path} to {slot} as {}", game.name);
        let result = connect_to_peer(peer)
            .and_then(|connection| send_game(connection, slot, &game.name, upload.replace, &bytes));
        match result {
            Ok(message) => println!("{message}"),
            Err(error) => {
                eprintln!("vmu-bridge: {path} to {slot}: {error}");
                failed += 1;
            }
        }
    }
    println!(
        "Batch complete: {} succeeded, {failed} failed.",
        total - failed
    );
    Ok(if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn main() -> ExitCode {
    match parse_args(env::args_os().skip(1)) {
        Ok(None) => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Ok(Some(command)) => match execute(&command) {
            Ok(status) => status,
            Err(error) => {
                eprintln!("vmu-bridge: {error}");
                ExitCode::FAILURE
            }
        },
        Err(error) => {
            eprintln!("vmu-bridge: {error}\n\n{USAGE}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn parse(args: &[&str]) -> Result<Option<Command>, String> {
        parse_args(args.iter().map(OsString::from))
    }

    #[test]
    fn parses_result_collection_options() {
        let command = parse(&[
            "pull-results",
            "d2",
            "--host",
            "dc.local",
            "--port=17422",
            "--output",
            "my results",
        ])
        .unwrap()
        .unwrap();
        assert_eq!(command.host.as_deref(), Some("dc.local"));
        assert_eq!(command.port, 17422);
        let Transfer::PullResults {
            slot: Some(slot),
            output,
        } = command.transfer
        else {
            panic!("expected results collection for an explicit slot");
        };
        assert_eq!(slot.to_string(), "D2");
        assert_eq!(output, Path::new("my results"));

        let command = parse(&["pull-results"]).unwrap().unwrap();
        let Transfer::PullResults { slot: None, output } = command.transfer else {
            panic!("expected results collection using slot discovery");
        };
        assert_eq!(output, Path::new("build/vmu-results"));
        for invalid in [
            ["pull-results", "--replace"],
            ["pull-results", "--output"],
            ["pull-results", "E1"],
            ["game.vms", "--output=my-results"],
        ] {
            assert!(parse(&invalid).is_err());
        }
    }

    #[test]
    fn exact_request_header() {
        let upload = parse(&[
            "192.0.2.42",
            "d2",
            "game.vms",
            "--name",
            "TEST-01",
            "--replace",
            "--port=17422",
        ])
        .unwrap()
        .unwrap();
        assert_eq!(upload.port, 17422);
        let Transfer::Single { slot, game: input } = upload.transfer else {
            panic!("expected a single upload");
        };
        let game: Vec<u8> = (0..1024).map(|i| i as u8).collect();
        let expected = b"VMUP\x02\x03\x02\x01\0\0\x04\0\xb7\x0b\x4c\x26TEST-01\0\0\0\0\0";
        assert_eq!(
            &request_header(slot.unwrap(), &input.name, upload.replace, &game),
            expected
        );
    }

    #[test]
    fn replacement_is_opt_in() {
        let upload = parse(&["192.0.2.42", "A1", "game.vms"]).unwrap().unwrap();
        assert_eq!(upload.port, DEFAULT_PORT);
        assert!(!upload.replace);
        let Transfer::Single { slot, game } = upload.transfer else {
            panic!("expected a single upload");
        };
        assert_eq!(game.name, "VMUGAME");
        assert_eq!(
            &request_header(slot.unwrap(), &game.name, upload.replace, &[0; 1024])[16..],
            b"VMUGAME\0\0\0\0\0"
        );
    }

    #[test]
    fn host_and_slot_are_optional() {
        let upload = parse(&["game.vms"]).unwrap().unwrap();
        assert!(upload.host.is_none());
        assert!(matches!(
            upload.transfer,
            Transfer::Single { slot: None, .. }
        ));

        let upload = parse(&["--host", "dc.local", "--", "game.vms"])
            .unwrap()
            .unwrap();
        assert_eq!(upload.host.as_deref(), Some("dc.local"));
        assert!(matches!(
            upload.transfer,
            Transfer::Single { slot: None, .. }
        ));

        for (args, host) in [
            (&["b2", "game.vms"][..], None),
            (&["192.0.2.42", "B2", "game.vms"][..], Some("192.0.2.42")),
        ] {
            let upload = parse(args).unwrap().unwrap();
            assert_eq!(upload.host.as_deref(), host);
            let Transfer::Single {
                slot: Some(slot), ..
            } = upload.transfer
            else {
                panic!("expected an explicit slot");
            };
            assert_eq!(slot.to_string(), "B2");
        }
    }

    #[test]
    fn batch_keeps_name_and_file_pairs_in_argument_order() {
        let upload = parse(&[
            "--batch",
            "--",
            "EXP0030",
            "clock.vms",
            "EXP0001",
            "lcd.vms",
        ])
        .unwrap()
        .unwrap();
        let Transfer::Batch(games) = upload.transfer else {
            panic!("expected a batch");
        };
        assert_eq!(games.len(), 2);
        assert_eq!(
            (games[0].name.as_str(), games[0].path.as_path()),
            ("EXP0030", Path::new("clock.vms"))
        );
        assert_eq!(
            (games[1].name.as_str(), games[1].path.as_path()),
            ("EXP0001", Path::new("lcd.vms"))
        );
        assert!(parse(&["--batch"]).is_err());
        assert!(parse(&["--batch", "--", "EXP0030"]).is_err());
        assert!(parse(&["--batch", "--", "a/b", "clock.vms"]).is_err());
        assert!(parse(&["--batch", "--name", "ignored", "--", "EXP0030", "clock.vms"]).is_err());
    }

    #[test]
    fn a_single_receiver_needs_no_input() {
        let address = Ipv4Addr::new(192, 0, 2, 42);
        assert_eq!(
            choose(&[address], &RECEIVER, false, io::empty(), io::sink()).unwrap(),
            address
        );
        assert!(choose::<Ipv4Addr>(&[], &RECEIVER, false, io::empty(), io::sink()).is_err());
    }

    #[test]
    fn multiple_receivers_require_a_choice() {
        let addresses = [Ipv4Addr::new(192, 0, 2, 1), Ipv4Addr::new(192, 0, 2, 42)];
        let mut menu = Vec::new();
        let chosen = choose(&addresses, &RECEIVER, true, &b"0\n2\n"[..], &mut menu).unwrap();
        assert_eq!(chosen, addresses[1]);
        let menu = String::from_utf8(menu).unwrap();
        assert!(menu.contains("1) 192.0.2.1\n  2) 192.0.2.42"));
        assert!(menu.contains("Enter one of the listed numbers."));

        assert!(choose(&addresses, &RECEIVER, false, &b"2\n"[..], io::sink()).is_err());
        assert!(choose(&addresses, &RECEIVER, true, &b"q\n"[..], io::sink()).is_err());
        assert!(choose(&addresses, &RECEIVER, true, io::empty(), io::sink()).is_err());
    }

    #[test]
    fn maps_inventory_bits_to_physical_slots() {
        let slots = parse_slot_mask("FF").unwrap();
        let names: Vec<_> = slots.iter().map(Slot::to_string).collect();
        assert_eq!(names, ["A1", "A2", "B1", "B2", "C1", "C2", "D1", "D2"]);
        assert!(parse_slot_mask("00").unwrap().is_empty());
        for invalid in ["", "8", "GG", "+1", "100", "FF "] {
            assert!(parse_slot_mask(invalid).is_err());
        }
    }

    #[test]
    fn picks_only_from_connected_vmus() {
        let slots = parse_slot_mask("81").unwrap();
        let mut menu = Vec::new();
        let chosen = choose(&slots, &VMU, true, &b"2\n"[..], &mut menu).unwrap();
        assert_eq!(chosen.to_string(), "D2");
        assert!(String::from_utf8(menu).unwrap().contains("1) A1\n  2) D2"));
        assert!(choose(&slots, &VMU, false, io::empty(), io::sink())
            .unwrap_err()
            .to_string()
            .contains("set SLOT"));
        let only_slot = parse_slot_mask("08").unwrap();
        assert_eq!(
            choose(&only_slot, &VMU, false, io::empty(), io::sink())
                .unwrap()
                .to_string(),
            "B2"
        );
    }

    #[test]
    fn rejects_invalid_arguments() {
        for slot in ["A0", "A3", "E1", "AA1", "Ｄ2"] {
            assert!(parse(&["host", slot, "game.vms"]).is_err());
        }
        for name in [".", "..", "A/B", "name-too-long", "mémoire"] {
            assert!(parse(&["host", "A1", "game.vms", "--name", name]).is_err());
        }
        for port in ["0", "65536", "not-a-port"] {
            assert!(parse(&["host", "A1", "game.vms", "--port", port]).is_err());
        }
        assert!(parse(&["host", "A1"]).is_err());
    }

    #[test]
    fn returns_the_first_complete_status_line() {
        assert_eq!(
            read_reply(&b"OK installed D2\nignored"[..]).unwrap(),
            "installed D2"
        );
        assert_eq!(
            read_reply(&b"ERR D2: No VMU in that slot.\n"[..]).unwrap_err(),
            "D2: No VMU in that slot."
        );
    }

    #[test]
    fn rejects_incomplete_or_invalid_replies() {
        for response in [
            &b""[..],
            b"OK incomplete",
            b"OK \n",
            b"unexpected\n",
            b"OK \xff\n",
        ] {
            assert!(read_reply(response).is_err());
        }
        let oversized = format!("OK {}\n", "a".repeat(MAX_REPLY_SIZE));
        assert!(read_reply(oversized.as_bytes()).is_err());
    }
}
