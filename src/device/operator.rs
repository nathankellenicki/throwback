//! GB Operator and SN Operator backend.
//!
//! Both devices speak the same streaming protocol over a USB serial port: the host
//! sends a 64-byte command, the device answers with a READY block, the payload
//! streams with no acknowledgements, and a DONE block ends the transfer.

pub mod extended;

use std::io::{Read, Write};
use std::time::Duration;

use crate::verify::check_written;

use self::extended::{DeviceInfo, Memory, Status};
use super::{
    build_command, is_open_bus, CartridgeDevice, ChipType, DeviceError, DeviceKind, PACKET_SIZE,
};

const TIMEOUT: Duration = Duration::from_secs(2);
/// How long a save write may take to finish. Flash saves are erased first.
const SAVE_WRITE_TIMEOUT: Duration = Duration::from_secs(120);
/// Silence that means a cancelled transfer has ended.
const CANCEL_IDLE: Duration = Duration::from_millis(250);

/// READY and DONE each arrive as a frame padded with zeros to this size.
const BLOCK_SIZE: usize = 512;
const FRAME_READY: u8 = 0x00;
const FRAME_DONE: u8 = 0x01;

// Command bytes
const CMD_READ_GAME: u8 = 0x00;
const CMD_WRITE_GAME: u8 = 0x01;
const CMD_READ_SAVE: u8 = 0x02;
const CMD_WRITE_SAVE: u8 = 0x03;
const CMD_READ_SIGNATURE: u8 = 0x04;
const CMD_READ_RTC: u8 = 0x09;
const CMD_WRITE_RTC: u8 = 0x10;
const CMD_DETECT_FLASHCART: u8 = 0x15;

/// MBC3 RTC payload: 5 registers (sec/min/hour/day-low/day-ctrl), current + latched,
/// each as a u32 little-endian (the standard emulator .rtc layout). 10 × 4 = 40 bytes.
const RTC_PAYLOAD_LEN: usize = 40;

/// Bytes to read to cover a cartridge's internal header without a full dump.
/// GB header lives in bank 0 (title at 0x0134); SNES header sits near the end of
/// the first/second bank (LoROM 0x7FC0, HiROM 0xFFC0).
const GB_HEADER_READ: u32 = 0x4000; // one 16 KB bank
const SNES_HEADER_READ: u32 = 0x10000; // 64 KB — covers LoROM and HiROM

/// Smallest Game Boy ROM.
const MIN_ROM: u32 = 32 * 1024;

/// Where a GB Operator read first looks for the end of a GBA cartridge.
const OPEN_BUS_FROM: u32 = 1024 * 1024;
/// How much of a block has to look like open bus.
const OPEN_BUS_SAMPLE: usize = 256;

/// The serial port as this backend uses it. Implemented by the real port, and by a
/// simulated Operator in tests.
pub trait OperatorPort: Read + Write {
    fn timeout(&self) -> Duration;
    fn set_timeout(&mut self, timeout: Duration) -> Result<(), DeviceError>;
}

struct SerialPort(Box<dyn serialport::SerialPort>);

impl Read for SerialPort {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(buf)
    }
}

impl Write for SerialPort {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

impl OperatorPort for SerialPort {
    fn timeout(&self) -> Duration {
        self.0.timeout()
    }

    fn set_timeout(&mut self, timeout: Duration) -> Result<(), DeviceError> {
        Ok(self.0.set_timeout(timeout)?)
    }
}

/// Command framing shared by every operation.
struct Link {
    port: Box<dyn OperatorPort>,
    /// ID for the next extended command: 1 to 255, then round again.
    next_id: u8,
}

impl Link {
    fn send(&mut self, packet: &[u8; PACKET_SIZE]) -> Result<(), DeviceError> {
        self.port.write_all(packet)?;
        Ok(())
    }

    fn drain(&mut self, n: usize) -> Result<(), DeviceError> {
        let mut buf = vec![0u8; n];
        self.port.read_exact(&mut buf)?;
        Ok(())
    }

