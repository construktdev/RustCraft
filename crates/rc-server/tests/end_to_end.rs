//! Starts the finished server and talks to it as a client.
//!
//! Without game data (`rustcraft setup`) these tests are skipped.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rc_bot::Client;
use rc_bot::rcon::Rcon;
use rc_data::GameData;
use rc_data::ids::PlayIn;
use rc_protocol::{BlockPos, Reader, Write as _};

type Outcome = Result<(), String>;

fn data() -> Option<(&'static GameData, PathBuf)> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/26.3.rcdata");
    if !path.exists() {
        eprintln!("skipped: {} is missing", path.display());
        return None;
    }
    Some((rc_data::init(&path).expect("Game data readable"), path))
}

struct Running {
    child: Child,
    input: ChildStdin,
    log: Arc<Mutex<String>>,
    program: PathBuf,
    dir: PathBuf,
    path: PathBuf,
    addr: String,
    rcon: String,
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr()).expect("free port").port()
}

impl Running {
    /// New server in an empty folder.
    fn start(path: &Path, name: &str, properties: &str, settings: &str) -> Self {
        Self::start_program(Path::new(env!("CARGO_BIN_EXE_rustcraft")), path, name, properties, settings)
    }

    fn start_program(program: &Path, path: &Path, name: &str, properties: &str, settings: &str) -> Self {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("e2e-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("plugins")).expect("folder");
        let (port, rcon) = (free_port(), free_port());
        let base = format!(
            "server-ip=127.0.0.1\nserver-port={port}\nonline-mode=false\nlevel-type=flat\nview-distance=4\n\
             spawn-protection=0\nenable-rcon=true\nrcon.port={rcon}\nrcon.password=secret\n{properties}\n"
        );
        std::fs::write(dir.join("server.properties"), base).expect("write");
        let network = "[network]\nconnection-throttle-ms = 0\n";
        std::fs::write(dir.join("rustcraft.toml"), format!("{network}{settings}\n")).expect("write");
        Self::launch(program.to_owned(), path.to_owned(), dir, format!("127.0.0.1:{port}"), format!("127.0.0.1:{rcon}"))
    }

    fn launch(program: PathBuf, path: PathBuf, dir: PathBuf, addr: String, rcon: String) -> Self {
        let mut child = Command::new(&program)
            .arg("--dir")
            .arg(&dir)
            .arg("--data")
            .arg(&path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("Server starts");
        let log = Arc::new(Mutex::new(String::new()));
        let (sink, output) = (log.clone(), child.stdout.take().expect("output"));
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                let mut log = sink.lock().expect("log");
                log.push_str(&line);
                log.push('\n');
            }
        });
        let input = child.stdin.take().expect("input");
        let server = Self { child, input, log, program, dir, path, addr, rcon };
        server.wait_for("Ready on");
        server
    }

    fn wait_for(&self, text: &str) {
        let end = Instant::now() + Duration::from_secs(30);
        while !self.log.lock().expect("log").contains(text) {
            assert!(Instant::now() < end, "`{text}` is missing from the log:\n{}", self.log.lock().expect("log"));
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn say(&mut self, line: &str) {
        writeln!(self.input, "{line}").expect("Console");
    }

    fn stop(&mut self) {
        self.say("stop");
        let status = self.child.wait().expect("end");
        assert!(status.success(), "{status}");
    }

    /// Stops the server and restarts it with the same folder.
    fn restart(mut self) -> Self {
        self.stop();
        let (program, path, dir) = (self.program.clone(), self.path.clone(), self.dir.clone());
        Self::launch(program, path, dir, self.addr.clone(), self.rcon.clone())
    }

    async fn join(&self, data: &'static GameData, name: &str) -> Result<Client, String> {
        let mut client = Client::join(data, &self.addr, name, 4).await?;
        client.until("spawn", |c, _| c.pos.is_some()).await?;
        Ok(client)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if std::thread::panicking() {
            eprintln!("--- Log\n{}", self.log.lock().map(|l| l.clone()).unwrap_or_default());
        }
    }
}

async fn hears(client: &mut Client, text: &str) -> Outcome {
    let chat = client.data.packets.play_out.system_chat;
    client.until(text, |c, id| id == chat && c.text().is_some_and(|t| t.contains(text))).await
}

/// Waits for a block change at exactly this position, alone or together with others.
async fn sees(client: &mut Client, pos: BlockPos, block: &str) -> Outcome {
    let data = client.data;
    let state = data.parse_state(block).ok_or("unknown block")?;
    let ids = &data.packets.play_out;
    let mut wanted = Vec::new();
    wanted.position(pos);
    wanted.varint(i32::from(state));
    let section = [pos.x >> 4, pos.y >> 4, pos.z >> 4].map(i64::from);
    let section = (section[0] & 0x3F_FFFF) << 42 | (section[2] & 0x3F_FFFF) << 20 | section[1] & 0xF_FFFF;
    let entry = i64::from(state) << 12 | i64::from((pos.x & 15) << 8 | (pos.z & 15) << 4 | pos.y & 15);
    let together = |c: &Client| {
        let mut r = Reader::new(c.body());
        r.i64().is_ok_and(|at| at == section)
            && r.varint().is_ok_and(|count| (0..count).any(|_| r.varlong().is_ok_and(|e| e == entry)))
    };
    let alone = |c: &Client, id: i32| id == ids.block_update && c.body() == wanted;
    client.until(block, |c, id| alone(c, id) || id == ids.section_blocks_update && together(c)).await
}

fn check(outcome: Outcome) {
    if let Err(e) = outcome {
        panic!("{e}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn players_meet_talk_and_build() {
    let Some((data, path)) = data() else { return };
    let mut server = Running::start(&path, "meeting", "gamemode=creative\nmotd=&aTest bench", "");
    let run = async {
        let status = Client::status(data, &server.addr).await?;
        assert!(status.contains("\"protocol\":777") && status.contains("Test bench"), "{status}");

        let mut anna = server.join(data, "Anna").await?;
        let mut chunks = 0;
        let ids = &data.packets.play_out;
        anna.until("81 Chunks", |_, id| {
            chunks += usize::from(id == ids.level_chunk_with_light);
            chunks >= 81
        })
        .await?;
        let mut ben = server.join(data, "Ben").await?;
        hears(&mut anna, "Ben joined the game").await?;
        ben.say("Hello &cAnna").await?;
        hears(&mut anna, "<Ben> Hello &cAnna").await?;

        // Building: Ben places, Anna sees it and vice versa.
        let [x, y, z] = ben.pos.unwrap_or_default().map(|v| v.floor() as i32);
        let ground = BlockPos::new(x + 2, y - 1, z);
        let above = BlockPos::new(x + 2, y, z);
        ben.creative_slot(36, data.item_id("minecraft:stone").ok_or("Stone is missing")?, 1)?;
        ben.use_on(ground)?;
        ben.flush().await?;
        sees(&mut anna, above, "stone").await?;
        anna.dig(above)?;
        anna.flush().await?;
        sees(&mut ben, above, "air").await?;

        // Without rights there are no commands.
        ben.command("gamemode survival").await?;
        hears(&mut ben, "permission").await?;
        Ok(())
    };
    check(run.await);
    server.say("op Ben");
    server.wait_for("Ben is now an operator");
    server.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn worlds_and_players_survive_a_restart() {
    let Some((data, path)) = data() else { return };
    let mut server = Running::start(&path, "restart", "gamemode=creative", "");
    server.say("op Anna");
    server.wait_for("Anna is now an operator");
    let gold = BlockPos::new(3, -60, 3);
    let place = [33.5, -60.0, -17.5];
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        anna.command("setblock 3 -60 3 gold_block").await?;
        sees(&mut anna, gold, "gold_block").await?;
        anna.command("tp 33.5 -60 -17.5").await?;
        anna.until("new place", |c, _| c.pos == Some(place)).await?;
        anna.command("give Anna diamond 5").await?;
        hears(&mut anna, "5x diamond").await?;
        // In this channel lava needs 30 ticks to reach the next cell. The server stops before that.
        anna.command("setblock 37 -61 -17 air").await?;
        sees(&mut anna, BlockPos::new(37, -61, -17), "air").await?;
        anna.command("setblock 36 -61 -17 lava").await?;
        sees(&mut anna, BlockPos::new(36, -61, -17), "lava").await
    };
    check(run.await);

    // Position, rights, inventory and world now come from the disk.
    let server = server.restart();
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        assert_eq!(anna.pos, Some(place));
        // The lava keeps flowing without anyone triggering it.
        sees(&mut anna, BlockPos::new(37, -61, -17), "lava[level=2]").await?;
        anna.command("setblock 3 -60 3 gold_block").await?;
        hears(&mut anna, "That block is already there").await?;
        anna.command("clear Anna diamond").await?;
        hears(&mut anna, "Removed 5 items").await
    };
    check(run.await);
}

#[tokio::test(flavor = "multi_thread")]
async fn tools_and_compost_change_blocks() {
    let Some((data, path)) = data() else { return };
    let server = Running::start(&path, "tools", "gamemode=creative", "");
    let mut rcon = Rcon::connect(&server.rcon, "secret").expect("RCON");
    // Grass turning to dirt in the same tick would bundle both changes into another packet.
    rcon.run("gamerule random_tick_speed 0").expect("answer");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let [x, y, z] = anna.pos.unwrap_or_default().map(|v| v.floor() as i32);
        let spot = BlockPos::new(x + 2, y, z);
        let stairs = ["waxed_oxidized_", "oxidized_", "weathered_", "exposed_", ""]
            .map(|age| format!("{age}cut_copper_stairs[facing=east,half=top]"));
        let compost = [
            "",
            "[level=1]",
            "[level=2]",
            "[level=3]",
            "[level=4]",
            "[level=5]",
            "[level=6]",
            "[level=7]",
            "[level=8]",
            "",
        ]
        .map(|level| format!("composter{level}"));
        let plain = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
        for (tool, stages) in [
            ("iron_axe", stairs.to_vec()),
            ("iron_axe", plain(&["oak_log[axis=x]", "stripped_oak_log[axis=x]"])),
            ("honeycomb", plain(&["copper_block", "waxed_copper_block"])),
            ("iron_hoe", plain(&["coarse_dirt", "dirt", "farmland"])),
            ("iron_hoe", plain(&["rooted_dirt", "dirt"])),
            ("iron_shovel", plain(&["grass_block", "dirt_path"])),
            // Cake always fills one level. At the top the content matures, then there is bone meal.
            ("cake", compost.to_vec()),
        ] {
            anna.creative_slot(36, data.item_id(tool).ok_or(tool)?, 1)?;
            rcon.run(&format!("setblock {} {} {} {}", spot.x, spot.y, spot.z, stages[0])).map_err(|e| e.to_string())?;
            sees(&mut anna, spot, &stages[0]).await?;
            for stage in &stages[1..] {
                anna.use_on(spot)?;
                anna.flush().await?;
                sees(&mut anna, spot, stage).await?;
            }
        }
        Ok(())
    };
    check(run.await);
}

#[tokio::test(flavor = "multi_thread")]
async fn boss_bar_shows_memory_and_tick_rate() {
    /// Kind of the next change to the bar and its content
    async fn next(client: &mut Client, data: &GameData, action: u8) -> Result<Vec<u8>, String> {
        let wanted = |c: &Client, id: i32| id == data.packets.play_out.boss_event && c.body()[16] == action;
        client.until("bar", wanted).await?;
        Ok(client.body()[17..].to_vec())
    }
    let Some((data, path)) = data() else { return };
    let server = Running::start(&path, "bar", "", "[chat]\nboss-bar = \"RAM {ram} MB, TPS {tps}\"");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let shown = String::from_utf8_lossy(&next(&mut anna, data, 0).await?).into_owned();
        let memory = shown.split("RAM ").nth(1).and_then(|rest| rest.split(' ').next()?.parse::<u32>().ok());
        assert!(memory.is_some_and(|mb| (5..4000).contains(&mb)) && shown.contains(" MB, TPS "), "{shown}");
        let fill = next(&mut anna, data, 2).await?;
        let fill = f32::from_be_bytes(fill[..4].try_into().expect("fill"));
        assert!(fill > 0.0 && fill <= 1.0, "{fill}");
        assert!(String::from_utf8_lossy(&next(&mut anna, data, 3).await?).contains("TPS"));

        let settings = "[network]\nconnection-throttle-ms = 0\n[chat]\nboss-bar = \"\"\n";
        std::fs::write(server.dir.join("rustcraft.toml"), settings).map_err(|e| e.to_string())?;
        Rcon::connect(&server.rcon, "secret").and_then(|mut r| r.run("reload")).map_err(|e| e.to_string())?;
        next(&mut anna, data, 1).await.map(drop)
    };
    run.await.unwrap_or_else(|e: String| panic!("{e}"));
}

#[tokio::test(flavor = "multi_thread")]
async fn example_scripts_work() {
    let Some((data, path)) = data() else { return };
    let server = Running::start(&path, "skripte", "gamemode=creative", "");
    let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/plugins");
    for entry in std::fs::read_dir(examples).expect("examples").flatten() {
        std::fs::copy(entry.path(), server.dir.join("plugins").join(entry.file_name())).expect("copy");
    }
    let mut rcon = Rcon::connect(&server.rcon, "secret").expect("RCON");
    rcon.run("reload").expect("reload");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        hears(&mut anna, "here for the first time").await?;
        anna.command("visits").await?;
        hears(&mut anna, "Your visits so far: 1").await?;

        anna.command("home").await?;
        hears(&mut anna, "First set").await?;
        let home = anna.pos;
        anna.command("sethome").await?;
        hears(&mut anna, "Home saved").await?;
        rcon.run("tp Anna 60 -60 60").map_err(|e| e.to_string())?;
        anna.until("far away", |c, _| c.pos == Some([60.5, -60.0, 60.5])).await?;
        anna.command("home").await?;
        anna.until("at home", |c, _| c.pos == home).await?;

        // The protected area stops miners until they are operators.
        let [x, y, z] = home.unwrap_or_default().map(|v| v.floor() as i32);
        let ground = BlockPos::new(x + 1, y - 1, z + 1);
        anna.dig(ground)?;
        anna.flush().await?;
        hears(&mut anna, "This area is protected").await?;
        rcon.run("op Anna").map_err(|e| e.to_string())?;
        anna.dig(ground)?;
        anna.flush().await?;
        sees(&mut anna, ground, "air").await
    };
    check(run.await);
    assert!(rcon.run("plugins").expect("answer").contains("protected_area"));
}

#[tokio::test(flavor = "multi_thread")]
async fn native_plugins_hook_into_the_game() {
    let Some((data, path)) = data() else { return };
    // `cargo test` builds the examples next to the program.
    let programs = Path::new(env!("CARGO_BIN_EXE_rustcraft")).with_file_name("examples");
    let program = programs.join(format!("native_plugin{}", std::env::consts::EXE_SUFFIX));
    if !program.exists() {
        eprintln!("Skipped: {} is missing", program.display());
        return;
    }
    let server = Running::start_program(&program, &path, "extension", "gamemode=creative", "");
    let mut rcon = Rcon::connect(&server.rcon, "secret").expect("RCON");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let home = anna.pos.unwrap_or_default();
        let [x, y, z] = home.map(|v| v.floor() as i32);
        let ground = BlockPos::new(x + 1, y - 1, z + 1);
        anna.dig(ground)?;
        anna.flush().await?;
        sees(&mut anna, ground, "air").await?;
        anna.command("leaderboard").await?;
        hears(&mut anna, "1. Anna: 1").await?;

        // A slime block under the feet becomes a jump pad.
        rcon.run(&format!("setblock {x} {} {z} slime_block", y - 1)).map_err(|e| e.to_string())?;
        sees(&mut anna, BlockPos::new(x, y - 1, z), "slime_block").await?;
        anna.walk_to(home, 0.0, true)?;
        anna.flush().await?;
        let motion = data.packets.play_out.set_entity_motion;
        anna.until("jump", |_, id| id == motion).await
    };
    check(run.await);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_real_proxy_may_forward_players() {
    let Some((data, path)) = data() else { return };
    let settings = "[proxy]\nvelocity = true\nvelocity-secret = \"top secret\"";
    let server = Running::start(&path, "proxy", "", settings);
    let run = async {
        let refused = |result: Result<Client, String>| match result {
            Ok(_) => Err("let in anyway".to_owned()),
            Err(e) if e.contains("only be reached through the proxy") => Ok(()),
            Err(e) => Err(format!("different rejection: {e}")),
        };
        refused(Client::join(data, &server.addr, "Anna", 4).await)?;
        refused(Client::join_as_proxy(data, &server.addr, "Anna", "203.0.113.7", "guessed!").await)?;
        let mut anna = Client::join_as_proxy(data, &server.addr, "Anna", "203.0.113.7", "top secret").await?;
        anna.until("spawn", |c, _| c.pos.is_some()).await
    };
    check(run.await);
    // Name, ID and address come from the proxy.
    server.wait_for("Anna[203.0.113.7:");
}

#[tokio::test(flavor = "multi_thread")]
async fn remote_console_answers_and_locks_out() {
    let Some((data, path)) = data() else { return };
    let server = Running::start(&path, "rcon", "", "");
    let mut rcon = Rcon::connect(&server.rcon, "secret").expect("RCON");
    let run = async {
        let _anna = server.join(data, "Anna").await?;
        let list = rcon.run("list").map_err(|e| e.to_string())?;
        assert!(list.contains("Anna"), "{list}");
        // Long answers arrive in several parts.
        let help = rcon.run("help").map_err(|e| e.to_string())?;
        assert!(help.contains("gamemode") && help.contains("whitelist"), "{help}");
        assert!(rcon.run("gibberish").map_err(|e| e.to_string())?.contains("gibberish"));
        Ok(())
    };
    check(run.await);
    assert!(Rcon::connect(&server.rcon, "wrong").is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn players_come_in_over_ipv4_and_ipv6() {
    let Some((data, path)) = data() else { return };
    if TcpListener::bind("[::1]:0").is_err() {
        eprintln!("skipped: this machine has no IPv6");
        return;
    }
    let server = Running::start(&path, "addresses", "server-ip=127.0.0.1, ::1", "");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let other = server.addr.replace("127.0.0.1", "[::1]");
        let mut ben = Client::join(data, &other, "Ben", 4).await?;
        hears(&mut anna, "Ben joined the game").await?;
        ben.until("spawn", |c, _| c.pos.is_some()).await?;
        ben.send(PlayIn::ChatCommand, |out| out.string("me waves")).await?;
        hears(&mut anna, "Ben waves").await
    };
    check(run.await);
}

#[tokio::test(flavor = "multi_thread")]
async fn abuse_is_cut_off() {
    let Some((data, path)) = data() else { return };
    let server = Running::start(&path, "abuse", "", "max-packets-per-second = 200\nmax-connections-per-ip = 2");
    let run = async {
        // The server disconnects a packet flood, other players notice nothing of it.
        let mut anna = server.join(data, "Anna").await?;
        let mut flood = server.join(data, "Flood").await?;
        for _ in 0..5000 {
            flood.queue(PlayIn::Punch, |_| {})?;
        }
        let _ = flood.flush().await;
        let ended = flood.until("never", |_, _| false).await;
        assert!(ended.is_err_and(|e| !e.contains("in vain")), "Flood was not disconnected");
        hears(&mut anna, "Flood left the game").await?;

        // Unreadable packets as well.
        let mut junk = server.join(data, "Nonsense").await?;
        junk.send(PlayIn::UseItemOn, |out| out.extend_from_slice(&[9; 3])).await?;
        assert!(junk.until("never", |_, _| false).await.is_err_and(|e| !e.contains("in vain")));
        hears(&mut anna, "Nonsense left the game").await?;

        // Duplicate names: the new connection replaces the old one.
        let _again = server.join(data, "Anna").await?;
        assert!(anna.until("never", |_, _| false).await.is_err_and(|e| !e.contains("in vain")));
        Ok(())
    };
    check(run.await);
}

/// ID and position of an entity of this kind, if the last packet introduces it.
fn appeared(client: &Client, id: i32, kind: &str) -> Option<(i32, [f64; 3])> {
    if id != client.data.packets.play_out.add_entity {
        return None;
    }
    let mut r = Reader::new(client.body());
    let entity = r.varint().ok()?;
    r.uuid().ok()?;
    let wanted = client.data.registry_id("minecraft:entity_type", &format!("minecraft:{kind}"));
    if Some(r.varint().ok()?) != wanted {
        return None;
    }
    Some((entity, [r.f64().ok()?, r.f64().ok()?, r.f64().ok()?]))
}

async fn meets(client: &mut Client, kind: &str) -> Result<(i32, [f64; 3]), String> {
    let mut found = None;
    client
        .until(kind, |c, id| {
            found = appeared(c, id, kind);
            found.is_some()
        })
        .await?;
    found.ok_or_else(|| "lost".to_owned())
}

/// Waits for an event of this entity, such as 3 for its death.
async fn event(client: &mut Client, entity: i32, wanted: u8) -> Outcome {
    let kind = client.data.packets.play_out.entity_event;
    client
        .until(&format!("Event {wanted}"), |c, id| {
            let mut r = Reader::new(c.body());
            id == kind && r.i32().is_ok_and(|e| e == entity) && r.u8().is_ok_and(|e| e == wanted)
        })
        .await
}

const QUIET: &str = "difficulty=normal";

#[tokio::test(flavor = "multi_thread")]
async fn zombies_hunt_players_and_leave_experience() {
    let Some((data, path)) = data() else { return };
    let mut server = Running::start(&path, "zombie", QUIET, "");
    server.say("gamerule spawn_mobs false");
    server.say("time set midnight");
    let ids = &data.packets.play_out;
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let [x, y, z] = anna.pos.unwrap_or_default();
        server.say(&format!("summon zombie {:.1} {y} {z:.1}", x + 6.0));
        let (zombie, _) = meets(&mut anna, "zombie").await?;
        // It comes on its own and strikes.
        anna.until("Damage by the zombie", |c, id| {
            let mut r = Reader::new(c.body());
            id == ids.damage_event
                && r.varint().is_ok_and(|e| e == c.entity)
                && r.varint().is_ok()
                && r.varint().is_ok_and(|cause| cause == zombie + 1)
        })
        .await?;
        server.say("give Anna diamond_sword");
        server.say("effect give Anna resistance 60 5");
        for _ in 0..12 {
            anna.send(PlayIn::Attack, |out| out.varint(zombie)).await?;
            tokio::time::sleep(Duration::from_millis(700)).await;
        }
        // The experience arrives shortly before it falls over.
        anna.until("experience", |_, id| id == ids.set_experience).await?;
        event(&mut anna, zombie, 3).await?;
        Ok(())
    };
    check(run.await);
    server.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn cows_breed_and_survive_a_restart() {
    let Some((data, path)) = data() else { return };
    let mut server = Running::start(&path, "cows", QUIET, "");
    server.say("gamerule spawn_mobs false");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let [x, y, z] = anna.pos.unwrap_or_default();
        server.say("give Anna wheat 8");
        let mut cows = Vec::new();
        for side in [-1.5, 1.5] {
            server.say(&format!("summon cow {:.1} {y} {z:.1}", x + side));
            cows.push(meets(&mut anna, "cow").await?.0);
        }
        for cow in cows {
            anna.send(PlayIn::Interact, |out| {
                out.varint(cow);
                out.varint(0);
                out.low_precision_vec(0.0, 0.5, 0.0);
                out.boolean(false);
            })
            .await?;
            event(&mut anna, cow, 18).await?;
        }
        meets(&mut anna, "cow").await?;
        Ok(())
    };
    check(run.await);
    let mut server = server.restart();
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        for _ in 0..3 {
            meets(&mut anna, "cow").await?;
        }
        Ok(())
    };
    check(run.await);
    server.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn creepers_explode_and_monsters_come_at_night() {
    let Some((data, path)) = data() else { return };
    let mut server = Running::start(&path, "night", QUIET, "");
    server.say("gamerule spawn_mobs false");
    server.say("time set midnight");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let [x, y, z] = anna.pos.unwrap_or_default();
        server.say("effect give Anna resistance 60 5");
        server.say(&format!("summon creeper {:.1} {y} {z:.1}", x + 4.0));
        meets(&mut anna, "creeper").await?;
        let blast = data.packets.play_out.explode;
        anna.until("Explosion", |_, id| id == blast).await?;
        server.say("gamerule spawn_mobs true");
        // At night something soon appears, but never in the immediate vicinity.
        let mut far = None;
        let hostile = ["zombie", "skeleton", "creeper", "spider", "enderman", "witch", "slime", "zombie_villager"];
        anna.until("Monster", |c, id| {
            far = hostile.iter().find_map(|kind| appeared(c, id, kind));
            far.is_some()
        })
        .await?;
        let pos = far.map(|(_, pos)| pos).unwrap_or_default();
        let away = ((pos[0] - x).powi(2) + (pos[2] - z).powi(2)).sqrt();
        assert!(away > 20.0, "too close: {away}");
        Ok(())
    };
    check(run.await);
    server.stop();
}

