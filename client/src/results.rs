use crate::{crc32, read_reply, Slot, BLOCK_SIZE, CONNECT_TIMEOUT, TRANSFER_TIMEOUT};
use std::fs;
use std::hash::{BuildHasher, RandomState};
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const MAGIC: &[u8; 4] = b"VMUR";
const VERSION: u8 = 1;
const PAYLOAD_START: usize = 28;
const MAX_PAYLOAD: usize = 144;
const FILES: [&str; 3] = ["record.bin", "payload.bin", "result.json"];

fn install_nonce() -> u64 {
    RandomState::new().hash_one(0u8).max(1)
}

pub(super) fn stamp_install(image: &mut [u8]) {
    let Some(start) = image.len().checked_sub(BLOCK_SIZE) else {
        return;
    };
    let block = &image[start..];
    if &block[..4] != MAGIC
        || block[4] != VERSION
        || block[5] != 0
        || block[6..8] == [0, 0]
        || block[8..].iter().any(|&byte| byte != 0)
    {
        return;
    }
    let build_id = crc32(image);
    image[start + 8..start + 12].copy_from_slice(&build_id.to_be_bytes());
    image[start + 12..start + 20].copy_from_slice(&install_nonce().to_be_bytes());
}

fn result_request(slot: Slot) -> [u8; 8] {
    let mut request = [0; 8];
    request[..4].copy_from_slice(MAGIC);
    request[4..7].copy_from_slice(&[VERSION, slot.controller, slot.number]);
    request
}

fn read_record(mut input: impl BufRead) -> Result<[u8; BLOCK_SIZE], String> {
    if read_reply(&mut input)? != "results" {
        return Err("Dreamcast returned an unexpected results status".into());
    }
    let mut record = [0; BLOCK_SIZE];
    input
        .read_exact(&mut record)
        .map_err(|error| format!("reading VMU result block: {error}"))?;
    let mut trailing = [0];
    if input
        .read(&mut trailing)
        .map_err(|error| format!("checking VMU result length: {error}"))?
        != 0
    {
        return Err("Dreamcast returned more than one result block".into());
    }
    Ok(record)
}

fn payload_crc16(payload: &[u8]) -> u16 {
    let mut crc = 0xffff_u16;
    for &byte in payload {
        crc ^= u16::from(byte) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 == 0 {
                crc << 1
            } else {
                (crc << 1) ^ 0x1021
            };
        }
    }
    crc
}

#[derive(Debug)]
struct ResultRecord<'a> {
    experiment: u16,
    build_id: u32,
    install_nonce: u64,
    sequence: u32,
    payload_crc: u16,
    payload: &'a [u8],
}

impl<'a> ResultRecord<'a> {
    fn parse(block: &'a [u8; BLOCK_SIZE]) -> Result<Self, String> {
        if &block[..4] != MAGIC {
            return Err("the VMU game has no experiment result block".into());
        }
        if block[4] != VERSION {
            return Err(format!("unsupported VMU result version {}", block[4]));
        }
        match block[5] {
            0 => return Err("the installed experiment has no completed result".into()),
            1 => {}
            _ => return Err("the VMU result has an invalid completion flag".into()),
        }
        let experiment = u16::from_be_bytes(block[6..8].try_into().unwrap());
        let build_id = u32::from_be_bytes(block[8..12].try_into().unwrap());
        let install_nonce = u64::from_be_bytes(block[12..20].try_into().unwrap());
        let sequence = u32::from_be_bytes(block[20..24].try_into().unwrap());
        if experiment == 0 || sequence == 0 {
            return Err("the VMU result has an invalid experiment or run sequence".into());
        }
        if install_nonce == 0 {
            return Err("the installed experiment has no installation ID. Upload it with the updated vmu-bridge.".into());
        }

        let length = u16::from_be_bytes(block[24..26].try_into().unwrap()) as usize;
        if !(1..=MAX_PAYLOAD).contains(&length) {
            return Err(format!("invalid VMU result payload length {length}"));
        }
        let payload_crc = u16::from_be_bytes(block[26..28].try_into().unwrap());
        let payload = &block[PAYLOAD_START..PAYLOAD_START + length];
        if payload_crc16(payload) != payload_crc {
            return Err("the VMU result payload checksum did not match".into());
        }
        Ok(Self {
            experiment,
            build_id,
            install_nonce,
            sequence,
            payload_crc,
            payload,
        })
    }