    /// Discard input until the device has been silent for `idle`.
    fn drain_until_idle(&mut self, idle: Duration) {
        let saved = self.port.timeout();
        let _ = self.port.set_timeout(idle);
        let mut tmp = [0u8; 4096];
        while matches!(self.port.read(&mut tmp), Ok(n) if n > 0) {}
        let _ = self.port.set_timeout(saved);
    }

    /// Quickly discard stale bytes left by an earlier or interrupted operation.
    fn flush_input(&mut self) {
        self.drain_until_idle(Duration::from_millis(20));
    }

    /// Read until timeout, return all bytes received.
    fn read_until_timeout(&mut self) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        while let Ok(n) = self.port.read(&mut tmp) {
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        buf
    }

    /// Read one 512-byte block and check that it is the expected frame for `command`.
    fn expect_frame(&mut self, kind: u8, command: u8) -> Result<(), DeviceError> {
        let mut block = [0u8; BLOCK_SIZE];
        self.port.read_exact(&mut block)?;
        if block[..5] != [0xC0, 0xDE, kind, command, !command] {
            return Err(DeviceError::Protocol(format!(
                "unexpected reply to command 0x{command:02X}"
            )));
        }
        Ok(())
    }

    /// Send a command and wait for the device to report READY. The payload follows.
    fn begin(
        &mut self,
        command: u8,
        chip: ChipType,
        rom_size: u32,
        save_size: u32,
    ) -> Result<(), DeviceError> {
        self.flush_input();
        self.send(&build_command(command, chip, rom_size, save_size))?;
        self.expect_frame(FRAME_READY, command)
    }

    /// Cancel the transfer in progress: `EPIABORT`, its complement, then zeros. The
    /// device stops and sends DONE. Anything already on its way is discarded.
    fn cancel(&mut self) -> Result<(), DeviceError> {
        let mut packet = [0u8; PACKET_SIZE];
        for (i, b) in b"EPIABORT".iter().enumerate() {
            packet[i] = *b;
            packet[i + 8] = !*b;
        }
        self.send(&packet)?;
        self.drain_until_idle(CANCEL_IDLE);
        Ok(())
    }

    /// Stream `size` bytes from the device. With `stop_at_open_bus`, the read is
    /// cancelled at the first power-of-two boundary (1 MB or more) where the
    /// cartridge has no more data: GBA carts don't report their ROM size.
    #[allow(clippy::too_many_arguments)]
    fn stream_read(
        &mut self,
        command: u8,
        chip: ChipType,
        rom_size: u32,
        save_size: u32,
        size: u32,
        stop_at_open_bus: bool,
        progress: &dyn Fn(u32),
    ) -> Result<Vec<u8>, DeviceError> {
        self.begin(command, chip, rom_size, save_size)?;

        let target = size as usize;
        let mut data = Vec::with_capacity(target);
        let mut buf = [0u8; 4096];
        while data.len() < target {
            let want = (target - data.len()).min(buf.len());
            self.port.read_exact(&mut buf[..want])?;

            let len = data.len();
            if stop_at_open_bus
                && len >= OPEN_BUS_FROM as usize
                && len.is_power_of_two()
                && is_open_bus(&buf[..want.min(OPEN_BUS_SAMPLE)])
            {
                self.cancel()?;
                return Ok(data);
            }

            data.extend_from_slice(&buf[..want]);
            progress(data.len() as u32);
        }

        // Consume the DONE block. Left unread, it makes the device miss the next
        // command, even one from a new process. The payload is already complete, so
        // a missing DONE isn't an error.
        let _ = self.drain(BLOCK_SIZE);
        Ok(data)
    }

    /// Read the cartridge signature. Every command starts here, so this is also where
    /// the device recovers from a transfer that was cut off (Ctrl-C during a dump):
    /// it misses the first command after that, so cancel and ask once more.
    fn read_signature(&mut self) -> Result<[u8; 64], DeviceError> {
        match self.try_read_signature() {
            Err(DeviceError::NoResponse) => {
                self.cancel()?;
                self.try_read_signature()
            }
            result => result,
        }
    }

