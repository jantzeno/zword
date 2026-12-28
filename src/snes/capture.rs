//! Optional observations bound to one imported payload and selected view.
use super::Cartridge;
use crate::store;
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::path::Path;
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Capture {
    version: u8,
    binary_id: String,
    #[serde(default)]
    pub events: Vec<Event>,
    #[serde(default)]
    pub states: Vec<Sample>,
    #[serde(default)]
    pub streams: Vec<Stream>,
}
#[derive(Deserialize, Serialize, Debug)]
#[serde(deny_unknown_fields)]
pub(super) struct Event {
    pub processor: String,
    pub pc: Option<u32>,
    pub offset: usize,
    pub length: usize,
    pub access: String,
    pub space: String,
    pub target: usize,
    #[serde(skip_serializing)]
    bytes: Option<String>,
}
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Stream {
    pub offset: usize,
    pub pc: Option<u32>,
    pub length: Option<usize>,
    pub output_wram: Option<usize>,
    pub decoded_length: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Sample {
    pub pc: u32,
    pub opcode: u8,
    pub emulation: bool,
    pub status: u8,
    pub status_mask: Option<u8>,
    pub a: Option<u16>,
    pub x: Option<u16>,
    pub y: Option<u16>,
    pub s: Option<u16>,
    pub stack_bytes: Option<String>,
    pub dp: Option<u16>,
    pub db: Option<u8>,
    pub next_pc: Option<u32>,
}

impl Capture {
    pub fn len(&self) -> usize {
        self.events.len() + self.states.len() + self.streams.len()
    }
}
pub(super) fn load(
    root: &Path,
    view: &super::view::View,
    cart: &mut Cartridge,
    bytes: &[u8],
) -> Result<()> {
    let Some(id) = &view.capture else {
        return Ok(());
    };
    let path = store::open_snapshot_with_max_bytes(root, id, Some(8 * 1024 * 1024))?;
    let c: Capture = serde_json::from_reader(std::fs::File::open(path)?)?;
    ensure!(
        matches!(c.version, 1 | 2)
            && c.binary_id == view.rom
            && (1..=16384).contains(&c.len())
            && (c.version == 2 || c.states.is_empty() && c.streams.is_empty())
            && (cart.spc.is_none() || c.states.is_empty() && c.streams.is_empty()),
        "invalid SNES capture version, input or event count"
    );
    for e in &c.events {
        let max = match e.space.as_str() {
            "vram" | "aram" => 65536,
            "wram" => 131072,
            "oam" => 544,
            "cgram" => 512,
            "rom" => cart.rom_bytes,
            _ => anyhow::bail!("unknown capture space"),
        };
        let cpu = match e.processor.as_str() {
            "superfx" => cart.superfx(),
            "sa1" => cart.mapper == "sa1",
            "65c816" => cart.spc.is_none(),
            "spc700" => cart.spc.is_some(),
            _ => false,
        };
        ensure!(
            cpu && e
                .pc
                .is_none_or(|pc| pc <= if cart.spc.is_some() { 65535 } else { 0xffffff })
                && matches!(
                    e.access.as_str(),
                    "read" | "write" | "transfer" | "snapshot"
                )
                && (e.access != "snapshot" || e.bytes.is_some())
                && e.length > 0
                && e.length <= max
                && e.target <= max - e.length
                && e.length <= cart.rom_bytes
                && e.offset <= cart.rom_bytes - e.length,
            "invalid capture event or range"
        );
        if let Some(b) = &e.bytes {
            ensure!(
                b.len() == e.length * 2
                    && b.is_ascii()
                    && bytes[e.offset..e.offset + e.length]
                        .iter()
                        .enumerate()
                        .all(|(i, v)| u8::from_str_radix(&b[i * 2..i * 2 + 2], 16) == Ok(*v)),
                "capture bytes do not match source"
            );
        }
    }
    for s in &c.streams {
        ensure!(
            s.offset < bytes.len()
                && s.pc.is_none_or(|pc| pc <= 0xffffff)
                && s.length
                    .is_none_or(|n| n > 0 && n <= bytes.len() - s.offset)
                && s.output_wram.is_none_or(|a| a < 131072)
                && s.decoded_length.is_none_or(|n| n > 0
                    && n <= 4 * 1024 * 1024
                    && s.output_wram.is_none_or(|a| n <= 131072 - a)),
            "invalid stream range"
        );
    }
    cart.capture = c;
    Ok(())
}
