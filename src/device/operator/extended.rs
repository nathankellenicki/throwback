//! The Operators' extended commands: opcodes 0xA0 to 0xBF, on GB Operator firmware
//! 10.1.0 and SN Operator firmware 1.1.0 or later.
//!
//! Written from the published wire protocol
//! (https://www.epilogue.co/developers/wire-protocol). The reads are checked against
//! a GB Operator on firmware 10.1.2 and an SN Operator on firmware 1.1.1. They use the same port and the same 64-byte frame
//! as the original commands, and differ from them in three ways:
//!
//! - every reply ends in a DONE block that carries a status and echoes the
//!   request's ID, so a failure is reported instead of showing up as silence;
//! - reads take any 512-byte-aligned range;
//! - the device can checksum a range itself.
//!
//! Reads work with or without a session. Inside one the cartridge stays powered,
//! which makes each command faster; writes need one. A session ends on
//! [`Extended::end_session`], when the cartridge is pulled, after the idle timeout
//! in [`DeviceInfo`], and on any original command.
//!
//! [`Operator`](super::Operator) reads the signature, the ROM and the save with these
//! when the firmware has them. Everything else still uses the original commands.
//!
//! Not checked on hardware yet: [`Extended::write_save`] and
//! [`Extended::write_rtc`]. There are no methods yet for the LED, camera, sensor
//! and rumble commands, the last three of which only the GB Operator has.

use std::fmt;
use std::io::ErrorKind;
use std::time::Duration;

use super::{Link, BLOCK_SIZE, FRAME_DONE, FRAME_READY};
use crate::device::{ChipType, DeviceError, CRC, PACKET_SIZE};

const FRAME_PROCEED: u8 = 0x02;

/// The protocol version this was written for, as [`DeviceInfo::protocol`] gives it.
pub const PROTOCOL: u16 = 1;

const CMD_PING: u8 = 0xA0;
const CMD_GET_INFO: u8 = 0xA1;
pub(super) const CMD_CART_STATUS: u8 = 0xA2;
const CMD_SESSION_BEGIN: u8 = 0xA4;
const CMD_SESSION_END: u8 = 0xA5;
pub(super) const CMD_ROM_READ: u8 = 0xA8;
const CMD_ROM_CRC32: u8 = 0xA9;
pub(super) const CMD_SAVE_READ: u8 = 0xB1;
const CMD_SAVE_WRITE: u8 = 0xB2;
const CMD_SAVE_CRC32: u8 = 0xB3;
const CMD_RTC_READ: u8 = 0xB4;
const CMD_RTC_WRITE: u8 = 0xB5;
// Also defined, with no method here yet: 0xB8 LED set, 0xB9 LED release, 0xBA to
// 0xBC camera start/capture/stop, 0xBD sensor read, 0xBE rumble.

/// The device answers a frame whose checksum is wrong as if it were this command.
const CMD_BAD_CHECKSUM: u8 = 0xFE;

/// Sent in place of a data block when the cartridge loses contact during a read.
const UNSTABLE: [u8; 8] = [0x55, 0xDE, 0xC0, 0xDE, 0xDB, 0xA1, 0x1A, 0xD5];
/// Starts the 64-byte error packet the device may send just before DONE.
const FAULT: [u8; 2] = [0x55, 0xAA];

const READY_TIMEOUT: Duration = Duration::from_secs(3);
const DATA_TIMEOUT: Duration = Duration::from_secs(5);
/// Flash saves are erased first.
const SAVE_WRITE_TIMEOUT: Duration = Duration::from_secs(120);
const RTC_WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// How often a read reports progress: as often as the original commands do.
const PROGRESS_STEP: usize = 4096;

/// Size of the clock register buffer.
pub const RTC_SIZE: usize = 64;

/// Why the device didn't carry out a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// The firmware doesn't have the command. Firmware from before the extended
    /// commands answers all of them this way.
    UnknownCommand,
    Unsupported,
    BadArgument,
    NoCartridge,
    CartUnstable,
    Aborted,
    Timeout,
    NotPermitted,
    NoSession,
    CartError,
    Other(u8),
}