    /// Send ReadSignature and return the first real (non-framing, non-padding) data packet.
    fn try_read_signature(&mut self) -> Result<[u8; 64], DeviceError> {
        self.flush_input();
        self.send(&build_command(CMD_READ_SIGNATURE, ChipType::Unknown, 0, 0))?;

        let buf = self.read_until_timeout();
        for chunk in buf.chunks_exact(PACKET_SIZE) {
            if chunk[0] == 0xC0 && chunk[1] == 0xDE {
                continue;
            }
            if chunk.iter().all(|&b| b == 0 || b == 0xAA) {
                continue;
            }
            let mut data = [0u8; PACKET_SIZE];
            data.copy_from_slice(chunk);
            return Ok(data);
        }

        Err(DeviceError::NoResponse)
    }

    /// Write a save, then wait for the device to confirm that it finished.
    fn write_save(
        &mut self,
        chip: ChipType,
        rom_size: u32,
        data: &[u8],
        progress: &dyn Fn(u32),
    ) -> Result<(), DeviceError> {
        self.begin(CMD_WRITE_SAVE, chip, rom_size, data.len() as u32)?;

        let saved = self.port.timeout();
        self.port.set_timeout(SAVE_WRITE_TIMEOUT)?;
        for (i, chunk) in data.chunks(PACKET_SIZE).enumerate() {
            let mut buf = [0u8; PACKET_SIZE];
            buf[..chunk.len()].copy_from_slice(chunk);
            self.port.write_all(&buf)?;
            progress((i * PACKET_SIZE + chunk.len()) as u32);
        }
        self.port.flush()?;

        self.expect_frame(FRAME_DONE, CMD_WRITE_SAVE).map_err(|e| {
            DeviceError::Protocol(format!(
                "the device didn't confirm the save write ({e}). Read the save back to check it"
            ))
        })?;
        self.port.set_timeout(saved)
    }

    /// Probe the cart for flashcart detection (GB Operator). READ-ONLY — sends
    /// DetectFlashcart (0x15) and returns the FlashcartDetectionResult packet. No
    /// erase/write. Framing: READY `C0 DE 00 15`, 512-byte lead-in, result packet,
    /// DONE `C0 DE 01 15`, trailer. Verified: a flashcart returns flash-chip
    /// descriptors, a retail cart returns `0x20` + zeros.
    fn detect_flashcart_result(&mut self) -> Result<[u8; 64], DeviceError> {
        self.flush_input();
        let packet = build_command(CMD_DETECT_FLASHCART, ChipType::Unknown, 0, 0);
        self.send(&packet)?;
        self.port.set_timeout(TIMEOUT)?;

        // Skip the READY frame + lead-in zeros; the first non-framing, non-zero
        // 64-byte packet is the result. Bounded so we never spin.
        for _ in 0..32 {
            let mut buf = [0u8; 64];
            self.port.read_exact(&mut buf)?;
            let is_frame = buf[0] == 0xC0 && buf[1] == 0xDE;
            if is_frame && buf[2] == 0x01 {
                break; // DONE frame before any result
            }
            if !is_frame && buf.iter().any(|&b| b != 0) {
                let _ = self.read_until_timeout(); // drain trailer
                return Ok(buf);
            }
        }
        let _ = self.read_until_timeout();
        Err(DeviceError::NoResponse)
    }

    /// Read the MBC3 RTC (GB Operator): a 40-byte payload of 10 × u32-LE (5 RTC
    /// registers, current + latched). Verified on a Pokemon Crystal cartridge.
    fn read_rtc(&mut self, rom_size: u32, save_size: u32) -> Result<Vec<u8>, DeviceError> {
        self.begin(CMD_READ_RTC, ChipType::Unknown, rom_size, save_size)?;

        let mut buf = [0u8; RTC_PAYLOAD_LEN];
        self.port.read_exact(&mut buf)?;

        let _ = self.read_until_timeout(); // padding + DONE frame + trailer
        Ok(buf.to_vec())
    }

