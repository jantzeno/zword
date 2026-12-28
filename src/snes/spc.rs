//! Standalone SPC sound snapshots. File offsets 0x100..0x10100 hold ARAM.
//! The sound CPU has its own address space and instruction boundaries.
use super::{
    Cartridge, Vector, cpu,
    discovery::{Cell, Discovery, Edge},
};
use anyhow::{Result, ensure};
use std::collections::{BTreeSet, VecDeque};

#[derive(Debug, serde::Serialize)]
pub struct Registers {
    pub a: u8,
    pub x: u8,
    pub y: u8,
    pub psw: u8,
    pub sp: u8,
}

pub(super) fn header(h: &[u8; 256]) -> Option<Cartridge> {
    if !h.starts_with(b"SNES-SPC700 Sound File Data v0.") || h[33..35] != [26, 26] {
        return None;
    }
    let reset = u16::from_le_bytes([h[37], h[38]]);
    Some(Cartridge {
        capture: Default::default(),
        review: Default::default(),
        spc: Some(Registers {
            a: h[39],
            x: h[40],
            y: h[41],
            psw: h[42],
            sp: h[43],
        }),
        title: String::new(),
        mapper: "spc700",
        map_mode: 0,
        fast_rom: false,
        mapping_warning: None,
        cartridge_type: 0,
        region: 0,
        revision: h[36],
        prefix_bytes: 256,
        rom_bytes: 65536,
        declared_rom_bytes: 65536,
        sram_size_code: 0,
        checksum: 0,
        complement: 0,
        reset,
        vectors: vec![Vector {
            name: "snapshot_pc",
            emulation: false,
            address: reset,
        }],
        unsupported: None,
    })
}

// d and s are successive direct operands, w is absolute, r is relative,
// b is a packed bit address. Two-operand stores encode the source first.
#[rustfmt::skip]
const OPS:[&str;256]=[
"nop","tcall 0","set1 d.0","bbs d.0,r","or a,d","or a,w","or a,(x)","or a,[d+x]","or a,#d","or s,d","or1 c,b","asl d","asl w","push psw","tset1 w","brk",
"bpl r","tcall 1","clr1 d.0","bbc d.0,r","or a,d+x","or a,w+x","or a,w+y","or a,[d]+y","or s,#d","or (x),(y)","decw d","asl d+x","asl a","dec x","cmp x,w","jmp [w+x]",
"clrp","tcall 2","set1 d.1","bbs d.1,r","and a,d","and a,w","and a,(x)","and a,[d+x]","and a,#d","and s,d","or1 c,/b","rol d","rol w","push a","cbne d,r","bra r",
"bmi r","tcall 3","clr1 d.1","bbc d.1,r","and a,d+x","and a,w+x","and a,w+y","and a,[d]+y","and s,#d","and (x),(y)","incw d","rol d+x","rol a","inc x","cmp x,d","call w",
"setp","tcall 4","set1 d.2","bbs d.2,r","eor a,d","eor a,w","eor a,(x)","eor a,[d+x]","eor a,#d","eor s,d","and1 c,b","lsr d","lsr w","push x","tclr1 w","pcall d",
"bvc r","tcall 5","clr1 d.2","bbc d.2,r","eor a,d+x","eor a,w+x","eor a,w+y","eor a,[d]+y","eor s,#d","eor (x),(y)","cmpw ya,d","lsr d+x","lsr a","mov x,a","cmp y,w","jmp w",
"clrc","tcall 6","set1 d.3","bbs d.3,r","cmp a,d","cmp a,w","cmp a,(x)","cmp a,[d+x]","cmp a,#d","cmp s,d","and1 c,/b","ror d","ror w","push y","dbnz d,r","ret",
"bvs r","tcall 7","clr1 d.3","bbc d.3,r","cmp a,d+x","cmp a,w+x","cmp a,w+y","cmp a,[d]+y","cmp s,#d","cmp (x),(y)","addw ya,d","ror d+x","ror a","mov a,x","cmp y,d","reti",
"setc","tcall 8","set1 d.4","bbs d.4,r","adc a,d","adc a,w","adc a,(x)","adc a,[d+x]","adc a,#d","adc s,d","eor1 c,b","dec d","dec w","mov y,#d","pop psw","mov s,#d",
"bcc r","tcall 9","clr1 d.4","bbc d.4,r","adc a,d+x","adc a,w+x","adc a,w+y","adc a,[d]+y","adc s,#d","adc (x),(y)","subw ya,d","dec d+x","dec a","mov x,sp","div ya,x","xcn a",
"ei","tcall 10","set1 d.5","bbs d.5,r","sbc a,d","sbc a,w","sbc a,(x)","sbc a,[d+x]","sbc a,#d","sbc s,d","mov1 c,b","inc d","inc w","cmp y,#d","pop a","mov (x)+,a",
"bcs r","tcall 11","clr1 d.5","bbc d.5,r","sbc a,d+x","sbc a,w+x","sbc a,w+y","sbc a,[d]+y","sbc s,#d","sbc (x),(y)","movw ya,d","inc d+x","inc a","mov sp,x","das a","mov a,(x)+",
"di","tcall 12","set1 d.6","bbs d.6,r","mov d,a","mov w,a","mov (x),a","mov [d+x],a","cmp x,#d","mov w,x","mov1 b,c","mov d,y","mov w,y","mov x,#d","pop x","mul ya",
"bne r","tcall 13","clr1 d.6","bbc d.6,r","mov d+x,a","mov w+x,a","mov w+y,a","mov [d]+y,a","mov d,x","mov d+y,x","movw d,ya","mov d+x,y","dec y","mov a,y","cbne d+x,r","daa a",
"clrv","tcall 14","set1 d.7","bbs d.7,r","mov a,d","mov a,w","mov a,(x)","mov a,[d+x]","mov a,#d","mov x,w","not1 b","mov y,d","mov y,w","notc","pop y","sleep",
"beq r","tcall 15","clr1 d.7","bbc d.7,r","mov a,d+x","mov a,w+x","mov a,w+y","mov a,[d]+y","mov x,d","mov x,d+y","mov s,d","mov y,d+x","inc y","mov y,a","dbnz y,r","stop",
];

