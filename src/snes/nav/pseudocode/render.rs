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
    before: Option<String>,
    close: usize,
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
    let mut pred = vec![vec![]; rows.len()];
    let mut succ = pred.clone();
    for (at, row) in rows.iter().enumerate() {
        for pc in &row.rec.successors {
            if let Some(&i) = pos.get(pc) {
                incoming[i] += 1;
                pred[i].push(at as u32);
                succ[at].push(i as u32);
            }
        }
    }
    incoming[0] += 1;
    let follows = |rows: &[Row], i: usize| {
        rows.get(i + 1)
            .is_some_and(|next| rows[i].site.next == Some(next.rec.address))
    };
    let mut heads = (0..rows.len()).collect::<Vec<_>>();
    for i in 0..rows.len() {
        if rows[i].site.problem.is_some() || rows[i].site.delay || !follows(rows, i) {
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
        if i > 0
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
        rows[i].stmt.condition = Some(cond);
        heads[i] = head;
    }
    let Ok(dom) = crate::decompile::dom::dominators(
        &succ,
        &pred,
        0,
        &mut crate::decompile::limits::Budget::new(1_000_000),
    ) else {
        return;
    };
    let safe = |rows: &[Row], first: usize, end: usize| {
        (first..end).all(|n| {
            let r = &rows[n];
            r.site.problem.is_none()
                && !r.site.delay
                && !r.stmt.indirect
                && dom.dominates(first as u32, n as u32)
                && (n == first
                    || pred[n]
                        .iter()
                        .all(|&p| (first..end).contains(&(p as usize))))
                && (r.site.next.is_none() || follows(rows, n))
        })
    };
    // Select outer intervals first. Crossing regions stay explicit.
    let mut loops = vec![None; rows.len()];
    for i in (0..rows.len()).rev() {
        let Some(j) = target(&rows[i]) else { continue };
        if j >= i
            || rows[i].stmt.condition.is_none()
            || !follows(rows, i)
            || !safe(rows, j, i + 1)
            || rows[j].before.is_some()
            || loops[j] != loops[i]
            || rows[i].indent >= 12
        {
            continue;
        }
        let cond = rows[i].stmt.condition.clone().unwrap();
        let mut header = "do {".to_string();
        let mut tail = format!("}} while ({cond});");
        // A post-tested counter can be pre-tested only when the first
        // iteration is guaranteed and the induction variable is untouched.
        if j > 0
            && i >= j + 3
            && heads[i] == i - 1
            && incoming[j] == 2
            && follows(rows, j - 1)
            && (j..i).all(|k| rows[k].rec.flow == "next" && follows(rows, k))
            && [j - 1, i - 2, i - 1, i].iter().all(|&k| {
                rows[k].site.comment.is_none()
                    && rows[k].site.notes.is_empty()
                    && rows[k].stmt.partial.is_none()
                    && rows[k].site.problem.is_none()
            })
            && let Some((var, limit)) = rows[i - 1].stmt.comparison.clone()
            && matches!(var.as_str(), "X8" | "X16" | "Y8" | "Y16")
            && (cond == format!("{var} < {limit}") || cond == format!("{var} != {limit}"))
            && limit.starts_with("0x")
            && limit != "0x0"
            && rows[j - 1].stmt.code == format!("{var} = 0x0;")
            && rows[i - 2].rec.bytes.as_slice() == [if var.starts_with('X') { 0xe8 } else { 0xc8 }]
            && (j..i - 2).all(|k| {
                !rows[k].stmt.opaque
                    && rows[k].site.input.state.x == rows[i - 1].site.input.state.x
                    && matches!(
                        rows[k].rec.bytes.as_slice()[0],
                        0xa9 | 0xbd | 0xb9 | 0xbf | 0x8d | 0x8f | 0x99 | 0x9d | 0xea | 0xad | 0xaf
                    )
            })
            && rows[j - 1].indent == rows[j].indent
            && rows[j - 1].before.is_none()
        {
            header = format!("for ({var} = 0; {cond}; {var}++) {{");
            tail = "}".into();
            for k in [j - 1, i - 2] {
                rows[i].origin = pool.union(rows[k].origin, rows[i].origin);
                rows[k].stmt.code.clear();
            }
            rows[j].origin = pool.union(rows[j].origin, rows[i].origin);
        }
        rows[j].before = Some(header);
        for k in j..i {
            rows[k].indent += 1;
            loops[k] = Some((heads[i], i + 1));
        }
        rows[i].stmt.code = tail;
        rows[i].structured_edge = true;
        coverage.structured_loops += 1;
    }
    for i in 0..rows.len() {
        if rows[i].structured_edge
            || rows[i].site.delay
            || rows[i].site.problem.is_some()
            || rows[i].stmt.call
        {
            continue;
        }
        let Some(j) = target(&rows[i]) else { continue };
        let cond = rows[i].stmt.condition.clone();
        if let Some((start, end)) = loops[i]
            && (j == start || j == end)
        {
            if rows[i].rec.flow == "branch" || cond.is_some() {
                let prefix = cond.map(|c| format!("if ({c}) ")).unwrap_or_default();
                rows[i].stmt.code =
                    format!("{prefix}{};", if j == end { "break" } else { "continue" });
                rows[i].structured_edge = true;
                continue;
            }
        }
        let Some(cond) = cond else { continue };
        if j > i + 1
            && incoming[j] == 2
            && follows(rows, j - 1)
            && rows[j].rec.flow == "return"
            && rows[j].stmt.code == "return;"
            && rows[j].site.problem.is_none()
            && rows[j].stmt.partial.is_none()
            && !rows[j].site.delay
            && follows(rows, i)
        {
            rows[i].stmt.code = format!("if ({cond}) return;");
            rows[i].origin = pool.union(rows[i].origin, rows[j].origin);
            rows[i].structured_edge = true;
            continue;
        }
        if j <= i + 1
            || !follows(rows, i)
            || !safe(rows, i, j)
            || rows[i].indent >= 12
            || rows[i + 1..j].iter().any(|r| r.indent < rows[i].indent)
            || rows[j].indent > rows[i].indent
            || loops[i] != loops[j]
        {
            continue;
        }
        let last = j - 1;
        let mut end = j;
        let mut keyword = "if";
        let mut tail = false;
        if rows[last].rec.flow == "branch"
            && !rows[last].structured_edge
            && rows[last].site.comment.is_none()
            && let Some(dest) = target(&rows[last])
        {
            if dest == heads[i]
                && !rows[i].stmt.code.is_empty()
                && (dest == i || rows[dest].stmt.code.is_empty())
            {
                keyword = "while";
                rows[last].stmt.code.clear();
                for k in i + 1..last {
                    if loops[k] == loops[i] {
                        loops[k] = Some((dest, j));
                    }
                }
                tail = true;
            } else if dest > j
                && safe(rows, i, dest)
                && rows[j].indent == rows[i].indent
                && loops[dest] == loops[i]
                && rows[dest].indent <= rows[i].indent
            {
                rows[last].stmt.code = "} else {".into();
                end = dest;
                tail = true;
            }
            if tail {
                rows[i].origin = pool.union(rows[i].origin, rows[last].origin);
            }
        }
        let mut condition = invert(&cond);
        if keyword == "if"
            && i + 2 < last
            && heads[i + 2] == i + 1
            && target(&rows[i + 2]) == Some(j)
            && incoming[i + 1] == 1
            && rows[i + 2].site.comment.is_none()
            && rows[i + 2].stmt.partial.is_none()
            && rows[i + 2].stmt.symbol.is_none()
            && let Some(other) = rows[i + 2].stmt.condition.as_deref()
        {
            condition = format!("{condition} && {}", invert(other));
            rows[i].origin = pool.union(rows[i].origin, rows[i + 2].origin);
            rows[i + 2].stmt.code.clear();
            rows[i + 2].structured_edge = true;
        }
        rows[i].stmt.code = format!("{keyword} ({condition}) {{");
        for row in &mut rows[i + 1..end] {
            row.indent += 1;
        }
        if tail {
            rows[last].indent -= 1;
            rows[last].structured_edge = true;
        }
        rows[end].close += 1;
        rows[i].structured_edge = true;
        if keyword == "while" {
            coverage.structured_loops += 1;
        } else {
            coverage.structured_diamonds += 1;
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
            close: 0,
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
        for depth in (1..=row.close).rev() {
            lines.push(line(
                format!("{}}}", "    ".repeat(row.indent + depth)),
                row,
                TokenKind::Punct,
                None,
                false,
            ));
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
        if let Some(text) = &row.before {
            lines.push(line(
                format!("{}{text}", "    ".repeat(row.indent)),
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
        let mut code = if structured && stmt.opaque {
            format!("/* {} */", row.rec.text)
        } else {
            stmt.code.clone()
        };
        if structured && !site.targets.is_empty() && site.single().is_none() && !site.delay {
            let selector = site
                .dispatch
                .as_ref()
                .map(|table| {
                    if s.profile < 8 {
                        format!("bank(PBR, read16({table} + X))")
                    } else {
                        table.clone()
                    }
                })
                .unwrap_or_else(|| "resolved_target()".into());
            lines.push(line(
                format!("{indent}switch ({selector}) {{"),
                row,
                TokenKind::Keyword,
                None,
                false,
            ));
            for (&dest, name) in &site.targets {
                let call = if site.calls.is_empty() {
                    stmt.call
                } else {
                    site.calls.contains(&dest)
                };
                let action = if call {
                    format!("{name}(); break;")
                } else {
                    format!("goto {name};")
                };
                lines.push(line(
                    format!("{indent}    case 0x{dest:X}: {action}"),
                    row,
                    if call {
                        TokenKind::Function
                    } else {
                        TokenKind::Label
                    },
                    call.then_some((dest, name)),
                    call,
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
            if structured {
                code.push_str(" /* gap */");
            } else {
                code.push_str(&format!(" /* gap: {reason} */"));
            }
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
            stmt.call && site.single().is_some(),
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
