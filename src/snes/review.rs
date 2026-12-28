//! Store both processors' decisions on the CPU recipe. Raw snapshots never
//! consult annotations and switching traces selects a separate history.
use super::{
    Cartridge, cpu,
    discovery::{self, Cell, Discovery},
    gsu, view,
};
use crate::{
    annotations::{self, Applied, Edit, Source, WriteOptions},
    store,
};
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    path::Path,
};

const KIND: &str = "snes_review";
type Decisions = BTreeMap<String, Value>;

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Decision {
    Asset {
        address: String,
        length: usize,
        format: String,
        #[serde(default)]
        params: super::nav::assets::Params,
    },
    Reject {
        asset: String,
    },
    Entry {
        address: String,
        mode: Option<String>,
    },
    Data {
        address: String,
        length: usize,
    },
    Table {
        address: String,
        count: usize,
        width: usize,
        site: String,
    },
    Target {
        address: String,
        target: String,
    },
    Map {
        address: String,
        target: String,
        length: usize,
    },
    Label {
        address: String,
        name: String,
    },
    Comment {
        address: String,
        text: String,
    },
}

#[derive(Debug, Default)]
pub(super) struct Review {
    pub revision: u64,
    pub assets: BTreeMap<String, (usize, usize, String, super::nav::assets::Params)>,
    pub tables: BTreeMap<usize, usize>,
    pub rejected: BTreeSet<String>,
    pub sa1: BTreeSet<usize>,
    pub names: BTreeMap<usize, String>,
    pub comments: BTreeMap<usize, String>,
    pub targets: BTreeMap<usize, BTreeSet<u32>>,
    processors: BTreeMap<usize, (bool, bool)>,
    pub copies: Vec<(u32, usize, usize)>,
    entries: BTreeMap<usize, (u32, cpu::State, Option<gsu::Mode>)>,
    data: Vec<(usize, usize, bool)>,
}

fn addr(s: &str) -> Result<u32> {
    let v = u32::from_str_radix(s.strip_prefix("0x").unwrap_or(s), 16)?;
    ensure!(v <= 0xffffff, "expected a 24-bit hex address");
    Ok(v)
}

fn saved(root: &Path, id: &str, revision: Option<u64>) -> Result<(u64, Decisions)> {
    let set = annotations::load(root, id)?;
    let n = revision.unwrap_or(set.revision());
    ensure!(n <= set.revision(), "unknown review revision {n}");
    if n == set.revision() {
        return Ok((
            n,
            set.kind(KIND)
                .map(|(k, e)| (k.to_owned(), e.value.clone()))
                .collect(),
        ));
    }
    let mut data = Decisions::new();
    for r in 1..=n {
        for edit in annotations::read_revision(root, id, r)?
            .context("missing review history")?
            .edits
        {
            if edit.kind == KIND {
                if let Some(v) = edit.value {
                    data.insert(edit.key, v);
                } else {
                    data.remove(&edit.key);
                }
            }
        }
    }
    Ok((n, data))
}

pub(super) fn load(
    root: &Path,
    path: &Path,
    revision: Option<u64>,
    cart: &mut Cartridge,
    rom: &[u8],
) -> Result<()> {
    if let Some(v) = view::read(path)? {
        super::capture::load(root, &v, cart, &rom[..cart.rom_bytes])?;
        let (r, set) = saved(root, &v.owner()?, revision)?;
        cart.review = Review::parse(cart, rom, r, set)?;
    } else {
        ensure!(
            revision.is_none(),
            "revision requires a saved SNES analysis"
        );
    }
    Ok(())
}

pub fn refine(
    root: &Path,
    id: &str,
    edits: Vec<Value>,
    expected: Option<u64>,
    by: Source,
) -> Result<Value> {
    ensure!((1..=256).contains(&edits.len()), "expected 1 to 256 edits");
    let path = store::open_snapshot_with_max_bytes(root, id, Some(view::MAX_VIEW))?;
    let v = view::read(&path)?.context("select a saved SNES analysis")?;
    let owner = v.owner()?;
    let (n, mut set) = saved(root, &owner, None)?;
    ensure!(
        expected.is_none_or(|r| r == n),
        "revision conflict, current revision {n}"
    );
    let mut changes = Vec::new();
    let mut seen = BTreeSet::new();
    for mut value in edits {
        let obj = value.as_object_mut().context("expected edit object")?;
        let key = obj.remove("key").context("missing key")?;
        let key = key.as_str().context("expected string key")?;
        ensure!(
            (1..=64).contains(&key.len())
                && key
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c)),
            "invalid review key"
        );
        let key = format!(
            "{}-{key}",
            if v.sa1 {
                "sa1"
            } else if v.superfx {
                "gsu"
            } else {
                "cpu"
            }
        );
        ensure!(seen.insert(key.clone()), "duplicate edit key");
        if value == json!({"kind":"remove"}) {
            set.remove(&key).context("unknown review key")?;
            changes.push(Edit::remove(KIND, key));
        } else {
            set.insert(key.clone(), value.clone());
            changes.push(Edit::set(KIND, key, value));
        }
    }
    let (path, trace) = view::inputs(root, path)?;
    let mut f = File::open(path)?;
    let len = f.metadata()?.len();
    let (report, raw) = super::read(&mut f, len)?;
    let mut cart = report.cartridge;
    ensure!(
        cart.unsupported.is_none()
            && (!v.superfx || cart.superfx())
            && (!v.sa1 || cart.mapper == "sa1"),
        "incompatible cartridge"
    );
    let rom = &raw[cart.prefix_bytes..][..cart.rom_bytes];
    super::capture::load(root, &v, &mut cart, rom)?;
    cart.review = Review::parse(&cart, rom, n, set)?;
    discovery::discover(&cart, rom, trace.as_deref())?;
    let revision = match annotations::apply(
        root,
        &owner,
        &changes,
        &WriteOptions {
            by,
            author: None,
            expected_revision: Some(n),
        },
    )? {
        Applied::Applied { revision, .. } | Applied::Unchanged { revision, .. } => revision,
        Applied::Conflict { revision, .. } => {
            bail!("revision conflict, current revision {revision}")
        }
        Applied::Rejected { errors, .. } => bail!("invalid review edits {errors:?}"),
    };
    Ok(json!({"binary_id":id,"review_id":owner,"revision":revision}))
}

