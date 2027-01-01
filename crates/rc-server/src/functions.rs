//! `/function`, `/return` and `/stopwatch`, and the storage that commands keep their data in.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rc_protocol::snbt::{self, Path};
use rc_protocol::{Compound, Nbt};

use crate::commands::{Args, Source, number};
use crate::content::full;
use crate::packs::{Function, Packs};
use crate::pool::Priority;
use crate::server::Server;

/// Functions may call each other until this much of the stack is in use. On Windows, a main thread usually has 1 MiB.
const MAX_STACK: usize = if cfg!(windows) { 640 << 10 } else { 1 << 20 };
/// Elsewhere it has 8 MiB, while other threads have 2 MiB.
const MAIN_STACK: usize = if cfg!(windows) { MAX_STACK } else { 5 << 20 };
/// Functions are allowed to do this much, no matter who runs them.
pub const LEVEL: u8 = 2;

/// What a function has returned
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    /// It ended without `/return`.
    Nothing,
    Value(i32),
    Failure,
}

/// A function that is to run, for whom and with which values
type Job = (Arc<Function>, Source, Option<Arc<Compound>>);

/// State of the commands that are currently running
#[derive(Default)]
pub struct Flow {
    /// Functions that are running inside each other. They answer nobody.
    pub depth: u32,
    /// Commands that are running inside each other
    pub nested: u32,
    /// How many more commands may run before everything stops
    pub budget: i64,
    /// Ends the function that is running.
    pub returned: Option<Answer>,
    /// The last command had no result at all, not even a failure.
    pub void: bool,
    /// The next command is the last one of a function, so that another function may take its place.
    pub last: bool,
    /// Of the next `/execute` only the first branch counts.
    pub single: bool,
    /// Takes the place of the function that is about to end. This way, endless chains need no stack.
    next: Option<Job>,
    /// Where the stack was when the server started, and how much of it may be used
    floor: usize,
    most: usize,
}

/// Roughly where the stack ends at the moment
#[inline(never)]
fn stack() -> usize {
    let here = 0_u8;
    std::ptr::from_ref(std::hint::black_box(&here)).addr()
}

impl Flow {
    pub fn new() -> Self {
        let main = std::thread::current().name() == Some("main");
        Self { floor: stack(), most: if main { MAIN_STACK } else { MAX_STACK }, ..Self::default() }
    }

    /// Begins a command, unless too many have already run.
    pub fn enter(&mut self, most: u32) -> Result<(), String> {
        if self.nested == 0 {
            self.budget = i64::from(most);
        }
        if self.budget <= 0 {
            return Err("Too many commands at once".into());
        }
        if self.too_deep() {
            return Err("The commands are nested too deeply".into());
        }
        self.budget -= 1;
        self.nested += 1;
        Ok(())
    }

    pub fn leave(&mut self) {
        self.nested -= 1;
    }

    fn too_deep(&self) -> bool {
        self.floor.abs_diff(stack()) > self.most
    }
}

// ---- Storage -------------------------------------------------------------------------------

/// Data that commands keep under names
#[derive(Default)]
pub struct Stash {
    all: BTreeMap<String, Compound>,
    /// Namespaces that changed since they were saved
    changed: BTreeSet<String>,
}

impl Stash {
    pub fn new(all: Vec<(String, Compound)>) -> Self {
        Self { all: all.into_iter().collect(), changed: BTreeSet::new() }
    }

    pub fn get(&self, name: &str) -> Option<&Compound> {
        self.all.get(name)
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.all.keys().map(String::as_str)
    }

    pub fn change(&mut self, name: &str, path: &Path, value: &Nbt) {
        _ = self.edit(name, |tag| Ok(path.set(tag, value)));
    }

    /// Changes the contents in place. `each` says how much it has changed.
    pub fn edit<T>(&mut self, name: &str, each: impl FnOnce(&mut Compound) -> Result<T, String>) -> Result<T, String>
    where
        T: PartialEq + Default,
    {
        // Nearly always it exists already, then nothing has to be allocated.
        let mut fresh = Compound::new();
        let result = each(self.all.get_mut(name).unwrap_or(&mut fresh));
        if !fresh.is_empty() {
            self.all.insert(name.to_owned(), fresh);
        }
        // Even what fails may have changed something before.
        if !matches!(&result, Ok(count) if *count == T::default())
            && let Some((space, _)) = name.split_once(':')
            && !self.changed.contains(space)
        {
            self.changed.insert(space.to_owned());
        }
        result
    }

