//! Reachable code only. In particular, a JSL can consume its return
//! address to find inline data, so never assume a call falls through.
use super::{
    Cartridge,
    cpu::{self, Addr, Op, State},
    facts::{Facts, Value},
    trace,
};
use anyhow::Result;
use std::{
    collections::{BTreeSet, HashMap},
    path::Path,
};

#[derive(Clone, Copy, Default)]
pub(super) struct Cell {
    // Zero for unclassified bytes, 1..4 at starts, OPERAND for interiors.
    pub size: u8,
    pub manual: bool,
    pub sa1: bool,
    pub state: State,
    pub observed: u8,
    pub label: bool,
    pub issue: Option<&'static str>,
    pub pointer: bool,
    pub gsu: Option<super::gsu::Mode>,
}

impl Cell {
    pub const OPERAND: u8 = 255;
    pub fn is_start(self) -> bool {
        (1..=4).contains(&self.size)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Ord, PartialOrd, serde::Serialize)]
pub(super) struct Edge {
    pub source: u32,
    pub target: u32,
    pub kind: &'static str,
    pub evidence: &'static str,
}

// The same bytes can be reached with different banks or widths, even
// when the instruction length agrees. Only keep facts common to every visit.
#[derive(Debug, Clone, Copy, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct Inputs {
    pub state: State,
    pub db: Option<u8>,
    pub dp: Option<u16>,
    pub decimal: Option<bool>,
    pub stack_bytes: Option<u8>,
    pub effective: Option<u32>,
}
impl Inputs {
    fn meet(&mut self, other: Self) {
        self.state.merge(other.state);
        if self.db != other.db {
            self.db = None;
        }
        if self.dp != other.dp {
            self.dp = None;
        }
        if self.decimal != other.decimal {
            self.decimal = None;
        }
        if self.stack_bytes != other.stack_bytes {
            self.stack_bytes = None;
        }
        if self.effective != other.effective {
            self.effective = None;
        }
    }
}
pub(super) struct Discovery {
    pub transfers: BTreeSet<super::hardware::Transfer>,
    pub inputs: std::collections::BTreeMap<usize, Inputs>,
    pub edges: BTreeSet<Edge>,
    pub cells: Vec<Cell>,
    pub limited: bool,
}

#[derive(Clone)]
struct Work {
    pc: u32,
    state: State,
    facts: Facts,
    // Index of the call whose matching return would resume the caller.
    caller: Option<usize>,
}

struct Call {
    site: u32,
    resume: Work,
    long: bool,
    depth: u8,
}

pub(super) fn conflict(cells: &mut [Cell], pos: usize) {
    let mut start = pos;
    while cells[start].size == Cell::OPERAND {
        start -= 1;
    }
    let n = cells[start].size.max(1) as usize;
    if cells[start].manual {
        return;
    }
    if cells[start].observed == 0 {
        for c in &mut cells[start..start + n] {
            c.size = 0;
            c.gsu = None;
            c.issue = Some("conflicting_boundaries");
        }
    } else {
        cells[start].issue = Some("static_conflict_with_trace");
    }
}

pub(super) fn discover(cart: &Cartridge, rom: &[u8], trace: Option<&Path>) -> Result<Discovery> {
    if cart.spc.is_some() {
        anyhow::ensure!(trace.is_none(), "SPC snapshots do not accept CPU traces");
        return super::spc::discover(cart, rom);
    }
    let mut analysis = walk(cart, rom, trace)?;
    if cart.superfx() && !analysis.limited {
        super::graphics::discover(cart, rom, &mut analysis);
    }
    cart.review.validate(cart, &mut analysis)?;
    Ok(analysis)
}