/// Right-click on an entity with the main hand
async fn touch(client: &mut Client, entity: i32) -> Outcome {
    let click = |out: &mut Vec<u8>| {
        out.varint(entity);
        out.varint(0);
        out.low_precision_vec(0.0, 0.5, 0.0);
        out.boolean(false);
    };
    client.send(PlayIn::Interact, click).await
}

/// Waits until exactly these passengers sit on the vehicle.
async fn seated(client: &mut Client, vehicle: i32, riders: &[i32]) -> Outcome {
    let kind = client.data.packets.play_out.set_passengers;
    let mut wanted = Vec::new();
    wanted.varint(vehicle);
    wanted.varint(riders.len() as i32);
    riders.iter().for_each(|id| wanted.varint(*id));
    client.until("passengers", |c, id| id == kind && c.body() == wanted).await
}

/// Gives an item into the empty main hand.
async fn hold(server: &mut Running, client: &mut Client, item: &str, count: i32) -> Outcome {
    let name = client.name.clone();
    server.say(&format!("clear {name}"));
    server.say(&format!("give {name} {item} {count}"));
    let kind = client.data.packets.play_out.container_set_slot;
    let wanted = client.data.item_id(item);
    client
        .until(item, |c, id| {
            let mut r = Reader::new(c.body());
            let placed =
                (|| Some((r.varint().ok()?, r.varint().ok()?, r.i16().ok()?, r.varint().ok()?, r.varint().ok()?)))();
            id == kind && placed.is_some_and(|(.., amount, item)| amount > 0 && Some(item) == wanted)
        })
        .await
}

#[tokio::test(flavor = "multi_thread")]
async fn animals_are_tamed_ridden_and_led() {
    let Some((data, path)) = data() else { return };
    let mut server = Running::start(&path, "riding", QUIET, "");
    server.say("gamerule spawn_mobs false");
    let ids = &data.packets.play_out;
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let me = anna.entity;
        let [x, y, z] = anna.pos.unwrap_or_default();

        // Bones win over a wolf sooner or later.
        hold(&mut server, &mut anna, "bone", 64).await?;
        server.say(&format!("summon wolf {:.1} {y} {z:.1}", x + 1.5));
        let (wolf, _) = meets(&mut anna, "wolf").await?;
        for _ in 0..40 {
            touch(&mut anna, wolf).await?;
        }
        event(&mut anna, wolf, 7).await?;

        // A pig carries whoever saddles it.
        hold(&mut server, &mut anna, "saddle", 1).await?;
        server.say(&format!("summon pig {:.1} {y} {z:.1}", x - 1.5));
        let (pig, _) = meets(&mut anna, "pig").await?;
        touch(&mut anna, pig).await?;
        anna.until("saddle", |_, id| id == ids.set_equipment).await?;
        touch(&mut anna, pig).await?;
        seated(&mut anna, pig, &[me]).await?;
        anna.send(PlayIn::PlayerInput, |out| out.push(0x20)).await?;
        seated(&mut anna, pig, &[]).await?;
        anna.send(PlayIn::PlayerInput, |out| out.push(0)).await?;

        // The leash leads from the pig to the player.
        hold(&mut server, &mut anna, "lead", 1).await?;
        touch(&mut anna, pig).await?;
        anna.until("leash", |c, id| {
            let mut r = Reader::new(c.body());
            id == ids.set_entity_link && r.i32().is_ok_and(|e| e == pig) && r.i32().is_ok_and(|e| e == me)
        })
        .await?;

        // Minecarts: one to sit in, one to rummage in.
        server.say("clear Anna");
        server.say(&format!("summon minecart {x:.1} {y} {:.1}", z + 1.5));
        let (cart, _) = meets(&mut anna, "minecart").await?;
        touch(&mut anna, cart).await?;
        seated(&mut anna, cart, &[me]).await?;
        anna.send(PlayIn::PlayerInput, |out| out.push(0x20)).await?;
        seated(&mut anna, cart, &[]).await?;
        anna.send(PlayIn::PlayerInput, |out| out.push(0)).await?;
        server.say(&format!("summon chest_minecart {x:.1} {y} {:.1}", z - 1.5));
        let (chest, _) = meets(&mut anna, "chest_minecart").await?;
        touch(&mut anna, chest).await?;
        anna.until("window", |_, id| id == ids.open_screen).await?;
        Ok(())
    };
    check(run.await);
    // The animal comes back tame, the carts are still there.
    let mut server = server.restart();
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let mut missing = vec!["wolf", "pig", "minecart", "chest_minecart"];
        anna.until("everyone", |c, id| {
            missing.retain(|kind| appeared(c, id, kind).is_none());
            missing.is_empty()
        })
        .await
    };
    check(run.await);
    server.stop();
}

/// A villager takes a job, trades and remembers both after a restart.
#[tokio::test(flavor = "multi_thread")]
async fn villagers_find_work_and_trade() {
    let Some((data, path)) = data() else { return };
    let mut server = Running::start(&path, "trade", QUIET, "");
    server.say("gamerule spawn_mobs false");
    server.say("time set 3000");
    let ids = &data.packets.play_out;
    let emerald = data.item_id("emerald").unwrap();
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let [x, y, z] = anna.pos.unwrap_or_default();
        let (bx, by, bz) = (x.floor() as i32, y as i32, z.floor() as i32);
        server.say(&format!("setblock {} {by} {bz} fletching_table", bx + 4));
        server.say(&format!("summon villager {:.1} {y} {z:.1}", x + 2.5));
        let (villager, _) = meets(&mut anna, "villager").await?;
        // The sparks announce the new profession.
        event(&mut anna, villager, 14).await?;
        hold(&mut server, &mut anna, "emerald", 64).await?;
        touch(&mut anna, villager).await?;
        let mut offers = Vec::new();
        let mut window = 0;
        anna.until("offers", |c, id| {
            if id != ids.merchant_offers {
                return false;
            }
            let mut r = Reader::new(c.body());
            let mut read = || -> Option<()> {
                window = r.varint().ok()?;
                for _ in 0..r.varint().ok()? {
                    let wants = (r.varint().ok()?, r.varint().ok()?, r.varint().ok()?);
                    let gives = (r.varint().ok()?, r.varint().ok()?, r.varint().ok()?, r.varint().ok()?);
                    let also = if r.bool().ok()? {
                        Some((r.varint().ok()?, r.varint().ok()?, r.varint().ok()?))
                    } else {
                        None
                    };
                    r.bool().ok()?;
                    for _ in 0..6 {
                        r.i32().ok()?;
                    }
                    offers.push((wants, gives, also));
                }
                Some(())
            };
            read().is_some()
        })
        .await?;
        assert_eq!(offers.len(), 2, "{offers:?}");
        // Lays the price on the table and takes the goods with a shift-click.
        let Some(choice) = offers.iter().position(|(wants, _, also)| wants.0 == emerald && also.is_none()) else {
            return Ok(());
        };
        let goods = offers[choice].1.1;
        anna.send(PlayIn::SelectTrade, |out| out.varint(choice as i32)).await?;
        anna.until("goods", |c, id| {
            let mut r = Reader::new(c.body());
            let slot =
                (|| Some((r.varint().ok()?, r.varint().ok()?, r.i16().ok()?, r.varint().ok()?, r.varint().ok()?)))();
            id == ids.container_set_slot && slot.is_some_and(|(_, _, slot, _, item)| slot == 2 && item == goods)
        })
        .await?;
        anna.send(PlayIn::ContainerClick, |out| {
            out.varint(window);
            out.varint(0);
            out.extend_from_slice(&2i16.to_be_bytes());
            out.push(0);
            out.varint(1);
            out.varint(0);
            out.push(0);
        })
        .await?;
        anna.until("experience", |_, id| id == ids.set_experience).await?;
        Ok(())
    };
    check(run.await);
    let mut server = server.restart();
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let (villager, _) = meets(&mut anna, "villager").await?;
        touch(&mut anna, villager).await?;
        anna.until("offers", |_, id| id == ids.merchant_offers).await
    };
    check(run.await);
    server.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn raiders_patrols_and_traders_come() {
    let Some((data, path)) = data() else { return };
    let mut server = Running::start(&path, "raid", QUIET, "");
    server.say("gamerule spawn_mobs false");
    server.say("time set 3000");
    let ids = &data.packets.play_out;
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        server.say("gamemode creative Anna");
        let [x, y, z] = anna.pos.unwrap_or_default();
        let (bx, by, bz) = (x.floor() as i32, y as i32, z.floor() as i32);
        server.say(&format!("setblock {} {by} {bz} lectern", bx + 3));
        server.say(&format!("summon villager {:.1} {y} {z:.1}", x + 2.5));
        let (villager, _) = meets(&mut anna, "villager").await?;
        event(&mut anna, villager, 14).await?;
        // Now this is a village, and the omen comes true.
        server.say("event raid Anna 2");
        anna.until("boss bar", |_, id| id == ids.boss_event).await?;
        server.say("event trader Anna");
        meets(&mut anna, "wandering_trader").await?;
        let (llama, _) = meets(&mut anna, "trader_llama").await?;
        anna.until("leash of the llama", |c, id| {
            id == ids.set_entity_link && Reader::new(c.body()).i32().is_ok_and(|e| e == llama)
        })
        .await?;
        server.say("effect give Anna resistance 60 5");
        for _ in 0..2 {
            if meets(&mut anna, "pillager").await.is_ok() {
                break;
            }
        }
        // The captain wears the banner on its head.
        anna.until("banner", |_, id| id == ids.set_equipment).await?;
        Ok(())
    };
    check(run.await);
    let mut server = server.restart();
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        // The raid goes on where it left off.
        for _ in 0..2 {
            if anna.until("boss bar", |_, id| id == ids.boss_event).await.is_ok() {
                return Ok(());
            }
        }
        Err("The raid was forgotten".to_owned())
    };
    check(run.await);
    server.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn bosses_and_evokers_fight() {
    let Some((data, path)) = data() else { return };
    let mut server = Running::start(&path, "bosses", QUIET, "");
    server.say("gamerule spawn_mobs false");
    server.say("time set 14000");
    let ids = &data.packets.play_out;
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        server.say("effect give Anna resistance 600 5");
        let [x, y, z] = anna.pos.unwrap_or_default();
        let (bx, by, bz) = (x.floor() as i32, y as i32, z.floor() as i32);

        // An evoker calls vexes and lets fangs snap.
        server.say(&format!("summon evoker {:.1} {y} {z:.1}", x + 6.0));
        meets(&mut anna, "evoker").await?;
        let (mut vex, mut fangs) = (false, false);
        for _ in 0..3 {
            let seen = anna.until("magic", |c, id| {
                vex |= appeared(c, id, "vex").is_some();
                fangs |= appeared(c, id, "evoker_fangs").is_some();
                vex && fangs
            });
            if seen.await.is_ok() {
                break;
            }
        }
        assert!(vex && fangs, "vex {vex}, fangs {fangs}");
        server.say("kill evoker");
        server.say("kill vex");

        // A summoned dragon hovers without a bar. /kill makes it disappear at once.
        server.say(&format!("summon ender_dragon {:.1} {:.1} {z:.1}", x + 20.0, y + 25.0));
        let (dragon, _) = meets(&mut anna, "ender_dragon").await?;
        server.say("kill ender_dragon");
        leaves(&mut anna, dragon).await?;

        // The last skull brings the wither to life.
        server.say("gamemode creative Anna");
        for (dx, dy) in [(2, 0), (2, 1), (1, 1), (3, 1)] {
            server.say(&format!("setblock {} {} {bz} soul_sand", bx + dx, by + dy));
        }
        for dx in [1, 3] {
            server.say(&format!("setblock {} {} {bz} wither_skeleton_skull", bx + dx, by + 2));
        }
        server.say("say The frame stands");
        hears(&mut anna, "The frame stands").await?;
        anna.creative_slot(36, data.item_id("wither_skeleton_skull").ok_or("Skull is missing")?, 1)?;
        anna.use_on(BlockPos::new(bx + 2, by + 1, bz))?;
        anna.flush().await?;
        let (wither, _) = meets(&mut anna, "wither").await?;
        anna.until("bar of the wither", |_, id| id == ids.boss_event).await?;
        server.say("gamemode survival Anna");
        let skull = |c: &Client, id: i32| appeared(c, id, "wither_skull").is_some();
        let mut shot = false;
        for _ in 0..3 {
            shot = shot || anna.until("skull", |c, id| skull(c, id)).await.is_ok();
        }
        assert!(shot, "The wither does not shoot");
        server.say("kill wither");
        event(&mut anna, wither, 3).await
    };
    check(run.await);
    server.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn plants_and_fixtures_need_their_holder() {
    let Some((data, path)) = data() else { return };
    let mut server = Running::start(&path, "holders", "gamemode=creative", "");
    server.say("gamerule spawn_mobs false");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let [x, y, z] = anna.pos.unwrap_or_default().map(|v| v.floor() as i32);
        let ground = BlockPos::new(x + 2, y - 1, z + 1);
        let holder = BlockPos::new(x + 2, y + 2, z);
        let slot = |anna: &mut Client, item: &str| {
            anna.creative_slot(36, data.item_id(item).ok_or(format!("{item} is missing"))?, 1)
        };

        // None of this stays on bare grass.
        for item in ["cocoa_beans", "vine", "oak_hanging_sign", "nether_wart", "kelp", "chorus_flower", "lily_pad"] {
            slot(&mut anna, item)?;
            anna.use_on(ground)?;
            anna.flush().await?;
            sees(&mut anna, ground.offset(0, 1, 0), "air").await.map_err(|e| format!("{item}: {e}"))?;
        }

        // On the right holder it does, and falls once that is gone.
        let cases = [
            ("jungle_log", "cocoa_beans", 4, "cocoa[facing=east]"),
            ("stone", "vine", 4, "vine[east=true]"),
            ("stone", "ladder", 4, "ladder[facing=west]"),
            ("stone", "oak_hanging_sign", 0, "oak_hanging_sign[rotation=8]"),
            ("stone", "bell", 0, "bell[attachment=ceiling,facing=south]"),
            ("stone", "pointed_dripstone", 0, "pointed_dripstone[vertical_direction=down]"),
            ("grass_block", "bamboo", 1, "bamboo_sapling"),
            ("end_stone", "chorus_flower", 1, "chorus_flower"),
        ];
        for (block, item, face, wanted) in cases {
            server.say(&format!("setblock {} {} {} {block}", holder.x, holder.y, holder.z));
            sees(&mut anna, holder, block).await?;
            slot(&mut anna, item)?;
            anna.use_side(holder, face)?;
            anna.flush().await?;
            let (dx, dy) = [(0, -1), (0, 1), (0, 0), (0, 0), (-1, 0), (1, 0)][face];
            let at = holder.offset(dx, dy, 0);
            sees(&mut anna, at, wanted).await?;
            anna.dig(holder)?;
            anna.flush().await?;
            sees(&mut anna, at, "air").await.map_err(|e| format!("{item} floats: {e}"))?;
        }

        // Cocoa only grows on jungle wood.
        server.say(&format!("setblock {} {} {} oak_log", holder.x, holder.y, holder.z));
        sees(&mut anna, holder, "oak_log").await?;
        slot(&mut anna, "cocoa_beans")?;
        anna.use_side(holder, 4)?;
        anna.flush().await?;
        sees(&mut anna, holder.offset(-1, 0, 0), "air").await
    };
    check(run.await);
    server.stop();
}

fn middle(colors: &[u8]) -> Vec<u8> {
    (0..64 * 64).map(|i| colors[(32 + i / 64) * 128 + 32 + i % 64]).collect()
}

/// Collects the parts of a map picture until everything around the middle has a color.
async fn picture(client: &mut Client, id: i32) -> Result<Vec<u8>, String> {
    let kind = client.data.packets.play_out.map_item_data;
    let mut colors = vec![0; 128 * 128];
    let mut read = |c: &Client| -> Option<()> {
        let mut r = Reader::new(c.body());
        if r.varint().ok()? != id {
            return None;
        }
        let _ = (r.u8().ok()?, r.bool().ok()?);
        if r.bool().ok()? {
            for _ in 0..r.varint().ok()? {
                let _ = (r.varint().ok()?, r.u8().ok()?, r.u8().ok()?, r.u8().ok()?, r.bool().ok()?);
            }
        }
        let width = usize::from(r.u8().ok()?);
        if width > 0 {
            let [height, x, z] = [r.u8().ok()?, r.u8().ok()?, r.u8().ok()?].map(usize::from);
            r.varint().ok()?;
            for i in 0..width * height {
                colors[(z + i / width) * 128 + x + i % width] = r.u8().ok()?;
            }
        }
        middle(&colors).iter().all(|color| *color != 0).then_some(())
    };
    client.until("map", |c, packet| packet == kind && read(c).is_some()).await?;
    Ok(middle(&colors))
}

#[tokio::test(flavor = "multi_thread")]
async fn maps_survive_a_restart() {
    let Some((data, path)) = data() else { return };
    let mut server = Running::start(&path, "maps", "gamemode=survival\ndifficulty=peaceful", "");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        // Within one map, whose middle is the origin
        server.say("tp Anna 0 -60 0");
        anna.until("middle", |c, _| c.pos.is_some_and(|pos| pos[0].abs() < 1.0)).await?;
        server.say("fill 2 -60 2 9 -60 9 gold_block");
        hold(&mut server, &mut anna, "map", 1).await?;
        anna.queue(PlayIn::UseItem, |out| {
            out.varint(0);
            out.varint(1);
            out.extend_from_slice(&[0; 8]);
        })?;
        anna.flush().await?;
        picture(&mut anna, 0).await
    };
    let drawn = run.await.unwrap_or_else(|e| panic!("{e}"));
    let gold = data.map_color[usize::from(data.parse_state("gold_block").unwrap())];
    assert_eq!(drawn[(32 + 5) * 64 + 32 + 5] / 4, gold);

    let server = server.restart();
    let mut anna = server.join(data, "Anna").await.unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(picture(&mut anna, 0).await.as_deref(), Ok(&*drawn));
}

/// Uses the item in the main hand while looking in this direction.
async fn cast(client: &mut Client, yaw: f32, pitch: f32) -> Outcome {
    client.sequence += 1;
    let sequence = client.sequence;
    let body = |out: &mut Vec<u8>| {
        out.varint(0);
        out.varint(sequence);
        out.extend_from_slice(&yaw.to_be_bytes());
        out.extend_from_slice(&pitch.to_be_bytes());
    };
    client.send(PlayIn::UseItem, body).await
}

/// Lets go of a drawn weapon.
async fn release(client: &mut Client) -> Outcome {
    let body = |out: &mut Vec<u8>| {
        out.varint(6);
        out.position(BlockPos::new(0, 0, 0));
        out.push(0);
        out.varint(0);
    };
    client.send(PlayIn::PlayerAction, body).await
}

/// Keeps answering while time passes.
async fn rest(client: &mut Client, millis: u64) {
    let _ = tokio::time::timeout(Duration::from_millis(millis), client.until("nothing", |_, _| false)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn boats_paintings_and_tridents_survive_a_restart() {
    let Some((data, path)) = data() else { return };
    let mut server = Running::start(&path, "gear", "difficulty=peaceful", "");
    let ids = &data.packets.play_out;
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let [x, y, z] = anna.pos.unwrap_or_default().map(|v| v.floor() as i32);

        // Paintings only hang on whole walls.
        let wall = BlockPos::new(x + 2, y, z);
        server.say(&format!("fill {} {y} {} {} {} {} stone", x + 2, z - 1, x + 2, y + 1, z));
        sees(&mut anna, wall, "stone").await?;
        hold(&mut server, &mut anna, "painting", 1).await?;
        anna.use_side(wall, 4)?;
        anna.flush().await?;
        meets(&mut anna, "painting").await?;

        // Boats with a chest open for whoever sneaks.
        server.say(&format!("summon spruce_chest_boat {x} {y} {}", z + 2));
        let (boat, _) = meets(&mut anna, "spruce_chest_boat").await?;
        touch(&mut anna, boat).await?;
        let me = anna.entity;
        seated(&mut anna, boat, &[me]).await?;
        anna.send(PlayIn::PlayerInput, |out| out.push(0x20)).await?;
        seated(&mut anna, boat, &[]).await?;
        touch(&mut anna, boat).await?;
        anna.until("window", |_, id| id == ids.open_screen).await?;
        anna.send(PlayIn::PlayerInput, |out| out.push(0)).await?;

        // A thrown trident sticks in the ground.
        hold(&mut server, &mut anna, "trident", 1).await?;
        cast(&mut anna, 180.0, 10.0).await?;
        rest(&mut anna, 700).await;
        release(&mut anna).await?;
        meets(&mut anna, "trident").await?;
        rest(&mut anna, 1500).await;
        Ok(())
    };
    check(run.await);
    let mut server = server.restart();
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let mut missing = vec!["painting", "spruce_chest_boat", "trident"];
        let found = anna.until("everything", |c, id| {
            missing.retain(|kind| appeared(c, id, kind).is_none());
            missing.is_empty()
        });
        found.await.map_err(|e| format!("{e}, missing: {missing:?}"))?;

        // The totem holds off death once.
        hold(&mut server, &mut anna, "totem_of_undying", 1).await?;
        let me = anna.entity;
        server.say("effect give Anna instant_damage 1 10");
        event(&mut anna, me, 35).await?;
        // Until the short immunity after a hit is over
        rest(&mut anna, 1000).await;
        server.say("effect give Anna instant_damage 1 10");
        anna.until("death", |_, id| id == ids.player_combat_kill).await
    };
    check(run.await);
    server.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn rods_crossbows_and_fireworks_work() {
    let Some((data, path)) = data() else { return };
    let mut server = Running::start(&path, "shots", "difficulty=peaceful", "");
    let ids = &data.packets.play_out;
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let [x, y, z] = anna.pos.unwrap_or_default().map(|v| v.floor() as i32);

        // Reeling in removes the bobber.
        hold(&mut server, &mut anna, "fishing_rod", 1).await?;
        cast(&mut anna, 0.0, 0.0).await?;
        let (bobber, _) = meets(&mut anna, "fishing_bobber").await?;
        rest(&mut anna, 300).await;
        cast(&mut anna, 0.0, 0.0).await?;
        anna.until("no bobber", |c, id| {
            let mut r = Reader::new(c.body());
            id == ids.remove_entities && r.varint().is_ok_and(|n| (0..n).any(|_| r.varint() == Ok(bobber)))
        })
        .await?;

        hold(&mut server, &mut anna, "crossbow", 1).await?;
        server.say("give Anna arrow 1");
        rest(&mut anna, 200).await;
        cast(&mut anna, 0.0, -20.0).await?;
        rest(&mut anna, 1500).await;
        release(&mut anna).await?;
        cast(&mut anna, 0.0, -20.0).await?;
        meets(&mut anna, "arrow").await?;

        hold(&mut server, &mut anna, "firework_rocket", 1).await?;
        anna.use_on(BlockPos::new(x + 1, y - 1, z))?;
        anna.flush().await?;
        let (rocket, _) = meets(&mut anna, "firework_rocket").await?;
        event(&mut anna, rocket, 17).await?;

        // Wind opens doors, but breaks nothing.
        server.say(&format!("setblock {} {} {z} oak_trapdoor[half=top]", x, y - 1));
        hold(&mut server, &mut anna, "wind_charge", 1).await?;
        cast(&mut anna, 0.0, 90.0).await?;
        sees(&mut anna, BlockPos::new(x, y - 1, z), "oak_trapdoor[half=top,open=true]").await?;

        // Channeling needs a thunderstorm and something to hit.
        server.say("weather thunder");
        server.say(&format!("setblock {x} {y} {} lightning_rod", z + 4));
        rest(&mut anna, 5500).await;
        hold(&mut server, &mut anna, "trident", 1).await?;
        server.say("enchant Anna channeling");
        rest(&mut anna, 200).await;
        cast(&mut anna, 0.0, 14.0).await?;
        rest(&mut anna, 700).await;
        release(&mut anna).await?;
        meets(&mut anna, "lightning_bolt").await?;
        Ok(())
    };
    check(run.await);
    server.stop();
}

