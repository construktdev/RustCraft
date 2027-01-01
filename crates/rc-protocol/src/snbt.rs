//! NBT as text, and the paths that lead into it, both the way commands write them.

use std::borrow::Cow;
use std::fmt::Write;

use crate::nbt::{Compound, Nbt};

const MAX_DEPTH: usize = 128;
/// What commands write is nested less deeply than that, because files put it into something else.
const MAX_STORED: usize = 110;

type Result<T> = std::result::Result<T, String>;

struct Scanner<'a> {
    text: &'a str,
    at: usize,
    depth: usize,
}

/// Reads a whole text.
pub fn parse(text: &str) -> Result<Nbt> {
    let (tag, end) = parse_start(text)?;
    if text[end..].trim().is_empty() { Ok(tag) } else { Err(format!("Unexpected text: {}", text[end..].trim())) }
}

/// Reads the value at the start of a text. The second result is where it ends.
pub fn parse_start(text: &str) -> Result<(Nbt, usize)> {
    let mut scanner = Scanner { text, at: 0, depth: 0 };
    let tag = scanner.value()?;
    Ok((tag, scanner.at))
}

fn plain(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '+')
}

/// Reads a number with its suffix. `None` if it is just a word.
fn number(word: &str) -> Option<Nbt> {
    let lower = word.to_ascii_lowercase();
    let (sign, digits) = match lower.strip_prefix(['-', '+']) {
        Some(rest) => (if lower.starts_with('-') { "-" } else { "" }, rest),
        None => ("", lower.as_str()),
    };
    if !digits.starts_with(|c: char| c.is_ascii_digit() || c == '.') || digits.ends_with('_') {
        return None;
    }
    let (radix, digits) = match (digits.strip_prefix("0x"), digits.strip_prefix("0b")) {
        (Some(hex), _) => (16, hex),
        (_, Some(bits)) if !bits.is_empty() => (2, bits),
        _ => (10, digits),
    };
    let clean = |digits: &str| format!("{sign}{}", digits.replace('_', ""));
    // In hexadecimal numbers, b, d and f are digits unless a sign mark precedes them.
    let last = digits.chars().last()?;
    let marks: &[char] = if radix == 16 { &['s', 'i', 'l'] } else { &['b', 's', 'i', 'l', 'f', 'd'] };
    let (body, mark) = match digits.strip_suffix(marks) {
        Some(body) => (body, Some(last)),
        None => (digits, None),
    };
    let (body, unsigned) = match body.strip_suffix('u') {
        Some(body) if mark.is_some() => (body, true),
        _ => (body.strip_suffix('s').filter(|_| mark.is_some()).unwrap_or(body), false),
    };
    if body.is_empty() {
        return None;
    }
    let whole = || i128::from_str_radix(&clean(body), radix).ok();
    let fits = |bits: u32| {
        let value = whole()?;
        let (low, high) = if unsigned { (0, (1 << bits) - 1) } else { (-(1 << (bits - 1)), (1 << (bits - 1)) - 1) };
        // Unsigned values keep their bits.
        (low..=high).contains(&value).then_some(value as i64)
    };
    match mark {
        Some('b') => fits(8).map(|v| Nbt::Byte(v as i8)),
        Some('s') => fits(16).map(|v| Nbt::Short(v as i16)),
        Some('i') => fits(32).map(|v| Nbt::Int(v as i32)),
        Some('l') => fits(64).map(Nbt::Long),
        Some('f') => clean(body).parse().ok().filter(|v: &f32| v.is_finite()).map(Nbt::Float),
        Some('d') => clean(body).parse().ok().filter(|v: &f64| v.is_finite()).map(Nbt::Double),
        _ if radix == 10 && body.contains(['.', 'e']) => {
            clean(body).parse().ok().filter(|v: &f64| v.is_finite()).map(Nbt::Double)
        }
        _ => fits(32).map(|v| Nbt::Int(v as i32)),
    }
}

impl<'a> Scanner<'a> {
    fn rest(&self) -> &'a str {
        &self.text[self.at..]
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn skip(&mut self) {
        self.at += self.rest().len() - self.rest().trim_start().len();
    }

    /// Takes a character if it comes next.
    fn take(&mut self, wanted: char) -> bool {
        self.skip();
        let found = self.peek() == Some(wanted);
        if found {
            self.at += wanted.len_utf8();
        }
        found
    }

