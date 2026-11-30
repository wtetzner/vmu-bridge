use crate::{
    crc32, name_byte, read_reply, Slot, BLOCK_SIZE, CONNECT_TIMEOUT, MAX_FILE_SIZE,
    TRANSFER_TIMEOUT,
};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::net::{Shutdown, TcpStream};
use std::path::{Path, PathBuf};

pub(super) const NAME_SIZE: usize = 12;
const ENTRY_SIZE: usize = 1 + NAME_SIZE + 2;
const MAX_LIST_SIZE: usize = MAX_FILE_SIZE / BLOCK_SIZE * ENTRY_SIZE;
const FILE_PROTOCOL_VERSION: u8 = 1;

type Filename = [u8; NAME_SIZE];

pub(super) fn parse_text_name(value: &str) -> Result<Filename, String> {
    if value.trim_end_matches(' ').is_empty()
        || value.len() > NAME_SIZE
        || !value.bytes().all(|byte| (b' '..=b'~').contains(&byte))
    {
        return Err("expected 1–12 printable ASCII bytes as the VMU filename".into());
    }
    let mut name = [0; NAME_SIZE];
    name[..value.len()].copy_from_slice(value.as_bytes());
    Ok(name)
}

fn decode_hex_name(value: &str) -> Result<Filename, String> {
    if value.len() != 2 * NAME_SIZE || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("expected 24 hexadecimal digits as the VMU filename".into());
    }
    let mut name = [0; NAME_SIZE];
    for (index, byte) in name.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&value[2 * index..2 * index + 2], 16)
            .map_err(|error| error.to_string())?;
    }
    Ok(name)
}

pub(super) fn parse_hex_name(value: &str) -> Result<Filename, String> {
    let name = decode_hex_name(value)?;
    let end = name.iter().position(|&byte| byte == 0).unwrap_or(NAME_SIZE);
    if end == 0 || name[end..].iter().any(|&byte| byte != 0) {
        return Err("expected a nonempty VMU filename padded with zero bytes".into());
    }
    Ok(name)
}

fn name_bytes(name: &Filename) -> &[u8] {
    let end = name.iter().position(|&byte| byte == 0).unwrap_or(NAME_SIZE);
    let content = &name[..end];
    let length = content
        .iter()
        .rposition(|&byte| byte != b' ')
        .map_or(0, |index| index + 1);
    &content[..length]
}

fn list_name(name: &Filename) -> String {
    let content = name_bytes(name);
    if content.iter().all(|byte| (b' '..=b'~').contains(byte)) {
        return String::from_utf8_lossy(content).into_owned();
    }
    let mut hex: String = content.iter().map(|byte| format!("{byte:02x}")).collect();
    hex.push_str(&"00".repeat(NAME_SIZE - content.len()));
    format!("--name-hex {hex}")
}

