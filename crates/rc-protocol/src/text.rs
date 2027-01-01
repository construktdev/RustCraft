//! Formatted text for chat, titles, windows and console.

use serde_json::{Map, Value, json};

use crate::nbt::{Compound, Nbt};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Color {
    Black,
    DarkBlue,
    DarkGreen,
    DarkAqua,
    DarkRed,
    DarkPurple,
    Gold,
    Gray,
    DarkGray,
    Blue,
    Green,
    Aqua,
    Red,
    LightPurple,
    Yellow,
    White,
    Rgb(u32),
}

const NAMED: [(Color, &str, char, u8); 16] = [
    (Color::Black, "black", '0', 30),
    (Color::DarkBlue, "dark_blue", '1', 34),
    (Color::DarkGreen, "dark_green", '2', 32),
    (Color::DarkAqua, "dark_aqua", '3', 36),
    (Color::DarkRed, "dark_red", '4', 31),
    (Color::DarkPurple, "dark_purple", '5', 35),
    (Color::Gold, "gold", '6', 33),
    (Color::Gray, "gray", '7', 37),
    (Color::DarkGray, "dark_gray", '8', 90),
    (Color::Blue, "blue", '9', 94),
    (Color::Green, "green", 'a', 92),
    (Color::Aqua, "aqua", 'b', 96),
    (Color::Red, "red", 'c', 91),
    (Color::LightPurple, "light_purple", 'd', 95),
    (Color::Yellow, "yellow", 'e', 93),
    (Color::White, "white", 'f', 97),
];

impl Color {
    fn name(self) -> String {
        match self {
            Self::Rgb(rgb) => format!("#{rgb:06X}"),
            named => NAMED.iter().find(|n| n.0 == named).map_or("white", |n| n.1).to_owned(),
        }
    }

    fn from_code(code: char) -> Option<Self> {
        NAMED.iter().find(|n| n.2 == code.to_ascii_lowercase()).map(|n| n.0)
    }

    fn ansi(self) -> String {
        match self {
            Self::Rgb(rgb) => format!("\x1b[38;2;{};{};{}m", rgb >> 16 & 0xFF, rgb >> 8 & 0xFF, rgb & 0xFF),
            named => format!("\x1b[{}m", NAMED.iter().find(|n| n.0 == named).map_or(97, |n| n.3)),
        }
    }
}

/// Text component. Children inherit the formatting of their parent.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Text {
    pub text: String,
    /// Translation key. The client inserts the text in its own language.
    pub translate: Option<(String, Vec<Text>)>,
    pub color: Option<Color>,
    pub bold: Option<bool>,
    pub italic: Option<bool>,
    pub underlined: Option<bool>,
    pub strikethrough: Option<bool>,
    pub obfuscated: Option<bool>,
    pub hover: Option<Box<Text>>,
    /// Command that is written to the input line when clicked.
    pub suggest: Option<String>,
    pub extra: Vec<Text>,
    /// Finished component that is sent instead of everything else. `text` holds what it says.
    raw: Option<Box<Nbt>>,
}

impl From<&str> for Text {
    fn from(text: &str) -> Self {
        Self { text: text.to_owned(), ..Self::default() }
    }
}

impl From<String> for Text {
    fn from(text: String) -> Self {
        Self { text, ..Self::default() }
    }
}

impl Text {
    pub fn new(text: impl Into<String>) -> Self {
        Self::from(text.into())
    }

    /// Takes over a component in its network form, for example one that was written in a command.
    pub fn raw(tag: Nbt) -> Self {
        fn read(tag: &Nbt, out: &mut String) {
            match tag {
                Nbt::String(text) => out.push_str(text),
                Nbt::List(parts) => parts.iter().for_each(|part| read(part, out)),
                Nbt::Compound(tag) => {
                    out.push_str(tag.string("text").or_else(|| tag.string("translate")).unwrap_or_default());
                    tag.list("extra").unwrap_or_default().iter().for_each(|part| read(part, out));
                }
                _ => {}
            }
        }
        let mut text = String::new();
        read(&tag, &mut text);
        Self { text, raw: Some(Box::new(tag)), ..Self::default() }
    }