pub(crate) struct Op {
    pub len: usize,
    pub text: String,
    pub target: Option<u16>,
    pub call: bool,
    stop: bool,
    indirect: bool,
}

pub(crate) fn decode(b: &[u8], pc: u16) -> Result<Op, cpu::Error> {
    let code = *b.first().ok_or(cpu::Error::Truncated)?;
    let (name, args) = OPS[code as usize]
        .split_once(' ')
        .unwrap_or((OPS[code as usize], ""));
    let len = if args.contains(['w', 'b']) && args != "psw"
        || args.starts_with("s,")
        || args.contains("d") && args.ends_with(",r")
    {
        3
    } else if args.contains('d') || args.ends_with('r') {
        2
    } else {
        1
    };
    if b.len() < len {
        return Err(cpu::Error::Truncated);
    }
    let d = b.get(1).copied().unwrap_or(0);
    let s = b.get(2).copied().unwrap_or(0);
    let w = u16::from_le_bytes([d, s]);
    let target = match code {
        0x3f | 0x5f => Some(w),
        0x4f => Some(0xff00 | u16::from(d)),
        _ if args.ends_with('r') => Some(
            pc.wrapping_add(len as u16)
                .wrapping_add_signed(b[len - 1] as i8 as i16),
        ),
        _ => None,
    };
    let args = if matches!(args, "psw" | "x,sp" | "sp,x") {
        args.to_owned()
    } else {
        args.replace('d', &format!("${d:02X}"))
            .replace('s', &format!("${s:02X}"))
            .replace('w', &format!("!${w:04X}"))
            .replace('b', &format!("${:04X}.{}", w & 0x1fff, w >> 13))
            .replace('r', &format!("${:04X}", target.unwrap_or(0)))
    };
    let text = if args.is_empty() {
        name.into()
    } else {
        format!("{name} {args}")
    };
    Ok(Op {
        len,
        text,
        target,
        call: matches!(name, "call" | "pcall" | "tcall"),
        stop: matches!(
            name,
            "ret" | "reti" | "stop" | "brk" | "sleep" | "jmp" | "bra"
        ),
        indirect: code == 0x1f || code & 15 == 1,
    })
}

