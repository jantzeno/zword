use super::{BANK, Cartridge};
use crate::image::{ImageInfo, Segment};

impl Cartridge {
    // Mirror the last, smaller ROM chip within the space left after the
    // larger ones. A 2.5 MiB game repeats its final 512 KiB four times.
    pub(super) fn bank_offset(&self, mut bank: usize) -> usize {
        let mut base = 0;
        let mut size = self.rom_bytes / BANK;
        while bank >= size {
            let bit = 1usize << bank.ilog2();
            bank -= bit;
            if size > bit {
                size -= bit;
                base += bit;
            }
        }
        (base + bank) * BANK
    }

    pub(super) fn offset(&self, pc: u32) -> Option<usize> {
        let bank = pc >> 16;
        if bank > 255 || matches!(bank, 0x7e | 0x7f) {
            return None;
        }
        let window = bank & 0x7f;
        if pc & 0x8000 == 0 && (window < 0x40 || window >= 0x70 && self.sram_size_code != 0) {
            return None;
        }
        Some(self.bank_offset(window as usize) + (pc as usize & 0x7fff))
    }

    pub(crate) fn image(&self) -> ImageInfo {
        let mut segments = Vec::new();
        for address in (0..0x1000000).step_by(BANK) {
            let Some(offset) = self.offset(address) else {
                continue;
            };
            segments.push(Segment {
                name: None,
                address: address.into(),
                memory_size: BANK as u64,
                file_offset: (self.prefix_bytes + offset) as u64,
                file_size: BANK as u64,
                readable: true,
                writable: false,
                executable: true,
            });
        }
        ImageInfo {
            format: super::FORMAT.into(),
            architecture: "65c816".into(),
            entry: Some(self.reset.into()),
            segments,
            cli_directory: None,
            encryption: None,
            architecture_variant: None,
            armv7_macho_entry: None,
        }
    }
}

// The last two physical banks of a 4 MiB image can only be reached in
// their high mirrors. Banks 7E and 7F are work RAM.
pub(super) fn canonical(offset: usize) -> u32 {
    let bank = (offset / BANK) as u32;
    let bank = if bank >= 0x7e { bank | 0x80 } else { bank };
    bank << 16 | 0x8000 | (offset as u32 & 0x7fff)
}