fn default_output(name: &Filename) -> PathBuf {
    let safe: String = name_bytes(name)
        .iter()
        .map(|&byte| {
            if name_byte(byte) {
                char::from(byte)
            } else {
                '_'
            }
        })
        .collect();
    let stem = safe.trim_matches('.');
    if stem.is_empty() {
        return PathBuf::from("VMUFILE.vms");
    }
    // DOS device names remain reserved on Windows even with a VMS extension.
    let first_component = stem
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    let device_name = matches!(first_component.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (first_component.len() == 4
            && (first_component.starts_with("COM") || first_component.starts_with("LPT"))
            && first_component.as_bytes()[3].is_ascii_digit());
    let prefix = if device_name { "_" } else { "" };
    PathBuf::from(format!("{prefix}{stem}.vms"))
}

fn request(tag: &[u8; 4], slot: Slot) -> [u8; 8] {
    let mut request = [0; 8];
    request[..4].copy_from_slice(tag);
    request[4..7].copy_from_slice(&[FILE_PROTOCOL_VERSION, slot.controller, slot.number]);
    request
}

fn read_request(slot: Slot, name: Option<Filename>) -> [u8; 8 + NAME_SIZE] {
    let mut bytes = [0; 8 + NAME_SIZE];
    bytes[..8].copy_from_slice(&request(b"VMUG", slot));
    if let Some(name) = name {
        bytes[8..].copy_from_slice(&name);
    }
    bytes
}

fn send_request(mut connection: TcpStream, request: &[u8]) -> Result<BufReader<TcpStream>, String> {
    connection
        .set_read_timeout(Some(TRANSFER_TIMEOUT))
        .and_then(|()| connection.set_write_timeout(Some(CONNECT_TIMEOUT)))
        .and_then(|()| connection.write_all(request))
        .and_then(|()| connection.shutdown(Shutdown::Write))
        .map_err(|error| format!("requesting VMU file data: {error}"))?;
    Ok(BufReader::new(connection))
}

fn read_payload(
    mut input: impl BufRead,
    maximum: usize,
    has_name: bool,
) -> Result<(Vec<u8>, Option<Filename>), String> {
    let status = read_reply(&mut input)?;
    let mut fields = status.split_ascii_whitespace();
    let mut required = || {
        fields
            .next()
            .ok_or("Dreamcast returned an incomplete file response")
    };
    let length = required()?;
    let length = length
        .parse::<usize>()
        .ok()
        .filter(|n| *n <= maximum && length.bytes().all(|byte| byte.is_ascii_digit()))
        .ok_or("Dreamcast returned an invalid file length")?;
    let checksum = required()?;
    if checksum.len() != 8 || !checksum.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("Dreamcast returned an invalid file checksum".into());
    }
    let checksum = u32::from_str_radix(checksum, 16).map_err(|error| error.to_string())?;
    let name = if has_name {
        Some(decode_hex_name(required()?)?)
    } else {
        None
    };
    if fields.next().is_some() {
        return Err("Dreamcast returned unexpected fields in the file response".into());
    }

    let mut payload = vec![0; length];
    input
        .read_exact(&mut payload)
        .map_err(|error| format!("reading VMU file data: {error}"))?;
    let mut trailing = [0];
    if input
        .read(&mut trailing)
        .map_err(|error| format!("checking VMU response length: {error}"))?
        != 0
    {
        return Err("Dreamcast returned more bytes than the announced length".into());
    }
    if crc32(&payload) != checksum {
        return Err("VMU file checksum did not match".into());
    }
    Ok((payload, name))
}

fn save_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    if let Err(error) = file.write_all(bytes) {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(format!("{}: {error}", path.display()));
    }
    Ok(())
}

pub(super) fn read(
    connection: TcpStream,
    slot: Slot,
    name: Option<Filename>,
    output: Option<&Path>,
) -> Result<PathBuf, String> {
    let input = send_request(connection, &read_request(slot, name))?;
    let (payload, filename) = read_payload(input, MAX_FILE_SIZE, true)?;
    if payload.is_empty() || payload.len() % BLOCK_SIZE != 0 {
        return Err("Dreamcast returned an invalid VMS length".into());
    }
    let filename = filename.ok_or("Dreamcast returned no filename")?;
    let destination = output
        .map(Path::to_path_buf)
        .unwrap_or_else(|| default_output(&filename));
    save_file(&destination, &payload)?;
    Ok(destination)
}

fn write_list(payload: &[u8], mut output: impl Write) -> Result<(), String> {
    if payload.len() % ENTRY_SIZE != 0 {
        return Err("Dreamcast returned an incomplete VMU directory entry".into());
    }

    for entry in payload.chunks_exact(ENTRY_SIZE) {
        let kind = match entry[0] {
            0xcc => "GAME",
            0x33 => "DATA",
            _ => return Err("Dreamcast returned an unknown VMU file type".into()),
        };
        let blocks = u16::from_be_bytes([entry[13], entry[14]]);
        if !(1..=254).contains(&blocks) {
            return Err("Dreamcast returned an invalid VMU file size".into());
        }
        let name = list_name(entry[1..1 + NAME_SIZE].try_into().unwrap());
        writeln!(output, "{kind}\t{blocks}\t{name}")
            .map_err(|error| format!("writing directory listing: {error}"))?;
    }
    Ok(())
}

