//! Starts the finished server and talks to it as a client.
//!
//! Without game data (`rustcraft setup`) these tests are skipped.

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

        // The dragon comes with its bar, attacks and takes its time to die.
        server.say(&format!("summon ender_dragon {:.1} {:.1} {z:.1}", x + 20.0, y + 25.0));
        let (dragon, _) = meets(&mut anna, "ender_dragon").await?;
        anna.until("bar of the dragon", |_, id| id == ids.boss_event).await?;
        server.say("kill ender_dragon");
        event(&mut anna, dragon, 3).await?;
        let gone = |c: &Client, id: i32| {
            let mut r = Reader::new(c.body());
            id == ids.remove_entities && r.varint().is_ok_and(|n| (0..n).any(|_| r.varint().is_ok_and(|e| e == dragon)))
        };
        if anna.until("end of the dragon", |c, id| gone(c, id)).await.is_err() {
            anna.until("end of the dragon", |c, id| gone(c, id)).await?;
        }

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
