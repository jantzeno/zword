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
    #[serde(default)]
    pub status_lost: bool,
    pub effective: Option<u32>,
}
impl Inputs {
    fn meet(&mut self, other: Self) {
        self.status_lost |= other.status_lost;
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
#[derive(Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, serde::Serialize)]
pub(super) struct Range {
    pub site: u32,
    pub offset: usize,
    pub length: usize,
    pub width: usize,
    pub kind: &'static str,
    pub target: Option<u32>,
    pub sa1: bool,
}

pub(super) struct Discovery {
    pub successors: trace::Successors,
    pub ranges: BTreeSet<Range>,
    pub transfers: BTreeSet<super::hardware::Transfer>,
    pub inputs: std::collections::BTreeMap<usize, Inputs>,
    pub edges: BTreeSet<Edge>,
    pub cells: Vec<Cell>,
    pub limited: bool,
}

#[derive(Clone)]
struct Work {
    pc: u32,
    // Only a capture sample can establish this exact instruction-local successor.
    sample_next: Option<u32>,
    state: State,
    facts: Facts,
    // Index of the call whose matching return would resume the caller.
    caller: Option<usize>,
}

struct Call {
    entry: usize,
    site: u32,
    resume: Work,
    long: bool,
    depth: u8,
    linear: bool,
    target: u32,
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
    let mut analysis = walk(cart, rom, trace, None)?;
    for &p in analysis.inputs.keys() {
        if matches!(rom[p], 0xa2 | 0xa0)
            && let Some(range) = copy_loop(cart, rom, &analysis, p)
        {
            analysis.edges.insert(Edge {
                source: range.site,
                target: cart.canonical(range.offset),
                kind: "data",
                evidence: range.kind,
            });
            analysis.ranges.insert(range);
        }
    }
    if cart.superfx() && !analysis.limited {
        super::graphics::discover(cart, rom, &mut analysis);
    }
    cart.review.validate(cart, &mut analysis)?;
    Ok(analysis)
}

// A focused listing is a separate walk. It must not give a shared handler
// a new global entry mode or change the single encoding selected for export.
pub(super) fn focused(
    cart: &Cartridge,
    rom: &[u8],
    source: &Discovery,
    pos: usize,
    state: State,
) -> Result<Discovery> {
    let cell = source.cells[pos];
    let input = source.inputs.get(&pos).copied().unwrap_or(Inputs {
        state: cell.state,
        ..Default::default()
    });
    anyhow::ensure!(
        compatible(input.state, state)
            && (cell.observed == 0 || observed_modes(cell.observed).any(|s| compatible(s, state))),
        "entry mode conflicts with known processor state"
    );
    let mut facts = Facts::manual(cell.sa1);
    facts.dp = input.dp;
    facts.db = input.db;
    facts.decimal = input.decimal;
    let start = Work {
        pc: cart.canonical(pos),
        state: State {
            c: input.state.c,
            ..state
        },
        facts,
        sample_next: None,
        caller: None,
    };
    walk(cart, rom, None, Some((source, start)))
}

fn observed_modes(bits: u8) -> impl Iterator<Item = State> {
    (0..8)
        .filter(move |bit| bits & (1 << bit) != 0)
        .map(|bit| State::observed(bit >= 4, (bit & 3) * 16))
}

fn compatible(a: State, b: State) -> bool {
    [(a.e, b.e), (a.m, b.m), (a.x, b.x)]
        .iter()
        .all(|&(x, y)| x.is_none() || y.is_none() || x == y)
}

fn walk(
    cart: &Cartridge,
    rom: &[u8],
    trace: Option<&Path>,
    focus: Option<(&Discovery, Work)>,
) -> Result<Discovery> {
    let mut inputs = std::collections::BTreeMap::<usize, Inputs>::new();
    let mut cells = vec![Cell::default(); rom.len()];
    let mut successors = if let Some(path) = trace {
        trace::apply(path, cart, rom, &mut cells)?
    } else {
        focus
            .as_ref()
            .map(|(old, _)| old.successors.clone())
            .unwrap_or_default()
    };
    let mut samples = Vec::new();
    let mut sampled = HashMap::<usize, u8>::new();
    if focus.is_none() {
        for s in &cart.capture.states {
            let pos = cart
                .offset(s.pc)
                .ok_or_else(|| anyhow::anyhow!("unmapped capture PC"))?;
            anyhow::ensure!(
                rom[pos] == s.opcode && (!s.emulation || s.status & 48 == 48),
                "invalid capture opcode or mode"
            );
            trace::observe(
                cart,
                rom,
                &mut cells,
                pos,
                usize::from(s.emulation),
                usize::from(s.status & 48),
            )?;
            let mut state = State::observed(s.emulation, s.status);
            let mask = s.status_mask.unwrap_or(255);
            anyhow::ensure!(
                mask & 48 == 48 && s.status & !mask == 0,
                "invalid capture status mask"
            );
            state.c = (mask & 1 != 0).then_some(s.status & 1 != 0);
            anyhow::ensure!(
                (state.x != Some(true) || [s.x, s.y].into_iter().flatten().all(|v| v <= 255))
                    && (!s.emulation || s.s.is_none_or(|v| v >> 8 == 1)),
                "invalid capture register width"
            );
            *sampled.entry(pos).or_default() |=
                1 << ((s.status & 48) / 16 + 4 * u8::from(s.emulation));
            samples.push(Work {
                pc: s.pc,
                state,
                facts: Facts::captured(s, state)?,
                sample_next: s.next_pc,
                caller: None,
            });
        }
        for s in &cart.capture.states {
            if let Some(pc) = s.next_pc {
                let dest = cart
                    .offset(pc)
                    .filter(|&i| cells[i].observed != 0)
                    .ok_or_else(|| anyhow::anyhow!("unobserved capture successor"))?;
                *successors
                    .entry((cart.offset(s.pc).unwrap(), dest))
                    .or_default() |= 1 << ((s.status & 48) / 16 + 4 * u8::from(s.emulation));
            }
        }
    }
    cart.review.reserve(cart, rom, &mut cells)?;
    if let Some((old, _)) = &focus {
        for (p, prev) in old.cells.iter().enumerate() {
            if prev.observed != 0 || prev.manual || prev.pointer || prev.gsu.is_some() {
                let end = p + if prev.is_start() {
                    usize::from(prev.size)
                } else {
                    1
                };
                cells[p..end].copy_from_slice(&old.cells[p..end]);
            }
        }
    }
    let mut work = Vec::new();
    let mut edges = BTreeSet::new();
    let mut transfers = BTreeSet::new();
    let mut ranges = BTreeSet::new();
    for &(src, dest) in successors.keys() {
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
                Facts::interrupt()
            },
            sample_next: None,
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
                sample_next: None,
                caller: None,
            });
        }
    }
    // Drain vector paths first. Partial samples must neither erase nor inherit their facts.
    samples.sort_by_key(|w| w.sample_next.is_some());
    let mut capturing = false;
    let focused = focus.is_some();
    if let Some((_, seed)) = focus {
        work.clear();
        edges.clear();
        edges.insert(Edge {
            source: seed.pc,
            target: seed.pc,
            kind: "entry",
            evidence: "mode",
        });
        work.push(seed);
    }
    let mut calls: Vec<Call> = Vec::new();
    // Cache only completed straight-line calls with identical input facts.
    let mut leaves = HashMap::<(u32, u32), (usize, Work)>::new();
    let mut invocations = HashMap::<(u32, u32, u32), u16>::new();
    // Each invocation needs its own return path, even for a previously seen routine.
    let mut visited = HashMap::<_, (State, Facts)>::new();
    // Trace starts are already reserved. Also visit those unreachable
    // from the vectors, without treating adjacent samples as successors.
    let mut observed = cells
        .iter()
        .enumerate()
        .filter(|(_, c)| !focused && c.observed != 0)
        .flat_map(|(i, c)| {
            let bits = c.observed & !sampled.get(&i).copied().unwrap_or(0);
            observed_modes(bits).map(move |state| (cart.canonical(i), state))
        })
        .collect::<Vec<_>>()
        .into_iter()
        .map(|(pc, state)| Work {
            pc,
            state,
            facts: Facts::default(),
            sample_next: None,
            caller: None,
        });
    let mut active = std::collections::VecDeque::new();
    let mut remaining_steps = 4096usize;
    let mut remaining_paths = 32usize;
    let mut budget = crate::discovery::DiscoveryLimits::default().max_candidates;
    while let Some(Work {
        pc,
        mut state,
        mut facts,
        sample_next,
        caller,
    }) = active
        .pop_front()
        .or_else(|| work.pop())
        .or_else(|| {
            capturing = !samples.is_empty();
            samples.pop()
        })
        .or_else(|| observed.next())
    {
        let mut schedule = |job: Work| {
            // Share the remaining budget between siblings after eight iterations.
            if job.facts.turn > 8 {
                active.push_back(job);
            } else {
                work.push(job);
            }
        };
        if budget == 0 {
            return Ok(Discovery {
                successors,
                ranges,
                transfers,
                inputs,
                cells,
                edges,
                limited: true,
            });
        }
        budget -= 1;
        if facts.turn > 0 {
            if remaining_steps == 0 {
                facts.turn = 0;
            } else {
                remaining_steps -= 1;
            }
        }
        facts.sa1_board = cart.mapper == "sa1";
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
        let path_mode = state;
        if cells[pos].manual {
            state = cells[pos].state;
        } else if cells[pos].observed != 0 {
            let observed = cells[pos].state;
            if focused && !observed_modes(cells[pos].observed).any(|s| compatible(state, s)) {
                continue;
            }
            state.e = observed.e.or(state.e);
            state.m = observed.m.or(state.m);
            state.x = observed.x.or(state.x);
        }
        // Keep incompatible paths separate until after status changes.
        let key = (
            pc,
            pos,
            caller,
            [state.e, state.m, state.x],
            facts.turn,
            capturing,
            sample_next,
        );
        if let Some((old, known)) = visited.get_mut(&key) {
            if !(old.merge(state) | known.join(&facts)) {
                continue;
            }
            state = *old;
            facts = known.clone();
        } else {
            visited.insert(key, (state, facts.clone()));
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

        // Only a mode witnessed on both ends can carry facts across a jump.
        let indirect = matches!(op.addr, Addr::PointerX | Addr::Pointer | Addr::PointerLong);
        let returning = matches!(op.name, "rts" | "rtl");
        let mut witnessed = None;
        let mut multiple = false;
        if (indirect || focused && returning) && !facts.sa1 && cells[pos].observed != 0 {
            let exact = sample_next.and_then(|addr| cart.offset(addr));
            for (&(_, dest), &modes) in
                successors.range((pos, exact.unwrap_or(0))..=(pos, exact.unwrap_or(usize::MAX)))
            {
                if !observed_modes(modes & cells[dest].observed)
                    .any(|m| compatible(path_mode, m) && compatible(state, m))
                {
                    continue;
                }
                let long = op.addr == Addr::PointerLong || op.name == "rtl";
                let target = sample_next.unwrap_or_else(|| {
                    if long {
                        cart.canonical(dest)
                    } else {
                        (pc & 0xff0000) | (cart.canonical(dest) & 65535)
                    }
                });
                if (!long && target >> 16 != pc >> 16)
                    || cart.offset(cart.project(target, facts.mmc)) != Some(dest)
                    || cells[dest].sa1
                    || cells[dest].gsu.is_some()
                {
                    continue;
                }
                if focused {
                    edges.insert(Edge {
                        source: site,
                        target: cart.canonical(dest),
                        kind: if returning {
                            "return"
                        } else if op.is_call() {
                            "call"
                        } else {
                            "branch"
                        },
                        evidence: "observed",
                    });
                }
                if witnessed.replace(target).is_some() {
                    multiple = true;
                    if !focused {
                        break;
                    }
                }
            }
        }
        let input = Inputs {
            state,
            db: facts.db,
            dp: facts.dp,
            decimal: facts.decimal,
            stack_bytes: facts.stack_bytes(),
            status_lost: facts.status_lost,
            effective: facts.address(op),
        };
        inputs
            .entry(pos)
            .and_modify(|old| old.meet(input))
            .or_insert(input);
        if let Some(id) = caller
            && (op.is_call()
                || op.target(pc).is_some()
                || op.ends_block() && !matches!(op.name, "rts" | "rtl"))
        {
            calls[id].linear = false;
        }
        let sa1 = cart.mapper == "sa1";
        let held = facts
            .io
            .get(&0x2200)
            .is_none_or(|control| control & 0x20 != 0);
        super::hardware::track(sa1, &mut transfers, &mut edges, site, &mut facts, op, state);
        if sa1 && let Some(r) = super::hardware::sa1_access(cart, &mut facts, site, op, state) {
            edges.insert(Edge {
                source: site,
                target: cart.canonical(r.offset),
                kind: "data",
                evidence: r.kind,
            });
            ranges.insert(r);
        }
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
                schedule(Work {
                    pc: addr,
                    state: if base == 0x2203 {
                        State::emulation()
                    } else {
                        State::native()
                    },
                    facts: entry,
                    sample_next: None,
                    caller: None,
                });
            }
        }
        let mut edge = |target, kind, evidence| {
            edges.insert(Edge {
                source: site,
                target: if kind == "candidate"
                    || matches!(
                        evidence,
                        "ram_write" | "pointer_column" | "indexed_table" | "block_copy"
                    )
                    || kind == "data" && evidence == "pointer"
                {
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
        let (taken, compared) = facts.branch(op.name, state.c);
        // A single iteration cannot rule out a later exit after a loop join.
        let taken = if op.target(pc).is_some_and(|t| t < pc) && compared.is_none() {
            None
        } else {
            taken
        };
        let mut loaded = facts.load(cart, rom, op, state);
        facts.steps = facts.steps.saturating_add(1);
        let block = block_copy(cart, site, op, state, &facts);
        if let Some(r) = indexed(cart, site, op, state, &facts) {
            edge(cart.canonical(r.offset), "data", "indexed_table");
            if r.kind == "table" && r.width == 2 && matches!(op.name, "lda" | "ldx" | "ldy") {
                loaded = Some(Value::Table {
                    offset: r.offset,
                    count: (r.length / 2) as u8,
                });
            }
            ranges.insert(r);
        }
        let mut next = Work {
            pc: (pc & 0xff0000) | u32::from((pc as u16).wrapping_add(op.len as u16)),
            sample_next: None,
            state: facts.interpret(pc, site, op, state, loaded),
            facts,
            caller,
        };
        if let Some(r) = block {
            next.facts.copy(r.target.unwrap(), r.offset, r.length);
            edge(cart.canonical(r.offset), "data", "block_copy");
            ranges.insert(r);
        }
        let dispatch = next.facts.dispatch();
        let pushed = if returning {
            next.facts.stack_target(pc, op.name == "rtl")
        } else {
            None
        };
        if pushed.is_some()
            && let Some(id) = caller
        {
            calls[id].linear = false;
        }
        if let (Some(resume), Some((source, target, expected))) = (pushed, dispatch)
            && resume == expected
            && cart.offset(cart.project(resume, mmc)).is_some_and(|q| {
                !cart.header().contains(&q) && !cells[q].pointer && cells[q].size != Cell::OPERAND
            })
        {
            edge(resume, "return", "stack");
            edges.insert(Edge {
                source,
                target,
                kind: "call",
                evidence: "stack_call",
            });
            edges.insert(Edge {
                source,
                target: cart.project(resume, mmc),
                kind: "resume",
                evidence: "stack",
            });
            next.pc = resume;
            schedule(next);
            continue;
        }
        if returning && (pushed.is_none() || next.facts.pulled_link) {
            if let Some(id) = caller {
                let call = &calls[id];
                let short = call.long && op.name == "rts" && pc >> 16 == call.resume.pc >> 16;
                let resume = pushed.unwrap_or(call.resume.pc);
                if (call.long == (op.name == "rtl") || short)
                    && next.facts.balanced()
                    && (!next.facts.pulled_link || pushed.is_some())
                    && cart
                        .offset(cart.project(resume, mmc))
                        .is_some_and(|q| !cart.header().contains(&q))
                {
                    // Same-bank RTS pops the PC but leaves JSL's bank on the stack.
                    let mut returned = next.facts;
                    returned.resume(&call.resume.facts, short.then_some((pc >> 16) as u8));
                    edge(resume, "return", "stack");
                    let dest = cart.project(resume, mmc);
                    let confirmed = cart.offset(dest).is_some_and(|q| {
                        successors.get(&(pos, q)).is_some_and(|modes| {
                            observed_modes(*modes & cells[q].observed)
                                .any(|m| compatible(path_mode, m) && compatible(state, m))
                        })
                    });
                    edges.insert(Edge {
                        source: call.site,
                        target: dest,
                        kind: "resume",
                        evidence: if confirmed {
                            "observed_resume"
                        } else {
                            "stack"
                        },
                    });
                    let result = Work {
                        pc: resume,
                        sample_next: None,
                        state,
                        facts: returned,
                        caller: call.resume.caller,
                    };
                    if call.linear && pushed.is_none() && leaves.len() < 4096 {
                        leaves.insert((call.site, call.target), (id, result.clone()));
                    }
                    schedule(result);
                } else {
                    cells[pos].issue = Some("unmatched_return");
                    edge(call.resume.pc, "candidate", "unmatched_return");
                }
            }
            continue;
        }
        let mut targets = Vec::new();
        let pointer = pointer_span(pc, op, next.facts.x);
        let width = if op.addr == Addr::PointerLong { 3 } else { 2 };
        if let Some((addr, 1)) = pointer {
            for i in 0..width {
                if let Some(writer) = next.facts.writer(addr + i as u32) {
                    edge(writer, "pointer_source", "ram_write");
                }
            }
        }
        let reviewed = cart.review.targets.get(&pos).filter(|_| indirect);
        if let Some(dest) = pushed {
            targets.push(dest);
        } else if let Some(set) = reviewed {
            targets.extend(set);
        } else if indirect {
            let split = next
                .facts
                .split
                .filter(|part| op.addr != Addr::PointerX && usize::from(part.width) == width);
            let (slot, entries) = if let Some(part) = split {
                let count = usize::from(part.count);
                let cols = part.bases[..width]
                    .iter()
                    .map(|&addr| mapped(cart, &next.facts, addr, count))
                    .collect::<Option<Vec<_>>>();
                let mut entries = Vec::new();
                if let Some(cols) = cols {
                    for &p in &cols {
                        edge(cart.canonical(p), "data", "pointer_column");
                        cells[p].label = true;
                        for c in &mut cells[p..p + count] {
                            c.pointer = true;
                        }
                    }
                    for i in 0..count {
                        let bank = if width == 3 {
                            u32::from(rom[cols[2] + i]) << 16
                        } else {
                            pc & 0xff0000
                        };
                        entries.push(
                            bank | u32::from(u16::from_le_bytes([
                                rom[cols[0] + i],
                                rom[cols[1] + i],
                            ])),
                        );
                    }
                }
                (None, entries)
            } else if let Some(span) = pointer {
                pointers(cart, rom, pc, width, span, &next.facts)
            } else {
                (None, vec![])
            };
            if let Some((p, n)) = slot {
                edge(cart.canonical(p), "data", "pointer");

                ranges.insert(Range {
                    site,
                    offset: p,
                    length: n,
                    width,
                    kind: "pointers",
                    target: None,
                    sa1: next.facts.sa1,
                });
                for c in &mut cells[p..p + n] {
                    c.pointer = true;
                }
                cells[p].label = true;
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
            schedule(fall);
        }
        // An unordered multi-target trace does not pair a particular caller or
        // register file with any one destination. Those starts have their own seeds.
        let via_trace = indirect && targets.is_empty() && !multiple && witnessed.is_some();
        if via_trace {
            targets.extend(witnessed);
        }
        if targets.len() > 1 {
            let mut seen = BTreeSet::new();
            targets.retain(|t| seen.insert(*t));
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
            if indirect && !op.is_call() {
                incoming
                    .facts
                    .mark_dispatch(site, cart.project(target, mmc), next.pc);
            }
            // Revisit a dispatch loop only while a selector or a RAM fact changes.
            if matches!(op.addr, Addr::Rel | Addr::Rel16)
                && target < pc
                && dest <= pos
                && (dest..pos.min(dest + 64)).any(|i| {
                    cells[i].is_start() && matches!(rom[i], 0x20 | 0x22 | 0xfc | 0x7c | 0x6c | 0xdc)
                })
                && visited
                    .get(&(
                        target,
                        dest,
                        caller,
                        [next.state.e, next.state.m, next.state.x],
                        next.facts.turn,
                        capturing,
                        None,
                    ))
                    .is_some_and(|(_, old)| next.facts.changed_selector(old))
            {
                if remaining_paths == 0 || next.facts.turn >= 32 {
                    cells[pos].issue = Some("dispatch_path_limit");
                } else if remaining_steps == 0 || next.facts.steps >= 4096 {
                    cells[pos].issue = Some("dispatch_step_limit");
                } else if next.facts.written >= 65536 {
                    cells[pos].issue = Some("dispatch_write_limit");
                } else {
                    remaining_paths -= 1;
                    incoming.facts.turn += 1;
                }
            }
            if op.is_call() {
                // A recursive entry already on this path cannot prove a new return.
                let recursive = std::iter::successors(caller, |id| calls[*id].resume.caller)
                    .any(|id| calls[id].entry == dest);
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
                if let Some((id, result)) = leaves.get(&(site, target)) {
                    let previous = &calls[*id].resume;
                    if previous.state == next.state
                        && previous.pc == next.pc
                        && previous.facts == next.facts
                    {
                        schedule(Work {
                            caller,
                            ..result.clone()
                        });
                        continue;
                    }
                }
                let count = invocations
                    .entry((site, target, caller.map_or(pc, |id| calls[id].site)))
                    .or_default();
                if *count >= 64 {
                    edge(target, "candidate", "call_context_limit");
                    cells[pos].issue = Some("call_context_limit");
                    continue;
                }
                *count += 1;
                calls.push(Call {
                    entry: dest,
                    target,
                    linear: true,
                    site,
                    depth,
                    resume: next.clone(),
                    long: op.name == "jsl",
                });
                incoming.caller = Some(calls.len() - 1);
                incoming.facts.enter(next.pc, op.name == "jsl");
            }
            if !via_trace {
                edge(
                    target,
                    if op.is_call() { "call" } else { "branch" },
                    if pushed.is_some() {
                        "stack_target"
                    } else if reviewed.is_some() {
                        "review"
                    } else if indirect {
                        "pointer"
                    } else {
                        "direct"
                    },
                );
            }
            schedule(incoming);
        }
    }
    Ok(Discovery {
        successors,
        ranges,
        transfers,
        inputs,
        cells,
        edges,
        limited: false,
    })
}

// Only an indexed pointer is fetched in the program bank.
fn pointer_span(pc: u32, op: Op, x: Value) -> Option<(u32, u8)> {
    match op.addr {
        Addr::Pointer | Addr::PointerLong => Some((op.value, 1)),
        Addr::PointerX => {
            let (index, count) = match x {
                Value::Constant(n) => (n, 1),
                Value::Range {
                    start,
                    count,
                    stride: 2,
                } => (start, count),
                _ => return None,
            };
            Some((
                (pc & 0xff0000) | u32::from((op.value as u16).wrapping_add(index)),
                count,
            ))
        }
        _ => None,
    }
}

// A short target always retains PBR, even when its pointer is in another bank.
fn pointers(
    cart: &Cartridge,
    rom: &[u8],
    pc: u32,
    width: usize,
    (addr, count): (u32, u8),
    facts: &Facts,
) -> (Option<(usize, usize)>, Vec<u32>) {
    let bank = pc & 0xff0000;
    if count == 1
        && let Some(low) = facts.ram_value(addr, false)
    {
        let high = if width == 3 {
            let Some(b) = facts.ram_value(addr + 2, true) else {
                return (None, vec![]);
            };
            u32::from(b) << 16
        } else {
            bank
        };
        return (None, vec![high | u32::from(low)]);
    }
    let (p, n) = if count == 1
        && width == 2
        && let Some(Value::Table { offset, count }) = facts.symbolic(addr, false)
    {
        (offset, 2 * usize::from(count))
    } else {
        let bytes = width * usize::from(count);
        let Some(p) = mapped(cart, facts, addr, bytes) else {
            return (None, vec![]);
        };
        (p, bytes)
    };
    let targets = rom[p..p + n]
        .chunks_exact(width)
        .map(|b| {
            let pb = if width == 3 {
                u32::from(b[2]) << 16
            } else {
                bank
            };
            pb | u32::from(u16::from_le_bytes([b[0], b[1]]))
        })
        .collect();
    (Some((p, n)), targets)
}

// Only a contiguous mapping can back one stored range.
pub(super) fn mapped(cart: &Cartridge, f: &Facts, addr: u32, n: usize) -> Option<usize> {
    if addr > 0xffffff || n == 0 || n > 65536 || (addr as usize & 65535) + n > 65536 {
        return None;
    }
    let p = if let Some(p) = f.copied(addr, n) {
        p
    } else {
        let map = |a| cart.offset(cart.project(a, f.mmc));
        let p = map(addr)?;
        if map(addr + n as u32 - 1) != Some(p + n - 1) {
            return None;
        }
        p
    };
    (p % cart.bank_size() + n <= cart.bank_size()
        && (p + n <= cart.header().start || p >= cart.header().end))
        .then_some(p)
}

fn block_copy(cart: &Cartridge, site: u32, op: Op, s: State, f: &Facts) -> Option<Range> {
    if op.addr != Addr::Move || f.steps >= 4096 {
        return None;
    }
    let length = usize::from(f.accumulator(s)?) + 1;
    let (x, y) = (f.x.number()? as usize, f.y.number()? as usize);
    let delta = if op.name == "mvp" { length - 1 } else { 0 };
    let (x, y) = (x.checked_sub(delta)?, y.checked_sub(delta)?);
    if x.max(y) + length > if s.x? { 256 } else { 65536 } {
        return None;
    }
    let source = (op.value >> 8) << 16 | x as u32;
    let target = (op.value & 255) << 16 | y as u32;
    if !(0x7e0000..0x800000).contains(&target) || f.sa1 {
        return None;
    }
    Some(Range {
        site,
        offset: mapped(cart, f, source, length)?,
        length,
        width: 1,
        kind: "block_copy",
        target: Some(target),
        sa1: false,
    })
}

fn indexed(cart: &Cartridge, site: u32, op: Op, s: State, f: &Facts) -> Option<Range> {
    let width = if match op.name {
        "lda" | "adc" | "sbc" | "cmp" | "and" | "ora" | "eor" | "bit" => s.m?,
        "ldx" | "ldy" => s.x?,
        _ => return None,
    } {
        1
    } else {
        2
    };
    let (base, index) = match op.addr {
        Addr::Ax | Addr::Ay => (
            (u32::from(f.db?) << 16) | op.value,
            if op.addr == Addr::Ay { f.y } else { f.x },
        ),
        Addr::FarX => (op.value, f.x),
        _ => return None,
    };
    let Value::Range {
        start,
        count,
        stride,
    } = index
    else {
        return None;
    };
    let stride = usize::from(stride);
    if stride < width || count < 2 || stride > width && count < 3 {
        return None;
    }
    // A strided field establishes only the bytes up to its last read.
    let length = usize::from(count - 1) * stride + width;
    Some(Range {
        site,
        offset: mapped(cart, f, base + u32::from(start), length)?,
        length,
        width: stride,
        kind: if width == stride {
            "table"
        } else {
            "record_field"
        },
        target: None,
        sa1: f.sa1,
    })
}

// Recognise a counted span without unrolling thousands of writes. Each
// operation, including the back edge, must already have a proven boundary.
fn copy_loop(cart: &Cartridge, rom: &[u8], d: &Discovery, mut p: usize) -> Option<Range> {
    let start = p;
    let sa1 = d.cells[p].sa1;
    let read = |p: &mut usize| {
        let c = d.cells.get(*p)?;
        if !c.is_start() || c.sa1 != sa1 || *p / cart.bank_size() != start / cart.bank_size() {
            return None;
        }
        let s = d.inputs.get(p)?;
        let op = cpu::decode(&rom[*p..], s.state).ok()?;
        if op.len != usize::from(c.size) {
            return None;
        }
        *p += op.len;
        Some(op)
    };
    let init = read(&mut p)?;
    let (addr, inc, dec, cmp) = match (init.name, init.addr) {
        ("ldx", Addr::ImmX) => (Addr::Ax, "inx", "dex", "cpx"),
        ("ldy", Addr::ImmX) => (Addr::Ay, "iny", "dey", "cpy"),
        _ => return None,
    };
    let load = p;
    let input = d.inputs.get(&load)?;
    let width = if input.state.m? { 1 } else { 2 };
    let load_op = read(&mut p)?;
    if load_op.name != "lda" {
        return None;
    }
    let indexed = |a| a == addr || addr == Addr::Ax && a == Addr::FarX;
    if !indexed(load_op.addr) {
        return None;
    }
    let base = if load_op.addr == Addr::FarX {
        load_op.value
    } else {
        (u32::from(input.db?) << 16) | load_op.value
    };
    let mut store = read(&mut p)?;
    let transformed = matches!(store.name, "and" | "ora" | "eor") && store.addr == Addr::ImmM;
    if transformed {
        store = read(&mut p)?
    }
    if store.name != "sta" || !indexed(store.addr) && !matches!(store.addr, Addr::Abs | Addr::Far) {
        return None;
    }
    let target = if store.addr == Addr::FarX || store.addr == Addr::Far {
        Some(store.value)
    } else {
        input.db.map(|b| (u32::from(b) << 16) | store.value)
    };
    let step = read(&mut p)?;
    for _ in 1..width {
        if read(&mut p)?.name != step.name {
            return None;
        }
    }
    let (length, test) = if step.name == inc && init.value == 0 {
        let bound = read(&mut p)?;
        if bound.name != cmp || bound.addr != Addr::ImmX {
            return None;
        }
        (bound.value as usize, "bne")
    } else if step.name == dec && init.value < if input.state.x? { 128 } else { 32768 } {
        (init.value as usize + width, "bpl")
    } else {
        return None;
    };
    let pc = cart.canonical(p);
    let branch = read(&mut p)?;
    if branch.name != test
        || branch.target(pc) != Some(cart.canonical(load))
        || length % width != 0
        || length <= width
    {
        return None;
    }
    let offset = mapped(cart, &Facts::default(), base, length)?;
    if cart.mapper == "sa1" {
        return None;
    }
    Some(Range {
        site: cart.canonical(load),
        offset,
        length,
        width,
        kind: if transformed {
            "transformed_read"
        } else {
            "copy_loop"
        },
        target,
        sa1,
    })
}
