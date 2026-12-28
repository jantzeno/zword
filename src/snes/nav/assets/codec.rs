//! Strict byte decoders. All offsets here are relative to the stored asset.
use super::{Asset, Catalog, Index, Params};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::borrow::Cow;

const MAX: usize = 4 * 1024 * 1024;
pub(super) fn decompress(src: &[u8], format: &str) -> Result<(Vec<u8>, usize)> {
    let mut i = 0;
    let mut take = || -> Result<u8> {
        let x = *src.get(i).context("truncated stream")?;
        i += 1;
        Ok(x)
    };
    let mut out = Vec::new();
    if format == "byte_rle" {
        let tag = take()?;
        loop {
            let b = take()?;
            if b == tag {
                let n = usize::from(take()?);
                if n == 0 {
                    break;
                }
                ensure!(out.len() + n <= MAX, "RLE output limit");
                out.resize(out.len() + n, *out.last().context("RLE before literal")?);
            } else {
                ensure!(out.len() < MAX, "RLE output limit");
                out.push(b);
            }
        }
    } else {
        ensure!(format == "lc_lz2", "unsupported compression");
        loop {
            let cmd = take()?;
            if cmd == 255 {
                break;
            }
            let (op, n) = if cmd < 224 {
                (cmd >> 5, usize::from(cmd & 31) + 1)
            } else {
                (
                    (cmd >> 2) & 7,
                    (usize::from(cmd & 3) << 8) + usize::from(take()?) + 1,
                )
            };
            ensure!(out.len() + n <= MAX, "LZ2 output limit");
            match op {
                0 => {
                    for _ in 0..n {
                        out.push(take()?);
                    }
                }
                1 => out.resize(out.len() + n, take()?),
                2 => {
                    let pair = [take()?, take()?];
                    out.extend((0..n).map(|i| pair[i & 1]));
                }
                3 => {
                    let x = take()?;
                    out.extend((0..n).map(|i| x.wrapping_add(i as u8)));
                }
                4 => {
                    let p = usize::from(u16::from_be_bytes([take()?, take()?]));
                    ensure!(p < out.len(), "LZ2 source outside decoded prefix");
                    for j in 0..n {
                        out.push(out[p + j]);
                    }
                }
                _ => bail!("reserved LZ2 command"),
            }
        }
    }
    ensure!(!out.is_empty(), "empty stream");
    Ok((out, i))
}

fn source<'a>(idx: &'a Index, a: &Asset) -> Result<(Cow<'a, [u8]>, usize)> {
    let src = &idx.rom[a.offset..a.end()];
    if let Some(f) = &a.params.compression {
        let (data, n) = decompress(src, f)?;
        Ok((Cow::Owned(data), n))
    } else {
        Ok((Cow::Borrowed(src), src.len()))
    }
}

fn word(b: &[u8]) -> u16 {
    u16::from_le_bytes([b[0], b[1]])
}
fn palette(b: &[u8]) -> Result<Vec<[u8; 4]>> {
    ensure!(
        (2..=512).contains(&b.len()) && b.len() % 2 == 0,
        "invalid palette size"
    );
    let color = |v: u16| {
        let v = (v & 31) as u8;
        (v << 3) | (v >> 2)
    };
    Ok(b.chunks_exact(2)
        .map(|pair| {
            let n = word(pair);
            [color(n), color(n >> 5), color(n >> 10), 255]
        })
        .collect())
}
fn tile_pixels(b: &[u8], kind: &str) -> Result<(usize, Vec<u8>)> {
    let depth = match kind {
        "tiles2" => 2,
        "tiles4" => 4,
        "tiles8" | "mode7" => 8,
        _ => bail!("expected a tile set"),
    };
    ensure!(
        b.len() % (8 * depth) == 0 && b.len() / depth <= MAX / 8,
        "invalid tile byte count"
    );
    if kind == "mode7" {
        return Ok((depth, b.to_vec()));
    }
    let mut pixels = Vec::with_capacity(b.len() * 8 / depth);
    for tile in b.chunks_exact(8 * depth) {
        for y in 0..8 {
            for x in (0..8).rev() {
                let mut pixel = 0;
                for plane in 0..depth {
                    pixel |= ((tile[16 * (plane / 2) + 2 * y + (plane & 1)] >> x) & 1) << plane;
                }
                pixels.push(pixel);
            }
        }
    }
    Ok((depth, pixels))
}
fn png(
    w: usize,
    h: usize,
    mut pixel: impl FnMut(usize, usize) -> Result<[u8; 4]>,
) -> Result<Vec<u8>> {
    ensure!(
        (1..=4096).contains(&w) && (1..=4096).contains(&h) && w * h <= MAX,
        "image dimensions exceed preview limit"
    );
    let mut rgba8 = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        for x in 0..w {
            rgba8.extend(pixel(x, y)?);
        }
    }
    let mut out = vec![];
    crate::artifact::ps_tim_media::write_png(
        &crate::ps_tim::TimRgba8 {
            width: w as u16,
            height: h as u16,
            selected_palette: None,
            stp_pixels: 0,
            rgba8,
        },
        &mut out,
    )?;
    Ok(out)
}