pub(crate) fn register(addr: u32) -> Option<&'static str> {
    const REGS: [&str; 16] = [
        "TEST", "CONTROL", "DSPADDR", "DSPDATA", "CPUIO0", "CPUIO1", "CPUIO2", "CPUIO3", "AUXIO0",
        "AUXIO1", "T0TARGET", "T1TARGET", "T2TARGET", "T0OUT", "T1OUT", "T2OUT",
    ];
    REGS.get(addr.checked_sub(0xf0)? as usize).copied()
}

// Direct-page IO is only certain when P is clear. A new branch target
// starts with unknown P unless CLRP establishes it again.
fn io(ram: &[u8], p: usize, low_page: bool) -> Option<Edge> {
    let direct = u32::from(*ram.get(p + 1)?);
    let (target, access) = match ram[p] {
        0xc4 | 0xcb | 0xd8 if low_page => (direct, "write"),
        0xe4 | 0xeb | 0xf8 if low_page => (direct, "read"),
        0x8f if low_page => (u32::from(*ram.get(p + 2)?), "write"),
        0xc5 | 0xc9 | 0xcc => (direct | (u32::from(*ram.get(p + 2)?) << 8), "write"),
        0xe5 | 0xe9 | 0xec => (direct | (u32::from(*ram.get(p + 2)?) << 8), "read"),
        _ => return None,
    };
    register(target)?;
    Some(Edge {
        source: p as u32,
        target,
        kind: "hardware",
        evidence: access,
    })
}

