//! Memory-mapped IO. Only resolve a register when its bank is proven.
use super::{
    cpu::{Op, State},
    discovery::Edge,
    facts::Facts,
};
use std::collections::BTreeSet;

impl super::Cartridge {
    pub(super) fn register(&self, pc: u32) -> Option<String> {
        if self.spc.is_some() {
            return super::spc::register(pc).map(str::to_string);
        }
        if self.mapper != "sa1" && (0x2200..=0x23ff).contains(&(pc as u16)) {
            return None;
        }
        name(pc)
    }
}

pub(crate) fn name(pc: u32) -> Option<String> {
    if pc > 0xffffff || pc & 0x400000 != 0 {
        return None;
    }
    let a = pc as u16;
    let name = match a {
        0x2100..=0x213f => [
            "INIDISP", "OBSEL", "OAMADDL", "OAMADDH", "OAMDATA", "BGMODE", "MOSAIC", "BG1SC",
            "BG2SC", "BG3SC", "BG4SC", "BG12NBA", "BG34NBA", "BG1HOFS", "BG1VOFS", "BG2HOFS",
            "BG2VOFS", "BG3HOFS", "BG3VOFS", "BG4HOFS", "BG4VOFS", "VMAIN", "VMADDL", "VMADDH",
            "VMDATAL", "VMDATAH", "M7SEL", "M7A", "M7B", "M7C", "M7D", "M7X", "M7Y", "CGADD",
            "CGDATA", "W12SEL", "W34SEL", "WOBJSEL", "WH0", "WH1", "WH2", "WH3", "WBGLOG",
            "WOBJLOG", "TM", "TS", "TMW", "TSW", "CGWSEL", "CGADSUB", "COLDATA", "SETINI", "MPYL",
            "MPYM", "MPYH", "SLHV", "RDOAM", "RDVRAML", "RDVRAMH", "RDCGRAM", "OPHCT", "OPVCT",
            "STAT77", "STAT78",
        ][(a - 0x2100) as usize],
        0x2140..=0x217f => return Some(format!("APUIO{}", a & 3)),
        0x2180..=0x2183 => ["WMDATA", "WMADDL", "WMADDM", "WMADDH"][(a & 3) as usize],
        0x2200..=0x220f => [
            "CCNT", "SIE", "SIC", "CRVL", "CRVH", "CNVL", "CNVH", "CIVL", "CIVH", "SCNT", "CIE",
            "CIC", "SNVL", "SNVH", "SIVL", "SIVH",
        ][(a & 15) as usize],
        0x2230..=0x2239 => [
            "DCNT", "CDMA", "SDA_L", "SDA_M", "SDA_H", "DDA_L", "DDA_M", "DDA_H", "DTC_L", "DTC_H",
        ][(a & 15) as usize],
        0x2250..=0x2254 => ["MCNT", "MA_L", "MA_H", "MB_L", "MB_H"][(a & 15) as usize],
        0x2258..=0x225b => ["VBD", "VDA_L", "VDA_M", "VDA_H"][(a - 0x2258) as usize],
        0x2306..=0x230b => ["MR0", "MR1", "MR2", "MR3", "MR4", "OF"][(a - 0x2306) as usize],
        0x230c => "VDP_L",
        0x230d => "VDP_H",
        0x2220..=0x2225 => ["CXB", "DXB", "EXB", "FXB", "BMAPS", "BMAP"][(a & 15) as usize],
        0x2300 => "SFR",
        0x2301 => "CFR",
        0x4016 => "JOYSER0",
        0x4017 => "JOYSER1",
        0x4200..=0x420d => [
            "NMITIMEN", "WRIO", "WRMPYA", "WRMPYB", "WRDIVL", "WRDIVH", "WRDIVB", "HTIMEL",
            "HTIMEH", "VTIMEL", "VTIMEH", "MDMAEN", "HDMAEN", "MEMSEL",
        ][(a & 15) as usize],
        0x4210..=0x421f => [
            "RDNMI", "TIMEUP", "HVBJOY", "RDIO", "RDDIVL", "RDDIVH", "RDMPYL", "RDMPYH", "JOY1L",
            "JOY1H", "JOY2L", "JOY2H", "JOY3L", "JOY3H", "JOY4L", "JOY4H",
        ][(a & 15) as usize],
        0x4300..=0x437f => {
            return Some(format!(
                "{}{}",
                [
                    "DMAP", "BBAD", "A1TL", "A1TH", "A1B", "DASL", "DASH", "DASB", "A2AL", "A2AH",
                    "NTRL"
                ]
                .get((a & 15) as usize)?,
                (a >> 4) & 7
            ));
        }
        _ => return None,
    };
    Some(name.to_string())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
pub(super) struct Transfer {
    pub pc: u32,
    pub channel: u8,
    pub source: u32,
    pub port: u32,
    pub mode: u8,
    pub step: i8,
    pub reverse: bool,
    pub count: Option<usize>,
    pub sa1: bool,
}
pub(super) fn track(
    sa1: bool,
    transfers: &mut BTreeSet<Transfer>,
    edges: &mut BTreeSet<Edge>,
    pc: u32,
    f: &mut Facts,
    op: Op,
    state: State,
) {
    if op.target(pc).is_some() {
        return;
    }
    let (access, value, width) = match op.name {
        "sta" => ("write", f.a.number(), state.m),
        "stx" => ("write", f.x.number(), state.x),
        "sty" => ("write", f.y.number(), state.x),
        "stz" => ("write", Some(0), state.m),
        "asl" | "lsr" | "rol" | "ror" | "inc" | "dec" | "tsb" | "trb" => {
            ("read_write", None, state.m)
        }
        "ldx" | "ldy" | "cpx" | "cpy" => ("read", None, state.x),
        _ => ("read", None, state.m),
    };
    let Some(addr) = f.address(op) else {
        if access != "read" && !matches!(op.addr, super::cpu::Addr::Acc | super::cpu::Addr::Implied)
        {
            f.io.clear();
        }
        return;
    };
    if addr & 0x400000 != 0 {
        return;
    }
    for i in 0..=u32::from(width != Some(true)) {
        let reg = (addr + i) as u16;
        if width.is_none() && i == 1 {
            if sa1 && (0x2220..=0x2223).contains(&reg) {
                f.mmc.get_or_insert([Some(0), Some(1), Some(2), Some(3)])[(reg & 3) as usize] =
                    None;
            }
            f.io.remove(&reg);
            if matches!(reg, 0x420b | 0x420c) {
                f.io.clear();
            }
            continue;
        }
        if (!sa1 && (0x2200..=0x23ff).contains(&reg)) || name(reg.into()).is_none() {
            continue;
        }
        edges.insert(Edge {
            source: pc,
            target: reg.into(),
            kind: "hardware",
            evidence: access,
        });
        if access == "read" {
            continue;
        }
        let byte = value.map(|v| (v >> (8 * i)) as u8);
        match reg {
            0x2220..=0x2223 if !f.sa1 => {
                f.mmc.get_or_insert([Some(0), Some(1), Some(2), Some(3)])[(reg & 3) as usize] =
                    byte;
            }
            0x2200..=0x2208 | 0x4300..=0x437f => {
                if let Some(b) = byte {
                    f.io.insert(reg, b);
                } else {
                    f.io.remove(&reg);
                }
            }
            0x420b | 0x420c => {
                for ch in 0..8 {
                    if byte.is_some_and(|bits| bits & (1 << ch) == 0) {
                        continue;
                    }
                    let base = 0x4300 + 16 * ch;
                    if byte.is_some()
                        && reg == 0x420b
                        && let Some((src, dst)) = dma(f, base)
                    {
                        let control = f.io[&base];
                        let count =
                            f.io.get(&(base + 5))
                                .zip(f.io.get(&(base + 6)))
                                .map(|(&a, &b)| match u16::from_le_bytes([a, b]) {
                                    0 => 65536,
                                    n => usize::from(n),
                                });
                        let reverse = control & 128 != 0;
                        transfers.insert(Transfer {
                            pc,
                            source: src,
                            port: dst,
                            mode: control & 7,
                            count,
                            reverse,
                            sa1: f.sa1,
                            channel: ch as u8,
                            step: if control & 8 != 0 {
                                0
                            } else if control & 16 != 0 {
                                -1
                            } else {
                                1
                            },
                        });
                        if !reverse {
                            edges.insert(Edge {
                                source: pc,
                                target: src,
                                kind: "data",
                                evidence: "dma_source",
                            });
                            edges.insert(Edge {
                                source: pc,
                                target: dst,
                                kind: "hardware",
                                evidence: "dma_write",
                            });
                        } else {
                            edges.insert(Edge {
                                source: pc,
                                target: dst,
                                kind: "hardware",
                                evidence: "dma_read",
                            });
                        }
                    }
                    f.io.retain(|r, _| *r & 0xfff0 != base);
                }
            }
            _ => {}
        }
    }
}

// A DMA source is a reference to data, never proof of its type or extent.
fn dma(f: &Facts, base: u16) -> Option<(u32, u32)> {
    let reg = |i: u16| f.io.get(&(base + i)).copied();
    reg(0)?;
    Some((
        u32::from_le_bytes([reg(2)?, reg(3)?, reg(4)?, 0]),
        0x2100 + u32::from(reg(1)?),
    ))
}