/// Turns the head.
async fn look(client: &mut Client, yaw: f32, pitch: f32) -> Outcome {
    let body = |out: &mut Vec<u8>| {
        out.extend_from_slice(&yaw.to_be_bytes());
        out.extend_from_slice(&pitch.to_be_bytes());
        out.push(1);
    };
    client.send(PlayIn::MovePlayerRot, body).await
}

/// Uses the attack key with a spear in the hand.
async fn jab(client: &mut Client) -> Outcome {
    let body = |out: &mut Vec<u8>| {
        out.varint(8);
        out.position(BlockPos::new(0, 0, 0));
        out.push(0);
        out.varint(0);
    };
    client.send(PlayIn::PlayerAction, body).await
}

/// Who was hurt, if the last packet reports damage of this kind.
fn hurt(client: &Client, id: i32, kind: &str) -> Option<i32> {
    let mut r = Reader::new(client.body());
    let wanted = client.data.registry_id("minecraft:damage_type", &format!("minecraft:{kind}"));
    let victim = (id == client.data.packets.play_out.damage_event).then(|| r.varint().ok())??;
    (r.varint().ok() == wanted).then_some(victim)
}

/// New velocity of the client itself, if the last packet sets it.
fn pushed(client: &Client, id: i32) -> Option<[f64; 3]> {
    let mut r = Reader::new(client.body());
    let own = id == client.data.packets.play_out.set_entity_motion && r.varint() == Ok(client.entity);
    own.then(|| r.low_precision_vec().ok())?
}

fn enchant(server: &mut Running, name: &str, all: &[(&str, i32)]) {
    all.iter().for_each(|(magic, level)| server.say(&format!("enchant {name} {magic} {level}")));
}

#[tokio::test(flavor = "multi_thread")]
async fn maces_smash_and_catch_the_fall() {
    let Some((data, path)) = data() else { return };
    let mut server = Running::start(&path, "mace", "difficulty=peaceful", "");
    server.say("gamerule spawn_mobs false");
    let ids = &data.packets.play_out;
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let [x, y, z] = anna.pos.unwrap_or_default();
        hold(&mut server, &mut anna, "mace", 1).await?;
        enchant(&mut server, "Anna", &[("density", 5), ("wind_burst", 1)]);
        server.say(&format!("summon iron_golem {x} {y} {z}"));
        let (golem, _) = meets(&mut anna, "iron_golem").await?;
        server.say(&format!("tp Anna {x} {} {z}", y + 22.0));
        anna.until("height", |c, _| c.pos.is_some_and(|pos| pos[1] > y + 21.0)).await?;
        rest(&mut anna, 1800).await;
        for step in 1..=18 {
            anna.walk_to([x, y + 22.0 - f64::from(step), z], 0.0, false)?;
        }
        anna.flush().await?;
        // Without the fall and density it would take more than ten hits.
        anna.send(PlayIn::Attack, |out| out.varint(golem)).await?;
        let mut seen = [false; 4];
        anna.until("smash", |c, id| {
            let caught = pushed(c, id).is_some_and(|[_, rise, _]| rise.abs() < 0.05);
            let mut r = Reader::new(c.body());
            seen[0] |= hurt(c, id, "mace_smash") == Some(golem);
            seen[1] |= id == ids.entity_event && r.i32() == Ok(golem) && r.u8() == Ok(3);
            seen[2] |= caught;
            // The wind lifts, and only after the fall was caught.
            seen[3] |= seen[2] && id == ids.explode;
            seen == [true; 4]
        })
        .await
        .map_err(|e| format!("{e}, seen: {seen:?}"))?;
        // From here it is only a short way down, too short to get hurt.
        let mut health = None;
        for step in 1..=20 {
            anna.walk_to([x, (y + 4.0 - f64::from(step) / 5.0).max(y), z], 0.0, step == 20)?;
        }
        anna.flush().await?;
        let _ = tokio::time::timeout(
            Duration::from_millis(500),
            anna.until("nothing", |c, id| {
                if id == ids.set_health {
                    health = Reader::new(c.body()).f32().ok();
                }
                false
            }),
        )
        .await;
        assert!(health.is_none_or(|health| health > 18.0), "The fall was not caught: {health:?}");
        Ok(())
    };
    check(run.await);
    server.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn spears_stab_lunge_and_charge() {
    let Some((data, path)) = data() else { return };
    let mut server = Running::start(&path, "spear", "difficulty=peaceful", "");
    server.say("gamerule spawn_mobs false");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let [x, y, z] = anna.pos.unwrap_or_default();
        hold(&mut server, &mut anna, "iron_spear", 1).await?;
        enchant(&mut server, "Anna", &[("lunge", 3)]);
        look(&mut anna, 0.0, 12.0).await?;
        rest(&mut anna, 1500).await;
        // One jab goes through both and carries its owner along.
        let mut cows = Vec::new();
        for away in [2.8, 4.2] {
            server.say(&format!("summon cow {x} {y} {}", z + away));
            cows.push(meets(&mut anna, "cow").await?.0);
        }
        jab(&mut anna).await?;
        let mut leap = None;
        anna.until("jab", |c, id| {
            if let Some(victim) = hurt(c, id, "spear") {
                cows.retain(|cow| *cow != victim);
            }
            leap = leap.or(pushed(c, id));
            cows.is_empty() && leap.is_some()
        })
        .await
        .map_err(|e| format!("{e}, left: {cows:?}, leap: {leap:?}"))?;
        let [side, rise, ahead] = leap.unwrap_or_default();
        assert!(side.abs() < 0.01 && rise.abs() < 0.01 && (ahead - 1.344).abs() < 0.01, "{leap:?}");

        // Standing still a lowered spear is harmless, running it is not.
        let start = [x + 30.0, y, z];
        server.say(&format!("tp Anna {} {y} {z}", start[0]));
        anna.until("new place", |c, _| c.pos == Some(start)).await?;
        // The golem must not wander off, and the spear passes over a fence.
        let [px, py, pz] = [start[0], y, z + 3.0].map(|v| v.floor() as i32);
        for [x1, z1, x2, z2] in [[-2, -2, 2, -2], [-2, 2, 2, 2], [-2, -1, -2, 1], [2, -1, 2, 1]] {
            server.say(&format!("fill {} {py} {} {} {py} {} oak_fence", px + x1, pz + z1, px + x2, pz + z2));
        }
        server.say(&format!("summon iron_golem {} {y} {}", start[0], z + 3.0));
        let (golem, _) = meets(&mut anna, "iron_golem").await?;
        cast(&mut anna, 0.0, 0.0).await?;
        let mut early = false;
        let quiet = anna.until("nothing", |c, id| {
            early |= hurt(c, id, "spear") == Some(golem);
            false
        });
        let _ = tokio::time::timeout(Duration::from_millis(900), quiet).await;
        assert!(!early, "A resting spear must not injure");
        release(&mut anna).await?;
        server.say(&format!("tp Anna {} {y} {}", start[0], z - 8.0));
        anna.until("run-up", |c, _| c.pos.is_some_and(|pos| pos[2] < z - 7.0)).await?;
        cast(&mut anna, 0.0, 0.0).await?;
        rest(&mut anna, 700).await;
        let mut hit = false;
        for step in 1..=24 {
            anna.walk_to([start[0], y, z - 8.0 + 0.4 * f64::from(step)], 0.0, true)?;
            anna.flush().await?;
            let watch = anna.until("nothing", |c, id| {
                hit |= hurt(c, id, "spear") == Some(golem);
                false
            });
            let _ = tokio::time::timeout(Duration::from_millis(50), watch).await;
            if hit {
                return Ok(());
            }
        }
        Err("The charge hit nobody".to_owned())
    };
    check(run.await);
    server.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn enchantments_guard_repair_and_carry() {
    let Some((data, path)) = data() else { return };
    let mut server = Running::start(&path, "magic", "difficulty=normal", "");
    server.say("gamerule spawn_mobs false");
    server.say("gamerule random_tick_speed 0");
    let ids = &data.packets.play_out;
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let mut ben = server.join(data, "Ben").await?;
        let [x, y, z] = anna.pos.unwrap_or_default();
        // Breach goes through armor, thorns strike back.
        hold(&mut server, &mut anna, "diamond_chestplate", 1).await?;
        enchant(&mut server, "Anna", &[("thorns", 7)]);
        rest(&mut anna, 200).await;
        cast(&mut anna, 0.0, 0.0).await?;
        hold(&mut server, &mut ben, "mace", 1).await?;
        enchant(&mut server, "Ben", &[("breach", 4)]);
        server.say("tp Ben Anna");
        rest(&mut ben, 2500).await;
        ben.send(PlayIn::Attack, |out| out.varint(anna.entity)).await?;
        let me = ben.entity;
        ben.until("thorns", |c, id| hurt(c, id, "thorns") == Some(me)).await?;
        anna.until("6 damage", |c, id| id == ids.set_health && Reader::new(c.body()).f32() == Ok(14.0)).await?;
        server.say(&format!("tp Ben {} {y} {z}", x + 40.0));

        // Frost walker freezes water, and the ice thaws.
        let [bx, by, bz] = [x, y, z].map(|v| v.floor() as i32);
        let pond = BlockPos::new(bx + 3, by - 1, bz);
        server.say(&format!("fill {} {} {} {} {} {} water", bx + 2, by - 1, bz - 1, bx + 4, by - 1, bz + 1));
        sees(&mut anna, pond, "water").await?;
        hold(&mut server, &mut anna, "iron_boots", 1).await?;
        enchant(&mut server, "Anna", &[("frost_walker", 2), ("soul_speed", 3)]);
        rest(&mut anna, 200).await;
        cast(&mut anna, 0.0, 0.0).await?;
        rest(&mut anna, 100).await;
        anna.walk_to([x + 0.7, y, z], 0.0, true)?;
        anna.walk_to([x + 1.2, y, z], 0.0, true)?;
        anna.flush().await?;
        sees(&mut anna, pond, "frosted_ice").await?;
        sees(&mut anna, pond, "frosted_ice[age=1]").await?;

        // Soul speed makes faster on soul sand.
        server.say(&format!("setblock {} {} {bz} soul_soil", (x + 1.2).floor(), by - 1));
        let haste = (0.0405f64 + 0.0105 * 2.0).to_be_bytes();
        anna.until("haste", |c, id| id == ids.update_attributes && c.body().windows(8).any(|w| w == haste)).await?;

        // Beef would end up in the hand meant for the bottle.
        server.say("gamerule mob_drops false");
        // Mending turns experience into durability: the second component is the damage.
        hold(&mut server, &mut anna, "iron_sword", 1).await?;
        enchant(&mut server, "Anna", &[("mending", 1), ("sharpness", 50)]);
        rest(&mut anna, 1000).await;
        let components = |c: &Client, id: i32| {
            let mut r = Reader::new(c.body());
            let slot = (id == ids.container_set_slot)
                .then(|| Some((r.varint().ok()?, r.varint().ok()?, r.i16().ok()?, r.varint().ok()?, r.varint().ok()?)));
            let (.., item) = slot??;
            (Some(item) == data.item_id("iron_sword")).then(|| r.varint().ok())?
        };
        let near = anna.pos.unwrap_or_default();
        server.say(&format!("summon cow {} {y} {}", near[0], near[2] + 1.5));
        let (cow, _) = meets(&mut anna, "cow").await?;
        anna.send(PlayIn::Attack, |out| out.varint(cow)).await?;
        anna.until("worn", |c, id| components(c, id) == Some(2)).await?;
        // The sword moves to the off hand, a bottle bursts at the feet.
        anna.send(PlayIn::PlayerAction, |out| {
            out.varint(7);
            out.position(BlockPos::new(0, 0, 0));
            out.push(0);
            out.varint(0);
        })
        .await?;
        anna.until("swapped", |c, id| components(c, id) == Some(2)).await?;
        server.say("give Anna experience_bottle 1");
        rest(&mut anna, 300).await;
        cast(&mut anna, 0.0, 90.0).await?;
        anna.until("mended", |c, id| components(c, id) == Some(1)).await?;
        Ok(())
    };
    check(run.await);
    server.stop();
}

/// Who holds the leash of this entity from now on, if the last packet says so. 0 = nobody
fn tied(client: &Client, id: i32, led: i32) -> Option<i32> {
    let mut r = Reader::new(client.body());
    let own = id == client.data.packets.play_out.set_entity_link && r.i32() == Ok(led);
    own.then(|| r.i32().ok())?
}

/// Boats hang on a leash like animals do and do not get past bubble columns.
#[tokio::test(flavor = "multi_thread")]
async fn boats_are_leashed_and_caught_by_bubbles() {
    let Some((data, path)) = data() else { return };
    let mut server = Running::start(&path, "harbor", "difficulty=peaceful", "");
    server.say("gamerule spawn_mobs false");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let me = anna.entity;
        let [x, y, z] = anna.pos.unwrap_or_default();
        let [bx, by, bz] = [x, y, z].map(|v| v.floor() as i32);

        // A tank with a column rising in the middle. Soul sand throws boats up, magma drags them down.
        server.say(&format!("fill {} {by} {} {} {} {} glass", bx + 8, bz - 2, bx + 12, by + 3, bz + 2));
        server.say(&format!("fill {} {by} {} {} {} {} water", bx + 9, bz - 1, bx + 11, by + 3, bz + 1));
        for (ground, drag, tips) in [("soul_sand", false, 72), ("magma_block", true, 71)] {
            server.say(&format!("setblock {} {} {bz} {ground}", bx + 10, by - 1));
            let top = BlockPos::new(bx + 10, by + 3, bz);
            sees(&mut anna, top, &format!("bubble_column[drag={drag}]")).await?;
            server.say(&format!("summon oak_boat {} {} {}", bx as f64 + 10.5, by as f64 + 3.5, bz as f64 + 0.5));
            let (boat, _) = meets(&mut anna, "oak_boat").await?;
            event(&mut anna, boat, tips).await?;
        }
        server.say(&format!("setblock {} {} {bz} stone", bx + 10, by - 1));
        sees(&mut anna, BlockPos::new(bx + 10, by + 3, bz), "water").await?;

        // The leash pulls the boat along and snaps when it gets too long.
        server.say(&format!("summon birch_boat {x} {y} {}", z + 2.0));
        let (boat, start) = meets(&mut anna, "birch_boat").await?;
        hold(&mut server, &mut anna, "lead", 1).await?;
        touch(&mut anna, boat).await?;
        anna.until("leash", |c, id| tied(c, id, boat) == Some(me)).await?;
        server.say(&format!("tp Anna {x} {y} {}", start[2] - 9.0));
        let sync = data.packets.play_out.entity_position_sync;
        anna.until("tow", |c, id| {
            let mut r = Reader::new(c.body());
            let own = id == sync && r.varint() == Ok(boat) && r.varint().is_ok() && r.f64().is_ok() && r.f64().is_ok();
            own && r.f64().is_ok_and(|now| now < start[2] - 1.0)
        })
        .await?;
        server.say(&format!("tp Anna {x} {y} {}", z - 40.0));
        anna.until("snap", |c, id| tied(c, id, boat) == Some(0)).await?;

        // On a fence it stays put over a restart.
        server.say(&format!("tp Anna {x} {y} {z}"));
        server.say(&format!("setblock {bx} {by} {} oak_fence", bz - 3));
        server.say(&format!("summon cherry_boat {} {y} {}", x + 2.0, z - 2.0));
        let (boat, _) = meets(&mut anna, "cherry_boat").await?;
        hold(&mut server, &mut anna, "lead", 1).await?;
        touch(&mut anna, boat).await?;
        anna.until("leash", |c, id| tied(c, id, boat) == Some(me)).await?;
        anna.use_on(BlockPos::new(bx, by, bz - 3))?;
        anna.flush().await?;
        anna.until("knot", |c, id| tied(c, id, boat).is_some_and(|holder| holder != me && holder != 0)).await
    };
    check(run.await);
    let mut server = server.restart();
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let mut boat = None;
        anna.until("tied boat", |c, id| {
            boat = boat.or(appeared(c, id, "cherry_boat"));
            boat.is_some_and(|(boat, _)| tied(c, id, boat).is_some_and(|holder| holder != 0))
        })
        .await
    };
    check(run.await);
    server.stop();
}

/// Value of a metadata field of this entity, if the last packet contains it as the first of its kind.
fn shows(client: &Client, id: i32, entity: i32, name: &str, value: &[u8]) -> bool {
    let mut r = Reader::new(client.body());
    let Some((index, form)) = client.data.field(name) else { return false };
    let mut wanted = vec![index];
    wanted.varint(form);
    wanted.extend_from_slice(value);
    id == client.data.packets.play_out.set_entity_data
        && r.varint() == Ok(entity)
        && client.body().windows(wanted.len()).any(|part| part == wanted)
}

/// A bolt ignites, charges, cleans and transforms.
#[tokio::test(flavor = "multi_thread")]
async fn lightning_changes_blocks_and_creatures() {
    let Some((data, path)) = data() else { return };
    let mut server = Running::start(&path, "bolts", QUIET, "");
    server.say("gamerule spawn_mobs false");
    server.say("gamerule random_tick_speed 0");
    server.say("time set midnight");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let [x, y, z] = anna.pos.unwrap_or_default();
        let [bx, by, bz] = [x, y, z].map(|v| v.floor() as i32);
        server.say("gamemode creative Anna");

        let spot = BlockPos::new(bx + 8, by, bz);
        server.say(&format!("summon lightning_bolt {} {y} {}", x + 8.0, z));
        sees(&mut anna, spot, "fire").await?;

        let rod = BlockPos::new(bx - 8, by, bz);
        server.say(&format!("setblock {} {by} {bz} lightning_rod", rod.x));
        server.say(&format!("summon lightning_bolt {} {} {}", f64::from(rod.x) + 0.5, y + 1.0, f64::from(bz) + 0.5));
        sees(&mut anna, rod, "lightning_rod[facing=up,powered=true]").await?;
        sees(&mut anna, rod, "lightning_rod[facing=up,powered=false]").await?;

        let copper = BlockPos::new(bx - 16, by, bz);
        server.say(&format!("setblock {} {by} {bz} oxidized_copper", copper.x));
        server.say(&format!("summon lightning_bolt {} {} {}", f64::from(copper.x) + 0.5, y + 1.0, f64::from(bz) + 0.5));
        sees(&mut anna, copper, "copper_block").await?;

        for (step, (before, after)) in [("pig", "zombified_piglin"), ("villager", "witch")].iter().enumerate() {
            let at = format!("{} {y} {}", x + 8.0, z + 10.0 + 10.0 * step as f64);
            server.say(&format!("summon {before} {at}"));
            meets(&mut anna, before).await?;
            server.say(&format!("summon lightning_bolt {at}"));
            meets(&mut anna, after).await?;
        }
        for (step, (kind, field, value)) in
            [("creeper", "Creeper.DATA_IS_POWERED", 1), ("mooshroom", "MushroomCow.DATA_TYPE", 1)].iter().enumerate()
        {
            let at = format!("{} {y} {}", x - 8.0, z + 10.0 + 10.0 * step as f64);
            server.say(&format!("summon {kind} {at}"));
            let (one, _) = meets(&mut anna, kind).await?;
            server.say(&format!("summon lightning_bolt {at}"));
            anna.until(field, |c, id| shows(c, id, one, field, &[*value])).await?;
        }
        Ok(())
    };
    check(run.await);
    server.stop();
}

/// During a thunderstorm lightning strikes on its own and seeks out the rod.
#[tokio::test(flavor = "multi_thread")]
async fn thunderstorms_strike_lightning_rods() {
    let Some((data, path)) = data() else { return };
    let mut server =
        Running::start(&path, "storm", "difficulty=peaceful\nview-distance=12\nsimulation-distance=12", "");
    server.say("gamerule spawn_mobs false");
    server.say("gamerule random_tick_speed 0");
    let run = async {
        let mut anna = Client::join(data, &server.addr, "Anna", 12).await?;
        anna.until("spawn", |c, _| c.pos.is_some()).await?;
        let [x, y, z] = anna.pos.unwrap_or_default().map(|v| v.floor() as i32);
        let rod = BlockPos::new(x + 5, y, z);
        server.say(&format!("setblock {} {y} {z} lightning_rod", rod.x));
        server.say("weather thunder");
        // One bolt in twelve seconds on average
        for _ in 0..12 {
            if sees(&mut anna, rod, "lightning_rod[facing=up,powered=true]").await.is_ok() {
                return Ok(());
            }
        }
        Err("No lightning in two minutes".to_owned())
    };
    check(run.await);
    server.stop();
}

/// Copper goes through all stages, waxed copper stays as it is.
#[tokio::test(flavor = "multi_thread")]
async fn copper_ages_unless_waxed() {
    let Some((data, path)) = data() else { return };
    let mut server = Running::start(&path, "copper", "gamemode=creative\ndifficulty=peaceful", "");
    server.say("gamerule random_tick_speed 0");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let [x, y, z] = anna.pos.unwrap_or_default().map(|v| v.floor() as i32);
        let block = BlockPos::new(x + 10, y, z);
        let waxed = BlockPos::new(x + 11, y, z);
        server.say(&format!("setblock {} {y} {z} cut_copper_stairs[facing=east]", block.x));
        server.say(&format!("setblock {} {y} {z} waxed_copper_block", waxed.x));
        sees(&mut anna, waxed, "waxed_copper_block").await?;
        server.say("gamerule random_tick_speed 2000");
        for stage in ["exposed", "weathered", "oxidized"] {
            // Aging is a matter of chance: a stage takes two or three seconds on average, but at times over ten.
            let stairs = format!("{stage}_cut_copper_stairs[facing=east]");
            let mut outcome = sees(&mut anna, block, &stairs).await;
            for _ in 0..3 {
                if outcome.is_err() {
                    outcome = sees(&mut anna, block, &stairs).await;
                }
            }
            outcome?;
        }
        server.say(&format!("setblock {} {y} {z} waxed_copper_block", waxed.x));
        Ok(())
    };
    check(run.await);
    server.wait_for("That block is already there");
    server.stop();
}

/// Some piglins carry a spear. They lower it and hurt by running.
#[tokio::test(flavor = "multi_thread")]
async fn monsters_charge_with_spears() {
    let Some((data, path)) = data() else { return };
    let mut server = Running::start(&path, "lancer", QUIET, "");
    server.say("gamerule spawn_mobs false");
    server.say("time set midnight");
    let ids = &data.packets.play_out;
    let spear = data.item_id("golden_spear").expect("golden spear");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let [x, y, z] = anna.pos.unwrap_or_default();
        server.say("gamemode creative Anna");
        let mut lancer = None;
        for _ in 0..150 {
            server.say(&format!("summon piglin {x} {y} {}", z + 12.0));
            let (piglin, _) = meets(&mut anna, "piglin").await?;
            let mut armed = false;
            anna.until("weapon", |c, id| {
                let mut r = Reader::new(c.body());
                let own = id == ids.set_equipment && r.varint() == Ok(piglin);
                // Slot, amount, item
                armed = own && r.u8().is_ok() && r.varint().is_ok() && r.varint() == Ok(spear);
                own
            })
            .await?;
            if armed {
                lancer = Some(piglin);
                break;
            }
            server.say("kill piglin");
        }
        let lancer = lancer.ok_or("No piglin has a spear")?;
        server.say("gamemode survival Anna");
        let flags = "LivingEntity.DATA_LIVING_ENTITY_FLAGS";
        anna.until("lowered spear", |c, id| shows(c, id, lancer, flags, &[1])).await?;
        let me = anna.entity;
        anna.until("charge", |c, id| hurt(c, id, "spear") == Some(me)).await
    };
    check(run.await);
    server.stop();
}

