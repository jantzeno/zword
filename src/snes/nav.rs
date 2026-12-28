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

pub struct Index {
    id: String,
    gsu: bool,
    cart: Cartridge,
    code: Discovery,
    entries: BTreeSet<usize>,
    owners: BTreeMap<usize, Option<usize>>,
    lengths: BTreeMap<usize, usize>,
}

pub fn analyze(root: &Path, rom: &str, trace: Option<&str>) -> Result<Value> {
    let path = store::open_snapshot_with_max_bytes(root, rom, Some(view::ROM_LIMIT))?;
    let trace_path = trace
        .map(|id| store::open_snapshot_with_max_bytes(root, id, Some(view::TRACE_LIMIT)))
        .transpose()?;
    let index = Index::build(rom, path.as_path(), trace_path.as_deref())?;
    let mut view = view::View {
        superfx: false,
        rom: rom.into(),
        trace: trace.map(str::to_owned),
    };
    let mut answer = index.coverage();
    answer["binary_id"] = json!(view::publish(root, &view)?);
    if index.cart.superfx() {
        view.superfx = true;
        answer["superfx_binary_id"] = json!(view::publish(root, &view)?);
        answer["superfx_instructions"] =
            json!(index.code.cells.iter().filter(|c| c.gsu.is_some()).count());
    }
    answer["parent_binary_id"] = json!(rom);
    answer["trace_id"] = json!(trace);
    Ok(answer)
}

fn label(offset: usize) -> String {
    format!("L{offset:06X}")
}

