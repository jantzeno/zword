use super::{
    BTreeMap, FunctionGraph, FunctionIr, InstructionRecord, Snapshot, Style, effects::Statement,
    ssa::FunctionSsa,
};
use crate::decompile::{
    self, CallSiteEvidence, Coverage, Decompilation, DecompilationStatus, SourceLine, SourceSpan,
    Unknown,
    origin::{Basis, OriginTable},
    provenance::{Counts, Provenance},
    tokens::{EntityRef, Token, TokenKind},
};
use anyhow::Result;

struct Row<'a> {
    rec: &'a InstructionRecord,
    site: &'a super::Site,
    stmt: Statement,
    origin: u32,
    control_origin: u32,
    source: &'a InstructionRecord,
    before: Option<&'static str>,
    close: bool,
    indent: usize,
    structured_edge: bool,
}

fn invert(c: &str) -> String {
    for (s, t) in [
        (" == ", " != "),
        (" != ", " == "),
        (" >= ", " < "),
        (" < ", " >= "),
    ] {
        if c.contains(s) {
            return c.replacen(s, t, 1);
        }
    }
    if let Some(flag) = c.strip_prefix('!') {
        flag.to_owned()
    } else {
        format!("!({c})")
    }
}

// Restrict reductions to single-entry intervals. An unrelated jump into
// either arm, a missing edge or a delayed transfer keeps explicit labels.
fn structure(rows: &mut [Row], ssa: &FunctionSsa, pool: &mut OriginTable, coverage: &mut Coverage) {
    let pos = rows
        .iter()
        .enumerate()
        .map(|(i, row)| (row.rec.address, i))
        .collect::<BTreeMap<_, _>>();
    let bindings = ssa
        .blocks
        .iter()
        .flat_map(|b| &b.instructions)
        .collect::<Vec<_>>();
    let target = |row: &Row| row.site.single().and_then(|(pc, _)| pos.get(&pc).copied());
    let mut incoming = vec![0; rows.len()];
    for row in rows.iter() {
        for pc in &row.rec.successors {
            if let Some(&i) = pos.get(pc) {
                incoming[i] += 1;
            }
        }
    }
    incoming[0] += 1;
    let follows = |rows: &[Row], i: usize| {
        rows.get(i + 1)
            .is_some_and(|next| rows[i].site.next == Some(next.rec.address))
    };
    let mut used = 0;
    for i in 0..rows.len() {
        if i < used || rows[i].site.problem.is_some() || rows[i].site.delay || !follows(rows, i) {
            continue;
        }
        let Some(mut cond) = rows[i].stmt.condition.clone() else {
            continue;
        };
        let Some(j) = target(&rows[i]) else { continue };
        if j == i {
            continue;
        }
        let mut head = i;
        if i > used
            && incoming[i] == 1
            && follows(rows, i - 1)
            && rows[i - 1].site.comment.is_none()
            && rows[i - 1].site.problem.is_none()
            && rows[i - 1].stmt.partial.is_none()
            && bindings.get(i).is_some_and(|br| {
                br.address == rows[i].rec.address
                    && br.effects.iter().flat_map(|e| &e.reads).any(|id| {
                        bindings[i - 1]
                            .effects
                            .iter()
                            .any(|e| e.writes.contains(id))
                    })
            })
        {
            let prev = &rows[i - 1].stmt;
            let cmp = match cond.as_str() {
                "Z" => Some("=="),
                "!Z" => Some("!="),
                "C" => Some(">="),
                "!C" => Some("<"),
                _ => None,
            };
            if let (Some((a, b)), Some(op)) = (&prev.comparison, cmp) {
                cond = format!("{a} {op} {b}");
                head = i - 1;
                rows[i].stmt.symbol = prev.symbol.clone();
                rows[head].stmt.code.clear();
            } else if matches!(cond.as_str(), "Z" | "!Z")
                && let Some(value) = prev.nz.as_ref().or(prev.dec_memory.as_ref())
            {
                cond = format!("{value} {} 0", cmp.unwrap());
            }
            if cond != rows[i].stmt.condition.as_deref().unwrap() {
                rows[i].source = rows[i - 1].rec;
                rows[i].origin = pool.union(rows[i - 1].origin, rows[i].origin);
                rows[i].stmt.code = format!("if ({cond}) goto {};", rows[j].site.name);
            }
        }
        let straight = |k: usize| {
            rows[k].rec.flow == "next" && rows[k].site.problem.is_none() && follows(rows, k)
        };
        let single = |range: std::ops::Range<usize>| {
            range.clone().all(|k| incoming[k] == 1) && range.into_iter().all(straight)
        };
        if j < i && j >= used && straight(j) && single(j + 1..i) && incoming[i] == 1 {
            rows[j].before = Some("do {");
            for row in &mut rows[j..i] {
                row.indent = 1;
            }
            rows[i].stmt.code = format!("}} while ({cond});");
            rows[i].structured_edge = true;
            coverage.structured_loops += 1;
            used = i + 1;
        } else if j > i + 1 && single(i + 1..j - 1) && incoming[j - 1] == 1 {
            let last = j - 1;
            let mut end = j;
            let mut keyword = "if";
            if !straight(last) {
                if rows[last].rec.flow != "branch"
                    || rows[last].site.delay
                    || rows[last].site.problem.is_some()
                    || rows[last].site.comment.is_some()
                {
                    continue;
                }
                let Some(dest) = target(&rows[last]) else {
                    continue;
                };
                if dest == head {
                    keyword = "while";
                    rows[last].stmt.code.clear();
                } else if dest > j && single(j..dest) {
                    rows[last].stmt.code = "} else {".into();

                    end = dest;
                } else {
                    continue;
                }
                rows[i].origin = pool.union(rows[i].origin, rows[last].origin);
            }
            rows[i].stmt.code = format!("{keyword} ({}) {{", invert(&cond));
            for row in &mut rows[i + 1..end] {
                row.indent = 1;
            }
            if rows[last].rec.flow != "next" {
                rows[last].indent = 0;
                rows[last].structured_edge = true;
            }
            rows[end].close = true;
            rows[i].structured_edge = true;
            if keyword == "while" {
                coverage.structured_loops += 1;
            } else {
                coverage.structured_diamonds += 1;
            }
            used = end;
        }
    }
}

