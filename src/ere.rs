//! Faithful port of the glibc regex(3) subset used by run-parts:
//! `regcomp(pattern, REG_EXTENDED | REG_NOSUB)` + `regexec`.
//!
//! run-parts never calls setlocale(3), so the regex engine always runs in
//! the "C" locale: single-byte characters, ASCII ctype tables, and no
//! REG_NEWLINE semantics (`.` and negated classes match `\n`; `^`/`$` only
//! anchor at buffer start/end).  `)` without a matching `(` is a literal,
//! `{` is always an interval operator, and the GNU operators `\<` `\>`
//! `` \` `` `\'` `\b` `\B` `\w` `\W` `\s` `\S` are live while `\d` `\n`
//! etc. degrade to literal letters — all replicated here.

/// Maximum compiled-program size; mirrors glibc's "Regular expression too
/// big" failure for pathological nested repeats.
const MAX_INSTS: usize = 1_000_000;

// regerror(3) message strings run-parts prints.
const BADPAT: &str = "Invalid regular expression";
const BADRPT: &str = "Invalid preceding regular expression";
const EPAREN: &str = "Unmatched ( or \\(";
const EBRACE: &str = "Unmatched \\{";
const BADBR: &str = "Invalid content of \\{\\}";
const ESIZE: &str = "Regular expression too big";
const EESCAPE: &str = "Trailing backslash";
const EBRACK: &str = "Unmatched [, [^, [:, [., or [=";
const ERANGE: &str = "Invalid range end";
const ECTYPE: &str = "Invalid character class name";
const ECOLLATE: &str = "Invalid collation character";

/// RE_DUP_MAX in glibc regex.
const DUP_MAX: u64 = 32767;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Assert {
    /// `^` or `` \` `` — buffer start (no REG_NEWLINE).
    Start,
    /// `$` or `\'` — buffer end.
    End,
    /// `\b` — word boundary.
    WordBoundary,
    /// `\B` — not a word boundary.
    NotWordBoundary,
    /// `\<` — word start.
    WordStart,
    /// `\>` — word end.
    WordEnd,
}

#[derive(Clone)]
enum Node {
    Empty,
    Char(u8),
    Any,
    Class(ClassSet),
    Assert(Assert),
    Cat(Vec<Node>),
    Alt(Vec<Node>),
    /// min..max repetitions (`max = None` → unbounded).
    Repeat {
        node: Box<Node>,
        min: u32,
        max: Option<u32>,
    },
}

/// 256-bit character set (C locale: one byte == one character).
#[derive(Clone, Copy, Debug)]
struct ClassSet([u64; 4]);

impl ClassSet {
    fn empty() -> Self {
        ClassSet([0; 4])
    }
    fn set(&mut self, b: u8) {
        self.0[(b >> 6) as usize] |= 1u64 << (b & 63);
    }
    fn range(&mut self, lo: u8, hi: u8) {
        for b in lo..=hi {
            self.set(b);
        }
    }
    fn union(&mut self, other: &ClassSet) {
        for i in 0..4 {
            self.0[i] |= other.0[i];
        }
    }
    fn negate(&mut self) {
        for w in &mut self.0 {
            *w = !*w;
        }
    }
    fn contains(&self, b: u8) -> bool {
        (self.0[(b >> 6) as usize] >> (b & 63)) & 1 == 1
    }
}

fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

fn class_set_word() -> ClassSet {
    let mut s = ClassSet::empty();
    for b in 0u8..=255 {
        if is_word(b) {
            s.set(b);
        }
    }
    s
}

fn class_set_space() -> ClassSet {
    let mut s = ClassSet::empty();
    for b in 0u8..=255 {
        if is_space(b) {
            s.set(b);
        }
    }
    s
}

