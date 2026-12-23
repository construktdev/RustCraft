//! Protokollierung auf Konsole und in `logs/latest.log`.

use std::fmt;
use std::fs::{self, File};
use std::io::{self, BufWriter, IsTerminal, Write};
use std::path::Path;
use std::sync::OnceLock;

use parking_lot::Mutex;

#[derive(Clone, Copy, PartialEq)]
pub enum Level {
    Info,
    Warn,
    Error,
}

struct Sink {
    file: Mutex<Option<BufWriter<File>>>,
    colors: bool,
}

static SINK: OnceLock<Sink> = OnceLock::new();

/// Legt das Protokoll an und verschiebt das vorherige unter einen Zeitstempel.
pub fn init(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let latest = dir.join("latest.log");
    if let Ok(meta) = fs::metadata(&latest)
        && meta.len() > 0
    {
        let stamp = chrono::DateTime::<chrono::Local>::from(meta.modified()?).format("%Y-%m-%d_%H-%M-%S");
        fs::rename(&latest, dir.join(format!("{stamp}.log")))?;
    }
    let file = BufWriter::new(File::create(latest)?);
    SINK.get_or_init(|| Sink { file: Mutex::new(Some(file)), colors: io::stdout().is_terminal() });
    Ok(())
}

pub fn write(level: Level, message: fmt::Arguments<'_>) {
    let time = chrono::Local::now().format("%H:%M:%S");
    let (name, color) = match level {
        Level::Info => ("INFO", ""),
        Level::Warn => ("WARN", "\x1b[33m"),
        Level::Error => ("ERROR", "\x1b[31m"),
    };
    let sink = SINK.get();
    let text = message.to_string();
    let mut out = io::stdout().lock();
    // Eine geschlossene Konsole darf den Server nicht anhalten.
    let _ = if sink.is_some_and(|s| s.colors) {
        writeln!(out, "{color}[{time} {name}]: {text}\x1b[0m")
    } else {
        writeln!(out, "[{time} {name}]: {}", strip_ansi(&text))
    };
    drop(out);
    if let Some(file) = sink.and_then(|s| {
        s.file.lock().as_mut().map(|f| {
            let result = writeln!(f, "[{time} {name}]: {}", strip_ansi(&text));
            result.and_then(|()| f.flush())
        })
    }) && let Err(e) = file
    {
        eprintln!("Protokolldatei nicht beschreibbar: {e}");
    }
}

/// Entfernt Farbcodes. Steuerzeichen aus fremden Texten werden dabei ebenfalls
/// getilgt, damit niemand Zeilen faelschen oder die Konsole umstellen kann.
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else if !c.is_control() || c == '\n' || c == '\t' {
            out.push(c);
        }
    }
    out
}

/// Macht einen Text von aussen gefahrlos protokollierbar.
pub fn clean(text: &str) -> String {
    text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect()
}

#[macro_export]
macro_rules! info {
    ($($arg:tt)*) => { $crate::log::write($crate::log::Level::Info, format_args!($($arg)*)) };
}

#[macro_export]
macro_rules! warning {
    ($($arg:tt)*) => { $crate::log::write($crate::log::Level::Warn, format_args!($($arg)*)) };
}

#[macro_export]
macro_rules! error {
    ($($arg:tt)*) => { $crate::log::write($crate::log::Level::Error, format_args!($($arg)*)) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn foreign_text_cannot_forge_lines() {
        assert_eq!(clean("a\n[12:00:00 INFO]: b"), "a [12:00:00 INFO]: b");
        assert_eq!(strip_ansi("\x1b[31mrot\x1b[0m\x07"), "rot");
    }
}