// Name only incoming registers actually read on the entry path. A narrow
// write also reads its root in SSA and does not establish an argument.
fn inputs(ssa: &FunctionSsa, rows: &[Row]) -> String {
    use crate::ssa::{DefinitionOrigin, Variable};
    let mut names = std::collections::BTreeSet::new();
    if let Some(block) = ssa.blocks.first() {
        for (ins, row) in block.instructions.iter().zip(rows) {
            if row.stmt.opaque || row.stmt.partial.is_some() {
                break;
            }
            for effect in &ins.effects {
                for &id in &effect.reads {
                    let def = &ssa.definitions[id as usize];
                    if let Variable::Register { root } = &def.variable
                        && matches!(def.origin, DefinitionOrigin::LiveIn)
                        && matches!(root.as_str(), "A" | "X" | "Y")
                        && !effect
                            .writes
                            .iter()
                            .any(|&w| ssa.definitions[w as usize].variable == def.variable)
                    {
                        names.insert(root.as_str());
                    }
                }
            }
        }
    }
    if names.is_empty() {
        String::new()
    } else {
        format!(
            " /* inputs {} */",
            names.into_iter().collect::<Vec<_>>().join(", ")
        )
    }
}

fn span(r: &InstructionRecord) -> SourceSpan {
    SourceSpan {
        address: r.address,
        size: r.size,
        bytes: r.bytes.as_str().to_string(),
    }
}

