//! SNES routines are sets of reachable instructions. An interval between
//! two entry addresses can include tables, padding and other routines.
use super::{
    Cartridge,
    discovery::{self, Discovery},
    view,
};
use crate::{
    function_index::NameQuery,
    lookup,
    onecall::{FunctionListing, Subject, hex},
    store,
};
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs::File,
    path::Path,
};

pub mod assets;
pub mod pseudocode;

pub struct Index {
    rom: Vec<u8>,
    id: String,
    gsu: bool,
    sa1: bool,
    cart: Cartridge,
    code: Discovery,
    entries: BTreeSet<usize>,
    owners: BTreeMap<usize, Option<usize>>,
    lengths: BTreeMap<usize, usize>,
}

pub fn analyze(root: &Path, rom: &str, trace: Option<&str>) -> Result<Value> {
    analyze_with_capture(root, rom, trace, None)
}
pub fn analyze_with_capture(
    root: &Path,
    rom: &str,
    trace: Option<&str>,
    capture: Option<&str>,
) -> Result<Value> {
    let path = store::open_snapshot_with_max_bytes(root, rom, Some(view::ROM_LIMIT))?;
    let trace_path = trace
        .map(|id| store::open_snapshot_with_max_bytes(root, id, Some(view::TRACE_LIMIT)))
        .transpose()?;
    let mut view = view::View {
        superfx: false,
        sa1: false,
        rom: rom.into(),
        trace: trace.map(str::to_owned),
        capture: capture.map(str::to_owned),
    };
    let id = view.owner()?;
    let mut index = Index::build(
        rom,
        path.as_path(),
        trace_path.as_deref(),
        None,
        Some((root, &view)),
    )?;
    view::publish(root, &view)?;
    if crate::annotations::revision(root, &id)? != 0 {
        index = Index::open(root, &id)?.ok_or_else(|| anyhow::anyhow!("missing SNES analysis"))?;
    }
    let mut answer = index.coverage();
    answer["binary_id"] = json!(id);
    if index.cart.superfx() {
        view.superfx = true;
        answer["superfx_binary_id"] = json!(view::publish(root, &view)?);
        answer["superfx_instructions"] =
            json!(index.code.cells.iter().filter(|c| c.gsu.is_some()).count());
    }
    if index.cart.mapper == "sa1" {
        view.sa1 = true;
        answer["sa1_binary_id"] = json!(view::publish(root, &view)?);
        answer["sa1_instructions"] = json!(
            index
                .code
                .cells
                .iter()
                .filter(|c| c.sa1 && c.is_start())
                .count()
        );
    }
    answer["parent_binary_id"] = json!(rom);
    answer["trace_id"] = json!(trace);
    if let Some(id) = capture {
        answer["capture_id"] = json!(id);
        answer["capture_events"] = json!(index.cart.capture.len());
    }
    Ok(answer)
}

fn label(offset: usize) -> String {
    format!("L{offset:06X}")
}

fn architecture(cart: &Cartridge, gsu: bool, sa1: bool) -> &'static str {
    if cart.spc.is_some() {
        "spc700"
    } else if sa1 {
        "sa1"
    } else if gsu {
        "superfx"
    } else {
        "65c816"
    }
}

fn endpoints(cart: &Cartridge, e: &discovery::Edge) -> Option<(usize, usize)> {
    let fx = e.evidence.starts_with("gsu");
    let a = if fx {
        cart.gsu_offset(e.source)
    } else {
        cart.offset(e.source)
    }?;
    let b = if fx || e.kind == "launch" {
        cart.gsu_offset(e.target)
    } else {
        cart.offset(e.target)
    }?;
    Some((a, b))
}

