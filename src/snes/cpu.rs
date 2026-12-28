//! W65C816S datasheet, tables 5-4 and 5-5. The immediate widths depend
//! on the state *before* the instruction, even at a branch destination.
use anyhow::{Result, bail, ensure};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct State {
    pub(super) e: Option<bool>,
    pub(super) m: Option<bool>,
    pub(super) x: Option<bool>,
    pub(super) c: Option<bool>,
}

impl State {
    pub(crate) fn emulation() -> Self {
        Self {
            e: Some(true),
            m: Some(true),
            x: Some(true),
            c: None,
        }
    }

    pub(super) fn native() -> Self {
        Self {
            e: Some(false),
            ..Self::default()
        }
    }

    pub(super) fn observed(e: bool, mx: u8) -> Self {
        Self {
            e: Some(e),
            m: Some(e || mx & 32 != 0),
            x: Some(e || mx & 16 != 0),
            c: None,
        }
    }

    pub(crate) fn parse(mode: &str) -> Result<Self> {
        let bit = |b| match b {
            b'0' => Ok(Some(false)),
            b'1' => Ok(Some(true)),
            b'?' => Ok(None),
            _ => bail!("expected 0, 1 or ? for a processor flag"),
        };
        let state = match mode.as_bytes() {
            b"emulation" => Self::emulation(),
            b"m8x8" => Self::observed(false, 48),
            b"m8x16" => Self::observed(false, 32),
            b"m16x8" => Self::observed(false, 16),
            b"m16x16" => Self::observed(false, 0),
            [b'e', e, b'm', m, b'x', x, b'c', c] => Self {
                e: bit(*e)?,
                m: bit(*m)?,
                x: bit(*x)?,
                c: bit(*c)?,
            },
            _ => {
                bail!("expected emulation, m8x8, m8x16, m16x8, m16x16 or a returned next_snes_mode")
            }
        };
        ensure!(
            state.e != Some(true) || state.m == Some(true) && state.x == Some(true),
            "emulation requires 8-bit registers"
        );
        Ok(state)
    }

    pub(crate) fn mode(self) -> String {
        let digit = |b| match b {
            Some(true) => '1',
            Some(false) => '0',
            None => '?',
        };
        format!(
            "e{}m{}x{}c{}",
            digit(self.e),
            digit(self.m),
            digit(self.x),
            digit(self.c)
        )
    }

    pub(super) fn merge(&mut self, other: Self) -> bool {
        let old = *self;
        if self.e != other.e {
            self.e = None;
        }
        if self.m != other.m {
            self.m = None;
        }
        if self.x != other.x {
            self.x = None;
        }
        if self.c != other.c {
            self.c = None;
        }
        *self != old
    }