pub(super) fn discover(cart: &Cartridge, ram: &[u8]) -> Result<Discovery> {
    let mut cells = vec![Cell::default(); ram.len()];
    cart.review.reserve(cart, ram, &mut cells)?;
    let mut edges = BTreeSet::new();
    let mut seen = BTreeSet::new();
    let mut todo = VecDeque::from([cart.reset]);
    for (pc, _, _) in cart.review.entries() {
        todo.push_back(pc as u16);
        edges.insert(Edge {
            source: pc,
            target: pc,
            kind: "entry",
            evidence: "manual",
        });
    }
    while let Some(pc) = todo.pop_front() {
        let p = usize::from(pc);
        if !seen.insert(p) {
            continue;
        }
        if cells[p].size == Cell::OPERAND {
            super::discovery::conflict(&mut cells, p);
            continue;
        }
        if cells[p].issue.is_some() || cells[p].manual && !cells[p].is_start() {
            continue;
        }
        let Ok(op) = decode(&ram[p..], pc) else {
            cells[p].issue = Some("truncated");
            continue;
        };
        if !cells[p].manual
            && cells[p + 1..p + op.len]
                .iter()
                .any(|c| c.size != 0 || c.manual)
        {
            cells[p].issue = Some("conflicting_boundaries");
            continue;
        }
        cells[p].size = op.len as u8;
        for c in &mut cells[p + 1..p + op.len] {
            c.size = Cell::OPERAND;
        }
        let source = u32::from(pc);
        let mut targets = op.target.map(u32::from).into_iter().collect::<Vec<_>>();
        let mut evidence = "direct";
        if op.indirect {
            if let Some(set) = cart.review.targets.get(&p) {
                targets.extend(set);
                evidence = "review";
            } else if ram[p] & 15 == 1 && ram[0xf1] & 0x80 == 0 {
                let ptr = 0xffde - 2 * usize::from(ram[p] >> 4);
                targets.push(u16::from_le_bytes([ram[ptr], ram[ptr + 1]]).into());
                evidence = "pointer";
            } else {
                edges.insert(Edge {
                    source,
                    target: source,
                    kind: "candidate",
                    evidence: "spc_indirect",
                });
            }
        }
        for target in targets {
            ensure!(target <= 65535, "invalid ARAM target");
            edges.insert(Edge {
                source,
                target,
                kind: if op.call { "call" } else { "branch" },
                evidence,
            });
            todo.push_back(target as u16);
        }
        if !op.stop {
            let next = pc.wrapping_add(op.len as u16);
            edges.insert(Edge {
                source,
                target: next.into(),
                kind: if op.call { "resume" } else { "next" },
                evidence: "sequential",
            });
            todo.push_back(next);
        }
    }
    for e in &edges {
        if matches!(e.kind, "call" | "branch") {
            cells[e.target as usize].label = true;
        }
    }
    cells[cart.reset as usize].label = true;
    let mut dsp = None;
    let mut page = None;
    let mut inputs = std::collections::BTreeMap::new();
    for (p, c) in cells.iter().enumerate() {
        if c.size == Cell::OPERAND {
            continue;
        }
        if !c.is_start() {
            dsp = None;
            page = None;
            continue;
        }
        if c.label {
            dsp = None;
            page = if p == usize::from(cart.reset)
                && !edges
                    .iter()
                    .any(|e| e.target as usize == p && matches!(e.kind, "branch" | "call"))
            {
                cart.spc.as_ref().map(|r| u16::from(r.psw & 0x20) << 3)
            } else {
                None
            };
        }
        // A pair of immediate writes to DSPADDR and DSPDATA identifies
        // the selected hardware register even without a running DSP.
        let previous = dsp.take();
        if let Some(access) = io(ram, p, page == Some(0)) {
            if ram[p] == 0x8f && access.target == 0xf2 {
                dsp = Some(ram[p + 1]);
            }
            if ram[p] == 0x8f
                && access.target == 0xf3
                && let Some(reg @ 0..=127) = previous
            {
                edges.insert(Edge {
                    source: p as u32,
                    target: u32::from(reg),
                    kind: "dsp_write",
                    evidence: "dsp_register",
                });
                if reg == 0x5d {
                    edges.insert(Edge {
                        source: p as u32,
                        target: u32::from(ram[p + 1]) << 8,
                        kind: "data",
                        evidence: "dsp_directory",
                    });
                }
            }
            edges.insert(access);
        }
        let op = ram[p];
        let operand = ram.get(p + 1).copied().unwrap_or_default();
        let direct =
            matches!(op, 0xe4 | 0xf8 | 0xeb | 0x3e | 0x7e | 0x2e) || op < 0xc0 && op & 31 == 4;
        let absolute = matches!(op, 0xe5 | 0xe9 | 0xec | 0x1e | 0x5e) || op < 0xc0 && op & 31 == 5;
        let location = if direct {
            page.map(|x| x | u16::from(operand))
        } else if absolute {
            ram.get(p + 2).map(|&hi| u16::from_le_bytes([operand, hi]))
        } else {
            None
        };
        if let Some(address) = location
            && !(0xf0..=0xff).contains(&address)
        {
            edges.insert(Edge {
                source: p as u32,
                target: address.into(),
                kind: "data",
                evidence: "aram_read",
            });
        }
        inputs.insert(
            p,
            super::discovery::Inputs {
                dp: page,
                ..Default::default()
            },
        );
        page = match ram[p] {
            0x20 => Some(0),
            0x40 => Some(256),
            0x8e | 0x3f | 0x4f | 0x1f | 0x2f | 0x5f | 0x6f | 0x7f | 0x0f => None,
            n if n & 15 == 1 => None,
            _ => page,
        };
    }
    let mut code = Discovery {
        successors: Default::default(),
        ranges: Default::default(),
        transfers: Default::default(),
        inputs,
        cells,
        edges,
        limited: false,
    };
    cart.review.validate(cart, &mut code)?;
    Ok(code)
}