fn architecture(gsu: bool) -> &'static str {
    if gsu { "superfx" } else { "65c816" }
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
        let Ok(dir) = store::object_directory(root, id, false) else {
            return Ok(None);
        };
        let Ok(meta) = dir.join("input.bin").symlink_metadata() else {
            return Ok(None);
        };
        let n = meta.len();
        if !meta.is_file()
            || n > view::ROM_LIMIT
            || (n > view::MAX_VIEW && !matches!(n % 32768, 0 | 512))
        {
            return Ok(None);
        }
        let path = store::open_snapshot_with_max_bytes(root, id, Some(view::ROM_LIMIT))?;
        let gsu = if n <= view::MAX_VIEW {
            let Some(v) = view::read(&path)? else {
                return Ok(None);
            };
            v.superfx
        } else {
            false
        };
        if n > view::MAX_VIEW
            && crate::artifact::kind(&path)? != crate::artifact::ArtifactKind::Snes
        {
            return Ok(None);
        }
        let (rom, trace) = view::inputs(root, path)?;
        let mut index = Self::build(id, &rom, trace.as_deref())?;
        ensure!(!gsu || index.cart.superfx(), "expected Super FX cartridge");
        index.gsu = gsu;
        Ok(Some(index))
    }

    fn build(id: &str, path: &Path, trace: Option<&Path>) -> Result<Self> {
        let mut f = File::open(path)?;
        let length = f.metadata()?.len();
        let (report, raw) = super::read(&mut f, length)?;
        let cart = report.cartridge;
        if let Some(reason) = cart.unsupported {
            anyhow::bail!("{reason}");
        }
        let code = discovery::discover(&cart, &raw[cart.prefix_bytes..], trace)?;
        Ok(Self::from_code(id, cart, code))
    }

    fn from_code(id: &str, cart: Cartridge, code: Discovery) -> Self {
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
            if matches!(e.kind, "call" | "entry" | "launch")
                || (e.kind == "branch" && matches!(e.evidence, "pointer" | "observed"))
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
            id: id.to_string(),
            gsu: false,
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
        self.code.cells[i].gsu.is_some() == self.gsu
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
    fn row(&self, i: usize) -> Value {
        json!({"address":hex(self.cart.canonical(i).into()),"name":label(i),"rom_offset":i,
            "architecture":architecture(self.code.cells[i].gsu.is_some()),"file_offset":self.cart.prefix_bytes+i,"name_inferred_from":"rom_offset",
            "evidence":if self.code.cells[i].observed!=0 {"observed"}else{"inferred"},
            "code_bytes":self.lengths[&i],"extent":"reachable_instructions","decompilable":false})
    }
    fn base(&self) -> Value {
        json!({"status":"partial","source":"snes_discovery","binary_id":self.id,
            "architecture":architecture(self.gsu),"limit_reached":self.code.limited})
    }
    pub fn coverage(&self) -> Value {
        let mut answer = self.base();
        let mut instructions = 0;
        let mut bytes = 0;
        let mut observed = 0;
        for c in &self.code.cells {
            if c.is_start() && c.gsu.is_some() == self.gsu {
                instructions += 1;
                bytes += usize::from(c.size);
                observed += usize::from(c.observed != 0);
            }
        }
        answer["coverage"] = json!({"functions":self.entries().count(),"instructions":instructions,
            "observed_starts":observed,"inferred_starts":instructions-observed,
            "code_bytes":bytes,"rom_bytes":self.cart.rom_bytes,
            "unresolved_transfers":self.code.edges.iter().filter(|e|e.kind=="candidate" && e.evidence.starts_with("gsu")==self.gsu).count()});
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
        let mut total = 0;
        let mut rows = Vec::new();
        for item in items {
            if total >= offset && rows.len() < limit {
                rows.push(item);
            }
            total += 1;
        }
        ensure!(offset <= total, "offset exceeds total {total}");
        out["offset"] = json!(offset);
        out["total"] = json!(total);
        out["next_offset"] = json!((offset + rows.len() < total).then_some(offset + rows.len()));
        out[key] = Value::Array(rows);
        Ok(out)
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
            let name = label(i);
            q.address.is_none_or(|v| self.offset(v) == Some(i))
                && q.containing
                    .is_none_or(|v| self.offset(v).and_then(|n| self.owner(n)) == Some(i))
                && q.status
                    .is_none_or(|s| s == lookup::FunctionStatus::Partial)
                && q.name.as_ref().is_none_or(|a| {
                    if q.ignore_case {
                        a.eq_ignore_ascii_case(&name)
                    } else {
                        a == &name
                    }
                })
                && q.name_contains.as_ref().is_none_or(|v| {
                    if q.ignore_case {
                        name.contains(&v.to_ascii_uppercase())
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
                    if query.contains {
                        label(i).contains(&needle)
                    } else {
                        label(i) == needle
                    }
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
        let target = match subject {
            Subject::Address(v) => self.offset(*v),
            Subject::Name(name) => name
                .strip_prefix('L')
                .filter(|s| s.len() == 6)
                .and_then(|s| usize::from_str_radix(s, 16).ok())
                .filter(|&p| p < self.cart.rom_bytes && self.code.cells[p].label),
        };
        let Some(target) = target.filter(|&i| self.owner(i).is_none_or(|p| self.visible(p))) else {
            return Ok(json!({"status":"not_found","binary_id":self.id,"source":"snes_discovery"}));
        };
        let mut groups = BTreeMap::<usize, BTreeSet<u32>>::new();
        let mut refs = Vec::new();
        for edge in &self.code.edges {
            if !matches!(edge.kind, "call" | "branch" | "data" | "launch") {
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
                if b == target {
                    refs.push((edge, caller));
                }
                continue;
            }
            if edge.kind == "data" {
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
                    groups.entry(other).or_default().insert(edge.source);
                }
            }
        }
        let mut answer = if direction == "references" {
            self.page(
                direction,
                offset,
                limit,
                refs.into_iter().map(|(e, f)| {
                    json!({
                        "site":hex(e.source.into()),"target":hex(e.target.into()),"kind":e.kind,
                        "source_architecture":architecture(e.evidence.starts_with("gsu")),"target_architecture":architecture(e.evidence.starts_with("gsu")||e.kind=="launch"),"evidence":e.evidence,"function":f.map(|i|self.row(i))
                    })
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
                            .into_iter()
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
