//! What runs the tables that `build/bison` makes: `yyparse` of Bison's C skeleton, its error recovery included.

use crate::parse_location::Pos;

/// Bison's tables, by its names for them.
pub struct Tables {
    /// The state in which the text is accepted.
    pub last: usize,
    pub pact: &'static [i32],
    pub defact: &'static [i16],
    pub pgoto: &'static [i32],
    pub defgoto: &'static [i16],
    pub table: &'static [i16],
    pub check: &'static [i16],
    pub lhs: &'static [u16],
    pub len: &'static [u8],
    /// How many values the action of a rule can see: more than `len` for an action in the middle of a rule.
    /// 0 with a `len` of 1: the rule passes on its only symbol as it is.
    pub sees: &'static [u8],
    pub translate: &'static [u16],
}

/// Why an action, or the whole parser, ends early.
#[derive(Debug, PartialEq, Eq)]
pub enum Stop<E> {
    /// `YYABORT`, with the reason.
    Abort(E),
    /// `YYERROR`: go on as after a syntax error, but do not report one. From the parser: nothing in the grammar
    /// catches the error.
    Error,
    /// `memory exhausted`: as many symbols are open as are allowed.
    Overflow,
}

impl<E> From<E> for Stop<E> {
    fn from(e: E) -> Self {
        Stop::Abort(e)
    }
}

const NONE: i32 = i16::MIN as i32;
const NO_ACTION: i16 = i16::MIN;
/// The symbol numbers of `error` and `$undefined`.
const ERROR: usize = 1;
const UNDEFINED: usize = 2;

/// The parser stack: kept by its owner, it is allocated once for many texts.
pub struct Stack<V> {
    states: Vec<u16>,
    values: Vec<V>,
    locations: Vec<Pos>,
}

/// The levels that a stack has room for at first (`YYINITDEPTH`).
const INITIAL_DEPTH: usize = 200;

impl<V> Default for Stack<V> {
    fn default() -> Self {
        Stack {
            states: Vec::with_capacity(INITIAL_DEPTH),
            values: Vec::with_capacity(INITIAL_DEPTH),
            locations: Vec::with_capacity(INITIAL_DEPTH),
        }
    }
}

impl<V: Default> Stack<V> {
    /// Drops the values. Whether it is small enough to be kept for the next text.
    pub fn clear(&mut self) -> bool {
        self.pop(self.states.len());
        self.states.capacity() == INITIAL_DEPTH
    }

    fn push(&mut self, state: usize, value: V, location: Pos) {
        self.states.push(state as u16);
        self.values.push(value);
        self.locations.push(location);
    }

    fn pop(&mut self, n: usize) {
        let len = self.states.len() - n;
        self.states.truncate(len);
        self.values.truncate(len);
        self.locations.truncate(len);
    }

    /// `lex` gives a token's number, value and place, number 0 at the end. `error` reports a syntax error; it returns
    /// `Ok` to go on where the grammar catches it. `most` is `YYMAXDEPTH`.
    pub fn parse<C, E>(
        &mut self,
        t: &Tables,
        cx: &mut C,
        most: usize,
        lex: impl Fn(&mut C) -> Result<(u32, V, Pos), E>,
        reduce: impl Fn(usize, &mut C, &mut [V], &[Pos], Pos) -> Result<V, Stop<E>>,
        error: impl Fn(&mut C, Pos) -> Result<(), E>,
    ) -> Result<(), Stop<E>> {
        self.pop(self.states.len());
        self.push(0, V::default(), Pos::default());
        let mut state = 0;
        // The symbol number and value of the next token, and the place of the token read last.
        let mut lookahead: Option<(usize, V)> = None;
        let mut yylloc = Pos::default();
        // Tokens still to be shifted before another error is reported.
        let mut recovering = 0;
        while state != t.last {
            let mut action = -t.defact[state];
            let base = t.pact[state];
            if base != NONE {
                if lookahead.is_none() {
                    let (token, value, location) = lex(cx)?;
                    yylloc = location;
                    lookahead = Some((
                        t.translate.get(token as usize).map_or(UNDEFINED, |&s| s as usize),
                        value,
                    ));
                }
                let symbol = lookahead.as_ref().unwrap().0;
                if let Some(found) = entry(t, base, symbol) {
                    action = found;
                }
            }
            // Where the error begins, if there is one.
            let failed = if action > 0 {
                let (_, value) = lookahead.take().unwrap();
                state = action as usize;
                self.push(state, value, yylloc);
                recovering -= (recovering > 0) as i32;
                None
            } else if action != 0 && action != NO_ACTION {
                let rule = -action as usize;
                let (len, sees) = (t.len[rule] as usize, t.sees[rule] as usize);
                let depth = self.states.len();
                let goto = |from: u16| {
                    let lhs = t.lhs[rule] as usize;
                    entry(t, t.pgoto[lhs], from as usize).unwrap_or(t.defgoto[lhs]) as usize
                };
                if (len, sees) == (1, 0) {
                    // An expression goes through a chain of such rules.
                    state = goto(self.states[depth - 2]);
                    self.states[depth - 1] = state as u16;
                    continue;
                }
                let location = match len {
                    0 => self.locations[depth - 1].after(),
                    _ => self.locations[depth - len].to(self.locations[depth - 1]),
                };
                let seen = depth - sees..;
                match reduce(
                    rule,
                    cx,
                    &mut self.values[seen.clone()],
                    &self.locations[seen],
                    location,
                ) {
                    Ok(value) => {
                        self.pop(len);
                        state = goto(self.states[depth - len - 1]);
                        self.push(state, value, location);
                        None
                    }
                    Err(Stop::Error) => {
                        self.pop(len);
                        Some(location)
                    }
                    Err(stop) => return Err(stop),
                }
            } else {
                match recovering {
                    0 => error(cx, yylloc)?,
                    // The first token after an error does not fit either: leave it out, unless it is the end.
                    3 => match lookahead {
                        Some((0, _)) => return Err(Stop::Error),
                        _ => lookahead = None,
                    },
                    _ => {}
                }
                Some(yylloc)
            };
            if let Some(mut first) = failed {
                recovering = 3;
                state = loop {
                    let Some(&state) = self.states.last() else {
                        return Err(Stop::Error);
                    };
                    if let Some(next) = entry(t, t.pact[state as usize], ERROR).filter(|&a| a > 0) {
                        break next as usize;
                    }
                    first = *self.locations.last().unwrap();
                    self.pop(1);
                };
                self.push(state, V::default(), first.to(yylloc));
            }
            if self.states.len() >= most {
                return Err(Stop::Overflow);
            }
        }
        self.pop(self.states.len());
        Ok(())
    }
}

/// What the packed table has in the row at `base` for column `i`.
#[inline]
fn entry(t: &Tables, base: i32, i: usize) -> Option<i16> {
    let at = (base + i as i32) as usize;
    (base != NONE && *t.check.get(at)? as usize == i).then(|| t.table[at])
}