    /// Write the MBC3 RTC (GB Operator), same payload as `read_rtc`. Verified
    /// (framing) on Pokemon Crystal. (A cart with a dead RTC battery won't persist
    /// the values, but the transfer completes.)
    fn write_rtc(&mut self, rom_size: u32, save_size: u32, data: &[u8]) -> Result<(), DeviceError> {
        self.begin(CMD_WRITE_RTC, ChipType::Unknown, rom_size, save_size)?;

        self.port.set_timeout(Duration::from_secs(5))?;
        self.port.write_all(data)?;
        self.port.flush()?;
        self.port.set_timeout(TIMEOUT)?;

        let _ = self.drain(BLOCK_SIZE); // DONE frame + trailer
        Ok(())
    }

    /// Write a ROM to a flashcart (GB Operator). Reconstructed to match Playback's
    /// byte-level transcript exactly (captured 2026-06-05 on a homebrew flashcart):
    ///
    /// 1. DetectFlashcart (required before WriteGame); drain its response.
    /// 2. WriteGame — the device then ERASES the flash itself, streaming 64-byte
    ///    `0xEE..` progress packets (~9 of them, ~500 ms apart) while the host only
    ///    LISTENS. (`save_size` is sent so the firmware can size the operation.)
    /// 3. CRITICAL TIMING: the instant erase ends (the first non-EE packet after the
    ///    EE run), the device expects the ROM data IMMEDIATELY — if the host dawdles
    ///    it times out and resets the USB (this was the long-standing bug). So we
    ///    stream the ROM the moment erase completes, blind, in 64-byte packets with
    ///    no reads/delays — exactly as Playback does (1024 back-to-back writes).
    fn write_game(
        &mut self,
        data: &[u8],
        save_size: u32,
        progress: &dyn Fn(u32),
        erase_progress: &dyn Fn(&str),
    ) -> Result<(), DeviceError> {
        let rom_size = data.len() as u32;
        self.flush_input();

        // Step 1: DetectFlashcart, then drain its READY/result/DONE response.
        erase_progress("Preparing cartridge...");
        let detect = build_command(CMD_DETECT_FLASHCART, ChipType::Unknown, 0, 0);
        self.send(&detect)?;
        self.port.set_timeout(Duration::from_millis(1500))?;
        let _ = self.read_until_timeout();

        // Step 2: WriteGame — device-driven erase, host listens for 0xEE packets.
        erase_progress("Erasing flash...");
        let packet = build_command(CMD_WRITE_GAME, ChipType::Unknown, rom_size, save_size);
        self.send(&packet)?;

        // Read 64-byte-aligned packets: skip the READY frame + lead-in zeros, count
        // the 0xEE erase-progress packets, and break the instant a non-EE packet
        // arrives after the erase run (the terminator) — then write WITHOUT delay.
        self.port.set_timeout(Duration::from_secs(5))?;
        let mut seen_erase = false;
        loop {
            let mut buf = [0u8; 64];
            self.port.read_exact(&mut buf)?;
            if buf[0] == 0xEE {
                seen_erase = true;
                erase_progress("Erasing...");
                continue;
            }
            if seen_erase {
                break; // first non-EE packet after the erase run = erase complete
            }
            // else: READY frame / lead-in zeros (before erase starts) — keep reading.
        }

        // Step 3: Stream the ROM immediately — blind 64-byte packets, no ACKs/reads.
        erase_progress("Writing...");
        self.port.set_timeout(TIMEOUT)?;
        for (i, chunk) in data.chunks(PACKET_SIZE).enumerate() {
            let mut buf = [0u8; PACKET_SIZE];
            buf[..chunk.len()].copy_from_slice(chunk);
            self.port.write_all(&buf)?;
            progress(((i + 1) * PACKET_SIZE).min(data.len()) as u32);
        }
        self.port.flush()?;

        let _ = self.drain(64); // best-effort: consume any trailing status packet
        Ok(())
    }
}

/// A GB Operator (GB/GBC/GBA) or SN Operator (SNES/Super Famicom).
pub struct Operator {
    link: Link,
    kind: DeviceKind,
    /// What the firmware said about itself, once asked. `Some(None)` on firmware
    /// from before the extended commands.
    firmware: Option<Option<DeviceInfo>>,
}

/// Whether an extended command was turned down in a way the original command may
/// not be: the firmware lacks it, or it didn't accept what was asked. Trouble with
/// the cartridge itself is reported as it is.
fn turned_down(error: &DeviceError) -> bool {
    matches!(
        error,
        DeviceError::Status(
            Status::UnknownCommand | Status::Unsupported | Status::BadArgument | Status::Other(_)
        )
    )
}

impl Operator {
    /// Open the first Operator found (used by hardware integration tests).
    pub fn open() -> Result<Self, DeviceError> {
        let (port_name, kind) = super::find_operator()?;
        Self::open_port(&port_name, kind)
    }