    /// Content of every namespace that has to be saved
    pub fn take_changes(&mut self) -> Vec<(String, Compound)> {
        let content = |space: &String| {
            let own = |(name, tag): (&String, &Compound)| {
                let (_, name) = name.split_once(':').filter(|(own, _)| own == space)?;
                Some((name.to_owned(), Nbt::Compound(tag.clone())))
            };
            Compound(self.all.iter().filter_map(own).collect())
        };
        let out = self.changed.iter().map(|space| (space.clone(), content(space))).collect();
        self.changed.clear();
        out
    }
}

// ---- Stopwatches ----------------------------------------------------------------------------

/// Clocks that measure real time
#[derive(Default)]
pub struct Watches {
    /// When each started, and what it had already measured by then
    all: BTreeMap<String, (Instant, Duration)>,
    changed: bool,
}

impl Watches {
    pub fn load(tag: &Compound) -> Self {
        let now = Instant::now();
        let read = |(name, time): &(String, Nbt)| {
            let time = Duration::from_millis(time.as_i64().unwrap_or(0).max(0) as u64);
            (full(name), (now, time))
        };
        Self { all: tag.0.iter().map(read).collect(), changed: false }
    }

    pub fn save(&self) -> Compound {
        let millis = |(from, before): &(Instant, Duration)| Nbt::Long((from.elapsed() + *before).as_millis() as i64);
        Compound(self.all.iter().map(|(name, watch)| (name.clone(), millis(watch))).collect())
    }

    /// Does anything have to be saved? Running ones move on all the time.
    pub fn is_due(&mut self) -> bool {
        std::mem::take(&mut self.changed) || !self.all.is_empty()
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.all.keys().map(String::as_str)
    }

    /// Seconds since the start
    pub fn seconds(&self, name: &str) -> Result<f64, String> {
        let name = full(name);
        let found = self.all.get(&name).map(|(from, before)| (from.elapsed() + *before).as_secs_f64());
        found.ok_or_else(|| format!("The stopwatch {name} does not exist"))
    }
}

// ---- Functions ------------------------------------------------------------------------------

/// A value as it is filled into a command: text without quotation marks, numbers without their type
fn plain(value: &Nbt) -> String {
    match value {
        Nbt::String(text) => text.clone(),
        Nbt::Byte(v) => v.to_string(),
        Nbt::Short(v) => v.to_string(),
        Nbt::Int(v) => v.to_string(),
        Nbt::Long(v) => v.to_string(),
        Nbt::Float(v) => v.to_string(),
        Nbt::Double(v) => v.to_string(),
        other => other.to_snbt(),
    }
}

/// Fills the gaps in a command.
fn fill_in(line: &str, values: &Compound) -> Result<String, String> {
    let (mut out, mut rest) = (String::with_capacity(line.len()), line);
    while let Some((before, after)) = rest.split_once("$(") {
        let (name, after) = after.split_once(')').ok_or("A gap in the function is not closed")?;
        let value = values.get(name).ok_or_else(|| format!("The value `{name}` is missing for the function"))?;
        out.push_str(before);
        out.push_str(&plain(value));
        rest = after;
    }
    out.push_str(rest);
    Ok(out)
}

impl Server {
    /// Runs a function from beginning to end or until something returns.
    fn call(
        &mut self,
        function: &Arc<Function>,
        source: &Source,
        values: Option<&Arc<Compound>>,
    ) -> Result<Answer, String> {
        if self.flow.too_deep() {
            return Err("The functions are nested too deeply".into());
        }
        let source = Source::Scene(Box::new(self.scene(source)));
        let outer = (self.flow.returned.take(), self.flow.next.take());
        self.flow.depth += 1;
        let answer = self.run_lines((function.clone(), source, values.cloned()));
        // What comes in its place no longer changes the answer.
        while let Some(job) = self.flow.next.take() {
            _ = self.run_lines(job);
        }
        self.flow.depth -= 1;
        ((self.flow.returned, self.flow.next), self.flow.void) = (outer, false);
        answer
    }