impl Status {
    /// `None` for success.
    fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            0x00 => return None,
            0x01 => Status::UnknownCommand,
            0x02 => Status::Unsupported,
            0x03 => Status::BadArgument,
            0x04 => Status::NoCartridge,
            0x05 => Status::CartUnstable,
            0x06 => Status::Aborted,
            0x07 => Status::Timeout,
            0x09 => Status::NotPermitted,
            0x0B => Status::NoSession,
            0x0C => Status::CartError,
            other => Status::Other(other),
        })
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Status::UnknownCommand => write!(
                f,
                "This Operator's firmware doesn't have that command. Update it with Playback, then try again"
            ),
            Status::Unsupported => write!(f, "This cartridge or Operator doesn't support that"),
            Status::BadArgument => write!(f, "The device rejected the request as invalid"),
            Status::NoCartridge => {
                write!(f, "No cartridge found. Check that it's pushed in all the way")
            }
            Status::CartUnstable => {
                write!(f, "The cartridge lost contact during the transfer. Reseat it and try again")
            }
            Status::Aborted => write!(f, "The transfer was cancelled"),
            Status::Timeout => write!(f, "The device stopped receiving data"),
            Status::NotPermitted => write!(f, "The device refused to write to this cartridge"),
            Status::NoSession => write!(f, "The cartridge session has ended"),
            Status::CartError => write!(
                f,
                "The cartridge didn't complete the operation. Reseat it and check the result"
            ),
            Status::Other(code) => write!(f, "The device reported status 0x{code:02X}"),
        }
    }
}

/// What the device says about itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    pub protocol: u16,
    /// 0 for a GB Operator, 1 for an SN Operator.
    pub device_id: u8,
    pub board_revision: u8,
    /// Application firmware: major, minor, patch.
    pub application: [u8; 3],
    /// System firmware: major, minor, patch.
    pub system: [u8; 3],
    /// Bit `n` is set when the firmware has opcode `0xA0 + n`.
    pub capabilities: u32,
    pub serial: String,
    /// A session ends after this long with no command.
    pub idle_timeout: Duration,
}

impl DeviceInfo {
    fn parse(block: &[u8]) -> Option<Self> {
        if block.len() < 0x24 || &block[..4] != b"OPSD" {
            return None;
        }
        let serial = block[0x12..0x22].iter().take_while(|&&b| b != 0).map(|&b| b as char).collect();
        Some(DeviceInfo {
            protocol: u16::from_le_bytes([block[4], block[5]]),
            device_id: block[6],
            board_revision: block[7],
            application: [block[8], block[9], block[10]],
            system: [block[11], block[12], block[13]],
            capabilities: u32::from_le_bytes([block[14], block[15], block[16], block[17]]),
            serial,
            idle_timeout: Duration::from_secs(u16::from_le_bytes([block[0x22], block[0x23]]) as u64),
        })
    }

    /// Whether the firmware has `opcode`. The cartridge may still not support it.
    pub fn supports(&self, opcode: u8) -> bool {
        (0xA0..=0xBF).contains(&opcode) && self.capabilities & (1 << (opcode - 0xA0)) != 0
    }
}

/// What the device needs to know about the cartridge to address its memory. The
/// sizes are required: a read with both at zero is rejected.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Memory {
    /// How the save is stored. The same values as [`ChipType`], plus 0x40.
    pub save_code: u8,
    pub rom_size: u32,
    pub save_size: u32,
}

impl Memory {
    pub fn new(chip: ChipType, rom_size: u32, save_size: u32) -> Self {
        Memory { save_code: chip as u8, rom_size, save_size }
    }

