//! Tests of the Operator's extended commands (0xA0 to 0xBF) against a simulated
//! device.
//!
//! The simulator reproduces what a GB Operator does on firmware 10.1.2: every reply
//! is 512-byte blocks ending in a DONE that carries a status and the request's ID,
//! a frame with a wrong checksum is answered as command 0xFE, writes are refused
//! with DONE in place of PROCEED, and an original command ends the session.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::rc::Rc;
use std::time::Duration;

use throwback::device::operator::extended::{Memory, Status};
use throwback::device::operator::{Operator, OperatorPort};
use throwback::device::{CartridgeDevice, ChipType, DeviceError, DeviceKind};

const OK: u8 = 0x00;
const UNKNOWN_COMMAND: u8 = 0x01;
const UNSUPPORTED: u8 = 0x02;
const BAD_ARGUMENT: u8 = 0x03;
const NO_CARTRIDGE: u8 = 0x04;
const CART_UNSTABLE: u8 = 0x05;
const NO_SESSION: u8 = 0x0B;

/// The signature of a 128 KB cartridge with 32 KB of battery-backed RAM, as a GB
/// Operator reported it.
const SIGNATURE: [u8; 20] = [
    0x0A, 0x00, 0x20, 0x01, 0x01, 0x11, 0x0F, 0x22, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x1B, 0x02,
    0x03, 0xB3, 0xE5, 0xCE,
];

#[derive(Default)]
struct Sim {
    /// Empty when there is no cartridge.
    signature: Vec<u8>,
    rom: Vec<u8>,
    save: Vec<u8>,
    rtc: Option<[u8; 64]>,
    out: VecDeque<u8>,
    input: Vec<u8>,
    session: bool,
    /// Answer as firmware from before the extended commands does.
    old_firmware: bool,
    /// Answer every frame as one with a wrong checksum.
    reject_checksums: bool,
    /// Lose contact with the cartridge partway through the next ROM read.
    unstable: bool,
    /// Send an error packet before the DONE of the next ROM read.
    fault: bool,
    /// Commands to miss, as the device does after a transfer was cut off.
    miss: usize,
    /// Command, request ID and bytes still expected for a write.
    upload: Option<(u8, u8, usize)>,
    uploaded: Vec<u8>,
    commands: Vec<u8>,
    ids: Vec<u8>,
    aborts: usize,
}

impl Sim {
    fn frame(&mut self, kind: u8, command: u8, status: u8, id: u8) {
        let mut block = [0u8; 512];
        block[..7].copy_from_slice(&[0xC0, 0xDE, kind, command, !command, status, id]);
        self.out.extend(block);
    }

    fn ready(&mut self, command: u8) {
        self.frame(0, command, 0, 0);
    }

    fn done(&mut self, command: u8, status: u8, id: u8) {
        self.frame(1, command, status, id);
    }

    /// READY, then DONE with `status`.
    fn answer(&mut self, command: u8, status: u8, id: u8) {
        self.ready(command);
        self.done(command, status, id);
    }

    /// READY, one data block starting with `payload`, then DONE.
    fn answer_with(&mut self, command: u8, payload: &[u8], status: u8, id: u8) {
        let mut block = [0u8; 512];
        block[..payload.len()].copy_from_slice(payload);
        self.ready(command);
        self.out.extend(block);
        self.done(command, status, id);
    }

    fn signature_block(&self) -> [u8; 64] {
        let mut block = [0u8; 64];
        block[..self.signature.len()].copy_from_slice(&self.signature);
        block
    }

