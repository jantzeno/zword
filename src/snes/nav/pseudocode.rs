//! A conservative per-routine listing. Never infer widths across an unresolved edge.
use super::{Index, Subject, Value, endpoints, label};
use crate::{
    analysis::{
        AnalysisStatus, Block, BoundaryConfidence, FunctionGraph, InstructionRecord, Limits,
        RecordBytes, Successors,
    },
    decomp_store,
    decompile::{self, DecompilationStatus, SourceLine, SourceSpan, Unknown},
    ir,
    lookup::{QuickDecompilation, QuickGraph},
    snes::cpu::{self, Addr, Op},
    ssa, store,
};
use anyhow::{Context, Result, ensure};
use std::{collections::BTreeMap, path::Path};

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

fn statement(op: Op, target: Option<String>, register: Option<&str>) -> Option<String> {
    let n = op.name;
    let immediate = matches!(op.addr, Addr::ImmM | Addr::ImmX);
    let source = if immediate {
        Some(format!("0x{:X}", op.value))
    } else {
        register.map(|r| format!("read({r})"))
    };
    let dest = match n {
        "ldx" | "stx" | "cpx" => "X",
        "ldy" | "sty" | "cpy" => "Y",
        "stz" => "0",
        _ => "A",
    };
    Some(match n {
        "lda" | "ldx" | "ldy" if immediate => format!("{dest}{} = {};", 8 * (op.len - 1), source?),
        "lda" | "ldx" | "ldy" => format!("{dest} = {};", source?),
        "sta" | "stx" | "sty" | "stz" => format!("write({}, {dest});", register?),
        "and" | "ora" | "eor" => format!(
            "A {}= {};",
            match n {
                "and" => "&",
                "ora" => "|",
                _ => "^",
            },
            source?
        ),
        "cmp" | "cpx" | "cpy" => format!("compare({dest}, {});", source?),
        "sep" | "rep" => format!(
            "P {} 0x{:02X};",
            if n == "sep" { "|=" } else { "&= ~" },
            op.value
        ),
        "clc" => "C = 0;".into(),
        "sec" => "C = 1;".into(),
        "xce" => "swap(C, E);".into(),
        "jsr" | "jsl" => format!("{}();", target?),
        "rts" | "rtl" => "return;".into(),
        "bra" | "brl" | "jmp" | "jml" => format!("goto {};", target?),
        "nop" => "/* nop */".into(),
        _ if op.addr == Addr::Rel => format!(
            "if ({}) goto {};",
            match n {
                "beq" => "Z",
                "bne" => "!Z",
                "bcs" => "C",
                "bcc" => "!C",
                "bmi" => "N",
                "bpl" => "!N",
                "bvs" => "V",
                "bvc" => "!V",
                _ => return None,
            },
            target?
        ),
        _ => return None,
    })
}