    /// Work the sizes out from a cartridge signature, the way the protocol defines.
    pub fn from_signature(signature: &[u8; 64]) -> Self {
        let power = |e: u8| if (1..=31).contains(&e) { 1u32 << e } else { 0 };

        let by_exponent = power(signature[0x05]);
        let encoded = signature[0x0A];
        let mut rom_size = by_exponent;
        if encoded != 0 && (encoded >> 2) < 29 {
            // Sizes that aren't a power of two: 1, 3, 5 or 7 times one.
            let exact = (2 * (encoded as u32 & 3) + 1) << (encoded >> 2);
            rom_size = if by_exponent != 0 { exact.min(by_exponent) } else { exact };
        }

        let kind = signature[0x07];
        let save_size = if kind == 0x24 { 98_304 } else { power(signature[0x06]) };
        let save_code = match kind {
            0x10..=0x1F | 0x42 => 0x01,
            0x20..=0x2F | 0x41 => 0x02,
            0x30..=0x3F | 0x43 => 0x03,
            0x40 => 0x40,
            _ => 0,
        };
        Memory { save_code, rom_size, save_size }
    }
}

struct Request {
    opcode: u8,
    memory: Memory,
    /// Command data, at 0x0A in the frame.
    data: [u8; 48],
}

impl Request {
    fn new(opcode: u8) -> Self {
        Request { opcode, memory: Memory::default(), data: [0; 48] }
    }

    fn memory(mut self, memory: Memory) -> Self {
        self.memory = memory;
        self
    }

    fn byte(mut self, value: u8) -> Self {
        self.data[0] = value;
        self
    }

    fn range(mut self, offset: u32, length: u32) -> Self {
        self.data[..4].copy_from_slice(&offset.to_le_bytes());
        self.data[4..8].copy_from_slice(&length.to_le_bytes());
        self
    }

    fn frame(&self, id: u8) -> [u8; PACKET_SIZE] {
        let mut packet = [0u8; PACKET_SIZE];
        packet[0] = self.opcode;
        packet[1] = self.memory.save_code;
        packet[2..6].copy_from_slice(&self.memory.rom_size.to_le_bytes());
        packet[6..10].copy_from_slice(&self.memory.save_size.to_le_bytes());
        packet[0x0A..0x3A].copy_from_slice(&self.data);
        packet[0x3B] = id;

        let checksum = CRC.checksum(&packet[..60]);
        packet[60..].copy_from_slice(&checksum.to_le_bytes());
        packet
    }
}

/// What one 512-byte block of a reply is.
enum Block {
    Ready,
    Proceed,
    /// `fault` holds the start of an error packet that came just before.
    Done { status: u8, id: u8, fault: Option<[u8; 4]> },
    /// The cartridge lost contact. Not data; DONE will say so too.
    Unstable,
    Data,
}

fn timed_out(error: &DeviceError) -> bool {
    matches!(error, DeviceError::Io(e) if e.kind() == ErrorKind::TimedOut)
}

/// Turn a DONE block into the command's result.
fn finish(sent: u8, status: u8, id: u8, fault: Option<[u8; 4]>) -> Result<(), DeviceError> {
    if id != sent {
        // Firmware from before these commands answers with status 0 and ID 0.
        if id == 0 && status == 0 {
            return Err(DeviceError::Status(Status::UnknownCommand));
        }
        return Err(DeviceError::Protocol(format!(
            "the device answered request {id}, not request {sent}"
        )));
    }
    if let Some(status) = Status::from_code(status) {
        return Err(DeviceError::Status(status));
    }
    if let Some(code) = fault {
        return Err(DeviceError::Protocol(format!(
            "the device reported an error ({:02X} {:02X} {:02X} {:02X})",
            code[0], code[1], code[2], code[3]
        )));
    }
    Ok(())
}

impl Link {
    fn next_request_id(&mut self) -> u8 {
        let id = self.next_id;
        self.next_id = if id == 255 { 1 } else { id + 1 };
        id
    }