impl Review {
    fn parse(cart: &Cartridge, rom: &[u8], revision: u64, set: Decisions) -> Result<Self> {
        let mut out = Self {
            revision,
            ..Default::default()
        };
        ensure!(set.len() <= 4096, "review limit exceeded");
        let mut labels = BTreeSet::new();
        for (key, v) in set {
            let fx = key.starts_with("gsu-");
            ensure!(
                if fx {
                    cart.superfx()
                } else {
                    key.starts_with("cpu-") || (key.starts_with("sa1-") && cart.mapper == "sa1")
                },
                "invalid review processor"
            );
            let offset = |pc: u32| {
                if fx {
                    cart.gsu_offset(pc)
                } else {
                    cart.offset(pc)
                }
            };
            let loc = |s: &str, n: usize| -> Result<usize> {
                let pc = addr(s)?;
                let p = offset(pc).context("unmapped address")?;
                ensure!(
                    n != 0
                        && n <= cart.bank_size() - p % cart.bank_size()
                        && (p + n <= cart.header().start || p >= cart.header().end)
                        && offset(pc + n as u32 - 1) == Some(p + n - 1),
                    "range crosses header or mapping"
                );
                Ok(p)
            };
            let mut transfer_site = None;
            match serde_json::from_value::<Decision>(v)
                .with_context(|| format!("invalid decision {key}"))?
            {
                Decision::Asset {
                    address,
                    length,
                    format,
                    params,
                } => {
                    let p = offset(addr(&address)?).context("unmapped asset")?;
                    ensure!(
                        length > 0
                            && length <= cart.rom_bytes - p
                            && (p + length <= cart.header().start || p >= cart.header().end),
                        "asset out of range or overlaps header"
                    );
                    params.check(&format, length)?;
                    out.assets.insert(key.clone(), (p, length, format, params));
                }
                Decision::Reject { asset } => {
                    super::nav::assets::validate_key(&asset)?;
                    out.rejected.insert(asset);
                }
                Decision::Entry { address, mode } => {
                    let p = loc(&address, 1)?;
                    if key.starts_with("sa1-") {
                        out.sa1.insert(p);
                    }
                    let (state, gsu) = if cart.spc.is_some() {
                        ensure!(mode.is_none(), "SPC700 has fixed operand widths");
                        (cpu::State::default(), None)
                    } else if fx {
                        (
                            cpu::State::default(),
                            Some(gsu::Mode::parse(mode.as_deref())?),
                        )
                    } else {
                        (
                            cpu::State::parse(mode.as_deref().context("CPU entry requires mode")?)?,
                            None,
                        )
                    };
                    ensure!(
                        out.entries
                            .insert(p, (addr(&address)?, state, gsu))
                            .is_none(),
                        "duplicate entry"
                    );
                }
                Decision::Data { address, length } => {
                    out.data.push((loc(&address, length)?, length, false))
                }
                Decision::Table {
                    address,
                    count,
                    width,
                    site,
                } => {
                    ensure!(
                        (1..=256).contains(&count) && matches!(width, 2 | 3),
                        "expected 1..256 two or three byte pointers"
                    );
                    let p = loc(&address, count * width)?;
                    out.tables.insert(p, width);
                    out.data.push((p, count * width, true));
                    let site_offset = loc(&site, 1)?;
                    transfer_site = Some(site_offset);
                    let targets = out.targets.entry(site_offset).or_default();
                    for b in rom[p..p + count * width].chunks_exact(width) {
                        let bank = if width == 2 {
                            addr(&site)? & 0xff0000
                        } else {
                            u32::from(b[2]) << 16
                        };
                        targets.insert(bank | u32::from(u16::from_le_bytes([b[0], b[1]])));
                    }
                }
                Decision::Target { address, target } => {
                    loc(&target, 1)?;
                    let site_offset = loc(&address, 1)?;
                    transfer_site = Some(site_offset);
                    out.targets
                        .entry(site_offset)
                        .or_default()
                        .insert(addr(&target)?);
                }
                Decision::Map {
                    address,
                    target,
                    length,
                } => {
                    let p = loc(&address, length)?;
                    let start = addr(&target)?;
                    let end = start + length as u32;
                    ensure!(
                        !fx && cart.spc.is_none()
                            && (0x7e0000..0x800000).contains(&start)
                            && start >> 16 == (end - 1) >> 16
                            && out
                                .copies
                                .iter()
                                .all(|&(a, _, n)| end <= a || start >= a + n as u32),
                        "invalid or overlapping WRAM copy"
                    );
                    out.copies.push((start, p, length));
                }
                Decision::Label { address, name } => {
                    let upper = name.to_ascii_uppercase();
                    ensure!(
                        (2..=64).contains(&name.len())
                            && name.as_bytes()[0].is_ascii_alphabetic()
                            && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
                            && !(upper.starts_with('L')
                                && upper.len() == 7
                                && upper[1..].bytes().all(|b| b.is_ascii_hexdigit()))
                            && labels.insert(upper)
                            && out.names.insert(loc(&address, 1)?, name).is_none(),
                        "invalid or duplicate label"
                    );
                }
                Decision::Comment { address, text } => {
                    ensure!(
                        (1..=512).contains(&text.len())
                            && !text.chars().any(char::is_control)
                            && out.comments.insert(loc(&address, 1)?, text).is_none(),
                        "invalid or duplicate comment"
                    );
                }
            }
            if let Some(p) = transfer_site {
                let processor = (fx, key.starts_with("sa1-"));
                ensure!(
                    out.processors
                        .insert(p, processor)
                        .is_none_or(|old| old == processor)
                        && out.targets[&p].len() <= 256,
                    "conflicting processor or too many reviewed targets at one site"
                );
            }
        }
        Ok(out)
    }