/// POSIX character classes in the C locale.
fn posix_class(name: &[u8]) -> Option<ClassSet> {
    let mut s = ClassSet::empty();
    let f: fn(u8) -> bool = match name {
        b"alnum" => |b| b.is_ascii_alphanumeric(),
        b"alpha" => |b| b.is_ascii_alphabetic(),
        b"blank" => |b| b == b' ' || b == b'\t',
        b"cntrl" => |b| b < 0x20 || b == 0x7f,
        b"digit" => |b| b.is_ascii_digit(),
        b"graph" => |b| (0x21..=0x7e).contains(&b),
        b"lower" => |b| b.is_ascii_lowercase(),
        b"print" => |b| (0x20..=0x7e).contains(&b),
        b"punct" => |b| (0x21..=0x7e).contains(&b) && !b.is_ascii_alphanumeric(),
        b"space" => is_space,
        b"upper" => |b| b.is_ascii_uppercase(),
        b"xdigit" => |b| b.is_ascii_hexdigit(),
        _ => return None,
    };
    for b in 0u8..=255 {
        if f(b) {
            s.set(b);
        }
    }
    Some(s)
}

// ---------------------------------------------------------------------------
// Parser — mirrors regcomp's recursive descent for ERE.
// ---------------------------------------------------------------------------

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
}