    /// Read the next block of the reply to `opcode` into `block` and say what it is.
    fn read_block(&mut self, opcode: u8, block: &mut [u8; BLOCK_SIZE]) -> Result<Block, DeviceError> {
        self.port.read_exact(block)?;

        // An error packet is 64 bytes, so the DONE after it starts inside this block.
        if block[..2] == FAULT && block[64..69] == [0xC0, 0xDE, FRAME_DONE, opcode, !opcode] {
            let mut rest = [0u8; PACKET_SIZE];
            self.port.read_exact(&mut rest)?;
            let fault = [block[2], block[3], block[4], block[5]];
            return Ok(Block::Done { status: block[69], id: block[70], fault: Some(fault) });
        }

        let padded = |from: usize| block[from..].iter().all(|&b| b == 0);
        if block[..2] == [0xC0, 0xDE] && block[4] == !block[3] && padded(7) {
            if block[3] == CMD_BAD_CHECKSUM && opcode != CMD_BAD_CHECKSUM {
                return Err(DeviceError::Protocol("the device rejected the command's checksum".into()));
            }
            if block[3] != opcode {
                return Err(DeviceError::Protocol(format!(
                    "reply to command 0x{:02X} while waiting on 0x{opcode:02X}",
                    block[3]
                )));
            }
            return match block[2] {
                FRAME_READY => Ok(Block::Ready),
                FRAME_PROCEED => Ok(Block::Proceed),
                FRAME_DONE => Ok(Block::Done { status: block[5], id: block[6], fault: None }),
                kind => Err(DeviceError::Protocol(format!("unknown frame kind 0x{kind:02X}"))),
            };
        }
        if block[..8] == UNSTABLE && padded(8) {
            return Ok(Block::Unstable);
        }
        Ok(Block::Data)
    }

    /// Send `request` and wait for READY. Returns the request's ID.
    ///
    /// The device misses a command while output from an earlier transfer is unread.
    /// With `resend`, a missing or wrong reply is answered by cancelling and asking
    /// once more. Only for commands that change nothing.
    fn start(&mut self, request: &Request, resend: bool) -> Result<u8, DeviceError> {
        let mut block = [0u8; BLOCK_SIZE];
        let mut attempt = 0;
        loop {
            attempt += 1;
            self.flush_input();
            let id = self.next_request_id();
            self.send(&request.frame(id))?;
            self.port.set_timeout(READY_TIMEOUT)?;

            let error = match self.read_block(request.opcode, &mut block) {
                Ok(Block::Ready) => return Ok(id),
                Err(e) if timed_out(&e) => DeviceError::NoResponse,
                Err(e) => e,
                Ok(_) => DeviceError::Protocol(format!(
                    "unexpected reply to command 0x{:02X}",
                    request.opcode
                )),
            };
            if !resend || attempt == 2 {
                return Err(error);
            }
            self.cancel()?;
        }
    }

    /// Run a command that uploads nothing. `on_data` gets each data block.
    fn query(
        &mut self,
        request: &Request,
        resend: bool,
        wait: Duration,
        on_data: &mut dyn FnMut(&[u8; BLOCK_SIZE]),
    ) -> Result<(), DeviceError> {
        let saved = self.port.timeout();
        let result = self.query_blocks(request, resend, wait, on_data);
        let _ = self.port.set_timeout(saved);
        result
    }

    fn query_blocks(
        &mut self,
        request: &Request,
        resend: bool,
        wait: Duration,
        on_data: &mut dyn FnMut(&[u8; BLOCK_SIZE]),
    ) -> Result<(), DeviceError> {
        let id = self.start(request, resend)?;
        self.port.set_timeout(wait)?;

        let mut block = [0u8; BLOCK_SIZE];
        loop {
            let error = match self.read_block(request.opcode, &mut block) {
                Ok(Block::Data) => {
                    on_data(&block);
                    continue;
                }
                Ok(Block::Unstable) => continue,
                Ok(Block::Done { status, id: echoed, fault }) => {
                    return finish(id, status, echoed, fault);
                }
                Ok(Block::Ready | Block::Proceed) => DeviceError::Protocol(format!(
                    "unexpected frame in the reply to command 0x{:02X}",
                    request.opcode
                )),
                Err(e) => e,
            };
            // The device may still be sending. Stop it, so the next command is heard.
            let _ = self.cancel();
            return Err(error);
        }
    }

