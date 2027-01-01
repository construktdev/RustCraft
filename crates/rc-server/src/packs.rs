//! Data packs: the functions and predicates in the `datapacks` folder of a world.

use std::io;
use std::path::Path;
use std::sync::Arc;

use rc_protocol::{Compound, Nbt};
use rc_world::archive::Archive;
use rustc_hash::FxHashMap;
use serde_json::Value;

use crate::content::full;
use crate::predicates::Predicate;

/// Folders inside a pack are searched this deep.
const MAX_DEPTH: usize = 16;

/// A command of a function
#[derive(Clone, Copy, Debug)]
struct Line {
    start: u32,
    end: u32,
    /// Has gaps such as `$(name)` that are filled in on each call
    open: bool,
}

#[derive(Debug)]
pub struct Function {
    pub name: Box<str>,
    /// All commands in a row, without comments
    text: Box<str>,
    lines: Box<[Line]>,
}

impl Function {
    fn parse(name: &str, text: &str) -> Self {
        let (mut out, mut lines) = (String::with_capacity(text.len()), Vec::new());
        let mut rest = text.lines();
        while let Some(line) = rest.next() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (open, mut line) = line.strip_prefix('$').map_or((false, line), |line| (true, line));
            let start = out.len() as u32;
            // A backslash at the end continues in the next line.
            while let Some(part) = line.strip_suffix('\\') {
                out.push_str(part);
                line = rest.next().unwrap_or_default().trim();
            }
            out.push_str(line);
            lines.push(Line { start, end: out.len() as u32, open });
        }
        Self { name: name.into(), text: out.into(), lines: lines.into() }
    }

    pub fn commands(&self) -> impl Iterator<Item = (&str, bool)> {
        self.lines.iter().map(|line| (&self.text[line.start as usize..line.end as usize], line.open))
    }

    /// Does it need values to be filled in?
    pub fn is_open(&self) -> bool {
        self.lines.iter().any(|line| line.open)
    }
}

