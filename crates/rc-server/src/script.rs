//! Extensions as Rhai scripts.
//!
//! During a call the script borrows the world and players completely. It therefore reads without
//! copies, and everything that needs the whole server is collected and executed immediately
//! afterwards.

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use rc_protocol::{BlockPos, Text};
use rc_world::ItemStack;
use rhai::{AST, Array, CallFnOptions, Dynamic, Engine, FuncArgs, INT, ImmutableString, Map, Module, Scope};

use crate::commands::Source;
use crate::effects::{ENDLESS, Effect};
use crate::packets;
use crate::player::{GameMode, Players};
use crate::plugins::{Plugin, PluginCommand};
use crate::server::Server;
use crate::world::{Pid, World};

type Action = Box<dyn FnOnce(&mut Server)>;

/// What a running script may touch.
struct Bridge {
    world: World,
    players: Players,
    clock: i64,
    tps: f64,
    actions: Vec<Action>,
}

type Shared<T> = Rc<RefCell<T>>;

pub struct Script {
    name: String,
    engine: Engine,
    ast: AST,
    /// Is kept between calls, available as `this` in the script.
    state: Dynamic,
    functions: HashSet<String>,
    bridge: Shared<Option<Bridge>>,
    commands: Shared<Vec<PluginCommand>>,
    store: Shared<Store>,
}

/// Persistent values of a script in `plugins/<name>.json`.
struct Store {
    path: PathBuf,
    values: serde_json::Map<String, serde_json::Value>,
    dirty: bool,
}

impl Store {
    fn open(path: PathBuf) -> Result<Self, String> {
        let values = match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::Map::new(),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        Ok(Self { path, values, dirty: false })
    }

    fn flush(&mut self) {
        if !std::mem::take(&mut self.dirty) {
            return;
        }
        let temporary = self.path.with_extension("json.tmp");
        let text = serde_json::to_string_pretty(&self.values).unwrap_or_default();
        let result = std::fs::write(&temporary, text).and_then(|()| std::fs::rename(&temporary, &self.path));
        if let Err(e) = result {
            error!("{}: {e}", self.path.display());
        }
    }
}

fn to_json(value: &Dynamic) -> serde_json::Value {
    use serde_json::Value;
    if let Ok(v) = value.as_bool() {
        Value::from(v)
    } else if let Ok(v) = value.as_int() {
        Value::from(v)
    } else if let Ok(v) = value.as_float() {
        Value::from(v)
    } else if let Some(list) = value.read_lock::<Array>() {
        Value::Array(list.iter().map(to_json).collect())
    } else if let Some(map) = value.read_lock::<Map>() {
        Value::Object(map.iter().map(|(k, v)| (k.to_string(), to_json(v))).collect())
    } else if value.is_unit() {
        Value::Null
    } else {
        Value::from(value.to_string())
    }
}

fn from_json(value: &serde_json::Value) -> Dynamic {
    use serde_json::Value;
    match value {
        Value::Null => Dynamic::UNIT,
        Value::Bool(v) => (*v).into(),
        Value::Number(n) => n.as_i64().map_or_else(|| n.as_f64().unwrap_or(0.0).into(), Dynamic::from),
        Value::String(v) => v.clone().into(),
        Value::Array(list) => list.iter().map(from_json).collect::<Array>().into(),
        Value::Object(map) => map.iter().map(|(k, v)| (k.as_str().into(), from_json(v))).collect::<Map>().into(),
    }
}

fn point(x: f64, y: f64, z: f64) -> Map {
    [("x", x), ("y", y), ("z", z)].into_iter().map(|(k, v)| (k.into(), v.into())).collect()
}

/// Integers and fractional numbers alike.
fn float(value: &Dynamic) -> f64 {
    value.as_float().or_else(|_| value.as_int().map(|v| v as f64)).unwrap_or(0.0)
}

