//! SNES routine graphs retain the processor state and reviewed names with
//! the graph pin. Rendering a pin never consults a newer analysis.
use super::{Index, Subject, Value, endpoints, label};
use crate::{
    analysis::{
        AnalysisStatus, Block, BoundaryConfidence, FunctionGraph, InstructionRecord, Limits,
        RecordBytes, Successors,
    },
    decomp_store::{self, SavedDecompilation},
    ir::{self, FunctionIr, LiftStatus},
    lookup::{QuickDecompilation, QuickGraph},
    snes::{cpu, discovery::Inputs, gsu, spc},
    ssa, store,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

mod effects;
mod render;
mod special;

const VERSION: u8 = 8;

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EntryMode {
    Emulation,
    M8x8,
    M8x16,
    M16x8,
    M16x16,
}

impl std::str::FromStr for EntryMode {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        serde_json::from_value(serde_json::json!(s))
            .context("expected emulation, m8x8, m8x16, m16x8 or m16x16")
    }
}
impl EntryMode {
    fn state(self) -> cpu::State {
        match self {
            Self::Emulation => cpu::State::emulation(),
            Self::M8x8 => cpu::State::observed(false, 48),
            Self::M8x16 => cpu::State::observed(false, 32),
            Self::M16x8 => cpu::State::observed(false, 16),
            Self::M16x16 => cpu::State::observed(false, 0),
        }
    }
}
const MAX_INSNS: usize = 4096;

