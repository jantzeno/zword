//! Reachable code only. In particular, a JSL can consume its return
//! address to find inline data, so never assume a call falls through.
use super::{
    BANK, Cartridge, HEADER,
    cpu::{self, Addr, State},
    mapping::canonical,
    trace,
};
use anyhow::Result;
use std::{collections::HashMap, path::Path};

#[derive(Clone, Copy, Default)]
pub(super) struct Cell {
    // Zero for unclassified bytes, 1..4 at starts, OPERAND for interiors.
    pub size: u8,
    pub state: State,
    pub observed: u8,
    pub label: bool,
    pub issue: Option<&'static str>,
    pub pointer: bool,
}

impl Cell {
    pub const OPERAND: u8 = 255;
    pub fn is_start(self) -> bool {
        (1..=4).contains(&self.size)
    }
}

pub(super) struct Discovery {
    pub cells: Vec<Cell>,
    pub limited: bool,
}

#[derive(Clone, Copy)]
struct Work {
    pc: u32,
    state: State,
    // Index of the call whose matching return would resume the caller.
    caller: Option<usize>,
}

struct Call {
    resume: Work,
    long: bool,
    depth: u8,
}

fn conflict(cells: &mut [Cell], pos: usize) {
    let mut start = pos;
    while cells[start].size == Cell::OPERAND {
        start -= 1;
    }
    let n = cells[start].size.max(1) as usize;
    if cells[start].observed == 0 {
        for c in &mut cells[start..start + n] {
            c.size = 0;
            c.issue = Some("conflicting_boundaries");
        }
    } else {
        cells[start].issue = Some("static_conflict_with_trace");
    }
}

pub(super) fn discover(cart: &Cartridge, rom: &[u8], trace: Option<&Path>) -> Result<Discovery> {
    let mut cells = vec![Cell::default(); rom.len()];
    if let Some(path) = trace {
        trace::apply(path, rom, &mut cells)?;
    }
    let mut work = Vec::new();
    for v in &cart.vectors {
        if !(0x8000..0xffc0).contains(&v.address) {
            continue;
        }
        let pc = u32::from(v.address);
        cells[pc as usize - BANK].label = true;
        let state = if v.emulation {
            State::emulation()
        } else {
            State::native()
        };
        work.push(Work {
            pc,
            state,
            caller: None,
        });
    }

    let mut calls: Vec<Call> = Vec::new();
    // Each invocation needs its own return path, even for a previously seen routine.
    let mut visited = HashMap::<(u32, Option<usize>), State>::new();
    // Trace starts are already reserved. Also visit those unreachable
    // from the vectors, without treating adjacent samples as successors.
    let mut observed = cells
        .iter()
        .enumerate()
        .filter(|(_, c)| c.observed != 0)
        .map(|(i, c)| Work {
            pc: canonical(i),
            state: c.state,
            caller: None,
        })
        .collect::<Vec<_>>()
        .into_iter();
    let mut budget = crate::discovery::DiscoveryLimits::default().max_candidates;
    while let Some(Work {
        pc,
        mut state,
        caller,
    }) = work.pop().or_else(|| observed.next())
    {
        if budget == 0 {
            return Ok(Discovery {
                cells,
                limited: true,
            });
        }
        budget -= 1;
        let Some(pos) = cart.offset(pc) else { continue };
        if HEADER.contains(&pos) {
            continue;
        }
        if cells[pos].observed != 0 {
            state = cells[pos].state;
        }
        if let Some(old) = visited.get_mut(&(pc, caller)) {
            if !old.merge(state) {
                continue;
            }
            state = *old;
        } else {
            visited.insert((pc, caller), state);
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
        if pos % BANK + op.len > BANK || (pos < HEADER.start && end > HEADER.start) {
            cells[pos].issue = Some("mapping_boundary");
            continue;
        }
        if cells[pos].is_start() {
            if cells[pos].size as usize != op.len {
                conflict(&mut cells, pos);
                continue;
            }
        } else if let Some(hit) = (pos + 1..end)
            .find(|&i| cells[i].size != 0 || cells[i].issue == Some("conflicting_boundaries"))
        {
            conflict(&mut cells, hit);
            cells[pos].issue = Some("conflicting_boundaries");
            continue;
        } else {
            cells[pos].state = state;
            cells[pos].size = op.len as u8;
            cells[pos].issue = None;
            for c in &mut cells[pos + 1..end] {
                c.size = Cell::OPERAND;
            }
        }

        let next = Work {
            pc: (pc & 0xff0000) | u32::from((pc as u16).wrapping_add(op.len as u16)),
            state: state.after(op),
            caller,
        };
        if matches!(op.name, "rts" | "rtl") {
            if let Some(id) = caller {
                let call = &calls[id];
                if call.long == (op.name == "rtl") {
                    work.push(Work {
                        state,
                        ..call.resume
                    });
                } else {
                    cells[pos].issue = Some("unmatched_return");
                }
            }
            continue;
        }
        if matches!(op.addr, Addr::PointerX | Addr::Pointer | Addr::PointerLong) {
            cells[pos].issue = Some("indirect_transfer");
            // Only mark a backed pointer at the operand, never guess the
            // extent of an indexed table or follow an unknown index.
            let base = if op.addr == Addr::PointerX {
                pc & 0xff0000
            } else {
                0
            };
            if let Some(p) = cart.offset(base | op.value) {
                let n = if op.addr == Addr::PointerLong { 3 } else { 2 };
                if p % BANK + n <= BANK {
                    for c in &mut cells[p..p + n] {
                        c.pointer = true;
                    }
                    cells[p].label = true;
                }
            }
            continue;
        }
        if !op.ends_block() && !op.is_call() {
            work.push(next);
        }
        if let Some(target) = op.target(pc).filter(|_| op.name != "per") {
            let Some(dest) = cart.offset(target).filter(|i| !HEADER.contains(i)) else {
                cells[pos].issue = Some("unmapped_target");
                continue;
            };
            cells[dest].label = true;
            let caller = if op.is_call() {
                let depth = caller.map_or(1, |id| calls[id].depth + 1);
                if depth > 32 {
                    cells[pos].issue = Some("call_depth_limit");
                    continue;
                }
                calls.push(Call {
                    depth,
                    resume: next,
                    long: op.name == "jsl",
                });
                Some(calls.len() - 1)
            } else {
                caller
            };
            work.push(Work {
                pc: target,
                state,
                caller,
            });
        }
    }
    Ok(Discovery {
        cells,
        limited: false,
    })
}