pub(super) fn list(connection: TcpStream, slot: Slot, output: impl Write) -> Result<(), String> {
    let input = send_request(connection, &request(b"VMUL", slot))?;
    let (payload, _) = read_payload(input, MAX_LIST_SIZE, false)?;
    write_list(&payload, output)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SLOT: Slot = Slot {
        controller: 2,
        number: 1,
    };

    #[test]
    fn requests_exact_read_and_list_headers() {
        let name = parse_text_name("Maple Save").unwrap();
        assert_eq!(
            &read_request(SLOT, Some(name)),
            b"VMUG\x01\x02\x01\0Maple Save\0\0"
        );
        assert_eq!(
            &read_request(SLOT, None),
            b"VMUG\x01\x02\x01\0\0\0\0\0\0\0\0\0\0\0\0\0"
        );
        assert_eq!(&request(b"VMUL", SLOT), b"VMUL\x01\x02\x01\0");
        assert_eq!(
            &parse_hex_name("815c00000000000000000000").unwrap(),
            b"\x81\x5c\0\0\0\0\0\0\0\0\0\0"
        );
        assert!(parse_hex_name("81005c000000000000000000").is_err());
    }

    #[test]
    fn full_payload_requires_exact_length_and_crc() {
        let name = "47616d650000000000000000";
        let expected = [0x88; 2 * BLOCK_SIZE];
        let mut reply =
            format!("OK {} {:08x} {name}\n", expected.len(), crc32(&expected)).into_bytes();
        reply.extend_from_slice(&expected);
        let (bytes, name) = read_payload(reply.as_slice(), MAX_FILE_SIZE, true).unwrap();
        assert_eq!(bytes, expected);
        assert_eq!(name.unwrap(), *b"Game\0\0\0\0\0\0\0\0");

        assert!(read_payload(reply.as_slice(), BLOCK_SIZE, true)
            .unwrap_err()
            .contains("length"));
        assert!(read_payload(&reply[..reply.len() - 1], MAX_FILE_SIZE, true)
            .unwrap_err()
            .contains("reading VMU file data"));
        *reply.last_mut().unwrap() ^= 1;
        assert!(read_payload(reply.as_slice(), MAX_FILE_SIZE, true)
            .unwrap_err()
            .contains("checksum"));
        reply.push(0);
        assert!(read_payload(reply.as_slice(), MAX_FILE_SIZE, true)
            .unwrap_err()
            .contains("announced length"));
    }

    #[test]
    fn generic_listing_shows_games_data_and_legacy_names() {
        let game = b"\xccGAME        \x00\x03";
        let save = b"\x33\x81\x5c\0\0\0\0\0\0\0\0\0\0\x00\x02";
        let mut payload = game.to_vec();
        payload.extend_from_slice(save);
        let mut output = Vec::new();
        write_list(&payload, &mut output).unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "GAME\t3\tGAME\nDATA\t2\t--name-hex 815c00000000000000000000\n"
        );
        assert!(write_list(&payload[..payload.len() - 1], &mut Vec::new()).is_err());
        assert!(read_payload(&b"OK 0 00000000\n"[..], MAX_LIST_SIZE, false).is_ok());
    }

    #[test]
    fn downloaded_filenames_cannot_escape_the_destination() {
        assert_eq!(default_output(b"../foo\0\0\0\0\0\0"), Path::new("_foo.vms"));
        assert_eq!(
            default_output(b"CON\0\0\0\0\0\0\0\0\0"),
            Path::new("_CON.vms")
        );
        assert_eq!(default_output(b"GAME        "), Path::new("GAME.vms"));
    }

    #[test]
    fn refusing_an_existing_file_preserves_its_bytes() {
        let directory =
            std::env::temp_dir().join(format!("vmu-bridge-download-test-{}", std::process::id()));
        fs::create_dir(&directory).unwrap();
        let path = directory.join("GAME.vms");
        save_file(&path, b"original").unwrap();
        assert!(save_file(&path, b"replacement").is_err());
        let bytes = fs::read(&path).unwrap();
        fs::remove_file(path).unwrap();
        fs::remove_dir(directory).unwrap();
        assert_eq!(bytes, b"original");
    }
}