/// Remembers every block change a client hears about.
#[derive(Default)]
struct Watch {
    seen: std::collections::HashMap<[i32; 3], u16>,
}

impl Watch {
    fn note(&mut self, client: &Client, id: i32) {
        let ids = &client.data.packets.play_out;
        let mut r = Reader::new(client.body());
        if id == ids.block_update {
            if let (Ok(pos), Ok(state)) = (r.position(), r.varint()) {
                self.seen.insert([pos.x, pos.y, pos.z], state as u16);
            }
        } else if id == ids.section_blocks_update {
            let (Ok(at), Ok(count)) = (r.i64(), r.varint()) else { return };
            let corner = [(at >> 42) as i32, (at << 44 >> 44) as i32, (at << 22 >> 42) as i32].map(|v| v * 16);
            for entry in (0..count).map_while(|_| r.varlong().ok()) {
                let [x, z, y] = [8, 4, 0].map(|shift| (entry >> shift) as i32 & 15);
                self.seen.insert([corner[0] + x, corner[1] + y, corner[2] + z], (entry >> 12) as u16);
            }
        }
    }

    /// Waits until the block here looks like this. Properties that are not named do not matter.
    async fn sees(&mut self, client: &mut Client, [x, y, z]: [i32; 3], block: &str) -> Outcome {
        let data = client.data;
        let (name, props) = block.split_once('[').unwrap_or((block, "]"));
        let props: Vec<(&str, &str)> =
            props.trim_end_matches(']').split(',').filter_map(|prop| prop.split_once('=')).collect();
        let fits = |seen: &Self| {
            seen.seen.get(&[x, y, z]).is_some_and(|state| {
                data.block(*state).short_name() == name
                    && props.iter().all(|(name, value)| data.prop(*state, name) == Some(value))
            })
        };
        if fits(self) {
            return Ok(());
        }
        let outcome = client
            .until(&format!("{block} at {x} {y} {z}"), |c, id| {
                self.note(c, id);
                fits(self)
            })
            .await;
        let last = self.seen.get(&[x, y, z]).map(|state| data.describe(*state));
        outcome.map_err(|e| format!("{e}, last seen {last:?}"))
    }
}

/// Flat ground is at -61, everything stands on it.
const FLOOR: i32 = -60;

#[tokio::test(flavor = "multi_thread")]
async fn hoppers_feed_machines() {
    let Some((data, path)) = data() else { return };
    let server = Running::start(&path, "machines", "gamemode=creative\ndifficulty=peaceful", "");
    let mut rcon = Rcon::connect(&server.rcon, "secret").expect("RCON");
    let run = async {
        let mut set = |x: i32, y: i32, z: i32, block: &str| {
            rcon.run(&format!("setblock {x} {y} {z} {block}")).map(drop).map_err(|e| e.to_string())
        };
        let mut anna = server.join(data, "Anna").await?;
        let mut watch = Watch::default();
        // Anna stands on a hopper between panes of glass and drops things into it.
        set(8, FLOOR, 8, "hopper[facing=east]")?;
        for y in [FLOOR + 1, FLOOR + 2] {
            for (x, z) in [(7, 8), (9, 8), (8, 7), (8, 9)] {
                set(x, y, z, "glass")?;
            }
        }
        let mut admin = Rcon::connect(&server.rcon, "secret").map_err(|e| e.to_string())?;
        admin.run("tp Anna 8.5 -59.3 8.5").map_err(|e| e.to_string())?;
        anna.until("hopper", |c, _| c.pos == Some([8.5, -59.3, 8.5])).await?;
        let (machine, beyond) = ([9, FLOOR, 8], [10, FLOOR, 8]);
        let lever = |on: bool| format!("lever[face=floor,facing=north,powered={on}]");

        // A crafter turns a log into planks, the barrel behind it takes them.
        set(9, FLOOR, 8, "crafter[orientation=east_up]")?;
        set(10, FLOOR, 8, "barrel")?;
        set(9, FLOOR, 7, "comparator[facing=south]")?;
        set(11, FLOOR, 8, "comparator[facing=west]")?;
        anna.creative_slot(-1, data.item_id("oak_log").ok_or("log")?, 1)?;
        anna.flush().await?;
        watch.sees(&mut anna, [9, FLOOR, 7], "comparator[powered=true]").await?;
        set(9, FLOOR, 9, &lever(true))?;
        watch.sees(&mut anna, machine, "crafter[crafting=true,triggered=true]").await?;
        watch.sees(&mut anna, [11, FLOOR, 8], "comparator[powered=true]").await?;
        watch.sees(&mut anna, [9, FLOOR, 7], "comparator[powered=false]").await?;
        watch.sees(&mut anna, machine, "crafter[crafting=false]").await?;
        set(9, FLOOR, 9, "air")?;

        // A dropper passes on into the barrel, the comparator starts anew.
        set(10, FLOOR, 8, "air")?;
        set(10, FLOOR, 8, "barrel")?;
        watch.sees(&mut anna, [11, FLOOR, 8], "comparator[powered=false]").await?;
        set(9, FLOOR, 8, "dropper[facing=east]")?;
        anna.creative_slot(-1, data.item_id("dirt").ok_or("dirt")?, 1)?;
        anna.flush().await?;
        watch.sees(&mut anna, [9, FLOOR, 7], "comparator[powered=true]").await?;
        set(9, FLOOR, 9, &lever(true))?;
        watch.sees(&mut anna, [11, FLOOR, 8], "comparator[powered=true]").await?;
        set(9, FLOOR, 9, "air")?;
        set(10, FLOOR, 8, "air")?;
        set(11, FLOOR, 8, "air")?;

        // Dispensers: each item with what it leaves in front, a second pulse for the bucket
        let mut load = async |anna: &mut Client, watch: &mut Watch, item: &str| -> Outcome {
            for block in ["air", "dispenser[facing=east]"] {
                set(9, FLOOR, 8, block)?;
            }
            watch.sees(anna, [9, FLOOR, 7], "comparator[powered=false]").await?;
            anna.creative_slot(-1, data.item_id(item).ok_or(item)?, 1)?;
            anna.flush().await?;
            watch.sees(anna, [9, FLOOR, 7], "comparator[powered=true]").await?;
            watch.seen.remove(&beyond);
            set(9, FLOOR, 9, "air")?;
            set(9, FLOOR, 9, &lever(true))
        };
        load(&mut anna, &mut watch, "water_bucket").await?;
        watch.sees(&mut anna, beyond, "water[level=0]").await?;
        admin.run("setblock 9 -60 9 air").map_err(|e| e.to_string())?;
        admin.run("setblock 9 -60 9 lever[face=floor,facing=north,powered=true]").map_err(|e| e.to_string())?;
        watch.sees(&mut anna, beyond, "air").await?;
        // The fire charge must not burn the target down.
        admin.run("gamerule fire_spread_radius_around_player 0").map_err(|e| e.to_string())?;
        for shot in ["arrow", "snowball", "fire_charge", "wind_charge"] {
            admin.run("setblock 12 -60 8 target").map_err(|e| e.to_string())?;
            load(&mut anna, &mut watch, shot).await?;
            watch.seen.remove(&[12, FLOOR, 8]);
            let hit = anna
                .until("target", |c, id| {
                    watch.note(c, id);
                    let state = watch.seen.get(&[12, FLOOR, 8]);
                    state.is_some_and(|s| data.prop(*s, "power").is_some_and(|p| p != "0"))
                })
                .await;
            hit.map_err(|e| format!("{shot}: {e}"))?;
            watch.sees(&mut anna, [12, FLOOR, 8], "target[power=0]").await?;
        }
        load(&mut anna, &mut watch, "tnt").await?;
        meets(&mut anna, "tnt").await?;
        Ok(())
    };
    check(run.await);
}

#[tokio::test(flavor = "multi_thread")]
async fn hoppers_fill_special_containers() {
    let Some((data, path)) = data() else { return };
    let server = Running::start(&path, "vessels", "gamemode=creative\ndifficulty=peaceful", "");
    let mut rcon = Rcon::connect(&server.rcon, "secret").expect("RCON");
    let run = async {
        let mut set = |x: i32, y: i32, z: i32, block: &str| {
            rcon.run(&format!("setblock {x} {y} {z} {block}")).map(drop).map_err(|e| e.to_string())
        };
        let mut anna = server.join(data, "Anna").await?;
        let mut watch = Watch::default();
        set(8, FLOOR, 8, "hopper[facing=east]")?;
        for y in [FLOOR + 1, FLOOR + 2] {
            for (x, z) in [(7, 8), (9, 8), (8, 7), (8, 9)] {
                set(x, y, z, "glass")?;
            }
        }
        let mut admin = Rcon::connect(&server.rcon, "secret").map_err(|e| e.to_string())?;
        admin.run("tp Anna 8.5 -59.3 8.5").map_err(|e| e.to_string())?;
        anna.until("hopper", |c, _| c.pos == Some([8.5, -59.3, 8.5])).await?;
        set(10, FLOOR, 8, "comparator[facing=west]")?;
        for (machine, item) in [
            ("jukebox", "music_disc_cat"),
            ("chiseled_bookshelf[facing=south]", "book"),
            ("decorated_pot", "stone"),
            ("furnace[facing=south]", "coal"),
            ("chest[facing=south]", "stone"),
            ("shulker_box[facing=up]", "stone"),
        ] {
            set(9, FLOOR, 8, "air")?;
            set(9, FLOOR, 8, machine)?;
            anna.creative_slot(-1, data.item_id(item).ok_or(item)?, 1)?;
            anna.flush().await?;
            watch
                .sees(&mut anna, [10, FLOOR, 8], "comparator[powered=true]")
                .await
                .map_err(|e| format!("{machine}: {e}"))?;
            match machine {
                "jukebox" => watch.sees(&mut anna, [9, FLOOR, 8], "jukebox[has_record=true]").await?,
                m if m.starts_with("chiseled") => {
                    watch.sees(&mut anna, [9, FLOOR, 8], "chiseled_bookshelf[slot_0_occupied=true]").await?;
                }
                _ => {}
            }
            set(9, FLOOR, 8, "air")?;
            watch.sees(&mut anna, [10, FLOOR, 8], "comparator[powered=false]").await?;
        }

        // Out of the chest into the hopper below it, and from there into a barrel
        set(9, FLOOR, 8, "chest[facing=south]")?;
        set(10, FLOOR, 8, "air")?;
        set(9, FLOOR - 1, 8, "hopper[facing=east]")?;
        set(10, FLOOR - 1, 8, "barrel")?;
        set(11, FLOOR - 1, 8, "comparator[facing=west]")?;
        anna.creative_slot(-1, data.item_id("stone").ok_or("stone")?, 1)?;
        anna.flush().await?;
        watch.sees(&mut anna, [11, FLOOR - 1, 8], "comparator[powered=true]").await?;

        // A full row of shelves swaps with the hotbar, a locked slot of a crafter counts as filled.
        for x in 3..6 {
            set(x, FLOOR, 5, "oak_shelf[facing=south]")?;
            set(x, FLOOR, 4, "redstone_block")?;
        }
        watch.sees(&mut anna, [3, FLOOR, 5], "oak_shelf[powered=true,side_chain=left]").await?;
        admin.run("tp Anna 4.5 -60 7.5").map_err(|e| e.to_string())?;
        anna.until("shelf", |c, _| c.pos == Some([4.5, -60.0, 7.5])).await?;
        anna.creative_slot(36, data.item_id("diamond").ok_or("diamond")?, 7)?;
        anna.use_side(BlockPos::new(4, FLOOR, 5), 3)?;
        anna.flush().await?;
        let ids = &data.packets.play_out;
        anna.until("empty slot", |c, id| {
            let mut r = Reader::new(c.body());
            // Window, state, slot, no items
            id == ids.container_set_slot
                && r.varint() == Ok(0)
                && r.varint().is_ok()
                && r.i16() == Ok(36)
                && r.varint() == Ok(0)
        })
        .await?;
        set(4, FLOOR, 9, "crafter[orientation=north_up]")?;
        set(5, FLOOR, 9, "comparator[facing=west]")?;
        anna.use_on(BlockPos::new(4, FLOOR, 9))?;
        anna.flush().await?;
        let mut window = 0;
        anna.until("crafter", |c, id| {
            window = Reader::new(c.body()).varint().unwrap_or(0);
            id == ids.open_screen
        })
        .await?;
        anna.send(PlayIn::ContainerSlotStateChanged, |out| {
            out.varint(4);
            out.varint(window);
            out.boolean(false);
        })
        .await?;
        watch.sees(&mut anna, [5, FLOOR, 9], "comparator[powered=true]").await?;

        // An item in a frame behind a solid block
        set(4, FLOOR, 11, "stone")?;
        set(5, FLOOR, 11, "comparator[facing=west]")?;
        anna.creative_slot(36, data.item_id("item_frame").ok_or("frame")?, 1)?;
        anna.use_side(BlockPos::new(4, FLOOR, 11), 4)?;
        anna.flush().await?;
        let (frame, _) = meets(&mut anna, "item_frame").await?;
        anna.creative_slot(36, data.item_id("clock").ok_or("clock")?, 1)?;
        anna.flush().await?;
        anna.send(PlayIn::Interact, |out| {
            out.varint(frame);
            out.varint(0);
            out.low_precision_vec(0.0, 0.0, 0.0);
            out.boolean(false);
        })
        .await?;
        anna.flush().await?;
        watch.sees(&mut anna, [5, FLOOR, 11], "comparator[powered=true]").await
    };
    check(run.await);
}

#[tokio::test(flavor = "multi_thread")]
async fn players_operate_redstone() {
    let Some((data, path)) = data() else { return };
    let server = Running::start(&path, "redstone", "gamemode=creative\ndifficulty=peaceful", "");
    let mut rcon = Rcon::connect(&server.rcon, "secret").expect("RCON");
    let run = async {
        let mut run = |line: &str| rcon.run(line).map(drop).map_err(|e| e.to_string());
        let mut anna = server.join(data, "Anna").await?;
        let mut watch = Watch::default();
        run("time set noon")?;
        run("tp Anna 8.5 -60 8.5")?;
        anna.until("place", |c, _| c.pos == Some([8.5, -60.0, 8.5])).await?;

        // By hand: every click with what it makes of the block
        let spot = BlockPos::new(10, FLOOR, 8);
        let cross = "redstone_wire[north=side,south=side,west=side,east=side]";
        let dot = "redstone_wire[north=none,south=none,west=none,east=none]";
        for (block, stages) in [
            ("repeater", vec!["repeater[delay=2]", "repeater[delay=3]", "repeater[delay=4]", "repeater[delay=1]"]),
            ("comparator", vec!["comparator[mode=subtract]", "comparator[mode=compare]"]),
            ("note_block", vec!["note_block[note=1]", "note_block[note=2]"]),
            ("daylight_detector", vec!["daylight_detector[inverted=true]", "daylight_detector[inverted=false]"]),
            (cross, vec![dot, cross]),
            ("oak_button[face=floor]", vec!["oak_button[powered=true]", "oak_button[powered=false]"]),
        ] {
            run(&format!("setblock 10 -60 8 {block}"))?;
            for (i, stage) in stages.iter().enumerate() {
                // The button comes back out by itself.
                if i == 0 || !block.contains("button") {
                    anna.use_on(spot)?;
                    anna.flush().await?;
                }
                watch.sees(&mut anna, [10, FLOOR, 8], stage).await?;
            }
        }
        run("setblock 10 -60 8 daylight_detector")?;
        watch.sees(&mut anna, [10, FLOOR, 8], "daylight_detector[power=15]").await?;

        // Whoever looks into a trapped chest gives a signal.
        run("setblock 10 -60 9 redstone_lamp")?;
        run("setblock 10 -60 8 trapped_chest")?;
        watch.sees(&mut anna, [10, FLOOR, 9], "redstone_lamp[lit=false]").await.or(Ok::<_, String>(()))?;
        anna.use_on(spot)?;
        anna.flush().await?;
        watch.sees(&mut anna, [10, FLOOR, 9], "redstone_lamp[lit=true]").await?;
        run("setblock 10 -60 8 air")?;
        watch.sees(&mut anna, [10, FLOOR, 9], "redstone_lamp[lit=false]").await?;

        // Items on a shelf and books in a bookshelf
        run("setblock 10 -60 8 chiseled_bookshelf[facing=north]")?;
        anna.creative_slot(36, data.item_id("book").ok_or("book")?, 1)?;
        anna.use_side(spot, 2)?;
        anna.flush().await?;
        watch.sees(&mut anna, [10, FLOOR, 8], "chiseled_bookshelf[slot_1_occupied=true]").await?;
        anna.creative_slot(36, 0, 0)?;
        anna.use_side(spot, 2)?;
        anna.flush().await?;
        watch.sees(&mut anna, [10, FLOOR, 8], "chiseled_bookshelf[slot_1_occupied=false]").await?;

        // Plates, a sensor that hears the lever and a cart on a detector rail
        run("setblock 6 -60 8 heavy_weighted_pressure_plate")?;
        run("setblock 6 -60 12 stone_pressure_plate")?;
        run("tp Anna 6.5 -60 12.5")?;
        watch.sees(&mut anna, [6, FLOOR, 12], "stone_pressure_plate[powered=true]").await?;
        run("tp Anna 6.5 -60 8.5")?;
        watch.sees(&mut anna, [6, FLOOR, 8], "heavy_weighted_pressure_plate[power=1]").await?;
        watch.sees(&mut anna, [6, FLOOR, 12], "stone_pressure_plate[powered=false]").await?;
        run("setblock 6 -60 4 sculk_sensor")?;
        run("setblock 6 -60 6 lever[face=floor]")?;
        anna.creative_slot(36, 0, 0)?;
        // First it hears Anna arrive on the plate, then it rests.
        tokio::time::sleep(Duration::from_secs(4)).await;
        anna.use_on(BlockPos::new(6, FLOOR, 6))?;
        anna.flush().await?;
        watch.sees(&mut anna, [6, FLOOR, 4], "sculk_sensor[sculk_sensor_phase=active,power=12]").await?;
        watch.sees(&mut anna, [6, FLOOR, 4], "sculk_sensor[sculk_sensor_phase=inactive,power=0]").await?;
        run("setblock 8 -60 8 detector_rail[shape=north_south]")?;
        anna.creative_slot(36, data.item_id("chest_minecart").ok_or("cart")?, 1)?;
        anna.use_on(BlockPos::new(8, FLOOR, 8))?;
        anna.flush().await?;
        watch.sees(&mut anna, [8, FLOOR, 8], "detector_rail[powered=true]").await?;

        // An activator rail lights the TNT in a cart.
        run("setblock 7 -60 6 redstone_block")?;
        run("setblock 8 -60 6 activator_rail[shape=north_south]")?;
        watch.sees(&mut anna, [8, FLOOR, 6], "activator_rail[powered=true]").await?;
        anna.creative_slot(36, data.item_id("tnt_minecart").ok_or("cart")?, 1)?;
        anna.use_on(BlockPos::new(8, FLOOR, 6))?;
        anna.flush().await?;
        let ids = &data.packets.play_out;
        anna.until("fuse", |c, id| id == ids.entity_event && c.body().get(4) == Some(&10)).await?;
        watch.seen.clear();
        watch.sees(&mut anna, [8, FLOOR, 6], "air").await
    };
    check(run.await);
}

#[tokio::test(flavor = "multi_thread")]
async fn pistons_take_players_along() {
    let Some((data, path)) = data() else { return };
    let server = Running::start(&path, "pistons", "gamemode=creative\ndifficulty=peaceful", "");
    let mut rcon = Rcon::connect(&server.rcon, "secret").expect("RCON");
    let run = async {
        let mut run = |line: &str| rcon.run(line).map(drop).map_err(|e| e.to_string());
        let mut anna = server.join(data, "Anna").await?;
        let mut watch = Watch::default();
        run("setblock 8 -60 8 piston[facing=east]")?;
        run("setblock 9 -60 8 gold_block")?;
        run("summon pig 10.5 -60 8.5")?;
        let (pig, at) = meets(&mut anna, "pig").await?;
        run("setblock 7 -60 8 redstone_block")?;
        let ids = &data.packets.play_out;
        // The client plays the movement itself as soon as it hears of it.
        anna.until("piston", |c, id| {
            watch.note(c, id);
            id == ids.block_event
        })
        .await?;
        let moved = |c: &Client, id: i32| {
            let mut r = Reader::new(c.body());
            id != ids.add_entity && r.varint() == Ok(pig)
        };
        assert!(at[0] < 11.0);
        anna.until("pig", |c, id| {
            watch.note(c, id);
            moved(c, id)
        })
        .await?;
        watch.sees(&mut anna, [10, FLOOR, 8], "gold_block").await?;
        watch.sees(&mut anna, [9, FLOOR, 8], "piston_head[facing=east]").await?;
        run("setblock 7 -60 8 air")?;
        watch.sees(&mut anna, [9, FLOOR, 8], "air").await?;
        watch.sees(&mut anna, [8, FLOOR, 8], "piston[extended=false]").await
    };
    check(run.await);
}

/// Fills in a command block. The mode is 0 for a chain, 1 for repeating and 2 for an impulse.
async fn order(client: &mut Client, pos: [i32; 3], command: &str, mode: i32, flags: u8) -> Outcome {
    let [x, y, z] = pos;
    client
        .send(PlayIn::SetCommandBlock, |out| {
            out.position(BlockPos::new(x, y, z));
            out.string(command);
            out.varint(mode);
            out.push(flags);
        })
        .await
}