fn line(
    text: String,
    row: &Row,
    kind: TokenKind,
    symbol: Option<(u64, &str)>,
    call: bool,
) -> SourceLine {
    let source = span(row.source);
    let mut tokens = vec![];
    let mut token = |start: usize, len: usize, kind, entity| {
        if len > 0 {
            tokens.push(Token {
                start: start as u32,
                len: len as u16,
                kind,
                origin: if kind == TokenKind::Keyword
                    && matches!(&text[start..start + len], "if" | "while")
                {
                    row.control_origin
                } else {
                    row.origin
                },
                basis: if row.stmt.opaque {
                    Basis::Unknown
                } else {
                    Basis::Derived
                },
                origin_truncated: false,
                entity,
                assumption: None,
            });
        }
    };
    let mut start = text.len() - text.trim_start().len();
    if row.stmt.condition.is_some()
        && let Some((prefix, _)) = text.split_once(" (")
        && let Some(keyword @ ("if" | "while")) = prefix.split_ascii_whitespace().next_back()
    {
        let at = prefix.len() - keyword.len();
        token(start, at - start, TokenKind::Punct, None);
        token(at, keyword.len(), TokenKind::Keyword, None);
        start = prefix.len();
    }
    if let Some((address, name)) = symbol
        && !name.is_empty()
    {
        let body = text.split(" /*").next().unwrap_or(&text);
        for (at, _) in body.match_indices(name) {
            let identifier = |c: char| c.is_ascii_alphanumeric() || c == '_';
            if at < start
                || body[..at].ends_with(identifier)
                || body[at + name.len()..].starts_with(identifier)
            {
                continue;
            }
            token(start, at - start, TokenKind::Punct, None);
            token(at, name.len(), kind, Some(EntityRef::Address { address }));
            start = at + name.len();
        }
    }
    token(
        start,
        text.len() - start,
        if symbol.is_some() {
            TokenKind::Punct
        } else {
            kind
        },
        None,
    );
    let call_sites = if call {
        vec![CallSiteEvidence {
            source: source.clone(),
            indirect: row.stmt.indirect,
            tail: false,
        }]
    } else {
        vec![]
    };
    SourceLine {
        text,
        source: Some(source),
        tokens,
        call_sites,
        stack_accesses: vec![],
    }
}

