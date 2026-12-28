//! Super FX execution starts when the CPU writes the high byte of R15.
//! Retain the originating CPU site even for launch code copied into WRAM.
use super::{
    BANK, Cartridge,
    cpu::{self, Op, State},
    discovery::{Cell, Discovery, Edge, conflict},
    facts::Facts,
    gsu::{self, Mode, bank_pc},
};
use std::collections::{BTreeMap, VecDeque};

pub(super) fn write(f: &mut Facts, op: Op, s: State) -> Option<(&'static str, u32)> {
    let (value, byte) = match op.name {
        "sta" => (f.a.number(), s.m),
        "stx" => (f.x.number(), s.x),
        "sty" => (f.y.number(), s.x),
        "stz" => (Some(0), s.m),
        _ => return None,
    };
    let Some(addr) = f.address(op) else {
        f.pbr = None;
        f.r15_low = None;
        return None;
    };
    if addr & 0x400000 != 0 {
        return None;
    }
    match addr as u16 {
        0x3034 => f.pbr = value.map(|n| n as u8 & 0x7f),
        0x301e | 0x301f => {
            let word = if addr as u16 == 0x301e {
                f.r15_low = value.map(|v| v as u8);
                if byte == Some(true) {
                    return None;
                }
                value.filter(|_| byte == Some(false))
            } else {
                f.r15_low.zip(value).map(|(lo, hi)| hi << 8 | u16::from(lo))
            };
            return Some(match f.pbr.zip(word) {
                Some((bank, pc)) => ("launch", u32::from(bank) << 16 | u32::from(pc)),
                None => ("candidate", addr),
            });
        }
        _ => {}
    }
    None
}

fn long(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], 0])
}

// LDX #length-1 / LDA long,X / STA long,X / DEX / BPL back to LDA.
fn copies(cart: &Cartridge, rom: &[u8], d: &Discovery) -> Vec<(u32, usize, usize)> {
    rom.windows(14)
        .enumerate()
        .filter_map(|(i, b)| {
            if d.cells[i].size != 3
                || d.cells[i + 3].size != 4
                || d.cells[i + 7].size != 4
                || b[0] != 0xa2
                || b[3] != 0xbf
                || b[7] != 0x9f
                || b[11..] != [0xca, 0x10, 0xf5]
            {
                return None;
            }
            let dest = long(&b[8..]);
            let pos = cart.offset(long(&b[4..]))?;
            let size = 1 + usize::from(u16::from_le_bytes([b[1], b[2]]));
            (dest >> 16 == 0x7e
                && pos % BANK + size <= BANK
                && (dest as u16 as usize) + size <= 65536)
                .then_some((dest, pos, size))
        })
        .take(128)
        .collect()
}