#[tokio::test(flavor = "multi_thread")]
async fn command_blocks_work_when_enabled() {
    let Some((data, path)) = data() else { return };
    let options = "gamemode=creative\ndifficulty=peaceful\nenable-command-block=true";
    let server = Running::start(&path, "orders", options, "");
    let mut rcon = Rcon::connect(&server.rcon, "secret").expect("RCON");
    let run = async {
        let mut run = |line: &str| rcon.run(line).map(drop).map_err(|e| e.to_string());
        let mut anna = server.join(data, "Anna").await?;
        let mut watch = Watch::default();
        run("op Anna")?;
        run("tp Anna 8.5 -60 8.5")?;
        anna.until("place", |c, _| c.pos == Some([8.5, -60.0, 8.5])).await?;
        let (always, note, conditional) = (4, 1, 2);

        // Impulse, chain and a conditional block whose predecessor fails
        run("setblock 10 -60 8 command_block[facing=east]")?;
        run("setblock 11 -60 8 chain_command_block[facing=east]")?;
        run("setblock 12 -60 8 chain_command_block[facing=east]")?;
        run("setblock 13 -60 8 chain_command_block[facing=east,conditional=true]")?;
        run("setblock 12 -60 7 comparator[facing=south]")?;
        run("setblock 11 -60 7 comparator[facing=south]")?;
        order(&mut anna, [10, FLOOR, 8], "setblock ~ ~3 ~ gold_block", 2, note).await?;
        order(&mut anna, [11, FLOOR, 8], "/setblock ~ ~3 ~ iron_block", 0, note | always).await?;
        order(&mut anna, [12, FLOOR, 8], "kill @e[type=cow]", 0, note | always).await?;
        order(&mut anna, [13, FLOOR, 8], "setblock ~ ~3 ~ dirt", 0, note | always | conditional).await?;
        tokio::time::sleep(Duration::from_millis(200)).await;
        run("setblock 10 -60 9 redstone_block")?;
        watch.sees(&mut anna, [10, FLOOR + 3, 8], "gold_block").await?;
        watch.sees(&mut anna, [11, FLOOR + 3, 8], "iron_block").await?;
        watch.sees(&mut anna, [11, FLOOR, 7], "comparator[powered=true]").await?;
        assert!(!watch.seen.contains_key(&[13, FLOOR + 3, 8]), "the condition was not met");
        // Now there is a cow, and the condition is met.
        run("summon cow 5 -60 5")?;
        run("setblock 10 -60 9 air")?;
        run("setblock 10 -60 9 redstone_block")?;
        watch.sees(&mut anna, [13, FLOOR + 3, 8], "dirt").await?;
        watch.sees(&mut anna, [12, FLOOR, 7], "comparator[powered=true]").await?;

        // Opening one shows the answer.
        anna.creative_slot(36, 0, 0)?;
        anna.use_on(BlockPos::new(10, FLOOR, 8))?;
        anna.flush().await?;
        let ids = &data.packets.play_out;
        anna.until("content", |c, id| {
            let mut r = Reader::new(c.body());
            let here = id == ids.block_entity_data && r.position() == Ok(BlockPos::new(10, FLOOR, 8));
            let words = |text: &str| c.body().windows(text.len()).any(|part| part == text.as_bytes());
            here && words("LastOutput") && words("setblock ~ ~3 ~ gold_block")
        })
        .await?;

        // A repeating block works without a signal, as soon as it is told to, and finds the nearest player.
        run("setblock 6 -60 8 command_block[facing=up]")?;
        order(&mut anna, [6, FLOOR, 8], "execute nothing", 1, note).await?;
        order(&mut anna, [6, FLOOR, 8], "give @p[distance=..9] apple", 1, note | always).await?;
        watch.sees(&mut anna, [6, FLOOR, 8], "repeating_command_block[facing=up]").await?;
        let apple = data.item_id("apple").ok_or("apple")?;
        anna.until("apples", |c, id| {
            let mut r = Reader::new(c.body());
            let own = id == ids.container_set_slot && r.varint().is_ok() && r.varint().is_ok() && r.i16().is_ok();
            own && r.varint().is_ok_and(|count| count > 3) && r.varint() == Ok(apple)
        })
        .await?;
        // Dangerous commands stay out of reach.
        order(&mut anna, [6, FLOOR, 8], "op Ben", 1, note | always).await?;

        // The same in a cart on an activator rail
        run("setblock 8 -60 4 redstone_block")?;
        run("setblock 8 -60 5 activator_rail[shape=north_south]")?;
        run("summon command_block_minecart 8 -60 5")?;
        let (cart, _) = meets(&mut anna, "command_block_minecart").await?;
        anna.send(PlayIn::SetCommandMinecart, |out| {
            out.varint(cart);
            out.string("setblock 8 -56 5 emerald_block");
            out.boolean(true);
        })
        .await?;
        watch.sees(&mut anna, [8, FLOOR + 4, 5], "emerald_block").await?;

        // Without the rights nothing can be changed or removed.
        run("deop Anna")?;
        run("fill 10 -57 8 13 -57 8 air")?;
        watch.sees(&mut anna, [10, FLOOR + 3, 8], "air").await?;
        order(&mut anna, [10, FLOOR, 8], "setblock ~ ~3 ~ tnt", 2, note).await?;
        hears(&mut anna, "advMode.notAllowed").await?;
        anna.dig(BlockPos::new(10, FLOOR, 8))?;
        anna.flush().await?;
        watch.seen.clear();
        watch.sees(&mut anna, [10, FLOOR, 8], "command_block").await?;
        let ops = rcon.run("deop Ben").map_err(|e| e.to_string())?;
        if !ops.contains("not an operator") {
            return Err(format!("A command block made Ben an operator: {ops}"));
        }
        Ok(())
    };
    check(run.await);
}

#[tokio::test(flavor = "multi_thread")]
async fn command_blocks_rest_when_disabled() {
    let Some((data, path)) = data() else { return };
    let server = Running::start(&path, "disorders", "gamemode=creative\ndifficulty=peaceful", "");
    let mut rcon = Rcon::connect(&server.rcon, "secret").expect("RCON");
    let run = async {
        let mut run = |line: &str| rcon.run(line).map(drop).map_err(|e| e.to_string());
        let mut anna = server.join(data, "Anna").await?;
        let mut watch = Watch::default();
        run("op Anna")?;
        run("setblock 10 -60 8 command_block")?;
        order(&mut anna, [10, FLOOR, 8], "setblock ~ ~3 ~ gold_block", 2, 5).await?;
        hears(&mut anna, "advMode.setCommand.disabled").await?;
        run("setblock 10 -60 9 redstone_block")?;
        tokio::time::sleep(Duration::from_millis(500)).await;
        run("setblock 10 -56 8 dirt")?;
        watch.sees(&mut anna, [10, FLOOR + 4, 8], "dirt").await?;
        assert!(!watch.seen.contains_key(&[10, FLOOR + 3, 8]));
        Ok(())
    };
    check(run.await);
}

#[tokio::test(flavor = "multi_thread")]
async fn shulker_boxes_can_be_carried() {
    let Some((data, path)) = data() else { return };
    let server = Running::start(&path, "parcels", "gamemode=creative\ndifficulty=peaceful", "");
    let mut rcon = Rcon::connect(&server.rcon, "secret").expect("RCON");
    let run = async {
        let mut run = |line: &str| rcon.run(line).map(drop).map_err(|e| e.to_string());
        let mut anna = server.join(data, "Anna").await?;
        let mut watch = Watch::default();
        run("setblock 8 -60 8 hopper[facing=east]")?;
        run("setblock 9 -60 8 shulker_box[facing=up]")?;
        run("setblock 10 -60 8 comparator[facing=west]")?;
        for (x, z) in [(7, 8), (9, 8), (8, 7), (8, 9)] {
            run(&format!("fill {x} -59 {z} {x} -58 {z} glass"))?;
        }
        run("tp Anna 8.5 -59.3 8.5")?;
        anna.until("hopper", |c, _| c.pos == Some([8.5, -59.3, 8.5])).await?;
        anna.creative_slot(-1, data.item_id("diamond").ok_or("diamond")?, 1)?;
        anna.flush().await?;
        watch.sees(&mut anna, [10, FLOOR, 8], "comparator[powered=true]").await.map_err(|e| format!("filling: {e}"))?;
        // Even in creative mode a box with something in it drops.
        run("setblock 8 -60 8 stone")?;
        run("tp Anna 9.5 -60 9.5")?;
        anna.until("place", |c, _| c.pos == Some([9.5, -60.0, 9.5])).await?;
        anna.dig(BlockPos::new(9, FLOOR, 8))?;
        anna.flush().await?;
        watch.sees(&mut anna, [10, FLOOR, 8], "comparator[powered=false]").await?;
        // The box may roll away a little.
        run("tp Anna 9.5 -60 8.5")?;
        let ids = &data.packets.play_out;
        let (shulker, diamond) = (data.item_id("shulker_box").ok_or("box")?, data.item_id("diamond").ok_or("diamond")?);
        let mut slot = 0;
        anna.until("box", |c, id| {
            let mut r = Reader::new(c.body());
            if id != ids.container_set_slot || r.varint().is_err() || r.varint().is_err() {
                return false;
            }
            slot = r.i16().unwrap_or(0);
            // One box with one component more and none less: a list with the diamond
            let head = [r.varint(), r.varint(), r.varint(), r.varint()] == [Ok(1), Ok(shulker), Ok(1), Ok(0)];
            let kind = r.varint().ok();
            head && kind == data.registry_id("minecraft:data_component_type", "minecraft:container")
                && [r.varint(), r.bool().map(i32::from), r.varint(), r.varint()] == [Ok(1), Ok(1), Ok(diamond), Ok(1)]
        })
        .await?;
        run("tp Anna 9.5 -60 10.5")?;
        anna.until("place", |c, _| c.pos == Some([9.5, -60.0, 10.5])).await?;
        anna.send(PlayIn::SetCarriedItem, |out| out.extend_from_slice(&(slot - 36).to_be_bytes())).await?;
        anna.use_on(BlockPos::new(9, FLOOR - 1, 8))?;
        anna.flush().await?;
        watch.sees(&mut anna, [10, FLOOR, 8], "comparator[powered=true]").await
    };
    check(run.await);
}

/// Waits until this entity disappears.
async fn leaves(client: &mut Client, entity: i32) -> Outcome {
    let remove = client.data.packets.play_out.remove_entities;
    let gone = |c: &Client, id: i32| {
        let mut r = Reader::new(c.body());
        id == remove && r.varint().is_ok_and(|n| (0..n).any(|_| r.varint().is_ok_and(|e| e == entity)))
    };
    client.until("disappearance", gone).await
}

/// Waits until the client is sent to this dimension.
async fn arrives(client: &mut Client, dim: &str) -> Outcome {
    let respawn = client.data.packets.play_out.respawn;
    client
        .until(dim, |c, id| {
            let mut r = Reader::new(c.body());
            id == respawn && r.varint().is_ok() && r.string(100).is_ok_and(|name| name == dim)
        })
        .await
}

#[tokio::test(flavor = "multi_thread")]
async fn players_live_in_two_dimensions() {
    let Some((data, path)) = data() else { return };
    let server = Running::start(&path, "dimensions", "gamemode=creative\ndifficulty=peaceful", "");
    let mut rcon = Rcon::connect(&server.rcon, "secret").expect("RCON");
    let mut answers = |line: &str, wanted: &str| {
        let answer = rcon.run(line).map_err(|e| e.to_string())?;
        if answer.contains(wanted) { Ok(()) } else { Err(format!("{line}: `{answer}` instead of `{wanted}`")) }
    };
    let (nether, home) = ("minecraft:the_nether", "minecraft:overworld");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let mut ben = server.join(data, "Ben").await?;
        let (a, _) = meets(&mut ben, "player").await?;
        assert_eq!(a, anna.entity);
        answers("tp Anna 8.5 -60 8.5", "Teleported")?;
        answers("give Anna diamond 3", "Gave")?;
        answers("execute in the_nether run tp Anna 4.5 100 4.5", "Teleported Anna")?;
        arrives(&mut anna, nether).await?;
        anna.until("place", |c, _| c.pos == Some([4.5, 100.0, 4.5])).await?;
        // The others see how Anna disappears.
        let gone = data.packets.play_out.remove_entities;
        ben.until("empty place", |c, id| id == gone && c.body() == [1, a as u8]).await?;

        // Blocks belong to one dimension.
        let chunk = data.packets.play_out.level_chunk_with_light;
        anna.until("chunk", |c, id| id == chunk && c.body().starts_with(&[0; 8])).await?;
        answers("execute at Anna run setblock 4 99 4 gold_block", "Placed")?;
        sees(&mut anna, BlockPos::new(4, 99, 4), "gold_block").await?;
        answers("execute in the_nether if block 4 99 4 gold_block", "Test passed")?;
        answers("execute if block 4 99 4 gold_block", "Test failed")?;
        answers("execute in the_nether run setblock 4 256 4 stone", "Outside the build height")?;
        answers("execute at Anna if dimension the_nether", "Test passed")?;
        answers("execute at Anna if entity @a[distance=..500]", "count: 1")?;
        answers("execute if entity @a", "count: 2")?;

        // Entities change over with their traits.
        answers("summon armor_stand 8 -60 8", "Summoned")?;
        answers("tag @e[type=armor_stand] add marked", "")?;
        answers("execute as @e[type=armor_stand] in the_nether run tp 6.5 100 6.5", "Teleported")?;
        answers("execute if entity @e[type=armor_stand]", "Test failed")?;
        meets(&mut anna, "armor_stand").await?;
        answers("execute in the_nether if entity @e[type=armor_stand,tag=marked]", "count: 1")
    };
    check(run.await);

    let server = server.restart();
    let mut rcon = Rcon::connect(&server.rcon, "secret").expect("RCON");
    let mut answers = |line: &str, wanted: &str| {
        let answer = rcon.run(line).map_err(|e| e.to_string())?;
        if answer.contains(wanted) { Ok(()) } else { Err(format!("{line}: `{answer}` instead of `{wanted}`")) }
    };
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        assert_eq!(anna.pos.map(|pos| pos[0]), Some(4.5));
        meets(&mut anna, "armor_stand").await?;
        answers("execute at Anna if block 4 99 4 gold_block", "Test passed")?;
        answers("execute at Anna if dimension the_nether", "Test passed")?;
        // Whoever dies there comes back at the world spawn.
        answers("gamemode survival Anna", "survival")?;
        answers("kill Anna", "Killed")?;
        anna.send(PlayIn::ClientCommand, |out| out.varint(0)).await?;
        arrives(&mut anna, home).await?;
        answers("execute at Anna if dimension overworld", "Test passed")?;
        let mut ben = server.join(data, "Ben").await?;
        answers("execute in the_nether run tp Ben 4 100 4", "Teleported")?;
        arrives(&mut ben, nether).await?;
        answers("tp Ben Anna", "Teleported")?;
        arrives(&mut ben, home).await?;
        meets(&mut ben, "player").await.map(drop)
    };
    check(run.await);
}

/// Where the server currently sees someone, from the answer of `/data` or `/tp`
async fn place_of(client: &mut Client, dim: &str) -> Result<[f64; 3], String> {
    arrives(client, dim).await?;
    let old = client.pos;
    let _ = client.until("new place", |c, _| c.pos != old).await;
    client.pos.ok_or_else(|| "no position".to_owned())
}

#[tokio::test(flavor = "multi_thread")]
async fn portals_lead_there_and_back() {
    let Some((data, path)) = data() else { return };
    let mut server = Running::start(&path, "portals", "gamemode=creative\ndifficulty=peaceful", "");
    let mut rcon = Rcon::connect(&server.rcon, "secret").expect("RCON");
    let (nether, home) = ("minecraft:the_nether", "minecraft:overworld");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        hold(&mut server, &mut anna, "flint_and_steel", 1).await?;
        let mut answers = |line: &str, wanted: &str| {
            let answer = rcon.run(line).map_err(|e| e.to_string())?;
            if answer.contains(wanted) { Ok(()) } else { Err(format!("{line}: `{answer}` instead of `{wanted}`")) }
        };
        // Built far away from the origin, so that the scale matters.
        answers("tp Anna 806.5 -60 3.5", "Teleported")?;
        anna.until("place", |c, _| c.pos == Some([806.5, -60.0, 3.5])).await?;
        let chunk = data.packets.play_out.level_chunk_with_light;
        anna.until("chunk", |c, id| id == chunk && c.body().starts_with(&[0, 0, 0, 50, 0, 0, 0, 0])).await?;
        answers("fill 804 -60 0 807 -56 0 obsidian", "")?;
        answers("fill 805 -59 0 806 -57 0 air", "")?;
        sees(&mut anna, BlockPos::new(805, -59, 0), "air").await?;
        anna.use_side(BlockPos::new(805, -60, 0), 1)?;
        sees(&mut anna, BlockPos::new(806, -57, 0), "nether_portal").await?;
        answers("execute if block 805 -59 0 nether_portal[axis=x]", "Test passed")?;

        // Items go through on their own.
        answers("summon armor_stand 805.7 -59 0.5", "Summoned")?;
        let mut left = 100;
        while answers("execute in the_nether if entity @e[type=armor_stand]", "count: 1").is_err() {
            left -= 1;
            if left == 0 {
                return Err("the armor stand does not come through".to_owned());
            }
            rest(&mut anna, 100).await;
        }
        answers("tp Anna 805.9 -59 0.5", "Teleported")?;
        let there = place_of(&mut anna, nether).await?;
        if (there[0] - 100.0).abs() > 24.0 || there[2].abs() > 24.0 {
            return Err(format!("came out at {there:?}"));
        }
        answers("execute at Anna if block ~ ~ ~ nether_portal", "Test passed")?;

        // Whoever stays inside is not sent back. Whoever leaves and returns is.
        rest(&mut anna, 1500).await;
        answers("execute at Anna if dimension the_nether", "Test passed")?;
        answers("execute at Anna run tp Anna ~ ~20 ~", "Teleported")?;
        rest(&mut anna, 1000).await;
        answers(&format!("execute in the_nether run tp Anna {} {} {}", there[0], there[1], there[2]), "Teleported")?;
        let back = place_of(&mut anna, home).await?;
        if (back[0] - 805.9).abs() > 1.0 || (back[1] + 59.0).abs() > 0.01 || (back[2] - 0.5).abs() > 0.6 {
            return Err(format!("came back at {back:?}"));
        }

        // A broken frame closes the portal.
        answers("setblock 804 -58 0 air", "Placed")?;
        answers("execute if block 805 -59 0 air", "Test passed")
    };
    check(run.await);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_anchor_holds_in_the_nether() {
    let Some((data, path)) = data() else { return };
    let mut server = Running::start(&path, "anchor", "gamemode=creative\ndifficulty=normal", "");
    let mut rcon = Rcon::connect(&server.rcon, "secret").expect("RCON");
    let (nether, home) = ("minecraft:the_nether", "minecraft:overworld");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let mut answers = |line: &str, wanted: &str| {
            let answer = rcon.run(line).map_err(|e| e.to_string())?;
            if answer.contains(wanted) { Ok(()) } else { Err(format!("{line}: `{answer}` instead of `{wanted}`")) }
        };
        hold(&mut server, &mut anna, "glowstone", 3).await?;
        answers("gamerule spawn_mobs false", "")?;
        answers("execute in the_nether run tp Anna 4.5 100 4.5", "Teleported")?;
        arrives(&mut anna, nether).await?;
        anna.until("place", |c, _| c.pos == Some([4.5, 100.0, 4.5])).await?;
        let chunk = data.packets.play_out.level_chunk_with_light;
        anna.until("chunk", |c, id| id == chunk && c.body().starts_with(&[0; 8])).await?;
        // A chamber of obsidian that withstands the explosion
        answers("execute in the_nether run fill 0 98 0 9 106 9 obsidian", "")?;
        answers("execute in the_nether run fill 1 100 1 8 105 8 air", "")?;
        answers("execute in the_nether run setblock 6 100 6 respawn_anchor", "Placed")?;
        let anchor = BlockPos::new(6, 100, 6);
        sees(&mut anna, anchor, "respawn_anchor").await?;
        // The first click charges it, the one with an empty hand chooses it.
        anna.use_side(anchor, 1)?;
        sees(&mut anna, anchor, "respawn_anchor[charges=1]").await?;
        server.say("clear Anna");
        rest(&mut anna, 200).await;
        anna.use_side(anchor, 1)?;
        anna.flush().await?;
        rest(&mut anna, 200).await;

        // Dies in the other dimension and comes back here, which uses up the charge.
        answers("tp Anna 400 -60 400", "Teleported")?;
        arrives(&mut anna, home).await?;
        answers("gamemode survival Anna", "survival")?;
        rest(&mut anna, 200).await;
        answers("kill Anna", "Killed")?;
        anna.send(PlayIn::ClientCommand, |out| out.varint(0)).await?;
        arrives(&mut anna, nether).await?;
        answers("execute at Anna if block 6 100 6 respawn_anchor[charges=0]", "Test passed")?;
        answers("kill Anna", "Killed")?;
        anna.send(PlayIn::ClientCommand, |out| out.varint(0)).await?;
        arrives(&mut anna, home).await?;

        // Beds do not hold there. Whoever tries it dies.
        answers("execute in the_nether run setblock 6 100 6 air", "Placed")?;
        answers("execute in the_nether run tp Anna 4.5 100 4.5 -90 0", "Teleported")?;
        arrives(&mut anna, nether).await?;
        anna.until("place", |c, _| c.pos == Some([4.5, 100.0, 4.5])).await?;
        hold(&mut server, &mut anna, "red_bed", 1).await?;
        anna.use_side(BlockPos::new(6, 99, 6), 1)?;
        sees(&mut anna, BlockPos::new(7, 100, 6), "red_bed[facing=east,part=head]").await?;
        anna.use_side(BlockPos::new(6, 100, 6), 1)?;
        anna.flush().await?;
        server.wait_for("bad_respawn_point");
        answers("execute in the_nether if block 7 100 6 red_bed[facing=east,part=head]", "Test failed")?;
        answers("execute in the_nether if block 0 100 0 obsidian", "Test passed")?;
        Ok(())
    };
    check(run.await);
}

/// Waits until this entity hurts the player.
async fn hurts(client: &mut Client, culprit: i32) -> Outcome {
    let kind = client.data.packets.play_out.damage_event;
    let hit = |c: &Client, id: i32| {
        let mut r = Reader::new(c.body());
        id == kind
            && r.varint().is_ok_and(|e| e == c.entity)
            && r.varint().is_ok()
            && r.varint().is_ok_and(|cause| cause == culprit + 1)
    };
    client.until("damage", hit).await
}

#[tokio::test(flavor = "multi_thread")]
async fn blazes_and_ghasts_shoot_fireballs() {
    let Some((data, path)) = data() else { return };
    let mut server = Running::start(&path, "fireballs", QUIET, "");
    server.say("gamerule spawn_mobs false");
    server.say("gamerule mob_griefing false");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let [x, y, z] = anna.pos.unwrap_or_default();
        server.say("effect give Anna resistance 100 5");
        server.say(&format!("summon blaze {:.1} {y} {z:.1}", x + 4.0));
        let (blaze, _) = meets(&mut anna, "blaze").await?;
        meets(&mut anna, "small_fireball").await?;
        // Their aim is poor, so several salvos may miss.
        for round in 0.. {
            match hurts(&mut anna, blaze).await {
                Err(e) if round == 4 => return Err(e),
                Err(_) => {}
                Ok(()) => break,
            }
        }
        server.say("kill @e[type=blaze]");
        server.say(&format!("summon ghast {:.1} {:.1} {z:.1}", x + 20.0, y + 2.0));
        meets(&mut anna, "ghast").await?;
        // A blow sends the fireball back.
        let motion = data.packets.play_out.set_entity_motion;
        for _ in 0..4 {
            let (ball, _) = meets(&mut anna, "fireball").await?;
            for _ in 0..60 {
                anna.send(PlayIn::Attack, |out| out.varint(ball)).await?;
                let mut turned = false;
                let sent = anna.until("push", |c, id| {
                    let mut r = Reader::new(c.body());
                    if id == motion && r.varint() == Ok(ball) {
                        let way = r.low_precision_vec().unwrap_or_default();
                        turned |= (way.iter().map(|v| v * v).sum::<f64>() - 1.0).abs() < 0.05;
                    }
                    turned
                });
                if tokio::time::timeout(Duration::from_millis(40), sent).await.is_ok_and(|r| r.is_ok()) {
                    return Ok(());
                }
            }
        }
        Err("no fireball was sent back".into())
    };
    check(run.await);
    server.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn piglins_barter_and_turn_in_the_overworld() {
    let Some((data, path)) = data() else { return };
    let mut server = Running::start(&path, "piglins", "gamemode=creative\ndifficulty=normal", "");
    server.say("gamerule spawn_mobs false");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let [x, y, z] = anna.pos.unwrap_or_default();
        hold(&mut server, &mut anna, "gold_ingot", 2).await?;
        server.say(&format!("summon piglin {:.1} {y} {z:.1}", x + 1.5));
        let (mut piglin, _) = meets(&mut anna, "piglin").await?;
        for _ in 0..3 {
            touch(&mut anna, piglin).await?;
            let gear = data.packets.play_out.set_equipment;
            let mut admires = |c: &Client, id: i32| {
                let mut r = Reader::new(c.body());
                id == gear && r.varint().is_ok_and(|e| e == piglin) && r.u8().is_ok_and(|slot| slot & 0x7F == 1)
            };
            let admired = anna.until("the gold in its hand", &mut admires);
            if tokio::time::timeout(Duration::from_secs(2), admired).await.is_ok() {
                break;
            }
            server.say("kill @e[type=piglin]");
            server.say(&format!("summon piglin {:.1} {y} {z:.1}", x + 1.5));
            piglin = meets(&mut anna, "piglin").await?.0;
        }
        let (_, goods) = meets(&mut anna, "item").await?;
        assert!((goods[1] - y - 1.5).abs() < 0.4, "thrown from its eyes: {goods:?}");
        meets(&mut anna, "zombified_piglin").await?;
        Ok(())
    };
    check(run.await);
    server.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn gold_calms_piglins_until_someone_steals() {
    let Some((data, path)) = data() else { return };
    let mut server = Running::start(&path, "gold", "gamemode=creative\ndifficulty=normal", "");
    server.say("gamerule spawn_mobs false");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let [x, y, z] = anna.pos.unwrap_or_default();
        let helmet = data.item_id("golden_helmet").ok_or("helmet")?;
        anna.creative_slot(5, helmet, 1)?;
        anna.flush().await?;
        let gold = BlockPos::new(x.floor() as i32 - 2, y as i32, z.floor() as i32);
        server.say(&format!("setblock {} {} {} gold_block", gold.x, gold.y, gold.z));
        sees(&mut anna, gold, "gold_block").await?;
        server.say("gamemode survival Anna");
        server.say("effect give Anna resistance 100 5");
        server.say("effect give Anna haste 100 200");
        server.say(&format!("summon piglin_brute {:.1} {y} {z:.1}", x + 6.0));
        let (brute, _) = meets(&mut anna, "piglin_brute").await?;
        // Brutes do not care about gold.
        hurts(&mut anna, brute).await?;
        server.say("kill @e[type=piglin_brute]");
        for i in 0..4 {
            server.say(&format!("summon piglin {:.1} {y} {:.1}", x + 5.0, z + f64::from(i)));
        }
        let mut pack = Vec::new();
        for _ in 0..4 {
            pack.push(meets(&mut anna, "piglin").await?.0);
        }
        let kind = data.packets.play_out.damage_event;
        let harmed = |c: &Client, id: i32| {
            let mut r = Reader::new(c.body());
            id == kind && r.varint().is_ok_and(|e| e == c.entity)
        };
        let calm = tokio::time::timeout(Duration::from_secs(3), anna.until("damage", harmed)).await;
        assert!(calm.is_err(), "attacked in spite of the gold");
        // Mining the gold block changes that.
        server.say("gamemode creative Anna");
        rest(&mut anna, 200).await;
        server.say("gamemode survival Anna");
        server.say("give Anna diamond_pickaxe");
        rest(&mut anna, 200).await;
        for (act, pause) in [(0, 1500), (3, 0)] {
            anna.send(PlayIn::PlayerAction, |out| {
                out.varint(act);
                out.position(gold);
                out.varint(1);
                out.varint(act + 1);
            })
            .await?;
            if pause > 0 {
                rest(&mut anna, pause).await;
            }
        }
        sees(&mut anna, gold, "air").await?;
        anna.until("damage", harmed).await
    };
    check(run.await);
    server.stop();
}

