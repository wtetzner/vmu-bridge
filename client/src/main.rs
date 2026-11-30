mod discovery;
mod files;

use clap::builder::{NonEmptyStringValueParser, OsStringValueParser, TypedValueParser};
use clap::error::ErrorKind;
use clap::{Args, CommandFactory, Parser, Subcommand};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::File;
use std::io::{self, BufRead, BufReader, IsTerminal, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

const DEFAULT_PORT: u16 = 17421;
const PROTOCOL_VERSION: u8 = 2;
const HEADER_SIZE: usize = 28;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(120);
const BLOCK_SIZE: usize = 512;
const MAX_GAME_SIZE: usize = 128 * BLOCK_SIZE;
const MAX_FILE_SIZE: usize = 254 * BLOCK_SIZE;
const MAX_REPLY_SIZE: usize = 512;
const MAX_VMUS: usize = 8;

/// Transfer standalone games and data files to and from a Dreamcast VMU.
#[derive(Debug, Parser)]
#[command(arg_required_else_help = true)]
struct Cli {
    #[command(subcommand)]
    transfer: Transfer,
}

#[derive(Debug, Args)]
struct ConnectionOptions {
    /// Dreamcast IPv4 address or hostname. Omit to discover receivers on the LAN.
    #[arg(long, value_name = "HOST", value_parser = NonEmptyStringValueParser::new())]
    host: Option<String>,

    /// Discovery and transfer network port.
    #[arg(long, default_value_t = DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
    port: u16,
}

#[derive(Debug, Subcommand)]
enum Transfer {
    /// Upload VMS games or data files.
    #[command(
        after_help = "Append :SLOT (A1 through D2) to select a VMU. With several files, paths without a suffix are assigned to the remaining occupied slots in order."
    )]
    Push {
        #[command(flatten)]
        connection: ConnectionOptions,

        /// Replace the installed game or a matching data file (default).
        #[arg(long, overrides_with = "no_replace")]
        replace: bool,

        /// Fail if the VMU already has a game or matching data file.
        #[arg(long, overrides_with = "replace")]
        no_replace: bool,

        /// Install as a data file.
        #[arg(long)]
        data: bool,

        /// Override the on-card filename for a single upload.
        #[arg(long, value_parser = parse_upload_name)]
        name: Option<String>,

        /// Local VMS files to upload.
        #[arg(required = true, num_args = 1..=MAX_VMUS, value_name = "FILE.vms[:SLOT]",
            value_parser = OsStringValueParser::new().try_map(FileTarget::parse))]
        files: Vec<FileTarget>,
    },
    /// Download complete VMS games or data files.
    #[command(
        after_help = "Append :SLOT (A1 through D2) to select a VMU. With several files, paths without a suffix are assigned to the remaining occupied slots in order. Omit the output path to use the on-card filename."
    )]
    Pull {
        #[command(flatten)]
        connection: ConnectionOptions,

        /// Select the on-card filename to download. Omit to download the installed game.
        #[arg(long, value_name = "NAME", value_parser = files::parse_text_name, conflicts_with = "name_hex")]
        name: Option<[u8; files::NAME_SIZE]>,

        /// Select a file by its 12-byte on-card filename in hexadecimal.
        #[arg(long, value_name = "HEX", value_parser = files::parse_hex_name)]
        name_hex: Option<[u8; files::NAME_SIZE]>,

        /// Local destinations for the downloaded files.
        #[arg(num_args = 1..=MAX_VMUS, value_name = "OUTPUT.vms[:SLOT]",
            value_parser = OsStringValueParser::new().try_map(FileTarget::parse))]
        files: Vec<FileTarget>,
    },
    /// List files on a VMU.
    List {
        #[command(flatten)]
        connection: ConnectionOptions,

        /// VMU slot, A1 through D2. Omit for automatic selection.
        #[arg(value_parser = |slot: &str| Slot::parse(slot.as_bytes()))]
        slot: Option<Slot>,
    },
}

impl Cli {
    fn into_transfer(self) -> Result<Transfer, clap::Error> {
        let (command, result) = match &self.transfer {
            Transfer::Push { files, name, .. } if files.len() > 1 && name.is_some() => {
                ("push", Err(String::from("--name requires a single upload")))
            }
            Transfer::Push { files, .. } => ("push", validate_unique_slots(files)),
            Transfer::Pull { files, .. } => ("pull", validate_unique_slots(files)),
            Transfer::List { .. } => return Ok(self.transfer),
        };
        result.map_err(|message| {
            let mut parser = Self::command();
            parser.build();
            parser
                .find_subcommand_mut(command)
                .expect("command is defined")
                .error(ErrorKind::ArgumentConflict, message)
        })?;
        Ok(self.transfer)
    }
}