    fn expect(&mut self, wanted: char) -> Result<()> {
        if self.take(wanted) { Ok(()) } else { Err(format!("`{wanted}` is missing before `{}`", self.rest())) }
    }

    fn word(&mut self) -> &'a str {
        let rest = self.rest();
        let word = &rest[..rest.find(|c| !plain(c)).unwrap_or(rest.len())];
        self.at += word.len();
        word
    }

    fn quoted(&mut self, quote: char) -> Result<String> {
        self.at += 1;
        let mut out = String::new();
        let mut chars = self.rest().char_indices();
        let broken = || "The text is not closed".to_owned();
        loop {
            let (index, c) = chars.next().ok_or_else(broken)?;
            if c == quote {
                self.at += index + 1;
                return Ok(out);
            }
            if c != '\\' {
                out.push(c);
                continue;
            }
            let (_, mark) = chars.next().ok_or_else(broken)?;
            let digits = match mark {
                'n' => '\n',
                't' => '\t',
                'r' => '\r',
                'b' => '\u{8}',
                'f' => '\u{c}',
                's' => ' ',
                '\\' | '"' | '\'' => mark,
                'x' | 'u' | 'U' => {
                    let count = match mark {
                        'x' => 2,
                        'u' => 4,
                        _ => 8,
                    };
                    let mut code = 0;
                    for _ in 0..count {
                        let digit = chars.next().and_then(|(_, c)| c.to_digit(16));
                        code = code << 4 | digit.ok_or("Invalid escape sequence")?;
                    }
                    char::from_u32(code).unwrap_or('\u{FFFD}')
                }
                _ => return Err(format!("Invalid escape sequence \\{mark}")),
            };
            out.push(digits);
        }
    }

    fn key(&mut self) -> Result<String> {
        self.skip();
        match self.peek() {
            Some(quote @ ('"' | '\'')) => self.quoted(quote),
            _ => match self.word() {
                "" => Err("A name is missing".into()),
                word => Ok(word.to_owned()),
            },
        }
    }

    fn compound(&mut self) -> Result<Compound> {
        self.expect('{')?;
        self.enter()?;
        let mut out = Compound::new();
        while !self.take('}') {
            let key = self.key()?;
            self.expect(':')?;
            let value = self.value()?;
            out.put(&key, value);
            if !self.take(',') {
                self.expect('}')?;
                break;
            }
        }
        self.depth -= 1;
        Ok(out)
    }

    fn enter(&mut self) -> Result<()> {
        self.depth += 1;
        if self.depth > MAX_DEPTH { Err("Nested too deeply".into()) } else { Ok(()) }
    }

    fn list(&mut self) -> Result<Nbt> {
        self.expect('[')?;
        self.enter()?;
        self.skip();
        let kind = self.rest().chars().next().filter(|c| matches!(c, 'B' | 'I' | 'L'));
        let kind = kind.filter(|_| self.rest()[1..].trim_start().starts_with(';'));
        if kind.is_some() {
            self.at += 1;
            self.expect(';')?;
        }
        let mut items = Vec::new();
        while !self.take(']') {
            items.push(self.value()?);
            if !self.take(',') {
                self.expect(']')?;
                break;
            }
        }
        self.depth -= 1;
        let whole = |item: &Nbt| item.as_i64().ok_or_else(|| "An array only holds whole numbers".to_owned());
        Ok(match kind {
            Some('B') => Nbt::ByteArray(items.iter().map(|v| Ok(whole(v)? as u8)).collect::<Result<_>>()?),
            Some('I') => Nbt::IntArray(items.iter().map(|v| Ok(whole(v)? as i32)).collect::<Result<_>>()?),
            Some(_) => Nbt::LongArray(items.iter().map(whole).collect::<Result<_>>()?),
            None => Nbt::List(items),
        })
    }

    fn value(&mut self) -> Result<Nbt> {
        self.skip();
        match self.peek() {
            Some('{') => self.compound().map(Nbt::Compound),
            Some('[') => self.list(),
            Some(quote @ ('"' | '\'')) => self.quoted(quote).map(Nbt::String),
            _ => match self.word() {
                "" => Err("A value is missing".into()),
                "true" => Ok(Nbt::Byte(1)),
                "false" => Ok(Nbt::Byte(0)),
                word => Ok(number(word).unwrap_or_else(|| Nbt::from(word))),
            },
        }
    }
}

