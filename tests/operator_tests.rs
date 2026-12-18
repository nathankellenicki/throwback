//! Operator driver tests against a simulated device.
//!
//! The simulator reproduces what a GB Operator does on firmware 10.0.10: 512-byte
//! READY and DONE blocks, payloads with no acknowledgements, `EPIABORT` ending a
//! transfer early, and a command going unanswered while output from the previous
//! transfer is still unread.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::rc::Rc;
use std::time::Duration;

use throwback::device::operator::{Operator, OperatorPort};
use throwback::device::{operator_kind, CartridgeDevice, ChipType, DeviceError, DeviceKind};
use throwback::verify::check_save;

const MB: usize = 1024 * 1024;

#[derive(Default)]
struct Sim {
    signature: Vec<u8>,
    rom: Vec<u8>,
    save: Vec<u8>,
    out: VecDeque<u8>,
    input: Vec<u8>,
    /// Command and bytes still expected for a save or ROM write.
    upload: Option<(u8, usize)>,
    /// Flip a byte in this many of the next ROM or save reads.
    bad_reads: usize,
    /// A byte that stays 0x00 whatever is written to it.
    dead_byte: Option<usize>,
    withhold_done: bool,
    /// Commands to miss, as the device does after a transfer was cut off.
    miss: usize,
    commands: Vec<u8>,
    aborts: usize,
    /// Anything received that was neither a command, an upload, nor an abort.
    strays: usize,
}

impl Sim {
    fn frame(&mut self, kind: u8, command: u8) {
        let mut block = [0u8; 512];
        block[..5].copy_from_slice(&[0xC0, 0xDE, kind, command, !command]);
        self.out.extend(block);
    }

    fn reply(&mut self, command: u8, payload: &[u8]) {
        self.frame(0, command);
        self.out.extend(payload);
        self.frame(1, command);
    }

    fn spoil(&mut self, data: &mut [u8]) {
        if self.bad_reads > 0 {
            self.bad_reads -= 1;
            data[100] ^= 0xFF;
        }
    }