fn walk(cart: &Cartridge, rom: &[u8], trace: Option<&Path>) -> Result<Discovery> {
    let mut inputs = std::collections::BTreeMap::<usize, Inputs>::new();
    let mut cells = vec![Cell::default(); rom.len()];
    let successors = if let Some(path) = trace {
        trace::apply(path, cart, rom, &mut cells)?
    } else {
        BTreeSet::new()
    };
    cart.review.reserve(cart, rom, &mut cells)?;
    let mut edges = BTreeSet::new();
    let mut transfers = BTreeSet::new();
    for &(src, dest) in &successors {
        let op = cpu::decode(&rom[src..], cells[src].state).unwrap();
        let kind = if op.is_call() {
            "call"
        } else if matches!(op.name, "rts" | "rtl" | "rti") {
            "return"
        } else if op.ends_block() || op.addr == Addr::Rel {
            "branch"
        } else {
            "next"
        };
        edges.insert(Edge {
            source: cart.canonical(src),
            target: cart.canonical(dest),
            kind,
            evidence: "observed",
        });
        if matches!(kind, "branch" | "call") {
            cells[dest].label = true;
        }
    }
    let mut work = Vec::new();
    for v in &cart.vectors {
        if !(0x8000..0xffc0).contains(&v.address) {
            continue;
        }
        let pc = u32::from(v.address);
        cells[cart.offset(pc).unwrap()].label = true;
        let state = if v.emulation {
            State::emulation()
        } else {
            State::native()
        };
        work.push(Work {
            pc,
            state,
            facts: if v.name == "reset" {
                Facts::reset()
            } else {
                Facts::default()
            },
            caller: None,
        });
    }

    for (pc, state, mode) in cart.review.entries() {
        edges.insert(Edge {
            source: pc,
            target: pc,
            kind: "entry",
            evidence: if mode.is_some() {
                "gsu_manual"
            } else {
                "manual"
            },
        });
        if mode.is_none() {
            work.push(Work {
                pc,
                state,
                facts: Facts::manual(cart.review.sa1.contains(&cart.offset(pc).unwrap())),
                caller: None,
            });
        }
    }
    let mut calls: Vec<Call> = Vec::new();
    // Each invocation needs its own return path, even for a previously seen routine.
    let mut visited = HashMap::<(u32, usize, Option<usize>), (State, Facts)>::new();
    // Trace starts are already reserved. Also visit those unreachable
    // from the vectors, without treating adjacent samples as successors.
    let mut observed = cells
        .iter()
        .enumerate()
        .filter(|(_, c)| c.observed != 0)
        .map(|(i, c)| Work {
            pc: cart.canonical(i),
            state: c.state,
            facts: Facts::default(),
            caller: None,
        })
        .collect::<Vec<_>>()
        .into_iter();
    let mut budget = crate::discovery::DiscoveryLimits::default().max_candidates;
    while let Some(Work {
        pc,
        mut state,
        mut facts,
        caller,
    }) = work.pop().or_else(|| observed.next())
    {
        if budget == 0 {
            return Ok(Discovery {
                transfers,
                inputs,
                cells,
                edges,
                limited: true,
            });
        }
        budget -= 1;
        let site = cart.project(pc, facts.mmc);
        let Some(pos) = cart.offset(site) else {
            continue;
        };
        if cells[pos].is_start() && cells[pos].sa1 != facts.sa1 {
            cells[pos].issue = Some("processor_overlap");
            continue;
        }
        if cart.header().contains(&pos) {
            continue;
        }
        if cells[pos].manual && (!cells[pos].is_start() || cells[pos].gsu.is_some()) {
            continue;
        }
        if cells[pos].observed != 0 || cells[pos].manual {
            state = cells[pos].state;
        }
        if let Some((old, known)) = visited.get_mut(&(pc, pos, caller)) {
            if !(old.merge(state) | known.join(&facts)) {
                continue;
            }
            state = *old;
            facts = known.clone();
        } else {
            visited.insert((pc, pos, caller), (state, facts.clone()));
        }
        if cells[pos].size == Cell::OPERAND {
            conflict(&mut cells, pos);
            continue;
        }
        if cells[pos].issue == Some("conflicting_boundaries") {
            continue;
        }
        let op = match cpu::decode(&rom[pos..], state) {
            Ok(op) => op,
            Err(cpu::Error::Width) if cells[pos].is_start() => {
                conflict(&mut cells, pos);
                continue;
            }
            Err(e) => {
                cells[pos].issue = Some(if e == cpu::Error::Width {
                    "unknown_width"
                } else {
                    "truncated"
                });
                continue;
            }
        };
        let end = pos + op.len;
        if cart.offset(cart.project(pc + op.len as u32 - 1, facts.mmc)) != Some(end - 1)
            || pos % cart.bank_size() + op.len > cart.bank_size()
            || (pos < cart.header().start && end > cart.header().start)
        {
            cells[pos].issue = Some("mapping_boundary");
            continue;
        }
        if cells[pos].is_start() {
            if cells[pos].size as usize != op.len {
                conflict(&mut cells, pos);
                continue;
            }
        } else if let Some(hit) = (pos + 1..end).find(|&i| {
            cells[i].size != 0
                || cells[i].manual
                || cells[i].issue == Some("conflicting_boundaries")
        }) {
            conflict(&mut cells, hit);
            cells[pos].issue = Some("conflicting_boundaries");
            continue;
        } else {
            cells[pos].state = state;
            cells[pos].sa1 = facts.sa1;
            cells[pos].size = op.len as u8;
            cells[pos].issue = None;
            for c in &mut cells[pos + 1..end] {
                c.size = Cell::OPERAND;
            }
        }

        let input = Inputs {
            state,
            db: facts.db,
            dp: facts.dp,
            decimal: facts.decimal,
            stack_bytes: facts.stack_bytes(),
            effective: facts.address(op),
        };
        inputs
            .entry(pos)
            .and_modify(|old| old.meet(input))
            .or_insert(input);
        let sa1 = cart.mapper == "sa1";
        let held = facts
            .io
            .get(&0x2200)
            .is_none_or(|control| control & 0x20 != 0);
        super::hardware::track(sa1, &mut transfers, &mut edges, site, &mut facts, op, state);
        let mmc = facts.mmc;
        if sa1
            && !facts.sa1
            && held
            && facts
                .io
                .get(&0x2200)
                .is_some_and(|control| control & 0x20 == 0)
        {
            for (base, evidence) in [
                (0x2203u16, "sa1_reset"),
                (0x2205, "sa1_nmi"),
                (0x2207, "sa1_irq"),
            ] {
                let (Some(&lo), Some(&hi)) = (facts.io.get(&base), facts.io.get(&(base + 1)))
                else {
                    continue;
                };
                let addr = u32::from(u16::from_le_bytes([lo, hi]));
                let target = cart.project(addr, mmc);
                let Some(p) = cart.offset(target) else {
                    continue;
                };
                if cart.header().contains(&p) {
                    continue;
                }
                cells[p].label = true;
                edges.insert(Edge {
                    source: site,
                    target,
                    kind: "sa1_launch",
                    evidence,
                });
                let mut entry = if base == 0x2203 {
                    Facts::reset()
                } else {
                    Facts::default()
                };
                entry.sa1 = true;
                entry.mmc = mmc;
                work.push(Work {
                    pc: addr,
                    state: if base == 0x2203 {
                        State::emulation()
                    } else {
                        State::native()
                    },
                    facts: entry,
                    caller: None,
                });
            }
        }
        let mut edge = |target, kind, evidence| {
            edges.insert(Edge {
                source: site,
                target: if kind == "candidate" {
                    target
                } else {
                    cart.project(target, mmc)
                },
                kind,
                evidence,
            });
        };
        if op.target(pc).is_none()
            && let Some(target) = facts.address(op)
            && cart.offset(target).is_some()
        {
            edge(target, "data", "operand");
        }
        if cart.superfx()
            && let Some((kind, dest)) = super::graphics::write(&mut facts, op, state)
        {
            let mapped = cart.gsu_offset(dest).is_some();
            edge(
                dest,
                if mapped { kind } else { "candidate" },
                "register_write",
            );
        }
        let (taken, compared) = facts.branch(op.name);
        let loaded = facts.load_word(cart, rom, op, state);
        let mut next = Work {
            pc: (pc & 0xff0000) | u32::from((pc as u16).wrapping_add(op.len as u16)),
            state: facts.step(pc, op, state),
            facts,
            caller,
        };
        if let Some(n) = loaded {
            next.facts.a = Value::Constant(n);
        }
        if matches!(op.name, "rts" | "rtl") {
            if let Some(id) = caller {
                let call = &calls[id];
                let short = call.long && op.name == "rts" && pc >> 16 == call.resume.pc >> 16;
                if (call.long == (op.name == "rtl") || short) && next.facts.balanced() {
                    // Same-bank RTS pops the PC but leaves JSL's bank on the stack.
                    let mut returned = next.facts;
                    returned.resume(&call.resume.facts, short.then_some((pc >> 16) as u8));
                    edge(call.resume.pc, "return", "stack");
                    edges.insert(Edge {
                        source: call.site,
                        target: call.resume.pc,
                        kind: "resume",
                        evidence: "stack",
                    });
                    work.push(Work {
                        state,
                        facts: returned,
                        ..call.resume.clone()
                    });
                } else {
                    cells[pos].issue = Some("unmatched_return");
                    edge(call.resume.pc, "candidate", "unmatched_return");
                }
            }
            continue;
        }
        let indirect = matches!(op.addr, Addr::PointerX | Addr::Pointer | Addr::PointerLong);
        let mut targets = Vec::new();
        let reviewed = cart.review.targets.get(&pos).filter(|_| indirect);
        if let Some(set) = reviewed {
            targets.extend(set);
        } else if indirect {
            let (slot, entries) = pointers(cart, rom, pc, op, &next.facts);
            if let Some((base, n)) = slot {
                edge(base, "data", "pointer");
                if let Some(p) = cart.offset(cart.project(base, mmc))
                    && p % cart.bank_size() + n <= cart.bank_size()
                {
                    for c in &mut cells[p..p + n] {
                        c.pointer = true;
                    }
                    cells[p].label = true;
                }
            }
            targets = entries;
            if targets.is_empty() {
                cells[pos].issue = Some("indirect_transfer");
                edge(
                    (if op.addr == Addr::PointerX {
                        pc & 0xff0000
                    } else {
                        0
                    }) | op.value,
                    "candidate",
                    "pointer_location",
                );
            }
        } else if let Some(target) = op.target(pc) {
            if op.name == "per" {
                edge(target, "data", "relative");
            } else if taken != Some(false) {
                targets.push(target);
            }
        }
        if !op.ends_block() && !op.is_call() && taken != Some(true) {
            edge(next.pc, "next", "sequential");
            let mut fall = next.clone();
            if op.name == "bcs" {
                fall.facts.below(compared);
            }
            if op.name == "bcc" {
                next.facts.below(compared);
            }
            work.push(fall);
        }
        for target in targets {
            let Some(dest) = cart
                .offset(cart.project(target, mmc))
                .filter(|i| !cart.header().contains(i))
            else {
                cells[pos].issue = Some("unmapped_target");
                edge(target, "candidate", "unmapped_target");
                continue;
            };
            if cells[dest].pointer && cells[dest].observed == 0 && !cells[dest].is_start() {
                edge(target, "candidate", "pointer_overlap");
                cells[pos].issue = Some("pointer_overlap");
                continue;
            }
            cells[dest].label = true;
            let mut incoming = next.clone();
            incoming.pc = target;
            if op.is_call() {
                // A recursive entry already on this path cannot prove a new return.
                let recursive = std::iter::successors(caller, |id| calls[*id].resume.caller)
                    .any(|id| visited.contains_key(&(target, dest, Some(id))));
                if recursive {
                    edge(target, "call", "recursive");
                    cells[pos].issue = Some("recursive_call");
                    continue;
                }
                let depth = caller.map_or(1, |id| calls[id].depth + 1);
                if depth > 32 {
                    cells[pos].issue = Some("call_depth_limit");
                    edge(target, "candidate", "call_depth_limit");
                    continue;
                }
                calls.push(Call {
                    site,
                    depth,
                    resume: next.clone(),
                    long: op.name == "jsl",
                });
                incoming.caller = Some(calls.len() - 1);
                incoming.facts.enter();
            }
            edge(
                target,
                if op.is_call() { "call" } else { "branch" },
                if reviewed.is_some() {
                    "review"
                } else if indirect {
                    "pointer"
                } else {
                    "direct"
                },
            );
            work.push(incoming);
        }
    }
    Ok(Discovery {
        transfers,
        inputs,
        cells,
        edges,
        limited: false,
    })
}