/// Waits until one creature has hurt the other.
async fn harms(client: &mut Client, culprit: i32, victim: i32) -> Result<(), String> {
    let kind = client.data.packets.play_out.damage_event;
    let hit = client.until("damage among creatures", |c, id| {
        let mut r = Reader::new(c.body());
        id == kind
            && r.varint() == Ok(victim)
            && r.varint().is_ok()
            && r.varint().is_ok_and(|source| source == culprit + 1)
    });
    tokio::time::timeout(Duration::from_secs(14), hit).await.map_err(|_| format!("{culprit} spares {victim}"))?
}

#[tokio::test(flavor = "multi_thread")]
async fn creatures_of_the_nether_have_their_enemies() {
    let Some((data, path)) = data() else { return };
    let mut server = Running::start(&path, "enemies", "gamemode=creative\ndifficulty=normal", "");
    server.say("gamerule spawn_mobs false");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let [x, y, z] = anna.pos.unwrap_or_default();
        // Piglins fight wither skeletons on sight, zoglins fight everything, and hoglins fight back.
        for (hunter, prey) in
            [("piglin_brute", "wither_skeleton"), ("wither_skeleton", "piglin_brute"), ("zoglin", "cow")]
        {
            server.say(&format!("summon {prey} {:.1} {y} {z:.1}", x + 4.0));
            let (victim, _) = meets(&mut anna, prey).await?;
            server.say(&format!("summon {hunter} {:.1} {y} {z:.1}", x + 7.0));
            let (culprit, _) = meets(&mut anna, hunter).await?;
            harms(&mut anna, culprit, victim).await?;
            server.say(&format!("kill @e[type={hunter}]"));
            server.say(&format!("kill @e[type={prey}]"));
        }
        // Not even an angry piglin can resist gold.
        server.say("effect give Anna resistance 100 5");
        server.say("effect give Anna instant_health 1 5");
        hold(&mut server, &mut anna, "gold_ingot", 2).await?;
        server.say("gamemode survival Anna");
        server.say(&format!("summon piglin {:.1} {y} {z:.1}", x + 3.0));
        let (piglin, _) = meets(&mut anna, "piglin").await?;
        hurts(&mut anna, piglin).await?;
        touch(&mut anna, piglin).await?;
        let gear = data.packets.play_out.set_equipment;
        anna.until("the gold in its hand", |c, id| {
            let mut r = Reader::new(c.body());
            id == gear && r.varint() == Ok(piglin) && r.u8().is_ok_and(|slot| slot & 0x7F == 1)
        })
        .await
    };
    check(run.await);
    server.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn spawners_work_and_striders_walk_on_lava() {
    let Some((data, path)) = data() else { return };
    let mut server = Running::start(&path, "spawner", "gamemode=creative\ndifficulty=normal", "");
    let mut rcon = Rcon::connect(&server.rcon, "secret").expect("RCON");
    server.say("gamerule spawn_mobs false");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let [x, y, z] = anna.pos.unwrap_or_default().map(|v| v.floor() as i32);
        let mut run = |line: &str| rcon.run(line).map_err(|e| e.to_string());
        run(&format!("fill {} {} {} {} {} {} lava", x + 4, y - 3, z - 4, x + 12, y - 1, z + 4))?;
        run(&format!("summon strider {} {} {z}", x + 8, y - 2))?;
        meets(&mut anna, "strider").await?;
        rest(&mut anna, 2500).await;
        let on_lava = run("execute as @e[type=strider] at @s if block ~ ~ ~ lava if block ~ ~1 ~ air")?;
        assert!(on_lava.contains("Test passed"), "{on_lava}");

        let cage = BlockPos::new(x + 2, y, z);
        run(&format!("setblock {} {y} {z} spawner", x + 2))?;
        sees(&mut anna, cage, "spawner").await?;
        hold(&mut server, &mut anna, "blaze_spawn_egg", 1).await?;
        anna.use_on(cage)?;
        anna.flush().await?;
        // Blazes do not come out into the sun.
        let early = tokio::time::timeout(Duration::from_secs(4), meets(&mut anna, "blaze")).await;
        assert!(early.is_err(), "a blaze in broad daylight");
        run("time set midnight")?;
        meets(&mut anna, "blaze").await.map(drop)
    };
    check(run.await);
    server.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_nether_has_its_own_creatures() {
    let Some((data, path)) = data() else { return };
    let mut server = Running::start(&path, "fauna", "gamemode=creative\ndifficulty=normal\nlevel-seed=42", "");
    let mut rcon = Rcon::connect(&server.rcon, "secret").expect("RCON");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let answer = rcon.run("execute in the_nether run tp Anna 0 70 0").map_err(|e| e.to_string())?;
        assert!(answer.contains("Teleported"), "{answer}");
        arrives(&mut anna, "minecraft:the_nether").await?;
        let natives = [
            "zombified_piglin",
            "piglin",
            "hoglin",
            "ghast",
            "magma_cube",
            "strider",
            "enderman",
            "skeleton",
            "blaze",
            "wither_skeleton",
        ];
        let strangers = ["zombie", "creeper", "spider", "cow", "sheep", "bat"];
        let mut wrong = None;
        anna.until("a creature", |c, id| {
            wrong = strangers.iter().copied().find(|kind| appeared(c, id, kind).is_some());
            wrong.is_some() || natives.iter().any(|kind| appeared(c, id, kind).is_some())
        })
        .await?;
        wrong.map_or(Ok(()), |kind| Err(format!("{kind} in the Nether")))
    };
    check(run.await);
    server.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn spawners_of_fortresses_produce_blazes() {
    let Some((data, path)) = data() else { return };
    let mut server = Running::start(&path, "fortress", "gamemode=creative\ndifficulty=normal\nlevel-seed=42", "");
    let mut rcon = Rcon::connect(&server.rcon, "secret").expect("RCON");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let mut run = |line: &str| rcon.run(line).map_err(|e| e.to_string());
        // The fortress of this seed has a spawner for blazes at -23 77 30.
        run("execute in the_nether run tp Anna -23.5 80 26.5")?;
        arrives(&mut anna, "minecraft:the_nether").await?;
        meets(&mut anna, "blaze").await.map(drop)
    };
    check(run.await);
    server.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_nether_can_be_switched_off() {
    let Some((data, path)) = data() else { return };
    let mut server = Running::start(&path, "one-dimension", "allow-nether=false", "");
    let mut rcon = Rcon::connect(&server.rcon, "secret").expect("RCON");
    let run = async {
        let _anna = server.join(data, "Anna").await?;
        let answer = rcon.run("execute in the_nether run tp Anna 0 80 0").map_err(|e| e.to_string())?;
        if answer.contains("does not exist here") { Ok(()) } else { Err(answer) }
    };
    check(run.await);
    server.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn commands_run_elsewhere_and_under_conditions() {
    let Some((data, path)) = data() else { return };
    let options = "gamemode=creative\ndifficulty=peaceful\nenable-command-block=true";
    let server = Running::start(&path, "execute", options, "");
    let mut rcon = Rcon::connect(&server.rcon, "secret").expect("RCON");
    let run = async {
        let mut run = |line: &str| rcon.run(line).map_err(|e| e.to_string());
        let mut answers = |line: &str, wanted: &str| {
            let answer = run(line)?;
            if answer.contains(wanted) { Ok(()) } else { Err(format!("{line}: `{answer}` instead of `{wanted}`")) }
        };
        let mut anna = server.join(data, "Anna").await?;
        let mut watch = Watch::default();
        answers("tp Anna 8.5 -60 8.5 90 0", "Teleported Anna")?;
        anna.until("place", |c, _| c.pos == Some([8.5, -60.0, 8.5])).await?;

        // Place and direction of a player, also from the eyes
        answers("execute as Anna at @s run setblock ~ ~3 ~ gold_block", "Placed")?;
        watch.sees(&mut anna, [8, FLOOR + 3, 8], "gold_block").await?;
        answers("execute at Anna run setblock ^ ^ ^3 iron_block", "Placed block at 5, -60, 8")?;
        answers("execute as Anna at @s anchored eyes run setblock ^ ^ ^3 iron_block", "Placed block at 5, -59, 8")?;
        answers("execute positioned 8 -60 8 facing 8 -60 20 run setblock ^ ^1 ^4 dirt", "Placed block at 8, -59, 12")?;
        answers("execute positioned 3.7 -60 3.7 align xz run tp Anna ~ ~ ~", "to 3.0 -60.0 3.0")?;
        answers("execute positioned 8 0 8 positioned over world_surface run setblock ~ ~ ~ stone", "8, -56, 8")?;

        // Conditions
        for (line, wanted) in [
            ("execute if block 8 -57 8 gold_block", "Test passed"),
            ("execute unless block 8 -57 8 gold_block", "Test failed"),
            ("execute if block 8 -57 8 #logs", "Test failed"),
            ("execute if block 8 -57 8 gold_block unless block 5 -60 8 air run seed", "Seed"),
            ("execute if blocks 5 -60 8 5 -60 8 5 -59 8 all", "Test passed, count: 1"),
            ("execute if blocks 5 -60 8 5 -59 8 8 -58 8 all", "Test failed"),
            ("execute if blocks 7 -60 8 8 -57 8 8 -57 8 masked", "Test failed"),
            ("execute if biome 8 -60 8 plains", "Test passed"),
            ("execute if biome 8 -60 8 desert", "Test failed"),
            ("execute if loaded 8 -60 8", "Test passed"),
            ("execute if loaded 100000 -60 8", "Test failed"),
            ("execute if block 100000 -60 8 air", "not loaded"),
            ("execute if dimension overworld", "Test passed"),
            ("execute if entity @a", "Test passed, count: 1"),
            ("execute as Anna run nonsense", "Unknown command"),
            ("execute if data a b", "does not fit"),
            ("execute if block 8 -57 8", "Something is missing"),
        ] {
            answers(line, wanted)?;
        }

        // Entities can be chosen, moved and removed.
        for x in [2, 4, 6] {
            answers(&format!("summon armor_stand {x} -60 14"), "Summoned")?;
        }
        answers("execute as @e[type=armor_stand] at @s run tp @s ~ ~ ~2 45 0", "Teleported")?;
        answers("execute if entity @e[type=armor_stand,x=0,y=-60,z=16,dx=10,dz=0]", "count: 3")?;
        answers("execute positioned 2 -60 16 as @n[type=armor_stand] at @s run setblock ^ ^ ^2 glass", "1, -60, 17")?;
        answers("execute summon armor_stand run tp @s 12 -60 20", "Teleported")?;
        answers("execute positioned 12 -60 20 if entity @e[type=armor_stand,distance=..1]", "count: 1")?;
        answers("execute as @e[type=armor_stand,z=0,dz=17,x=0,dx=10,y=-60] run kill @s", "Killed")?;
        answers("execute if entity @e[type=armor_stand]", "count: 1")?;
        answers("execute as @e[type=minecart] run nonsense", "")?;
        answers("execute as @e as @e as @e run execute as @a run kill @e[type=armor_stand]", "Killed")?;
        answers("execute if entity @e[type=armor_stand]", "Test failed")?;

        // Who sits on what
        answers("summon minecart 3 -60 5", "Summoned")?;
        answers("execute as @a on vehicle run seed", "")?;
        let (cart, _) = meets(&mut anna, "minecart").await?;
        touch(&mut anna, cart).await?;
        let me = anna.entity;
        seated(&mut anna, cart, &[me]).await?;
        answers("execute as @a on vehicle if entity @s[type=minecart]", "count: 1")?;
        answers("execute as @e[type=minecart] on passengers if entity @s[name=Anna]", "count: 1")?;

        // A command block counts all branches, and its rights stay the same whoever it chooses.
        answers("tp Anna 8.5 -60 8.5", "Teleported")?;
        answers("op Anna", "operator")?;
        for x in [2, 4, 6] {
            answers(&format!("summon armor_stand {x} -60 14"), "Summoned")?;
        }
        answers("setblock 10 -60 8 command_block", "Placed")?;
        answers("setblock 10 -60 7 comparator[facing=south]", "Placed")?;
        answers("setblock 10 -60 6 redstone_wire", "Placed")?;
        order(&mut anna, [10, FLOOR, 8], "execute at @e[type=armor_stand] run setblock ~ ~4 ~ gold_block", 2, 5)
            .await?;
        watch.sees(&mut anna, [6, FLOOR + 4, 14], "gold_block").await?;
        watch.sees(&mut anna, [10, FLOOR, 6], "redstone_wire[power=3]").await?;
        order(&mut anna, [10, FLOOR, 8], "execute as Anna run op Ben", 2, 1).await?;
        order(&mut anna, [10, FLOOR, 8], "execute as Anna run op Ben", 2, 5).await?;
        watch.sees(&mut anna, [10, FLOOR, 6], "redstone_wire[power=0]").await?;
        answers("deop Ben", "not an operator")?;

        // Whoever is thrown out in the middle does no harm.
        let _ben = server.join(data, "Ben").await?;
        answers("execute as @a run kick @a[name=Ben]", "Disconnected Ben")?;
        answers("list", "1 of")
    };
    check(run.await);
}

/// Writes a file of a data pack.
fn pack(server: &Running, path: &str, text: &str) {
    let path = server.dir.join("world/datapacks/test").join(path);
    std::fs::create_dir_all(path.parent().expect("folder")).expect("folder");
    std::fs::write(path, text).expect("write");
}

#[tokio::test(flavor = "multi_thread")]
async fn commands_look_into_data_and_run_functions() {
    let Some((data, path)) = data() else { return };
    let options = "gamemode=creative\ndifficulty=peaceful";
    let server = Running::start(&path, "functions", options, "");
    pack(&server, "pack.mcmeta", r#"{"pack":{"description":"Test","min_format":100,"max_format":100}}"#);
    for (name, text) in [
        ("five", "scoreboard players add runs n 1\nreturn 5\nscoreboard players add runs n 100"),
        ("zero", "return 0"),
        ("fail", "return fail"),
        ("nothing", "# only a comment\nscoreboard players add runs n 1"),
        ("first", "execute as @a run return 7\nreturn 8"),
        ("nested", "nonsense\nreturn run function t:five"),
        ("void", "return run function t:nothing"),
        ("macro", "$scoreboard players set $(who) n $(value)"),
        ("count", "scoreboard players add loop n 1\nexecute if score loop n matches ..4999 run function t:count"),
        ("forever", "function t:forever"),
        ("deep", "scoreboard players add deep n 1\nfunction t:deep\nscoreboard players add back n 1"),
        ("op", "op Anna"),
    ] {
        pack(&server, &format!("data/t/function/{name}.mcfunction"), text);
    }
    pack(&server, "data/t/tags/function/both.json", r#"{"values":["t:nothing","t:five"]}"#);
    pack(&server, "data/t/tags/function/empty.json", r#"{"values":[]}"#);
    pack(
        &server,
        "data/t/predicate/stand.json",
        r#"{"condition":"minecraft:entity_properties","entity":"this",
        "predicate":{"minecraft:entity_type":"minecraft:armor_stand","minecraft:location":{"position":{"x":{"max":5}}}}}"#,
    );
    pack(&server, "data/t/predicate/broken.json", r#"{"condition":"minecraft:nonsense"}"#);
    let ask = |rcon: &mut Rcon, line: &str, wanted: &str| {
        let answer = rcon.run(line).map_err(|e| e.to_string())?;
        if answer.contains(wanted) { Ok(()) } else { Err(format!("{line}: `{answer}` instead of `{wanted}`")) }
    };
    let mut rcon = Rcon::connect(&server.rcon, "secret").expect("RCON");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let mut wrong = Vec::new();
        for (line, wanted) in [
            ("reload", "Reloaded"),
            ("scoreboard objectives add n dummy", "Created"),
            ("tp Anna 8.5 -60 8.5", "Teleported"),
            // Items and slots
            ("give Anna stick 5", "Gave"),
            ("give Anna oak_log 3", "Gave"),
            ("execute if items entity Anna container.* stick", "count: 5"),
            ("execute if items entity Anna hotbar.* *", "count: 8"),
            ("execute if items entity Anna hotbar.* #minecraft:logs[count~{min:3}]", "count: 3"),
            ("execute if items entity Anna hotbar.* #logs[count~{min:4}]", "Test failed"),
            ("execute unless items entity Anna armor.* *", "Test passed"),
            ("execute if items entity @e[type=pig] armor.* *", "Nothing was found"),
            ("execute store result score sticks n if items entity Anna container.* stick", "count: 5"),
            ("scoreboard players get sticks n", "has 5"),
            ("execute if slots entity Anna hotbar.*", "count: 9"),
            ("execute if slots entity Anna horse.14", "Test failed"),
            ("setblock 3 -60 3 chest", "Placed"),
            ("execute if slots block 3 -60 3 container.*", "count: 27"),
            ("execute if items block 3 -60 3 container.* *", "Test failed"),
            // Data
            ("execute if data block 3 -60 3 id", "count: 1"),
            ("execute if data block 3 -60 3 nothing", "Test failed"),
            ("execute if data block 3 -60 4 id", ""),
            ("execute if data entity Anna SelectedItem{id:\"minecraft:stick\"}", "count: 1"),
            ("execute if data entity Anna Inventory[]", "count: 2"),
            ("execute if data entity @e[type=pig] Pos", "Nothing was found"),
            ("summon armor_stand 2 -60 2", "Summoned"),
            ("summon armor_stand 9 -60 2", "Summoned"),
            ("scoreboard players set up n 7", "7"),
            (
                "execute store result entity @n[type=armor_stand,x=2,y=-60,z=2] Pos[1] double -8 run scoreboard players get up n",
                "has 7",
            ),
            ("execute if entity @e[type=armor_stand,x=2,y=-56,z=2,distance=..1]", "count: 1"),
            ("execute store result entity @e[type=armor_stand] Pos[1] double 1 run seed", "Only a single"),
            ("execute if data storage t:s a", "Test failed"),
            ("execute store result storage t:s a.b int 2 run scoreboard players get up n", "has 7"),
            ("execute if data storage t:s a{b:14}", "count: 1"),
            ("execute store success storage t:s \"odd name\" byte 1 if entity @a", "count: 1"),
            ("execute if data storage t:s \"odd name\"", "count: 1"),
            ("execute store result bossbar t:bar value run seed", "No bossbar exists"),
            // Predicates
            ("execute as @e if predicate t:stand", "Test passed"),
            ("execute if entity @e[predicate=t:stand]", "count: 1"),
            ("execute if entity @e[type=armor_stand,predicate=!t:stand]", "count: 1"),
            ("execute if predicate t:broken", "Unknown predicate"),
            (
                "execute if predicate {type: int_value_check, value: {type: score, target: {type: fixed, name: up}, score: n}, test: 7}",
                "Test passed",
            ),
            (
                "execute as Anna if predicate {type:entity_properties,entity:this,predicate:{\"type_specific/player\":{gamemode:[creative]}}}",
                "Test passed",
            ),
            (
                "execute positioned 8 -61 8 if predicate {type:location_check,offsetY:-1,predicate:{block:{blocks:dirt}}}",
                "Test passed",
            ),
            ("execute if predicate {type:nonsense}", "not supported"),
            // Selectors
            ("execute if entity @e[type=armor_stand,nbt={Pos:[9.0d]}]", ""),
            ("execute if entity @a[nbt={Inventory:[{id:\"minecraft:stick\"}]}]", "count: 1"),
            ("team add red", ""),
            ("team join red Anna", "Anna"),
            ("execute if entity @a[team=red]", "count: 1"),
            ("execute if entity @a[team=]", "Test failed"),
            // Functions
            ("function t:five", "returned 5"),
            ("scoreboard players get runs n", "has 1"),
            ("function t:nothing", "Ran the function"),
            ("function t:fail", "failed"),
            ("function t:nowhere", "Unknown function"),
            ("function t:first", "returned 7"),
            ("function t:nested", "returned 5"),
            ("function t:void", "failed"),
            ("function t:macro", "needs values"),
            ("function t:macro {who: filled, value: 12b}", "Ran"),
            ("scoreboard players get filled n", "has 12"),
            ("function t:macro {who: filled}", "missing"),
            ("function t:macro with storage t:s a", "missing"),
            ("execute if function t:five run say yes", ""),
            ("scoreboard players set result n -1", "-1"),
            ("execute if function t:five store success score result n run seed", "Seed"),
            ("scoreboard players get result n", "has 1"),
            ("scoreboard players set result n -1", "-1"),
            ("execute unless function t:five run scoreboard players set result n 3", ""),
            ("execute if function t:zero run scoreboard players set result n 3", ""),
            ("execute if function t:nothing run scoreboard players set result n 3", ""),
            ("execute if function #t:empty run scoreboard players set result n 3", ""),
            ("execute unless function #t:empty run scoreboard players set result n 3", ""),
            ("scoreboard players get result n", "has -1"),
            ("execute unless function t:nothing run scoreboard players set result n 4", "4"),
            ("execute if function #t:both run scoreboard players set result n 5", "5"),
            ("execute store result score result n run function t:five", "returned 5"),
            ("scoreboard players get result n", "has 5"),
            // Without a result nothing is stored.
            ("execute store result score result n run function t:nothing", "Ran"),
            ("scoreboard players get result n", "has 5"),
            ("execute if function t:five", "missing after the function"),
            ("function t:count", "Ran"),
            ("scoreboard players get loop n", "has 5000"),
            ("function t:forever", "Ran"),
            ("function t:deep", "Ran"),
            ("execute if score deep n matches 50..", "Test passed"),
            ("execute if score back n = deep n", "Test passed"),
            ("function t:op", "Ran"),
            // Stopwatches
            ("stopwatch create t:w", "Started"),
            ("stopwatch create t:w", "already exists"),
            ("execute if stopwatch t:w ..60", "Test passed"),
            ("execute if stopwatch t:w 60..", "Test failed"),
            ("execute unless stopwatch t:x 1", "does not exist"),
            ("stopwatch query t:w 1000", "seconds"),
        ] {
            wrong.extend(ask(&mut rcon, line, wanted).err());
        }
        if !wrong.is_empty() {
            return Err(wrong.join("\n"));
        }
        // Functions may do less than the console.
        anna.command("op Ben").await?;
        hears(&mut anna, "do not have permission").await?;

        // Whoever was hit knows by whom.
        ask(&mut rcon, "gamemode survival Anna", "survival")?;
        ask(&mut rcon, "execute as Anna on attacker run seed", "")?;
        let mut ben = server.join(data, "Ben").await?;
        ask(&mut rcon, "tp Ben 8.5 -60 9.5", "Teleported")?;
        meets(&mut ben, "player").await?;
        let id = anna.entity;
        ben.send(PlayIn::Attack, |out| out.varint(id)).await?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        ask(&mut rcon, "execute as Anna on attacker if entity @s[name=Ben]", "count: 1")
    };
    check(run.await);
    drop(rcon);
    let server = server.restart();
    let mut rcon = Rcon::connect(&server.rcon, "secret").expect("RCON");
    for (line, wanted) in [
        ("execute if data storage t:s a{b:14}", "count: 1"),
        ("execute if stopwatch t:w 0.1..60", "Test passed"),
        ("function t:five", "returned 5"),
        ("scoreboard players get loop n", "has 5000"),
    ] {
        check(ask(&mut rcon, line, wanted));
    }
}

/// Waits until a client shows this score.
async fn scores(client: &mut Client, holder: &str, objective: &str, value: i32) -> Outcome {
    let packet = client.data.packets.play_out.set_score;
    let what = format!("{holder} has {value} {objective}");
    client
        .until(&what, |c, id| {
            let mut r = Reader::new(c.body());
            id == packet
                && r.string(100) == Ok(holder)
                && r.string(100) == Ok(objective)
                && r.varint() == Ok(value)
                && [r.bool(), r.bool()] == [Ok(false), Ok(false)]
                && r.remaining() == 0
        })
        .await
}

/// Waits until a client displays an objective at a place.
async fn displays(client: &mut Client, slot: i32, objective: &str) -> Outcome {
    let packet = client.data.packets.play_out.set_display_objective;
    client
        .until("display", |c, id| {
            let mut r = Reader::new(c.body());
            id == packet && r.varint() == Ok(slot) && r.string(100) == Ok(objective)
        })
        .await
}

#[tokio::test(flavor = "multi_thread")]
async fn scores_and_tags_work_and_survive_a_restart() {
    let Some((data, path)) = data() else { return };
    let server = Running::start(&path, "scores", "gamemode=survival\ndifficulty=peaceful", "");
    let ask = |rcon: &mut Rcon, line: &str, wanted: &str| {
        let answer = rcon.run(line).map_err(|e| e.to_string())?;
        if answer.contains(wanted) { Ok(()) } else { Err(format!("{line}: `{answer}` instead of `{wanted}`")) }
    };
    let mut rcon = Rcon::connect(&server.rcon, "secret").expect("RCON");
    let run = async {
        let mut asks = |line: &str, wanted: &str| ask(&mut rcon, line, wanted);
        let mut anna = server.join(data, "Anna").await?;
        let ids = &data.packets.play_out;

        // Display
        asks("scoreboard objectives add coins dummy &6Many coins", "Created")?;
        asks("scoreboard objectives add coins dummy", "already is an objective")?;
        asks("scoreboard objectives add mined minecraft.mined:minecraft.stone", "Created")?;
        asks("scoreboard objectives add odd minecraft.mined:minecraft.nothing", "does not exist here")?;
        asks("scoreboard players set Anna coins 5", "Anna now has 5")?;
        asks("scoreboard objectives setdisplay sidebar coins", "now displayed in sidebar")?;
        anna.until("objective", |c, id| {
            let mut r = Reader::new(c.body());
            let known = id == ids.set_objective && r.string(100) == Ok("coins") && r.u8() == Ok(0);
            known && c.body().windows(10).any(|part| part == b"Many coins")
        })
        .await?;
        scores(&mut anna, "Anna", "coins", 5).await?;
        displays(&mut anna, 1, "coins").await?;
        asks("scoreboard players add Anna coins 3", "Anna now has 8")?;
        scores(&mut anna, "Anna", "coins", 8).await?;

        // Arithmetic, conditions and stored results
        for (line, wanted) in [
            ("scoreboard players set #three coins 3", "3"),
            ("scoreboard players operation Anna coins %= #three coins", "Anna now has 2"),
            ("scoreboard players operation Anna coins >< #three coins", "Anna now has 3"),
            ("scoreboard players get #three coins", "has 2"),
            ("scoreboard players operation Anna coins /= nobody coins", "Division by zero"),
            ("execute if score Anna coins matches 2..4", "Test passed"),
            ("execute if score Anna coins matches 4..", "Test failed"),
            ("execute if score Anna coins > #three coins", "Test passed"),
            ("execute if score Anna coins <= #three coins", "Test failed"),
            ("execute if score nobody2 coins <= #three coins", "Test failed"),
            ("execute if entity @a[scores={coins=3}]", "count: 1"),
            ("execute if entity @a[scores={coins=..2}]", "Test failed"),
            ("execute store result score #blocks coins run fill 3 -57 3 5 -57 3 stone", "3 blocks changed"),
            ("scoreboard players get #blocks coins", "has 3"),
            ("execute store success score #blocks coins run fill 3 -57 3 5 -57 3 stone", "No blocks"),
            ("scoreboard players get #blocks coins", "has 0"),
            ("execute store result score #players coins if entity @a", "count: 1"),
            ("scoreboard players get #players coins", "has 1"),
            ("execute as @a store result score @s coins if entity @e[type=pig]", "Test failed"),
            ("scoreboard players get Anna coins", "has 0"),
            ("execute store result score #time coins run time query daytime", "Day"),
            ("execute if score #time coins matches 0..23999", "Test passed"),
            ("scoreboard players reset #time", "Reset all scores"),
            ("scoreboard players get #time coins", "has no score"),
        ] {
            asks(line, wanted)?;
        }

        // Values that follow the player
        asks("scoreboard objectives add life health", "Created")?;
        asks("scoreboard objectives add deaths deathCount", "Created")?;
        asks("scoreboard objectives add kills totalKillCount", "Created")?;
        asks("scoreboard objectives setdisplay below_name life", "displayed")?;
        asks("scoreboard objectives setdisplay list deaths", "displayed")?;
        scores(&mut anna, "Anna", "life", 20).await?;
        asks("scoreboard players set Anna life 5", "cannot be changed")?;
        asks("kill Anna", "Killed Anna")?;
        scores(&mut anna, "Anna", "deaths", 1).await?;
        scores(&mut anna, "Anna", "life", 0).await?;
        anna.send(PlayIn::ClientCommand, |out| out.varint(0)).await?;
        scores(&mut anna, "Anna", "life", 20).await?;

        // Whoever kills creatures is counted.
        asks("gamemode creative Anna", "creative")?;
        asks("give Anna netherite_sword", "Gave")?;
        asks("execute at Anna run summon chicken ~ ~ ~1", "Summoned")?;
        let (chicken, _) = meets(&mut anna, "chicken").await?;
        asks("scoreboard objectives setdisplay list kills", "displayed")?;
        for _ in 0..4 {
            anna.send(PlayIn::Attack, |out| out.varint(chicken)).await?;
            tokio::time::sleep(Duration::from_millis(700)).await;
        }
        scores(&mut anna, "Anna", "kills", 1).await?;

        // Players without rights only change what they are allowed to.
        asks("scoreboard objectives add vote trigger", "Created")?;
        anna.command("trigger vote set 7").await?;
        hears(&mut anna, "cannot use this trigger").await?;
        asks("scoreboard players enable Anna vote", "Enabled")?;
        anna.command("trigger vote set 7").await?;
        hears(&mut anna, "Triggered vote: 7").await?;
        anna.command("trigger vote").await?;
        hears(&mut anna, "cannot use this trigger").await?;
        anna.command("scoreboard players set Anna vote 9").await?;
        hears(&mut anna, "do not have permission").await?;
        asks("scoreboard players get Anna vote", "has 7")?;

        // Tags on players and entities
        for (line, wanted) in [
            ("summon armor_stand 2 -60 2", "Summoned"),
            ("summon armor_stand 4 -60 2", "Summoned"),
            ("tag @n[type=armor_stand,x=2,y=-60,z=2] add left", "Added the tag left"),
            ("tag @n[type=armor_stand,x=2,y=-60,z=2] add left", "already there"),
            ("execute if entity @e[tag=left]", "count: 1"),
            ("execute if entity @e[type=armor_stand,tag=!left]", "count: 1"),
            ("execute if entity @e[type=armor_stand,tag=]", "count: 1"),
            ("scoreboard players set @e[tag=left] coins 77", "77"),
            ("tag Anna add hero", "Added the tag hero to Anna"),
            ("tag Anna add villain", "Added"),
            ("tag Anna remove villain", "Removed"),
            ("tag Anna remove villain", "not there"),
            ("tag Anna list", "1 tag hero"),
        ] {
            asks(line, wanted)?;
        }
        Ok(())
    };
    check(run.await);
    drop(rcon);
    let server = server.restart();
    let mut rcon = Rcon::connect(&server.rcon, "secret").expect("RCON");
    let run = async {
        let mut asks = |line: &str, wanted: &str| ask(&mut rcon, line, wanted);
        let mut anna = server.join(data, "Anna").await?;
        // Newcomers get to know what is displayed.
        asks("scoreboard players add Anna coins 4", "Anna now has 4")?;
        scores(&mut anna, "Anna", "coins", 4).await?;
        asks("execute if entity @a[tag=hero,scores={vote=7}]", "count: 1")?;
        asks("execute if entity @e[tag=left,scores={coins=77}]", "count: 1")?;
        asks("scoreboard objectives remove coins", "Removed")?;
        let removed = data.packets.play_out.set_objective;
        anna.until("removal", |c, id| {
            let mut r = Reader::new(c.body());
            id == removed && r.string(100) == Ok("coins") && r.u8() == Ok(1)
        })
        .await?;
        asks("execute if entity @a[scores={coins=0..}]", "Test failed")
    };
    check(run.await);
}

/// Tries a command until its answer contains the text.
async fn becomes(rcon: &mut Rcon, client: &mut Client, line: &str, wanted: &str, seconds: u32) -> Outcome {
    let mut answer = String::new();
    for _ in 0..seconds * 5 {
        answer = rcon.run(line).map_err(|e| e.to_string())?;
        if answer.contains(wanted) {
            return Ok(());
        }
        rest(client, 200).await;
    }
    Err(format!("{line}: `{answer}` instead of `{wanted}`"))
}

/// Sends someone to the main island of the End and finds the height of the exit there.
async fn visit_island(rcon: &mut Rcon, client: &mut Client) -> Result<i32, String> {
    let name = client.name.clone();
    let there = format!("execute as {name} at @s if dimension the_end");
    if !rcon.run(&there).map_err(|e| e.to_string())?.contains("passed") {
        rcon.run(&format!("execute in the_end run tp {name} 0.5 90 0.5")).map_err(|e| e.to_string())?;
        arrives(client, "minecraft:the_end").await?;
    }
    becomes(rcon, client, "execute in the_end if entity @e[type=ender_dragon]", "count: 1", 40).await?;
    for y in 40..80 {
        let test = format!("execute in the_end if block 3 {y} 0 bedrock");
        if rcon.run(&test).map_err(|e| e.to_string())?.contains("Test passed") {
            return Ok(y);
        }
    }
    Err("no podium".to_owned())
}

#[tokio::test(flavor = "multi_thread")]
async fn commands_change_data_and_show_bars() {
    /// Action and content of the next change to a bar
    async fn next(client: &mut Client, data: &GameData, action: u8) -> Result<Vec<u8>, String> {
        client.until("bar", |_, id| id == data.packets.play_out.boss_event).await?;
        let body = client.body()[16..].to_vec();
        if body[0] == action { Ok(body[1..].to_vec()) } else { Err(format!("{} instead of {action}", body[0])) }
    }
    fn ask(rcon: &mut Rcon, line: &str, wanted: &str) -> Result<(), String> {
        let answer = rcon.run(line).map_err(|e| e.to_string())?;
        if answer.contains(wanted) { Ok(()) } else { Err(format!("{line}: `{answer}` instead of `{wanted}`")) }
    }
    let Some((data, path)) = data() else { return };
    let options = "gamemode=creative\ndifficulty=peaceful";
    let server = Running::start(&path, "changes", options, "[chat]\nboss-bar = \"\"");
    let mut rcon = Rcon::connect(&server.rcon, "secret").expect("RCON");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let mut wrong = Vec::new();
        for (line, wanted) in [
            ("scoreboard objectives add n dummy", "Created"),
            ("tp Anna 8.5 -60 8.5", "Teleported"),
            // Storage
            ("data get storage t:s", "{}"),
            ("data merge storage t:s {a:{b:1},list:[1,2],text:\"hello world\"}", "Changed"),
            ("data merge storage t:s {a:{b:1}}", "Nothing changed"),
            ("data get storage t:s a", "{b:1}"),
            ("data get storage t:s a.b 2.5", "2"),
            ("data get storage t:s text 2", "not a number"),
            ("data get storage t:s list[]", "several"),
            ("data get storage t:s nothing", "nothing under"),
            ("execute store result score size n run data get storage t:s text", "hello world"),
            ("scoreboard players get size n", "has 11"),
            ("data modify storage t:s list append value 5", "Changed"),
            ("data modify storage t:s list prepend from storage t:s a.b", "Changed"),
            ("data modify storage t:s list insert 1 value {k: \"v w\"}", "Changed"),
            ("data get storage t:s list", "[1,{k:\"v w\"},1,2,5]"),
            ("data modify storage t:s list insert 9 value 1", "no place 9"),
            ("data modify storage t:s text append value 1", "not a list"),
            ("data modify storage t:s part set string storage t:s text -5", "Changed"),
            ("data modify storage t:s part set string storage t:s text 6 11", "Nothing changed"),
            ("data get storage t:s part", "world"),
            ("data modify storage t:s part set string storage t:s text 0 99", "no part"),
            ("data modify storage t:s a merge value {c:2}", "Changed"),
            ("data modify storage t:s a merge value 3", "not in braces"),
            ("data modify storage t:s sum set compute default integer {type:add,inputs:[2,3]}", "Changed"),
            ("data get storage t:s sum", "5"),
            ("data modify storage t:s copy set from storage t:s", "Changed"),
            ("data get storage t:s copy.a", "{b:1,c:2}"),
            ("data remove storage t:s copy", "Changed"),
            ("data remove storage t:s copy", "Nothing changed"),
            ("data modify storage t:s list", "Usage"),
            // Blocks
            ("setblock 3 -60 3 chest", "Placed"),
            ("data get block 3 -60 4", "no data"),
            ("data merge block 3 -60 3 {Items:[{Slot:0b,id:\"minecraft:stick\",count:3}]}", "Changed"),
            ("execute if items block 3 -60 3 container.0 stick", "count: 3"),
            ("data modify block 3 -60 3 Items append value {Slot:5b,id:\"minecraft:dirt\",count:1}", "Changed"),
            ("execute if items block 3 -60 3 container.* *", "count: 4"),
            ("data remove block 3 -60 3 Items[{Slot:0b}]", "Changed"),
            ("execute if items block 3 -60 3 container.* *", "count: 1"),
            ("data merge block 3 -60 3 {Nonsense:1}", "Nothing changed"),
            // Entities
            ("summon cow 5 -60 5", "Summoned"),
            ("data get entity @n[type=cow] Health", "10"),
            ("data merge entity @n[type=cow] {Health:4f,CustomName:\"Berta\",Tags:[\"x\"]}", "Changed"),
            ("execute if entity @e[type=cow,tag=x,name=Berta,nbt={Health:4f}]", "count: 1"),
            ("data modify entity @n[type=cow] Tags append value y", "Changed"),
            ("execute if entity @e[type=cow,tag=x,tag=y]", "count: 1"),
            ("data modify entity @n[type=cow] Pos[0] set value 6.5d", "Changed"),
            ("data get entity @n[type=cow] Pos[0]", "6.5"),
            ("data remove entity @n[type=cow] CustomName", "Changed"),
            ("execute if entity @e[type=cow,name=Berta]", "Test failed"),
            (
                "data modify entity @n[type=cow] equipment.mainhand set value {id:\"minecraft:stick\",count:1}",
                "Changed",
            ),
            ("execute if items entity @n[type=cow] weapon.mainhand stick", "count: 1"),
            ("data merge entity @n[type=cow] {Nonsense:1}", "Nothing changed"),
            ("data merge entity Anna {Health:1f}", "cannot be changed"),
            ("data get entity Anna foodLevel", "20"),
            ("data get entity @e[type=pig]", "Nothing was found"),
            ("data modify storage t:s where set from entity Anna Pos[1]", "Changed"),
            ("data get storage t:s where", "-60"),
            // Bars
            ("bossbar list", "no bars"),
            ("bossbar add t:bar {text:\"Big Boss\"}", "[Big Boss]"),
            ("bossbar add t:bar Again", "already exists"),
            ("bossbar add t:BAR Again", "not a valid ID"),
            ("bossbar list", "1 bar: t:bar"),
            ("bossbar get t:bar max", "100"),
            ("bossbar get t:nothing max", "No bossbar exists"),
            ("bossbar get t:bar players", "0 players"),
            ("bossbar set t:bar max 0", "at least 1"),
            ("bossbar set t:bar value 0", "Nothing changed"),
            ("bossbar set t:bar color green", "Set color"),
            ("bossbar set t:bar color brown", "Possible are"),
            ("bossbar set t:bar players @a[name=Ben]", "Nothing changed"),
            ("bossbar set t:bar players @a", "1 player"),
        ] {
            wrong.extend(ask(&mut rcon, line, wanted).err());
        }
        if !wrong.is_empty() {
            return Err(wrong.join("\n"));
        }
        let shown = next(&mut anna, data, 0).await?;
        assert!(String::from_utf8_lossy(&shown).contains("Big Boss"));
        // Fill, color, style and flags
        assert_eq!(shown[shown.len() - 7..], [0, 0, 0, 0, 3, 0, 0]);

        ask(&mut rcon, "scoreboard players set half n 50", "50")?;
        ask(&mut rcon, "execute store result bossbar t:bar value run scoreboard players get half n", "has 50")?;
        assert_eq!(next(&mut anna, data, 2).await?, 0.5f32.to_be_bytes());
        ask(&mut rcon, "execute store result bossbar t:bar max run scoreboard players get half n", "has 50")?;
        assert_eq!(next(&mut anna, data, 2).await?, 1.0f32.to_be_bytes());
        ask(&mut rcon, "bossbar set t:bar style notched_10", "Set style")?;
        assert_eq!(next(&mut anna, data, 4).await?, [3, 2]);
        ask(&mut rcon, "bossbar set t:bar name Small Boss", "[Small Boss]")?;
        assert!(String::from_utf8_lossy(&next(&mut anna, data, 3).await?).contains("Small Boss"));
        ask(&mut rcon, "bossbar set t:bar visible false", "Set visible")?;
        next(&mut anna, data, 1).await?;
        // What nobody sees is not sent, the next thing is the whole bar.
        ask(&mut rcon, "bossbar set t:bar value 25", "Set value")?;
        ask(&mut rcon, "bossbar set t:bar visible true", "Set visible")?;
        let shown = next(&mut anna, data, 0).await?;
        assert_eq!(shown[shown.len() - 7..], [0x3F, 0, 0, 0, 3, 2, 0]);
        ask(&mut rcon, "bossbar set t:bar players", "0 players")?;
        next(&mut anna, data, 1).await?;
        ask(&mut rcon, "bossbar set t:bar players Anna", "1 player")?;
        next(&mut anna, data, 0).await.map(drop)
    };
    check(run.await);
    drop(rcon);
    let server = server.restart();
    let mut rcon = Rcon::connect(&server.rcon, "secret").expect("RCON");
    let run = async {
        for (line, wanted) in [
            ("data get storage t:s sum", "5"),
            ("bossbar get t:bar value", "25"),
            ("bossbar get t:bar players", "0 players"),
            ("bossbar add t:other Other", "[Other]"),
        ] {
            ask(&mut rcon, line, wanted)?;
        }
        let mut anna = Client::join(data, &server.addr, "Anna", 4).await?;
        let shown = next(&mut anna, data, 0).await?;
        assert!(String::from_utf8_lossy(&shown).contains("Small Boss"));
        ask(&mut rcon, "bossbar get t:bar players", "Anna")?;
        ask(&mut rcon, "bossbar remove t:bar", "Removed")?;
        next(&mut anna, data, 1).await?;
        ask(&mut rcon, "bossbar list", "1 bar: t:other")
    };
    check(run.await);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_dragon_falls_and_returns() {
    let Some((data, path)) = data() else { return };
    let server = Running::start(&path, "dragon", "gamemode=creative\ndifficulty=peaceful\nlevel-seed=42", "");
    let mut rcon = Rcon::connect(&server.rcon, "secret").expect("RCON");
    let there = |line: &str| format!("execute in the_end {line}");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let rcon = &mut rcon;
        let y = visit_island(rcon, &mut anna).await?;
        let bar = data.packets.play_out.boss_event;
        anna.until("bar of the dragon", |_, id| id == bar).await?;
        becomes(rcon, &mut anna, &there("if entity @e[type=end_crystal]"), "count: 10", 5).await?;
        becomes(rcon, &mut anna, &there(&format!("if block 1 {y} 0 air")), "passed", 1).await?;

        // Its end opens the exit and a gateway and leaves an egg behind.
        becomes(rcon, &mut anna, &there("run kill @e[type=ender_dragon]"), "", 1).await?;
        becomes(rcon, &mut anna, &there(&format!("if block 1 {y} 0 end_portal")), "passed", 5).await?;
        becomes(rcon, &mut anna, &there(&format!("if block 0 {} 0 dragon_egg", y + 4)), "passed", 1).await?;
        let mut gateways = 0;
        for i in 0..20 {
            let (sin, cos) = (std::f64::consts::PI / 10.0 * f64::from(i)).sin_cos();
            let near = [-1, 0].iter().any(|dx| {
                [-1, 0].iter().any(|dz| {
                    let [x, z] = [(96.0 * cos).round() as i32 + dx, (96.0 * sin).round() as i32 + dz];
                    let line = there(&format!("if block {x} 75 {z} end_gateway"));
                    rcon.run(&line).is_ok_and(|answer| answer.contains("Test passed"))
                })
            });
            gateways += i32::from(near);
        }
        assert_eq!(gateways, 1);

        // One crystal on every side calls it back.
        rcon.run(&format!("execute in the_end run tp Anna 1.5 {} 1.5", y + 1)).map_err(|e| e.to_string())?;
        rest(&mut anna, 500).await;
        hold_item(rcon, &mut anna, "end_crystal", 4).await?;
        for (x, z) in [(3, 0), (-3, 0), (0, 3), (0, -3)] {
            anna.use_side(BlockPos::new(x, y, z), 1)?;
            anna.flush().await?;
        }
        becomes(rcon, &mut anna, &there("if entity @e[type=end_crystal]"), "count: 14", 5).await?;
        becomes(rcon, &mut anna, &there(&format!("if block 1 {y} 0 air")), "passed", 5).await?;
        becomes(rcon, &mut anna, &there("if entity @e[type=ender_dragon]"), "count: 1", 60).await?;
        becomes(rcon, &mut anna, &there("if entity @e[type=end_crystal]"), "count: 10", 5).await?;
        Ok::<i32, String>(y)
    };
    let y = run.await.unwrap_or_else(|e| panic!("{e}"));

    // The fight goes on after a restart, and the second death brings no second egg.
    let server = server.restart();
    let mut rcon = Rcon::connect(&server.rcon, "secret").expect("RCON");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let rcon = &mut rcon;
        becomes(rcon, &mut anna, &there("if entity @e[type=ender_dragon]"), "count: 1", 30).await?;
        becomes(rcon, &mut anna, &there(&format!("run setblock 0 {} 0 air", y + 4)), "Placed", 1).await?;
        becomes(rcon, &mut anna, &there("run kill @e[type=ender_dragon]"), "", 1).await?;
        becomes(rcon, &mut anna, &there(&format!("if block 1 {y} 0 end_portal")), "passed", 10).await?;
        becomes(rcon, &mut anna, &there(&format!("if block 0 {} 0 air", y + 4)), "passed", 1).await
    };
    check(run.await);
}

/// Puts items into the hand of someone and waits for them.
async fn hold_item(rcon: &mut Rcon, client: &mut Client, item: &str, count: i32) -> Outcome {
    let id = client.data.item_id(item).ok_or("unknown item")?;
    client.creative_slot(36, id, count)?;
    client.flush().await?;
    rcon.run("list").map(drop).map_err(|e| e.to_string())
}

#[tokio::test(flavor = "multi_thread")]
async fn the_end_is_reached_and_left() {
    let Some((data, path)) = data() else { return };
    let server = Running::start(&path, "end", "gamemode=creative\ndifficulty=peaceful\nlevel-seed=42", "");
    let mut rcon = Rcon::connect(&server.rcon, "secret").expect("RCON");
    let (end, home) = ("minecraft:the_end", "minecraft:overworld");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let rcon = &mut rcon;
        rcon.run("tp Anna 8.5 -60 12.5").map_err(|e| e.to_string())?;
        for i in -1..=1 {
            for (x, z, facing) in [(8 + i, 6, "south"), (8 + i, 10, "north"), (6, 8 + i, "east"), (10, 8 + i, "west")] {
                let eye = (x, z) != (8, 10);
                let line = format!("setblock {x} -60 {z} end_portal_frame[facing={facing},eye={eye}]");
                becomes(rcon, &mut anna, &line, "Placed", 1).await?;
            }
        }
        // The last eye opens the portal.
        hold_item(rcon, &mut anna, "ender_eye", 1).await?;
        anna.use_side(BlockPos::new(8, -60, 10), 1)?;
        sees(&mut anna, BlockPos::new(9, -60, 9), "end_portal").await?;
        rcon.run("tp Anna 8.5 -60 8.5").map_err(|e| e.to_string())?;
        let there = place_of(&mut anna, end).await?;
        assert_eq!(there, [100.5, 49.0, 0.5]);
        becomes(rcon, &mut anna, "execute in the_end if block 98 48 2 obsidian", "passed", 5).await?;

        let y = visit_island(rcon, &mut anna).await?;
        rcon.run("execute in the_end run kill @e[type=ender_dragon]").map_err(|e| e.to_string())?;
        becomes(rcon, &mut anna, &format!("execute in the_end if block 1 {y} 0 end_portal"), "passed", 5).await?;

        // The exit shows the credits once and then leads home.
        rcon.run(&format!("execute in the_end run tp Anna 1.5 {y} 0.5")).map_err(|e| e.to_string())?;
        let event = data.packets.play_out.game_event;
        anna.until("credits", |c, id| id == event && c.body().first() == Some(&4)).await?;
        anna.send(PlayIn::ClientCommand, |out| out.varint(0)).await?;
        arrives(&mut anna, home).await?;
        becomes(rcon, &mut anna, "execute at Anna if dimension overworld", "passed", 2).await?;
        rcon.run(&format!("execute in the_end run tp Anna 1.5 {y} 0.5")).map_err(|e| e.to_string())?;
        arrives(&mut anna, end).await?;
        arrives(&mut anna, home).await
    };
    check(run.await);
}