impl Index {
    pub(crate) fn quick(
        &self,
        root: &Path,
        subject: &Subject,
    ) -> Result<Option<(Value, QuickDecompilation)>> {
        if self.gsu || self.cart.spc.is_some() {
            return Ok(None);
        }
        let Some(start) = (match subject {
            Subject::Address(a) => self.offset(*a).and_then(|i| self.owner(i)),
            Subject::Name(n) => self
                .entries()
                .find(|&p| self.name(p) == *n || label(p) == *n),
        })
        .filter(|&i| self.visible(i)) else {
            return Ok(None);
        };
        let pc = |p| u64::from(self.cart.canonical(p));
        let entry = pc(start);
        let mut graph = FunctionGraph {
            schema_version: 2,
            stage: "reachable_disassembly".into(),
            format: "snes".into(),
            architecture: "65c816".into(),
            arm_mode: None,
            entry,
            limits: Limits {
                max_instructions: 4096,
                max_blocks: 4096,
            },
            status: AnalysisStatus::Partial,
            boundary_confidence: BoundaryConfidence::Inferred,
            instruction_count: 0,
            blocks: vec![],
            exception_cleanup: None,
            call_targets: vec![],
            warnings: vec![format!(
                "SNES review revision {}. Processor flags and memory effects are incomplete.",
                self.cart.review.revision
            )],
        };
        let mut outgoing = BTreeMap::<usize, Vec<_>>::new();
        for e in &self.code.edges {
            if !e.evidence.starts_with("gsu")
                && let Some(p) = self.cart.offset(e.source)
                && self.owner(p) == Some(start)
            {
                outgoing.entry(p).or_default().push(e);
            }
        }
        let mut lines = Vec::new();
        let mut gaps = vec![Unknown {
            address: Some(entry),
            reason: graph.warnings[0].clone(),
            code: None,
        }];
        let mut opaque = 0;
        let mut omitted = 0;
        let mut positions = self
            .owners
            .iter()
            .filter_map(|(&p, &f)| (f == Some(start)).then_some(p))
            .collect::<Vec<_>>();
        ensure!(
            positions.len() <= 4096,
            "routine exceeds the 4096 instruction limit"
        );
        positions.sort_by_key(|&p| (p != start, p));
        for p in positions {
            let c = self.code.cells[p];
            let address = pc(p);
            let op = cpu::decode(&self.rom[p..], c.state)
                .map_err(|_| anyhow::anyhow!("lost CPU width"))?;
            let bytes = RecordBytes::new(&self.rom[p..p + op.len]);
            let edges = outgoing.remove(&p).unwrap_or_default();
            let mut successors = Successors::new();
            let mut targets = std::collections::BTreeSet::new();
            let mut regs = std::collections::BTreeSet::new();
            let mut missing = false;
            for e in edges {
                if e.kind == "hardware"
                    && matches!(e.evidence, "write" | "read")
                    && let Some(reg) = crate::snes::hardware::name(e.target)
                {
                    regs.insert(reg);
                }
                if !matches!(e.kind, "branch" | "next" | "resume" | "call") {
                    continue;
                }
                let Some((_, q)) = endpoints(&self.cart, e) else {
                    missing = true;
                    continue;
                };
                if matches!(e.kind, "branch" | "call") {
                    targets.insert(self.name(q));
                }
                if e.kind == "call" {
                    graph.call_targets.push(pc(q));
                } else if self.owner(q) == Some(start) {
                    successors.push(pc(q));
                } else {
                    missing = true;
                }
            }
            successors.sort_unstable();
            successors.dedup();
            let target = if targets.len() == 1 {
                targets.pop_first()
            } else {
                None
            };
            let reg = if regs.len() == 1 {
                regs.pop_first()
            } else {
                None
            };
            let flow = if op.is_call() {
                "call"
            } else if matches!(op.name, "rts" | "rtl" | "rti") {
                "return"
            } else if op.ends_block() {
                "jump"
            } else if op.addr == Addr::Rel {
                "conditional_branch"
            } else {
                "next"
            };
            let gap = c.issue.or_else(|| {
                (missing || successors.is_empty() && flow != "return")
                    .then_some("unresolved successor")
            });
            let mut code = statement(op, target, reg.as_deref()).unwrap_or_else(|| {
                opaque += 1;
                format!("/* unmodeled: {} */", op.text(None))
            });
            if let Some(reason) = gap {
                code.push_str(&format!(" /* gap: {reason} */"));
            }
            if (gap.is_some() || code.starts_with("/* unmodeled")) && gaps.len() >= 1024 {
                omitted += 1;
            }
            if (gap.is_some() || code.starts_with("/* unmodeled")) && gaps.len() < 1024 {
                gaps.push(Unknown {
                    address: Some(address),
                    reason: code.clone(),
                    code: None,
                });
            }
            if p == start {
                code = format!("/* partial: flags and memory effects may be omitted */ {code}");
            }
            let text = format!("{}: {code}", self.name(p));
            lines.push(SourceLine {
                text,
                source: Some(SourceSpan {
                    address,
                    size: op.len as u32,
                    bytes: bytes.to_string(),
                }),
                call_sites: vec![],
                stack_accesses: vec![],
                tokens: vec![],
            });
            let record = InstructionRecord {
                address,
                size: op.len as u32,
                bytes,
                text: format!("{} ; {}", op.text(None), c.state.mode()),
                flow: flow.into(),
                successors: successors.clone(),
                thumb_it: None,
                jump_table: None,
                go_call: None,
                pe_import: None,
                xbe_kernel_import: None,
            };
            graph.blocks.push(Block {
                start: address,
                instructions: vec![record],
                successors,
            });
        }
        graph.instruction_count = graph.blocks.len();
        graph.call_targets.sort_unstable();
        graph.call_targets.dedup();
        let saved = store::save_function(root, &self.id, &graph).context("saving SNES routine")?;
        let ir = ir::lift_function(&graph);
        let ssa = ssa::build_ssa(&ir);
        let mut doc = decompile::render(&ir, &ssa);
        doc.status = DecompilationStatus::Partial;
        doc.coverage = decompile::Coverage {
            blocks: lines.len(),
            recorded_instructions: lines.len(),
            rendered_instructions: lines.len(),
            rendered_partial: lines.len() - opaque,
            rendered_opaque: opaque,
            ..Default::default()
        };
        doc.lines = lines;
        doc.unknowns = gaps;
        doc.omitted_unknowns = omitted;
        let pin =
            decomp_store::save_decompilation(root, &self.id, &saved.artifact_id, &ir, &ssa, &doc)?;
        let page = decomp_store::read_decompilation_page(
            root,
            &self.id,
            entry,
            &pin.artifact_id,
            0,
            decomp_store::MAX_DECOMPILATION_PAGE_LINES,
        )?;
        Ok(Some((
            self.row(start),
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