    fn packet(&mut self, p: &[u8]) {
        if let Some((command, id, left)) = self.upload {
            let n = left.min(p.len());
            assert!(p[n..].iter().all(|&b| b == 0xFF), "upload padded with something other than 0xFF");
            self.uploaded.extend(&p[..n]);
            if left > n {
                self.upload = Some((command, id, left - n));
                return;
            }
            self.upload = None;
            let data = std::mem::take(&mut self.uploaded);
            if command == 0xB2 {
                self.save = data;
            } else {
                self.rtc = Some(data.try_into().unwrap());
            }
            self.done(command, OK, id);
            return;
        }
        if p.starts_with(b"EPIABORT") {
            self.aborts += 1;
            self.out.clear();
            return;
        }

        let word = |at: usize| u32::from_le_bytes(p[at..at + 4].try_into().unwrap()) as usize;
        let crc = crc::Crc::<u32>::new(&crc::CRC_32_MPEG_2).checksum(&p[..60]);
        if word(60) as u32 != crc || self.reject_checksums {
            self.answer(0xFE, OK, 0);
            return;
        }
        if !self.out.is_empty() {
            return; // still sending the previous transfer: the command is lost
        }
        if self.miss > 0 {
            self.miss -= 1;
            return;
        }

        let (command, id) = (p[0], p[0x3B]);
        self.commands.push(command);
        self.ids.push(id);
        if self.old_firmware && command >= 0xA0 {
            self.answer(command, OK, 0);
            return;
        }
        let has_cart = !self.signature.is_empty();
        let (offset, length) = (word(0x0A), word(0x0E));

        match command {
            // The original commands. Any of them ends the session.
            0x04 => {
                self.session = false;
                let block = self.signature_block();
                self.answer_with(0x04, &block, OK, 0);
            }
            0x15 => {
                self.session = false;
                self.answer_with(0x15, &[0x21], OK, 0);
            }
            0x00 | 0x02 => {
                self.session = false;
                let (memory, size) = if command == 0x00 { (&self.rom, word(2)) } else { (&self.save, word(6)) };
                let data: Vec<u8> = (0..size).map(|i| memory.get(i).copied().unwrap_or(0)).collect();
                self.ready(command);
                self.out.extend(data);
                self.done(command, OK, 0);
            }
            0xA0 => self.answer_with(command, &[!p[0x0A]], OK, id),
            0xA1 => {
                let mut info = [0u8; 0x24];
                info[..4].copy_from_slice(b"OPSD");
                info[4..14].copy_from_slice(&[1, 0, 0, 1, 10, 1, 2, 2, 0, 0]);
                info[14..18].copy_from_slice(&0x7F3E_0337u32.to_le_bytes());
                info[0x12..0x1E].copy_from_slice(b"0123456789AB");
                info[0x22] = 30;
                self.answer_with(command, &info, OK, id);
            }
            0xA2 if p[0x0A] == 1 && !self.session => self.answer(command, NO_SESSION, id),
            0xA2 if p[0x0A] == 1 && !has_cart => {
                self.session = false;
                self.answer(command, NO_CARTRIDGE, id);
            }
            0xA2 => {
                let block = self.signature_block();
                self.answer_with(command, &block, OK, id);
            }
            0xA4 if !has_cart => self.answer(command, NO_CARTRIDGE, id),
            0xA4 => {
                self.session = true;
                self.answer(command, OK, id);
            }
            0xA5 => {
                let status = if self.session { OK } else { NO_SESSION };
                self.session = false;
                self.answer(command, status, id);
            }
            0xA8 | 0xA9 | 0xB1 | 0xB3 => {
                // The device takes the ROM's size from the command, and reads open
                // bus (a counter) past the end of the cartridge. A save range has to
                // fit the cartridge's own save as well.
                let rom = matches!(command, 0xA8 | 0xA9);
                let size = if rom { word(2) } else { word(6) }.next_multiple_of(512);
                let limit = if rom { size } else { size.min(self.save.len().next_multiple_of(512)) };

                let valid = length > 0 && offset % 512 == 0 && length % 512 == 0;
                if !valid || offset + length > limit {
                    self.answer(command, BAD_ARGUMENT, id);
                    return;
                }
                let range: Vec<u8> = (offset..offset + length)
                    .map(|i| match rom {
                        true => self.rom.get(i).copied().unwrap_or(((i / 2) as u16).to_le_bytes()[i % 2]),
                        false => self.save.get(i).copied().unwrap_or(0),
                    })
                    .collect();
                let range = &range[..];
                self.ready(command);
                if matches!(command, 0xA9 | 0xB3) {
                    let crc = crc::Crc::<u32>::new(&crc::CRC_32_ISO_HDLC).checksum(range);
                    let mut block = [0u8; 512];
                    block[..4].copy_from_slice(&crc.to_le_bytes());
                    self.out.extend(block);
                } else if std::mem::take(&mut self.unstable) {
                    self.out.extend(&range[..512]);
                    let mut block = [0u8; 512];
                    block[..8].copy_from_slice(&[0x55, 0xDE, 0xC0, 0xDE, 0xDB, 0xA1, 0x1A, 0xD5]);
                    self.out.extend(block);
                    self.done(command, CART_UNSTABLE, id);
                    return;
                } else {
                    self.out.extend(range);
                }
                if std::mem::take(&mut self.fault) {
                    let mut packet = [0u8; 64];
                    packet[..3].copy_from_slice(&[0x55, 0xAA, 0x07]);
                    self.out.extend(packet);
                }
                self.done(command, OK, id);
            }
            0xB4 => match self.rtc {
                Some(registers) => self.answer_with(command, &registers, OK, id),
                // A block of zeros still comes before the refusal.
                None => self.answer_with(command, &[], UNSUPPORTED, id),
            },
            0xB2 | 0xB5 if !self.session => self.answer(command, NO_SESSION, id),
            0xB5 if self.rtc.is_none() => self.answer(command, UNSUPPORTED, id),
            0xB2 | 0xB5 => {
                let size = if command == 0xB2 { word(6) } else { 64 };
                self.upload = Some((command, id, size));
                self.ready(command);
                self.frame(2, command, 0, 0);
            }
            reserved if reserved >= 0xA0 => self.answer(reserved, UNKNOWN_COMMAND, id),
            other => panic!("unexpected command {other:#04x}"),
        }
    }
}