fn wav(b: &[u8], params: &Params) -> Result<(Vec<u8>, Value)> {
    ensure!(
        !b.is_empty() && b.len() % 9 == 0 && b.len() <= 65536,
        "invalid BRR block size"
    );
    let rate = params.rate.unwrap_or(32000);
    let mut v = crate::ps_vag::wav_header(rate, (b.len() / 9 * 32) as u32).to_vec();
    let (mut recent, mut older) = (0i32, 0i32);
    for (i, chunk) in b.chunks_exact(9).enumerate() {
        let header = chunk[0];
        ensure!(
            (header & 1 != 0) == (i + 1 == b.len() / 9),
            "invalid BRR end flag"
        );
        let shift = header >> 4;
        for &pair in &chunk[1..] {
            for x in [pair >> 4, pair & 15] {
                let n = i32::from((x as i8) << 4) >> 4;
                let delta = if shift <= 12 {
                    (n << shift) >> 1
                } else if n < 0 {
                    -2048
                } else {
                    0
                };
                let half = older >> 1;
                let prediction = match (header >> 2) & 3 {
                    1 => (recent >> 1) + ((-recent) >> 5),
                    2 => recent - half + (half >> 4) + ((-3 * recent) >> 6),
                    3 => recent - half + ((-13 * recent) >> 7) + ((3 * half) >> 4),
                    _ => 0,
                };
                let sample = ((prediction + delta).clamp(-32768, 32767) * 2) as i16;
                v.extend(sample.to_le_bytes());
                older = recent;
                recent = sample.into();
            }
        }
    }
    let looping = b[b.len() - 9] & 2 != 0;
    ensure!(
        params
            .loop_offset
            .is_none_or(|n| looping && n % 9 == 0 && n < b.len()),
        "invalid BRR loop point"
    );
    Ok((
        v,
        json!({"rate":rate,"samples":b.len()/9*16,"loop":looping,"loop_sample":params.loop_offset.map(|n|n/9*16)}),
    ))
}