    fn directory_name(&self) -> String {
        format!(
            "exp-{:04}-{:016x}-{:08x}",
            self.experiment, self.install_nonce, self.sequence
        )
    }

    fn json(&self, slot: Slot, peer: SocketAddr) -> String {
        let payload_hex: String = self
            .payload
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let pulled_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|time| time.as_secs())
            .ok();
        let pulled_at = pulled_at.map_or_else(|| "null".into(), |time| time.to_string());
        format!(
            concat!(
                "{{\n",
                "  \"version\": {},\n",
                "  \"experimentId\": {},\n",
                "  \"buildId\": \"{:08x}\",\n",
                "  \"installNonce\": \"{:016x}\",\n",
                "  \"sequence\": {},\n",
                "  \"payloadLength\": {},\n",
                "  \"payloadCrc16\": \"{:04x}\",\n",
                "  \"payloadHex\": \"{}\",\n",
                "  \"slot\": \"{}\",\n",
                "  \"receiver\": \"{}\",\n",
                "  \"pulledAtUnixSeconds\": {}\n",
                "}}\n",
            ),
            VERSION,
            self.experiment,
            self.build_id,
            self.install_nonce,
            self.sequence,
            self.payload.len(),
            self.payload_crc,
            payload_hex,
            slot,
            peer,
            pulled_at,
        )
    }
}