#[derive(Clone, Debug)]
struct FileTarget {
    path: PathBuf,
    slot: Option<Slot>,
}

impl FileTarget {
    fn parse(arg: OsString) -> Result<Self, &'static str> {
        let bytes = arg.as_encoded_bytes();
        if let [prefix @ .., b':', controller, number] = bytes {
            let drive_relative =
                cfg!(windows) && prefix.len() == 1 && prefix[0].is_ascii_alphabetic();
            if !drive_relative {
                if let Ok(slot) = Slot::parse(&[*controller, *number]) {
                    if prefix.is_empty() {
                        return Err("a slot suffix must follow a file path");
                    }
                    // The prefix ends at an ASCII colon in this same OsStr's encoding.
                    let path = unsafe { OsStr::from_encoded_bytes_unchecked(prefix) };
                    return Ok(Self {
                        path: PathBuf::from(path),
                        slot: Some(slot),
                    });
                }
            }
        }
        if arg.is_empty() {
            return Err("expected a nonempty file path");
        }
        Ok(Self {
            path: PathBuf::from(arg),
            slot: None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Slot {
    controller: u8,
    number: u8,
}

impl Slot {
    fn parse(bytes: &[u8]) -> Result<Self, &'static str> {
        let [controller, number @ b'1'..=b'2'] = *bytes else {
            return Err("expected a VMU slot from A1 through D2");
        };
        let controller = controller.to_ascii_uppercase();
        if !(b'A'..=b'D').contains(&controller) {
            return Err("expected a VMU slot from A1 through D2");
        }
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
        || name.ends_with(' ')
        || matches!(name, "." | "..")
        || !name.bytes().all(|byte| byte == b' ' || name_byte(byte))
    {
        return Err(
            "expected 1–12 ASCII letters, digits, spaces, '.', '_' or '-' with no trailing space as the VMU name"
                .into(),
        );
    }
    Ok(())
}

fn parse_upload_name(name: &str) -> Result<String, String> {
    validate_name(name)?;
    Ok(name.to_owned())
}

fn name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"_.-".contains(&byte)
}

fn default_upload_name(path: &Path) -> String {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let name: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii() && name_byte(c as u8) {
                c
            } else {
                '_'
            }
        })
        .take(files::NAME_SIZE)
        .collect();
    if validate_name(&name).is_ok() {
        name
    } else {
        "VMUFILE".into()
    }
}

fn validate_unique_slots(files: &[FileTarget]) -> Result<(), String> {
    for (index, file) in files.iter().enumerate() {
        if let Some(slot) = file.slot {
            if files[..index].iter().any(|other| other.slot == Some(slot)) {
                return Err(format!("VMU slot {slot} was specified more than once"));
            }
        }
    }
    Ok(())
}

fn read_upload(path: &Path, data: bool) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    let (minimum, maximum, description) = if data {
        (BLOCK_SIZE, MAX_FILE_SIZE, "data file of 1–254")
    } else {
        (2 * BLOCK_SIZE, MAX_GAME_SIZE, "game of 2–128")
    };
    File::open(path)
        .and_then(|file| file.take((maximum + 1) as u64).read_to_end(&mut bytes))
        .map_err(|error| format!("{}: {error}", path.display()))?;
    if !(minimum..=maximum).contains(&bytes.len()) || bytes.len() % BLOCK_SIZE != 0 {
        return Err(format!(
            "{}: expected a raw VMS {description} complete 512-byte blocks",
            path.display()
        ));
    }
    Ok(bytes)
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

fn request_header(
    slot: Slot,
    name: &str,
    replace: bool,
    data: bool,
    bytes: &[u8],
) -> [u8; HEADER_SIZE] {
    let mut header = [0; HEADER_SIZE];
    header[..4].copy_from_slice(b"VMUP");
    header[4..8].copy_from_slice(&[
        PROTOCOL_VERSION,
        slot.controller,
        slot.number,
        u8::from(replace) | (u8::from(data) << 1),
    ]);
    header[8..12].copy_from_slice(&(bytes.len() as u32).to_be_bytes());
    header[12..16].copy_from_slice(&crc32(bytes).to_be_bytes());
    header[16..16 + name.len()].copy_from_slice(name.as_bytes());
    header
}