/// One element inside a bracket expression.
#[derive(Clone, Copy)]
enum Elem {
    /// Ordinary byte or single-char collating/equivalence symbol — may
    /// participate in ranges.
    Ch(u8),
    /// `[:class:]` — cannot be a range endpoint.
    Class(ClassSet),
    /// `[=x=]` — adds its byte but cannot start a range (still errors as a
    /// range *end*).
    Equiv(u8),
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }
    fn peek_at(&self, n: usize) -> Option<u8> {
        self.s.get(self.i + n).copied()
    }
    fn eof(&self) -> bool {
        self.i >= self.s.len()
    }

    fn parse_alt(&mut self, in_group: bool) -> Result<Node, &'static str> {
        let mut branches = vec![self.parse_branch(in_group)?];
        while self.peek() == Some(b'|') {
            self.i += 1;
            branches.push(self.parse_branch(in_group)?);
        }
        if branches.len() == 1 {
            Ok(branches.pop().unwrap())
        } else {
            Ok(Node::Alt(branches))
        }
    }

    fn parse_branch(&mut self, in_group: bool) -> Result<Node, &'static str> {
        let mut items = Vec::new();
        loop {
            match self.peek() {
                None => break,
                Some(b'|') => break,
                Some(b')') if in_group => break,
                _ => items.push(self.parse_piece(in_group)?),
            }
        }
        Ok(match items.len() {
            0 => Node::Empty,
            1 => items.pop().unwrap(),
            _ => Node::Cat(items),
        })
    }

    fn parse_piece(&mut self, in_group: bool) -> Result<Node, &'static str> {
        let (mut node, repeatable) = self.parse_atom(in_group)?;
        loop {
            match self.peek() {
                Some(b'*') => {
                    self.i += 1;
                    if !repeatable {
                        return Err(BADRPT);
                    }
                    node = Node::Repeat {
                        node: Box::new(node),
                        min: 0,
                        max: None,
                    };
                }
                Some(b'+') => {
                    self.i += 1;
                    if !repeatable {
                        return Err(BADRPT);
                    }
                    node = Node::Repeat {
                        node: Box::new(node),
                        min: 1,
                        max: None,
                    };
                }
                Some(b'?') => {
                    self.i += 1;
                    if !repeatable {
                        return Err(BADRPT);
                    }
                    node = Node::Repeat {
                        node: Box::new(node),
                        min: 0,
                        max: Some(1),
                    };
                }
                Some(b'{') => {
                    if !repeatable {
                        return Err(BADRPT);
                    }
                    self.i += 1;
                    let (min, max) = self.parse_interval()?;
                    node = Node::Repeat {
                        node: Box::new(node),
                        min,
                        max,
                    };
                }
                _ => break,
            }
        }
        Ok(node)
    }

    fn parse_atom(&mut self, _in_group: bool) -> Result<(Node, bool), &'static str> {
        let c = self.peek().ok_or(BADRPT)?;
        match c {
            b'^' => {
                self.i += 1;
                Ok((Node::Assert(Assert::Start), false))
            }
            b'$' => {
                self.i += 1;
                Ok((Node::Assert(Assert::End), false))
            }
            b'.' => {
                self.i += 1;
                Ok((Node::Any, true))
            }
            b'(' => {
                self.i += 1;
                let inner = self.parse_alt(true)?;
                if self.peek() == Some(b')') {
                    self.i += 1;
                    Ok((inner, true))
                } else {
                    Err(EPAREN)
                }
            }
            b'[' => {
                self.i += 1;
                Ok((self.parse_class()?, true))
            }
            b'\\' => {
                self.i += 1;
                let e = self.peek().ok_or(EESCAPE)?;
                self.i += 1;
                let (node, rep) = match e {
                    b'<' => (Node::Assert(Assert::WordStart), false),
                    b'>' => (Node::Assert(Assert::WordEnd), false),
                    b'`' => (Node::Assert(Assert::Start), false),
                    b'\'' => (Node::Assert(Assert::End), false),
                    b'b' => (Node::Assert(Assert::WordBoundary), false),
                    b'B' => (Node::Assert(Assert::NotWordBoundary), false),
                    b'w' => (Node::Class(class_set_word()), true),
                    b'W' => {
                        let mut s = class_set_word();
                        s.negate();
                        (Node::Class(s), true)
                    }
                    b's' => (Node::Class(class_set_space()), true),
                    b'S' => {
                        let mut s = class_set_space();
                        s.negate();
                        (Node::Class(s), true)
                    }
                    _ => (Node::Char(e), true),
                };
                Ok((node, rep))
            }
            // `*`, `+`, `?`, `{` with no preceding expression.
            b'*' | b'+' | b'?' | b'{' => Err(BADRPT),
            _ => {
                self.i += 1;
                // `)` is literal outside groups (RE_UNMATCHED_RIGHT_PAREN_ORD);
                // inside groups parse_branch stops before reaching here.
                Ok((Node::Char(c), true))
            }
        }
    }

    /// Interval body after `{`: scan to `}`, then validate contents.
    fn parse_interval(&mut self) -> Result<(u32, Option<u32>), &'static str> {
        let content_start = self.i;
        let mut j = self.i;
        while j < self.s.len() && self.s[j] != b'}' {
            j += 1;
        }
        if j == self.s.len() {
            return Err(EBRACE);
        }
        let content = &self.s[content_start..j];
        self.i = j + 1;

        // Grammar: [0-9]* (',' [0-9]*)?  — nonempty overall.
        let comma = content.iter().position(|&b| b == b',');
        if content.iter().filter(|&&b| b == b',').count() > 1 {
            return Err(BADBR);
        }
        let (lo_s, hi_s) = match comma {
            Some(p) => (&content[..p], Some(&content[p + 1..])),
            None => (content, None),
        };
        if content.is_empty()
            || !lo_s.iter().all(|b| b.is_ascii_digit())
            || hi_s.is_some_and(|h| !h.iter().all(|b| b.is_ascii_digit()))
        {
            return Err(BADBR);
        }
        let num = |d: &[u8]| -> u64 {
            let mut v: u64 = 0;
            for &b in d {
                v = v.saturating_mul(10).saturating_add((b - b'0') as u64);
            }
            v
        };
        let (lo, hi) = match hi_s {
            None => {
                if lo_s.is_empty() {
                    return Err(BADBR);
                }
                let n = num(lo_s);
                (n, Some(n))
            }
            Some(h) => {
                let lo = if lo_s.is_empty() { 0 } else { num(lo_s) };
                let hi = if h.is_empty() { None } else { Some(num(h)) };
                (lo, hi)
            }
        };
        if let Some(h) = hi {
            if lo > h {
                return Err(BADBR);
            }
        }
        if lo > DUP_MAX || hi.is_some_and(|h| h > DUP_MAX) {
            return Err(ESIZE);
        }
        Ok((lo as u32, hi.map(|h| h as u32)))
    }

    // -- bracket expressions -------------------------------------------------

    fn parse_class(&mut self) -> Result<Node, &'static str> {
        debug_assert_eq!(self.s[self.i - 1], b'[');
        let mut bits = ClassSet::empty();
        let mut negated = false;
        if self.peek() == Some(b'^') {
            negated = true;
            self.i += 1;
        }
        if self.eof() {
            return Err(BADPAT);
        }
        let mut first = true;
        loop {
            if self.eof() {
                return Err(EBRACK);
            }
            if self.peek() == Some(b']') && !first {
                self.i += 1;
                break;
            }
            let elem = self.class_element(first)?;
            first = false;

            // Range detection (skipped for [:class:] and [=equiv=] starts).
            let range_capable = matches!(elem, Elem::Ch(_));
            let mut added = false;
            if range_capable && self.peek() == Some(b'-') {
                self.i += 1; // consume '-'
                if self.eof() {
                    return Err(EBRACK);
                }
                if self.peek() == Some(b']') {
                    // "-]" — the '-' is a literal element; push back so the
                    // next iteration parses it (and accepts it before ']').
                    self.i -= 1;
                } else {
                    let end = self.class_element(true)?;
                    let (lo, hi) = match (elem, end) {
                        (Elem::Ch(a), Elem::Ch(b)) => (a, b),
                        // [=x=] cannot be a range end → REG_ERANGE.
                        (_, Elem::Equiv(_)) | (_, Elem::Class(_)) => return Err(ERANGE),
                        _ => unreachable!(),
                    };
                    if lo > hi {
                        return Err(ERANGE);
                    }
                    bits.range(lo, hi);
                    added = true;
                }
            }
            if !added {
                match elem {
                    Elem::Ch(b) | Elem::Equiv(b) => bits.set(b),
                    Elem::Class(set) => bits.union(&set),
                }
            }
        }
        if negated {
            bits.negate();
        }
        Ok(Node::Class(bits))
    }

    /// Parse one bracket element.  `accept_hyphen` mirrors glibc's
    /// first_round flag: a '-' is only allowed bare at the first position
    /// or immediately before ']'.
    fn class_element(&mut self, accept_hyphen: bool) -> Result<Elem, &'static str> {
        let c = self.peek().unwrap();
        if c == b'['
            && self
                .peek_at(1)
                .is_some_and(|d| matches!(d, b'.' | b'=' | b':'))
        {
            let delim = self.peek_at(1).unwrap();
            self.i += 2;
            let name_start = self.i;
            // Name runs until `delim` followed by `]`; >31 chars → EBRACK.
            let name_end = loop {
                if self.eof() {
                    return Err(EBRACK);
                }
                if self.s[self.i] == delim && self.peek_at(1) == Some(b']') {
                    break self.i;
                }
                if self.i - name_start >= 31 {
                    return Err(EBRACK);
                }
                self.i += 1;
            };
            let name = &self.s[name_start..name_end];
            self.i += 2; // skip `delim]`
            return match delim {
                b':' => match posix_class(name) {
                    Some(set) => Ok(Elem::Class(set)),
                    None => Err(ECTYPE),
                },
                b'.' | b'=' => {
                    if name.len() == 1 {
                        let b = name[0];
                        if delim == b'.' {
                            Ok(Elem::Ch(b))
                        } else {
                            Ok(Elem::Equiv(b))
                        }
                    } else {
                        Err(ECOLLATE)
                    }
                }
                _ => unreachable!(),
            };
        }
        if c == b'-' && !accept_hyphen {
            // '-' as an element start: only legal immediately before ']'.
            if self.peek_at(1) == Some(b']') {
                self.i += 1;
                return Ok(Elem::Ch(b'-'));
            }
            return Err(ERANGE);
        }
        self.i += 1;
        Ok(Elem::Ch(c))
    }
}