    /// Run a command that uploads `data` in 64-byte packets once the device asks for
    /// it. Never sent twice: after a failure the write may have reached the cartridge.
    fn upload(
        &mut self,
        request: &Request,
        data: &[u8],
        wait: Duration,
        progress: &dyn Fn(u32),
    ) -> Result<(), DeviceError> {
        let saved = self.port.timeout();
        let result = self.upload_packets(request, data, wait, progress);
        let _ = self.port.set_timeout(saved);
        result
    }

    fn upload_packets(
        &mut self,
        request: &Request,
        data: &[u8],
        wait: Duration,
        progress: &dyn Fn(u32),
    ) -> Result<(), DeviceError> {
        let id = self.start(request, false)?;
        self.port.set_timeout(DATA_TIMEOUT)?;

        // The device refuses a write with DONE in place of PROCEED. Nothing may be
        // sent before PROCEED.
        let mut block = [0u8; BLOCK_SIZE];
        match self.read_block(request.opcode, &mut block)? {
            Block::Proceed => {}
            Block::Done { status, id: echoed, fault } => {
                finish(id, status, echoed, fault)?;
                return Err(DeviceError::Protocol("the device ended the write before it began".into()));
            }
            _ => {
                return Err(DeviceError::Protocol(format!(
                    "unexpected reply to command 0x{:02X}",
                    request.opcode
                )));
            }
        }

        let mut sent = 0;
        for chunk in data.chunks(PACKET_SIZE) {
            let mut packet = [0xFFu8; PACKET_SIZE];
            packet[..chunk.len()].copy_from_slice(chunk);
            self.port.write_all(&packet)?;
            sent += chunk.len();
            progress(sent as u32);
        }
        self.port.flush()?;

        self.port.set_timeout(wait)?;
        match self.read_block(request.opcode, &mut block) {
            Ok(Block::Done { status, id: echoed, fault }) => finish(id, status, echoed, fault),
            Ok(_) => Err(DeviceError::Protocol(
                "the device didn't confirm the write. Read it back to check it".into(),
            )),
            Err(e) => Err(DeviceError::Protocol(format!(
                "the device didn't confirm the write ({e}). Read it back to check it"
            ))),
        }
    }

    /// Run a command whose answer is a single data block.
    fn query_one(
        &mut self,
        request: &Request,
        wait: Duration,
    ) -> Result<[u8; BLOCK_SIZE], DeviceError> {
        let mut answer = None;
        self.query(request, true, wait, &mut |block| {
            answer.get_or_insert(*block);
        })?;
        answer.ok_or_else(|| {
            DeviceError::Protocol(format!("no data in the reply to command 0x{:02X}", request.opcode))
        })
    }

    /// Read a 512-byte-aligned range of the ROM or the save.
    fn read_range(
        &mut self,
        request: Request,
        offset: u32,
        length: u32,
        progress: &dyn Fn(u32),
    ) -> Result<Vec<u8>, DeviceError> {
        let mut data = Vec::with_capacity(length as usize);
        let wait = DATA_TIMEOUT + Duration::from_millis(10) * (offset / 1024);
        self.query(&request.range(offset, length), true, wait, &mut |block| {
            data.extend_from_slice(block);
            if data.len().is_multiple_of(PROGRESS_STEP) || data.len() == length as usize {
                progress(data.len() as u32);
            }
        })?;
        if data.len() != length as usize {
            return Err(DeviceError::Protocol(format!(
                "the device sent {} of {length} bytes",
                data.len()
            )));
        }
        Ok(data)
    }

