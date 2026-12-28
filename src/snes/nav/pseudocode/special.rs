//! The graphics and sound processors have separate register files and memory spaces.
use super::{
    InstructionRecord, Site,
    effects::{Lifted, binary, condition, k, r},
};
use crate::{
    ir::{BinaryOp as B, Effect},
    snes::{gsu, spc},
};
use anyhow::{Context, Result, ensure};

pub(super) fn fx(rec: &InstructionRecord, site: &Site) -> Result<Lifted> {
    let mode = site.fx.context("missing Super FX selectors")?;
    let b = rec.bytes.as_slice();
    let op = gsu::decode(b, mode).map_err(|_| anyhow::anyhow!("invalid Super FX instruction"))?;
    ensure!(op.len == b.len(), "invalid Super FX length");
    let mut out = Lifted::new(rec);
    let n = op.code & 15;
    let alt = mode.alt;
    let odd = alt & 1 != 0;
    let reg = format!("R{n}");
    let src = format!("R{}", mode.source);
    let dst = format!("R{}", mode.dest);
    let width = if odd { 8 } else { 16 };
    let v = op.value;
    if site.delay || matches!(op.code,5..=15|0x3c|0x98..=0x9d) {
        let cond = match op.code {
            6..=15 => Some(
                [
                    "S == V", "S != V", "!Z", "Z", "!S", "S", "!C", "C", "!V", "V",
                ][n as usize - 6],
            ),
            0x3c => Some("--R12 != 0"),
            _ => None,
        };
        // The transfer samples flags before the delay slot, never after it.
        if rec.flow == "return" {
            out.statement.code = "return;".into();
        } else {
            out.transfer(site, rec.flow == "call", cond, 24);
        }
        out.ir.effects.clear();
        out.statement.partial = None;
        out.partial("delayed Super FX transfer");
        out.statement.indirect = op.code >= 0x3c;
        out.statement.code = format!("after_delay {{ {} }}", out.statement.code);
        return Ok(out);
    }
    let mut partial = None;
    let code = match op.code {
        0 => {
            partial = Some("graphics halt");
            "stop();".into()
        }
        1 => "/* nop */".into(),
        0x10..=0x1f if mode.with => {
            out.set(&reg, 16, r(&src, 16));
            format!("{reg} = {src};")
        }
        0xb0..=0xbf if mode.with => {
            out.set(&dst, 16, r(&reg, 16));
            partial = Some("MOVES flags");
            format!("{dst} = {reg};")
        }
        0x10..=0x2f | 0x3d..=0x3f | 0xb0..=0xbf => format!("/* {} */", op.text()),
        0x30..=0x3b | 0x40..=0x4b => {
            partial = Some("Super FX RAM bank and buffer");
            if op.code < 0x40 {
                format!("gsu_store{width}(RAMBR, {reg}, {src});")
            } else {
                format!("{dst} = gsu_load{width}(RAMBR, {reg});")
            }
        }
        0xa0..=0xaf | 0xf0..=0xff if alt == 0 => {
            let value = if op.len == 2 { v as i8 as u16 } else { v };
            out.set(&reg, 16, k(value.into(), 16));
            format!("{reg} = 0x{value:04X};")
        }
        0xa0..=0xaf | 0xf0..=0xff => {
            let a = if op.len == 2 { v * 2 } else { v };
            partial = Some("Super FX RAM bank and buffer");
            if alt == 2 {
                format!("gsu_store16(RAMBR, 0x{a:04X}, {reg});")
            } else {
                format!("{reg} = gsu_load16(RAMBR, 0x{a:04X});")
            }
        }
        0x50..=0x6f | 0x71..=0x8f | 0xc1..=0xcf => {
            let imm = alt >= 2 && !(op.code >> 4 == 6 && alt == 3);
            let rhs = if imm { n.to_string() } else { reg.clone() };
            let val = if imm { k(n.into(), 16) } else { r(&reg, 16) };
            partial = Some("Super FX arithmetic flags");
            let (operator, symbol) = match (op.code >> 4, odd) {
                (5, false) => (Some(B::Add), "+"),
                (6, false) => (Some(B::Subtract), "-"),
                (7, false) => (Some(B::And), "&"),
                (12, false) => (Some(B::Or), "|"),
                (12, true) => (Some(B::Xor), "^"),
                _ => (None, ""),
            };
            if let Some(operator) = operator {
                out.set(&dst, 16, binary(operator, r(&src, 16), val, 16));
                format!("{dst} = u16({src} {symbol} {rhs});")
            } else if op.code >> 4 == 6 && alt == 3 {
                format!("compare16({src}, {rhs});")
            } else if op.code >> 4 == 7 {
                format!("{dst} = {src} & ~{rhs};")
            } else if op.code >> 4 == 8 {
                let cast = if odd { "u8" } else { "i8" };
                format!("{dst} = {cast}({src}) * {cast}({rhs});")
            } else {
                let f = if op.code >> 4 == 5 { "adc" } else { "sbc" };
                format!("{dst} = {f}16({src}, {rhs}, C);")
            }
        }
        0xd0..=0xde | 0xe0..=0xee => {
            let (operator, symbol) = if op.code < 0xe0 {
                (B::Add, "+")
            } else {
                (B::Subtract, "-")
            };
            out.set(&reg, 16, binary(operator, r(&reg, 16), k(1, 16), 16));
            partial = Some("Super FX arithmetic flags");
            format!("{reg} = u16({reg} {symbol} 1);")
        }
        0x91..=0x94 => {
            partial = Some("link register pipeline");
            format!("R11 = u16(R15 + {n});")
        }
        0x4c => {
            partial = Some("pixel cache");
            if odd {
                format!("{dst} = read_pixel(R1, R2);")
            } else {
                "plot(R1++, R2, COLR);".into()
            }
        }
        _ => return Ok(Lifted::opaque(rec, "Super FX processor effect")),
    };
    if let Some(why) = partial {
        out.partial(why);
    }
    out.statement.code = code;
    Ok(out)
}