fn block_pos(x: INT, y: INT, z: INT) -> BlockPos {
    let clamp = |v: INT| v.clamp(-30_000_000, 30_000_000) as i32;
    BlockPos::new(clamp(x), clamp(y), clamp(z))
}

impl Script {
    pub fn load(path: &Path) -> Result<Self, String> {
        let name = path.file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let bridge: Shared<Option<Bridge>> = Rc::default();
        let commands: Shared<Vec<PluginCommand>> = Rc::default();
        let store = Rc::new(RefCell::new(Store::open(path.with_extension("json"))?));
        let mut engine = Engine::new();
        // A faulty script may neither stop the game loop nor fill the memory.
        engine
            .set_max_operations(3_000_000)
            .set_max_call_levels(48)
            .set_max_expr_depths(96, 96)
            .set_max_string_size(1 << 20)
            .set_max_array_size(200_000)
            .set_max_map_size(200_000);
        {
            let output = name.clone();
            engine.on_print(move |text| info!("[{output}] {}", crate::log::clean(text)));
        }
        register(&mut engine, &bridge, &commands, &store);
        let ast = engine.compile_file(path.to_owned()).map_err(|e| e.to_string())?;
        let functions = ast.iter_functions().map(|f| f.name.to_owned()).collect();
        Ok(Self { name, engine, ast, state: Map::new().into(), functions, bridge, commands, store })
    }

    /// Lends the world and players to the script and then carries out its requests.
    fn lend<R>(&mut self, server: &mut Server, run: impl FnOnce(&mut Self) -> R) -> R {
        let empty = server.world.detached();
        let bridge = Bridge {
            world: std::mem::replace(&mut server.world, empty),
            players: std::mem::take(&mut server.players),
            clock: server.level.clock,
            tps: server.stats.tps(5),
            actions: Vec::new(),
        };
        *self.bridge.borrow_mut() = Some(bridge);
        let result = run(self);
        if let Some(bridge) = self.bridge.borrow_mut().take() {
            server.world = bridge.world;
            server.players = bridge.players;
            bridge.actions.into_iter().for_each(|action| action(server));
        }
        result
    }

    /// Calls a function if the script has it.
    fn call(&mut self, server: &mut Server, function: &str, args: impl FuncArgs) -> Option<Dynamic> {
        if !self.functions.contains(function) {
            return None;
        }
        let result = self.lend(server, |me| {
            let options = CallFnOptions::new().eval_ast(false).bind_this_ptr(&mut me.state);
            me.engine.call_fn_with_options::<Dynamic>(options, &mut Scope::new(), &me.ast, function, args)
        });
        result.map_err(|e| error!("Script {}, {function}: {e}", self.name)).ok()
    }

    /// Like [`Self::call`], only an explicit `false` forbids something.
    fn allows(&mut self, server: &mut Server, function: &str, args: impl FuncArgs) -> bool {
        self.call(server, function, args).is_none_or(|v| v.as_bool().unwrap_or(true))
    }
}

fn name_of(server: &Server, pid: Pid) -> String {
    server.players.get(pid).map_or_else(String::new, |p| p.name().to_owned())
}

impl Plugin for Script {
    fn name(&self) -> &str {
        &self.name
    }

    fn commands(&self) -> Vec<PluginCommand> {
        self.commands.borrow().clone()
    }

    fn on_enable(&mut self, server: &mut Server) {
        // Statements outside of functions run once on enabling.
        let mut scope = Scope::new();
        let result = self.lend(server, |me| me.engine.run_ast_with_scope(&mut scope, &me.ast));
        if let Err(e) = result {
            error!("Script {}: {e}", self.name);
        }
        // Afterwards functions can still reach the constants of the script under `global::NAME`.
        let mut constants = Module::new();
        for (name, _, value) in scope.iter().filter(|(_, constant, _)| *constant) {
            constants.set_var(name, value);
        }
        self.engine.register_static_module("global", constants.into());
        self.call(server, "on_enable", ());
    }