    /// Have the device checksum a 512-byte-aligned range of the ROM or the save.
    fn crc_range(&mut self, request: Request, offset: u32, length: u32) -> Result<u32, DeviceError> {
        let wait = DATA_TIMEOUT + Duration::from_millis(10) * ((offset + length) / 1024);
        let block = self.query_one(&request.range(offset, length), wait)?;
        Ok(u32::from_le_bytes([block[0], block[1], block[2], block[3]]))
    }
}

/// Whether `offset` and `length` are a range the device accepts within `size`.
fn check_range(offset: u32, length: u32, size: u32) -> Result<(), DeviceError> {
    let block = BLOCK_SIZE as u32;
    let aligned = offset.is_multiple_of(block) && length.is_multiple_of(block);
    let inside = offset.checked_add(length).is_some_and(|end| end <= size);
    if length == 0 || !aligned || !inside {
        return Err(DeviceError::Status(Status::BadArgument));
    }
    Ok(())
}

/// The save's size rounded up to whole blocks, which is how the device reads it.
fn save_blocks(memory: Memory) -> Result<u32, DeviceError> {
    if memory.save_size == 0 {
        return Err(DeviceError::Status(Status::Unsupported));
    }
    Ok(memory.save_size.next_multiple_of(BLOCK_SIZE as u32))
}

fn signature_of(block: &[u8; BLOCK_SIZE]) -> [u8; 64] {
    let mut signature = [0u8; 64];
    signature.copy_from_slice(&block[..64]);
    signature
}

/// The extended commands of an [`Operator`](super::Operator). Get one from
/// [`Operator::extended`](super::Operator::extended).
pub struct Extended<'a> {
    pub(super) link: &'a mut Link,
}