    pub(super) fn open_port(port_name: &str, kind: DeviceKind) -> Result<Self, DeviceError> {
        let mut port = serialport::new(port_name, 115200).timeout(TIMEOUT).open()?;
        // Assert DTR+RTS as the device init sequence requires.
        let _ = port.write_data_terminal_ready(true);
        let _ = port.write_request_to_send(true);
        Ok(Self::with_port(Box::new(SerialPort(port)), kind))
    }

    /// Drive an Operator over any port (used by the simulator tests).
    pub fn with_port(port: Box<dyn OperatorPort>, kind: DeviceKind) -> Self {
        Self { link: Link { port, next_id: 1 }, kind, firmware: None }
    }

    /// The extended commands, on firmware that has them.
    pub fn extended(&mut self) -> extended::Extended<'_> {
        extended::Extended { link: &mut self.link }
    }

    fn is_gb(&self) -> bool {
        self.kind == DeviceKind::GbOperator
    }

    /// Whether the firmware has extended command `opcode`. Asks the device what it
    /// is the first time. A device that can't say is treated as older firmware.
    fn has(&mut self, opcode: u8) -> bool {
        if self.firmware.is_none() {
            let info = self.extended().detect().ok().flatten();
            self.firmware = Some(info.filter(|info| info.protocol == extended::PROTOCOL));
        }
        matches!(&self.firmware, Some(Some(info)) if info.supports(opcode))
    }

    /// Read the ROM with the extended commands. With `stop_at_open_bus`, the read
    /// ends at the first power-of-two boundary (1 MB or more) where the cartridge
    /// has no more data: GBA carts don't always report their ROM size.
    fn read_rom_ranges(
        &mut self,
        memory: Memory,
        stop_at_open_bus: bool,
        progress: &dyn Fn(u32),
    ) -> Result<Vec<u8>, DeviceError> {
        let size = memory.rom_size;
        let mut data = Vec::with_capacity(size as usize);
        let mut end = if stop_at_open_bus { size.min(OPEN_BUS_FROM) } else { size };
        loop {
            let start = data.len() as u32;
            let part = self.extended().read_rom(memory, start, end - start, &|n| progress(start + n))?;
            data.extend_from_slice(&part);
            if end == size {
                return Ok(data);
            }

            let next = self.extended().read_rom(memory, end, BLOCK_SIZE as u32, &|_| {})?;
            if is_open_bus(&next[..OPEN_BUS_SAMPLE]) {
                return Ok(data);
            }
            end = (end * 2).min(size);
        }
    }
}

impl CartridgeDevice for Operator {
    // The reads below use the extended commands when the firmware has them, and the
    // original ones when it doesn't or when it turns the request down. Both are
    // given the same sizes.