pub(super) fn render(
    g: &FunctionGraph,
    s: &Snapshot,
    ir: &FunctionIr,
    ssa: &FunctionSsa,
    mut statements: BTreeMap<u64, Statement>,
) -> Result<(Decompilation, Provenance)> {
    let mut pool = OriginTable::new();
    let mut instructions = Vec::new();
    let mut coverage = Coverage {
        blocks: g.blocks.len(),
        recorded_instructions: g.instruction_count,
        rendered_instructions: g.instruction_count,
        rendered_exact: ir.exact_count,
        rendered_partial: ir.partial_count,
        rendered_opaque: ir.opaque_count,
        ..Default::default()
    };
    let records = g.blocks.iter().flat_map(|b| &b.instructions);
    let mut rows = vec![];
    let mut unknowns = vec![];
    for rec in records {
        let site = &s.sites[&rec.address];
        let stmt = statements
            .remove(&rec.address)
            .ok_or_else(|| anyhow::anyhow!("duplicate SNES instruction"))?;
        for why in [
            stmt.partial.as_ref(),
            site.problem.as_ref(),
            stmt.opaque.then_some(&stmt.code),
        ]
        .into_iter()
        .flatten()
        {
            unknowns.push(Unknown {
                address: Some(rec.address),
                reason: why.clone(),
                code: None,
            });
        }
        let origin = pool.single(instructions.len() as u32);
        instructions.push((rec.address, rec.size, if stmt.opaque { 2 } else { 0 }));
        coverage.stack_accesses += usize::from(stmt.stack);
        rows.push(Row {
            rec,
            site,
            stmt,
            origin,
            control_origin: origin,
            source: rec,
            before: None,
            close: false,
            indent: 0,
            structured_edge: false,
        });
    }
    let structured = s.style == Style::Structured;
    if structured {
        structure(&mut rows, ssa, &mut pool, &mut coverage);
    }
    let mut labels = std::collections::BTreeSet::new();
    for (i, row) in rows.iter().enumerate() {
        if !row.stmt.call && !row.structured_edge {
            labels.extend(row.site.targets.keys().copied());
        }
        if let Some(next) = row.site.next
            && rows.get(i + 1).is_none_or(|r| r.rec.address != next)
        {
            labels.insert(next);
        }
    }
    let mut lines = vec![];
    let first = &rows[0];
    if structured {
        lines.push(line(
            format!("void {}() {{{}", first.site.name, inputs(ssa, &rows)),
            first,
            TokenKind::Function,
            Some((g.entry, &first.site.name)),
            false,
        ));
    }
    for (i, row) in rows.iter().enumerate() {
        let site = row.site;
        let stmt = &row.stmt;
        if row.close {
            lines.push(line("    }".into(), row, TokenKind::Punct, None, false));
        }
        if structured && labels.contains(&row.rec.address) {
            lines.push(line(
                format!("{}:", site.name),
                row,
                TokenKind::Label,
                None,
                false,
            ));
        }
        if let Some(text) = row.before {
            lines.push(line(
                format!("    {text}"),
                row,
                TokenKind::Keyword,
                None,
                false,
            ));
        }
        let indent = if !structured {
            format!("{}: ", site.name)
        } else {
            "    ".repeat(row.indent + 1)
        };
        let mut code = stmt.code.clone();
        if structured && site.targets.len() > 1 && !site.delay {
            lines.push(line(
                format!("{indent}switch (resolved_target()) {{"),
                row,
                TokenKind::Keyword,
                None,
                false,
            ));
            for (&dest, name) in &site.targets {
                let action = if stmt.call {
                    format!("{name}(); break;")
                } else {
                    format!("goto {name};")
                };
                lines.push(line(
                    format!("{indent}    case 0x{dest:X}: {action}"),
                    row,
                    if stmt.call {
                        TokenKind::Function
                    } else {
                        TokenKind::Label
                    },
                    stmt.call.then_some((dest, name)),
                    stmt.call,
                ));
            }
            code = "    default: unknown_target(); }".into();
        }
        if code.is_empty() {
            instructions[i].2 = 8;
            continue;
        }
        if let Some(comment) = &site.comment {
            code.push_str(&format!(" /* {} */", comment.replace("*/", "* /")));
        }
        for note in &site.notes {
            code.push_str(&format!(" /* {note} */"));
        }
        if let Some(reason) = site.problem.as_deref().or(stmt.partial.as_deref()) {
            code.push_str(&format!(" /* gap: {reason} */"));
        } else if stmt.opaque {
            code.push_str(" /* gap */");
        }
        if !site.delay
            && let Some(next) = site.next
            && rows.get(i + 1).is_none_or(|r| r.rec.address != next)
            && let Some(dest) = s.sites.get(&next)
        {
            code.push_str(&format!(" goto {};", dest.name));
        }
        let (kind, symbol) = if stmt.call {
            (TokenKind::Function, site.single())
        } else if let Some((addr, label)) = &stmt.symbol {
            (TokenKind::Global, Some((*addr, label.as_str())))
        } else if stmt.opaque {
            (TokenKind::Unknown, None)
        } else {
            (TokenKind::Keyword, None)
        };
        lines.push(line(
            format!("{indent}{code}"),
            row,
            kind,
            symbol,
            stmt.call && site.targets.len() <= 1,
        ));
    }
    if structured {
        lines.push(line(
            "}".into(),
            rows.last().unwrap(),
            TokenKind::Punct,
            None,
            false,
        ));
    }
    let counts = Counts {
        blocks: g.blocks.len() as u32,
        tokens: lines.iter().map(|l| l.tokens.len() as u32).sum(),
        values: ssa.definitions.len() as u32,
        phis: ssa.blocks.iter().map(|b| b.phis.len() as u32).sum(),
        ..Default::default()
    };
    let origins = Provenance {
        schema_version: ssa.schema_version,
        source_schema_version: ssa.source_schema_version,
        entry: g.entry,
        status: ssa.status,
        boundary_confidence: g.boundary_confidence,
        instructions,
        origins: (0..pool.len() as u32)
            .map(|i| pool.members(i).to_vec())
            .collect(),
        truncated_origins: vec![],
        summary: None,
        calls: vec![],
        assumptions: vec![],
        issues: vec![],
        omitted_issues: 0,
        confidence: None,
        counts,
    };
    let omitted_unknowns = unknowns.len().saturating_sub(1024);
    unknowns.truncate(1024);
    let doc = Decompilation {
        schema_version: decompile::DECOMPILATION_SCHEMA_VERSION,
        ir_schema_version: ir.schema_version,
        ssa_schema_version: ssa.schema_version,
        entry: g.entry,
        status: DecompilationStatus::Partial,
        boundary_confidence: g.boundary_confidence,
        coverage,
        lines,
        unknowns,
        omitted_unknowns,
        confidence: None,
        library_types: None,
    };
    Ok((doc, origins))
}
