//! Read-back checks after writing to a cartridge.

use crate::device::{CartridgeDevice, ChipType, DeviceError};

/// GBA EEPROM is always read as 8 KB. A 512-byte chip repeats its contents, so the
/// data written still comes back at the start.
const EEPROM_READ: u32 = 8 * 1024;
/// MBC2's built-in RAM: 512 half-bytes. The upper half of each byte isn't stored.
const MBC2_RAM: usize = 512;

/// Read a write back and compare it, looking only at the bits set in `mask`. A loose
/// contact can spoil a read as easily as a write, so a failed check gets a second read
/// before it counts.
pub fn check_written(
    written: &[u8],
    mask: u8,
    mut read: impl FnMut() -> Result<Vec<u8>, DeviceError>,
) -> Result<(), DeviceError> {
    let mut check = || {
        let found = read().map_err(|e| {
            DeviceError::Verify(format!("Couldn't read the cartridge back to check the write ({e})"))
        })?;
        compare(written, &found, mask)
    };
    check().or_else(|_| check())
}

fn compare(written: &[u8], found: &[u8], mask: u8) -> Result<(), DeviceError> {
    if found.len() < written.len() {
        return Err(DeviceError::Verify(format!(
            "Couldn't check the write: only {} of {} bytes read back",
            found.len(),
            written.len()
        )));
    }
    let mut differences =
        written.iter().zip(found).enumerate().filter(|(_, (w, f))| (*w ^ *f) & mask != 0);
    let Some((first, _)) = differences.next() else {
        return Ok(());
    };
    Err(DeviceError::Verify(format!(
        "The cartridge doesn't match what was written ({} of {} bytes differ, the first at \
         0x{first:X}). Clean the contacts, reseat the cartridge, and write it again",
        differences.count() + 1,
        written.len()
    )))
}

/// Whether `len` bytes of save data can be compared with the cartridge's save. A file
/// that doesn't fit the save can't be.
pub fn save_is_checkable(chip: ChipType, save_size: u32, len: usize) -> bool {
    len == save_size as usize || (chip == ChipType::Eeprom && len == 512)
}

/// Check a save that was just written. `save_size` is the cartridge's save size, and
/// `mbc2` is set for a Game Boy cart with an MBC2.
pub fn check_save(
    device: &mut dyn CartridgeDevice,
    chip: ChipType,
    rom_size: u32,
    save_size: u32,
    written: &[u8],
    mbc2: bool,
) -> Result<(), DeviceError> {
    let size = if chip == ChipType::Eeprom { EEPROM_READ } else { save_size };
    let (written, mask) = if mbc2 {
        (&written[..MBC2_RAM.min(written.len())], 0x0F)
    } else {
        (written, 0xFF)
    };
    check_written(written, mask, || device.read_save(chip, rom_size, size, &|_| {}))
}