    pub fn translate(key: &str, args: Vec<Self>) -> Self {
        Self { translate: Some((key.to_owned(), args)), ..Self::default() }
    }

    pub fn color(mut self, color: Color) -> Self {
        self.color = Some(color);
        self
    }

    pub fn bold(mut self) -> Self {
        self.bold = Some(true);
        self
    }

    pub fn italic(mut self, on: bool) -> Self {
        self.italic = Some(on);
        self
    }

    pub fn hover(mut self, hover: impl Into<Self>) -> Self {
        self.hover = Some(Box::new(hover.into()));
        self
    }

    pub fn suggest(mut self, command: impl Into<String>) -> Self {
        self.suggest = Some(command.into());
        self
    }

    pub fn push(mut self, child: impl Into<Self>) -> Self {
        self.extra.push(child.into());
        self
    }

    /// Reads `&` and `§` codes as well as `&#RRGGBB`. A color code resets styles.
    pub fn legacy(input: &str) -> Self {
        let mut root = Self::default();
        let mut current = Self::default();
        let mut chars = input.char_indices().peekable();
        while let Some((i, c)) = chars.next() {
            if c != '&' && c != '§' {
                current.text.push(c);
                continue;
            }
            let rest = &input[i + c.len_utf8()..];
            if let Some(hex) = rest.strip_prefix('#').and_then(|h| h.get(..6))
                && let Ok(rgb) = u32::from_str_radix(hex, 16)
            {
                root.flush(&mut current, Self::default().color(Color::Rgb(rgb)));
                for _ in 0..7 {
                    chars.next();
                }
                continue;
            }
            let Some(code) = rest.chars().next() else {
                current.text.push(c);
                continue;
            };
            let mut style = Self { text: String::new(), extra: Vec::new(), ..current.clone() };
            match code.to_ascii_lowercase() {
                'k' => style.obfuscated = Some(true),
                'l' => style.bold = Some(true),
                'm' => style.strikethrough = Some(true),
                'n' => style.underlined = Some(true),
                'o' => style.italic = Some(true),
                'r' => style = Self::default(),
                other => match Color::from_code(other) {
                    Some(color) => style = Self::default().color(color),
                    None => {
                        current.text.push(c);
                        continue;
                    }
                },
            }
            chars.next();
            root.flush(&mut current, style);
        }
        root.flush(&mut current, Self::default());
        if root.extra.len() == 1 { root.extra.remove(0) } else { root }
    }

    fn flush(&mut self, current: &mut Self, next: Self) {
        let done = std::mem::replace(current, next);
        if !done.text.is_empty() {
            self.extra.push(done);
        }
    }

    /// Plain text without formatting.
    pub fn plain(&self) -> String {
        let mut out = String::new();
        self.walk(&mut |part| match &part.translate {
            Some((key, args)) => {
                out.push_str(key);
                for arg in args {
                    out.push(' ');
                    out.push_str(&arg.plain());
                }
            }
            None => out.push_str(&part.text),
        });
        out
    }

    fn walk(&self, visit: &mut impl FnMut(&Self)) {
        visit(self);
        self.extra.iter().for_each(|child| child.walk(visit));
    }

    /// Representation with ANSI colors for the terminal.
    pub fn ansi(&self) -> String {
        let mut out = String::new();
        self.write_ansi("", &mut out);
        out
    }

    fn write_ansi(&self, inherited: &str, out: &mut String) {
        let mut style = inherited.to_owned();
        if let Some(color) = self.color {
            style.push_str(&color.ansi());
        }
        for (set, code) in [(self.bold, "\x1b[1m"), (self.italic, "\x1b[3m"), (self.underlined, "\x1b[4m")] {
            if set == Some(true) {
                style.push_str(code);
            }
        }
        let own = Self { extra: Vec::new(), ..self.clone() }.plain();
        if !own.is_empty() {
            out.push_str(&style);
            out.push_str(&own);
            if !style.is_empty() {
                out.push_str("\x1b[0m");
            }
        }
        self.extra.iter().for_each(|child| child.write_ansi(&style, out));
    }

    /// Unformatted text without children fits into a simple string tag.
    fn is_plain(&self) -> bool {
        *self == Self::new(self.text.clone())
    }