    fn on_disable(&mut self, server: &mut Server) {
        self.call(server, "on_disable", ());
        self.store.borrow_mut().flush();
    }

    fn on_tick(&mut self, server: &mut Server) {
        let tick = server.world.tick;
        self.call(server, "on_tick", (tick as INT,));
        if tick.is_multiple_of(1200) {
            self.store.borrow_mut().flush();
        }
    }

    fn on_join(&mut self, server: &mut Server, player: Pid) {
        let name = name_of(server, player);
        self.call(server, "on_join", (name,));
    }

    fn on_quit(&mut self, server: &mut Server, player: Pid) {
        let name = name_of(server, player);
        self.call(server, "on_quit", (name,));
    }

    fn on_chat(&mut self, server: &mut Server, player: Pid, message: String) -> Option<String> {
        let name = name_of(server, player);
        let Some(result) = self.call(server, "on_chat", (name, message.clone())) else { return Some(message) };
        match result.as_bool() {
            Ok(false) => None,
            _ => Some(result.into_string().unwrap_or(message)),
        }
    }

    fn on_break(&mut self, server: &mut Server, player: Pid, pos: BlockPos, state: u16) -> bool {
        let (name, block) = (name_of(server, player), server.data.block(state).short_name().to_owned());
        self.allows(server, "on_break", (name, pos.x as INT, pos.y as INT, pos.z as INT, block))
    }

    fn on_place(&mut self, server: &mut Server, player: Pid, pos: BlockPos, state: u16) -> bool {
        let (name, block) = (name_of(server, player), server.data.block(state).short_name().to_owned());
        self.allows(server, "on_place", (name, pos.x as INT, pos.y as INT, pos.z as INT, block))
    }

    fn on_interact(&mut self, server: &mut Server, player: Pid, pos: BlockPos) -> bool {
        let name = name_of(server, player);
        let block = server.data.block(server.world.block(pos)).short_name().to_owned();
        self.allows(server, "on_interact", (name, pos.x as INT, pos.y as INT, pos.z as INT, block))
    }

    fn on_attack(&mut self, server: &mut Server, attacker: Pid, victim: Pid) -> bool {
        let names = (name_of(server, attacker), name_of(server, victim));
        self.allows(server, "on_attack", names)
    }

    fn on_death(&mut self, server: &mut Server, player: Pid, killer: Option<Pid>) {
        let killer = killer.map_or(Dynamic::UNIT, |k| name_of(server, k).into());
        let name = name_of(server, player);
        self.call(server, "on_death", (name, killer));
    }

    fn on_command(&mut self, server: &mut Server, source: &mut Source, name: &str, args: &[&str]) -> bool {
        if !self.commands.borrow().iter().any(|c| c.name == name) {
            return false;
        }
        let sender = server.caller(source).map_or(Dynamic::UNIT, |pid| name_of(server, pid).into());
        let args: Array = args.iter().map(|a| Dynamic::from((*a).to_owned())).collect();
        if let Some(answer) = self.call(server, "on_command", (sender, name.to_owned(), args))
            && let Ok(answer) = answer.into_string()
        {
            server.reply(source, Text::legacy(&answer));
        }
        true
    }

    fn is_script(&self) -> bool {
        true
    }
}