fn launch_blocks(cart: &Cartridge, rom: &[u8], d: &mut Discovery) {
    let copies = copies(cart, rom, d);
    let mut budget = 65536;
    for (site, b) in rom.windows(9).enumerate() {
        // A and X supply the bank and the PC. Require both hardware
        // writes, not just an immediate that looks like a ROM address.
        if b[0] != 0xa9
            || b[2] != 0xa2
            || !matches!(b[5], 0x22 | 0x8d | 0x8f)
            || site % BANK + 9 > BANK
        {
            continue;
        }
        let called = b[5] == 0x22;
        let start = if called {
            let pc = long(&b[6..]);
            let Some(p) = cart.offset(pc).or_else(|| {
                let mut sources = copies.iter().filter_map(|&(base, src, len)| {
                    let n = pc.checked_sub(base)? as usize;
                    (n + 32 <= len).then_some(src + n)
                });
                let pos = sources.next()?;
                sources.all(|p| p == pos).then_some(pos)
            }) else {
                continue;
            };
            p
        } else {
            site + 5
        };
        if !matches!(rom.get(start..start + 3), Some([0x8d | 0x8f, 0x34, 0x30])) {
            continue;
        }
        if !d.cells[site].is_start()
            && !copies
                .iter()
                .any(|&(_, src, n)| (src..src + n).contains(&start))
        {
            continue;
        }
        let state = State::observed(false, 0x20);
        let mut f = Facts::reset();
        f.a = super::facts::Value::Constant(b[1].into());
        f.x = super::facts::Value::Constant(u16::from_le_bytes([b[3], b[4]]));
        let mut p = start;
        let mut block = Vec::new();
        let mut control = false;
        while p < start + 32 {
            if budget == 0 {
                d.limited = true;
                return;
            }
            budget -= 1;
            let Ok(op) = cpu::decode(&rom[p..], state) else {
                break;
            };
            if !matches!(
                op.name,
                "sta" | "stx" | "phb" | "pha" | "plb" | "lda" | "ora" | "and" | "nop"
            ) || (p + op.len - 1) / BANK != start / BANK
            {
                break;
            }
            block.push((p, op.len));
            if op.name == "sta" && f.address(op) == Some(0x303a) {
                control = true;
            }
            if let Some(("launch", target)) = write(&mut f, op, state) {
                if (!control && !d.cells[site].is_start()) || cart.gsu_offset(target).is_none() {
                    break;
                }
                let mut caller = vec![(site, 2), (site + 2, 3)];
                if called {
                    caller.push((site + 5, 4));
                }
                let valid = |&(i, n): &(usize, usize)| {
                    let cells = &d.cells[i..i + n];
                    !(i < cart.header().end && i + n > cart.header().start)
                        && (cells[0].size as usize == n
                            || cells
                                .iter()
                                .all(|c| c.size == 0 && !c.pointer && c.issue.is_none()))
                };
                if !caller.iter().chain(&block).all(valid) {
                    break;
                }
                let addr = |offset| cart.canonical(offset);
                let mut mark = |sequence: &[(usize, usize)]| {
                    for &(i, n) in sequence {
                        if d.cells[i].size == 0 {
                            d.cells[i].size = n as u8;
                            d.cells[i].state = state;
                            for c in &mut d.cells[i + 1..i + n] {
                                c.size = Cell::OPERAND;
                            }
                        }
                    }
                    for w in sequence.windows(2) {
                        d.edges.insert(Edge {
                            source: addr(w[0].0),
                            target: addr(w[1].0),
                            kind: "next",
                            evidence: "launch_setup",
                        });
                    }
                };
                mark(&caller);
                mark(&block);
                d.cells[site].label = true;
                d.cells[start].label = true;
                d.edges.insert(Edge {
                    source: addr(site),
                    target: addr(site),
                    kind: "entry",
                    evidence: "launch_setup",
                });
                d.edges.insert(Edge {
                    source: addr(if called { site + 5 } else { site + 2 }),
                    target: addr(start),
                    kind: if called { "call" } else { "next" },
                    evidence: if called && cart.offset(long(&b[6..])).is_none() {
                        "wram_copy"
                    } else {
                        "launch_setup"
                    },
                });
                d.edges.insert(Edge {
                    source: addr(p),
                    target,
                    kind: "launch",
                    evidence: "launch_setup",
                });
                break;
            }
            f.step(cart.canonical(p), op, state);
            p += op.len;
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Registers {
    regs: [Option<u16>; 16],
    mode: Mode,
    linked: bool,
    caller: Option<(u32, u32)>,
}
impl Registers {
    fn apply(&mut self, pc: u32, op: gsu::Op) -> (bool, Option<u32>) {
        let m = self.mode;
        let n = (op.code & 15) as usize;
        let src = usize::from(m.source);
        let dst = usize::from(m.dest);
        self.mode = m.after(op);
        self.regs[15] = Some((pc as u16).wrapping_add(op.len as u16));
        match op.code {
            5..=15 => return (true, op.target(pc)),
            0x3c => {
                self.regs[12] = None;
                return (true, self.regs[13].map(|a| bank_pc(pc, a)));
            }
            0x91..=0x94 => {
                self.regs[11] = Some((pc as u16).wrapping_add(1 + n as u16));
                self.linked = true;
            }
            0x98..=0x9d => {
                let dest = if m.alt & 1 == 0 {
                    self.regs[n].map(|a| bank_pc(pc, a))
                } else {
                    self.regs[n]
                        .zip(self.regs[src])
                        .map(|(b, a)| u32::from(b & 127) << 16 | u32::from(a))
                };
                return (true, dest);
            }
            0xa0..=0xaf | 0xf0..=0xff if m.alt != 2 => {
                let value = if m.alt != 0 {
                    None
                } else if op.len == 2 {
                    Some(op.value as i8 as u16)
                } else {
                    Some(op.value)
                };
                self.regs[n] = value;
                if n == 15 {
                    return (true, value.map(|a| bank_pc(pc, a)));
                }
            }
            0x10..=0x1f if m.with => {
                self.regs[n] = self.regs[src];
                if n == 15 {
                    return (true, self.regs[n].map(|a| bank_pc(pc, a)));
                }
            }
            0xb0..=0xbf if m.with => {
                self.regs[dst] = self.regs[n];
                if dst == 15 {
                    return (true, self.regs[n].map(|a| bank_pc(pc, a)));
                }
            }
            0x60..=0x6f if m.alt == 3 => {} // CMP only updates flags.
            0x50..=0x6f | 0x71..=0x7f | 0xc1..=0xcf => {
                let rhs = if m.alt & 2 != 0 {
                    Some(n as u16)
                } else {
                    self.regs[n]
                };
                self.regs[dst] =
                    self.regs[src]
                        .zip(rhs)
                        .and_then(|(x, y)| match (op.code >> 4, m.alt & 1) {
                            (5, 0) => Some(x.wrapping_add(y)),
                            (6, 0) => Some(x.wrapping_sub(y)),
                            (7, 0) => Some(x & y),
                            (7, _) => Some(x & !y),
                            (12, 0) => Some(x | y),
                            (12, _) => Some(x ^ y),
                            _ => None, // ADC/SBC depend on carry.
                        });
                if dst == 15 {
                    return (true, self.regs[15].map(|a| bank_pc(pc, a)));
                }
            }
            0xd0..=0xde | 0xe0..=0xee => {
                self.regs[n] =
                    self.regs[n].map(|v| v.wrapping_add_signed(if op.code < 0xe0 { 1 } else { -1 }))
            }
            0x03
            | 0x04
            | 0x40..=0x4b
            | 0x4d
            | 0x4f
            | 0x70
            | 0x80..=0x8f
            | 0x95..=0x97
            | 0x9e..=0x9f
            | 0xc0
            | 0xef => {
                if op.code == 0x9f && m.alt & 1 != 0 {
                    self.regs[4] = None;
                }
                self.regs[dst] = None;
                if dst == 15 {
                    return (true, None);
                }
            }
            0x4c => {
                self.regs[1] = None;
                if m.alt & 1 != 0 {
                    self.regs[dst] = None;
                    if dst == 15 {
                        return (true, None);
                    }
                }
            }
            _ => {}
        }
        (false, None)
    }
}

fn mark(d: &mut Discovery, p: usize, op: gsu::Op) -> bool {
    let n = op.len;
    if p % BANK + n > BANK || p < 0x8000 && p + n > 0x7fc0 {
        return false;
    }
    if d.cells[p].gsu == Some(op.mode) {
        return true;
    }
    if let Some(delta) = d.cells[p..p + n]
        .iter()
        .position(|c| c.manual || c.size != 0 || c.pointer || c.issue.is_some())
    {
        conflict(&mut d.cells, p + delta);
        if d.cells[p].size == 0 {
            d.cells[p].issue = Some("processor_or_prefix_conflict");
        }
        return false;
    }
    d.cells[p].size = n as u8;
    d.cells[p].gsu = Some(op.mode);
    for c in &mut d.cells[p + 1..p + n] {
        c.size = Cell::OPERAND;
    }
    true
}

pub(super) fn discover(cart: &Cartridge, rom: &[u8], d: &mut Discovery) {
    launch_blocks(cart, rom, d);
    let mut work: VecDeque<_> = d
        .edges
        .iter()
        .filter(|e| e.kind == "launch")
        .map(|e| (e.target, Registers::default(), true))
        .collect();
    for (pc, _, mode) in cart.review.entries() {
        if let Some(mode) = mode {
            work.push_front((
                pc,
                Registers {
                    mode,
                    ..Default::default()
                },
                true,
            ));
        }
    }
    let mut seen = BTreeMap::new();
    let mut budget = crate::discovery::DiscoveryLimits::default().max_candidates;
    while let Some((pc, mut regs, label)) = work.pop_front() {
        if budget == 0 {
            d.limited = true;
            break;
        }
        budget -= 1;
        let Some(pos) = cart.gsu_offset(pc) else {
            continue;
        };
        if d.cells[pos].manual {
            let Some(mode) = d.cells[pos].gsu else {
                continue;
            };
            regs.mode = mode;
        }
        d.cells[pos].label |= label;
        if let Some(old) = seen.get_mut(&pc) {
            let old: &mut Registers = old;
            if old.mode != regs.mode {
                conflict(&mut d.cells, pos);
                if d.cells[pos].size == 0 {
                    d.cells[pos].issue = Some("ambiguous_gsu_prefix");
                }
                continue;
            }
            let before = *old;
            for (a, b) in old.regs.iter_mut().zip(regs.regs) {
                if *a != b {
                    *a = None;
                }
            }
            old.linked &= regs.linked;
            if old.caller != regs.caller {
                old.caller = None;
            }
            if *old == before {
                continue;
            }
            regs = *old;
        } else {
            seen.insert(pc, regs);
        }
        let Ok(op) = gsu::decode(&rom[pos..], regs.mode) else {
            continue;
        };
        if !mark(d, pos, op) || op.code == 0 {
            continue;
        }
        let next = bank_pc(pc, (pc as u16).wrapping_add(op.len as u16));
        let (transfer, target) = regs.apply(pc, op);
        if !transfer {
            d.edges.insert(Edge {
                source: pc,
                target: next,
                kind: "next",
                evidence: "gsu",
            });
            work.push_back((next, regs, false));
            continue;
        }
        // The processor has fetched one byte from the old PC. Operands
        // of a longer delay instruction would be fetched from another PC.
        let Some(slot) = cart.gsu_offset(next) else {
            continue;
        };
        let Ok(delay) = gsu::decode(&rom[slot..], regs.mode) else {
            continue;
        };
        let continuation = (next as u16).wrapping_add(1);
        let linked =
            regs.linked && regs.regs[11] == Some(continuation) && !matches!(op.code, 5..=15 | 0x3c);
        regs.linked = false;
        if delay.len != 1 || delay.code == 0 || regs.apply(next, delay).0 || !mark(d, slot, delay) {
            d.cells[pos].issue = Some("complex_gsu_delay_slot");
            if let Some(target) = target {
                d.edges.insert(Edge {
                    source: pc,
                    target,
                    kind: "candidate",
                    evidence: "gsu_delay_slot",
                });
            }
            continue;
        }
        d.edges.insert(Edge {
            source: pc,
            target: next,
            kind: "next",
            evidence: "gsu_delay",
        });
        if target.is_none()
            && let Some(set) = cart.review.targets.get(&pos)
        {
            for &dest in set {
                let mut incoming = regs;
                if linked {
                    incoming.caller = Some((pc, bank_pc(pc, continuation)));
                }
                d.edges.insert(Edge {
                    source: pc,
                    target: dest,
                    kind: if linked { "call" } else { "branch" },
                    evidence: "gsu_review",
                });
                work.push_back((dest, incoming, true));
            }
        } else if let Some(dest) = target.filter(|&v| cart.gsu_offset(v).is_some()) {
            let kind = if linked {
                regs.caller = Some((pc, bank_pc(pc, continuation)));
                "call"
            } else if op.code == 0x9b
                && op.mode.alt & 1 == 0
                && let Some((site, expected)) = regs.caller.take()
            {
                if dest == expected {
                    d.edges.insert(Edge {
                        source: site,
                        target: dest,
                        kind: "resume",
                        evidence: "gsu",
                    });
                }
                "return"
            } else {
                "branch"
            };
            d.edges.insert(Edge {
                source: pc,
                target: dest,
                kind,
                evidence: "gsu",
            });
            work.push_back((dest, regs, true));
        } else {
            d.cells[pos].issue = Some("unresolved_gsu_transfer");
            d.edges.insert(Edge {
                source: pc,
                target: target.unwrap_or(pc),
                kind: "candidate",
                evidence: if target.is_some() {
                    "gsu_unmapped"
                } else {
                    "gsu_register"
                },
            });
        }
        if matches!(op.code, 6..=15 | 0x3c) {
            let dest = bank_pc(next, continuation);
            d.edges.insert(Edge {
                source: next,
                target: dest,
                kind: "next",
                evidence: "gsu",
            });
            work.push_back((dest, regs, false));
        }
    }
}