    fn run_lines(&mut self, (function, mut source, values): Job) -> Result<Answer, String> {
        // Gaps are filled before anything happens.
        let filled: Option<Vec<Cow<'_, str>>> = if function.is_open() {
            let values = values.ok_or_else(|| format!("The function {} needs values", function.name))?;
            let fill = |(line, open): (_, bool)| {
                if open { fill_in(line, &values).map(Cow::Owned) } else { Ok(Cow::Borrowed(line)) }
            };
            Some(function.commands().map(fill).collect::<Result<_, _>>()?)
        } else {
            None
        };
        let count = function.commands().count();
        for (index, (line, _)) in function.commands().enumerate() {
            if self.flow.budget <= 0 {
                break;
            }
            let line = filled.as_ref().map_or(line, |filled| &*filled[index]);
            self.flow.last = index + 1 == count;
            // What fails does not keep the rest from running.
            _ = self.dispatch(&mut source, line);
            if let Some(answer) = self.flow.returned.take() {
                return Ok(answer);
            }
        }
        self.flow.last = false;
        Ok(Answer::Nothing)
    }

    /// Does a function return something other than 0? With a tag, the first one that returns anything decides.
    pub fn function_says(&mut self, functions: &[Arc<Function>], source: &Source) -> Result<bool, String> {
        if let Some(open) = functions.iter().find(|function| function.is_open()) {
            return Err(format!("The function {} needs values", open.name));
        }
        for function in functions {
            match self.call(function, source, None)? {
                Answer::Nothing => {}
                Answer::Value(value) => return Ok(value != 0),
                Answer::Failure => return Ok(false),
            }
        }
        Ok(false)
    }

    /// `/function <name> [<values> | with <block|entity|storage> <source> [<path>]]`
    pub fn run_function(&mut self, from: &Source, args: &Args<'_>, last: bool) -> Result<u32, String> {
        let name =
            args.get(0).ok_or("Usage: /function <name> [<values> | with <block|entity|storage> <source> [path]]")?;
        let values = match args.get(1) {
            None => None,
            Some("with") => Some(self.values_from(from, args)?),
            Some(_) => match snbt::parse(args.rest(1))? {
                Nbt::Compound(values) => Some(values),
                _ => return Err("The values have to be in braces".into()),
            },
        };
        let functions = self.packs.functions(name)?;
        if functions.is_empty() {
            return Err(format!("{name} does not contain any functions"));
        }
        let values = values.map(Arc::new);
        if let (true, [function]) = (last, &functions[..]) {
            self.flow.next = Some((function.clone(), Source::Scene(Box::new(self.scene(from))), values));
            self.flow.void = true;
            return Ok(1);
        }
        let (mut sum, mut any) = (0_i32, false);
        for function in &functions {
            match self.call(function, from, values.as_ref())? {
                Answer::Nothing => {}
                Answer::Value(value) => {
                    any = true;
                    sum = sum.wrapping_add(value);
                    self.reply(from, format!("The function {} returned {value}", function.name));
                }
                Answer::Failure => {
                    any = true;
                    self.reply(from, format!("The function {} failed", function.name));
                    if functions.len() == 1 {
                        return Ok(0);
                    }
                }
            }
        }
        if !any {
            let text = match &functions[..] {
                [one] => format!("Ran the function {}", one.name),
                all => format!("Ran {} functions", all.len()),
            };
            self.reply(from, text);
        }
        (self.outcome, self.flow.void) = (sum, !any);
        Ok(1)
    }

    fn values_from(&mut self, from: &Source, args: &Args<'_>) -> Result<Compound, String> {
        let usage = "Usage: /function <name> with <block|entity|storage> <source> [path]";
        let (place, next) = self.data_place(from, args.words.get(2..).unwrap_or_default(), usage)?;
        let Some(path) = args.get(2 + next) else { return self.data_at(&place, None).map(Cow::into_owned) };
        match &self.data_under(&place, path)?[..] {
            [Nbt::Compound(values)] => Ok(values.clone()),
            [] => Err(format!("There is nothing under {path}")),
            [_] => Err(format!("The values under {path} are not in braces")),
            _ => Err(format!("There are several values under {path}")),
        }
    }

    /// `/return <value> | fail | run <command>`
    pub fn run_return(&mut self, from: &mut Source, args: &Args<'_>) -> Result<u32, String> {
        let answer = match args.get(0) {
            Some("fail") => Answer::Failure,
            Some("run") if args.get(1).is_some() => {
                // Chains of these would only need stack.
                let mut line = args.rest(1);
                while let Some(rest) = line.strip_prefix("return run ") {
                    line = rest.trim_start();
                }
                self.flow.single = true;
                let result = self.dispatch(from, line);
                let void = std::mem::take(&mut self.flow.void);
                if self.flow.returned.is_some() {
                    return result;
                }
                match result {
                    Ok(1..) if !void => Answer::Value(self.outcome),
                    _ => Answer::Failure,
                }
            }
            Some(value) => Answer::Value(number(value)?),
            None => return Err("Usage: /return <value> | fail | run <command>".into()),
        };
        // Outside of a function there is nothing to end.
        if self.flow.depth > 0 {
            self.flow.returned = Some(answer);
        }
        match answer {
            Answer::Value(value) => {
                self.outcome = value;
                Ok(1)
            }
            _ => Ok(0),
        }
    }

    pub fn cmd_stopwatch(&mut self, from: &mut Source, args: &Args<'_>) -> Result<(), String> {
        let usage = "Usage: /stopwatch <create|query|restart|remove> <name> [scale]";
        let name = full(args.get(1).ok_or(usage)?);
        let missing = || format!("The stopwatch {name} does not exist");
        let text = match args.get(0) {
            Some("create") => {
                if self.watches.all.contains_key(&name) {
                    return Err(format!("The stopwatch {name} already exists"));
                }
                if name.chars().any(|c| !(c.is_ascii_lowercase() || c.is_ascii_digit() || "_-./:".contains(c))) {
                    return Err(format!("`{name}` is not a valid name"));
                }
                self.watches.all.insert(name.clone(), (Instant::now(), Duration::ZERO));
                format!("Started the stopwatch {name}")
            }
            Some("query") => {
                let scale = args.get(2).map_or(Ok(1.0), number::<f64>)?;
                let seconds = self.watches.seconds(&name)?;
                self.outcome = (seconds * scale) as i32;
                self.reply(from, format!("The stopwatch {name} shows {seconds:.3} seconds"));
                return Ok(());
            }
            Some("restart") => {
                *self.watches.all.get_mut(&name).ok_or_else(missing)? = (Instant::now(), Duration::ZERO);
                format!("Restarted the stopwatch {name}")
            }
            Some("remove") => {
                self.watches.all.remove(&name).ok_or_else(missing)?;
                format!("Removed the stopwatch {name}")
            }
            _ => return Err(usage.into()),
        };
        self.watches.changed = true;
        self.reply(from, text);
        Ok(())
    }

    // ---- Files ------------------------------------------------------------------------------

    /// Loads the data packs again.
    pub fn load_packs(&mut self) {
        let (enabled, disabled) = self.level.packs();
        self.packs = Packs::load(self.storage.root(), &enabled, &disabled);
    }

    /// Saves what commands have stored, if anything of it changed.
    pub fn save_stash(&mut self) {
        let changes = self.stash.take_changes();
        let watches = self.watches.is_due().then(|| self.watches.save());
        let bars = self.bars.save();
        if changes.is_empty() && watches.is_none() && bars.is_none() {
            return;
        }
        let (storage, data) = (self.storage.clone(), self.data);
        self.world.pool.spawn(Priority::Low, move || {
            let save = || {
                for (space, contents) in changes {
                    storage.save_stash(data, &space, contents)?;
                }
                watches.map_or(Ok(()), |watches| storage.save_watches(data, watches))?;
                bars.map_or(Ok(()), |bars| storage.save_bars(data, bars))
            };
            if let Err(e) = save() {
                crate::error!("Data of the commands not saved: {e}");
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gaps_are_filled() {
        let Ok(Nbt::Compound(values)) = snbt::parse("{a:1b,b:\"x y\",c:0.5d,d:{e:1}}") else { panic!() };
        assert_eq!(fill_in("say $(a) $(b)$(c) $(d)", &values).as_deref(), Ok("say 1 x y0.5 {e:1}"));
        assert!(fill_in("$(z)", &values).is_err() && fill_in("$(a", &values).is_err());
    }

    #[test]
    fn storage_is_saved_by_namespace() {
        let mut stash = Stash::default();
        stash.change("a:x", &Path::parse("n.m").unwrap(), &Nbt::Int(1));
        stash.change("b:y", &Path::parse("n").unwrap(), &Nbt::Int(2));
        let changes = stash.take_changes();
        assert_eq!(changes.iter().map(|(space, _)| &**space).collect::<Vec<_>>(), ["a", "b"]);
        assert_eq!(changes[0].1.compound("x").and_then(|x| x.compound("n")?.int("m")), Some(1));
        assert!(stash.take_changes().is_empty());
    }

    #[test]
    fn stopwatches_go_on_after_a_restart() {
        let watches = Watches::load(&Compound::new().with("minecraft:a", 5000_i64));
        let seconds = watches.seconds("a").unwrap();
        assert!((5.0..6.0).contains(&seconds) && watches.seconds("b").is_err());
        assert!(watches.save().int("minecraft:a").unwrap() >= 5000);
    }
}