// ---------------------------------------------------------------------------
// Compiler — Thompson NFA construction.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum Patch {
    Jmp(usize),
    Split2(usize),
}

struct Frag {
    start: usize,
    outs: Vec<Patch>,
}

#[derive(Debug, Clone)]
enum Inst {
    Char(u8),
    Any,
    Class(ClassSet),
    Split(usize, usize),
    Jmp(usize),
    Assert(Assert),
    Nop,
    Match,
}

struct Compiler {
    prog: Vec<Inst>,
}

impl Compiler {
    fn emit(&mut self, inst: Inst) -> Result<usize, &'static str> {
        if self.prog.len() >= MAX_INSTS {
            return Err(ESIZE);
        }
        self.prog.push(inst);
        Ok(self.prog.len() - 1)
    }

    fn patch_to(&mut self, outs: &[Patch], target: usize) {
        for p in outs {
            match *p {
                Patch::Jmp(pc) => self.prog[pc] = Inst::Jmp(target),
                Patch::Split2(pc) => {
                    if let Inst::Split(a, _) = self.prog[pc] {
                        self.prog[pc] = Inst::Split(a, target);
                    }
                }
            }
        }
    }

    fn cat(&mut self, a: Frag, b: Frag) -> Frag {
        self.patch_to(&a.outs, b.start);
        Frag {
            start: a.start,
            outs: b.outs,
        }
    }

    fn node(&mut self, n: &Node) -> Result<Frag, &'static str> {
        match n {
            Node::Empty => {
                let pc = self.emit(Inst::Nop)?;
                Ok(Frag {
                    start: pc,
                    outs: vec![],
                })
            }
            Node::Char(c) => {
                let pc = self.emit(Inst::Char(*c))?;
                Ok(Frag {
                    start: pc,
                    outs: vec![],
                })
            }
            Node::Any => {
                let pc = self.emit(Inst::Any)?;
                Ok(Frag {
                    start: pc,
                    outs: vec![],
                })
            }
            Node::Class(set) => {
                let pc = self.emit(Inst::Class(*set))?;
                Ok(Frag {
                    start: pc,
                    outs: vec![],
                })
            }
            Node::Assert(a) => {
                let pc = self.emit(Inst::Assert(*a))?;
                Ok(Frag {
                    start: pc,
                    outs: vec![],
                })
            }
            Node::Cat(items) => {
                let mut it = items.iter();
                let Some(first) = it.next() else {
                    return self.node(&Node::Empty);
                };
                let mut frag = self.node(first)?;
                for item in it {
                    let g = self.node(item)?;
                    frag = self.cat(frag, g);
                }
                Ok(frag)
            }
            Node::Alt(branches) => self.alt(branches),
            Node::Repeat { node, min, max } => self.repeat(node, *min, *max),
        }
    }

    /// Iterative alternation: all Split insts are emitted first, then each
    /// branch followed by a Jmp barrier (except the last, which falls
    /// through to the join point).
    fn alt(&mut self, branches: &[Node]) -> Result<Frag, &'static str> {
        if branches.len() == 1 {
            return self.node(&branches[0]);
        }
        let n = branches.len();
        let mut splits = Vec::with_capacity(n);
        for _ in 0..n {
            splits.push(self.emit(Inst::Split(0, 0))?);
        }
        let mut starts = Vec::with_capacity(n);
        let mut outs = Vec::new();
        for (i, b) in branches.iter().enumerate() {
            let f = self.node(b)?;
            if i + 1 < n {
                let j = self.emit(Inst::Jmp(0))?;
                self.patch_to(&f.outs, j);
                outs.push(Patch::Jmp(j));
            } else {
                outs.extend(f.outs.iter().copied());
            }
            starts.push(f.start);
        }
        for i in 0..n - 1 {
            self.prog[splits[i]] = Inst::Split(starts[i], starts[i + 1]);
        }
        // Last split's alternate target joins whatever follows.
        self.prog[splits[n - 1]] = Inst::Split(starts[n - 1], usize::MAX);
        outs.push(Patch::Split2(splits[n - 1]));
        Ok(Frag {
            start: splits[0],
            outs,
        })
    }

    fn repeat(&mut self, node: &Node, min: u32, max: Option<u32>) -> Result<Frag, &'static str> {
        let mut acc: Option<Frag> = None;
        for _ in 0..min {
            let f = self.node(node)?;
            acc = Some(match acc {
                None => f,
                Some(a) => self.cat(a, f),
            });
        }
        match max {
            None => {
                let f = self.star(node)?;
                acc = Some(match acc {
                    None => f,
                    Some(a) => self.cat(a, f),
                });
            }
            Some(mx) => {
                for _ in min..mx {
                    let f = self.opt(node)?;
                    acc = Some(match acc {
                        None => f,
                        Some(a) => self.cat(a, f),
                    });
                }
            }
        }
        match acc {
            Some(f) => Ok(f),
            None => self.node(&Node::Empty),
        }
    }

    /// `body*` — Split(body, end); body; Jmp back.
    fn star(&mut self, node: &Node) -> Result<Frag, &'static str> {
        let sp = self.emit(Inst::Split(0, 0))?;
        let f = self.node(node)?;
        let back = self.emit(Inst::Jmp(sp))?;
        self.patch_to(&f.outs, back);
        let end = self.prog.len();
        self.prog[sp] = Inst::Split(f.start, end);
        Ok(Frag {
            start: sp,
            outs: vec![],
        })
    }

    /// Optional single copy — Split(body, skip); body→cont; skip→join.
    fn opt(&mut self, node: &Node) -> Result<Frag, &'static str> {
        let sp = self.emit(Inst::Split(0, 0))?;
        let f = self.node(node)?;
        let cont = self.emit(Inst::Jmp(0))?;
        let skip = self.emit(Inst::Jmp(0))?;
        self.prog[sp] = Inst::Split(f.start, skip);
        self.patch_to(&f.outs, cont);
        Ok(Frag {
            start: sp,
            outs: vec![Patch::Jmp(cont), Patch::Jmp(skip)],
        })
    }
}

