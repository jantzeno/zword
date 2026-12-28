use super::{BANK, Cartridge};
use crate::image::{ImageInfo, Segment};

impl Cartridge {
    pub(crate) fn superfx(&self) -> bool {
        matches!(self.cartridge_type, 0x13..=0x15 | 0x1a) && self.unsupported.is_none()
    }
    pub(super) fn gsu_offset(&self, pc: u32) -> Option<usize> {
        if pc >= 0x600000 {
            return None;
        }
        let addr = if pc < 0x400000 { pc | 0x8000 } else { pc };
        self.offset(addr)
    }
    pub(crate) fn gsu_image(&self) -> ImageInfo {
        let mut info = self.image();
        info.architecture = "superfx".into();
        info.entry = None;
        info.segments.retain(|s| s.address < 0x600000);
        let mut low = Vec::new();
        for s in &info.segments {
            if s.address < 0x400000 {
                let mut alias = s.clone();
                alias.address -= BANK as u64;
                low.push(alias);
            }
        }
        info.segments.extend(low);
        info.segments.sort_by_key(|s| s.address);
        info
    }

    pub(super) fn bank_size(&self) -> usize {
        if self.mapper == "hirom" {
            2 * BANK
        } else {
            BANK
        }
    }
    pub(super) fn header(&self) -> std::ops::Range<usize> {
        if self.spc.is_some() {
            return 65536..65536;
        }
        let n = self.bank_size();
        n - 64..n
    }

    pub(super) fn canonical(&self, offset: usize) -> u32 {
        if self.mapper == "sa1" {
            return 0xc00000 | offset as u32;
        }
        if self.spc.is_some() {
            return offset as u32;
        }
        if self.mapper == "hirom" {
            0xc00000 | offset as u32
        } else {
            canonical(offset)
        }
    }

    // Mirror the last, smaller ROM chip within the space left after the
    // larger ones. A 2.5 MiB game repeats its final 512 KiB four times.
    pub(super) fn bank_offset(&self, mut bank: usize) -> usize {
        let mut base = 0;
        let mut size = self.rom_bytes / self.bank_size();
        while bank >= size {
            let bit = 1usize << bank.ilog2();
            bank -= bit;
            if size > bit {
                size -= bit;
                base += bit;
            }
        }
        (base + bank) * self.bank_size()
    }

    // Resolve SA-1 bank projections into the reset map for byte ownership.
    // An unknown selector has no file-backed mapping.
    pub(super) fn project(&self, pc: u32, mmc: Option<[Option<u8>; 4]>) -> u32 {
        let Some(regs) = mmc else { return pc };
        if self.mapper != "sa1" || pc >= 0x1000000 || self.offset(pc).is_none() {
            return pc;
        }
        let full = pc >= 0xc00000;
        let group = if full {
            pc >> 20 & 3
        } else {
            ((pc >> 21) & 1) | ((pc >> 22) & 2)
        };
        let Some(selector) = regs[group as usize] else {
            return 0x1000000;
        };
        if !full && selector & 128 == 0 {
            return pc;
        }
        let within = if full {
            pc & 0xfffff
        } else {
            ((pc >> 1) & 0xf8000) | (pc & 0x7fff)
        };
        let offset = (u32::from(selector & 7) << 20) | within;
        if offset > 0x3fffff {
            0x1000000
        } else {
            0xc00000 | offset
        }
    }

    pub(super) fn offset(&self, pc: u32) -> Option<usize> {
        if self.spc.is_some() {
            return (pc < 65536).then_some(pc as usize);
        }
        let bank = pc >> 16;
        if matches!(bank, 0x7e | 0x7f) {
            return self.review.copies.iter().find_map(|&(a, p, n)| {
                let i = pc.checked_sub(a)? as usize;
                (i < n).then_some(p + i)
            });
        }
        if bank > 255 {
            return None;
        }
        if self.mapper == "sa1" {
            let half = if bank >= 0xc0 {
                (pc as usize >> 15) & 127
            } else if bank & 0x40 == 0 && pc & 0x8000 != 0 {
                ((bank & 0x3f) | ((bank & 0x80) >> 1)) as usize
            } else {
                return None;
            };
            return Some(self.bank_offset(half) + (pc as usize & 0x7fff));
        }
        let window = bank & 0x7f;
        if self.superfx() && window >= 0x40 {
            if window >= 0x60 {
                return None;
            }
            let physical = ((window - 0x40) * 2 + ((pc >> 15) & 1)) as usize;
            return Some(self.bank_offset(physical) + (pc as usize & 0x7fff));
        }
        if self.mapper == "hirom" {
            if window < 0x40 && pc & 0x8000 == 0 {
                return None;
            }
            return Some(self.bank_offset((window & 0x3f) as usize) + (pc as usize & 0xffff));
        }
        if pc & 0x8000 == 0 && (window < 0x40 || window >= 0x70 && self.sram_size_code != 0) {
            return None;
        }
        Some(self.bank_offset(window as usize) + (pc as usize & 0x7fff))
    }

    pub(crate) fn image(&self) -> ImageInfo {
        let mut segments = Vec::new();
        for address in (0..0x1000000).step_by(BANK) {
            let full = self.spc.is_some() || self.mapper == "hirom" && address & 0x400000 != 0;
            if full && address & 0x8000 != 0 {
                continue;
            }
            let size = if full { 2 * BANK } else { BANK };
            let Some(offset) = self.offset(address) else {
                continue;
            };
            segments.push(Segment {
                name: None,
                address: address.into(),
                memory_size: size as u64,
                file_offset: (self.prefix_bytes + offset) as u64,
                file_size: size as u64,
                readable: true,
                writable: false,
                executable: true,
            });
        }
        ImageInfo {
            format: super::FORMAT.into(),
            architecture: if self.spc.is_some() {
                "spc700"
            } else {
                "65c816"
            }
            .into(),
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