pub(super) fn spc(rec: &InstructionRecord, site: &Site) -> Result<Lifted> {
    let b = rec.bytes.as_slice();
    let op = spc::decode(b, rec.address as u16)
        .map_err(|_| anyhow::anyhow!("invalid SPC instruction"))?;
    ensure!(op.len == b.len(), "invalid SPC length");
    let mut out = Lifted::new(rec);
    let c = b[0];
    let d = b.get(1).copied().unwrap_or_default();
    let h = b.get(2).copied().unwrap_or_default();
    let w = u16::from_le_bytes([d, h]);
    let direct = |n| format!("dp(P, 0x{n:02X})");
    let addr = site.register.clone().unwrap_or_else(|| match c & 31 {
        6 => "dp(P, X)".into(),
        7 => format!("dp_pointer16(P, u8(0x{d:02X} + X))"),
        0x14 | 0x1b => format!("dp(P, u8(0x{d:02X} + X))"),
        0x15 => format!("u16(0x{w:04X} + X)"),
        0x16 => format!("u16(0x{w:04X} + Y)"),
        0x17 => format!("u16(dp_pointer16(P, 0x{d:02X}) + Y)"),
        _ if matches!(c, 0xd9 | 0xf9) => format!("dp(P, u8(0x{d:02X} + Y))"),
        _ if op.len == 3 && c != 0x8f && op.target.is_none() => format!("0x{w:04X}"),
        _ => direct(if c == 0x8f { h } else { d }),
    });
    let mut partial = Some("ARAM or SPC700 status effects");
    if op.call || matches!(c, 0x2f | 0x5f | 0x1f) {
        out.transfer(site, op.call, None, 16);
        out.statement.indirect = c == 0x1f || c & 15 == 1;
        return Ok(out);
    }
    if op.target.is_some() {
        let cond = match c {
            _ if c & 31 == 16 => condition(c).to_owned(),
            _ if c & 15 == 3 => format!(
                "{}bit(aram8({addr}), {})",
                if c & 16 == 0 { "" } else { "!" },
                c >> 5
            ),
            0x2e => format!("A != aram8({addr})"),
            0xde => format!("A != aram8(dp(P, u8(0x{d:02X} + X)))"),
            0x6e => format!("decrement8({addr}) != 0"),
            0xfe => "--Y != 0".into(),
            _ => return Ok(Lifted::opaque(rec, "SPC700 branch")),
        };
        out.transfer(site, false, Some(&cond), 16);
        return Ok(out);
    }
    out.statement.code = match c {
        0 => {
            partial = None;
            "/* nop */".into()
        }
        0x6f => {
            partial = None;
            out.ir.effects.push(Effect::Return { stack_pop_bytes: 2 });
            "return;".into()
        }
        0x7f => "return_from_interrupt();".into(),
        0xff => "stop();".into(),
        0xef => "sleep();".into(),
        0x0f => "brk();".into(),
        0x20 | 0x40 | 0x60 | 0x80 => {
            let name = if c < 0x60 { "P" } else { "C" };
            let value = u64::from(c == 0x40 || c == 0x80);
            out.set(name, 1, k(value, 1));
            partial = None;
            format!("{name} = {value};")
        }
        0xe8 | 0xcd | 0x8d => {
            let name = match c {
                0xe8 => "A",
                0xcd => "X",
                _ => "Y",
            };
            out.set(name, 8, k(d.into(), 8));
            out.nz(k(d.into(), 8), 8);
            out.statement.nz = Some(name.into());
            partial = None;
            format!("{name} = 0x{d:02X};")
        }
        0x5d | 0x7d | 0x9d | 0xbd | 0xdd | 0xfd => {
            let (dest, src) = match c {
                0x5d => ("X", "A"),
                0x7d => ("A", "X"),
                0x9d => ("X", "SP"),
                0xbd => ("SP", "X"),
                0xdd => ("A", "Y"),
                _ => ("Y", "A"),
            };
            out.set(dest, 8, r(src, 8));
            if dest != "SP" {
                out.nz(r(src, 8), 8);
                out.statement.nz = Some(dest.into());
            }
            partial = None;
            format!("{dest} = {src};")
        }
        0xaf => "write8(dp(P, X++), A);".into(),
        0xbf => "A = aram8(dp(P, X++));".into(),
        0xfa => format!("write8({}, aram8({}));", direct(h), direct(d)),
        0xc4..=0xc7
        | 0xd4..=0xd9
        | 0xc9
        | 0xcb
        | 0xcc
        | 0xdb
        | 0xe4..=0xe7
        | 0xf4..=0xf9
        | 0xe9
        | 0xeb
        | 0xec
        | 0xfb
        | 0xda
        | 0xba => {
            let name = match c {
                0xd8 | 0xd9 | 0xc9 | 0xf8 | 0xf9 | 0xe9 => "X",
                0xcb | 0xcc | 0xdb | 0xeb | 0xec | 0xfb => "Y",
                0xda | 0xba => "YA",
                _ => "A",
            };
            let bits = if name == "YA" { 16 } else { 8 };
            if matches!(c, 0xba | 0xe0..=0xff) {
                format!("{name} = aram{bits}({addr});")
            } else {
                format!("write{bits}({addr}, {name});")
            }
        }
        0x8f => format!("write8({addr}, 0x{d:02X});"),
        0x1a | 0x3a | 0x8b | 0x8c | 0x9b | 0xab | 0xac | 0xbb => {
            let f = if c & 32 == 0 {
                "decrement"
            } else {
                "increment"
            };
            let bits = if c < 64 { 16 } else { 8 };
            format!("{f}{bits}({addr});")
        }
        0x1d | 0x3d | 0x9c | 0xbc | 0xdc | 0xfc => {
            let name = match c {
                0x1d | 0x3d => "X",
                0xdc | 0xfc => "Y",
                _ => "A",
            };
            let (operator, symbol) = if c & 32 == 0 {
                (B::Subtract, "-")
            } else {
                (B::Add, "+")
            };
            let result = binary(operator, r(name, 8), k(1, 8), 8);
            out.set(name, 8, result.clone());
            out.nz(result, 8);
            out.statement.nz = Some(name.to_owned());
            partial = None;
            format!("{name} = u8({name} {symbol} 1);")
        }
        _ if c & 15 == 2 => format!("write_bit({addr}, {}, {});", c >> 5, u8::from(c & 16 == 0)),
        0x1e | 0x3e | 0x5e | 0x7e | 0xad | 0xc8 => {
            let name = if matches!(c, 0x1e | 0x3e | 0xc8) {
                "X"
            } else {
                "Y"
            };
            let rhs = if matches!(c, 0xad | 0xc8) {
                format!("0x{d:02X}")
            } else {
                format!("aram8({addr})")
            };
            format!("compare8({name}, {rhs});")
        }
        0x5a => format!("compare16(YA, aram16({addr}));"),
        0x7a | 0x9a => format!(
            "YA = u16(YA {} aram16({addr}));",
            if c == 0x7a { "+" } else { "-" }
        ),
        0xcf => "YA = Y * A;".into(),
        0x9f => "A = swap_nibbles(A);".into(),
        _ if c < 0x80 && matches!(c & 31, 0xb | 0xc | 0x1b | 0x1c) => {
            let op = ["asl", "rol", "lsr", "ror"][(c >> 5) as usize];
            let arg = if c & 31 == 0x1c {
                "A".into()
            } else {
                format!("aram8({addr})")
            };
            let carry = if c & 32 == 0 { "" } else { ", C" };
            format!("{arg} = {op}8({arg}{carry});")
        }
        _ if c < 0xc0 && matches!(c & 31, 4..=8|0x14..=0x17) => {
            let rhs = if c & 31 == 8 {
                format!("0x{d:02X}")
            } else {
                format!("aram8({addr})")
            };
            match c >> 5 {
                3 => format!("compare8(A, {rhs});"),
                4 => format!("A = adc8(A, {rhs}, C);"),
                5 => format!("A = sbc8(A, {rhs}, C);"),
                i => format!("A = A {} {rhs};", ["|", "&", "^"][i as usize]),
            }
        }
        0x0d | 0x2d | 0x4d | 0x6d | 0x8e | 0xae | 0xce | 0xee => {
            let name = ["PSW", "A", "X", "Y"][(c >> 5 & 3) as usize];
            out.statement.stack = true;
            if c < 0x80 {
                format!("push8({name});")
            } else {
                format!("{name} = pop8();")
            }
        }
        _ => return Ok(Lifted::opaque(rec, "SPC700 processor effect")),
    };
    if let Some(why) = partial {
        out.partial(why);
    }
    Ok(out)
}
