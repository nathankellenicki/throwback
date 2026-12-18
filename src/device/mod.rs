pub mod gbxcart;
pub mod operator;

use crc::{Crc, CRC_32_MPEG_2};
use thiserror::Error;

const PACKET_SIZE: usize = 64;

const CRC: Crc<u32> = Crc::<u32>::new(&CRC_32_MPEG_2);

/// USB vendor ID shared by the Operators (GB Operator firmware 9 and later).
const VID_OPERATOR: u16 = 0x16D0;
/// Vendor ID the GB Operator used before firmware 9. No longer supported.
const VID_OPERATOR_OLD: u16 = 0x1D50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ChipType {
    Unknown = 0,
    Eeprom = 1,
    Sram = 2,
    Flash = 3,
}

/// Which cartridge device we're talking to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceKind {
    /// GB Operator — GB/GBC/GBA cartridges.
    GbOperator,
    /// SN Operator — SNES/Super Famicom cartridges.
    SnOperator,
    /// insideGadgets GBxCart RW v1.4 — GB/GBC/GBA cartridges, host-driven bus.
    GbxCart,
}

#[derive(Debug, Error)]
pub enum DeviceError {
    #[error("No cartridge device found (GB/SN Operator or GBxCart RW)")]
    NotFound,
    #[error("Serial port error: {0}")]
    Serial(#[from] serialport::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("No response from device")]
    NoResponse,
    #[error("{0}")]
    Unsupported(&'static str),
    #[error("Protocol error: {0}")]
    Protocol(String),
    #[error("{0}")]
    NotFlashable(String),
    #[error("{0}")]
    Verify(String),
    /// An Operator carried out an extended command and reported a failure.
    #[error("{0}")]
    Status(operator::extended::Status),
}

/// Check if a chunk looks like GBA open bus (sequential u16 from 0).
pub fn is_open_bus(data: &[u8]) -> bool {
    if data.len() < 4 { return false; }
    for j in (0..data.len() - 1).step_by(2) {
        let expected = (j / 2) as u16;
        let actual = u16::from_le_bytes([data[j], data[j + 1]]);
        if actual != expected { return false; }
    }
    true
}

pub fn build_command(command: u8, chip: ChipType, rom_size: u32, save_size: u32) -> [u8; PACKET_SIZE] {
    let mut packet = [0u8; PACKET_SIZE];
    packet[0] = command;
    packet[1] = chip as u8;
    packet[2..6].copy_from_slice(&rom_size.to_le_bytes());
    packet[6..10].copy_from_slice(&save_size.to_le_bytes());

    let checksum = CRC.checksum(&packet[..60]);
    packet[60..64].copy_from_slice(&checksum.to_le_bytes());
    packet
}

/// Operations any Operator device exposes. Object-safe so the right implementation
/// can be selected at runtime by device kind (`Box<dyn CartridgeDevice>`).
pub trait CartridgeDevice {
    /// Read the 64-byte cartridge signature packet.
    fn read_cartridge_info(&mut self) -> Result<[u8; 64], DeviceError>;

    /// Read just enough of the ROM to cover the cartridge's internal header (full
    /// title etc.) without dumping the whole ROM. The byte count is device-specific.
    fn read_header(&mut self) -> Result<Vec<u8>, DeviceError>;

    fn read_rom(
        &mut self,
        chip: ChipType,
        rom_size: u32,
        save_size: u32,
        progress: &dyn Fn(u32),
    ) -> Result<Vec<u8>, DeviceError>;

    fn read_save(
        &mut self,
        chip: ChipType,
        rom_size: u32,
        save_size: u32,
        progress: &dyn Fn(u32),
    ) -> Result<Vec<u8>, DeviceError>;

    fn write_save(
        &mut self,
        chip: ChipType,
        rom_size: u32,
        data: &[u8],
        progress: &dyn Fn(u32),
    ) -> Result<(), DeviceError>;

    /// Flash a ROM, then read it back to check it.
    fn write_rom(
        &mut self,
        data: &[u8],
        save_size: u32,
        progress: &dyn Fn(u32),
        erase_progress: &dyn Fn(&str),
    ) -> Result<(), DeviceError>;

    /// Probe whether the inserted cart is a writeable flashcart (read-only, no
    /// erase). Returns the raw FlashcartDetectionResult packet; decode with
    /// `cartridge::flashcart_writeable`. Unsupported devices error.
    fn detect_flashcart(&mut self) -> Result<[u8; 64], DeviceError> {
        Err(DeviceError::Unsupported("flashcart detection not supported on this device"))
    }

    /// Read the MBC3 real-time clock (40-byte payload: 5 registers, current +
    /// latched). Only meaningful on GB carts with an RTC; unsupported devices error.
    fn read_rtc(&mut self, _rom_size: u32, _save_size: u32) -> Result<Vec<u8>, DeviceError> {
        Err(DeviceError::Unsupported("RTC is not supported on this device"))
    }

    /// Write the MBC3 real-time clock (40-byte payload, same layout as read_rtc).
    fn write_rtc(
        &mut self,
        _rom_size: u32,
        _save_size: u32,
        _data: &[u8],
    ) -> Result<(), DeviceError> {
        Err(DeviceError::Unsupported("RTC is not supported on this device"))
    }

    /// Whether the inserted cartridge is a Nintendo Power GB Memory (G-MMC1)
    /// cart. Only the GBxCart can drive it (the Operator has no raw-bus path).
    fn is_gb_memory(&mut self) -> Result<bool, DeviceError> {
        Ok(false)
    }

    /// Read a GB Memory cart: the full 1 MiB flash image and its 128-byte
    /// hidden map sector. Unsupported devices error.
    fn read_gb_memory(
        &mut self,
        _progress: &dyn Fn(u32),
    ) -> Result<(Vec<u8>, Vec<u8>), DeviceError> {
        Err(DeviceError::Unsupported("GB Memory is not supported on this device"))
    }

    /// Read only the GB Memory map sector (cheap; for cart-ID carry-over).
    fn read_gb_memory_map(&mut self) -> Result<Vec<u8>, DeviceError> {
        Err(DeviceError::Unsupported("GB Memory is not supported on this device"))
    }

    /// Write a full 1 MiB image + 128-byte map sector to a GB Memory cart
    /// (chip-erases first). Unsupported devices error.
    fn write_gb_memory(
        &mut self,
        _image: &[u8],
        _map: &[u8],
        _progress: &dyn Fn(u32),
        _erase_progress: &dyn Fn(&str),
    ) -> Result<(), DeviceError> {
        Err(DeviceError::Unsupported("GB Memory is not supported on this device"))
    }

    /// Read the 128 KiB shared SRAM of a GB Memory cart (every game's save
    /// region; split per game via the map sector). Unsupported devices error.
    fn read_gb_memory_sram(&mut self, _progress: &dyn Fn(u32)) -> Result<Vec<u8>, DeviceError> {
        Err(DeviceError::Unsupported("GB Memory is not supported on this device"))
    }

    /// Write the 128 KiB shared SRAM of a GB Memory cart. Unsupported devices
    /// error.
    fn write_gb_memory_sram(
        &mut self,
        _data: &[u8],
        _progress: &dyn Fn(u32),
    ) -> Result<(), DeviceError> {
        Err(DeviceError::Unsupported("GB Memory is not supported on this device"))
    }
}

/// CH340 USB-serial bridge IDs used by the GBxCart RW. These are generic
/// (every CH340 device shares them), so a match only makes a port a
/// *candidate* — it must pass the GBxCart handshake before being claimed.
const VID_CH340: u16 = 0x1A86;
const PID_CH340: u16 = 0x7523;

/// Identify a supported Operator by its USB IDs. Other product IDs under Epilogue's
/// vendor ID belong to devices for other systems, so they aren't guessed at.
pub fn operator_kind(vid: u16, pid: u16) -> Option<DeviceKind> {
    match (vid, pid) {
        (VID_OPERATOR, 0x123B..=0x123D) => Some(DeviceKind::GbOperator),
        (VID_OPERATOR, 0x123E) => Some(DeviceKind::SnOperator),
        _ => None,
    }
}

/// Enumerate candidate cartridge-device ports, Operators first (their VIDs are
/// unambiguous, so they win deterministically when several devices are
/// plugged in), then any CH340 ports as GBxCart candidates.
fn enumerate_candidates() -> Result<Vec<(String, DeviceKind)>, DeviceError> {
    let ports = serialport::available_ports()?;
    let mut candidates = Vec::new();
    for p in &ports {
        if let serialport::SerialPortType::UsbPort(usb) = &p.port_type
            && let Some(kind) = operator_kind(usb.vid, usb.pid) {
                candidates.push((p.port_name.clone(), kind));
            }
    }
    for p in &ports {
        if let serialport::SerialPortType::UsbPort(usb) = &p.port_type
            && usb.vid == VID_CH340 && usb.pid == PID_CH340 {
                candidates.push((p.port_name.clone(), DeviceKind::GbxCart));
            }
    }
    if candidates.is_empty() {
        // Say why a device that's plugged in can't be used. Both vendor IDs are
        // shared with unrelated products, so the product name has to match too.
        for p in &ports {
            if let serialport::SerialPortType::UsbPort(usb) = &p.port_type
                && usb.product.as_deref().is_some_and(|name| name.contains("Operator")) {
                    if usb.vid == VID_OPERATOR_OLD {
                        return Err(DeviceError::Unsupported(
                            "This GB Operator's firmware is too old. Update it with Playback, then try again",
                        ));
                    }
                    if usb.vid == VID_OPERATOR {
                        return Err(DeviceError::Unsupported("This Operator model is not supported"));
                    }
                }
        }
        return Err(DeviceError::NotFound);
    }
    Ok(candidates)
}

/// Find the first Operator serial port, returning its name and the device kind.
/// (Used by hardware integration tests that need an Operator specifically.)
fn find_operator() -> Result<(String, DeviceKind), DeviceError> {
    enumerate_candidates()?
        .into_iter()
        .find(|(_, kind)| *kind != DeviceKind::GbxCart)
        .ok_or(DeviceError::NotFound)
}

/// Open whichever cartridge device is connected, dispatching to the right
/// backend. Operators are claimed by USB ID; a CH340 port is
/// claimed only after the GBxCart handshake verifies it (a failing handshake
/// skips the port — it's some other CH340 device).
pub fn open() -> Result<Box<dyn CartridgeDevice>, DeviceError> {
    // A CH340 port that fails the handshake with an I/O timeout is just some
    // other CH340 device — that's a NotFound, not an error worth surfacing.
    // A Protocol failure (a real GBxCart with unsupported firmware) is.
    let mut informative_err: Option<DeviceError> = None;
    for (port_name, kind) in enumerate_candidates()? {
        match kind {
            DeviceKind::GbOperator | DeviceKind::SnOperator => {
                return Ok(Box::new(operator::Operator::open_port(&port_name, kind)?));
            }
            DeviceKind::GbxCart => match gbxcart::GbxCart::open_port(&port_name) {
                Ok(dev) => return Ok(Box::new(dev)),
                Err(e @ DeviceError::Protocol(_)) => informative_err = Some(e),
                Err(_) => {} // not a GBxCart — keep looking
            },
        }
    }
    Err(informative_err.unwrap_or(DeviceError::NotFound))
}