    pub fn to_nbt(&self) -> Nbt {
        if let Some(raw) = &self.raw {
            return (**raw).clone();
        }
        if self.is_plain() {
            return Nbt::String(self.text.clone());
        }
        let mut c = Compound::new();
        match &self.translate {
            Some((key, args)) => {
                c.put("translate", key.as_str());
                if !args.is_empty() {
                    c.put("with", args.iter().map(|a| Nbt::Compound(a.to_compound())).collect::<Vec<_>>());
                }
            }
            None => {
                c.put("text", self.text.as_str());
            }
        }
        if let Some(color) = self.color {
            c.put("color", color.name());
        }
        for (key, value) in self.flags() {
            if let Some(value) = value {
                c.put(key, value);
            }
        }
        if let Some(hover) = &self.hover {
            c.put("hover_event", Compound::new().with("action", "show_text").with("value", hover.to_nbt()));
        }
        if let Some(command) = &self.suggest {
            c.put("click_event", Compound::new().with("action", "suggest_command").with("command", command.as_str()));
        }
        if !self.extra.is_empty() {
            c.put("extra", self.extra.iter().map(|e| Nbt::Compound(e.to_compound())).collect::<Vec<_>>());
        }
        Nbt::Compound(c)
    }

    /// Always a compound, so that lists have uniform elements.
    fn to_compound(&self) -> Compound {
        match self.to_nbt() {
            Nbt::Compound(c) => c,
            Nbt::List(parts) => Compound::new().with("text", "").with("extra", parts),
            _ => Compound::new().with("text", self.text.as_str()),
        }
    }

    fn flags(&self) -> [(&'static str, Option<bool>); 5] {
        [
            ("bold", self.bold),
            ("italic", self.italic),
            ("underlined", self.underlined),
            ("strikethrough", self.strikethrough),
            ("obfuscated", self.obfuscated),
        ]
    }

    pub fn to_json(&self) -> Value {
        let mut m = Map::new();
        match &self.translate {
            Some((key, args)) => {
                m.insert("translate".into(), json!(key));
                m.insert("with".into(), args.iter().map(Self::to_json).collect());
            }
            None => {
                m.insert("text".into(), json!(self.text));
            }
        }
        if let Some(color) = self.color {
            m.insert("color".into(), json!(color.name()));
        }
        for (key, value) in self.flags() {
            if let Some(value) = value {
                m.insert(key.into(), json!(value));
            }
        }
        if !self.extra.is_empty() {
            m.insert("extra".into(), self.extra.iter().map(Self::to_json).collect());
        }
        Value::Object(m)
    }

    /// Appends the component in network form.
    pub fn write(&self, out: &mut Vec<u8>) {
        self.to_nbt().write_network(out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_codes_become_components() {
        let text = Text::legacy("&aHello &lWorld&r! &#ff8800Orange & more");
        assert_eq!(text.plain(), "Hello World! Orange & more");
        assert_eq!(text.extra[0].color, Some(Color::Green));
        assert_eq!((text.extra[1].bold, text.extra[1].color), (Some(true), Some(Color::Green)));
        assert_eq!((text.extra[2].bold, text.extra[2].color), (None, None));
        assert_eq!(text.extra[3].color, Some(Color::Rgb(0xFF8800)));
    }

    #[test]
    fn legacy_handles_edges_without_panicking() {
        assert_eq!(Text::legacy("").plain(), "");
        assert_eq!(Text::legacy("&").plain(), "&");
        assert_eq!(Text::legacy("&z §").plain(), "&z §");
        assert_eq!(Text::legacy("&#12ä45").plain(), "&#12ä45");
        assert_eq!(Text::legacy("ü&cö").plain(), "üö");
    }

    #[test]
    fn plain_text_is_a_string_tag() {
        assert_eq!(Text::from("Hi").to_nbt(), Nbt::from("Hi"));
        assert!(matches!(Text::from("Hi").color(Color::Red).to_nbt(), Nbt::Compound(_)));
        let mixed = Text::from("a").push("b").push(Text::from("c").bold());
        let Nbt::Compound(c) = mixed.to_nbt() else { panic!("Compound expected") };
        assert!(c.list("extra").unwrap().iter().all(|e| matches!(e, Nbt::Compound(_))));
    }
}