    fn read_cartridge_info(&mut self) -> Result<[u8; 64], DeviceError> {
        if self.has(extended::CMD_CART_STATUS) {
            match self.extended().signature() {
                Err(e) if turned_down(&e) => {}
                result => return result,
            }
        }
        self.link.read_signature()
    }

    fn read_header(&mut self) -> Result<Vec<u8>, DeviceError> {
        let size = if self.is_gb() { GB_HEADER_READ } else { SNES_HEADER_READ };
        if self.has(extended::CMD_ROM_READ) {
            let memory = Memory::new(ChipType::Unknown, size, 0);
            match self.extended().read_rom(memory, 0, size, &|_| {}) {
                Err(e) if turned_down(&e) => {}
                result => return result,
            }
        }
        self.link.stream_read(CMD_READ_GAME, ChipType::Unknown, size, 0, size, false, &|_| {})
    }

    fn read_rom(&mut self, chip: ChipType, rom_size: u32, save_size: u32, progress: &dyn Fn(u32)) -> Result<Vec<u8>, DeviceError> {
        let gb = self.is_gb();
        if self.has(extended::CMD_ROM_READ) {
            match self.read_rom_ranges(Memory::new(chip, rom_size, save_size), gb, progress) {
                Err(e) if turned_down(&e) => {}
                result => return result,
            }
        }
        self.link.stream_read(CMD_READ_GAME, chip, rom_size, save_size, rom_size, gb, progress)
    }

    fn read_save(&mut self, chip: ChipType, rom_size: u32, save_size: u32, progress: &dyn Fn(u32)) -> Result<Vec<u8>, DeviceError> {
        if self.has(extended::CMD_SAVE_READ) {
            match self.extended().read_save(Memory::new(chip, rom_size, save_size), progress) {
                Err(e) if turned_down(&e) => {}
                result => return result,
            }
        }
        // rom_size is sent so the firmware can map the cart's save memory.
        self.link.stream_read(CMD_READ_SAVE, chip, rom_size, save_size, save_size, false, progress)
    }

    fn write_save(&mut self, chip: ChipType, rom_size: u32, data: &[u8], progress: &dyn Fn(u32)) -> Result<(), DeviceError> {
        self.link.write_save(chip, rom_size, data, progress)
    }

    fn write_rom(&mut self, data: &[u8], save_size: u32, progress: &dyn Fn(u32), erase_progress: &dyn Fn(&str)) -> Result<(), DeviceError> {
        // The flash sequence is only known to work on the GB Operator.
        if !self.is_gb() {
            return Err(DeviceError::Unsupported("Writing ROMs is not supported on the SN Operator"));
        }
        self.link.write_game(data, save_size, progress, erase_progress)?;

        erase_progress("Verifying...");
        // Reads are sized in powers of two, like the cartridges themselves.
        let size = (data.len() as u32).next_power_of_two().max(MIN_ROM);
        check_written(data, 0xFF, || {
            // The cartridge has a new header, so have the device read it first.
            self.link.read_signature()?;
            self.link.stream_read(CMD_READ_GAME, ChipType::Unknown, size, save_size, size, false, &|_| {})
        })
    }

    fn detect_flashcart(&mut self) -> Result<[u8; 64], DeviceError> {
        if !self.is_gb() {
            return Err(DeviceError::Unsupported("flashcart detection not supported on this device"));
        }
        self.link.detect_flashcart_result()
    }

    fn read_rtc(&mut self, rom_size: u32, save_size: u32) -> Result<Vec<u8>, DeviceError> {
        if !self.is_gb() {
            return Err(DeviceError::Unsupported("RTC is not supported on this device"));
        }
        self.link.read_rtc(rom_size, save_size)
    }

    fn write_rtc(&mut self, rom_size: u32, save_size: u32, data: &[u8]) -> Result<(), DeviceError> {
        if !self.is_gb() {
            return Err(DeviceError::Unsupported("RTC is not supported on this device"));
        }
        self.link.write_rtc(rom_size, save_size, data)
    }
}