#[tokio::test(flavor = "multi_thread")]
async fn gateways_lead_to_the_outer_islands() {
    let Some((data, path)) = data() else { return };
    let server = Running::start(&path, "gateway", "gamemode=creative\ndifficulty=peaceful\nlevel-seed=42", "");
    let mut rcon = Rcon::connect(&server.rcon, "secret").expect("RCON");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let rcon = &mut rcon;
        visit_island(rcon, &mut anna).await?;
        becomes(rcon, &mut anna, "execute in the_end run setblock 40 90 0 end_gateway", "Placed", 1).await?;
        becomes(rcon, &mut anna, "execute in the_end run tp Anna 40.5 90 0.5", "Teleported", 1).await?;
        let far = |c: &Client| c.pos.is_some_and(|pos| pos[0].hypot(pos[2]) > 500.0);
        for _ in 0..4 {
            if anna.until("outer islands", |c, _| far(c)).await.is_ok() {
                break;
            }
        }
        let pos = anna.pos.unwrap_or_default();
        assert!(far(&anna), "still at {pos:?}");
        becomes(rcon, &mut anna, "execute at Anna if block ~ ~ ~ air", "passed", 1).await?;
        becomes(rcon, &mut anna, "execute at Anna if block ~ ~-1 ~ air", "failed", 1).await
    };
    check(run.await);
}