/// Name or text in quotation marks, unless it may stand without them
fn write_text(text: &str, free: bool, out: &mut String) {
    if free && !text.is_empty() && text.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.+".contains(&b)) {
        out.push_str(text);
        return;
    }
    let quote = if text.contains('"') && !text.contains('\'') { '\'' } else { '"' };
    out.push(quote);
    for c in text.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\\' => out.push_str("\\\\"),
            c if c == quote => out.extend(['\\', c]),
            c => out.push(c),
        }
    }
    out.push(quote);
}

fn write_array<T: std::fmt::Display>(kind: &str, unit: &str, all: &[T], out: &mut String) {
    out.push_str(kind);
    for (i, value) in all.iter().enumerate() {
        out.push_str(if i > 0 { "," } else { "" });
        _ = write!(out, "{value}{unit}");
    }
    out.push(']');
}

impl Nbt {
    /// The text form, which [`parse`] reads again
    pub fn to_snbt(&self) -> String {
        let mut out = String::new();
        self.write_snbt(&mut out);
        out
    }

    fn write_snbt(&self, out: &mut String) {
        _ = match self {
            Self::Byte(v) => write!(out, "{v}b"),
            Self::Short(v) => write!(out, "{v}s"),
            Self::Int(v) => write!(out, "{v}"),
            Self::Long(v) => write!(out, "{v}L"),
            Self::Float(v) => write!(out, "{v}f"),
            Self::Double(v) => write!(out, "{v}d"),
            Self::String(text) => return write_text(text, false, out),
            Self::ByteArray(all) => {
                let all: Vec<i8> = all.iter().map(|v| *v as i8).collect();
                return write_array("[B;", "B", &all, out);
            }
            Self::IntArray(all) => return write_array("[I;", "", all, out),
            Self::LongArray(all) => return write_array("[L;", "L", all, out),
            Self::List(all) => {
                out.push('[');
                for (i, value) in all.iter().enumerate() {
                    out.push_str(if i > 0 { "," } else { "" });
                    value.write_snbt(out);
                }
                out.push(']');
                return;
            }
            Self::Compound(all) => {
                out.push('{');
                for (i, (key, value)) in all.0.iter().enumerate() {
                    out.push_str(if i > 0 { "," } else { "" });
                    write_text(key, true, out);
                    out.push(':');
                    value.write_snbt(out);
                }
                out.push('}');
                return;
            }
        };
    }

    /// Does this contain everything `wanted` names? Lists only need to have a fitting entry for each wanted one.
    pub fn covers(&self, wanted: &Nbt) -> bool {
        match (self, wanted) {
            (Self::Compound(own), Self::Compound(wanted)) => own.covers(wanted),
            (Self::List(own), Self::List(wanted)) => {
                if wanted.is_empty() {
                    return own.is_empty();
                }
                wanted.iter().all(|wanted| own.iter().any(|item| item.covers(wanted)))
            }
            _ => self == wanted,
        }
    }

    /// Element of an array. Lists do not need this, theirs can be borrowed.
    fn element(&self, index: usize) -> Option<Nbt> {
        match self {
            Self::ByteArray(all) => all.get(index).map(|v| Self::Byte(*v as i8)),
            Self::IntArray(all) => all.get(index).map(|v| Self::Int(*v)),
            Self::LongArray(all) => all.get(index).map(|v| Self::Long(*v)),
            _ => None,
        }
    }

    /// Puts a whole number into an array. Nothing else fits into one.
    fn replace(&mut self, index: usize, value: &Nbt) -> bool {
        let Some(value) = value.as_i64() else { return false };
        match self {
            Self::ByteArray(all) => all[index] = value as u8,
            Self::IntArray(all) => all[index] = value as i32,
            Self::LongArray(all) => all[index] = value,
            _ => return false,
        }
        true
    }

    /// Adds a value to a list, `None` if this is no list. Arrays refuse everything but whole numbers.
    pub fn insert(&mut self, index: usize, value: Nbt) -> Option<bool> {
        let number = value.as_i64();
        match (self, number) {
            (Self::List(all), _) => all.insert(index, value),
            (Self::ByteArray(all), Some(value)) => all.insert(index, value as u8),
            (Self::IntArray(all), Some(value)) => all.insert(index, value as i32),
            (Self::LongArray(all), Some(value)) => all.insert(index, value),
            (Self::ByteArray(_) | Self::IntArray(_) | Self::LongArray(_), None) => return Some(false),
            _ => return None,
        }
        Some(true)
    }