#[derive(Default)]
pub(super) struct Preview {
    pub files: Vec<(&'static str, Vec<u8>)>,
    pub metadata: Value,
}
impl Preview {
    fn json(&mut self, v: Value) -> Result<()> {
        self.files.push(("json", serde_json::to_vec(&v)?));
        Ok(())
    }
}

pub(super) fn decode(idx: &Index, c: &Catalog, a: &Asset) -> Result<Preview> {
    let (bytes, consumed) = source(idx, a)?;
    let b = bytes.as_ref();
    let p = &a.params;
    let mut out = Preview {
        metadata: json!({"consumed":consumed,"decoded_bytes":b.len()}),
        files: vec![],
    };
    if p.compression.is_some() {
        out.files.push(("decoded", b.to_vec()));
    }
    let dependency = |key: &str| -> Result<&Asset> {
        let d = c.assets.get(key).context("missing dependency")?;
        ensure!(
            !d.conflict && d.evidence != "candidate",
            "unconfirmed dependency"
        );
        Ok(d)
    };
    let colors = if let Some(key) = &p.palette {
        let d = dependency(key)?;
        ensure!(d.kind == "palette", "expected palette");
        Some(palette(&source(idx, d)?.0)?)
    } else {
        None
    };
    let shade = |index: usize, depth: usize, bank: usize| -> Result<[u8; 4]> {
        if let Some(colors) = &colors {
            let base = if depth == 8 { 0 } else { bank << depth };
            Ok(*colors
                .get(base + index)
                .context("palette index out of range")?)
        } else {
            let gray = (index * 255 / ((1 << depth) - 1)) as u8;
            Ok([gray, gray, gray, 255])
        }
    };
    let grid = |count: usize, default: usize| -> Result<(usize, usize)> {
        let w = p.width.unwrap_or(default);
        ensure!(w > 0 && count > 0, "empty grid");
        let h = count.div_ceil(w);
        ensure!(p.height.is_none_or(|v| v == h), "grid height mismatch");
        Ok((w, h))
    };
    match a.kind.as_str() {
        "raw" => {}
        "text" => {
            let text = std::str::from_utf8(b.strip_suffix(&[0]).unwrap_or(b))?;
            ensure!(
                !text.is_empty()
                    && text
                        .chars()
                        .all(|x| !x.is_control() || matches!(x, '\r' | '\n' | '\t')),
                "non-printable text"
            );
            out.files.push(("txt", text.as_bytes().to_vec()));
        }
        "palette" => {
            let colors = palette(b)?;
            let w = colors.len().min(16);
            let h = colors.len().div_ceil(w);
            out.files.push((
                "png",
                png(w * 12, h * 12, |x, y| {
                    Ok(colors.get(y / 12 * w + x / 12).copied().unwrap_or_default())
                })?,
            ));
            out.json(json!({"rgba":colors}))?;
        }
        "tiles2" | "tiles4" | "tiles8" | "mode7" => {
            let (depth, pixels) = tile_pixels(b, &a.kind)?;
            let count = pixels.len() / 64;
            let (w, h) = grid(count, count.min(16))?;
            out.metadata["tiles"] = json!(count);
            out.metadata["palette"] = json!(p.palette.as_deref().unwrap_or("grayscale"));
            out.files.push((
                "png",
                png(w * 8, h * 8, |x, y| {
                    let n = (y / 8 * w + x / 8) * 64 + (y % 8) * 8 + x % 8;
                    pixels
                        .get(n)
                        .map_or(Ok([0; 4]), |&v| shade(v as usize, depth, 0))
                })?,
            ));
        }
        "tilemap" | "level" => {
            let stride = if a.kind == "level" { 1 } else { 2 };
            ensure!(
                b.len() % stride == 0 && b.len() / stride <= 65536,
                "invalid map size"
            );
            let count = b.len() / stride;
            let (w, h) = grid(count, 0)?;
            ensure!(w * h == count, "incomplete grid");
            let cells = b
                .chunks_exact(stride)
                .map(|v| {
                    if stride == 1 {
                        u16::from(v[0])
                    } else {
                        word(v)
                    }
                })
                .collect::<Vec<_>>();
            let listing=cells.iter().map(|&x|if stride==1{json!(x)}else{json!({"tile":x&1023,"palette":(x>>10)&7,"priority":x&8192!=0,"flip_x":x&16384!=0,"flip_y":x&32768!=0})}).collect::<Vec<_>>();
            out.json(json!({"width":w,"height":h,"cells":listing}))?;
            if let Some(key) = &p.tiles {
                let t = dependency(key)?;
                let (depth, tiles) = tile_pixels(&source(idx, t)?.0, &t.kind)?;
                let rendered = png(w * 8, h * 8, |x, y| {
                    let cell = cells[y / 8 * w + x / 8] as usize;
                    let col = if cell & 16384 != 0 { 7 - x % 8 } else { x % 8 };
                    let row = if cell & 32768 != 0 { 7 - y % 8 } else { y % 8 };
                    let px = *tiles
                        .get((cell & 1023) * 64 + row * 8 + col)
                        .context("tile index out of bounds")?;
                    shade(px as usize, depth, (cell >> 10) & 7)
                })?;
                out.files.push(("png", rendered));
            }
        }
        "oam" => {
            ensure!(b.len() == 544, "expected a complete OAM snapshot");
            let mut rows = vec![];
            for (i, obj) in b[..512].chunks_exact(4).enumerate() {
                let high = (b[512 + i / 4] >> (2 * (i % 4))) & 3;
                let x = i16::from(obj[0]) - i16::from(high & 1) * 256;
                rows.push(json!({"x":x,"y":obj[1],"large":high&2!=0,"tile":word(&obj[2..])&511,"palette":(obj[3]>>1)&7,"priority":(obj[3]>>4)&3,"flip_x":obj[3]&64!=0,"flip_y":obj[3]&128!=0}));
            }
            out.json(json!(rows))?;
            if let Some(key) = &p.tiles {
                let t = dependency(key)?;
                ensure!(t.kind == "tiles4", "OAM requires 4 bpp tiles");
                let (_, tiles) = tile_pixels(&source(idx, t)?.0, &t.kind)?;
                out.files.push((
                    "png",
                    png(128, 64, |x, y| {
                        let obj = &b[(y / 8 * 16 + x / 8) * 4..];
                        let tile = word(&obj[2..]) as usize & 511;
                        let row = if obj[3] & 128 != 0 { 7 - y % 8 } else { y % 8 };
                        let col = if obj[3] & 64 != 0 { 7 - x % 8 } else { x % 8 };
                        let px = *tiles
                            .get(tile * 64 + row * 8 + col)
                            .context("sprite tile out of bounds")?;
                        if px == 0 {
                            Ok([0; 4])
                        } else {
                            shade(px as usize, 4, (obj[3] as usize >> 1) & 7)
                        }
                    })?,
                ));
                out.metadata["preview"] = json!("base tiles in OAM order");
            }
        }
        "brr" => {
            let (audio, info) = wav(b, p)?;
            out.metadata["audio"] = info;
            out.files.push(("wav", audio));
        }
        "directory" => {
            ensure!(
                b.len() % 4 == 0 && b.len() <= 1024,
                "invalid sound directory"
            );
            out.json(json!(
                b.chunks_exact(4)
                    .map(|e| json!({"start":word(e),"loop":word(&e[2..])}))
                    .collect::<Vec<_>>()
            ))?;
        }
        "records" => {
            let count = a.record_count.unwrap();
            out.metadata["record_count"] = json!(count);
            let mut index = json!({"width":p.width,"count":count});
            index["records"] = Value::Array((0..count).map(|i| idx.record(a, i)).collect());
            out.json(index)?;
        }
        "pointers" | "script" | "table" => {
            let width = p.width.unwrap_or(if a.kind == "table" { 1 } else { 2 });
            ensure!(
                (1..=4).contains(&width)
                    && (a.kind == "table" || matches!(width, 2 | 3))
                    && b.len() % width == 0
                    && b.len() / width <= 65536,
                "invalid table width or count"
            );
            let mut csv = String::from("index,value\n");
            let mut values = vec![];
            for (i, entry) in b.chunks_exact(width).enumerate() {
                let mut v = entry
                    .iter()
                    .rev()
                    .fold(0u32, |acc, &x| (acc << 8) | u32::from(x));
                if a.kind != "table"
                    && width == 2
                    && let Some(bank) = p.bank
                {
                    v |= u32::from(bank) << 16;
                }
                values.push(v);
                csv.push_str(&format!("{i},{v}\n"));
            }
            out.json(json!({"width":width,"values":values}))?;
            out.files.push(("csv", csv.into_bytes()));
        }
        _ => bail!("unsupported format"),
    }
    Ok(out)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn snes_streams_are_bounded_and_report_consumption() {
        assert_eq!(
            decompress(&[254, 7, 254, 2, 254, 0, 11], "byte_rle").unwrap(),
            (vec![7; 3], 6)
        );
        assert_eq!(
            decompress(&[0, 5, 0x82, 0, 0, 255, 7], "lc_lz2").unwrap(),
            (vec![5; 4], 6)
        );
        for input in [
            &[0x80, 0, 0, 255][..],
            &[0],
            &[0xe0],
            &[0xa0, 255],
            &[3, 1, 2, 3, 4],
        ] {
            assert!(decompress(input, "lc_lz2").is_err());
        }
        assert!(decompress(&[1, 1, 2], "byte_rle").is_err());
        assert!(decompress(&[1, 2, 1], "byte_rle").is_err());
        let mut bomb = vec![1, 0];
        bomb.extend([1, 255].repeat(MAX / 255 + 1));
        bomb.extend([1, 0]);
        assert!(decompress(&bomb, "byte_rle").is_err());
    }
    #[test]
    fn snes_planar_palette_and_sound_vectors() {
        let mut b = [0; 32];
        b[0] = 128;
        b[17] = 64;
        assert_eq!(&tile_pixels(&b, "tiles4").unwrap().1[..3], &[1, 8, 0]);
        assert_eq!(
            palette(&[31, 0, 0, 124]).unwrap(),
            [[255, 0, 0, 255], [0, 0, 255, 255]]
        );
        assert!(png(4096, 4096, |_, _| Ok([0; 4])).is_err());
        let (w, _) = wav(&[0x11, 0x1f, 0, 0, 0, 0, 0, 0, 0], &Params::default()).unwrap();
        assert_eq!(&w[44..48], &[2, 0, 254, 255]);
        assert!(wav(&[0; 9], &Params::default()).is_err());
    }
}