impl Extended<'_> {
    /// Ask the device what it is. Fails with [`Status::UnknownCommand`] on firmware
    /// from before the extended commands.
    pub fn info(&mut self) -> Result<DeviceInfo, DeviceError> {
        let block = self.link.query_one(&Request::new(CMD_GET_INFO), DATA_TIMEOUT)?;
        DeviceInfo::parse(&block).ok_or(DeviceError::Status(Status::UnknownCommand))
    }

    /// Like [`info`](Self::info), with `None` for firmware that lacks these commands.
    pub fn detect(&mut self) -> Result<Option<DeviceInfo>, DeviceError> {
        match self.info() {
            Ok(info) => Ok(Some(info)),
            Err(DeviceError::Status(Status::UnknownCommand)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Check that the device is answering.
    pub fn ping(&mut self) -> Result<(), DeviceError> {
        let challenge = self.link.next_id.wrapping_mul(0x9D);
        let block = self.link.query_one(&Request::new(CMD_PING).byte(challenge), DATA_TIMEOUT)?;
        if block[0] != !challenge {
            return Err(DeviceError::Protocol("wrong answer to a ping".into()));
        }
        Ok(())
    }

    /// Read the cartridge signature: the same 64 bytes ReadSignature gives. An empty
    /// slot still answers, with the platform nibble (byte 2, high half) at zero.
    /// Inside a session, this ends the session if no cartridge header reads any more.
    pub fn signature(&mut self) -> Result<[u8; 64], DeviceError> {
        let block = self.link.query_one(&Request::new(CMD_CART_STATUS), DATA_TIMEOUT)?;
        Ok(signature_of(&block))
    }

    /// Read the signature of the cartridge the open session belongs to. Fails with
    /// [`Status::NoSession`] or [`Status::NoCartridge`] instead of answering for
    /// another cartridge. Like any command, this restarts the idle timeout.
    pub fn session_signature(&mut self) -> Result<[u8; 64], DeviceError> {
        let block = self.link.query_one(&Request::new(CMD_CART_STATUS).byte(0x01), DATA_TIMEOUT)?;
        Ok(signature_of(&block))
    }

    /// Open a session and return the cartridge's signature as read inside it. Needs
    /// a cartridge whose header reads. Opening one that is already open is fine.
    pub fn begin_session(&mut self) -> Result<[u8; 64], DeviceError> {
        self.link.query(&Request::new(CMD_SESSION_BEGIN), false, DATA_TIMEOUT, &mut |_| {})?;
        self.session_signature().inspect_err(|_| {
            let _ = self.end_session();
        })
    }

    /// Close the session. Fails with [`Status::NoSession`] if none is open.
    pub fn end_session(&mut self) -> Result<(), DeviceError> {
        self.link.query(&Request::new(CMD_SESSION_END), false, DATA_TIMEOUT, &mut |_| {})
    }

    /// Read `length` bytes of the ROM from `offset`. Both must be multiples of 512.
    pub fn read_rom(
        &mut self,
        memory: Memory,
        offset: u32,
        length: u32,
        progress: &dyn Fn(u32),
    ) -> Result<Vec<u8>, DeviceError> {
        check_range(offset, length, memory.rom_size)?;
        self.link.read_range(Request::new(CMD_ROM_READ).memory(memory), offset, length, progress)
    }

    /// The CRC-32 (the zlib one) of a ROM range, worked out by the device.
    pub fn rom_crc32(&mut self, memory: Memory, offset: u32, length: u32) -> Result<u32, DeviceError> {
        check_range(offset, length, memory.rom_size)?;
        self.link.crc_range(Request::new(CMD_ROM_CRC32).memory(memory), offset, length)
    }

    /// Read the whole save.
    pub fn read_save(&mut self, memory: Memory, progress: &dyn Fn(u32)) -> Result<Vec<u8>, DeviceError> {
        let length = save_blocks(memory)?;
        let request = Request::new(CMD_SAVE_READ).memory(memory);
        let mut data = self.link.read_range(request, 0, length, progress)?;
        data.truncate(memory.save_size as usize);
        Ok(data)
    }

    /// The CRC-32 of the whole save, worked out by the device. A save that isn't a
    /// multiple of 512 bytes is checksummed up to the next one, so this only matches
    /// the CRC of [`read_save`](Self::read_save)'s bytes when it is.
    pub fn save_crc32(&mut self, memory: Memory) -> Result<u32, DeviceError> {
        let length = save_blocks(memory)?;
        self.link.crc_range(Request::new(CMD_SAVE_CRC32).memory(memory), 0, length)
    }

    /// Replace the whole save. Needs an open session, and `data` must be exactly the
    /// save's size. Not rolled back if it fails partway, and never to be repeated
    /// without reading the save back first.
    pub fn write_save(
        &mut self,
        memory: Memory,
        data: &[u8],
        progress: &dyn Fn(u32),
    ) -> Result<(), DeviceError> {
        if data.is_empty() || data.len() as u32 != memory.save_size {
            return Err(DeviceError::Status(Status::BadArgument));
        }
        let request = Request::new(CMD_SAVE_WRITE).memory(memory);
        self.link.upload(&request, data, SAVE_WRITE_TIMEOUT, progress)
    }

    /// Read the cartridge clock's raw registers. Fails with [`Status::Unsupported`]
    /// on a cartridge with no clock.
    pub fn read_rtc(&mut self, memory: Memory) -> Result<[u8; RTC_SIZE], DeviceError> {
        let block = self.link.query_one(&Request::new(CMD_RTC_READ).memory(memory), DATA_TIMEOUT)?;
        let mut registers = [0u8; RTC_SIZE];
        registers.copy_from_slice(&block[..RTC_SIZE]);
        Ok(registers)
    }

    /// Set the cartridge clock from raw registers, in the layout
    /// [`read_rtc`](Self::read_rtc) gives. Needs an open session.
    pub fn write_rtc(&mut self, memory: Memory, registers: &[u8; RTC_SIZE]) -> Result<(), DeviceError> {
        let request = Request::new(CMD_RTC_WRITE).memory(memory);
        self.link.upload(&request, registers, RTC_WRITE_TIMEOUT, &|_| {})
    }
}
