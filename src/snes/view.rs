//! Store a recipe for one immutable analysis. Never select a trace by recency.
use crate::store;
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};

pub(crate) const MAGIC: [u8; 8] = *b"ZWSNES01";
pub(crate) const ROM_LIMIT: u64 = (super::MAX_ROM + 512) as u64;
pub(crate) const TRACE_LIMIT: u64 = 32 * 1024 * 1024;
pub(super) const MAX_VIEW: u64 = 512;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct View {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub superfx: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sa1: bool,
    pub rom: String,
    pub trace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture: Option<String>,
}

impl View {
    pub(super) fn owner(&self) -> Result<String> {
        use sha2::{Digest, Sha256};
        let mut bytes = MAGIC.to_vec();
        serde_json::to_writer(
            &mut bytes,
            &Self {
                superfx: false,
                sa1: false,
                rom: self.rom.clone(),
                trace: self.trace.clone(),
                capture: self.capture.clone(),
            },
        )?;
        Ok(format!("{:x}", Sha256::digest(bytes)))
    }
}

pub(crate) fn read(path: &Path) -> Result<Option<View>> {
    let mut f = File::open(path)?;
    if f.metadata()?.len() > MAX_VIEW {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    f.by_ref().take(MAX_VIEW + 1).read_to_end(&mut bytes)?;
    let Some(payload) = bytes.strip_prefix(&MAGIC) else {
        return Ok(None);
    };
    ensure!(bytes.len() as u64 <= MAX_VIEW, "oversized SNES view");
    let view: View = serde_json::from_slice(payload)?;
    ensure!(!(view.sa1 && view.superfx), "invalid processor selection");
    store::validate_binary_id(&view.rom)?;
    if let Some(id) = &view.trace {
        store::validate_binary_id(id)?;
    }
    if let Some(id) = &view.capture {
        store::validate_binary_id(id)?;
    }
    Ok(Some(view))
}

pub(super) fn inputs(root: &Path, path: PathBuf) -> Result<(PathBuf, Option<PathBuf>)> {
    let Some(view) = read(&path)? else {
        return Ok((path, None));
    };
    let rom = store::open_snapshot_with_max_bytes(root, &view.rom, Some(ROM_LIMIT))?;
    let trace = view
        .trace
        .map(|id| store::open_snapshot_with_max_bytes(root, &id, Some(TRACE_LIMIT)))
        .transpose()?;
    Ok((rom, trace))
}

pub(super) fn publish(root: &Path, view: &View) -> Result<String> {
    let mut bytes = MAGIC.to_vec();
    serde_json::to_writer(&mut bytes, view)?;
    Ok(crate::native_view::publish(root, &bytes)?.binary_id)
}