    pub(crate) fn after(mut self, op: Op) -> Self {
        match op.name {
            "clc" => self.c = Some(false),
            "sec" => self.c = Some(true),
            "xce" => {
                std::mem::swap(&mut self.e, &mut self.c);
                if self.e == Some(true) {
                    self.m = Some(true);
                    self.x = Some(true);
                } else if self.e.is_none() {
                    if self.m != Some(true) {
                        self.m = None;
                    }
                    if self.x != Some(true) {
                        self.x = None;
                    }
                }
            }
            "rep" | "sep" => {
                let set = op.name == "sep";
                let width = if set { Some(true) } else { self.e };
                if op.value & 32 != 0 {
                    self.m = width;
                }
                if op.value & 16 != 0 {
                    self.x = width;
                }
                if op.value & 1 != 0 {
                    self.c = Some(set);
                }
            }
            "plp" | "rti" => {
                self.c = None;
                self.m = self.e.filter(|e| *e);
                self.x = self.m;
            }
            "adc" | "sbc" | "cmp" | "cpx" | "cpy" | "asl" | "lsr" | "rol" | "ror" => self.c = None,
            _ => {}
        }
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Addr {
    Implied,
    Acc,
    Imm8,
    ImmM,
    ImmX,
    Direct,
    Dx,
    Dy,
    IndX,
    IndY,
    Ind,
    LongInd,
    LongY,
    Stack,
    StackY,
    Abs,
    Ax,
    Ay,
    Far,
    FarX,
    Rel,
    Rel16,
    Pointer,
    PointerX,
    PointerLong,
    Move,
    Word,
    Signature,
}
use Addr::*;

#[rustfmt::skip]
const OPS: [(&str, Addr);256] = [
    // 0x00
    ("brk",Signature),("ora",IndX),("cop",Signature),("ora",Stack),("tsb",Direct),("ora",Direct),("asl",Direct),("ora",LongInd),
    ("php",Implied),("ora",ImmM),("asl",Acc),("phd",Implied),("tsb",Abs),("ora",Abs),("asl",Abs),("ora",Far),
    ("bpl",Rel),("ora",IndY),("ora",Ind),("ora",StackY),("trb",Direct),("ora",Dx),("asl",Dx),("ora",LongY),
    ("clc",Implied),("ora",Ay),("inc",Acc),("tcs",Implied),("trb",Abs),("ora",Ax),("asl",Ax),("ora",FarX),
    // 0x20
    ("jsr",Abs),("and",IndX),("jsl",Far),("and",Stack),("bit",Direct),("and",Direct),("rol",Direct),("and",LongInd),
    ("plp",Implied),("and",ImmM),("rol",Acc),("pld",Implied),("bit",Abs),("and",Abs),("rol",Abs),("and",Far),
    ("bmi",Rel),("and",IndY),("and",Ind),("and",StackY),("bit",Dx),("and",Dx),("rol",Dx),("and",LongY),
    ("sec",Implied),("and",Ay),("dec",Acc),("tsc",Implied),("bit",Ax),("and",Ax),("rol",Ax),("and",FarX),
    // 0x40
    ("rti",Implied),("eor",IndX),("wdm",Signature),("eor",Stack),("mvp",Move),("eor",Direct),("lsr",Direct),("eor",LongInd),
    ("pha",Implied),("eor",ImmM),("lsr",Acc),("phk",Implied),("jmp",Abs),("eor",Abs),("lsr",Abs),("eor",Far),
    ("bvc",Rel),("eor",IndY),("eor",Ind),("eor",StackY),("mvn",Move),("eor",Dx),("lsr",Dx),("eor",LongY),
    ("cli",Implied),("eor",Ay),("phy",Implied),("tcd",Implied),("jml",Far),("eor",Ax),("lsr",Ax),("eor",FarX),
    // 0x60
    ("rts",Implied),("adc",IndX),("per",Rel16),("adc",Stack),("stz",Direct),("adc",Direct),("ror",Direct),("adc",LongInd),
    ("pla",Implied),("adc",ImmM),("ror",Acc),("rtl",Implied),("jmp",Pointer),("adc",Abs),("ror",Abs),("adc",Far),
    ("bvs",Rel),("adc",IndY),("adc",Ind),("adc",StackY),("stz",Dx),("adc",Dx),("ror",Dx),("adc",LongY),
    ("sei",Implied),("adc",Ay),("ply",Implied),("tdc",Implied),("jmp",PointerX),("adc",Ax),("ror",Ax),("adc",FarX),
    // 0x80
    ("bra",Rel),("sta",IndX),("brl",Rel16),("sta",Stack),("sty",Direct),("sta",Direct),("stx",Direct),("sta",LongInd),
    ("dey",Implied),("bit",ImmM),("txa",Implied),("phb",Implied),("sty",Abs),("sta",Abs),("stx",Abs),("sta",Far),
    ("bcc",Rel),("sta",IndY),("sta",Ind),("sta",StackY),("sty",Dx),("sta",Dx),("stx",Dy),("sta",LongY),
    ("tya",Implied),("sta",Ay),("txs",Implied),("txy",Implied),("stz",Abs),("sta",Ax),("stz",Ax),("sta",FarX),
    // 0xa0
    ("ldy",ImmX),("lda",IndX),("ldx",ImmX),("lda",Stack),("ldy",Direct),("lda",Direct),("ldx",Direct),("lda",LongInd),
    ("tay",Implied),("lda",ImmM),("tax",Implied),("plb",Implied),("ldy",Abs),("lda",Abs),("ldx",Abs),("lda",Far),
    ("bcs",Rel),("lda",IndY),("lda",Ind),("lda",StackY),("ldy",Dx),("lda",Dx),("ldx",Dy),("lda",LongY),
    ("clv",Implied),("lda",Ay),("tsx",Implied),("tyx",Implied),("ldy",Ax),("lda",Ax),("ldx",Ay),("lda",FarX),
    // 0xc0
    ("cpy",ImmX),("cmp",IndX),("rep",Imm8),("cmp",Stack),("cpy",Direct),("cmp",Direct),("dec",Direct),("cmp",LongInd),
    ("iny",Implied),("cmp",ImmM),("dex",Implied),("wai",Implied),("cpy",Abs),("cmp",Abs),("dec",Abs),("cmp",Far),
    ("bne",Rel),("cmp",IndY),("cmp",Ind),("cmp",StackY),("pei",Ind),("cmp",Dx),("dec",Dx),("cmp",LongY),
    ("cld",Implied),("cmp",Ay),("phx",Implied),("stp",Implied),("jml",PointerLong),("cmp",Ax),("dec",Ax),("cmp",FarX),
    // 0xe0
    ("cpx",ImmX),("sbc",IndX),("sep",Imm8),("sbc",Stack),("cpx",Direct),("sbc",Direct),("inc",Direct),("sbc",LongInd),
    ("inx",Implied),("sbc",ImmM),("nop",Implied),("xba",Implied),("cpx",Abs),("sbc",Abs),("inc",Abs),("sbc",Far),
    ("beq",Rel),("sbc",IndY),("sbc",Ind),("sbc",StackY),("pea",Word),("sbc",Dx),("inc",Dx),("sbc",LongY),
    ("sed",Implied),("sbc",Ay),("plx",Implied),("xce",Implied),("jsr",PointerX),("sbc",Ax),("inc",Ax),("sbc",FarX),
];

#[derive(Clone, Copy, Debug)]
pub(crate) struct Op {
    pub name: &'static str,
    pub addr: Addr,
    pub len: usize,
    pub value: u32,
}

#[derive(Debug, PartialEq)]
pub(crate) enum Error {
    Width,
    Truncated,
}

pub(crate) fn decode(bytes: &[u8], state: State) -> Result<Op, Error> {
    let (&code, rest) = bytes.split_first().ok_or(Error::Truncated)?;
    let (name, addr) = OPS[code as usize];
    let len = match addr {
        Implied | Acc => 1,
        ImmM | ImmX => {
            if (if addr == ImmM { state.m } else { state.x }).ok_or(Error::Width)? {
                2
            } else {
                3
            }
        }
        Abs | Ax | Ay | Rel16 | Pointer | PointerLong | PointerX | Move | Word => 3,
        Far | FarX => 4,
        _ => 2,
    };
    let mut operand = [0; 4];
    operand[..len - 1].copy_from_slice(rest.get(..len - 1).ok_or(Error::Truncated)?);
    Ok(Op {
        name,
        addr,
        len,
        value: u32::from_le_bytes(operand),
    })
}

impl Op {
    pub fn target(self, pc: u32) -> Option<u32> {
        let bank = pc & 0xff0000;
        let next = (pc as u16).wrapping_add(self.len as u16);
        match (self.name, self.addr) {
            (_, Rel) => Some(bank | next.wrapping_add_signed(self.value as i8 as i16) as u32),
            (_, Rel16) => Some(bank | next.wrapping_add(self.value as u16) as u32),
            ("jmp" | "jsr", Abs) => Some(bank | self.value),
            ("jml" | "jsl", Far) => Some(self.value),
            _ => None,
        }
    }

    pub fn is_call(self) -> bool {
        matches!(self.name, "jsl" | "jsr")
    }
    pub fn ends_block(self) -> bool {
        matches!(
            self.name,
            "brk" | "cop" | "rti" | "rtl" | "rts" | "jmp" | "jml" | "bra" | "brl" | "stp"
        )
    }

    pub fn text(self, label: Option<&str>) -> String {
        let n = self.name;
        let v = self.value;
        let operand = match self.len {
            1 => {
                return if self.addr == Acc {
                    format!("{n} A")
                } else {
                    n.into()
                };
            }
            2 => format!("${v:02X}.b"),
            3 => format!("${v:04X}.w"),
            _ => format!("${v:06X}.l"),
        };
        let a = label.unwrap_or(&operand);
        let arg = match self.addr {
            Imm8 | ImmX | ImmM => format!("#{a}"),
            Dx | Ax | FarX => format!("{a},X"),
            Dy | Ay => format!("{a},Y"),
            IndX | PointerX => format!("({a},X)"),
            IndY => format!("({a}),Y"),
            Ind | Pointer => format!("({a})"),
            LongInd | PointerLong => format!("[{a}]"),
            LongY => format!("[{a}],Y"),
            Stack => format!("{a},S"),
            StackY => format!("({a},S),Y"),
            Move => format!("${:02X},${:02X}", v >> 8, v & 255),
            _ => a.into(),
        };
        format!("{n} {arg}")
    }
}