/// Turns JSON into a tag. Numbers are whole if they are written that way.
pub fn from_json(value: Value) -> Nbt {
    match value {
        Value::Null => Nbt::String(String::new()),
        Value::Bool(value) => Nbt::Byte(value.into()),
        Value::Number(value) => match value.as_i64() {
            Some(value) => i32::try_from(value).map_or(Nbt::Long(value), Nbt::Int),
            None => Nbt::Double(value.as_f64().unwrap_or(0.0)),
        },
        Value::String(value) => Nbt::String(value),
        Value::Array(all) => Nbt::List(all.into_iter().map(from_json).collect()),
        Value::Object(all) => {
            Nbt::Compound(Compound(all.into_iter().map(|(key, value)| (key, from_json(value))).collect()))
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Part {
    Function,
    Tag,
    Predicate,
}

/// What the file in a pack is, and the name it gives
fn sort(path: &str) -> Option<(Part, String)> {
    let (space, rest) = path.strip_prefix("data/")?.split_once('/')?;
    let (part, name) = if let Some(name) = rest.strip_prefix("function/") {
        (Part::Function, name.strip_suffix(".mcfunction")?)
    } else if let Some(name) = rest.strip_prefix("tags/function/") {
        (Part::Tag, name.strip_suffix(".json")?)
    } else {
        (Part::Predicate, rest.strip_prefix("predicate/")?.strip_suffix(".json")?)
    };
    Some((part, format!("{space}:{name}")))
}

/// Entries of a tag and whether they may be missing
type Draft = Vec<(String, bool)>;

/// Everything that is loaded. Without packs this takes up no memory.
#[derive(Default)]
pub struct Packs {
    functions: FxHashMap<Box<str>, Arc<Function>>,
    tags: FxHashMap<Box<str>, Vec<Arc<Function>>>,
    predicates: FxHashMap<Box<str>, Arc<Predicate>>,
}

impl Packs {
    /// Loads all packs of a world that are not switched off. Later ones replace what earlier ones contain.
    pub fn load(world: &Path, enabled: &[String], disabled: &[String]) -> Self {
        let mut out = Self::default();
        let Ok(folder) = std::fs::read_dir(world.join("datapacks")) else { return out };
        let mut names: Vec<String> = folder.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        let key = |name: &String| format!("file/{name}");
        names.retain(|name| !disabled.contains(&key(name)));
        // New ones come after those that are already known.
        names.sort_by_cached_key(|name| {
            let place = enabled.iter().position(|known| *known == key(name));
            (place.unwrap_or(usize::MAX), name.clone())
        });
        let (mut drafts, mut count) = (FxHashMap::default(), 0);
        for name in &names {
            match out.add(&world.join("datapacks").join(name), &mut drafts) {
                Ok(true) => count += 1,
                Ok(false) => {}
                Err(e) => warning!("Data pack {name}: {e}"),
            }
        }
        for name in drafts.keys() {
            let mut functions = Vec::new();
            if let Err(e) = out.resolve(name, &drafts, &mut functions, 0) {
                warning!("Function tag {name}: {e}");
                continue;
            }
            out.tags.insert(name.as_str().into(), functions);
        }
        if count > 0 {
            info!("{count} data packs with {} functions and {} predicates", out.functions.len(), out.predicates.len());
        }
        out
    }

    /// `false` if this is not a data pack.
    fn add(&mut self, path: &Path, drafts: &mut FxHashMap<String, Draft>) -> io::Result<bool> {
        if path.is_dir() {
            if !path.join("pack.mcmeta").is_file() {
                return Ok(false);
            }
            let spaces = match std::fs::read_dir(path.join("data")) {
                Ok(spaces) => spaces,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(true),
                Err(e) => return Err(e),
            };
            for space in spaces {
                let space = space?;
                for part in ["function", "tags/function", "predicate"] {
                    let inner = format!("data/{}/{part}", space.file_name().to_string_lossy());
                    self.walk(&path.join(&inner), &inner, drafts, 0)?;
                }
            }
            return Ok(true);
        }
        if path.extension().is_none_or(|end| end != "zip") {
            return Ok(false);
        }
        let mut archive = Archive::open(path)?;
        if !(0..archive.len()).any(|index| archive.name(index) == "pack.mcmeta") {
            return Ok(false);
        }
        for index in 0..archive.len() {
            if let Some((part, name)) = sort(archive.name(index)) {
                let content = archive.read(index)?;
                self.take(part, name, &content, drafts);
            }
        }
        Ok(true)
    }

    fn walk(&mut self, dir: &Path, inner: &str, drafts: &mut FxHashMap<String, Draft>, depth: usize) -> io::Result<()> {
        let files = match std::fs::read_dir(dir) {
            Ok(files) if depth < MAX_DEPTH => files,
            _ => return Ok(()),
        };
        for file in files {
            let file = file?;
            let path = format!("{inner}/{}", file.file_name().to_string_lossy());
            if file.path().is_dir() {
                self.walk(&file.path(), &path, drafts, depth + 1)?;
            } else if let Some((part, name)) = sort(&path) {
                self.take(part, name, &std::fs::read(file.path())?, drafts);
            }
        }
        Ok(())
    }

    fn take(&mut self, part: Part, name: String, content: &[u8], drafts: &mut FxHashMap<String, Draft>) {
        let text = String::from_utf8_lossy(content);
        let text = text.trim_start_matches('\u{feff}');
        let result = match part {
            Part::Function => {
                let function = Arc::new(Function::parse(&name, text));
                self.functions.insert(name.as_str().into(), function);
                Ok(())
            }
            Part::Predicate => serde_json::from_str(text).map_err(|e| e.to_string()).and_then(|json| {
                let predicate = Predicate::read(&from_json(json))?;
                self.predicates.insert(name.as_str().into(), Arc::new(predicate));
                Ok(())
            }),
            Part::Tag => serde_json::from_str::<Value>(text).map_err(|e| e.to_string()).and_then(|json| {
                let values = json.get("values").and_then(Value::as_array).ok_or("`values` is missing")?;
                let draft = drafts.entry(name.clone()).or_default();
                if json.get("replace").and_then(Value::as_bool) == Some(true) {
                    draft.clear();
                }
                for value in values {
                    let id = value.as_str().or_else(|| value.get("id")?.as_str()).ok_or("A name is missing")?;
                    draft.push((id.to_owned(), value.get("required").and_then(Value::as_bool).unwrap_or(true)));
                }
                Ok(())
            }),
        };
        if let Err(e) = result {
            warning!("{part:?} {name}: {e}");
        }
    }

    fn resolve(
        &self,
        name: &str,
        drafts: &FxHashMap<String, Draft>,
        out: &mut Vec<Arc<Function>>,
        depth: usize,
    ) -> Result<(), String> {
        if depth > MAX_DEPTH {
            return Err("it contains itself".into());
        }
        let draft = drafts.get(name).ok_or_else(|| format!("#{name} does not exist"))?;
        for (entry, required) in draft {
            let result = match entry.strip_prefix('#') {
                Some(tag) => self.resolve(&full(tag), drafts, out, depth + 1),
                None => match self.functions.get(&*full(entry)) {
                    Some(function) => {
                        // Everything runs only once.
                        if !out.iter().any(|known| Arc::ptr_eq(known, function)) {
                            out.push(function.clone());
                        }
                        Ok(())
                    }
                    None => Err(format!("{entry} does not exist")),
                },
            };
            if *required {
                result?;
            }
        }
        Ok(())
    }

    pub fn predicate(&self, name: &str) -> Option<Arc<Predicate>> {
        self.predicates.get(name).cloned()
    }

    /// Functions for a name or a `#tag`
    pub fn functions(&self, name: &str) -> Result<Vec<Arc<Function>>, String> {
        let found = match name.strip_prefix('#') {
            Some(tag) => self.tags.get(&*full(tag)).cloned(),
            None => self.functions.get(&*full(name)).map(|function| vec![function.clone()]),
        };
        found.ok_or_else(|| format!("Unknown function: {name}"))
    }

    /// Names of all functions and their tags
    pub fn function_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.functions.keys().map(|name| name.to_string()).collect();
        names.extend(self.tags.keys().map(|name| format!("#{name}")));
        names.sort_unstable();
        names
    }

    pub fn predicate_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.predicates.keys().map(|name| name.to_string()).collect();
        names.sort_unstable();
        names
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn functions_leave_out_comments_and_join_lines() {
        let function = Function::parse("a:b", "# note\n\n  say one \\\n   two\n$say $(x)\r\nkill");
        let all: Vec<_> = function.commands().collect();
        assert_eq!(all, [("say one two", false), ("say $(x)", true), ("kill", false)]);
        assert!(function.is_open());
    }

    #[test]
    fn files_are_told_apart() {
        assert_eq!(sort("data/a/function/b/c.mcfunction"), Some((Part::Function, "a:b/c".into())));
        assert_eq!(sort("data/a/tags/function/load.json"), Some((Part::Tag, "a:load".into())));
        assert_eq!(sort("data/a/predicate/x.json"), Some((Part::Predicate, "a:x".into())));
        assert!(sort("data/a/recipe/x.json").is_none() && sort("pack.mcmeta").is_none());
    }

    #[test]
    fn packs_are_loaded_in_their_order() {
        let world = std::env::temp_dir().join(format!("rustcraft-packs-{}", std::process::id()));
        let write = |path: &str, text: &str| {
            let path = world.join("datapacks").join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        for pack in ["one", "two", "three"] {
            write(&format!("{pack}/pack.mcmeta"), "{}");
            write(&format!("{pack}/data/a/function/f.mcfunction"), &format!("say {pack}"));
        }
        write("one/data/a/function/g.mcfunction", "say g");
        write("one/data/a/tags/function/all.json", r##"{"values":["a:f","#a:more",{"id":"a:no","required":false}]}"##);
        write("two/data/a/tags/function/more.json", r#"{"values":["a:g","a:f"]}"#);
        write("two/data/a/tags/function/broken.json", r#"{"values":["a:nothing"]}"#);
        write("loose/data/a/function/h.mcfunction", "say h");
        let packs = Packs::load(&world, &["file/two".into(), "file/one".into()], &["file/three".into()]);
        let first = |name: &str| packs.functions(name).unwrap()[0].commands().next().unwrap().0.to_owned();
        assert_eq!((first("a:f"), first("a:g")), ("say one".into(), "say g".into()));
        assert_eq!(packs.functions("#a:all").unwrap().len(), 2);
        assert!(packs.functions("#a:broken").is_err() && packs.functions("a:h").is_err());
        std::fs::remove_dir_all(&world).unwrap();
    }
}
