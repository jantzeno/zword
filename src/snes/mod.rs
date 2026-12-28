//! SNES cartridge inspection and 65C816 disassembly. ROM offsets exclude
//! the optional copier prefix. File offsets always include it.
use std::io::{self, Read, Seek, SeekFrom};

use anyhow::{Context, Result, ensure};
use serde::Serialize;

mod capture;
pub(crate) mod cpu;
mod discovery;
mod export;
mod facts;
mod graphics;
pub(crate) mod gsu;
pub(crate) mod hardware;
mod mapping;
pub mod nav;
pub mod review;
pub(crate) mod spc;
mod trace;
pub(crate) mod view;

pub use export::{export, export_at};

pub(crate) const FORMAT: &str = "snes";
const BANK: usize = 0x8000;
const MAX_ROM: usize = 128 * BANK;
#[cfg(test)]
const HEADER: std::ops::Range<usize> = 0x7fc0..0x8000;

#[derive(Debug, Serialize)]
pub struct Vector {
    pub name: &'static str,
    pub emulation: bool,
    pub address: u16,
}

#[derive(Debug, Serialize)]
pub struct Cartridge {
    #[serde(skip)]
    review: review::Review,
    #[serde(skip)]
    capture: capture::Capture,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spc: Option<spc::Registers>,
    pub title: String,
    pub mapper: &'static str,
    pub map_mode: u8,
    pub fast_rom: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mapping_warning: Option<&'static str>,
    pub cartridge_type: u8,
    pub region: u8,
    pub revision: u8,
    pub prefix_bytes: usize,
    pub rom_bytes: usize,
    pub declared_rom_bytes: usize,
    pub sram_size_code: u8,
    pub checksum: u16,
    pub complement: u16,
    pub reset: u16,
    pub vectors: Vec<Vector>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unsupported: Option<&'static str>,
}

#[derive(Serialize)]
pub struct Report {
    #[serde(flatten)]
    pub cartridge: Cartridge,
    pub computed_checksum: u16,
    pub checksum_valid: bool,
}

// Only nonstandard map bytes require payload validation during probing.
pub(crate) fn probe(file: &mut (impl Read + Seek), length: u64) -> io::Result<Option<Cartridge>> {
    if length > (MAX_ROM + 512) as u64 {
        return Ok(None);
    }
    if (0x10200..=0x1ffff).contains(&length) {
        let mut h = [0; 256];
        file.rewind()?;
        file.read_exact(&mut h)?;
        if let Some(cart) = spc::header(&h) {
            return Ok(Some(cart));
        }
    }
    let prefix = length as usize % BANK;
    let size = length as usize - prefix;
    if !matches!(prefix, 0 | 512) || size < BANK {
        return Ok(None);
    }
    let mut found = None;
    for (end, mapper) in [(BANK, "lorom"), (2 * BANK, "hirom")] {
        if size < end {
            continue;
        }
        let mut h = [0; 64];
        file.seek(SeekFrom::Start((prefix + end - h.len()) as u64))?;
        file.read_exact(&mut h)?;
        let word = |i: usize| u16::from_le_bytes([h[i], h[i + 1]]);
        let mode = h[21];
        let reset = word(60);
        if !matches!(
            (end == BANK, mode & !0x10),
            (true, 0x20 | 0x22 | 0x23 | 0x43) | (false, 0x21)
        ) || !(5..=12).contains(&h[23])
            || !size.is_multiple_of(end)
            || reset < 0x8000
            || reset == 0xffff
            || word(28) != !word(30)
        {
            continue;
        }
        if mode & !0x10 == 0x43 {
            // Some older LoROMs put an ASCII byte here. Require the entire
            // payload to corroborate this exceptional header.
            if mode != 0x53 || h[22] != 0 || size != (1024usize << h[23]) || reset >= 0xffc0 {
                continue;
            }
            file.seek(SeekFrom::Start(prefix as u64))?;
            let mut buf = [0u8; 8192];
            let mut sum = 0u16;
            for _ in 0..size / buf.len() {
                file.read_exact(&mut buf)?;
                sum = buf.iter().fold(sum, |s, b| s.wrapping_add(u16::from(*b)));
            }
            if sum != word(30) {
                continue;
            }
        }
        if found.is_some() {
            return Ok(None);
        }
        let unsupported = match (mapper, mode, h[22]) {
            ("hirom", 0x21 | 0x31, 0..=2) => None,
            ("lorom", 0x23, 0x34 | 0x35) => None,
            ("lorom", 0x20 | 0x30, 0x13..=0x15 | 0x1a) if size <= 0x200000 => None,
            (_, _, 0x13..=0x15 | 0x1a) => Some("Super FX disassembly is unsupported"),
            (_, 0x20 | 0x30 | 0x53, 0..=2) => None,
            _ => Some("unsupported SNES mapper or enhancement chip"),
        };
        let vectors = [
            (36, "cop"),
            (38, "brk"),
            (40, "abort"),
            (42, "nmi"),
            (46, "irq"),
            (52, "cop"),
            (56, "abort"),
            (58, "nmi"),
            (60, "reset"),
            (62, "irq_brk"),
        ]
        .into_iter()
        .map(|(i, name)| Vector {
            name,
            emulation: i >= 48,
            address: word(i),
        })
        .collect();
        found = Some(Cartridge {
            capture:Default::default(),
            spc:None,
            review:Default::default(),
            title: h[..21]
                .iter()
                .map(|&b| {
                    if (32..127).contains(&b) {
                        b as char
                    } else {
                        '?'
                    }
                })
                .collect::<String>()
                .trim_end()
                .into(),
            mapper:if mode==0x23 && unsupported.is_none(){"sa1"}else{mapper},
            map_mode: mode,
            fast_rom: mode!=0x53 && mode & 0x10 != 0,
            mapping_warning:(mode==0x53).then_some("Nonstandard map byte $53. LoROM inferred from header, declared size and payload checksum."),
            cartridge_type: h[22],
            region: h[25],
            revision: h[27],
            prefix_bytes: prefix,
            rom_bytes: size,
            declared_rom_bytes: 1024 << h[23],
            sram_size_code: h[24],
            checksum: word(30),
            complement: word(28),
            reset,
            vectors,
            unsupported,
        });
    }
    Ok(found)
}

pub(crate) fn read(file: &mut (impl Read + Seek), length: u64) -> Result<(Report, Vec<u8>)> {
    let cartridge = probe(file, length)?.context("no unambiguous SNES cartridge header")?;
    file.rewind()?;
    let mut bytes = vec![0; length as usize];
    file.read_exact(&mut bytes)?;
    ensure!(file.read(&mut [0])? == 0, "cartridge length changed");
    if cartridge.spc.is_some() {
        return Ok((
            Report {
                cartridge,
                computed_checksum: 0,
                checksum_valid: false,
            },
            bytes,
        ));
    }
    let rom = &bytes[cartridge.prefix_bytes..];
    let mut computed_checksum = 0u16;
    let bank_size = cartridge.bank_size();
    for bank in 0..(rom.len() / bank_size).next_power_of_two() {
        let start = cartridge.bank_offset(bank);
        for &b in &rom[start..start + bank_size] {
            computed_checksum = computed_checksum.wrapping_add(u16::from(b));
        }
    }
    let checksum_valid = computed_checksum == cartridge.checksum;
    Ok((
        Report {
            cartridge,
            computed_checksum,
            checksum_valid,
        },
        bytes,
    ))
}

#[cfg(test)]
mod tests;