// ---------------------------------------------------------------------------
// Pike VM — existence-only NFA simulation (REG_NOSUB).
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct Ere {
    prog: Vec<Inst>,
    start: usize,
}

impl Ere {
    /// regcomp(pattern, REG_EXTENDED | REG_NOSUB); Err carries the
    /// regerror(3) message text.
    pub fn compile(pattern: &[u8]) -> Result<Ere, &'static str> {
        let mut p = Parser { s: pattern, i: 0 };
        let ast = p.parse_alt(false)?;
        let mut c = Compiler { prog: Vec::new() };
        let frag = c.node(&ast)?;
        let m = c.emit(Inst::Match)?;
        c.patch_to(&frag.outs, m);
        Ok(Ere {
            prog: c.prog,
            start: frag.start,
        })
    }

    /// regexec unanchored search: true if the pattern matches anywhere.
    pub fn is_match(&self, s: &[u8]) -> bool {
        let n = self.prog.len();
        let mut clist: Vec<usize> = Vec::with_capacity(256);
        let mut nlist: Vec<usize> = Vec::with_capacity(256);
        // Generation-stamped visited marks (avoid O(n) clearing per step).
        let mut cmark = vec![0u32; n];
        let mut nmark = vec![0u32; n];
        let mut gen = 0u32;
        let mut matched = false;
        let mut stack: Vec<usize> = Vec::with_capacity(64);

        macro_rules! add_thread {
            ($pc:expr, $pos:expr, $list:expr, $mark:expr) => {{
                stack.clear();
                stack.push($pc);
                while let Some(pc) = stack.pop() {
                    if $mark[pc] == gen {
                        continue;
                    }
                    $mark[pc] = gen;
                    match self.prog[pc] {
                        Inst::Jmp(t) => stack.push(t),
                        Inst::Split(a, b) => {
                            stack.push(a);
                            stack.push(b);
                        }
                        Inst::Nop => stack.push(pc + 1),
                        Inst::Assert(a) => {
                            if assert_ok(a, $pos, s) {
                                stack.push(pc + 1);
                            }
                        }
                        Inst::Match => {
                            matched = true;
                            $list.push(pc);
                        }
                        _ => $list.push(pc),
                    }
                }
            }};
        }

        // Seed the start state at position 0 (unanchored search re-seeds at
        // every subsequent position below).
        gen += 1;
        add_thread!(self.start, 0, clist, cmark);

        let mut pos = 0usize;
        loop {
            if matched {
                return true;
            }
            if pos == s.len() {
                return false;
            }
            // Consume s[pos]: advance every thread whose inst accepts it.
            gen += 1;
            nlist.clear();
            let b = s[pos];
            for &pc in &clist {
                let accept = match self.prog[pc] {
                    Inst::Char(c) => c == b,
                    Inst::Any => true,
                    Inst::Class(set) => set.contains(b),
                    _ => false,
                };
                if accept {
                    add_thread!(pc + 1, pos + 1, nlist, nmark);
                }
            }
            std::mem::swap(&mut clist, &mut nlist);
            std::mem::swap(&mut cmark, &mut nmark);
            // Unanchored: a match may begin at the next position.
            add_thread!(self.start, pos + 1, clist, cmark);
            pos += 1;
        }
    }
}

