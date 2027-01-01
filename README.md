# RustCraft

<img src="https://cdn.construkter.de/rustcraft-dirt.png">

A standalone, Minecraft-compatible server written in Rust, in the spirit of Paper: fast, configurable, and with the
administration features you know from there. Players connect with the unmodified game, **Java Edition 26.3**
(protocol 777).

RustCraft is written from scratch based on the publicly documented network protocol. It contains no code and no game
files from Mojang or PaperMC and is not affiliated with either.

> **Up front:** The focus is on building, survival and player versus player in the Overworld, the Nether
> and the End, including redstone. Bukkit or Paper plugins (`.jar`) do not run here.
> Everything else is listed under [Limitations](#limitations).

## Quick start

You need Rust, an installation of Minecraft 26.3 (started once from the launcher) and a JDK, version 25 or later.
How to install them is described under [Building on macOS](#building-on-macos),
[Linux](#building-on-linux) and [Windows](#building-on-windows-without-visual-studio).

Finished programs for all three systems are attached to the
[releases](https://github.com/construktdev/RustCraft/releases). With them you do not need Rust: replace
`cargo run --release --` with `./rustcraft` (Windows: `.\rustcraft.exe`) in the commands below. See [Prebuilt programs](#prebuilt-programs).

```powershell
cargo run --release -- --dir run
```

On the first start, the server reads identifiers, recipes, loot tables, block properties, world generation settings and
structure templates from your own game installation and stores them in `data/26.3.rcdata`. This takes a little over a
minute and happens only once, and again by itself when an update of RustCraft needs new data. The file is derived from
the game and is meant for you only, so do not redistribute it (`.gitignore` excludes it). `rustcraft setup` does only
this step, without starting the server.

The server creates its settings and the world in the `run` folder and is then reachable at `localhost`. If the Windows
firewall prompts you, your answer decides whether other devices on the network can join too. Type commands into the
console without a slash, for example `op YourName`. `stop` shuts the server down cleanly.

After building, the finished program is at `target/release/rustcraft` (Windows: `rustcraft.exe`) and also runs without
Rust and Java. It only needs the data file, either in a `data` folder next to it or via `--data FILE`.

If you open the server to others, the
[Minecraft usage guidelines](https://www.minecraft.net/en-us/usage-guidelines) apply to you.

## Features

| Area | Scope |
|---|---|
| **World** | Vanilla seeds: the same seed gives the same Overworld as in the game, including biomes, caves, ores, plants and structures such as villages, mineshafts, strongholds, ocean monuments and woodland mansions; the Nether and the End with its outer islands, chorus, gateways, end cities and ships; flat worlds; sky and block light; storage in the game's region format |
| **Mobs** | Animals, monsters, fish and villagers with natural spawning by biome, light and structure, pathfinding, combat, drops, breeding and shearing; taming, riding, pack animals, leashes and name tags; working villagers with trading, reputation, breeding and curing; patrols, raids and wandering traders; wither, elder guardian and evoker; the fight with the ender dragon with crystals, exit, gateways, egg and revival; endermen, endermites and shulkers; monsters that charge with spears, on foot or mounted |
| **Maps** | Drawing while held, with players, banners and item frames as markers; enlarging, locking and copying in the cartography table or crafting grid; explorer maps from chests and cartographers that lead to the real structure; `/locate` |
| **Redstone** | Wire, torches with burnout, repeaters with locking, comparators, observers, pistons with slime and honey, quasi-connectivity and short pulses, dispensers with their special behaviors, droppers, hoppers, crafters, note blocks, jukeboxes, lamps, copper bulbs, targets, daylight detectors, tripwires, pressure plates, trapped chests, lightning rods, sculk sensors, shelves, all rails and the hopper and TNT minecarts; command blocks (impulse, repeating, chain, conditional) and their minecart |
| **Vehicles and decoration** | Minecarts on rails, also with chest, furnace, hopper or TNT, boats and rafts, also with a chest or on a leash, armor stands, item frames and paintings; flower pots; sponges that soak up water; carts and stands also appear in generated structures |
| **Survival** | Mining with tools and enchantments, loot tables, hunger, healing, fall damage, drowning, fire, lava, beds, death and respawning, experience |
| **Crafting** | 1185 crafting recipes and all with rules of their own, such as dyeing, repairing, fireworks, tipped arrows and copying banners or books; crafting table, furnace, blast furnace, smoker, composter, chests, double chests, ender chests, barrels, shulker boxes that keep their contents and name as an item; campfires that roast food and calm bees |
| **Workstations** | Stonecutter, smithing table with armor trims, loom, anvil, grindstone, enchanting table with bookshelves, brewing stand, beacon, lectern with books, cauldron; each one gives a villager its profession |
| **Combat** | Attack cooldown, critical hits and sweep attacks, armor, shields, enchantments, bows, crossbows, tridents with all their enchantments, maces with smash attacks, spears with jab, charge and lunge, snowballs, ender pearls, wind charges, splash and lingering potions, totem of undying, TNT |
| **Flying and fishing** | Elytra with firework rockets, colorful fireworks, fishing rods with the catch of the game including treasure in open water |
| **Effects** | Status effects from food, potions, arrows and `/effect`, including their modifiers |
| **Nature** | Flowing water and lava, falling blocks, plant growth, bone meal, grass spread, leaf decay, aging copper, bubble columns, time of day, weather, thunderstorms with lightning that seeks out rods, sets fires, transforms creatures and sometimes leaves a skeleton horse whose horsemen wait for players; fire that spreads and burns blocks away; bees that collect nectar, pollinate plants, make honey and defend their hive |
| **Administration** | 54 commands with suggestions as you type, operators, whitelist, bans by name and address, RCON, protected spawn area |
| **Protection** | Movement checks (speed, flying, through walls), reach checks, anti-xray, packet, connection and chat limits |
| **Network** | Encrypted login with a Microsoft account, compression, Velocity forwarding |

## Why it is fast

- **One tick, many helpers.** The game logic runs in its own thread at 20 ticks per second. Background threads handle
  generating, lighting, encoding and saving chunks, and the tick never waits for them.
- **Encode once, send to everyone.** Anything several players see is packed and compressed exactly once. All recipients
  share the same memory.
- **Chunks in wire format.** Blocks are laid out in memory the way the protocol transmits them. Finished chunk packets
  are kept and only rebuilt after a change.
- **Copy only when needed.** For saving, the background threads receive a snapshot without the world being paused or
  duplicated.
- **Memory goes back.** Buffers, generator caches and maps nobody looks at are freed after a while. Chunks the
  generator has begun but not finished wait in packed form. Without players, a freshly started server settles at about
  55 MiB.
- **Metered chunks.** Each client receives as many chunks as it reports it can process.

### Measurements

A tick may take at most 50 ms for the game to run at 20 TPS. In all cases it was a steady 20 TPS:

| Test clients | Mobs and other entities | Average tick | 95% below | Maximum | Memory |
|---|---:|---:|---:|---:|---:|
| 300 milling about in a small area | 601 | 4.15 ms | 5.16 ms | 12.80 ms | 205 MiB |
| 100 flying into new terrain | 1030 | 10.50 ms | 12.70 ms | 15.93 ms | 342 MiB |

View distance was 10. In the second case, the median join took 0.6 seconds until the full view was in place.

Measured on a Ryzen 5 7500F with 32 GB running Windows 11. Server and test clients ran on the same machine, with no real
network involved. I have not measured a comparison with Paper. It would also be skewed, because Paper computes the full
behavior of mobs and much more that is missing here. Memory is the highest value of three samples; short
peaks were up to 40 MiB higher.

To measure it yourself, with a test server on the same machine using `online-mode=false`, `gamemode=creative` and
`max-players=300`:

```powershell
cargo run --release -p rc-bot -- --bots 300 --mode crowd
```

`--mode explore` makes the bots fly in all directions, `--mode build` makes them build, and `--help` shows the rest.

## Configuration

Both files are created on first start with all defaults. Existing `server.properties` files from other servers work, and
unknown entries are left untouched.

**`server.properties`** contains the usual: `server-ip`, `server-port`, `motd`, `max-players`, `online-mode`,
`white-list`, `level-name`, `level-seed`, `level-type` (`normal` or `flat`), `generator-settings` (layers and biome of
the flat world, such as `bedrock,2*dirt,grass_block;plains`), `generate-structures`, `allow-nether`, `allow-end`, `gamemode`, `difficulty`, `hardcore`, `pvp`,
`spawn-protection`, `view-distance`, `simulation-distance`, `player-idle-timeout`, `enable-command-block`, `enable-rcon` and more. World settings
such as `level-seed`, `generate-structures`, `difficulty` and `hardcore` only apply when the world is created; after that, what is stored in the
world counts.

Without `server-ip`, the server accepts players on all of the machine's addresses, over IPv4 and IPv6. Separate multiple
addresses with commas. A `server-icon.png` of 64 by 64 pixels in the server folder appears in the server list.

**Command blocks** are off by default. Turn them on with `enable-command-block=true` and restart. They run with
permission level 2, so they cannot use `op`, `ban` or `stop`. Only operators in creative mode can place, edit and remove
them. The game rule `command_blocks_work` pauses them while the server is running, and `command_block_output` decides
whether operators see their answers in chat.

**`rustcraft.toml`** contains everything beyond that:

| Section | Main entries |
|---|---|
| `[performance]` | `worker-threads`, `network-threads` (0 = automatic), `max-chunks-per-tick`, `autosave-seconds`, `pregenerate-spawn-radius` |
| `[anti-xray]` | `enabled`, `hidden-blocks`: the client sees ores without an exposed side as stone |
| `[network]` | `compression-level`, `max-packets-per-second`, `connection-throttle-ms` (interval between two logins), `max-connections-per-ip` |
| `[proxy]` | `velocity`, `velocity-secret` |
| `[chat]` | `format`, join and quit messages, player list header and footer, `boss-bar` (bar showing RAM in MB and TPS, empty = off), message limits |
| `[game]` | `item-despawn-seconds`, `max-entity-items-per-chunk` |

`/reload` applies `[chat]`, `[game]`, lists and scripts while the server is running; everything else takes effect after a
restart.

**Behind Velocity:** set `velocity = true` and enter the contents of the proxy's `forwarding.secret` file as
`velocity-secret` (with `player-info-forwarding-mode = "modern"` on the proxy). The server then only accepts connections
with a valid signature.

**RCON** transmits the password and commands unencrypted; that is how the protocol works. Do not expose the port to the
internet.

## Commands

`/help` lists everything you are allowed to use.

- **Everyone:** `help`, `list`, `tps`, `version`, `plugins`, `spawn`, `me`, `msg`, `teammsg`, `trigger`
- **Level 2:** `gamemode`, `tp`, `give`, `clear`, `enchant`, `effect`, `xp`, `kill`, `summon`, `execute`, `function`, `return`,
  `stopwatch`, `data`, `bossbar`, `scoreboard`, `team`, `tag`, `event`, `say`, `title`, `time`,
  `weather`, `difficulty`, `gamerule`, `seed`, `setblock`, `fill`, `setworldspawn`, `spawnpoint`, `mspt`
- **Level 3:** `kick`, `ban`, `ban-ip`, `pardon`, `pardon-ip`, `banlist`, `whitelist`, `op`, `deop`, `reload`
- **Level 4:** `save-all`, `stop`

`/event raid|patrol|trader|trap|stop [player] [level]` sends raiders, a patrol, a wandering trader or the skeleton horse of
a thunderstorm right away. The game rules `raids`, `spawn_patrols` and `spawn_wandering_traders` turn off the visits that
come on their own.

The game rule `fire_spread_radius_around_player` says how close to a player fire spreads and burns blocks away: 128 blocks
by default, 0 stops it, -1 lifts the limit.

Players can be chosen by name or with `@a`, `@p`, `@r`, `@s`, for `kill`, `tp` and `execute` also entities with `@e` and
`@n`. Selectors take
`distance`, `x`, `y`, `z`, `dx`, `dy`, `dz`, `limit`, `sort`, `type`, `name`, `tag`, `team`, `scores`, `nbt`, `predicate`,
`gamemode`, `level`, `x_rotation` and `y_rotation`: `/kill @e[type=zombie,distance=..10]`. Positions may be relative with
`~` or follow the view direction with `^`.

`/execute` works as in the game: as others (`as`, `on`, `summon`), elsewhere (`at`, `in`, `positioned`, `align`, `facing`,
`rotated`, `anchored`) or only under a condition (`if`, `unless` with `biome`, `block`, `blocks`, `data`, `dimension`,
`entity`, `function`, `items`, `loaded`, `predicate`, `score`, `slots`, `stopwatch`):
`/execute as @a at @s if block ~ ~-1 ~ gold_block run effect give @s speed`. The rights remain those of whoever gave the
command. `store` saves results in scores, in the data of blocks and entities, in the storage of commands or in a bar
of `/bossbar`.

`/data` shows and changes the data of blocks and entities and the storage of commands: `get`, `merge`, `remove` and `modify`
with `append`, `insert`, `merge`, `prepend` and `set`. New values come from a `value`, `from` other data, from part of a
`string` or from a number to `compute`: `/data modify storage my:data list append from entity @s Pos[1]`. The data of
players can only be read.

`/bossbar` shows bars at the top of the screen, with a name, color, style, value and maximum of their own. They survive a
restart, and players get theirs back when they join again.

`/scoreboard` keeps scores for players, entities and made-up names and displays them in the sidebar, in the player list or
below names, also separately for each team color. All criteria of the game can be chosen, including statistics such as
`minecraft.mined:minecraft.stone`, as well as its number formats. `/team` manages teams with colors, prefixes and their
rules for friendly fire, name tags and death messages.

**Data packs** in `world/datapacks`, as folders or ZIP files, may contain functions, tags of functions and predicates.
`/reload` loads them again. `/function <name>` runs a function, also with values for its `$(…)`, and `/return` ends it. The
game rule `max_command_sequence_length` limits how many commands may run at once. The rest of a data pack, such as recipes or loot
tables, is ignored.

Potions are available with `/give @s splash_potion[potion_contents=strong_healing]`.

## Extensions

### Scripts

Place files with the `.rhai` extension in the server's `plugins` folder; `/reload` reloads them while the server is
running. The [Rhai](https://rhai.rs/book/) language resembles JavaScript and Rust. Scripts are sandboxed: they have no
access to files or the network, and the server aborts infinite loops.

```rust
command("healme", "Heals you", 0);

fn on_command(sender, name, args) {
    if sender == () { return "This only works in the game."; }   // the console
    heal(sender);
    effect(sender, "regeneration", 10, 2);
    "&aAll better."
}

fn on_break(player, x, y, z, block) {
    if block == "diamond_ore" { broadcast(`&b${player} found diamonds!`); }
    true   // false forbids breaking the block
}
```

| | |
|---|---|
| **Events** | `on_enable()`, `on_disable()`, `on_tick(tick)`, `on_join(name)`, `on_quit(name)`, `on_chat(name, text)`, `on_break`/`on_place`/`on_interact(name, x, y, z, block)`, `on_attack(attacker, victim)`, `on_death(name, killer)`, `on_command(sender, name, args)` |
| **Queries** | `players()` (list), `online()` (count), `time()`, `tps()`, `position(name)`, `health(name)`, `gamemode(name)`, `is_op(name)`, `held_item(name)`, `block(x, y, z)`, `surface(x, z)` |
| **Actions** | `tell`, `action_bar`, `title`, `broadcast`, `give`, `teleport`, `kick`, `heal`, `damage`, `effect`, `clear_effects`, `set_gamemode`, `play_sound`, `set_block`, `run` (console command) |
| **Storage** | `save(key, value)`, `load(key)` permanently in `plugins/<name>.json`, `this` until the next reload |

Examples to copy are in [`examples/plugins`](examples/plugins): a greeting with a visit counter, `/sethome` and `/home`,
and a protected area. Functions access a file's constants as `global::NAME`.

### Rust

For more speed and full access, include `rc-server` as a library and pass your own extensions at startup.
[`native_plugin.rs`](crates/rc-server/examples/native_plugin.rs) turns slime blocks into jump pads and keeps a
leaderboard:

```powershell
cargo run --release --example native_plugin -- --dir run
```

## Existing worlds

RustCraft reads and writes the 26.3 world format, and the game can open RustCraft worlds. Place the world folder in the
server folder and enter its name as `level-name`. **Work with a copy of the world.**

- The server adopts the seed, game rules, time, weather, difficulty and spawn point. Anything it does not recognize, such
  as the recipe book, is written back unchanged.
- The Nether and the End of the world are continued as well. With `allow-nether=false` or `allow-end=false` they stay
  untouched and portals lead nowhere.
- The game keeps mobs in separate files. RustCraft neither loads nor touches them, so existing animals and
  villagers do not appear.
- New chunks continue the terrain of worlds generated with 26.3 seamlessly. Next to chunks from other versions, or from
  RustCraft versions before vanilla seeds were supported, a visible border remains.
- Worlds from before 26.1 have a different layout. Open them once with Minecraft 26.3, which converts them. Until then
  RustCraft rejects them, as it does worlds from newer versions.

## Project structure

| Folder | Contents |
|---|---|
| `crates/rc-protocol` | Packets, NBT, text components, compression, encryption |
| `crates/rc-data` | Game data and its extraction (`setup`) |
| `crates/rc-world` | Chunks, palettes, light, generator, storage format, anti-xray |
| `crates/rc-server` | Game logic, networking, commands, extensions |
| `crates/rc-bot` | Test client and load test |
| `tools/java` | Extraction of block properties, verification against the real client's classes |

```powershell
cargo test --workspace
```

The end-to-end tests start real servers on free ports and play on them with test clients. They are skipped if the data
file is missing. To optionally check whether Mojang's login services respond, run
`cargo test -p rc-server --lib -- --ignored`.

Two verification programs use the classes of the installed game: `tools/java/ClientCheck.java` logs in as a client, so
that every packet passes through the real decoders. `tools/java/WorldCheck.java` creates worlds the way the game does and
reads RustCraft's worlds back with the game's own loader.

## Building on macOS

1. Install Apple's command line tools, which contain the linker:

   ```bash
   xcode-select --install
   ```

2. Install Rust 1.90 or later and a JDK, for example with [Homebrew](https://brew.sh):

   ```bash
   brew install rust
   brew install --cask temurin@25
   ```

   Rust from [rustup.rs](https://rustup.rs) works just as well.

3. Build the server, then start it:

   ```bash
   cargo build --release
   ./target/release/rustcraft --dir run
   ```

The first start looks for the game in `~/Library/Application Support/minecraft` and for the JDK in `JAVA_HOME`, `PATH`,
`/Library/Java/JavaVirtualMachines` and `~/Library/Java/JavaVirtualMachines`. For other locations, use
`--minecraft-dir FOLDER` and `--java FILE`.

## Building on Linux

1. Install a C compiler, `pkg-config`, the OpenSSL development files and a JDK:

   ```bash
   # Debian, Ubuntu
   sudo apt install build-essential pkg-config libssl-dev openjdk-25-jdk
   # Fedora
   sudo dnf install gcc pkgconf-pkg-config openssl-devel java-25-openjdk-devel
   # Arch
   sudo pacman -S --needed base-devel openssl jdk-openjdk
   ```

   If your distribution does not have JDK 25 yet, get it from [Adoptium](https://adoptium.net).

2. Install Rust 1.90 or later. The packages of many distributions are older, so [rustup](https://rustup.rs) is the
   safe choice:

   ```bash
   curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
   ```

3. Open a new terminal and build the server, then start it:

   ```bash
   cargo build --release
   ./target/release/rustcraft --dir run
   ```

The first start looks for the game in `~/.minecraft` and for the JDK in `JAVA_HOME`, `PATH` and `/usr/lib/jvm`. For other
locations, use `--minecraft-dir FOLDER` and `--java FILE`.

On a machine without the game, such as a rented server, the official server JAR from Mojang is enough. It is only
needed on the first start:

```bash
./target/release/rustcraft --dir run --server-jar server.jar
```

## Building on Windows without Visual Studio

This project is set up for the `x86_64-pc-windows-gnu` toolchain, which does not need Visual Studio. With it, Rust calls
a helper program named `dlltool` that would normally come from MinGW. Here a small custom replacement does the job, and
`.cargo/config.toml` points to it with an absolute path. After moving the project folder, adjust the path there and
rebuild it:

```powershell
rustc --edition 2024 -O tools/dlltool/main.rs -o .cargo/dlltool.exe
```

Neither is needed with the MSVC toolchain, on Linux or on macOS.

## Prebuilt programs

GitHub Actions tests and builds every push to `master` and every pull request
([`build.yml`](.github/workflows/build.yml)):

| File | System |
|---|---|
| `rustcraft-windows-x86_64.zip` | Windows, 64-bit |
| `rustcraft-macos-aarch64.tar.gz` | macOS, Apple silicon |
| `rustcraft-macos-x86_64.tar.gz` | macOS, Intel |
| `rustcraft-linux-x86_64.tar.gz` | Linux, 64-bit |
| `rustcraft-linux-aarch64.tar.gz` | Linux, 64-bit ARM |

The Linux programs need glibc 2.35 and OpenSSL 3 or later, as in Ubuntu 22.04 and Debian 12. The macOS programs are not
notarized by Apple. If macOS blocks a download, allow it with `xattr -d com.apple.quarantine rustcraft`.

The game data is not included because it must not be redistributed. The server creates it on each user's first start.
For the same reason, the tests that need this data are skipped on GitHub, so run `cargo test --workspace` locally before
a release.

**Publishing a release:** set the new `version` in `Cargo.toml`, build once so that `Cargo.lock` follows, commit both and
push a matching tag. The release with all files and their checksums is then created automatically. Tags with a hyphen,
such as `v0.2.0-beta.1`, become pre-releases.

```bash
git tag v0.1.0
git push origin v0.1.0
```

## Limitations

- **Mobs are close to the game, but not identical.** Parrots do not sit on shoulders, llamas do not form caravans,
  and mobs do not suffer from effects such as levitation or wither.
- **Chest contents** come from the game's loot tables and are fixed by the seed, but individual rolls differ from the
  game.
- **Redstone gaps:** sculk shriekers do not summon a warden, and big dripleaves do not tilt.
- **Commands:** `/data` can only change what this server knows about a block or an entity. For everything else, such as
  `NoAI`, it says that nothing has changed. Blocks and items cannot be given with data (`{…}`). The functions in `#minecraft:load` and `#minecraft:tick` do not run on their own.
  Functions that call themselves anywhere but in their last command can do so a few hundred times at most.
- **Predicates:** structures, statistics, recipes, advancements, input and the block a player looks at are not supported. A
  predicate that asks for them is not loaded, and the log says so.
- **Scoreboards:** a few statistics never count, for example those for cauldrons, note blocks, jukeboxes, enchanting, raids
  and targets.
- **End gaps:** chorus plants at chunk borders can differ from the game, where they depend on the order in which chunks are
  generated. In worlds from the game, the exit on the main island
  tells whether the dragon has been defeated.
- **Nether and End:** they stand still while no player is in them. Entity selectors such as `@e`, and the world functions of
  scripts and plugins, only reach the dimension they run in. Piglins do not open doors.
- **Workstations:** the enchanting table follows the rules of the game but rolls its own offers. Rain and dripstone do
  not fill cauldrons.
- **Bees and fire:** trees that grow from saplings bring no bee nests, potted eyeblossoms do not open or close, and lava
  does not set its surroundings on fire.
- **Simplified:** experience goes directly to players instead of through orbs, and advancements and statistics are not
  tracked.
- **Chat without signatures.** On joining, the game points out that messages cannot be verified.
- **Encryption:** the connection uses AES-128-CFB8 because the client supports nothing else.