/// Makes the server accessible to the script.
fn register(
    engine: &mut Engine,
    bridge: &Shared<Option<Bridge>>,
    commands: &Shared<Vec<PluginCommand>>,
    store: &Shared<Store>,
) {
    /// Function with access to the world and players
    macro_rules! direct {
        ($name:literal, |$b:ident $(, $arg:ident: $ty:ty)*| -> $out:ty $body:block) => {
            let handle = bridge.clone();
            engine.register_fn($name, move |$($arg: $ty),*| -> $out {
                match handle.borrow_mut().as_mut() {
                    Some($b) => $body,
                    None => <$out>::default(),
                }
            });
        };
    }
    /// Request that is carried out with the whole server after the call
    macro_rules! later {
        ($name:literal, |$s:ident $(, $arg:ident: $ty:ty)*| $body:block) => {
            let handle = bridge.clone();
            engine.register_fn($name, move |$($arg: $ty),*| {
                if let Some(b) = handle.borrow_mut().as_mut() {
                    b.actions.push(Box::new(move |$s: &mut Server| $body));
                }
            });
        };
    }

    direct!("players", |b| -> Array { b.players.iter().map(|(_, p)| p.name().to_owned().into()).collect() });
    direct!("online", |b| -> INT { b.players.len() as INT });
    direct!("time", |b| -> INT { b.clock });
    direct!("tps", |b| -> f64 { b.tps });
    direct!("position", |b, player: &str| -> Map {
        b.players.by_name(player).map_or_else(Map::new, |pid| {
            let [x, y, z] = b.players[pid].pos;
            point(x, y, z)
        })
    });
    direct!("health", |b, player: &str| -> f64 {
        b.players.by_name(player).map_or(0.0, |pid| f64::from(b.players[pid].health))
    });
    direct!("gamemode", |b, player: &str| -> String {
        b.players.by_name(player).map_or_else(String::new, |pid| b.players[pid].mode.name().to_owned())
    });
    direct!("is_op", |b, player: &str| -> bool {
        b.players.by_name(player).is_some_and(|pid| b.players[pid].level >= 2)
    });
    direct!("held_item", |b, player: &str| -> String {
        b.players.by_name(player).map_or_else(String::new, |pid| {
            let item = b.players[pid].hand(false);
            if item.is_empty() { String::new() } else { b.world.data.item(item.id).short_name().to_owned() }
        })
    });
    direct!("block", |b, x: INT, y: INT, z: INT| -> String {
        let state = b.world.get(block_pos(x, y, z));
        state.map_or_else(String::new, |s| rc_data::short(&b.world.data.describe(s)).to_owned())
    });
    direct!("set_block", |b, x: INT, y: INT, z: INT, block: &str| -> bool {
        b.world.data.parse_state(block).is_some_and(|state| b.world.place(block_pos(x, y, z), state).is_some())
    });
    direct!("surface", |b, x: INT, z: INT| -> INT {
        let pos = block_pos(x, 0, z);
        b.world.surface(pos.x, pos.z).map_or(-1000, INT::from)
    });
    direct!("tell", |b, player: &str, message: &str| -> bool {
        b.players.by_name(player).is_some_and(|pid| {
            b.players[pid].message(Text::legacy(message));
            true
        })
    });
    direct!("action_bar", |b, player: &str, message: &str| -> bool {
        b.players.by_name(player).is_some_and(|pid| {
            b.players[pid].out.send(packets::system_chat(&Text::legacy(message), true));
            true
        })
    });
    direct!("title", |b, player: &str, title: &str, subtitle: &str| -> bool {
        b.players.by_name(player).is_some_and(|pid| {
            let parts = packets::title(&Text::legacy(title), &Text::legacy(subtitle), [10, 70, 20]);
            parts.into_iter().for_each(|part| b.players[pid].out.send(part));
            true
        })
    });

    later!("broadcast", |server, message: ImmutableString| {
        // Messages to everyone are also in the log.
        server.announce(&Text::legacy(&message));
    });
    later!("give", |server, player: ImmutableString, item: ImmutableString, count: INT| {
        if let (Some(pid), Some(id)) = (server.players.by_name(&player), server.data.item_id(&item)) {
            let mut stack = ItemStack::new(id, count.clamp(0, 99) as i32);
            stack.count = stack.count.min(stack.max_stack());
            server.players[pid].collect(&mut stack);
            server.beside(pid, |server| server.throw(pid, stack));
        }
    });
    later!("teleport", |server, player: ImmutableString, x: Dynamic, y: Dynamic, z: Dynamic| {
        if let Some(pid) = server.players.by_name(&player) {
            let pos = [float(&x), float(&y), float(&z)];
            if pos.iter().all(|v| v.is_finite() && v.abs() < 3.0e7) {
                let (yaw, pitch) = (server.players[pid].yaw, server.players[pid].pitch);
                server.beside(pid, |server| {
                    server.wake(pid);
                    server.teleport(pid, pos, yaw, pitch);
                });
            }
        }
    });
    later!("kick", |server, player: ImmutableString, reason: ImmutableString| {
        if let Some(pid) = server.players.by_name(&player) {
            server.kick(pid, &Text::legacy(&reason));
        }
    });
    later!("heal", |server, player: ImmutableString| {
        if let Some(pid) = server.players.by_name(&player).filter(|pid| server.is_alive(*pid)) {
            let player = &mut server.players[pid];
            (player.health, player.food, player.saturation, player.fire) = (player.max_health(), 20, 5.0, 0);
        }
    });
    later!("damage", |server, player: ImmutableString, amount: Dynamic| {
        if let Some(pid) = server.players.by_name(&player) {
            server.beside(pid, |server| _ = server.hurt(pid, "generic", float(&amount) as f32, None));
        }
    });
    later!("effect", |server, player: ImmutableString, name: ImmutableString, seconds: INT, level: INT| {
        if let (Some(pid), Some(id)) = (server.players.by_name(&player), server.data.effect_id(&name)) {
            let ticks = if seconds < 0 { ENDLESS } else { seconds.clamp(1, 1_000_000) as i32 * 20 };
            let effect = Effect::new((id, ticks, (level - 1).clamp(0, 255) as u8));
            server.beside(pid, |server| server.add_effect(pid, effect, 1.0, None));
        }
    });
    later!("clear_effects", |server, player: ImmutableString| {
        if let Some(pid) = server.players.by_name(&player) {
            server.beside(pid, |server| _ = server.clear_effects(pid));
        }
    });
    later!("set_gamemode", |server, player: ImmutableString, mode: ImmutableString| {
        if let (Some(pid), Some(mode)) = (server.players.by_name(&player), GameMode::parse(&mode)) {
            server.beside(pid, |server| server.set_mode(pid, mode));
        }
    });
    later!("play_sound", |server, player: ImmutableString, sound: ImmutableString| {
        if let (Some(pid), Some(id)) = (
            server.players.by_name(&player),
            server.data.registry_id("minecraft:sound_event", &format!("minecraft:{}", rc_data::short(&sound))),
        ) {
            let packet = packets::sound(id, packets::sound::PLAYERS, server.players[pid].pos, 1.0, 1.0, 0);
            server.players[pid].out.send(packet);
        }
    });
    later!("run", |server, command: ImmutableString| {
        server.execute(&mut Source::Plugin, &command);
    });

    let list = commands.clone();
    engine.register_fn("command", move |name: &str, about: &str, level: INT| {
        let command = PluginCommand {
            name: name.trim_start_matches('/').to_ascii_lowercase(),
            about: about.to_owned(),
            level: level.clamp(0, 4) as u8,
        };
        let mut list = list.borrow_mut();
        list.retain(|c| c.name != command.name);
        list.push(command);
    });
    let values = store.clone();
    engine.register_fn("load", move |key: &str| values.borrow().values.get(key).map_or(Dynamic::UNIT, from_json));
    let values = store.clone();
    engine.register_fn("save", move |key: &str, value: Dynamic| {
        let mut store = values.borrow_mut();
        if value.is_unit() {
            store.values.remove(key);
        } else {
            store.values.insert(key.to_owned(), to_json(&value));
        }
        store.dirty = true;
    });
    engine.register_fn("random", |limit: INT| -> INT {
        if limit <= 0 { 0 } else { rand::random_range(0..limit) }
    });
}