    fn packet(&mut self, p: &[u8]) {
        if let Some((command, left)) = self.upload {
            let n = left.min(p.len());
            let memory = if command == 0x01 { &mut self.rom } else { &mut self.save };
            memory.extend(&p[..n]);
            if left > n {
                self.upload = Some((command, left - n));
                return;
            }
            if let Some(byte) = self.dead_byte {
                memory[byte] = 0;
            }
            self.upload = None;
            if !self.withhold_done {
                self.frame(1, command);
            }
            return;
        }
        if p.starts_with(b"EPIABORT") {
            assert!(p[8..16].iter().zip(b"EPIABORT").all(|(a, b)| *a == !*b));
            assert!(p[16..].iter().all(|&b| b == 0));
            self.aborts += 1;
            self.out.truncate(512);
            self.frame(1, 0x00);
            return;
        }
        let word = |at: usize| u32::from_le_bytes(p[at..at + 4].try_into().unwrap()) as usize;
        let crc = crc::Crc::<u32>::new(&crc::CRC_32_MPEG_2).checksum(&p[..60]);
        if word(60) as u32 != crc {
            self.strays += 1;
            return;
        }
        if !self.out.is_empty() {
            return; // still sending the previous transfer: the command is lost
        }
        if self.miss > 0 {
            self.miss -= 1;
            return;
        }
        if p[0] >= 0xA0 {
            // Firmware from before the extended commands: READY, then a DONE with
            // status 0 and request ID 0.
            self.frame(0, p[0]);
            self.frame(1, p[0]);
            return;
        }
        self.commands.push(p[0]);
        match p[0] {
            0x00 => {
                // Past the end of the cartridge the bus reads as a counter.
                let mut rom: Vec<u8> = (0..word(2))
                    .map(|i| {
                        let open_bus = ((i / 2) as u16).to_le_bytes()[i % 2];
                        self.rom.get(i).copied().unwrap_or(open_bus)
                    })
                    .collect();
                self.spoil(&mut rom);
                self.reply(0x00, &rom);
            }
            0x02 => {
                let mut save = self.save[..word(6)].to_vec();
                self.spoil(&mut save);
                self.reply(0x02, &save);
            }
            0x03 => {
                self.save.clear();
                self.upload = Some((0x03, word(6)));
                self.frame(0, 0x03);
            }
            0x15 => {
                let mut block = [0u8; 512];
                block[0] = 0x21;
                self.reply(0x15, &block);
            }
            0x01 => {
                self.rom.clear();
                self.upload = Some((0x01, word(2)));
                self.frame(0, 0x01);
                for _ in 0..3 {
                    self.out.extend([0xEE; 64]); // erase progress
                }
                self.out.extend([0u8; 64]); // erase finished
            }
            0x04 => {
                let mut block = [0u8; 512];
                block[..64].copy_from_slice(&self.signature);
                self.reply(0x04, &block);
            }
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

fn setup(kind: DeviceKind, rom: usize, save: usize) -> (Rc<RefCell<Sim>>, Operator) {
    let mut signature = vec![0u8; 64];
    signature[..5].copy_from_slice(&[10, 0, 0x20, 1, 1]);
    let sim = Rc::new(RefCell::new(Sim {
        signature,
        rom: pattern(rom),
        save: pattern(save),
        ..Default::default()
    }));
    let port = Port(sim.clone(), Duration::from_secs(2));
    (sim.clone(), Operator::with_port(Box::new(port), kind))
}

#[test]
fn reads_stream_without_acks_and_leave_nothing_unread() {
    for kind in [DeviceKind::GbOperator, DeviceKind::SnOperator] {
        let (sim, mut device) = setup(kind, 2 * MB, 8192);
        let rom = device.read_rom(ChipType::Unknown, 2 * MB as u32, 8192, &|_| {}).unwrap();
        assert!(rom == sim.borrow().rom);
        assert!(sim.borrow().out.is_empty(), "ROM read left the DONE block unread");

        let save = device.read_save(ChipType::Unknown, 2 * MB as u32, 8192, &|_| {}).unwrap();
        assert!(save == sim.borrow().save);
        assert!(sim.borrow().out.is_empty(), "save read left the DONE block unread");

        device.read_header().unwrap();
        assert!(sim.borrow().out.is_empty(), "header read left the DONE block unread");

        assert_eq!(sim.borrow().strays, 0, "sent something other than commands");
        assert_eq!(sim.borrow().aborts, 0);
    }
}

#[test]
fn signature_read_survives_an_interrupted_transfer() {
    let (sim, mut device) = setup(DeviceKind::GbOperator, 0, 0);
    sim.borrow_mut().out.extend([0x55; 5000]);
    sim.borrow_mut().miss = 1;
    assert_eq!(device.read_cartridge_info().unwrap()[..], sim.borrow().signature[..]);
}

#[test]
fn signature_read_gives_up_after_one_retry() {
    let (sim, mut device) = setup(DeviceKind::GbOperator, 0, 0);
    sim.borrow_mut().miss = 10;
    assert!(matches!(device.read_cartridge_info(), Err(DeviceError::NoResponse)));
    // Two tries at asking the device what it is, then two at the signature.
    assert_eq!(sim.borrow().miss, 6);
}

#[test]
fn gba_read_cancels_at_the_end_of_the_rom() {
    let (sim, mut device) = setup(DeviceKind::GbOperator, 4 * MB, 32 * 1024);
    let rom = device.read_rom(ChipType::Unknown, 32 * MB as u32, 0, &|_| {}).unwrap();
    assert_eq!(rom.len(), 4 * MB);
    assert!(rom == sim.borrow().rom);
    assert_eq!(sim.borrow().aborts, 1);

    // The save must not pick up leftover ROM data.
    let save = device.read_save(ChipType::Sram, 4 * MB as u32, 32 * 1024, &|_| {}).unwrap();
    assert!(save == sim.borrow().save);
}

#[test]
fn snes_read_never_stops_early() {
    let (sim, mut device) = setup(DeviceKind::SnOperator, MB, 0);
    let rom = device.read_rom(ChipType::Unknown, 2 * MB as u32, 0, &|_| {}).unwrap();
    assert_eq!(rom.len(), 2 * MB);
    assert_eq!(sim.borrow().aborts, 0);
}

#[test]
fn save_write_waits_for_confirmation() {
    for kind in [DeviceKind::GbOperator, DeviceKind::SnOperator] {
        let (sim, mut device) = setup(kind, 0, 0);
        let data = pattern(8192);
        device.write_save(ChipType::Sram, MB as u32, &data, &|_| {}).unwrap();
        assert!(sim.borrow().save == data);
        assert!(sim.borrow().out.is_empty());
        assert_eq!(sim.borrow().commands, [0x03], "a write must be sent exactly once");
    }
}

#[test]
fn unconfirmed_save_write_is_an_error() {
    let (sim, mut device) = setup(DeviceKind::GbOperator, 0, 0);
    sim.borrow_mut().withhold_done = true;
    let err = device.write_save(ChipType::Sram, MB as u32, &pattern(8192), &|_| {}).unwrap_err();
    assert!(err.to_string().contains("didn't confirm"), "{err}");
}

#[test]
fn rom_write_is_read_back_and_checked() {
    // An odd size, as homebrew can have: the check reads a whole power of two.
    let data = pattern(40_000);
    let write = |device: &mut Operator| device.write_rom(&data, 0, &|_| {}, &|_| {});

    let (sim, mut device) = setup(DeviceKind::GbOperator, 0, 0);
    write(&mut device).unwrap();
    assert!(sim.borrow().rom == data);
    assert_eq!(sim.borrow().commands.iter().filter(|&&c| c == 0x01).count(), 1);

    // One bad read isn't a bad write.
    let (sim, mut device) = setup(DeviceKind::GbOperator, 0, 0);
    sim.borrow_mut().bad_reads = 1;
    write(&mut device).unwrap();

    // A byte that didn't take is.
    let (sim, mut device) = setup(DeviceKind::GbOperator, 0, 0);
    sim.borrow_mut().dead_byte = Some(0x1234);
    let err = write(&mut device).unwrap_err();
    assert!(matches!(err, DeviceError::Verify(_)));
    assert!(err.to_string().contains("1 of 40000 bytes differ, the first at 0x1234"), "{err}");
}

#[test]
fn save_write_is_read_back_and_checked() {
    let data = pattern(8192);
    let check = |bad_reads, dead_byte| {
        let (sim, mut device) = setup(DeviceKind::GbOperator, 0, 0);
        sim.borrow_mut().dead_byte = dead_byte;
        device.write_save(ChipType::Sram, MB as u32, &data, &|_| {}).unwrap();
        sim.borrow_mut().bad_reads = bad_reads;
        check_save(&mut device, ChipType::Sram, MB as u32, 8192, &data, false)
    };
    check(0, None).unwrap();
    check(1, None).expect("one bad read isn't a bad write");
    assert!(matches!(check(2, None), Err(DeviceError::Verify(_))));
    let err = check(0, Some(7)).unwrap_err().to_string();
    assert!(err.contains("1 of 8192 bytes differ, the first at 0x7)"), "{err}");
}

#[test]
fn sn_operator_refuses_gb_only_operations() {
    let (sim, mut device) = setup(DeviceKind::SnOperator, 0, 0);
    let unsupported = |e| matches!(e, DeviceError::Unsupported(_));
    assert!(unsupported(device.write_rom(&[0; 64], 0, &|_| {}, &|_| {}).unwrap_err()));
    assert!(unsupported(device.detect_flashcart().unwrap_err()));
    assert!(unsupported(device.read_rtc(0, 0).unwrap_err()));
    assert!(unsupported(device.write_rtc(0, 0, &[0; 40]).unwrap_err()));
    assert!(sim.borrow().commands.is_empty(), "nothing may reach the device");
}

#[test]
fn only_known_operators_are_claimed() {
    assert_eq!(operator_kind(0x16D0, 0x123D), Some(DeviceKind::GbOperator));
    assert_eq!(operator_kind(0x16D0, 0x123E), Some(DeviceKind::SnOperator));
    assert_eq!(operator_kind(0x16D0, 0x134D), None, "reserved for another Operator");
    assert_eq!(operator_kind(0x1D50, 0x123D), None, "firmware before 9");
    assert_eq!(operator_kind(0x1A86, 0x7523), None, "GBxCart's serial chip");
}