struct Port(Rc<RefCell<Sim>>, Duration);

impl Read for Port {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut sim = self.0.borrow_mut();
        if sim.out.is_empty() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let n = buf.len().min(sim.out.len());
        for (b, v) in buf.iter_mut().zip(sim.out.drain(..n)) {
            *b = v;
        }
        Ok(n)
    }
}

impl Write for Port {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut sim = self.0.borrow_mut();
        sim.input.extend(buf);
        while sim.input.len() >= 64 {
            let p: Vec<u8> = sim.input.drain(..64).collect();
            sim.packet(&p);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl OperatorPort for Port {
    fn timeout(&self) -> Duration {
        self.1
    }

    fn set_timeout(&mut self, timeout: Duration) -> Result<(), DeviceError> {
        self.1 = timeout;
        Ok(())
    }
}

fn pattern(size: usize) -> Vec<u8> {
    (0..size).map(|i| (i as u8).rotate_left(3) ^ (i >> 8) as u8 ^ (i >> 16) as u8 | 1).collect()
}

const ROM: usize = 128 * 1024;
const SAVE: usize = 32 * 1024;

fn setup() -> (Rc<RefCell<Sim>>, Operator, Memory) {
    setup_with(ROM, SAVE)
}

fn setup_with(rom: usize, save: usize) -> (Rc<RefCell<Sim>>, Operator, Memory) {
    let sim = Rc::new(RefCell::new(Sim {
        signature: SIGNATURE.to_vec(),
        rom: pattern(rom),
        save: pattern(save),
        ..Default::default()
    }));
    let port = Port(sim.clone(), Duration::from_secs(2));
    let device = Operator::with_port(Box::new(port), DeviceKind::GbOperator);
    (sim, device, Memory::new(ChipType::Sram, rom as u32, save as u32))
}

fn zlib_crc(data: &[u8]) -> u32 {
    crc::Crc::<u32>::new(&crc::CRC_32_ISO_HDLC).checksum(data)
}

fn status(result: Result<impl Sized, DeviceError>) -> Status {
    match result {
        Err(DeviceError::Status(status)) => status,
        Err(other) => panic!("expected a status, got {other}"),
        Ok(_) => panic!("expected a status, got success"),
    }
}

#[test]
fn device_describes_itself() {
    let (_, mut device, _) = setup();
    let info = device.extended().info().unwrap();
    assert_eq!(info.protocol, 1);
    assert_eq!((info.device_id, info.board_revision), (0, 1));
    assert_eq!((info.application, info.system), ([10, 1, 2], [2, 0, 0]));
    assert_eq!(info.serial, "0123456789AB");
    assert_eq!(info.idle_timeout, Duration::from_secs(30));

    for opcode in [0xA0, 0xA1, 0xA2, 0xA4, 0xA5, 0xA8, 0xA9, 0xB1, 0xB5, 0xB8, 0xBE] {
        assert!(info.supports(opcode), "{opcode:#04x}");
    }
    for opcode in [0x04, 0xA3, 0xA6, 0xB0, 0xB6, 0xBF] {
        assert!(!info.supports(opcode), "{opcode:#04x}");
    }
    device.extended().ping().unwrap();
}

#[test]
fn older_firmware_is_told_apart() {
    let (sim, mut device, memory) = setup();
    sim.borrow_mut().old_firmware = true;
    assert_eq!(device.extended().detect().unwrap(), None);
    assert_eq!(status(device.extended().info()), Status::UnknownCommand);
    assert_eq!(status(device.extended().read_rom(memory, 0, 512, &|_| {})), Status::UnknownCommand);
}

#[test]
fn sizes_come_from_the_signature() {
    let mut signature = [0u8; 64];
    signature[..SIGNATURE.len()].copy_from_slice(&SIGNATURE);
    assert_eq!(Memory::from_signature(&signature), Memory::new(ChipType::Sram, 131_072, 32_768));

    // 1.5 MB: three times 512 KB, under a 2 MB exponent.
    signature[0x05] = 21;
    signature[0x0A] = (19 << 2) | 1;
    assert_eq!(Memory::from_signature(&signature).rom_size, 3 * 512 * 1024);

    // Save type 0x24 is always 96 KB, and no save type means no save.
    signature[0x07] = 0x24;
    assert_eq!(Memory::from_signature(&signature).save_size, 98_304);
    signature[0x06] = 0;
    signature[0x07] = 0;
    assert_eq!(Memory::from_signature(&signature), Memory::new(ChipType::Unknown, 3 * 512 * 1024, 0));
}

#[test]
fn rom_ranges_read_and_checksum() {
    let (sim, mut device, memory) = setup();
    let rom = sim.borrow().rom.clone();

    let all = device.extended().read_rom(memory, 0, ROM as u32, &|_| {}).unwrap();
    assert!(all == rom);
    let part = device.extended().read_rom(memory, 4096, 1024, &|_| {}).unwrap();
    assert_eq!(part, rom[4096..5120]);

    assert_eq!(device.extended().rom_crc32(memory, 0, ROM as u32).unwrap(), zlib_crc(&rom));
    assert_eq!(device.extended().rom_crc32(memory, 512, 512).unwrap(), zlib_crc(&rom[512..1024]));

    assert!(sim.borrow().out.is_empty(), "a reply was left unread");
    assert_eq!(sim.borrow().aborts, 0);
    assert_eq!(sim.borrow().ids, [1, 2, 3, 4], "request IDs should count up from 1");
}

#[test]
fn bad_ranges_are_refused_before_they_are_sent() {
    let (sim, mut device, memory) = setup();
    let mut ext = device.extended();
    assert_eq!(status(ext.read_rom(memory, 100, 512, &|_| {})), Status::BadArgument);
    assert_eq!(status(ext.read_rom(memory, 0, 0, &|_| {})), Status::BadArgument);
    assert_eq!(status(ext.read_rom(memory, ROM as u32, 512, &|_| {})), Status::BadArgument);
    assert_eq!(status(ext.rom_crc32(memory, ROM as u32 - 512, 1024)), Status::BadArgument);
    assert!(sim.borrow().commands.is_empty());

    // A save bigger than the cartridge's is for the device to turn down.
    let wrong = Memory::new(ChipType::Sram, ROM as u32, 2 * SAVE as u32);
    assert_eq!(status(ext.read_save(wrong, &|_| {})), Status::BadArgument);
    assert_eq!(sim.borrow().commands, [0xB1]);
}

#[test]
fn save_reads_are_trimmed_to_the_save_size() {
    // An MBC2 save is 256 bytes; the device reads a whole block.
    let (sim, mut device, memory) = setup_with(ROM, 256);
    let save = device.extended().read_save(memory, &|_| {}).unwrap();
    assert_eq!(save, sim.borrow().save);

    let (sim, mut device, memory) = setup();
    let save = device.extended().read_save(memory, &|_| {}).unwrap();
    assert!(save == sim.borrow().save);
    assert_eq!(device.extended().save_crc32(memory).unwrap(), zlib_crc(&save));

    let none = Memory::new(ChipType::Unknown, ROM as u32, 0);
    assert_eq!(status(device.extended().read_save(none, &|_| {})), Status::Unsupported);
}

#[test]
fn sessions_open_close_and_report_their_cartridge() {
    let (sim, mut device, _) = setup();
    let mut ext = device.extended();
    assert_eq!(status(ext.session_signature()), Status::NoSession);
    assert_eq!(status(ext.end_session()), Status::NoSession);

    let signature = ext.begin_session().unwrap();
    assert_eq!(signature[..SIGNATURE.len()], SIGNATURE);
    assert_eq!(ext.session_signature().unwrap(), signature);
    assert_eq!(ext.signature().unwrap(), signature);
    ext.begin_session().unwrap();

    // Pulling the cartridge ends the session at the next check.
    sim.borrow_mut().signature.clear();
    assert_eq!(status(ext.session_signature()), Status::NoCartridge);
    assert_eq!(status(ext.session_signature()), Status::NoSession);
    assert_eq!(status(ext.begin_session()), Status::NoCartridge);
    assert_eq!(ext.signature().unwrap()[2] & 0xF0, 0, "an empty slot still answers");
}

#[test]
fn an_original_command_ends_the_session() {
    let (sim, mut device, _) = setup();
    device.extended().begin_session().unwrap();
    device.read_cartridge_info().unwrap();
    assert!(sim.borrow().session, "the signature is read with an extended command");

    // Flashcart detection only exists as an original command.
    device.detect_flashcart().unwrap();
    assert!(!sim.borrow().session);
    assert_eq!(status(device.extended().session_signature()), Status::NoSession);
}

#[test]
fn save_write_needs_a_session_and_sends_nothing_when_refused() {
    let (sim, mut device, memory) = setup();
    let new = pattern(SAVE).iter().map(|b| b ^ 0x5A).collect::<Vec<u8>>();

    assert_eq!(status(device.extended().write_save(memory, &new, &|_| {})), Status::NoSession);
    assert!(sim.borrow().save != new);
    assert_eq!(sim.borrow().commands, [0xB2], "nothing may follow a refused write");

    // The wrong amount of data never reaches the device.
    device.extended().begin_session().unwrap();
    assert_eq!(status(device.extended().write_save(memory, &new[..100], &|_| {})), Status::BadArgument);
    assert_eq!(sim.borrow().commands.iter().filter(|&&c| c == 0xB2).count(), 1);

    device.extended().write_save(memory, &new, &|_| {}).unwrap();
    assert!(sim.borrow().save == new);
    assert_eq!(device.extended().save_crc32(memory).unwrap(), zlib_crc(&new));
    device.extended().end_session().unwrap();
    assert!(sim.borrow().out.is_empty());
}

#[test]
fn the_last_packet_of_a_write_is_padded() {
    let (sim, mut device, memory) = setup_with(ROM, 100);
    device.extended().begin_session().unwrap();
    let new = vec![0x42; 100];
    device.extended().write_save(memory, &new, &|_| {}).unwrap();
    assert_eq!(sim.borrow().save, new);
}

#[test]
fn clock_reads_and_writes_raw_registers() {
    let (sim, mut device, memory) = setup();
    assert_eq!(status(device.extended().read_rtc(memory)), Status::Unsupported);
    assert!(sim.borrow().out.is_empty(), "the zero block before the refusal was left unread");

    let mut registers = [0u8; 64];
    registers[..5].copy_from_slice(&[12, 34, 5, 6, 0]);
    sim.borrow_mut().rtc = Some(registers);
    assert_eq!(device.extended().read_rtc(memory).unwrap(), registers);

    registers[0] = 59;
    assert_eq!(status(device.extended().write_rtc(memory, &registers)), Status::NoSession);
    device.extended().begin_session().unwrap();
    device.extended().write_rtc(memory, &registers).unwrap();
    assert_eq!(sim.borrow().rtc, Some(registers));
}

#[test]
fn lost_contact_fails_the_read() {
    let (sim, mut device, memory) = setup();
    sim.borrow_mut().unstable = true;
    assert_eq!(status(device.extended().read_rom(memory, 0, 2048, &|_| {})), Status::CartUnstable);
    assert!(sim.borrow().out.is_empty());

    // The next read is unaffected.
    device.extended().read_rom(memory, 0, 2048, &|_| {}).unwrap();
}

#[test]
fn an_error_packet_fails_the_read() {
    let (sim, mut device, memory) = setup();
    sim.borrow_mut().fault = true;
    let error = device.extended().read_rom(memory, 0, 1024, &|_| {}).unwrap_err();
    assert!(error.to_string().contains("07 00 00 00"), "{error}");
    assert!(sim.borrow().out.is_empty(), "the DONE after the error packet was left unread");
    device.extended().read_rom(memory, 0, 1024, &|_| {}).unwrap();
}

#[test]
fn a_missed_read_is_sent_again_but_a_missed_change_is_not() {
    let (sim, mut device, memory) = setup();
    sim.borrow_mut().miss = 1;
    let rom = device.extended().read_rom(memory, 0, 1024, &|_| {}).unwrap();
    assert_eq!(rom, sim.borrow().rom[..1024]);
    assert_eq!(sim.borrow().aborts, 1);

    // Stale output from an earlier transfer is cleared the same way.
    sim.borrow_mut().out.extend([0x55; 3000]);
    device.extended().ping().unwrap();

    sim.borrow_mut().miss = 1;
    assert!(matches!(device.extended().begin_session(), Err(DeviceError::NoResponse)));
    assert!(!sim.borrow().session);
    sim.borrow_mut().miss = 2;
    assert!(matches!(device.extended().signature(), Err(DeviceError::NoResponse)));
}

#[test]
fn a_rejected_checksum_is_reported() {
    let (sim, mut device, _) = setup();
    sim.borrow_mut().reject_checksums = true;
    let error = device.extended().info().unwrap_err();
    assert!(error.to_string().contains("checksum"), "{error}");
}

// The reads every command goes through, as the rest of Throwback calls them.

#[test]
fn reads_use_the_extended_commands_when_the_firmware_has_them() {
    let (sim, mut device, _) = setup();
    assert_eq!(device.read_cartridge_info().unwrap()[..SIGNATURE.len()], SIGNATURE);
    let header = device.read_header().unwrap();
    assert_eq!(header, sim.borrow().rom[..0x4000]);
    let rom = device.read_rom(ChipType::Unknown, ROM as u32, SAVE as u32, &|_| {}).unwrap();
    assert!(rom == sim.borrow().rom);
    let save = device.read_save(ChipType::Unknown, ROM as u32, SAVE as u32, &|_| {}).unwrap();
    assert!(save == sim.borrow().save);

    // The device is asked what it is once, then only extended commands follow.
    assert_eq!(sim.borrow().commands, [0xA1, 0xA2, 0xA8, 0xA8, 0xB1]);
    assert!(sim.borrow().out.is_empty());
}

#[test]
fn reads_use_the_original_commands_on_older_firmware() {
    let (sim, mut device, _) = setup();
    sim.borrow_mut().old_firmware = true;
    assert_eq!(device.read_cartridge_info().unwrap()[..SIGNATURE.len()], SIGNATURE);
    let rom = device.read_rom(ChipType::Unknown, ROM as u32, SAVE as u32, &|_| {}).unwrap();
    assert!(rom == sim.borrow().rom);
    let save = device.read_save(ChipType::Unknown, ROM as u32, SAVE as u32, &|_| {}).unwrap();
    assert!(save == sim.borrow().save);
    assert_eq!(sim.borrow().commands, [0xA1, 0x04, 0x00, 0x02]);
}

#[test]
fn a_read_the_device_turns_down_falls_back_to_the_original_command() {
    // Asked for more save than the cartridge has: the extended command refuses,
    // the original one reads what it is told to.
    let (sim, mut device, _) = setup();
    let save = device.read_save(ChipType::Sram, ROM as u32, 2 * SAVE as u32, &|_| {}).unwrap();
    assert_eq!(save.len(), 2 * SAVE);
    assert!(save[..SAVE] == sim.borrow().save[..]);
    assert_eq!(sim.borrow().commands, [0xA1, 0xB1, 0x02]);
}

#[test]
fn cartridge_trouble_is_reported_not_retried() {
    let (sim, mut device, _) = setup();
    sim.borrow_mut().unstable = true;
    let result = device.read_rom(ChipType::Unknown, ROM as u32, SAVE as u32, &|_| {});
    assert_eq!(status(result), Status::CartUnstable);
    assert_eq!(sim.borrow().commands, [0xA1, 0xA8]);
}

#[test]
fn gba_read_stops_at_the_end_of_the_rom() {
    const MB: usize = 1024 * 1024;
    let (sim, mut device, _) = setup_with(4 * MB, SAVE);
    let seen = std::cell::Cell::new(0);
    let rom = device
        .read_rom(ChipType::Unknown, 32 * MB as u32, 0, &|n| {
            assert!(n >= seen.get(), "progress went backwards");
            seen.set(n);
        })
        .unwrap();
    assert_eq!(rom.len(), 4 * MB);
    assert!(rom == sim.borrow().rom);
    assert_eq!(seen.get() as usize, 4 * MB);
    assert_eq!(sim.borrow().aborts, 0, "nothing needs cancelling");

    // An SN Operator reads all it is asked for.
    let (sim, _, _) = setup_with(MB, 0);
    let port = Port(sim.clone(), Duration::from_secs(2));
    let mut device = Operator::with_port(Box::new(port), DeviceKind::SnOperator);
    let rom = device.read_rom(ChipType::Unknown, 2 * MB as u32, 0, &|_| {}).unwrap();
    assert_eq!(rom.len(), 2 * MB);
}
