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
        0x223f => "BBF",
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
    pub hdma: bool,
    pub indirect: bool,
    pub indirect_bank: Option<u8>,
    pub destination: Option<usize>,
    pub format: Option<&'static str>,
    pub copied_from: Option<usize>,
    pub ports: [u8; 4],
    pub unit: u8,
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
            0x2101..=0x2103
            | 0x2105
            | 0x2107..=0x210c
            | 0x2115..=0x2117
            | 0x2121
            | 0x2200..=0x2208
            | 0x2224..=0x2225
            | 0x2230..=0x2239
            | 0x223f
            | 0x2258..=0x225b
            | 0x4300..=0x437f => {
                if let Some(b) = byte {
                    f.io.insert(reg, b);
                } else {
                    f.io.remove(&reg);
                }
            }
            0x2118 | 0x2119 | 0x2122 | 0x2104 => invalidate_port(f, reg),
            0x420b | 0x420c => {
                for ch in 0..8 {
                    if byte.is_some_and(|bits| bits & (1 << ch) == 0) {
                        continue;
                    }
                    let base = 0x4300 + 16 * ch;
                    if byte.is_some()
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
                        let hdma = reg == 0x420c;
                        let (ports, unit) = pattern(control & 7);
                        let (destination, format) =
                            destination(f, dst, control & 7, count.filter(|_| !hdma && !reverse));
                        let copied_from = count
                            .filter(|&n| n > 0 && control & 0x18 == 0)
                            .and_then(|n| f.copied(src, n));
                        transfers.insert(Transfer {
                            hdma,
                            indirect: hdma && control & 64 != 0,
                            indirect_bank: f.io.get(&(base + 7)).copied(),
                            destination,
                            format,
                            copied_from,
                            ports,
                            unit,
                            pc,
                            source: src,
                            port: dst,
                            mode: control & 7,
                            count: if hdma { None } else { count },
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
                                evidence: if hdma { "hdma_table" } else { "dma_source" },
                            });
                            for (index, off) in ports[..usize::from(unit)].iter().enumerate() {
                                if !hdma && count.is_some_and(|n| index >= n) {
                                    break;
                                }
                                let port = 0x2100 + u32::from((dst as u8).wrapping_add(*off));
                                edges.insert(Edge {
                                    source: pc,
                                    target: port,
                                    kind: "hardware",
                                    evidence: if hdma { "hdma_write" } else { "dma_write" },
                                });
                                invalidate_port(f, port as u16);
                            }
                        } else {
                            edges.insert(Edge {
                                source: pc,
                                target: dst,
                                kind: "hardware",
                                evidence: "dma_read",
                            });
                        }
                    }
                    if byte.is_none() || dma(f, base).is_none() {
                        f.io.retain(|r, _| *r >= 0x2200);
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

// B-bus register offsets in one transfer unit. Unused positions are zero.
fn pattern(mode: u8) -> ([u8; 4], u8) {
    match mode {
        0 => ([0; 4], 1),
        1 => ([0, 1, 0, 0], 2),
        2 | 6 => ([0; 4], 2),
        3 | 7 => ([0, 0, 1, 1], 4),
        4 => ([0, 1, 2, 3], 4),
        _ => ([0, 1, 0, 1], 4),
    }
}
fn invalidate_port(f: &mut Facts, port: u16) {
    match port {
        0x2118 | 0x2119 => {
            f.io.remove(&0x2116);
            f.io.remove(&0x2117);
        }
        0x2122 => {
            f.io.remove(&0x2121);
        }
        0x2104 => {
            f.io.remove(&0x2102);
            f.io.remove(&0x2103);
        }
        _ => {
            f.io.remove(&port);
        }
    }
}

fn destination(
    f: &Facts,
    port: u32,
    mode: u8,
    count: Option<usize>,
) -> (Option<usize>, Option<&'static str>) {
    let get = |r| f.io.get(&r).copied();
    if port == 0x2122 {
        return (get(0x2121).map(|a| 2 * usize::from(a)), None);
    }
    if port == 0x2104 {
        return (
            get(0x2102)
                .zip(get(0x2103))
                .map(|(a, b)| 2 * usize::from(u16::from_le_bytes([a, b & 1]))),
            None,
        );
    }
    let (Some(v), Some(lo), Some(hi)) = (get(0x2115), get(0x2116), get(0x2117)) else {
        return (None, None);
    };
    if !matches!(port, 0x2118 | 0x2119) {
        return (None, None);
    }
    let a = usize::from(u16::from_le_bytes([lo, hi]));
    let addr = match v >> 2 & 3 {
        0 => a,
        n => {
            let bits = 7 + n;
            let mask = (1 << bits) - 1;
            (a & !mask) | ((a << 3) & mask) | ((a >> (bits - 3)) & 7)
        }
    };
    let start = ((addr * 2) & 65535) + (port as usize & 1);
    let mut kinds = BTreeSet::new();
    if port == 0x2118 && matches!(mode, 1 | 5) && v & 0x8f == 0x80 {
        if let Some(m) = get(0x2105) {
            let depth = [
                [2, 2, 2, 2],
                [4, 4, 2, 0],
                [4, 4, 0, 0],
                [8, 4, 0, 0],
                [8, 2, 0, 0],
                [4, 2, 0, 0],
                [4, 0, 0, 0],
                [0; 4],
            ];
            for (i, &bits) in depth[usize::from(m & 7)].iter().enumerate() {
                if bits == 0 {
                    continue;
                }
                if get(0x2107 + i as u16).is_some_and(|b| {
                    let base = usize::from(b & 0x7c) * 512;
                    let size = 2048 << (b & 3).count_ones();
                    base <= start && count.is_some_and(|n| start + n <= (base + size).min(65536))
                }) {
                    kinds.insert("tilemap");
                }
                if get(0x210b + i as u16 / 2)
                    .is_some_and(|b| usize::from((b >> (4 * (i % 2))) & 7) * 8192 == start)
                {
                    kinds.insert(match bits {
                        2 => "tiles2",
                        4 => "tiles4",
                        _ => "tiles8",
                    });
                }
            }
        }
        if get(0x2101).is_some_and(|b| usize::from(b & 3) * 16384 == start) {
            kinds.insert("tiles4");
        }
    }
    (
        Some(start),
        if kinds.len() == 1 {
            kinds.pop_first()
        } else {
            None
        },
    )
}

// The SA-1 DMA counter bounds a normal ROM read. Character conversion
// consumes pixels from BW-RAM or CPU registers, never a linear ROM span.
pub(super) fn sa1_access(
    cart: &super::Cartridge,
    f: &mut Facts,
    site: u32,
    op: Op,
    s: State,
) -> Option<super::discovery::Range> {
    let addr = f.address(op)?;
    if addr & 0x400000 != 0 {
        return None;
    }
    let reg = addr as u16;
    let byte = match op.name {
        "stx" | "sty" | "ldx" | "ldy" => s.x?,
        _ => s.m?,
    };
    let covers = |a| reg == a || !byte && reg.wrapping_add(1) == a;
    let get = |base| f.io.get(&base).copied();
    let long = |base: u16| {
        Some(u32::from_le_bytes([
            get(base)?,
            get(base + 1)?,
            get(base + 2)?,
            0,
        ]))
    };
    let (source, length, target, kind) = if matches!(op.name, "sta" | "stx" | "sty" | "stz") {
        let ctrl = get(0x2230)?;
        if ctrl & 0xa3 != 0x80 {
            return None;
        }
        let bw = ctrl & 4 != 0;
        if !covers(if bw { 0x2237 } else { 0x2236 }) {
            return None;
        }
        let n = usize::from(u16::from_le_bytes([get(0x2238)?, get(0x2239)?]));
        let dest = if bw {
            long(0x2235)?
        } else {
            u32::from(u16::from_le_bytes([get(0x2235)?, get(0x2236)?])) & 2047
        };
        (
            long(0x2232)?,
            n,
            Some(dest),
            if bw { "sa1_bwram" } else { "sa1_iram" },
        )
    } else if f.sa1 && (covers(0x230c) || covers(0x230d)) {
        let base = long(0x2259)?;
        if covers(0x230d) && get(0x2258).is_none_or(|v| v & 128 != 0) {
            f.io.remove(&0x2259);
        }
        (
            base + u32::from(reg == 0x230d),
            if byte || reg == 0x230d { 1 } else { 2 },
            None,
            "sa1_bitstream",
        )
    } else {
        return None;
    };
    let offset = super::discovery::mapped(cart, f, source, length)?;
    Some(super::discovery::Range {
        site,
        offset,
        length,
        width: 1,
        kind,
        target,
        sa1: f.sa1,
    })
}