impl Index {
    /// Reject unrelated file sizes before opening or hashing a native snapshot.
    pub fn open(root: &Path, id: &str) -> Result<Option<Self>> {
        Self::open_revision(root, id, None)
    }
    pub fn open_revision(root: &Path, id: &str, revision: Option<u64>) -> Result<Option<Self>> {
        let Ok(dir) = store::object_directory(root, id, false) else {
            return Ok(None);
        };
        let Ok(meta) = dir.join("input.bin").symlink_metadata() else {
            return Ok(None);
        };
        let n = meta.len();
        if !meta.is_file()
            || n > view::ROM_LIMIT
            || (n > view::MAX_VIEW
                && !(0x10200..=0x1ffff).contains(&n)
                && !matches!(n % 32768, 0 | 512))
        {
            return Ok(None);
        }
        let path = store::open_snapshot_with_max_bytes(root, id, Some(view::ROM_LIMIT))?;
        let (gsu, sa1) = if n <= view::MAX_VIEW {
            let Some(v) = view::read(&path)? else {
                return Ok(None);
            };
            (v.superfx, v.sa1)
        } else {
            (false, false)
        };
        if n > view::MAX_VIEW
            && crate::artifact::kind(&path)? != crate::artifact::ArtifactKind::Snes
        {
            return Ok(None);
        }
        let (rom, trace) = view::inputs(root, path.clone())?;
        let mut index = Self::build(
            id,
            &rom,
            trace.as_deref(),
            Some((root, &path, revision)),
            None,
        )?;
        ensure!(!gsu || index.cart.superfx(), "expected Super FX cartridge");
        index.gsu = gsu;
        ensure!(
            !sa1 || index.cart.mapper == "sa1",
            "expected SA-1 cartridge"
        );
        index.sa1 = sa1;

        Ok(Some(index))
    }

    fn build(
        id: &str,
        path: &Path,
        trace: Option<&Path>,
        saved: Option<(&Path, &Path, Option<u64>)>,
        creating: Option<(&Path, &view::View)>,
    ) -> Result<Self> {
        let mut f = File::open(path)?;
        let length = f.metadata()?.len();
        let (report, raw) = super::read(&mut f, length)?;
        let mut cart = report.cartridge;
        if let Some(reason) = cart.unsupported {
            anyhow::bail!("{reason}");
        }
        if let Some((root, recipe, revision)) = saved {
            let rom = &raw[cart.prefix_bytes..];
            super::review::load(root, recipe, revision, &mut cart, rom)?;
        }
        let rom = &raw[cart.prefix_bytes..][..cart.rom_bytes];
        if let Some((root, view)) = creating {
            super::capture::load(root, view, &mut cart, rom)?;
        }
        let code = discovery::discover(&cart, rom, trace)?;
        let mut index = Self::from_code(id, cart, code);
        index.rom = raw.into_iter().skip(index.cart.prefix_bytes).collect();
        Ok(index)
    }

    fn from_code(id: &str, cart: Cartridge, mut code: Discovery) -> Self {
        // A matching return upgrades just that dispatch arm, including mirrored observations.
        let calls: BTreeSet<_> = code
            .edges
            .iter()
            .filter(|e| e.evidence == "stack_call")
            .filter_map(|e| endpoints(&cart, e))
            .collect();
        if !calls.is_empty() {
            code.edges = code
                .edges
                .into_iter()
                .map(|mut e| {
                    if e.kind == "branch"
                        && endpoints(&cart, &e).is_some_and(|pair| calls.contains(&pair))
                    {
                        e.kind = "call";
                    }
                    e
                })
                .collect();
        }
        let start = |pc| cart.offset(pc).filter(|&i| code.cells[i].is_start());
        let mut entries: BTreeSet<_> = cart
            .vectors
            .iter()
            .filter_map(|v| start(v.address.into()))
            .collect();
        let mut paths = BTreeMap::<usize, Vec<usize>>::new();
        for e in &code.edges {
            let Some((a, b)) = endpoints(&cart, e) else {
                continue;
            };
            if !code.cells[a].is_start() || !code.cells[b].is_start() {
                continue;
            }
            if matches!(e.kind, "call" | "entry" | "launch" | "sa1_launch")
                || (e.kind == "branch"
                    && matches!(e.evidence, "pointer" | "observed" | "review" | "gsu_review"))
            {
                entries.insert(b);
            } else if matches!(e.kind, "branch" | "next" | "resume") {
                paths.entry(a).or_default().push(b);
            }
        }
        // Mark shared tails as ambiguous and propagate that ambiguity once.
        let mut owners = BTreeMap::<usize, Option<usize>>::new();
        let mut todo: VecDeque<_> = entries.iter().map(|&i| (i, Some(i))).collect();
        while let Some((pos, mut root)) = todo.pop_front() {
            if let Some(&old) = owners.get(&pos) {
                if old == root || old.is_none() {
                    continue;
                }
                root = None;
            }
            owners.insert(pos, root);
            if let Some(next) = paths.get(&pos) {
                for &dest in next {
                    if !entries.contains(&dest) {
                        todo.push_back((dest, root));
                    }
                }
            }
        }
        let mut lengths = BTreeMap::new();
        for (&pos, &root) in &owners {
            if let Some(root) = root {
                *lengths.entry(root).or_default() += code.cells[pos].size as usize;
            }
        }
        Self {
            rom: vec![],
            id: id.to_string(),
            gsu: false,
            sa1: false,
            cart,
            code,
            entries,
            owners,
            lengths,
        }
    }