fn assert_ok(a: Assert, pos: usize, s: &[u8]) -> bool {
    let prev_word = pos > 0 && is_word(s[pos - 1]);
    let cur_word = pos < s.len() && is_word(s[pos]);
    match a {
        Assert::Start => pos == 0,
        Assert::End => pos == s.len(),
        Assert::WordBoundary => prev_word != cur_word,
        Assert::NotWordBoundary => prev_word == cur_word,
        Assert::WordStart => !prev_word && cur_word,
        Assert::WordEnd => prev_word && !cur_word,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(pat: &str, text: &str) -> bool {
        Ere::compile(pat.as_bytes())
            .unwrap()
            .is_match(text.as_bytes())
    }

    #[test]
    fn basics() {
        assert!(m("a.c", "abc"));
        assert!(!m("^a.c$", "xabc"));
        assert!(m("a|b", "xbx"));
        assert!(m("", "anything"));
        assert!(m("^$", ""));
        assert!(!m("^$", "x"));
    }

    #[test]
    fn glibc_quirks() {
        // Unmatched ')' is literal.
        assert!(Ere::compile(b")").is_ok());
        assert!(m("a)", "a)b"));
        // '\d' is literal 'd', '\w' is a class, '\b' a boundary.
        assert!(m("\\d+", "d5"));
        assert!(!m("\\d+", "55"));
        assert!(m("\\w+", "a_b9"));
        assert!(m("\\bword\\b", "a word!"));
        assert!(!m("\\bword\\b", "sword"));
        assert!(m("\\<word", "word x"));
        assert!(!m("\\<word", "sword"));
        // Interval forms.
        assert!(m("a{,3}", "aa"));
        assert!(m("a{,}", "zzz"));
        assert!(m("a**", "zzz")); // stacked repetition collapses to nullable
                                  // Errors.
        assert_eq!(Ere::compile(b"(").unwrap_err(), EPAREN);
        assert_eq!(Ere::compile(b"*a").unwrap_err(), BADRPT);
        assert_eq!(Ere::compile(b"a{").unwrap_err(), EBRACE);
        assert_eq!(Ere::compile(b"a{}").unwrap_err(), BADBR);
        assert_eq!(Ere::compile(b"a{2,1}").unwrap_err(), BADBR);
        assert_eq!(Ere::compile(b"a{40000}").unwrap_err(), ESIZE);
        assert_eq!(Ere::compile(b"a\\").unwrap_err(), EESCAPE);
        assert_eq!(Ere::compile(b"[").unwrap_err(), BADPAT);
        assert_eq!(Ere::compile(b"[a").unwrap_err(), EBRACK);
        assert_eq!(Ere::compile(b"[z-a]").unwrap_err(), ERANGE);
        assert_eq!(Ere::compile(b"[[:foo:]]").unwrap_err(), ECTYPE);
        assert_eq!(Ere::compile(b"[a-b-c]").unwrap_err(), ERANGE);
    }

    #[test]
    fn classes() {
        assert!(m("[a-c]+", "zzb"));
        assert!(m("[^a]+", "bbb"));
        assert!(m("[]a]", "]"));
        assert!(m("[[:digit:]]+", "abc123"));
        assert!(Ere::compile(b"[[:^alpha:]]").is_err());
    }
}