    /// Length of a list or an array
    pub fn length(&self) -> Option<usize> {
        let many = matches!(self, Self::List(_) | Self::ByteArray(_) | Self::IntArray(_) | Self::LongArray(_));
        many.then(|| self.items())
    }

    /// Number of levels below this value
    pub fn depth(&self) -> usize {
        match self {
            Self::List(all) => 1 + all.iter().map(Nbt::depth).max().unwrap_or(0),
            Self::Compound(all) => 1 + deepest(all),
            _ => 0,
        }
    }

    fn items(&self) -> usize {
        match self {
            Self::List(all) => all.len(),
            Self::ByteArray(all) => all.len(),
            Self::IntArray(all) => all.len(),
            Self::LongArray(all) => all.len(),
            _ => 0,
        }
    }
}

impl Compound {
    pub fn covers(&self, wanted: &Compound) -> bool {
        wanted.0.iter().all(|(key, value)| self.get(key).is_some_and(|own| own.covers(value)))
    }

    pub fn get_mut(&mut self, key: &str) -> Option<&mut Nbt> {
        self.0.iter_mut().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    /// Takes over everything from another compound, whose compounds are merged as well. Did that change something?
    pub fn merge(&mut self, other: &Compound) -> bool {
        let mut changed = false;
        for (key, value) in &other.0 {
            changed |= match (self.get_mut(key), value) {
                (Some(Nbt::Compound(own)), Nbt::Compound(value)) => own.merge(value),
                (Some(own), value) if own == value => false,
                (Some(own), value) => {
                    own.clone_from(value);
                    true
                }
                (None, value) => {
                    self.0.push((key.clone(), value.clone()));
                    true
                }
            };
        }
        changed
    }

    pub fn take(&mut self, key: &str) -> Option<Nbt> {
        let place = self.0.iter().position(|(k, _)| k == key)?;
        Some(self.0.remove(place).1)
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Node {
    /// `name`, or `name{…}` for one that has to contain something
    Key(String, Option<Compound>),
    /// `[3]`, from the end if negative
    Index(i32),
    /// `[]`
    All,
    /// `[{…}]`
    Matching(Compound),
    /// `{…}` at the beginning
    Root(Compound),
}

/// Way to values inside a tag, such as `Items[0].count`
#[derive(Clone, Debug, PartialEq)]
pub struct Path(Vec<Node>);

impl Path {
    pub fn parse(text: &str) -> Result<Self> {
        let mut scanner = Scanner { text, at: 0, depth: 0 };
        let mut nodes = Vec::new();
        let invalid = || format!("Invalid path: {text}");
        while let Some(next) = scanner.peek() {
            let node = match next {
                '{' if nodes.is_empty() => Node::Root(scanner.compound()?),
                '[' => {
                    scanner.at += 1;
                    let node = match scanner.peek() {
                        Some('{') => Node::Matching(scanner.compound()?),
                        Some(']') => Node::All,
                        _ => Node::Index(scanner.word().parse().map_err(|_| invalid())?),
                    };
                    scanner.expect(']')?;
                    node
                }
                quote @ ('"' | '\'') => Node::Key(scanner.quoted(quote)?, None),
                _ => {
                    let rest = scanner.rest();
                    let end = rest.find(|c: char| c.is_whitespace() || "\"'[].{}".contains(c)).unwrap_or(rest.len());
                    if end == 0 {
                        return Err(invalid());
                    }
                    scanner.at += end;
                    Node::Key(rest[..end].to_owned(), None)
                }
            };
            let node = match node {
                Node::Key(name, _) if scanner.peek() == Some('{') => Node::Key(name, Some(scanner.compound()?)),
                node => node,
            };
            nodes.push(node);
            match scanner.peek() {
                Some('.') => {
                    scanner.at += 1;
                    if scanner.peek().is_none_or(|c| c == '.' || c == '[') {
                        return Err(invalid());
                    }
                }
                None | Some('[') => {}
                Some(_) => return Err(invalid()),
            }
        }
        if nodes.is_empty() { Err(invalid()) } else { Ok(Self(nodes)) }
    }

    /// Name the path starts with, if it does start with one
    pub fn first(&self) -> Option<&str> {
        match self.0.first() {
            Some(Node::Key(name, _)) => Some(name),
            _ => None,
        }
    }

    /// Number of values the path leads to. Nothing is copied for this.
    pub fn count(&self, root: &Compound) -> usize {
        let mut count = 0;
        self.visit(root, &mut |_| count += 1);
        count
    }

    pub fn find(&self, root: &Compound) -> Vec<Nbt> {
        let mut out = Vec::new();
        self.visit(root, &mut |tag| out.push(tag.clone()));
        out
    }

    pub fn visit(&self, root: &Compound, each: &mut dyn FnMut(&Nbt)) {
        match self.0.split_first() {
            Some((Node::Root(wanted), rest)) if root.covers(wanted) => match rest.first() {
                Some(_) => step_key(rest, root, each),
                // Only this case needs the root as a value.
                None => each(&Nbt::Compound(root.clone())),
            },
            Some((Node::Key(..), _)) => step_key(&self.0, root, each),
            _ => {}
        }
    }

    /// Puts a value at every place the path leads to, and creates what is missing on the way. The result is the
    /// number of places where that changes something.
    pub fn set(&self, root: &mut Compound, value: &Nbt) -> usize {
        self.edit_value(root, value).changed
    }

    /// Like [`Path::set`], but also tells whether there was a place for the value at all
    pub fn edit_value(&self, root: &mut Compound, value: &Nbt) -> Reached {
        let each = &mut |tag: &mut Nbt, fresh| {
            let new = fresh || tag != value;
            if new && !fresh {
                tag.clone_from(value);
            }
            Ok(new)
        };
        if self.fits(value) { self.reach(root, value, false, each).unwrap_or_default() } else { Reached::default() }
    }

    /// Changes every place the path leads to. Places that are missing start as a copy of `blank`.
    /// `each` says whether it has changed something, and learns whether the place is new.
    pub fn edit(&self, root: &mut Compound, blank: &Nbt, each: &mut Edit<'_>) -> Result<Reached> {
        self.reach(root, blank, true, each)
    }

    fn reach(&self, root: &mut Compound, blank: &Nbt, patterns: bool, each: &mut Edit<'_>) -> Result<Reached> {
        let mut own = Nbt::Compound(std::mem::take(root));
        let mut walk = Walk { blank, patterns, each, reached: Reached::default() };
        let result = walk.reach(&self.0, &mut own, false);
        let reached = walk.reached;
        if let Nbt::Compound(own) = own {
            *root = own;
        }
        result.map(|()| reached)
    }

    /// Takes away everything the path leads to. The result is the number of places.
    pub fn remove(&self, root: &mut Compound) -> usize {
        let mut own = Nbt::Compound(std::mem::take(root));
        let count = remove(&self.0, &mut own);
        if let Nbt::Compound(own) = own {
            *root = own;
        }
        count
    }

    /// Can this value go there without everything getting nested so deeply that files cannot hold it?
    pub fn fits(&self, value: &Nbt) -> bool {
        let depth = |node: &Node| match node {
            Node::Key(_, Some(wanted)) | Node::Matching(wanted) | Node::Root(wanted) => deepest(wanted) + 1,
            _ => 1,
        };
        value.depth() + self.0.iter().map(depth).sum::<usize>() <= MAX_STORED
    }
}

pub type Edit<'a> = dyn FnMut(&mut Nbt, bool) -> Result<bool> + 'a;

/// How many places a path has led to
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reached {
    pub places: usize,
    pub changed: usize,
}

fn deepest(tag: &Compound) -> usize {
    tag.0.iter().map(|(_, value)| value.depth()).max().unwrap_or(0)
}

fn step_key(nodes: &[Node], from: &Compound, each: &mut dyn FnMut(&Nbt)) {
    if let Some((Node::Key(name, wanted), rest)) = nodes.split_first()
        && let Some(child) = from.get(name)
        && wanted.as_ref().is_none_or(|wanted| child.as_compound().is_some_and(|child| child.covers(wanted)))
    {
        walk(rest, child, each);
    }
}

fn walk(nodes: &[Node], tag: &Nbt, each: &mut dyn FnMut(&Nbt)) {
    let Some((node, rest)) = nodes.split_first() else { return each(tag) };
    let item = |index: usize| match tag {
        Nbt::List(all) => all.get(index).map(Cow::Borrowed),
        _ => tag.element(index).map(Cow::Owned),
    };
    match node {
        Node::Key(..) => tag.as_compound().into_iter().for_each(|from| step_key(nodes, from, each)),
        Node::Index(index) => {
            if let Some(child) = place(*index, tag.items()).and_then(item) {
                walk(rest, &child, each);
            }
        }
        Node::All => (0..tag.items()).filter_map(item).for_each(|child| walk(rest, &child, each)),
        Node::Matching(wanted) => {
            if let Nbt::List(all) = tag {
                let fits = |item: &&Nbt| item.as_compound().is_some_and(|item| item.covers(wanted));
                all.iter().filter(fits).for_each(|child| walk(rest, child, each));
            }
        }
        Node::Root(_) => {}
    }
}

fn place(index: i32, len: usize) -> Option<usize> {
    let index = if index < 0 { len as i64 + i64::from(index) } else { i64::from(index) };
    usize::try_from(index).ok().filter(|index| *index < len)
}

/// What is created so that this node finds something to work on
fn parent(next: Option<&Node>, value: &Nbt) -> Nbt {
    match next {
        None => value.clone(),
        Some(Node::Key(..) | Node::Root(_)) => Nbt::Compound(Compound::new()),
        Some(_) => Nbt::List(Vec::new()),
    }
}

struct Walk<'a, 'b> {
    /// What a missing place starts as
    blank: &'a Nbt,
    /// Does a pattern at the end create what it describes?
    patterns: bool,
    each: &'a mut Edit<'b>,
    reached: Reached,
}

impl Walk<'_, '_> {
    fn reach(&mut self, nodes: &[Node], tag: &mut Nbt, fresh: bool) -> Result<()> {
        let Some((node, rest)) = nodes.split_first() else {
            self.reached.places += 1;
            self.reached.changed += usize::from((self.each)(tag, fresh)?);
            return Ok(());
        };
        let last = rest.is_empty();
        match (node, tag) {
            (Node::Root(wanted), tag) => {
                if (self.patterns || !last) && tag.as_compound().is_some_and(|own| own.covers(wanted)) {
                    return self.reach(rest, tag, fresh);
                }
            }
            (Node::Key(name, wanted), Nbt::Compound(own)) => {
                let fresh = own.get(name).is_none();
                if fresh {
                    // Nothing that would have to match can be there when the value itself goes here.
                    match wanted {
                        Some(_) if last && !self.patterns => return Ok(()),
                        Some(wanted) => _ = own.put(name, wanted.clone()),
                        None => _ = own.put(name, parent(rest.first(), self.blank)),
                    }
                }
                let fits = |child: &Nbt| {
                    wanted.as_ref().is_none_or(|wanted| child.as_compound().is_some_and(|child| child.covers(wanted)))
                };
                if let Some(child) = own.get_mut(name).filter(|child| fits(child)) {
                    return self.reach(rest, child, fresh);
                }
            }
            (Node::Index(index), Nbt::List(all)) => {
                if let Some(index) = place(*index, all.len()) {
                    return self.reach(rest, &mut all[index], false);
                }
            }
            (Node::All, Nbt::List(all)) => {
                let fresh = all.is_empty();
                if fresh {
                    all.push(parent(rest.first(), self.blank));
                }
                for child in all {
                    self.reach(rest, child, fresh)?;
                }
            }
            (Node::Matching(wanted), Nbt::List(all)) => {
                let fits = |item: &Nbt| item.as_compound().is_some_and(|item| item.covers(wanted));
                let fresh = !all.iter().any(fits);
                if fresh && last && !self.patterns {
                    if all.is_empty() {
                        all.push(self.blank.clone());
                        return self.reach(rest, &mut all[0], true);
                    }
                    return Ok(());
                }
                if fresh {
                    all.push(wanted.clone().into());
                }
                for child in all.iter_mut().filter(|item| fits(item)) {
                    self.reach(rest, child, fresh)?;
                }
            }
            (Node::Index(_) | Node::All, tag) if last => {
                let places = match node {
                    Node::Index(index) => place(*index, tag.items()).map_or(0..0, |index| index..index + 1),
                    _ => 0..tag.items(),
                };
                for index in places {
                    let Some(mut item) = tag.element(index) else { continue };
                    self.reached.places += 1;
                    if (self.each)(&mut item, false)? && tag.replace(index, &item) {
                        self.reached.changed += 1;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn remove(nodes: &[Node], tag: &mut Nbt) -> usize {
    let Some((node, rest)) = nodes.split_first() else { return 0 };
    let last = rest.is_empty();
    match (node, tag) {
        (Node::Root(wanted), tag) if tag.as_compound().is_some_and(|own| own.covers(wanted)) => remove(rest, tag),
        (Node::Key(name, wanted), Nbt::Compound(own)) => {
            let fits = |child: &Nbt| {
                wanted.as_ref().is_none_or(|wanted| child.as_compound().is_some_and(|child| child.covers(wanted)))
            };
            if !own.get(name).is_some_and(fits) {
                0
            } else if last {
                usize::from(own.take(name).is_some())
            } else {
                own.get_mut(name).map_or(0, |child| remove(rest, child))
            }
        }
        (Node::Matching(wanted), Nbt::List(all)) => {
            let fits = |item: &Nbt| item.as_compound().is_some_and(|item| item.covers(wanted));
            if last {
                let before = all.len();
                all.retain(|item| !fits(item));
                before - all.len()
            } else {
                all.iter_mut().filter(|item| fits(item)).map(|child| remove(rest, child)).sum()
            }
        }
        (Node::Index(_) | Node::All, tag) => {
            let places = match node {
                Node::Index(index) => place(*index, tag.items()).map_or(0..0, |index| index..index + 1),
                _ => 0..tag.items(),
            };
            let count = places.len();
            match tag {
                Nbt::List(all) if !last => return all[places].iter_mut().map(|child| remove(rest, child)).sum(),
                Nbt::List(all) => _ = all.drain(places),
                _ if !last => return 0,
                Nbt::ByteArray(all) => _ = all.drain(places),
                Nbt::IntArray(all) => _ = all.drain(places),
                Nbt::LongArray(all) => _ = all.drain(places),
                _ => return 0,
            }
            count
        }
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tag(text: &str) -> Compound {
        match parse(text) {
            Ok(Nbt::Compound(tag)) => tag,
            other => panic!("{text}: {other:?}"),
        }
    }

    #[test]
    fn text_becomes_tags() {
        let all =
            tag(r#"{a:1b, "b c": 2.5, 'd':[1, 2,], e:[I; 1, -2], f:word, g:"q\"\u0041", h:true, i:-3L, j:1_000s}"#);
        assert_eq!(all.get("a"), Some(&Nbt::Byte(1)));
        assert_eq!(all.get("b c"), Some(&Nbt::Double(2.5)));
        assert_eq!(all.list("d").map(<[Nbt]>::len), Some(2));
        assert_eq!(all.get("e"), Some(&Nbt::IntArray(vec![1, -2])));
        assert_eq!((all.string("f"), all.string("g")), (Some("word"), Some("q\"A")));
        assert_eq!((all.get("h"), all.get("i")), (Some(&Nbt::Byte(1)), Some(&Nbt::Long(-3))));
        assert_eq!(all.get("j"), Some(&Nbt::Short(1000)));
        assert_eq!((parse("0xFF"), parse("0b101"), parse("200ub")), (Ok(255.into()), Ok(5.into()), Ok(Nbt::Byte(-56))));
        assert_eq!((parse("1.5f"), parse("1e2"), parse("7d")), (Ok(1.5f32.into()), Ok(100.0.into()), Ok(7.0.into())));
        assert_eq!((parse("300b"), parse("1.2.3")), (Ok("300b".into()), Ok("1.2.3".into())));
        for broken in ["", "{", "{a}", "{a:}", "[1", "\"a", "{a:1}x", "[I;a]", "{a:1 b:2}"] {
            assert!(parse(broken).is_err(), "{broken}");
        }
        assert!(parse(&"[".repeat(5000)).is_err());
    }

    #[test]
    fn paths_find_values() {
        let all = tag(r#"{Items:[{id:"a",n:1},{id:"b",n:2},{id:"a",n:3}], u:[I;4,5], "x y":{z:1}, l:[]}"#);
        let count = |path: &str| Path::parse(path).unwrap().count(&all);
        assert_eq!([count("Items"), count("Items[]"), count("Items[-1].n"), count("Items[3]")], [1, 3, 1, 0]);
        assert_eq!([count("Items[{id:a}].n"), count("u[1]"), count("u[]"), count("l[]")], [2, 1, 2, 0]);
        assert_eq!([count("\"x y\".z"), count("\"x y\"{z:1}"), count("\"x y\"{z:2}"), count("{l:[]}.u")], [1, 1, 0, 1]);
        assert_eq!(Path::parse("Items[{id:\"a\"}].n").unwrap().find(&all), [Nbt::Int(1), Nbt::Int(3)]);
        for broken in ["", ".", "a.", "a..b", "[x]", "a[", "a]", "a.[0]", "a{b}"] {
            assert!(Path::parse(broken).is_err(), "{broken}");
        }
    }

    #[test]
    fn paths_create_what_is_missing() {
        let set = |before: &str, path: &str| {
            let mut all = tag(before);
            (Path::parse(path).unwrap().set(&mut all, &Nbt::Int(7)), all)
        };
        assert_eq!(set("{}", "a.b"), (1, tag("{a:{b:7}}")));
        assert_eq!(set("{}", "a[].b"), (1, tag("{a:[{b:7}]}")));
        assert_eq!(set("{a:[1,2]}", "a[-1]"), (1, tag("{a:[1,7]}")));
        assert_eq!(set("{a:[1,2]}", "a[5]"), (0, tag("{a:[1,2]}")));
        assert_eq!(set("{a:[{k:1}]}", "a[{k:2}].v"), (1, tag("{a:[{k:1},{k:2,v:7}]}")));
        assert_eq!(set("{a:[L;1,2]}", "a[]"), (2, tag("{a:[L;7,7]}")));
        assert_eq!(set("{a:5}", "a.b"), (0, tag("{a:5}")));
    }

    #[test]
    fn paths_take_away() {
        let remove = |before: &str, path: &str| {
            let mut all = tag(before);
            (Path::parse(path).unwrap().remove(&mut all), all)
        };
        assert_eq!(remove("{a:{b:1,c:2}}", "a.b"), (1, tag("{a:{c:2}}")));
        assert_eq!(remove("{a:[1,2,3]}", "a[-1]"), (1, tag("{a:[1,2]}")));
        assert_eq!(remove("{a:[I;1,2]}", "a[]"), (2, tag("{a:[I;]}")));
        assert_eq!(remove("{a:[{k:1},{k:2},{k:1}]}", "a[{k:1}]"), (2, tag("{a:[{k:2}]}")));
        assert_eq!(remove("{a:[{k:1},{j:2}]}", "a[].k"), (1, tag("{a:[{},{j:2}]}")));
        assert_eq!(remove("{a:{k:1}}", "a{k:2}"), (0, tag("{a:{k:1}}")));
        assert_eq!(remove("{a:1}", "{a:1}.a"), (1, tag("{}")));
    }

    #[test]
    fn places_can_be_edited() {
        let add = |before: &str, path: &str| {
            let mut all = tag(before);
            let path = Path::parse(path).unwrap();
            let each = &mut |tag: &mut Nbt, _| tag.insert(0, Nbt::Int(7)).ok_or("no list".to_owned());
            path.edit(&mut all, &Nbt::List(Vec::new()), each).map(|reached| (reached.places, reached.changed, all))
        };
        assert_eq!(add("{}", "a.b"), Ok((1, 1, tag("{a:{b:[7]}}"))));
        assert_eq!(add("{a:[[1],[]]}", "a[]"), Ok((2, 2, tag("{a:[[7,1],[7]]}"))));
        assert_eq!(add("{a:[B;1b]}", "a"), Ok((1, 1, tag("{a:[B;7b,1b]}"))));
        assert!(add("{a:5}", "a").is_err() && add("{a:[L;5L]}", "a[0]").is_err());
        let mut all = tag("{a:{x:1},b:2}");
        assert!(!all.merge(&tag("{b:2,a:{}}")) && all.merge(&tag("{a:{y:2},c:3}")));
        assert_eq!(all, tag("{a:{x:1,y:2},b:2,c:3}"));
    }

    #[test]
    fn nothing_gets_too_deep() {
        let path = Path::parse(&vec!["a"; 120].join(".")).unwrap();
        let mut all = tag("{}");
        assert_eq!((path.set(&mut all, &Nbt::Int(1)), all.is_empty()), (0, true));
    }

    #[test]
    fn written_text_reads_the_same_again() {
        let text = r#"{a:1b,"b c":[1.5d,"x\"y'z\\","q"],c:[I;1,-2],d:{e:3L,f:0.5f},g:[L;5L],h:[B;1B]}"#;
        let tag = parse(text).unwrap();
        assert_eq!(parse(&tag.to_snbt()), Ok(tag));
    }
}