// The indirect operand is in bank zero unless indexed by X. A short
// target always retains PBR, even when its pointer is in another bank.
fn pointers(
    cart: &Cartridge,
    rom: &[u8],
    pc: u32,
    op: Op,
    facts: &Facts,
) -> (Option<(u32, usize)>, Vec<u32>) {
    let bank = pc & 0xff0000;
    let width = if op.addr == Addr::PointerLong { 3 } else { 2 };
    let (base, count) = if op.addr == Addr::PointerX {
        match facts.x {
            Value::Constant(n) => (bank | (op.value as u16).wrapping_add(n) as u32, 1),
            Value::Range { count, stride: 2 } => (bank | op.value, count),
            _ => return (None, vec![]),
        }
    } else if width == 3
        && let Some(dest) = facts.long_pointer(op.value as u16)
    {
        return (None, vec![dest]);
    } else if width == 2
        && let Some((addr, value)) = facts.store
        && u32::from(addr) == op.value
    {
        match value {
            Value::Constant(n) => return (None, vec![bank | u32::from(n)]),
            Value::Table { base, count } => (base, count),
            _ => return (None, vec![]),
        }
    } else {
        (op.value, 1)
    };
    let bytes = width * usize::from(count);
    let Some(p) = cart.offset(cart.project(base, facts.mmc)).filter(|p| {
        p % cart.bank_size() + bytes <= cart.bank_size()
            && !(*p < cart.header().end && *p + bytes > cart.header().start)
    }) else {
        return (None, vec![]);
    };
    let targets = rom[p..p + bytes]
        .chunks_exact(width)
        .map(|b| {
            let pb = if width == 2 {
                bank
            } else {
                u32::from(b[2]) << 16
            };
            pb | u32::from(u16::from_le_bytes([b[0], b[1]]))
        })
        .collect();
    (Some((base, bytes)), targets)
}
