//! Facts local to one reachable path. Joins only keep equal facts.
use super::cpu::{Addr, Op, State};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Value {
    #[default]
    Unknown,
    Constant(u16),
    // Consecutive selector values, possibly scaled to a word table.
    Range {
        count: u8,
        stride: u8,
    },
    Table {
        base: u32,
        count: u8,
    },
}

impl Value {
    pub fn number(self) -> Option<u16> {
        if let Self::Constant(n) = self {
            Some(n)
        } else {
            None
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Saved {
    Status(State),
    Data(Value, bool),
}

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub(super) struct Facts {
    pub a: Value,
    pub x: Value,
    pub y: Value,
    pub dp: Option<u16>,
    pub db: Option<u8>,
    pub pbr: Option<u8>,
    pub r15_low: Option<u8>,
    pub store: Option<(u16, Value)>,
    stack: Vec<Saved>,
    damaged: bool,
}

impl Facts {
    pub fn reset() -> Self {
        Self {
            dp: Some(0),
            db: Some(0),
            ..Self::default()
        }
    }
    pub fn join(&mut self, other: &Self) -> bool {
        if self == other {
            return false;
        }
        let old = self.clone();
        if self.a != other.a {
            self.a = Value::Unknown;
        }
        if self.x != other.x {
            self.x = Value::Unknown;
        }
        if self.y != other.y {
            self.y = Value::Unknown;
        }
        if self.dp != other.dp {
            self.dp = None;
        }
        if self.pbr != other.pbr {
            self.pbr = None;
        }
        if self.r15_low != other.r15_low {
            self.r15_low = None;
        }
        if self.db != other.db {
            self.db = None;
        }
        if self.store != other.store {
            self.store = None;
        }
        if self.stack != other.stack {
            if self.stack.len() == other.stack.len()
                && self.stack.iter().zip(&other.stack).all(|(a, b)| {
                    matches!((a,b),(Saved::Data(_,x),Saved::Data(_,y)) if x==y) || a == b
                })
            {
                for (a, b) in self.stack.iter_mut().zip(&other.stack) {
                    if a != b
                        && let Saved::Data(value, _) = a
                    {
                        *value = Value::Unknown;
                    }
                }
            } else {
                self.invalidate();
            }
        }
        self.damaged |= other.damaged;
        *self != old
    }

    fn invalidate(&mut self) {
        self.stack.clear();
        self.damaged = true;
    }

    pub fn balanced(&self) -> bool {
        !self.damaged && self.stack.is_empty()
    }

    pub fn enter(&mut self) {
        self.stack.clear();
        self.damaged = false;
        self.store = None;
    }

    pub fn resume(&mut self, caller: &Self, extra_bank: Option<u8>) {
        self.stack.clone_from(&caller.stack);
        self.damaged |= caller.damaged;
        if let Some(bank) = extra_bank {
            self.push(Value::Constant(bank.into()), Some(true));
        }
        self.store = None;
    }

    fn push(&mut self, value: Value, byte: Option<bool>) {
        if let Some(byte) = byte {
            self.stack.push(Saved::Data(value, byte));
        } else {
            self.invalidate();
        }
    }

    fn pop(&mut self, byte: Option<bool>) -> Value {
        if let Some(Saved::Data(value, b)) = self.stack.pop() {
            if Some(b) == byte {
                return value;
            }
            // A 16-bit PHA followed by two PLBs consumes the low byte first.
            if !b && byte == Some(true) {
                self.push(
                    value
                        .number()
                        .map_or(Value::Unknown, |v| Value::Constant(v >> 8)),
                    Some(true),
                );
                return value
                    .number()
                    .map_or(Value::Unknown, |v| Value::Constant(v & 255));
            }
        }
        self.invalidate();
        Value::Unknown
    }

    pub fn address(&self, op: Op) -> Option<u32> {
        use Addr::*;
        match op.addr {
            Direct => Some(u32::from(self.dp?.wrapping_add(op.value as u16))),
            Abs | Ax | Ay => {
                let index = match op.addr {
                    Ax => self.x.number()?,
                    Ay => self.y.number()?,
                    _ => 0,
                };
                Some(((u32::from(self.db?) << 16) + op.value + u32::from(index)) & 0xffffff)
            }
            Far => Some(op.value),
            FarX => Some((op.value + u32::from(self.x.number()?)) & 0xffffff),
            _ => None,
        }
    }

    pub fn step(&mut self, pc: u32, op: Op, state: State) -> State {
        use Value::*;
        let mut next = state.after(op);
        let immediate = if matches!(op.addr, Addr::ImmM | Addr::ImmX) {
            Constant(op.value as u16)
        } else {
            Unknown
        };
        let byte = state.m;
        let index = state.x;
        let mask = if byte == Some(true) { 255 } else { 65535 };
        match op.name {
            "php" => self.stack.push(Saved::Status(state)),
            "plp" => match self.stack.pop() {
                Some(Saved::Status(saved)) if saved.e == state.e && state.e.is_some() => {
                    next = saved
                }
                _ => self.invalidate(),
            },
            "phk" => self.push(Constant((pc >> 16) as u16), Some(true)),
            "phb" => self.push(self.db.map_or(Unknown, |n| Constant(n.into())), Some(true)),
            "phd" => self.push(self.dp.map_or(Unknown, Constant), Some(false)),
            "pha" => self.push(self.a, byte),
            "phx" => self.push(self.x, index),
            "phy" => self.push(self.y, index),
            "pea" | "pei" | "per" => self.push(Unknown, Some(false)),
            "pla" => self.a = self.pop(byte),
            "plx" => self.x = self.pop(index),
            "ply" => self.y = self.pop(index),
            "plb" => self.db = self.pop(Some(true)).number().map(|v| v as u8),
            "pld" => self.dp = self.pop(Some(false)).number(),
            "txs" | "tcs" => self.invalidate(),
            "lda" => {
                self.a = match (op.addr, self.x, byte) {
                    (Addr::FarX, Range { count, stride: 2 }, Some(false)) => Table {
                        base: op.value,
                        count,
                    },
                    (Addr::Ax, Range { count, stride: 2 }, Some(false)) if self.db.is_some() => {
                        Table {
                            base: (u32::from(self.db.unwrap()) << 16) | op.value,
                            count,
                        }
                    }
                    _ => immediate,
                }
            }
            "ldx" => self.x = immediate,
            "ldy" => self.y = immediate,
            "tsx" | "dex" | "inx" => self.x = Unknown,
            "dey" | "iny" => self.y = Unknown,
            "tax" => self.x = if byte == index { self.a } else { Unknown },
            "tay" => self.y = if byte == index { self.a } else { Unknown },
            "txa" => self.a = if byte == index { self.x } else { Unknown },
            "tya" => self.a = if byte == index { self.y } else { Unknown },
            "txy" => self.y = self.x,
            "tyx" => self.x = self.y,
            "tcd" => self.dp = self.a.number().filter(|_| byte == Some(false)),
            "tdc" | "tsc" | "xba" | "adc" | "sbc" | "ora" | "eor" => self.a = Unknown,
            "and" => {
                self.a = match (self.a, immediate) {
                    (Constant(v), Constant(n)) => Constant(v & n),
                    (_, Constant(n)) if n < 32 && (n + 1).is_power_of_two() => Range {
                        count: (n + 1) as u8,
                        stride: 1,
                    },
                    _ => Unknown,
                }
            }
            "asl" if op.addr == Addr::Acc => {
                self.a = match self.a {
                    Constant(n) => Constant((n << 1) & mask),
                    Range { count, stride: 1 } => Range { count, stride: 2 },
                    _ => Unknown,
                }
            }
            "lsr" | "ror" | "rol" | "inc" | "dec" if op.addr == Addr::Acc => self.a = Unknown,
            "sta" | "stx" | "sty" | "stz" => {
                let (v, width) = match op.name {
                    "sta" => (self.a, byte),
                    "stx" => (self.x, index),
                    "sty" => (self.y, index),
                    _ => (Constant(0), byte),
                };
                self.store = self
                    .address(op)
                    .filter(|&a| a < 0x2000 && width == Some(false))
                    .map(|a| (a as u16, v));
                if op.addr == Addr::Stack {
                    self.invalidate();
                }
            }
            "mvn" | "mvp" => {
                self.a = Unknown;
                self.x = Unknown;
                self.y = Unknown;
                let dest = op.value as u8;
                self.db = Some(dest);
                self.store = None;
                if dest == 0x7e || dest & 0x7f < 0x40 {
                    self.invalidate();
                }
            }
            "tsb" | "trb" | "asl" | "lsr" | "ror" | "rol" | "inc" | "dec" => self.store = None,
            _ => {}
        }
        if next.m != byte {
            self.a = Unknown;
        }
        if next.x != index {
            self.x = Unknown;
            self.y = Unknown;
        }
        if self.stack.len() > 32 {
            self.invalidate();
        }
        next
    }
}