    fn offset(&self, pc: u64) -> Option<usize> {
        let pc = pc.try_into().ok()?;
        if self.gsu {
            self.cart.gsu_offset(pc)
        } else {
            self.cart.offset(pc)
        }
    }
    fn visible(&self, i: usize) -> bool {
        self.code.cells[i].gsu.is_some() == self.gsu && self.code.cells[i].sa1 == self.sa1
    }
    fn entries(&self) -> impl Iterator<Item = usize> + '_ {
        self.entries.iter().copied().filter(|&i| self.visible(i))
    }
    fn owner(&self, mut pos: usize) -> Option<usize> {
        while self.code.cells[pos].size == discovery::Cell::OPERAND {
            pos = pos.checked_sub(1)?;
        }
        self.owners.get(&pos).copied().flatten()
    }
    fn name(&self, i: usize) -> String {
        self.cart
            .review
            .names
            .get(&i)
            .cloned()
            .unwrap_or_else(|| label(i))
    }
    fn row(&self, i: usize) -> Value {
        json!({"address":hex(self.cart.canonical(i).into()),"name":self.name(i),"stable_label":label(i),"comment":self.cart.review.comments.get(&i),"rom_offset":i,
            "architecture":architecture(&self.cart,self.code.cells[i].gsu.is_some(),self.code.cells[i].sa1),"file_offset":self.cart.prefix_bytes+i,"name_inferred_from":if self.cart.review.names.contains_key(&i){"review"}else{"rom_offset"},
            "evidence":if self.code.cells[i].observed!=0 {"observed"}else if self.code.cells[i].manual{"review"}else{"inferred"},
            "code_bytes":self.lengths[&i],"extent":"reachable_instructions","decompilable":true})
    }
    fn base(&self) -> Value {
        json!({"status":"partial","source":"snes_discovery","binary_id":self.id,"revision":self.cart.review.revision,
            "architecture":architecture(&self.cart,self.gsu,self.sa1),"limit_reached":self.code.limited})
    }
    pub fn coverage(&self) -> Value {
        let mut answer = self.base();
        let mut instructions = 0;
        let mut bytes = 0;
        let mut observed = 0;
        for c in &self.code.cells {
            if c.is_start() && c.gsu.is_some() == self.gsu && c.sa1 == self.sa1 {
                instructions += 1;
                bytes += usize::from(c.size);
                observed += usize::from(c.observed != 0);
            }
        }
        answer["coverage"] = json!({"functions":self.entries().count(),"instructions":instructions,
            "observed_starts":observed,"inferred_starts":instructions-observed,
            "code_bytes":bytes,"rom_bytes":self.cart.rom_bytes,
            "unresolved_transfers":self.code.edges.iter().filter(|e|e.kind=="candidate" && self.source_visible(e)).count()});
        if !self.gsu && self.cart.spc.is_none() {
            let mut pulls = 0;
            let mut known = 0;
            for (&p, input) in &self.code.inputs {
                if input.state.e == Some(false)
                    && self.visible(p)
                    && self.rom.get(p) == Some(&0x28)
                    && self.code.cells[p].is_start()
                {
                    pulls += 1;
                    if (p + 1) % self.cart.bank_size() != 0
                        && let Some(next) = self.code.inputs.get(&(p + 1))
                        && self.visible(p + 1)
                        && !next.status_lost
                        && next.state.m.is_some()
                        && next.state.x.is_some()
                    {
                        known += 1;
                    }
                }
            }
            answer["coverage"]["native_status_pulls"] = json!(pulls);
            answer["coverage"]["known_widths_after_pull"] = json!(known);
        }
        answer
    }

    fn page(
        &self,
        key: &str,
        offset: usize,
        limit: usize,
        items: impl Iterator<Item = Value>,
    ) -> Result<Value> {
        ensure!((1..=256).contains(&limit), "page limit must be 1 to 256");
        let mut out = self.base();
        let (lower, upper) = items.size_hint();
        let mut total = 0;
        let mut rows = Vec::new();
        if upper == Some(lower) {
            total = lower;
            rows.extend(items.skip(offset).take(limit));
        } else {
            for item in items {
                if total >= offset && rows.len() < limit {
                    rows.push(item);
                }
                total += 1;
            }
        }
        ensure!(offset <= total, "offset exceeds total {total}");
        out["offset"] = json!(offset);
        out["total"] = json!(total);
        out["next_offset"] = json!((offset + rows.len() < total).then_some(offset + rows.len()));
        out[key] = Value::Array(rows);
        Ok(out)
    }

    fn source_visible(&self, e: &discovery::Edge) -> bool {
        self.gsu == e.evidence.starts_with("gsu")
            && self
                .offset(e.source.into())
                .is_some_and(|p| self.visible(p))
    }

    pub fn candidates(&self, offset: usize, limit: usize) -> Result<Value> {
        let edges = self
            .code
            .edges
            .iter()
            .filter(|e| e.kind == "candidate" && self.source_visible(e));
        let sites: BTreeSet<_> = edges
            .clone()
            .filter_map(|e| self.offset(e.source.into()))
            .collect();
        let transfers = edges.map(|e| {
            let pointer = e.evidence == "pointer_location";
            let pos=self.offset(e.source.into());
            let observed=pos.is_some_and(|i|self.code.cells[i].observed!=0);
            let instruction=pos.and_then(|p| self.rom.get(p)).map(|b|format!("0x{b:02X}"));
            let (missing,limit)=match e.evidence{
                "pointer_location" if instruction.as_deref()==Some("0x7C")||instruction.as_deref()==Some("0xFC")=>("bounded X index and readable pointer table",None),
                "pointer_location"=>("mapped or initialized pointer bytes",None),
                "call_depth_limit"=>("shallower call path",Some(32)),
                "call_context_limit"=>("fewer distinct call contexts",Some(64)),
                "unmatched_return"=>("matching return frame",None),
                "unmapped_target"=>("mapped target address",None),
                "gsu_register"=>("known register value",None),
                _=>("verified transfer target",None)
            };
            json!({"site":hex(e.source.into()),"reason":e.evidence,"kind":"transfer","rom_offset":pos,"observed":observed,
                "opcode":instruction,"missing_evidence":missing,"limit":limit,
                "pointer":pointer.then(||hex(e.target.into())),
                "target":(!pointer && !matches!(e.evidence,"gsu_register"|"spc_indirect")).then(||hex(e.target.into()))})
        });
        let issues=self.code.cells.iter().enumerate().filter_map(|(p,c)|{
            let reason=c.issue?;
            (self.visible(p) && !sites.contains(&p)).then(||json!({"site":hex(self.cart.canonical(p).into()),"kind":"issue","reason":reason,"limit":match reason {"dispatch_path_limit"=>Some(32),"dispatch_step_limit"=>Some(4096),"dispatch_write_limit"=>Some(65536),_=>None},"rom_offset":p,"observed":c.observed!=0,"opcode":format!("0x{:02X}",self.rom[p]),"missing_evidence":match reason {"unknown_width"=>"known register width","recursive_call"=>"verified return path", "dispatch_path_limit"|"dispatch_step_limit"|"dispatch_write_limit"=>"observed dispatch selector or target",_=>"consistent instruction boundary"}}))
        });
        self.page("candidates", offset, limit, transfers.chain(issues))
    }

    pub fn list(&self, listing: &FunctionListing) -> Result<Value> {
        let from = listing
            .from
            .map(|addr| {
                self.offset(addr)
                    .map_or(addr, |p| self.cart.canonical(p).into())
            })
            .unwrap_or(0);
        self.page(
            "functions",
            listing.offset,
            listing.limit,
            self.entries()
                .filter(|&i| u64::from(self.cart.canonical(i)) >= from)
                .map(|i| self.row(i)),
        )
    }

    pub fn query(&self, q: &lookup::FunctionQuery, offset: usize, limit: usize) -> Result<Value> {
        let matches = |i: usize| {
            let name = self.name(i);
            q.address.is_none_or(|v| self.offset(v) == Some(i))
                && q.containing
                    .is_none_or(|v| self.offset(v).and_then(|n| self.owner(n)) == Some(i))
                && q.status
                    .is_none_or(|s| s == lookup::FunctionStatus::Partial)
                && q.name.as_ref().is_none_or(|a| {
                    if q.ignore_case {
                        a.eq_ignore_ascii_case(&name) || a.eq_ignore_ascii_case(&label(i))
                    } else {
                        a == &name || a == &label(i)
                    }
                })
                && q.name_contains.as_ref().is_none_or(|v| {
                    if q.ignore_case {
                        name.to_ascii_uppercase().contains(&v.to_ascii_uppercase())
                    } else {
                        name.contains(v)
                    }
                })
        };
        self.page(
            "functions",
            offset,
            limit,
            self.entries().filter(|&i| matches(i)).map(|i| self.row(i)),
        )
    }

    pub fn find(&self, query: &NameQuery, offset: usize, limit: usize) -> Result<Value> {
        let needle = if query.ignore_case {
            query.text.to_ascii_uppercase()
        } else {
            query.text.clone()
        };
        self.page(
            "matches",
            offset,
            limit,
            self.entries()
                .filter(|&i| {
                    [self.name(i), label(i)].iter().any(|name| {
                        let name = if query.ignore_case {
                            name.to_ascii_uppercase()
                        } else {
                            name.clone()
                        };
                        if query.contains {
                            name.contains(&needle)
                        } else {
                            name == needle
                        }
                    })
                })
                .map(|i| self.row(i)),
        )
    }

    pub fn at(&self, pc: u64) -> Value {
        let mut result = self.base();
        result["address"] = json!(hex(pc));
        if let Some(p) = self.offset(pc)
            && let Some(i) = self.owner(p)
            && self.visible(i)
        {
            result["match"] = json!(if p == i { "entry" } else { "body" });
            result["function"] = self.row(i);
        } else {
            result["match"] = json!("unresolved");
            result["function"] = Value::Null;
        }
        result
    }

    pub fn refs(
        &self,
        subject: &Subject,
        direction: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Value> {
        if direction == "references"
            && let Subject::Name(k) = subject
            && (self.cart.review.assets.contains_key(k) || k.contains('_'))
            && let Some(result) = self.asset_refs(k, offset, limit)?
        {
            return Ok(result);
        }
        if direction == "references" && !self.gsu {
            let reg = match subject {
                Subject::Address(v) => u32::try_from(*v).ok().and_then(|pc| self.cart.register(pc)),
                Subject::Name(n) => Some(n.clone()),
            };
            if let Some(name) = reg {
                let refs = self.code.edges.iter().filter(|e| {
                    e.kind == "hardware"
                        && self.source_visible(e)
                        && self.cart.register(e.target).as_deref() == Some(&name)
                });
                if refs.clone().next().is_some() || matches!(subject, Subject::Address(_)) {
                    return self.page(direction,offset,limit,refs.map(|e|{
                        let owner=self.cart.offset(e.source).and_then(|p|self.owner(p));
                        json!({"site":hex(e.source.into()),"target":hex(e.target.into()),"name":name,"kind":"hardware","access":e.evidence,"function":owner.map(|p|self.row(p))})
                    }));
                }
            }
        }
        let target = match subject {
            Subject::Address(v) => self.offset(*v),
            Subject::Name(name) => name
                .strip_prefix("data_")
                .and_then(|s| usize::from_str_radix(s, 16).ok())
                .filter(|&p| p < self.cart.rom_bytes)
                .or_else(|| {
                    name.strip_prefix('L')
                        .filter(|s| s.len() == 6)
                        .and_then(|s| usize::from_str_radix(s, 16).ok())
                        .filter(|&p| p < self.cart.rom_bytes && self.code.cells[p].label)
                })
                .or_else(|| {
                    self.cart
                        .review
                        .names
                        .iter()
                        .find_map(|(&i, n)| (n == name).then_some(i))
                }),
        };
        let Some(target) = target.filter(|&i| self.owner(i).is_none_or(|p| self.visible(p))) else {
            return Ok(json!({"status":"not_found","binary_id":self.id,"source":"snes_discovery"}));
        };
        let mut groups = BTreeMap::<usize, BTreeMap<usize, u32>>::new();
        let mut writers = BTreeMap::<usize, BTreeSet<String>>::new();
        let mut refs = BTreeMap::new();
        for edge in &self.code.edges {
            if !matches!(
                edge.kind,
                "call" | "branch" | "data" | "launch" | "sa1_launch" | "pointer_source"
            ) {
                continue;
            }
            let Some((a, b)) = endpoints(&self.cart, edge) else {
                continue;
            };
            if !self.code.cells[a].is_start() {
                continue;
            }
            let caller = self.owner(a);
            if direction == "references" {
                if edge.kind == "pointer_source" && self.code.cells[b].is_start() {
                    writers
                        .entry(a)
                        .or_default()
                        .insert(hex(edge.target.into()));
                }
                if b == target {
                    // Keep distinct data accesses, coalesce proofs of the same transfer.
                    let access = (edge.kind == "data").then_some(edge.evidence);
                    let (primary, sources) = refs
                        .entry((a, edge.kind, access))
                        .or_insert_with(|| (edge, BTreeSet::new()));
                    sources.insert(edge.evidence);
                    if edge.evidence == "stack_call" || primary.evidence == "observed" {
                        *primary = edge;
                    }
                }
                continue;
            }
            if matches!(edge.kind, "data" | "pointer_source") {
                continue;
            }
            if let (Some(from), Some(to)) = (caller, self.owner(b)) {
                if from == to && edge.kind != "call" {
                    continue;
                }
                let (key, other) = if direction == "callers" {
                    (to, from)
                } else {
                    (from, to)
                };
                if Some(key) == self.owner(target) {
                    groups.entry(other).or_default().insert(a, edge.source);
                }
            }
        }
        let mut answer = if direction == "references" {
            self.page(
                direction,
                offset,
                limit,
                refs.into_iter().map(|((a, _, _), (e, sources))| {
                    let mut row = json!({
                        "site":hex(e.source.into()),"target":hex(e.target.into()),"kind":e.kind,
                        "source_architecture":architecture(&self.cart,e.evidence.starts_with("gsu"),self.cart.offset(e.source).is_some_and(|i|self.code.cells[i].sa1)),"target_architecture":architecture(&self.cart,e.evidence.starts_with("gsu")||e.kind=="launch",self.cart.offset(e.target).is_some_and(|i|self.code.cells[i].sa1)),"evidence":e.evidence,"evidence_sources":sources,"function":self.owner(a).map(|i|self.row(i))
                    });
                    if matches!(e.kind,"call"|"branch") && let Some(sites) = writers.get(&a) {
                        row["pointer_writers"] = json!(sites);
                    }
                    row
                }),
            )?
        } else {
            self.page(
                direction,
                offset,
                limit,
                groups.into_iter().map(|(i, sites)| {
                    let mut row = self.row(i);
                    row["site_count"] = json!(sites.len());
                    row["sites"] = json!(
                        sites
                            .into_values()
                            .take(16)
                            .map(|s| hex(s.into()))
                            .collect::<Vec<_>>()
                    );
                    row
                }),
            )?
        };
        answer["subject"] = json!({"address":hex(self.cart.canonical(target).into()),"function":self.owner(target).map(|i|self.row(i))});
        Ok(answer)
    }
}