#[tokio::test(flavor = "multi_thread")]
async fn creatures_of_the_end_fight_in_their_own_way() {
    let Some((data, path)) = data() else { return };
    let server = Running::start(&path, "end-creatures", QUIET, "");
    let mut rcon = Rcon::connect(&server.rcon, "secret").expect("RCON");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let rcon = &mut rcon;
        let tell = |rcon: &mut Rcon, line: &str| rcon.run(line).map_err(|e| e.to_string());
        for line in ["gamerule spawn_mobs false", "time set 14000", "effect give Anna resistance 600 5"] {
            tell(rcon, line)?;
        }
        // Everything happens on a platform high above the ground.
        tell(rcon, "execute at Anna run fill ~-12 200 ~-12 ~12 200 ~12 grass_block")?;
        tell(rcon, "execute at Anna run tp Anna ~ 201 ~")?;
        rest(&mut anna, 500).await;

        // A bullet of a shulker makes its victim float.
        tell(rcon, "execute at Anna run summon shulker ~6 ~ ~")?;
        let (shulker, _) = meets(&mut anna, "shulker").await?;
        meets(&mut anna, "shulker_bullet").await?;
        let effect = data.packets.play_out.update_mob_effect;
        let levitation = data.effect_id("levitation").ok_or("levitation is missing")? as u8;
        let own = anna.entity;
        anna.until("levitation", |c, id| {
            let mut body = Reader::new(c.body());
            id == effect && body.varint().ok() == Some(own) && body.varint().ok() == Some(i32::from(levitation))
        })
        .await?;
        tell(rcon, "effect clear Anna levitation")?;
        // Closed it shrugs off arrows, and it takes more than a scratch to kill it.
        tell(rcon, "gamemode creative Anna")?;
        rest(&mut anna, 1500).await;
        becomes(rcon, &mut anna, "execute if entity @e[type=shulker]", "count: 1", 2).await?;
        tell(rcon, "kill @e[type=shulker]")?;
        event(&mut anna, shulker, 3).await?;

        // An enderman screams at whoever stares at it, but no arrow hits it.
        tell(rcon, "gamemode survival Anna")?;
        tell(rcon, "tp Anna ~ 201 ~")?;
        tell(rcon, "execute at Anna run summon enderman ~7 201 ~")?;
        let (enderman, _) = meets(&mut anna, "enderman").await?;
        let mut screams = false;
        for _ in 0..40 {
            tell(
                rcon,
                "execute as Anna at @s anchored eyes facing entity @e[type=enderman,limit=1] eyes run tp @s ~ ~ ~ ~ ~",
            )?;
            let wait = anna.until("scream", |c, id| shows(c, id, enderman, "Enderman.DATA_CREEPY", &[1]));
            if tokio::time::timeout(Duration::from_millis(150), wait).await.is_ok_and(|seen| seen.is_ok()) {
                screams = true;
                break;
            }
        }
        assert!(screams, "The enderman does not care");
        tell(rcon, "give Anna snowball 16")?;
        tell(
            rcon,
            "execute as Anna at @s anchored eyes facing entity @e[type=enderman,limit=1] eyes run tp @s ~ ~ ~ ~ ~",
        )?;
        rest(&mut anna, 200).await;
        let (yaw, pitch) = anna.view;
        cast(&mut anna, yaw, pitch).await?;
        event(&mut anna, enderman, 46).await?;
        becomes(rcon, &mut anna, "execute if entity @e[type=enderman]", "count: 1", 1).await?;
        tell(rcon, "kill @e[type=enderman]")?;

        // It takes blocks along, and whoever kills it gets them.
        tell(rcon, "gamemode creative Anna")?;
        tell(rcon, "execute at Anna run fill ~5 201 ~-2 ~9 204 ~2 tnt")?;
        tell(rcon, "execute at Anna run fill ~7 201 ~ ~7 204 ~ air")?;
        tell(rcon, "execute at Anna run summon enderman ~7 201 ~")?;
        let (enderman, _) = meets(&mut anna, "enderman").await?;
        let mut block = Vec::new();
        block.varint(i32::from(data.parse_state("minecraft:tnt").ok_or("no tnt")?));
        let carried = "Enderman.DATA_CARRY_STATE";
        let mut taken = false;
        for _ in 0..4 {
            taken = taken || anna.until("block", |c, id| shows(c, id, enderman, carried, &block)).await.is_ok();
        }
        assert!(taken, "The enderman takes nothing");
        tell(rcon, "kill @e[type=enderman]")?;
        let mut item = vec![1];
        item.varint(data.item_id("tnt").ok_or("no tnt")?);
        let ids = &data.packets.play_out;
        anna.until("dropped block", |c, id| {
            id == ids.set_entity_data && c.body().windows(item.len()).any(|part| part == item)
        })
        .await?;

        // Endermen and endermites are enemies.
        tell(rcon, "execute at Anna run fill ~5 201 ~-2 ~9 204 ~2 air")?;
        tell(rcon, "execute at Anna run summon enderman ~7 201 ~")?;
        let (enderman, _) = meets(&mut anna, "enderman").await?;
        tell(rcon, "execute at Anna run summon endermite ~5 201 ~")?;
        let (endermite, _) = meets(&mut anna, "endermite").await?;
        harms(&mut anna, enderman, endermite).await
    };
    check(run.await);
}

#[tokio::test(flavor = "multi_thread")]
async fn cities_are_guarded_and_beds_explode() {
    let Some((data, path)) = data() else { return };
    let server = Running::start(&path, "city", "gamemode=creative\ndifficulty=normal\nlevel-seed=42", "");
    let mut rcon = Rcon::connect(&server.rcon, "secret").expect("RCON");
    let there = |line: &str| format!("execute in the_end {line}");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let rcon = &mut rcon;
        becomes(rcon, &mut anna, &there("run tp Anna 2264 150 2296"), "", 1).await?;
        arrives(&mut anna, "minecraft:the_end").await?;
        becomes(rcon, &mut anna, &there("if entity @e[type=shulker]"), "passed", 40).await?;

        // Only endermen appear here on their own.
        becomes(rcon, &mut anna, &there("if entity @e[type=enderman]"), "passed", 40).await?;
        for kind in ["zombie", "creeper", "skeleton", "spider"] {
            becomes(rcon, &mut anna, &there(&format!("if entity @e[type={kind}]")), "failed", 1).await?;
        }

        // A bed explodes.
        becomes(rcon, &mut anna, &there("run fill 2262 180 2294 2266 180 2298 obsidian"), "", 1).await?;
        becomes(rcon, &mut anna, &there("run tp Anna 2264.5 181 2296.5"), "", 1).await?;
        rest(&mut anna, 500).await;
        let (foot, head) = (BlockPos::new(2264, 181, 2294), BlockPos::new(2264, 181, 2293));
        for (pos, part) in [(foot, "foot"), (head, "head")] {
            let line = format!("run setblock {} {} {} red_bed[facing=north,part={part}]", pos.x, pos.y, pos.z);
            becomes(rcon, &mut anna, &there(&line), "Placed", 1).await?;
        }
        anna.use_on(foot)?;
        anna.flush().await?;
        becomes(rcon, &mut anna, &there("if block 2264 181 2294 red_bed"), "failed", 3).await?;

        // Bottles catch the breath of the dragon, and the cloud shrinks.
        becomes(rcon, &mut anna, "gamemode survival Anna", "", 1).await?;
        becomes(rcon, &mut anna, "effect give Anna resistance 600 5", "", 1).await?;
        becomes(rcon, &mut anna, "clear Anna", "", 1).await?;
        becomes(rcon, &mut anna, "give Anna glass_bottle 2", "", 1).await?;
        becomes(rcon, &mut anna, &there("run summon area_effect_cloud 2264.5 181 2296.5"), "", 1).await?;
        meets(&mut anna, "area_effect_cloud").await?;
        let breath = data.registry_id("minecraft:sound_event", "minecraft:item.bottle.fill_dragonbreath");
        let mut wanted = Vec::new();
        wanted.varint(breath.ok_or("no such sound")? + 1);
        cast(&mut anna, 0.0, -60.0).await?;
        let ids = &data.packets.play_out;
        anna.until("bottled breath", |c, id| id == ids.sound && c.body().starts_with(&wanted)).await
    };
    check(run.await);
}

#[tokio::test(flavor = "multi_thread")]
async fn blows_bring_the_dragon_down() {
    let Some((data, path)) = data() else { return };
    let server = Running::start(&path, "slayer", "gamemode=survival\ndifficulty=easy\nlevel-seed=42", "");
    let mut rcon = Rcon::connect(&server.rcon, "secret").expect("RCON");
    let there = |line: &str| format!("execute in the_end {line}");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let rcon = &mut rcon;
        for line in [
            "gamerule spawn_mobs false",
            "effect give Anna resistance 600 5",
            "effect give Anna slow_falling 600 1",
            "effect give Anna strength 600 60",
        ] {
            becomes(rcon, &mut anna, line, "", 1).await?;
        }
        // The dragon has to be noticed as soon as it appears.
        becomes(rcon, &mut anna, &there("run tp Anna 0.5 90 0.5"), "", 1).await?;
        let mut dragon = None;
        for _ in 0..4 {
            if dragon.is_none() {
                dragon = meets(&mut anna, "ender_dragon").await.ok();
            }
        }
        let (dragon, _) = dragon.ok_or("no dragon")?;
        let y = visit_island(rcon, &mut anna).await?;
        becomes(rcon, &mut anna, &there("run kill @e[type=end_crystal]"), "", 1).await?;
        let line = there("at @e[type=ender_dragon] run tp Anna ~ ~1 ~");

        // Blow by blow, until it begins to dissolve.
        let ids = &data.packets.play_out;
        let level = |c: &Client, id: i32| {
            let mut r = Reader::new(c.body());
            (id == ids.set_experience).then(|| r.f32().and_then(|_| r.varint()).unwrap_or(0))
        };
        let mut levels = 0;
        for _ in 0..60 {
            becomes(rcon, &mut anna, &line, "", 1).await?;
            for part in 0..=8 {
                anna.send(PlayIn::Attack, |out| out.varint(dragon + part)).await?;
            }
            anna.flush().await?;
            let seen = anna.until("experience", |c, id| {
                levels = levels.max(level(c, id).unwrap_or(0));
                levels > 0
            });
            if tokio::time::timeout(Duration::from_millis(700), seen).await.is_ok_and(|seen| seen.is_ok()) {
                break;
            }
        }
        assert!(levels > 0, "The dragon does not give in");
        // The first dragon is worth 12000 points, which is a good 68 levels.
        for _ in 0..3 {
            let done = anna.until("the end of the dragon", |c, id| {
                levels = levels.max(level(c, id).unwrap_or(0));
                levels >= 68
            });
            if done.await.is_ok() {
                break;
            }
        }
        assert!(levels >= 68, "{levels} levels");
        becomes(rcon, &mut anna, &there("if entity @e[type=ender_dragon]"), "failed", 5).await?;
        becomes(rcon, &mut anna, &there(&format!("if block 0 {} 0 dragon_egg", y + 4)), "passed", 5).await
    };
    check(run.await);
}

/// Food gets done over the flames, a shovel puts them out, and pots take plants.
#[tokio::test(flavor = "multi_thread")]
async fn campfires_roast_and_pots_hold_plants() {
    let Some((data, path)) = data() else { return };
    let mut server = Running::start(&path, "hearth", "difficulty=peaceful", "");
    server.say("gamerule spawn_mobs false");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let [x, y, z] = anna.pos.unwrap_or_default().map(|v| v.floor() as i32);
        let (fire, pot) = (BlockPos::new(x + 2, y, z), BlockPos::new(x, y, z + 2));
        server.say(&format!("setblock {} {y} {z} campfire", fire.x));
        server.say(&format!("setblock {x} {y} {} flower_pot", pot.z));
        sees(&mut anna, pot, "flower_pot").await?;

        hold(&mut server, &mut anna, "beef", 1).await?;
        anna.use_on(fire)?;
        anna.flush().await?;
        let content = data.packets.play_out.block_entity_data;
        let shown = |c: &Client, id: i32| id == content && c.body().windows(14).any(|part| part == b"minecraft:beef");
        anna.until("the beef on the fire", shown).await?;

        hold(&mut server, &mut anna, "poppy", 1).await?;
        anna.use_on(pot)?;
        anna.flush().await?;
        sees(&mut anna, pot, "potted_poppy").await?;
        server.say("clear Anna");
        rest(&mut anna, 300).await;
        anna.use_on(pot)?;
        anna.flush().await?;
        sees(&mut anna, pot, "flower_pot").await?;

        // Half a minute until it is done
        for _ in 0..2 {
            rest(&mut anna, 10_000).await;
        }
        meets(&mut anna, "item").await?;
        hold(&mut server, &mut anna, "iron_shovel", 1).await?;
        anna.use_on(fire)?;
        anna.flush().await?;
        sees(&mut anna, fire, "campfire[lit=false]").await
    };
    check(run.await);
    server.stop();
}

/// A bee collects nectar, moves into the hive and leaves it when it burns. Whoever takes the honey gets stung.
#[tokio::test(flavor = "multi_thread")]
async fn bees_work_and_defend_their_honey() {
    let Some((data, path)) = data() else { return };
    let mut server = Running::start(&path, "bees", QUIET, "");
    for rule in ["spawn_mobs false", "random_tick_speed 0", "advance_time false", "advance_weather false"] {
        server.say(&format!("gamerule {rule}"));
    }
    server.say("time set noon");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let [x, y, z] = anna.pos.unwrap_or_default().map(|v| v.floor() as i32);
        let hive = BlockPos::new(x + 2, y + 1, z);
        server.say(&format!("setblock {} {} {z} beehive[facing=north]", hive.x, hive.y));
        for i in 0..3 {
            server.say(&format!("setblock {} {y} {} dandelion", x + 3 + i, z - 3));
        }
        server.say(&format!("summon bee {}.5 {}.5 {}.5", x + 3, y + 1, z - 3));
        let (bee, _) = meets(&mut anna, "bee").await?;
        let flags = "Bee.DATA_FLAGS_ID";
        let mut laden = Err(String::new());
        for _ in 0..6 {
            laden = anna.until("nectar", |c, id| shows(c, id, bee, flags, &[8])).await;
            if laden.is_ok() {
                break;
            }
        }
        laden?;
        let gone = data.packets.play_out.remove_entities;
        let mut wanted = vec![1];
        wanted.varint(bee);
        let mut home = Err(String::new());
        for _ in 0..3 {
            home = anna.until("the way home", |c, id| id == gone && c.body() == wanted).await;
            if home.is_ok() {
                break;
            }
        }
        home?;

        // A flame drives it out again.
        server.say(&format!("setblock {} {} {z} netherrack", hive.x + 1, hive.y - 1));
        server.say(&format!("setblock {} {} {z} fire", hive.x + 1, hive.y));
        meets(&mut anna, "bee").await?;
        server.say(&format!("setblock {} {} {z} air", hive.x + 1, hive.y));

        server.say(&format!("setblock {} {} {z} beehive[facing=north,honey_level=5]", hive.x, hive.y));
        sees(&mut anna, hive, "beehive[facing=north,honey_level=5]").await?;
        hold(&mut server, &mut anna, "shears", 1).await?;
        anna.use_on(hive)?;
        anna.flush().await?;
        sees(&mut anna, hive, "beehive[facing=north,honey_level=0]").await?;
        // It stings once and keeps the mark of it.
        let mut stung = Err(String::new());
        for _ in 0..2 {
            stung = anna
                .until("a sting", |c, id| {
                    let kind = c.data.packets.play_out.set_entity_data;
                    let (index, _) = c.data.field(flags).unwrap_or_default();
                    id == kind && c.body().windows(3).any(|part| part[..2] == [index, 0] && part[2] & 4 != 0)
                })
                .await;
            if stung.is_ok() {
                break;
            }
        }
        stung
    };
    check(run.await);
    server.stop();
}

/// Whoever comes too close to a horse left behind by lightning faces four horsemen.
#[tokio::test(flavor = "multi_thread")]
async fn a_skeleton_horse_is_a_trap() {
    let Some((data, path)) = data() else { return };
    let mut server = Running::start(&path, "horsemen", QUIET, "");
    server.say("gamerule spawn_mobs false");
    server.say("time set midnight");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        server.say("gamemode creative Anna");
        server.say("event trap Anna");
        let (horse, [x, y, z]) = meets(&mut anna, "skeleton_horse").await?;
        // Nothing happens at a distance.
        rest(&mut anna, 500).await;
        server.say(&format!("tp Anna {x} {y} {}", z + 2.0));
        // Four skeletons, and each of them sits on a horse of its own.
        let seats = data.packets.play_out.set_passengers;
        let (mut skeletons, mut mounts) = (Vec::new(), HashMap::new());
        anna.until("four horsemen", |c, id| {
            skeletons.extend(appeared(c, id, "skeleton").map(|(skeleton, _)| skeleton));
            if id == seats {
                let mut r = Reader::new(c.body());
                if let (Ok(mount), Ok(1), Ok(rider)) = (r.varint(), r.varint(), r.varint()) {
                    mounts.insert(rider, mount);
                }
            }
            skeletons.len() == 4 && skeletons.iter().all(|skeleton| mounts.contains_key(skeleton))
        })
        .await?;
        let steeds: HashSet<i32> = skeletons.iter().map(|skeleton| mounts[skeleton]).collect();
        assert!(steeds.len() == 4 && steeds.contains(&horse));
        // At first nothing can harm them.
        rest(&mut anna, 4000).await;
        server.say("kill @e[type=skeleton]");
        event(&mut anna, skeletons[3], 3).await
    };
    check(run.await);
    server.stop();
}

/// What falls out of a frame lands in front of the wall and not inside it.
#[tokio::test(flavor = "multi_thread")]
async fn frames_drop_their_items_in_front_of_the_wall() {
    let Some((data, path)) = data() else { return };
    let mut server = Running::start(&path, "frames", "difficulty=peaceful", "");
    let mut rcon = Rcon::connect(&server.rcon, "secret").expect("RCON");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        server.say("fill 4 -60 5 5 -57 11 stone");
        server.say("tp Anna 1.2 -60 8.5");
        anna.until("place", |c, _| c.pos == Some([1.2, -60.0, 8.5])).await?;
        let inside = "execute if entity @e[type=item,x=4.2,y=-61,z=4,dx=1,dy=5,dz=8]";
        for round in 0..10 {
            server.say("gamemode creative Anna");
            hold(&mut server, &mut anna, "item_frame", 1).await?;
            anna.use_side(BlockPos::new(4, FLOOR + 1, 8), 4)?;
            anna.flush().await?;
            let (frame, _) = meets(&mut anna, "item_frame").await?;
            hold(&mut server, &mut anna, "elytra", 1).await?;
            touch(&mut anna, frame).await?;
            rest(&mut anna, 100).await;
            server.say("clear Anna");
            server.say("gamemode survival Anna");
            // First the content comes off, then the frame itself.
            for item in ["the elytra", "the frame"] {
                anna.send(PlayIn::Attack, |out| out.varint(frame)).await?;
                meets(&mut anna, "item").await.map_err(|e| format!("{item}, round {round}: {e}"))?;
            }
            // Otherwise she sometimes picks up what falls towards her.
            server.say("gamemode spectator Anna");
            rest(&mut anna, 700).await;
            let stuck = rcon.run(inside).map_err(|e| e.to_string())?;
            if stuck.contains("count") {
                return Err(format!("round {round}: something is stuck in the wall: {stuck}"));
            }
            becomes(&mut rcon, &mut anna, "execute if entity @e[type=item]", "count: 2", 2).await?;
            server.say("kill @e[type=item]");
        }
        Ok(())
    };
    check(run.await);
    server.stop();
}
