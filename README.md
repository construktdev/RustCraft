# RustCraft

A standalone, Minecraft-compatible server written in Rust, in the spirit of Paper: fast, configurable, and with the
administration features you know from there. Players connect with the unmodified game, **Java Edition 26.3**
(protocol 777).

RustCraft is written from scratch based on the publicly documented network protocol. It contains no code and no game
files from Mojang or PaperMC and is not affiliated with either.

> **Up front:** The focus is on building, survival and player versus player in the Overworld. There are no mobs,
> villages, redstone, Nether or End, and Bukkit or Paper plugins (`.jar`) do not run here.
> Everything else is listed under [Limitations](#limitations).

## Quick start

You need Rust, an installation of Minecraft 26.3 (started once from the launcher) and a JDK, version 25 or later.

```powershell
cargo run --release -- setup
```

This is a one-time step that reads identifiers, recipes, loot tables and block properties from your own game
installation and stores them in `data/26.3.rcdata`. It takes about 15 seconds. The file is derived from the game and is
meant for you only, so do not redistribute it (`.gitignore` excludes it).

```powershell
cargo run --release -- --dir run
```

The server creates its settings and the world in the `run` folder and is then reachable at `localhost`. If the Windows
firewall prompts you, your answer decides whether other devices on the network can join too. Type commands into the
console without a slash, for example `op YourName`. `stop` shuts the server down cleanly.

After building, the finished program is at `target/release/rustcraft.exe` and also runs without Rust and Java. It only
needs the data file, either in a `data` folder next to it or via `--data FILE`.

If you open the server to others, the
[Minecraft usage guidelines](https://www.minecraft.net/en-us/usage-guidelines) apply to you.

## Features

| Area | Scope |
|---|---|
| **World** | Custom terrain generator with biomes, caves, ores, trees and plants, as well as flat worlds; sky and block light; storage in the game's region format |
| **Survival** | Mining with tools and enchantments, loot tables, hunger, healing, fall damage, drowning, fire, lava, beds, death and respawning, experience |
| **Crafting** | 1185 crafting recipes, crafting table, furnace, blast furnace, smoker, composter, chests, double chests, ender chests, barrels, shulker boxes |
| **Combat** | Attack cooldown, critical hits and sweep attacks, armor, shields, enchantments, bows, snowballs, ender pearls, splash potions, TNT |
| **Effects** | Status effects from food, potions, arrows and `/effect`, including their modifiers |
| **Nature** | Flowing water and lava, falling blocks, plant growth, bone meal, grass spread, leaf decay, time of day, weather |
| **Administration** | 40 commands with suggestions as you type, operators, whitelist, bans by name and address, RCON, protected spawn area |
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
- **Metered chunks.** Each client receives as many chunks as it reports it can process.

### Measurements

A tick may take at most 50 ms for the game to run at 20 TPS. In all cases it was a steady 20 TPS:

| Test clients | Average tick | 95% below | Maximum | Memory |
|---|---:|---:|---:|---:|
| 50 milling about in a small area | 0.37 ms | 0.45 ms | 0.54 ms | 58 MiB |
| 300 milling about in a small area | 1.29 ms | 1.54 ms | 1.80 ms | 98 MiB |
| 1,000 milling about within a radius of 64 blocks | 4.26 ms | 5.40 ms | 6.29 ms | 249 MiB |
| 200 building, around 1,000 block changes per second | 0.44 ms | 0.54 ms | 0.59 ms | 46 MiB |
| 100 flying into new terrain, view distance 10 | 1.73 ms | 2.17 ms | 2.68 ms | 210 MiB |

Without players the server uses about 40 MiB. The median join took 30 to 80 ms, and the full view was in place after
0.4 to 0.6 seconds.

Measured on a Ryzen 5 7500F with 32 GB running Windows 11. Server and test clients ran on the same machine, with no real
network involved. I have not measured a comparison with Paper. It would also be skewed, because Paper computes mobs,
redstone and much more that is missing here.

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
the flat world, such as `bedrock,2*dirt,grass_block;plains`), `gamemode`, `difficulty`, `hardcore`, `pvp`,
`spawn-protection`, `view-distance`, `simulation-distance`, `player-idle-timeout`, `enable-rcon` and more. World settings
such as `level-seed`, `difficulty` and `hardcore` only apply when the world is created; after that, what is stored in the
world counts.

Without `server-ip`, the server accepts players on all of the machine's addresses, over IPv4 and IPv6. Separate multiple
addresses with commas. A `server-icon.png` of 64 by 64 pixels in the server folder appears in the server list.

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

- **Everyone:** `help`, `list`, `tps`, `version`, `plugins`, `spawn`, `me`, `msg`
- **Level 2:** `gamemode`, `tp`, `give`, `clear`, `enchant`, `effect`, `xp`, `kill`, `say`, `title`, `time`, `weather`,
  `difficulty`, `gamerule`, `seed`, `setblock`, `fill`, `setworldspawn`, `spawnpoint`, `mspt`
- **Level 3:** `kick`, `ban`, `ban-ip`, `pardon`, `pardon-ip`, `banlist`, `whitelist`, `op`, `deop`, `reload`
- **Level 4:** `save-all`, `stop`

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
  as mob rules or the recipe book, is written back unchanged.
- Mobs, the Nether and the End are stored in separate files. RustCraft neither loads nor touches them.
- New chunks come from RustCraft's own generator, which is visible at the border with the old terrain.
- Players who were in the Nether or the End appear at the spawn point.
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

## Building on Windows without Visual Studio

This project is set up for the `x86_64-pc-windows-gnu` toolchain, which does not need Visual Studio. With it, Rust calls
a helper program named `dlltool` that would normally come from MinGW. Here a small custom replacement does the job, and
`.cargo/config.toml` points to it with an absolute path. After moving the project folder, adjust the path there and
rebuild it:

```powershell
rustc --edition 2024 -O tools/dlltool/main.rs -o .cargo/dlltool.exe
```

Neither is needed with the MSVC toolchain, on Linux or on macOS. Linux requires the OpenSSL development packages for
building. Only Windows 11 has been tested so far.

## Limitations

- **No mobs**, which also means no animals, villagers or monsters, and no structures such as villages or strongholds.
- **No redstone.** Levers, buttons and doors can be operated by hand but do not switch anything. Hoppers, dispensers and
  droppers store items but do not move them. Pistons stay still.
- **Overworld only.** Portals lead nowhere.
- **Workstations without function:** enchanting table, anvil, grindstone, stonecutter, smithing table, loom, cartography
  table, brewing stand, beacon. Enchantments and potions are available through `/enchant` and `/give`.
- **Decorative only:** cauldron, campfire, flower pot, sponge, note block, jukebox, lectern, chiseled bookshelf, respawn
  anchor and beehive.
- **Items without effect:** crossbow, trident, fishing rod, fireworks, wind charges, lingering potions, elytra, boats,
  minecarts, armor stands, item frames and paintings. Recipes with special rules are also missing, such as dyeing armor,
  repairing in the crafting grid and maps.
- **Simplified:** experience goes directly to players instead of through orbs, copper does not age, and advancements and
  statistics are not tracked.
- **Chat without signatures.** On joining, the game points out that messages cannot be verified.
- **Encryption:** the connection uses AES-128-CFB8 because the client supports nothing else.