struct Selection {
    item: &'static str,
    noninteractive_message: &'static str,
    empty_message: &'static str,
}

const RECEIVER: Selection = Selection {
    item: "Dreamcast",
    noninteractive_message: "specify --host to choose a Dreamcast without a terminal",
    empty_message:
        "no Dreamcast receivers found on the local network. Boot the updated transfer image or pass --host.",
};

const VMU: Selection = Selection {
    item: "VMU",
    noninteractive_message:
        "specify a VMU slot without a terminal, for example game.vms:A1 or list A1",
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
        return Err(io::Error::other(selection.noninteractive_message));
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

fn select_host(connection: &ConnectionOptions) -> Result<String, String> {
    match &connection.host {
        Some(host) => Ok(host.clone()),
        None => {
            let addresses = discovery::discover(connection.port)?;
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

fn send_file(
    mut connection: TcpStream,
    slot: Slot,
    name: &str,
    replace: bool,
    data: bool,
    bytes: &[u8],
) -> Result<String, String> {
    connection
        .set_read_timeout(Some(TRANSFER_TIMEOUT))
        .and_then(|()| connection.set_write_timeout(Some(TRANSFER_TIMEOUT)))
        .map_err(|error| format!("configuring timeouts: {error}"))?;
    connection
        .write_all(&request_header(slot, name, replace, data, bytes))
        .and_then(|()| connection.write_all(bytes))
        .map_err(|error| format!("sending upload: {error}"))?;
    read_reply(BufReader::new(connection))
}

fn connect_to_slot(
    connection: &ConnectionOptions,
    slot: Option<Slot>,
) -> Result<(TcpStream, Slot), String> {
    let host = select_host(connection)?;
    if let Some(slot) = slot {
        return Ok((connect(&host, connection.port)?, slot));
    }
    let (peer, slots) = query_slots(
        &host,
        connection.port,
        "Boot the updated transfer image or specify a VMU slot.",
    )?;
    let slot = pick(&slots, &VMU)?;
    eprintln!("Using VMU in slot {slot}");
    Ok((connect_to_peer(peer)?, slot))
}

fn assign_slots(files: &[FileTarget], occupied: &[Slot]) -> Result<Vec<Slot>, String> {
    let reserved: Vec<_> = files.iter().filter_map(|file| file.slot).collect();
    for slot in &reserved {
        if !occupied.contains(slot) {
            return Err(format!("no VMU in requested slot {slot}"));
        }
    }
    if files.len() > occupied.len() {
        return Err(format!(
            "{} files need VMU slots, but only {} are occupied",
            files.len(),
            occupied.len()
        ));
    }

    let mut available = occupied
        .iter()
        .copied()
        .filter(|slot| !reserved.contains(slot));
    files
        .iter()
        .map(|file| {
            file.slot
                .or_else(|| available.next())
                .ok_or_else(|| "no VMU slot available for this file".into())
        })
        .collect()
}

fn transfer_files(
    connection: &ConnectionOptions,
    files: &[FileTarget],
    mut transfer: impl FnMut(TcpStream, Slot, usize) -> Result<(), String>,
) -> Result<ExitCode, String> {
    if files.len() <= 1 {
        let slot = files.first().and_then(|file| file.slot);
        let (connection, slot) = connect_to_slot(connection, slot)?;
        transfer(connection, slot, 0)?;
        return Ok(ExitCode::SUCCESS);
    }

    let host = select_host(connection)?;
    let (peer, occupied) = query_slots(&host, connection.port, "Boot the updated transfer image.")?;
    let slots = assign_slots(files, &occupied)?;
    let mut failed = 0;
    for (index, (file, slot)) in files.iter().zip(slots).enumerate() {
        let path = file.path.display();
        eprintln!("{slot}: {path}");
        let result = connect_to_peer(peer).and_then(|connection| transfer(connection, slot, index));
        if let Err(error) = result {
            eprintln!("vmu-bridge: {slot}: {path}: {error}");
            failed += 1;
        }
    }
    println!(
        "Batch complete: {} succeeded, {failed} failed.",
        files.len() - failed
    );
    Ok(if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn execute(transfer: &Transfer) -> Result<ExitCode, String> {
    match transfer {
        Transfer::Push {
            connection,
            replace,
            no_replace,
            data,
            name,
            files,
        } => {
            let replace = *replace || !*no_replace;
            let images = files
                .iter()
                .map(|file| read_upload(&file.path, *data))
                .collect::<Result<Vec<_>, _>>()?;
            transfer_files(connection, files, |connection, slot, index| {
                let derived;
                let name = match name {
                    Some(name) => name,
                    None => {
                        derived = default_upload_name(&files[index].path);
                        &derived
                    }
                };
                let message = send_file(connection, slot, name, replace, *data, &images[index])?;
                println!("{message}");
                Ok(())
            })
        }
        Transfer::Pull {
            connection,
            name,
            name_hex,
            files,
        } => {
            let name = name.or(*name_hex);
            transfer_files(connection, files, |connection, slot, index| {
                let output = files.get(index).map(|file| file.path.as_path());
                let path = files::read(connection, slot, name, output)?;
                println!("Saved {}", path.display());
                Ok(())
            })
        }
        Transfer::List { connection, slot } => {
            let (connection, slot) = connect_to_slot(connection, *slot)?;
            files::list(connection, slot, io::stdout().lock())?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn main() -> ExitCode {
    let args = std::env::args_os();
    if args.len() == 1 {
        print!("{}", Cli::command().render_help());
        return ExitCode::SUCCESS;
    }

    let transfer = Cli::parse_from(args)
        .into_transfer()
        .unwrap_or_else(|error| error.exit());
    match execute(&transfer) {
        Ok(status) => status,
        Err(error) => {
            eprintln!("vmu-bridge: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn parse(args: &[&str]) -> Result<Transfer, clap::Error> {
        Cli::try_parse_from(std::iter::once("vmu-bridge").chain(args.iter().copied()))?
            .into_transfer()
    }

    #[test]
    fn generates_root_and_subcommand_help() {
        Cli::command().debug_assert();
        let help = parse(&["--help"]).unwrap_err();
        assert_eq!(help.kind(), ErrorKind::DisplayHelp);
        let help = help.to_string();
        for fragment in ["Usage: vmu-bridge <COMMAND>", "push", "pull", "list"] {
            assert!(help.contains(fragment), "{help}");
        }

        for (command, argument, option) in [
            ("push", "<FILE.vms[:SLOT]>...", "--no-replace"),
            ("pull", "[OUTPUT.vms[:SLOT]]...", "--name-hex"),
            ("list", "[SLOT]", "--port"),
        ] {
            let help = parse(&[command, "--help"]).unwrap_err();
            assert_eq!(help.kind(), ErrorKind::DisplayHelp);
            let help = help.to_string();
            assert!(
                help.contains(&format!("Usage: vmu-bridge {command}")),
                "{help}"
            );
            assert!(help.contains(argument), "{help}");
            assert!(help.contains(option), "{help}");
            assert!(help.contains("--host <HOST>"), "{help}");
        }
    }

    #[test]
    fn parses_list_and_pull_options() {
        let transfer = parse(&[
            "pull",
            "--host",
            "dc.local",
            "--port=17422",
            "--name",
            "Maple Save",
            "my save.vms:d2",
        ])
        .unwrap();
        let Transfer::Pull {
            connection,
            files,
            name: Some(name),
            name_hex: None,
        } = transfer
        else {
            panic!("expected a named pull for an explicit slot");
        };
        assert_eq!(connection.host.as_deref(), Some("dc.local"));
        assert_eq!(connection.port, 17422);
        assert_eq!(files[0].slot.unwrap().to_string(), "D2");
        assert_eq!(files[0].path, Path::new("my save.vms"));
        assert_eq!(&name, b"Maple Save\0\0");

        let Transfer::Pull {
            files,
            name,
            name_hex,
            ..
        } = parse(&["pull"]).unwrap()
        else {
            panic!("expected a pull with defaults");
        };
        assert!(files.is_empty());
        assert!(name.is_none());
        assert!(name_hex.is_none());
        assert!(matches!(
            parse(&["pull", "--name-hex", "580000000000000000000000"]).unwrap(),
            Transfer::Pull {
                name: None,
                name_hex: Some(_),
                ..
            }
        ));
        assert!(matches!(
            parse(&["list", "A1"]).unwrap(),
            Transfer::List {
                slot: Some(Slot {
                    controller: 0,
                    number: 1
                }),
                ..
            }
        ));
        for invalid in [
            &["pull", "--replace"][..],
            &["pull", "--no-replace"][..],
            &["pull", "--output=ignored"][..],
            &["pull", "--name-hex", "invalid"][..],
            &[
                "pull",
                "--name",
                "X",
                "--name-hex",
                "580000000000000000000000",
            ][..],
            &["list", "--name", "X"][..],
        ] {
            assert!(parse(invalid).is_err(), "accepted {invalid:?}");
        }
    }

    #[test]
    fn exact_request_header() {
        let upload = parse(&[
            "push",
            "--host",
            "192.0.2.42",
            "game.vms:d2",
            "--name",
            "TEST 01",
            "--port=17422",
        ])
        .unwrap();
        let Transfer::Push {
            connection,
            files,
            name: Some(name),
            replace,
            no_replace,
            data,
        } = upload
        else {
            panic!("expected a named upload");
        };
        assert_eq!(connection.port, 17422);
        let game: Vec<u8> = (0..1024).map(|i| i as u8).collect();
        let expected = b"VMUP\x02\x03\x02\x01\0\0\x04\0\xb7\x0b\x4c\x26TEST 01\0\0\0\0\0";
        assert_eq!(
            &request_header(
                files[0].slot.unwrap(),
                &name,
                replace || !no_replace,
                data,
                &game
            ),
            expected
        );
    }

    #[test]
    fn replacement_can_be_disabled_and_reenabled() {
        for (flags, should_replace) in [
            (&[][..], true),
            (&["--no-replace"][..], false),
            (&["--replace"][..], true),
            (&["--no-replace", "--replace"][..], true),
            (&["--replace", "--no-replace"][..], false),
        ] {
            let mut argv = vec!["push", "game.vms:A1"];
            argv.extend(flags);
            let Transfer::Push {
                files,
                name: None,
                replace,
                no_replace,
                data,
                ..
            } = parse(&argv).unwrap()
            else {
                panic!("expected an upload using its filename");
            };
            let file = &files[0];
            let header = request_header(
                file.slot.unwrap(),
                &default_upload_name(&file.path),
                replace || !no_replace,
                data,
                &[0; 1024],
            );
            assert_eq!(header[7], u8::from(should_replace));
            assert_eq!(&header[16..], b"game\0\0\0\0\0\0\0\0");
        }
    }

    #[test]
    fn host_and_slot_are_optional() {
        for (args, host, slot) in [
            (&["push", "game.vms"][..], None, None),
            (
                &["push", "--host", "dc.local", "--", "game.vms"][..],
                Some("dc.local"),
                None,
            ),
            (&["push", "game.vms:b2"][..], None, Some("B2")),
        ] {
            let Transfer::Push {
                files, connection, ..
            } = parse(args).unwrap()
            else {
                panic!("expected an upload");
            };
            assert_eq!(connection.host.as_deref(), host);
            assert_eq!(files[0].slot.map(|slot| slot.to_string()).as_deref(), slot);
        }
    }

    #[test]
    fn strips_only_a_terminal_slot_suffix() {
        for (arg, path, slot) in [
            (r"C:\games\exp.vms:D2", r"C:\games\exp.vms", Some("D2")),
            (r"C:\games\exp.vms", r"C:\games\exp.vms", None),
            ("folder:name/save.vms", "folder:name/save.vms", None),
            ("save.vms:notes", "save.vms:notes", None),
            ("game:A1.vms", "game:A1.vms", None),
        ] {
            let file = FileTarget::parse(arg.into()).unwrap();
            assert_eq!(file.path, Path::new(path));
            assert_eq!(file.slot.map(|slot| slot.to_string()).as_deref(), slot);
        }
        #[cfg(windows)]
        {
            let file = FileTarget::parse("C:A1".into()).unwrap();
            assert_eq!(file.path, Path::new("C:A1"));
            assert!(file.slot.is_none());
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let arg = OsString::from_vec(b"save\xff.vms:B2".to_vec());
            let cli = Cli::try_parse_from(["vmu-bridge".into(), "push".into(), arg]).unwrap();
            let Transfer::Push { files, .. } = cli.into_transfer().unwrap() else {
                panic!("expected upload to preserve its non-UTF-8 filename");
            };
            let file = &files[0];
            assert_eq!(file.path.as_os_str().as_encoded_bytes(), b"save\xff.vms");
            assert_eq!(file.slot.unwrap().to_string(), "B2");
        }
    }

    #[test]
    fn batch_push_and_pull_reserve_explicit_slots_before_assigning_others() {
        let upload = parse(&[
            "push",
            "--data",
            "--",
            "downloads/Maple Save.vms",
            "clock-experiment.vms:A1",
            "third.vms",
        ])
        .unwrap();
        let Transfer::Push {
            files,
            name: None,
            data: true,
            ..
        } = upload
        else {
            panic!("expected a batch with derived names");
        };
        assert_eq!(files.len(), 3);
        assert_eq!(default_upload_name(&files[0].path), "Maple_Save");
        assert_eq!(default_upload_name(&files[1].path), "clock-experi");
        assert_eq!(files[1].path, Path::new("clock-experiment.vms"));

        let occupied = parse_slot_mask("a9").unwrap();
        let slots = assign_slots(&files, &occupied).unwrap();
        assert_eq!(
            slots.iter().map(Slot::to_string).collect::<Vec<_>>(),
            ["B2", "A1", "C2"]
        );
        let pull = parse(&["pull", "first.vms:B2", "second.vms", "third.vms:A1"]).unwrap();
        let Transfer::Pull { files, .. } = pull else {
            panic!("expected a batch pull");
        };
        let slots = assign_slots(&files, &occupied).unwrap();
        assert_eq!(
            slots.iter().map(Slot::to_string).collect::<Vec<_>>(),
            ["B2", "C2", "A1"]
        );
        assert_eq!(
            assign_slots(&files, &parse_slot_mask("a1").unwrap()).unwrap_err(),
            "no VMU in requested slot B2"
        );
        assert!(assign_slots(&files, &parse_slot_mask("09").unwrap())
            .unwrap_err()
            .contains("only 2 are occupied"));
    }

    #[test]
    fn data_upload_sets_the_type_bit_and_keeps_bytes_unchanged() {
        let upload = parse(&["push", "--data", "game.vms:A1"]).unwrap();
        let Transfer::Push {
            files,
            replace,
            no_replace,
            data,
            ..
        } = upload
        else {
            panic!("expected an upload");
        };
        let file = &files[0];
        let header = request_header(
            file.slot.unwrap(),
            &default_upload_name(&file.path),
            replace || !no_replace,
            data,
            &[0; BLOCK_SIZE],
        );
        assert_eq!(&header[..12], b"VMUP\x02\x00\x01\x03\0\0\x02\0");

        let path =
            std::env::temp_dir().join(format!("vmu-bridge-upload-test-{}.vms", std::process::id()));
        let vms: Vec<_> = (0..3 * BLOCK_SIZE)
            .map(|offset| (offset * 17 + offset / BLOCK_SIZE) as u8)
            .collect();
        let mut fixture = File::options()
            .create_new(true)
            .write(true)
            .open(&path)
            .unwrap();
        fixture.write_all(&vms).unwrap();
        drop(fixture);
        let bytes = read_upload(&path, false);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(bytes.unwrap(), vms);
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
            .contains("game.vms:A1"));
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
            assert!(parse(&["list", slot]).is_err());
        }
        for name in [".", "..", "A/B", "name-too-long", "mémoire"] {
            assert!(parse(&["push", "game.vms:A1", "--name", name]).is_err());
        }
        for port in ["0", "65536", "not-a-port"] {
            assert!(parse(&["push", "game.vms:A1", "--port", port]).is_err());
        }
        for invalid in [
            &["game.vms"][..],
            &["push"][..],
            &["push", ":A1"][..],
            &["push", "game.vms", "other.vms", "--name", "MYGAME"][..],
            &["push", "game.vms:A1", "other.vms:a1"][..],
            &["pull", "game.vms:B2", "other.vms:b2"][..],
            &["list", "A1", "B2"][..],
            &["list", "--host", ""][..],
            &["push", "1", "2", "3", "4", "5", "6", "7", "8", "9"][..],
            &["pull", "1", "2", "3", "4", "5", "6", "7", "8", "9"][..],
        ] {
            assert!(parse(invalid).is_err(), "accepted {invalid:?}");
        }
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
