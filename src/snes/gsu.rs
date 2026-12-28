//! Super FX instructions have persistent source/destination selectors,
//! a WITH latch, and two ALT bits. Prefixes are real instruction starts.
use super::cpu::Error;
use anyhow::{Result, ensure};

#[derive(Default, Clone, Copy, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct Mode {
    pub alt: u8,
    pub source: u8,
    pub dest: u8,
    pub with: bool,
}

impl Mode {
    pub fn parse(mode: Option<&str>) -> Result<Self> {
        let Some(text) = mode else {
            return Ok(Self::default());
        };
        let bits = text.strip_prefix("gsu-").unwrap_or("");
        ensure!(
            bits.len() == 4 && bits.bytes().all(|b| b.is_ascii_hexdigit()),
            "expected next_snes_mode from a Super FX view"
        );
        let n = u16::from_str_radix(bits, 16)?;
        ensure!(n < 0x800, "invalid Super FX state");
        Ok(Self {
            alt: (n >> 9) as u8,
            with: n & 256 != 0,
            source: (n >> 4) as u8 & 15,
            dest: n as u8 & 15,
        })
    }
    pub fn mode(self) -> String {
        let bits = u16::from(self.alt) << 9
            | u16::from(self.with) << 8
            | u16::from(self.source) << 4
            | u16::from(self.dest);
        format!("gsu-{bits:04x}")
    }
    pub fn after(mut self, op: Op) -> Self {
        let r = op.code & 15;
        match op.code {
            0x05..=0x0f => {}
            0x10..=0x1f if !self.with => self.dest = r,
            0x20..=0x2f => {
                self.with = true;
                self.source = r;
                self.dest = r;
            }
            0x3d..=0x3f => {
                self.with = false;
                self.alt |= r & 3;
            }
            0xb0..=0xbf if !self.with => self.source = r,
            _ => return Self::default(),
        }
        self
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Op {
    pub code: u8,
    pub value: u16,
    pub len: usize,
    pub mode: Mode,
}

pub(crate) fn decode(bytes: &[u8], mode: Mode) -> Result<Op, Error> {
    let code = *bytes.first().ok_or(Error::Truncated)?;
    let len = match code {
        5..=15 | 0xa0..=0xaf => 2,
        0xf0..=0xff => 3,
        _ => 1,
    };
    let raw = bytes.get(..len).ok_or(Error::Truncated)?;
    let value = match raw {
        [_, a, b] => u16::from_le_bytes([*a, *b]),
        [_, n] => u16::from(*n),
        _ => 0,
    };
    Ok(Op {
        code,
        value,
        len,
        mode,
    })
}

pub(super) fn bank_pc(pc: u32, addr: u16) -> u32 {
    pc & 0xff0000 | u32::from(addr)
}

impl Op {
    pub fn target(self, pc: u32) -> Option<u32> {
        match self.code {
            5..=15 => Some(bank_pc(
                pc,
                (pc as u16)
                    .wrapping_add(2)
                    .wrapping_add_signed(self.value as i8 as i16),
            )),
            0xff if self.mode.alt == 0 => Some(bank_pc(pc, self.value)),
            0xaf if self.mode.alt == 0 => Some(bank_pc(pc, self.value as i8 as u16)),
            _ => None,
        }
    }
    pub fn text(self) -> String {
        let r = self.code & 15;
        let value = self.value;
        let alt = self.mode.alt;
        let byte = alt & 1 != 0;
        let alu = |normal: &str, alternate: &str| {
            let name = if byte { alternate } else { normal };
            let kind = if alt & 2 == 0 { "r" } else { "#" };
            format!("{name} {kind}{r}")
        };
        match self.code {
            0..=15 => {
                let name = [
                    "stop", "nop", "cache", "lsr", "rol", "bra", "bge", "blt", "bne", "beq", "bpl",
                    "bmi", "bcc", "bcs", "bvc", "bvs",
                ][r as usize];
                if r < 5 {
                    name.into()
                } else {
                    format!("{name} {}", value as i8)
                }
            }
            0x10..=0x1f if self.mode.with => format!("move r{r},r{}", self.mode.source),
            0x10..=0x1f => format!("to r{r}"),
            0x20..=0x2f => format!("with r{r}"),
            0x30..=0x3b => format!("{} (r{r})", if byte { "stb" } else { "stw" }),
            0x3c => "loop".into(),
            0x3d..=0x3f => format!("alt{}", r & 3),
            0x40..=0x4b => format!("{} (r{r})", if byte { "ldb" } else { "ldw" }),
            0x4c => if byte { "rpix" } else { "plot" }.into(),
            0x4d => "swap".into(),
            0x4e => if byte { "cmode" } else { "color" }.into(),
            0x4f => "not".into(),
            0x50..=0x5f => alu("add", "adc"),
            0x60..=0x6f if alt == 3 => format!("cmp r{r}"),
            0x60..=0x6f => alu("sub", "sbc"),
            0x70 => "merge".into(),
            0x71..=0x7f => alu("and", "bic"),
            0x80..=0x8f => alu("mult", "umult"),
            0x90 => "sbk".into(),
            0x91..=0x94 => format!("link #{r}"),
            0x95 => "sex".into(),
            0x96 => if byte { "div2" } else { "asr" }.into(),
            0x97 => "ror".into(),
            0x98..=0x9d => format!("{} r{r}", if byte { "ljmp" } else { "jmp" }),
            0x9e => "lob".into(),
            0x9f => if byte { "lmult" } else { "fmult" }.into(),
            0xa0..=0xaf => match alt {
                0 => format!("ibt r{r},#${value:02X}"),
                2 => format!("sms (${:04X}),r{r}", value * 2),
                _ => format!("lms r{r},(${:04X})", value * 2),
            },
            0xb0..=0xbf if self.mode.with => format!("moves r{},r{r}", self.mode.dest),
            0xb0..=0xbf => format!("from r{r}"),
            0xc0 => "hib".into(),
            0xc1..=0xcf => alu("or", "xor"),
            0xd0..=0xde => format!("inc r{r}"),
            0xdf => ["getc", "getc", "ramb", "romb"][alt as usize].into(),
            0xe0..=0xee => format!("dec r{r}"),
            0xef => ["getb", "getbh", "getbl", "getbs"][alt as usize].into(),
            0xf0..=0xff => match alt {
                0 => format!("iwt r{r},#${value:04X}"),
                2 => format!("sm (${value:04X}),r{r}"),
                _ => format!("lm r{r},(${value:04X})"),
            },
        }
    }
}