fn save_record(
    output: &Path,
    slot: Slot,
    peer: SocketAddr,
    block: &[u8; BLOCK_SIZE],
    record: &ResultRecord<'_>,
) -> Result<PathBuf, String> {
    let name = record.directory_name();
    let destination = output.join(&name);
    match fs::symlink_metadata(&destination) {
        Ok(_) => {
            return Err(format!(
                "VMU result already collected at {}",
                destination.display()
            ))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(format!("{}: {error}", destination.display())),
    }
    fs::create_dir_all(output).map_err(|error| format!("{}: {error}", output.display()))?;
    let staging = output.join(format!(".{name}.{:016x}.tmp", install_nonce()));
    fs::create_dir(&staging).map_err(|error| format!("{}: {error}", staging.display()))?;
    let json = record.json(slot, peer);
    let save = fs::write(staging.join(FILES[0]), block)
        .and_then(|()| fs::write(staging.join(FILES[1]), record.payload))
        .and_then(|()| fs::write(staging.join(FILES[2]), json))
        .and_then(|()| fs::rename(&staging, &destination));
    if let Err(error) = save {
        for file in FILES {
            let _ = fs::remove_file(staging.join(file));
        }
        let _ = fs::remove_dir(staging);
        if fs::symlink_metadata(&destination).is_ok() {
            return Err(format!(
                "VMU result already collected at {}",
                destination.display()
            ));
        }
        return Err(format!("{}: {error}", destination.display()));
    }
    Ok(destination)
}

pub(super) fn pull(
    mut connection: TcpStream,
    slot: Slot,
    output: &Path,
) -> Result<PathBuf, String> {
    let peer = connection
        .peer_addr()
        .map_err(|error| format!("getting the Dreamcast address: {error}"))?;
    connection
        .set_read_timeout(Some(TRANSFER_TIMEOUT))
        .and_then(|()| connection.set_write_timeout(Some(CONNECT_TIMEOUT)))
        .and_then(|()| connection.write_all(&result_request(slot)))
        .and_then(|()| connection.shutdown(Shutdown::Write))
        .map_err(|error| format!("requesting VMU results: {error}"))?;
    let block = read_record(BufReader::new(connection))?;
    let record = ResultRecord::parse(&block)?;
    save_record(output, slot, peer, &block, &record)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SLOT: Slot = Slot {
        controller: 3,
        number: 2,
    };
    const PAYLOAD: &[u8] = b"123456789";

    fn example_record() -> [u8; BLOCK_SIZE] {
        let mut blank = [0; BLOCK_SIZE];
        blank[..8].copy_from_slice(b"VMUR\x01\x00\x00\x3c");
        stamp_install(&mut blank);
        blank[5] = 1;
        blank[20..24].copy_from_slice(&1u32.to_be_bytes());
        blank[24..26].copy_from_slice(&(PAYLOAD.len() as u16).to_be_bytes());
        blank[26..28].copy_from_slice(&[0x29, 0xb1]);
        blank[28..28 + PAYLOAD.len()].copy_from_slice(PAYLOAD);
        blank
    }

    #[test]
    fn stamps_only_blank_result_blocks() {
        let mut game = [0; 3 * BLOCK_SIZE];
        stamp_install(&mut game);
        assert!(game.iter().all(|&byte| byte == 0));

        let offset = 2 * BLOCK_SIZE;
        game[offset..offset + 8].copy_from_slice(b"VMUR\x01\x00\x00\x3c");
        let pristine = game;
        let mut second_install = pristine;
        stamp_install(&mut game);
        stamp_install(&mut second_install);
        assert_eq!(&game[..offset + 8], &pristine[..offset + 8]);
        assert_eq!(
            &game[offset + 8..offset + 12],
            &crc32(&pristine).to_be_bytes()
        );
        assert_ne!(&game[offset + 12..offset + 20], &[0; 8]);
        assert_ne!(
            &game[offset + 12..offset + 20],
            &second_install[offset + 12..offset + 20]
        );
        assert_eq!(&game[offset + 20..], &pristine[offset + 20..]);

        let stamped = game;
        stamp_install(&mut game);
        assert_eq!(game, stamped);
    }

    #[test]
    fn reads_one_binary_block_after_the_status_line() {
        assert_eq!(&result_request(SLOT), b"VMUR\x01\x03\x02\x00");

        let block = example_record();
        let response = [&b"OK results\n"[..], &block].concat();
        assert_eq!(
            read_record(BufReader::new(response.as_slice())).unwrap(),
            block
        );
        assert!(read_record(&response[..response.len() - 1]).is_err());

        let oversized = [response.as_slice(), &[0]].concat();
        assert!(read_record(oversized.as_slice())
            .unwrap_err()
            .contains("more than one"));
        assert!(read_record(&b"OK anything else\n"[..]).is_err());
        assert_eq!(read_record(&b"ERR no VMU\n"[..]).unwrap_err(), "no VMU");
    }

    #[test]
    fn validates_result_identity_length_and_crc() {
        let block = example_record();
        let record = ResultRecord::parse(&block).unwrap();
        assert_eq!(record.experiment, 60);
        assert_eq!(record.sequence, 1);
        assert_eq!(record.payload_crc, 0x29b1);
        assert_eq!(record.payload, PAYLOAD);

        for (index, value, message) in [
            (0, b'Z', "no experiment"),
            (4, 2, "unsupported"),
            (5, 0, "no completed result"),
            (5, 2, "completion flag"),
            (23, 0, "run sequence"),
            (25, 145, "payload length"),
            (28, b'Z', "checksum"),
        ] {
            let mut invalid = block;
            invalid[index] = value;
            assert!(ResultRecord::parse(&invalid).unwrap_err().contains(message));
        }
        let mut untracked = block;
        untracked[12..20].fill(0);
        assert!(ResultRecord::parse(&untracked)
            .unwrap_err()
            .contains("no installation ID"));
    }

    #[test]
    fn archives_new_results_without_overwriting_a_previous_run() {
        let output =
            std::env::temp_dir().join(format!("vmu-results-test-{:016x}", install_nonce()));
        let peer = "127.0.0.1:17421".parse().unwrap();
        let block = example_record();
        let record = ResultRecord::parse(&block).unwrap();
        let dir = save_record(&output, SLOT, peer, &block, &record).unwrap();

        let json = fs::read_to_string(dir.join("result.json")).unwrap();
        assert_eq!(fs::read(dir.join("record.bin")).unwrap(), block);
        assert_eq!(fs::read(dir.join("payload.bin")).unwrap(), PAYLOAD);
        assert!(json.contains("\"experimentId\": 60"));
        assert!(json.contains("\"slot\": \"D2\""));
        let error = save_record(&output, SLOT, peer, &block, &record).unwrap_err();
        assert!(error.contains("already collected"));
        assert_eq!(fs::read_to_string(dir.join("result.json")).unwrap(), json);

        let mut next = block;
        next[23] = 2;
        let next_record = ResultRecord::parse(&next).unwrap();
        let next_dir = save_record(&output, SLOT, peer, &next, &next_record).unwrap();
        assert_ne!(next_dir, dir);
        assert_eq!(fs::read(next_dir.join("record.bin")).unwrap(), next);
        fs::remove_dir_all(output).unwrap();
    }
}