#[derive(Clone, Copy, Default, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Style {
    #[default]
    Structured,
    Instruction,
}
impl std::str::FromStr for Style {
    type Err = anyhow::Error;
    fn from_str(text: &str) -> Result<Self> {
        match text {
            "structured" => Ok(Self::Structured),
            "instruction" => Ok(Self::Instruction),
            _ => anyhow::bail!("expected structured or instruction for snes_style"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Snapshot {
    profile: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mode: Option<EntryMode>,
    revision: u64,
    style: Style,
    sites: BTreeMap<u64, Site>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Summary {
    inputs: Vec<String>,
    writes: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Site {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    summary: Option<Summary>,
    input: Inputs,
    fx: Option<gsu::Mode>,
    name: String,
    comment: Option<String>,
    register: Option<String>,
    data_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    indexed: Option<(u32, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dispatch: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    calls: BTreeSet<u64>,
    targets: BTreeMap<u64, String>,
    next: Option<u64>,
    problem: Option<String>,
    delay: bool,
    notes: Vec<String>,
    observed: bool,
}

impl Site {
    fn single(&self) -> Option<(u64, &str)> {
        if self.targets.len() != 1
            || matches!(
                self.problem.as_deref(),
                Some("indirect_transfer" | "pointer_location")
            )
        {
            return None;
        }
        self.targets
            .first_key_value()
            .map(|(&a, n)| (a, n.as_str()))
    }
}

impl Index {
    // Only summarize straight-line leaves ending in the matching return.
    // The call frame itself is a memory write even for register-only leaves.
    fn leaf(&self, mut p: usize, caller: u8) -> Option<Summary> {
        use ssa::Variable;
        let spc = self.cart.spc.is_some();
        let ret = if spc {
            0x6f
        } else {
            match caller {
                0x20 => 0x60,
                0x22 => 0x6b,
                _ => return None,
            }
        };
        let mut inputs = BTreeSet::new();
        let mut writes = BTreeSet::new();
        for _ in 0..32 {
            let cell = self.code.cells.get(p)?;
            if !cell.is_start() || cell.issue.is_some() || cell.gsu.is_some() {
                return None;
            }
            let b = self.rom.get(p..p + usize::from(cell.size))?;
            if b[0] == ret {
                let names = |set: BTreeSet<Variable>| {
                    set.into_iter()
                        .filter_map(|v| match v {
                            Variable::Register { root } => Some(root),
                            Variable::Memory => Some("memory".into()),
                            _ => None,
                        })
                        .collect()
                };
                return Some(Summary {
                    inputs: names(inputs),
                    writes: names(writes),
                });
            }
            let site = Site {
                input: *self.code.inputs.get(&p)?,
                ..Default::default()
            };
            let rec = InstructionRecord {
                address: self.cart.canonical(p).into(),
                size: b.len() as u32,
                bytes: RecordBytes::new(b),
                text: String::new(),
                flow: "next".into(),
                successors: Successors::new(),
                thumb_it: None,
                jump_table: None,
                go_call: None,
                pe_import: None,
                xbe_kernel_import: None,
            };
            let op = if spc {
                special::spc(&rec, &site)
            } else {
                effects::cpu(&rec, &site)
            }
            .ok()?;
            if op.ir.status != LiftStatus::Exact
                || op.statement.stack
                || op.statement.condition.is_some()
            {
                return None;
            }
            let mut changed = vec![];
            for effect in op.ir.effects {
                if !matches!(effect, ir::Effect::Write { .. }) {
                    return None;
                }
                let (reads, w) = ssa::effect_variables(&effect, ir::IR_SCHEMA_VERSION)?;
                inputs.extend(reads.difference(&writes).cloned());
                changed.extend(w);
            }
            writes.extend(changed);
            p += b.len();
        }
        None
    }

    fn routine(&self, start: usize, style: Style) -> Result<(FunctionGraph, Snapshot)> {
        let pc = |p| u64::from(self.cart.canonical(p));
        let entry = pc(start);
        let mut sites = BTreeMap::new();
        let mut targets = BTreeSet::new();
        let mut positions = self
            .owners
            .iter()
            .filter_map(|(&p, &f)| (f == Some(start) && self.visible(p)).then_some(p))
            .collect::<Vec<_>>();
        ensure!(
            (1..=MAX_INSNS).contains(&positions.len()),
            "expected 1 to {MAX_INSNS} reachable instructions"
        );
        positions.sort_by_key(|&p| (p != start, p));
        let mut outgoing = BTreeMap::<usize, Vec<_>>::new();
        for e in &self.code.edges {
            if self.source_visible(e)
                && let Some(p) = self.offset(e.source.into())
                && self.owner(p) == Some(start)
            {
                outgoing.entry(p).or_default().push(e);
            }
        }
        let mut leaders = BTreeSet::from([entry]);
        let mut records = Vec::new();
        for p in positions {
            let c = self.code.cells[p];
            let address = pc(p);
            let mut site = Site {
                name: self.name(p),
                comment: self.cart.review.comments.get(&p).cloned(),
                input: self.code.inputs.get(&p).copied().unwrap_or(Inputs {
                    state: c.state,
                    ..Default::default()
                }),
                fx: c.gsu,
                observed: c.observed != 0,
                problem: c.issue.map(str::to_owned),
                ..Default::default()
            };
            let mut successors = Successors::new();
            let mut call = false;
            let mut returned = false;
            let mut regs = BTreeSet::new();
            let mut notes = BTreeSet::new();
            let asset_notes = |notes: &mut BTreeSet<String>, q: usize| {
                for (key, (base, len, _, _)) in &self.cart.review.assets {
                    if notes.len() >= 8 {
                        break;
                    }
                    if (*base..*base + *len).contains(&q) {
                        notes.insert(format!("asset {key} + 0x{:X}", q - *base));
                    }
                }
            };
            for e in outgoing.remove(&p).unwrap_or_default() {
                if e.kind == "pointer_source" {
                    if let Some(q) = self.cart.offset(e.target)
                        && self.code.cells[q].is_start()
                    {
                        notes.insert(format!("pointer written at {}", self.name(q)));
                    }
                    continue;
                }
                if e.kind == "dsp_write" {
                    let name = match e.target {
                        0x5d => "DIR".into(),
                        n if n & 15 == 4 => format!("SRCN{}", n >> 4),
                        n => format!("0x{n:02X}"),
                    };
                    notes.insert(format!("DSP {name}"));
                    continue;
                }
                if e.evidence == "hdma_table" {
                    notes.insert(format!("HDMA table 0x{:06X}", e.target));
                }
                if e.evidence == "dma_source" {
                    notes.insert(format!("DMA source 0x{:06X}", e.target));
                    if let Some(q) = self.cart.offset(e.target) {
                        asset_notes(&mut notes, q);
                    }
                    for t in self
                        .code
                        .transfers
                        .iter()
                        .filter(|t| t.pc == e.source && t.source == e.target && !t.reverse)
                        .take(8)
                    {
                        if let Some(n) = t.count {
                            notes.insert(format!(
                                "DMA{} mode {} · {n} bytes · step {}",
                                t.channel, t.mode, t.step
                            ));
                        }
                    }
                    continue;
                }
                if e.kind == "hardware" {
                    if matches!(e.evidence, "dma_write" | "hdma_write") {
                        let name = self
                            .cart
                            .register(e.target)
                            .unwrap_or_else(|| format!("0x{:04X}", e.target));
                        let channel = if e.evidence == "hdma_write" {
                            "HDMA"
                        } else {
                            "DMA"
                        };
                        notes.insert(format!("{channel} destination {name}"));
                    } else if (self.cart.spc.is_some()
                        || site
                            .input
                            .effective
                            .is_some_and(|pc| pc & 0xffff == e.target))
                        && matches!(e.evidence, "read" | "write" | "read_write")
                        && let Some(name) = self.cart.register(e.target)
                    {
                        regs.insert(name);
                    }
                    continue;
                }
                if e.kind == "candidate" {
                    site.problem.get_or_insert(e.evidence.into());
                    continue;
                }
                if e.kind == "return" {
                    returned = true;
                    continue;
                }
                if !matches!(
                    e.kind,
                    "next" | "branch" | "resume" | "call" | "launch" | "sa1_launch" | "data"
                ) {
                    continue;
                }
                let Some((_, q)) = endpoints(&self.cart, e) else {
                    if e.kind != "data" {
                        site.problem.get_or_insert("unmapped successor".into());
                    }
                    continue;
                };
                let dest = pc(q);
                match e.kind {
                    "data" => {
                        asset_notes(&mut notes, q);
                        if matches!(e.evidence, "pointer" | "pointer_column") {
                            let name = self
                                .cart
                                .review
                                .names
                                .get(&q)
                                .cloned()
                                .unwrap_or_else(|| format!("data_{q:06X}"));
                            notes.insert(format!("pointer source {name}"));
                        }
                        if site.input.effective == Some(e.target) {
                            site.data_label = Some(
                                self.cart
                                    .review
                                    .names
                                    .get(&q)
                                    .cloned()
                                    .unwrap_or_else(|| format!("data_{q:06X}")),
                            );
                        }
                        continue;
                    }
                    "launch" | "sa1_launch" => {
                        notes.insert(format!(
                            "launch {} {}",
                            if e.kind == "launch" {
                                "Super FX"
                            } else {
                                "SA-1"
                            },
                            self.name(q)
                        ));
                        continue;
                    }
                    "call" => {
                        call = true;
                        site.calls.insert(dest);
                        if c.gsu.is_none() && site.targets.is_empty() {
                            site.summary = self.leaf(q, self.rom[p]);
                        }
                        targets.insert(dest);
                        site.targets.insert(dest, self.name(q));
                        continue;
                    }
                    "resume" if c.gsu.is_some() => {}
                    "next" | "resume" => {
                        site.delay |= e.evidence == "gsu_delay";
                        if site.next.replace(dest).is_some_and(|v| v != dest) {
                            site.problem = Some("multiple continuations".into());
                        }
                    }
                    _ => {
                        site.targets.insert(dest, self.name(q));
                        leaders.insert(dest);
                    }
                }
                if self.owner(q) == Some(start) && self.visible(q) {
                    successors.push(dest);
                } else {
                    site.problem
                        .get_or_insert("successor outside routine".into());
                }
            }
            if regs.len() == 1 {
                site.register = regs.pop_first();
            }
            let size = usize::from(c.size);
            let b = &self.rom[p..p + size];
            let (text, flow) = if let Some(mode) = c.gsu {
                let op =
                    gsu::decode(b, mode).map_err(|_| anyhow::anyhow!("invalid Super FX state"))?;
                (
                    op.text(),
                    if call {
                        "call"
                    } else if returned {
                        "return"
                    } else if op.code == 0 {
                        "trap"
                    } else if matches!(op.code, 6..=15 | 0x3c) {
                        "conditional_branch"
                    } else if site.delay {
                        "branch"
                    } else {
                        "next"
                    },
                )
            } else if self.cart.spc.is_some() {
                let op = spc::decode(b, p as u16)
                    .map_err(|_| anyhow::anyhow!("invalid SPC instruction"))?;
                (
                    op.text,
                    if op.call {
                        "call"
                    } else if matches!(b[0], 0x6f | 0x7f) {
                        "return"
                    } else if matches!(b[0], 0x0f | 0xef | 0xff) {
                        "trap"
                    } else if matches!(b[0], 0x5f | 0x1f | 0x2f) {
                        "branch"
                    } else if op.target.is_some() {
                        "conditional_branch"
                    } else {
                        "next"
                    },
                )
            } else {
                let op = cpu::decode(b, site.input.state)
                    .map_err(|_| anyhow::anyhow!("unresolved instruction width at {address:#x}"))?;
                if op.addr == cpu::Addr::PointerX && site.single().is_none() {
                    let base = (pc(p) as u32 & 0xff0000) | op.value;
                    if let Some(q) = self.cart.offset(base)
                        && self.code.cells[q].pointer
                        && !self.code.cells[q].is_start()
                    {
                        let name = self
                            .cart
                            .review
                            .names
                            .get(&q)
                            .cloned()
                            .unwrap_or_else(|| format!("data_{q:06X}"));
                        site.dispatch = Some(format!("bank(PBR, read16({name} + X))"));
                    }
                } else if op.addr == cpu::Addr::Pointer {
                    site.dispatch = Some(format!("bank(PBR, read16(0x{:04X}))", op.value));
                } else if op.addr == cpu::Addr::PointerLong {
                    site.dispatch = Some(format!("read24(0x{:04X})", op.value));
                }
                let base = match op.addr {
                    cpu::Addr::Ax | cpu::Addr::Ay => {
                        site.input.db.map(|bank| (u32::from(bank) << 16) | op.value)
                    }
                    cpu::Addr::FarX => Some(op.value),
                    _ => None,
                };
                if let Some(pc) = base
                    && let Some(q) = self.cart.offset(pc)
                    && self.code.cells[q].size == 0
                {
                    asset_notes(&mut notes, q);
                    site.indexed = Some((
                        pc,
                        self.cart
                            .review
                            .names
                            .get(&q)
                            .cloned()
                            .unwrap_or_else(|| format!("data_{q:06X}")),
                    ));
                }
                (
                    op.text(None),
                    if call || op.is_call() {
                        "call"
                    } else if matches!(op.name, "rts" | "rtl")
                        && !site.targets.is_empty()
                        && !returned
                    {
                        "branch"
                    } else if matches!(op.name, "rti" | "rts" | "rtl") {
                        "return"
                    } else if matches!(op.name, "stp" | "brk" | "cop") {
                        "trap"
                    } else if op.ends_block() {
                        "branch"
                    } else if op.addr == cpu::Addr::Rel {
                        "conditional_branch"
                    } else {
                        "next"
                    },
                )
            };
            site.notes = notes.into_iter().collect();
            successors.sort_unstable();
            successors.dedup();
            if !matches!(flow, "return" | "trap") && successors.is_empty() {
                site.problem.get_or_insert("unresolved successor".into());
            }
            if flow != "next" || site.problem.is_some() {
                leaders.extend(successors.iter().copied());
            }
            records.push(InstructionRecord {
                address,
                size: size as u32,
                bytes: RecordBytes::new(b),
                text,
                flow: flow.into(),
                successors,
                thumb_it: None,
                jump_table: None,
                go_call: None,
                pe_import: None,
                xbe_kernel_import: None,
            });
            sites.insert(address, site);
        }
        // A Super FX transfer always executes its slot before either exit.
        if self.gsu {
            let indices = records
                .iter()
                .enumerate()
                .map(|(i, r)| (r.address, i))
                .collect::<BTreeMap<_, _>>();
            for i in 0..records.len() {
                let site = &sites[&records[i].address];
                if !site.delay {
                    continue;
                }
                let Some(slot) = site.next.filter(|slot| indices.contains_key(slot)) else {
                    continue;
                };
                let j = indices[&slot];
                let exits = std::mem::take(&mut records[i].successors);
                records[i].successors.push(slot);
                for exit in exits {
                    if exit != slot {
                        records[j].successors.push(exit);
                    }
                }
                records[j].successors.sort_unstable();
                records[j].successors.dedup();
                let delay = sites.get_mut(&slot).unwrap();
                if delay.problem.as_deref() == Some("unresolved successor") {
                    delay.problem = None;
                }
            }
        }
        let mut blocks = Vec::<Block>::new();
        let count = records.len();
        for record in records {
            let continue_block = blocks.last().is_some_and(|b| {
                let last = b.instructions.last().unwrap();
                !leaders.contains(&record.address)
                    && last.flow == "next"
                    && last.successors.as_slice() == [record.address]
                    && last.address + u64::from(last.size) == record.address
                    && b.instructions.len() < 128
            });
            if !continue_block {
                blocks.push(Block {
                    start: record.address,
                    instructions: Vec::new(),
                    successors: Successors::new(),
                });
            }
            let block = blocks.last_mut().unwrap();
            block.successors = record.successors.clone();
            block.instructions.push(record);
        }
        let architecture = super::architecture(&self.cart, self.gsu, self.sa1);
        let revision = self.cart.review.revision;
        let graph = FunctionGraph {
            schema_version: 2,
            stage: "reachable_disassembly".into(),
            format: "snes".into(),
            architecture: architecture.into(),
            arm_mode: None,
            entry,
            limits: Limits {
                max_instructions: MAX_INSNS,
                max_blocks: MAX_INSNS,
            },
            status: AnalysisStatus::Partial,
            boundary_confidence: BoundaryConfidence::Inferred,
            instruction_count: count,
            blocks,
            exception_cleanup: None,
            call_targets: targets.into_iter().collect(),
            warnings: vec![format!(
                "SNES {architecture} profile {VERSION}, review revision {revision}. Boundaries are inferred."
            )],
        };
        Ok((
            graph,
            Snapshot {
                profile: VERSION,
                mode: None,
                revision,
                style,
                sites,
            },
        ))
    }

    pub(crate) fn quick(
        mut self,
        root: &Path,
        subject: &Subject,
        style: Style,
        mode: Option<EntryMode>,
    ) -> Result<Option<(Value, QuickDecompilation)>> {
        let Some(start) = (match subject {
            Subject::Address(a) => self.offset(*a).and_then(|i| self.owner(i)),
            Subject::Name(n) => self
                .entries()
                .find(|&p| self.name(p) == *n || label(p) == *n),
        })
        .filter(|&i| self.visible(i)) else {
            return Ok(None);
        };
        if let Some(mode) = mode {
            ensure!(
                !self.gsu && self.cart.spc.is_none(),
                "snes_mode requires a 65C816 or SA-1 routine"
            );
            let code = crate::snes::discovery::focused(
                &self.cart,
                &self.rom,
                &self.code,
                start,
                mode.state(),
            )?;
            let mut selected = Index::from_code(&self.id, self.cart, code);
            selected.rom = self.rom;
            selected.sa1 = self.sa1;
            ensure!(
                selected.owner(start) == Some(start),
                "entry mode conflicts with the recorded boundaries"
            );
            self = selected;
        }
        let (graph, mut snapshot) = self.routine(start, style)?;
        snapshot.mode = mode;
        let entry = graph.entry;
        let saved = store::save_snes_function(root, &self.id, &graph, &snapshot)
            .context("saving SNES routine")?;
        let pin = compile(root, &self.id, &saved.artifact_id, &graph, &snapshot)?;
        let page = decomp_store::read_decompilation_page(
            root,
            &self.id,
            entry,
            &pin.artifact_id,
            0,
            decomp_store::MAX_DECOMPILATION_PAGE_LINES,
        )?;
        let mut row = self.row(start);
        if let Some(mode) = mode {
            row["snes_mode"] = serde_json::json!(mode);
        }
        row["snes_style"] = serde_json::json!(style);
        row["snes_profile"] = serde_json::json!(VERSION);
        row["revision"] = serde_json::json!(snapshot.revision);
        Ok(Some((
            row,
            QuickDecompilation {
                binary_id: self.id.clone(),
                address: entry,
                graph: QuickGraph {
                    artifact_id: saved.artifact_id,
                    status: saved.status,
                    analyzer_version: saved.analyzer_version,
                    instruction_count: saved.instruction_count,
                    block_count: saved.block_count,
                    cached: false,
                    unapplied_relocations: None,
                    unread_imports: None,
                },
                decompilation: page,
                decompilation_cached: false,
                next: "read_decompilation",
            },
        )))
    }
}

pub fn replay(
    root: &Path,
    id: &str,
    pin: &str,
    graph: &FunctionGraph,
) -> Result<Option<SavedDecompilation>> {
    if graph.format != "snes" {
        return Ok(None);
    }
    let Some(snapshot) = store::snes_snapshot(root, id, graph.entry, pin)? else {
        return Ok(None);
    };
    if snapshot.profile < VERSION
        && let Some(saved) = crate::decomp_store::cached_decompilation(root, id, graph.entry, pin)?
    {
        return Ok(Some(saved));
    }
    Ok(Some(compile(root, id, pin, graph, &snapshot)?))
}

fn compile(
    root: &Path,
    id: &str,
    pin: &str,
    g: &FunctionGraph,
    s: &Snapshot,
) -> Result<SavedDecompilation> {
    ensure!(
        (2..=VERSION).contains(&s.profile)
            && s.sites.len() == g.instruction_count
            && (1..=MAX_INSNS).contains(&s.sites.len())
            && g.blocks.iter().map(|b| b.instructions.len()).sum::<usize>() == g.instruction_count
            && s.sites.contains_key(&g.entry),
        "invalid SNES graph context"
    );
    let mut ir = FunctionIr {
        schema_version: ir::IR_SCHEMA_VERSION,
        source_schema_version: g.schema_version,
        entry: g.entry,
        status: g.status,
        boundary_confidence: g.boundary_confidence,
        blocks: vec![],
        exact_count: 0,
        partial_count: 0,
        opaque_count: 0,
        lift_coverage: vec![],
    };
    let mut statements = BTreeMap::new();
    for block in &g.blocks {
        let mut instructions = vec![];
        for record in &block.instructions {
            let site = s
                .sites
                .get(&record.address)
                .context("missing processor state")?;
            ensure!(
                record.size > 0
                    && record.size <= 4
                    && record.bytes.byte_len() == record.size as usize
                    && site.name.len() <= 64
                    && site.targets.len() <= 256
                    && site
                        .fx
                        .is_none_or(|m| m.alt < 4 && m.source < 16 && m.dest < 16),
                "invalid SNES instruction context"
            );
            let op = match g.architecture.as_str() {
                "65c816" | "sa1" => effects::cpu(record, site),
                "superfx" => special::fx(record, site),
                "spc700" => special::spc(record, site),
                _ => anyhow::bail!("unknown SNES processor"),
            }?;
            match op.ir.status {
                LiftStatus::Exact => ir.exact_count += 1,
                LiftStatus::Partial => ir.partial_count += 1,
                LiftStatus::Opaque => ir.opaque_count += 1,
            }
            instructions.push(op.ir);
            statements.insert(record.address, op.statement);
        }
        ir.blocks.push(ir::IrBlock {
            start: block.start,
            successors: block.successors.to_vec(),
            instructions,
        });
    }
    let ssa = ssa::build_ssa(&ir);
    let (doc, origins) = render::render(g, s, &ir, &ssa, statements)?;
    decomp_store::save_snes(root, id, pin, &ir, &ssa, &doc, &origins)
}

// Historical graph pins lack machine state. Only infer immediate widths
// that the original instruction bytes establish independently.
pub(crate) fn lift(record: &InstructionRecord) -> ir::InstructionIr {
    use ir::{Effect, LiftStatus, Location, RegisterSlice};
    let mut out = ir::opaque(record, "unmodeled 65C816 effects");
    let b = record.bytes.as_slice();
    let root = match b.first() {
        Some(0xa9) => "A",
        Some(0xa2) => "X",
        Some(0xa0) => "Y",
        _ => return out,
    };
    if let [_, lo, hi @ ..] = b
        && hi.len() <= 1
    {
        let bits = if hi.is_empty() { 8 } else { 16 };
        out.status = LiftStatus::Partial;
        out.effects = vec![
            Effect::Write {
                destination: Location::Register {
                    slice: RegisterSlice {
                        root: root.into(),
                        low_bit: 0,
                        bits,
                    },
                },
                value: ir::Value::Constant {
                    bits: bits.into(),
                    value: u16::from_le_bytes([*lo, hi.first().copied().unwrap_or(0)]).into(),
                },
                zero_extend_upper: root != "A" && bits == 8,
            },
            Effect::Opaque {
                reason: "status flags omitted".into(),
            },
        ];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{BinaryOp, Effect, Location, MipsPredicate, SelectCondition, Value};

    fn record(bytes: &[u8]) -> InstructionRecord {
        InstructionRecord {
            address: 0x8000,
            size: bytes.len() as u32,
            bytes: RecordBytes::new(bytes),
            text: "synthetic".into(),
            flow: "next".into(),
            successors: Successors::new(),
            thumb_it: None,
            jump_table: None,
            go_call: None,
            pe_import: None,
            xbe_kernel_import: None,
        }
    }

    #[test]
    fn snes_lifts_all_opcode_slots_or_reports_gaps() {
        for code in 0..=255u8 {
            let b = [code, 0x84, 0x12, 0x7e];
            let mut site = Site::default();
            site.input.decimal = Some(false);
            site.input.db = Some(0);
            for mx in [0, 16, 32, 48] {
                site.input.state = cpu::State::observed(false, mx);
                let op = cpu::decode(&b, site.input.state).unwrap();
                let lifted = effects::cpu(&record(&b[..op.len]), &site).unwrap();
                assert!(
                    !lifted.statement.code.is_empty() && !lifted.statement.opaque,
                    "{code:02x} {mx}"
                );
                assert!(
                    op.name == "nop" || !lifted.ir.effects.is_empty(),
                    "{code:02x}"
                );
            }
            let op = spc::decode(&b, 0x8000).unwrap();
            let lifted = special::spc(&record(&b[..op.len]), &site).unwrap();
            assert!(
                !lifted.statement.code.is_empty() && !lifted.statement.opaque,
                "SPC {code:02x}"
            );
            for alt in 0..4 {
                let mode = gsu::Mode {
                    alt,
                    ..Default::default()
                };
                site.fx = Some(mode);
                let op = gsu::decode(&b, mode).unwrap();
                let lifted = special::fx(&record(&b[..op.len]), &site).unwrap();
                assert!(
                    !lifted.statement.code.is_empty() && !lifted.statement.opaque,
                    "GSU {code:02x}"
                );
            }
        }
    }

    fn eval(v: &Value, a: u64, c: u64) -> u64 {
        let get = |v| eval(v, a, c);
        match v {
            Value::Constant { value, .. } => *value,
            Value::Read { location } => match &**location {
                Location::Register { slice } => match slice.root.as_str() {
                    "A" => a,
                    "C" => c,
                    _ => unreachable!(),
                },
                _ => unreachable!(),
            },
            Value::Extend { value, .. } => get(value),
            Value::Binary {
                op,
                left,
                right,
                bits,
            } => {
                let (x, y) = (get(left), get(right));
                let n = match op {
                    BinaryOp::Add => x + y,
                    BinaryOp::And => x & y,
                    BinaryOp::Xor => x ^ y,
                    _ => unreachable!(),
                };
                n & ((1u64 << bits) - 1)
            }
            Value::Select {
                condition:
                    SelectCondition::Compare {
                        predicate,
                        operands,
                    },
                when_true,
                when_false,
                ..
            } => {
                let same = get(&operands[0]) == get(&operands[1]);
                get(if same == matches!(predicate, MipsPredicate::Eq) {
                    when_true
                } else {
                    when_false
                })
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn snes_stack_pages_and_sound_branches_preserve_known_effects() {
        let mut site = Site::default();
        for emulated in [true, false] {
            site.input.state = cpu::State::observed(emulated, 48);
            for opcode in [0x08, 0x28, 0x48, 0x68] {
                let saved = effects::cpu(&record(&[opcode]), &site).unwrap();
                assert_eq!(saved.ir.status, LiftStatus::Exact);
                assert!(saved.ir.effects.iter().any(|e|matches!(e,Effect::Write{destination:Location::Register{slice},..} if slice.root=="S" && slice.bits==if emulated{8}else{16})));
            }
        }
        site.targets.insert(0x8000, "repeat".into());
        site.next = Some(0x8002);
        let lowered = special::spc(&record(&[0xfe, 0xfe]), &site).unwrap();
        assert_eq!(lowered.ir.status, LiftStatus::Exact);
        assert!(matches!(
            lowered.ir.effects.as_slice(),
            [Effect::Write { .. }, Effect::Branch { .. }]
        ));
        for code in [0x1a, 0x3a, 0x5a, 0x7a, 0x9a, 0xba, 0xda] {
            assert_eq!(
                special::spc(&record(&[code, 0x20]), &site)
                    .unwrap()
                    .ir
                    .status,
                LiftStatus::Exact
            );
            assert_eq!(
                special::spc(&record(&[code, 0xef]), &site)
                    .unwrap()
                    .ir
                    .status,
                LiftStatus::Partial
            );
        }
    }

    #[test]
    fn snes_binary_adc_sbc_flags_match_signed_and_unsigned_results() {
        for bits in [8, 16] {
            let mut site = Site::default();
            site.input.decimal = Some(false);
            site.input.state = cpu::State::observed(false, if bits == 8 { 32 } else { 0 });
            let sign = 1i64 << (bits - 1);
            let values = [0, 1, sign - 1, sign, sign + 1, 2 * sign - 1];
            let signed = |x: i64| if x >= sign { x - 2 * sign } else { x };
            for op in [0x69, 0xe9] {
                for b in values {
                    let bytes = [op, b as u8, (b >> 8) as u8];
                    let lifted = effects::cpu(&record(&bytes[..1 + bits / 8]), &site).unwrap();
                    assert_eq!(lifted.ir.effects.len(), 5);
                    for a in values {
                        for c in [0, 1] {
                            let calc = |x, y| if op == 0x69 { x + y + c } else { x - y + c - 1 };
                            let result = calc(a, b);
                            let low = result & (sign * 2 - 1);
                            let overflow = !(-sign..sign).contains(&calc(signed(a), signed(b)));
                            for effect in &lifted.ir.effects {
                                let Effect::Write {
                                    destination: Location::Register { slice },
                                    value,
                                    ..
                                } = effect
                                else {
                                    panic!()
                                };
                                let expected = match slice.root.as_str() {
                                    "A" => low as u64,
                                    "N" => (low >= sign) as u64,
                                    "Z" => (low == 0) as u64,
                                    "C" => {
                                        (if op == 0x69 {
                                            result >= sign * 2
                                        } else {
                                            result >= 0
                                        }) as u64
                                    }
                                    "V" => overflow as u64,
                                    _ => unreachable!(),
                                };
                                assert_eq!(
                                    eval(value, a as u64, c as u64),
                                    expected,
                                    "{op:X} {bits} {a} {b} {c} {slice:?}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}