    pub fn reserve(&self, cart: &Cartridge, rom: &[u8], cells: &mut [Cell]) -> Result<()> {
        for &(p, n, table) in &self.data {
            for c in &mut cells[p..p + n] {
                ensure!(c.size == 0 && !c.manual, "data overlaps trace or review");
                c.manual = true;
                c.pointer = table;
            }
            cells[p].label = true;
        }
        for (&p, &(_, state, mode)) in &self.entries {
            let len = if cart.spc.is_some() {
                super::spc::decode(&rom[p..], p as u16).map(|o| o.len)
            } else if let Some(m) = mode {
                gsu::decode(&rom[p..], m).map(|o| o.len)
            } else {
                cpu::decode(&rom[p..], state).map(|o| o.len)
            }
            .map_err(|_| anyhow::anyhow!("ambiguous or truncated entry"))?;
            ensure!(
                p % cart.bank_size() + len <= cart.bank_size()
                    && !cart.header().contains(&(p + len - 1)),
                "entry crosses mapping"
            );
            if cells[p].observed != 0 {
                ensure!(
                    mode.is_none() && cells[p].state == state,
                    "entry conflicts with trace"
                );
            } else {
                for c in &mut cells[p..p + len] {
                    ensure!(c.size == 0 && !c.manual, "entry overlaps trace or review");
                    c.size = Cell::OPERAND;
                }
                cells[p].state = state;
                cells[p].gsu = mode;
                cells[p].size = len as u8;
            }
            cells[p].sa1 = self.sa1.contains(&p);
            cells[p].manual = true;
            cells[p].label = true;
        }
        Ok(())
    }

    pub fn entries(&self) -> impl Iterator<Item = (u32, cpu::State, Option<gsu::Mode>)> + '_ {
        self.entries.values().copied()
    }

    pub fn validate(&self, cart: &Cartridge, d: &mut Discovery) -> Result<()> {
        for &p in self.names.keys().chain(self.comments.keys()) {
            ensure!(
                d.cells[p].size != Cell::OPERAND,
                "annotation inside instruction"
            );
            d.cells[p].label = true;
        }
        if self.targets.is_empty() {
            return Ok(());
        }
        let mut proved = BTreeSet::new();
        for e in d.edges.iter().filter(|e| e.evidence.ends_with("review")) {
            let fx = e.evidence.starts_with("gsu");
            let map = |pc| {
                if fx {
                    cart.gsu_offset(pc)
                } else {
                    cart.offset(pc)
                }
            };
            if let (Some(p), Some(q)) = (map(e.source), map(e.target)) {
                let (a, b) = (d.cells[p], d.cells[q]);
                if a.is_start()
                    && b.is_start()
                    && a.sa1 == b.sa1
                    && a.gsu.is_some() == fx
                    && b.gsu.is_some() == fx
                    && self.processors.get(&p) == Some(&(fx, a.sa1))
                {
                    proved.insert((p, e.target));
                }
            }
        }
        for (&p, targets) in &self.targets {
            ensure!(
                targets.iter().all(|dest| proved.contains(&(p, *dest))),
                "target requires a reachable indirect transfer and decodable destination on the selected processor"
            );
        }
        Ok(())
    }
}
