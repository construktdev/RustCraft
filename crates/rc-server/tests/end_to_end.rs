//! Startet den fertigen Server und spricht als Client mit ihm.
//!
//! Ohne Spieldaten (`rustcraft setup`) werden diese Tests uebersprungen.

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
        eprintln!("uebersprungen: {} fehlt", path.display());
        return None;
    }
    Some((rc_data::init(&path).expect("Spieldaten lesbar"), path))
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
    TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr()).expect("freier Anschluss").port()
}

impl Running {
    /// Neuer Server in einem leeren Ordner.
    fn start(path: &Path, name: &str, properties: &str, settings: &str) -> Self {
        Self::start_program(Path::new(env!("CARGO_BIN_EXE_rustcraft")), path, name, properties, settings)
    }

    fn start_program(program: &Path, path: &Path, name: &str, properties: &str, settings: &str) -> Self {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("e2e-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("plugins")).expect("Ordner");
        let (port, rcon) = (free_port(), free_port());
        let base = format!(
            "server-ip=127.0.0.1\nserver-port={port}\nonline-mode=false\nlevel-type=flat\nview-distance=4\n\
             spawn-protection=0\nenable-rcon=true\nrcon.port={rcon}\nrcon.password=geheim\n{properties}\n"
        );
        std::fs::write(dir.join("server.properties"), base).expect("schreiben");
        let network = "[network]\nconnection-throttle-ms = 0\n";
        std::fs::write(dir.join("rustcraft.toml"), format!("{network}{settings}\n")).expect("schreiben");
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
            .expect("Server startet");
        let log = Arc::new(Mutex::new(String::new()));
        let (sink, output) = (log.clone(), child.stdout.take().expect("Ausgabe"));
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                let mut log = sink.lock().expect("Protokoll");
                log.push_str(&line);
                log.push('\n');
            }
        });
        let input = child.stdin.take().expect("Eingabe");
        let server = Self { child, input, log, program, dir, path, addr, rcon };
        server.wait_for("Bereit auf");
        server
    }

    fn wait_for(&self, text: &str) {
        let end = Instant::now() + Duration::from_secs(30);
        while !self.log.lock().expect("Protokoll").contains(text) {
            assert!(Instant::now() < end, "`{text}` fehlt im Protokoll:\n{}", self.log.lock().expect("Protokoll"));
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn say(&mut self, line: &str) {
        writeln!(self.input, "{line}").expect("Konsole");
    }

    fn stop(&mut self) {
        self.say("stop");
        let status = self.child.wait().expect("Ende");
        assert!(status.success(), "{status}");
    }

    /// Beendet den Server und startet ihn mit demselben Ordner neu.
    fn restart(mut self) -> Self {
        self.stop();
        let (program, path, dir) = (self.program.clone(), self.path.clone(), self.dir.clone());
        Self::launch(program, path, dir, self.addr.clone(), self.rcon.clone())
    }

    async fn join(&self, data: &'static GameData, name: &str) -> Result<Client, String> {
        let mut client = Client::join(data, &self.addr, name, 4).await?;
        client.until("Einstieg", |c, _| c.pos.is_some()).await?;
        Ok(client)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if std::thread::panicking() {
            eprintln!("--- Protokoll\n{}", self.log.lock().map(|l| l.clone()).unwrap_or_default());
        }
    }
}

async fn hears(client: &mut Client, text: &str) -> Outcome {
    let chat = client.data.packets.play_out.system_chat;
    client.until(text, |c, id| id == chat && c.text().is_some_and(|t| t.contains(text))).await
}

/// Wartet auf eine Blockaenderung an genau dieser Stelle.
async fn sees(client: &mut Client, pos: BlockPos, block: &str) -> Outcome {
    let data = client.data;
    let mut wanted = Vec::new();
    wanted.position(pos);
    wanted.varint(i32::from(data.parse_state(block).ok_or("unbekannter Block")?));
    client.until(block, |c, id| id == data.packets.play_out.block_update && c.body() == wanted).await
}

fn check(outcome: Outcome) {
    if let Err(e) = outcome {
        panic!("{e}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn players_meet_talk_and_build() {
    let Some((data, path)) = data() else { return };
    let mut server = Running::start(&path, "treffen", "gamemode=creative\nmotd=&aPruefstand", "");
    let run = async {
        let status = Client::status(data, &server.addr).await?;
        assert!(status.contains("\"protocol\":777") && status.contains("Pruefstand"), "{status}");

        let mut anna = server.join(data, "Anna").await?;
        let mut chunks = 0;
        let ids = &data.packets.play_out;
        anna.until("81 Chunks", |_, id| {
            chunks += usize::from(id == ids.level_chunk_with_light);
            chunks >= 81
        })
        .await?;
        let mut ben = server.join(data, "Ben").await?;
        hears(&mut anna, "Ben ist dem Spiel beigetreten").await?;
        ben.say("Hallo &cAnna").await?;
        hears(&mut anna, "<Ben> Hallo &cAnna").await?;

        // Bauen: Ben setzt, Anna sieht es und umgekehrt.
        let [x, y, z] = ben.pos.unwrap_or_default().map(|v| v.floor() as i32);
        let ground = BlockPos::new(x + 2, y - 1, z);
        let above = BlockPos::new(x + 2, y, z);
        ben.creative_slot(36, data.item_id("minecraft:stone").ok_or("Stein fehlt")?, 1)?;
        ben.use_on(ground)?;
        ben.flush().await?;
        sees(&mut anna, above, "stone").await?;
        anna.dig(above)?;
        anna.flush().await?;
        sees(&mut ben, above, "air").await?;

        // Ohne Rechte gibt es keine Befehle.
        ben.command("gamemode survival").await?;
        hears(&mut ben, "Berechtigung").await?;
        Ok(())
    };
    check(run.await);
    server.say("op Ben");
    server.wait_for("Ben ist nun Operator");
    server.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn worlds_and_players_survive_a_restart() {
    let Some((data, path)) = data() else { return };
    let mut server = Running::start(&path, "neustart", "gamemode=creative", "");
    server.say("op Anna");
    server.wait_for("Anna ist nun Operator");
    let gold = BlockPos::new(3, -60, 3);
    let place = [33.5, -60.0, -17.5];
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        anna.command("setblock 3 -60 3 gold_block").await?;
        sees(&mut anna, gold, "gold_block").await?;
        anna.command("tp 33.5 -60 -17.5").await?;
        anna.until("neuer Ort", |c, _| c.pos == Some(place)).await?;
        anna.command("give Anna diamond 5").await?;
        hears(&mut anna, "5x diamond").await?;
        // In dieser Rinne braucht Lava 30 Ticks bis ins naechste Feld. Vorher endet der Server.
        anna.command("setblock 37 -61 -17 air").await?;
        sees(&mut anna, BlockPos::new(37, -61, -17), "air").await?;
        anna.command("setblock 36 -61 -17 lava").await?;
        sees(&mut anna, BlockPos::new(36, -61, -17), "lava").await
    };
    check(run.await);

    // Ort, Rechte, Inventar und Welt stammen nun von der Festplatte.
    let server = server.restart();
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        assert_eq!(anna.pos, Some(place));
        // Die Lava fliesst weiter, ohne dass sie jemand anstoesst.
        sees(&mut anna, BlockPos::new(37, -61, -17), "lava[level=2]").await?;
        anna.command("setblock 3 -60 3 gold_block").await?;
        hears(&mut anna, "Dort steht dieser Block bereits").await?;
        anna.command("clear Anna diamond").await?;
        hears(&mut anna, "5 Gegenstaende entfernt").await
    };
    check(run.await);
}

#[tokio::test(flavor = "multi_thread")]
async fn tools_and_compost_change_blocks() {
    let Some((data, path)) = data() else { return };
    let server = Running::start(&path, "werkzeuge", "gamemode=creative", "");
    let mut rcon = Rcon::connect(&server.rcon, "geheim").expect("RCON");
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
            // Kuchen fuellt immer eine Stufe. Oben reift der Inhalt, danach gibt es Knochenmehl.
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
    /// Art der naechsten Aenderung an der Leiste und ihr Inhalt
    async fn next(client: &mut Client, data: &GameData, action: u8) -> Result<Vec<u8>, String> {
        let wanted = |c: &Client, id: i32| id == data.packets.play_out.boss_event && c.body()[16] == action;
        client.until("Leiste", wanted).await?;
        Ok(client.body()[17..].to_vec())
    }
    let Some((data, path)) = data() else { return };
    let server = Running::start(&path, "leiste", "", "[chat]\nboss-bar = \"RAM {ram} MB, TPS {tps}\"");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let shown = String::from_utf8_lossy(&next(&mut anna, data, 0).await?).into_owned();
        let memory = shown.split("RAM ").nth(1).and_then(|rest| rest.split(' ').next()?.parse::<u32>().ok());
        assert!(memory.is_some_and(|mb| (5..4000).contains(&mb)) && shown.contains(" MB, TPS "), "{shown}");
        let fill = next(&mut anna, data, 2).await?;
        let fill = f32::from_be_bytes(fill[..4].try_into().expect("Fuellung"));
        assert!(fill > 0.0 && fill <= 1.0, "{fill}");
        assert!(String::from_utf8_lossy(&next(&mut anna, data, 3).await?).contains("TPS"));

        let settings = "[network]\nconnection-throttle-ms = 0\n[chat]\nboss-bar = \"\"\n";
        std::fs::write(server.dir.join("rustcraft.toml"), settings).map_err(|e| e.to_string())?;
        Rcon::connect(&server.rcon, "geheim").and_then(|mut r| r.run("reload")).map_err(|e| e.to_string())?;
        next(&mut anna, data, 1).await.map(drop)
    };
    run.await.unwrap_or_else(|e: String| panic!("{e}"));
}

#[tokio::test(flavor = "multi_thread")]
async fn example_scripts_work() {
    let Some((data, path)) = data() else { return };
    let server = Running::start(&path, "skripte", "gamemode=creative", "");
    let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/plugins");
    for entry in std::fs::read_dir(examples).expect("Beispiele").flatten() {
        std::fs::copy(entry.path(), server.dir.join("plugins").join(entry.file_name())).expect("kopieren");
    }
    let mut rcon = Rcon::connect(&server.rcon, "geheim").expect("RCON");
    rcon.run("reload").expect("neu laden");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        hears(&mut anna, "zum ersten Mal hier").await?;
        anna.command("besuche").await?;
        hears(&mut anna, "Du warst schon 1-mal hier").await?;

        anna.command("home").await?;
        hears(&mut anna, "Setze zuerst").await?;
        let home = anna.pos;
        anna.command("sethome").await?;
        hears(&mut anna, "Zuhause gespeichert").await?;
        rcon.run("tp Anna 60 -60 60").map_err(|e| e.to_string())?;
        anna.until("weit weg", |c, _| c.pos == Some([60.5, -60.0, 60.5])).await?;
        anna.command("home").await?;
        anna.until("daheim", |c, _| c.pos == home).await?;

        // Das Schutzgebiet haelt Abbauende auf, bis sie Operator sind.
        let [x, y, z] = home.unwrap_or_default().map(|v| v.floor() as i32);
        let ground = BlockPos::new(x + 1, y - 1, z + 1);
        anna.dig(ground)?;
        anna.flush().await?;
        hears(&mut anna, "Dieses Gebiet ist geschuetzt").await?;
        rcon.run("op Anna").map_err(|e| e.to_string())?;
        anna.dig(ground)?;
        anna.flush().await?;
        sees(&mut anna, ground, "air").await
    };
    check(run.await);
    assert!(rcon.run("plugins").expect("Antwort").contains("schutzgebiet"));
}

#[tokio::test(flavor = "multi_thread")]
async fn native_plugins_hook_into_the_game() {
    let Some((data, path)) = data() else { return };
    // `cargo test` baut die Beispiele neben das Programm.
    let programs = Path::new(env!("CARGO_BIN_EXE_rustcraft")).with_file_name("examples");
    let program = programs.join(format!("native_plugin{}", std::env::consts::EXE_SUFFIX));
    if !program.exists() {
        eprintln!("Uebersprungen: {} fehlt", program.display());
        return;
    }
    let server = Running::start_program(&program, &path, "erweiterung", "gamemode=creative", "");
    let mut rcon = Rcon::connect(&server.rcon, "geheim").expect("RCON");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let home = anna.pos.unwrap_or_default();
        let [x, y, z] = home.map(|v| v.floor() as i32);
        let ground = BlockPos::new(x + 1, y - 1, z + 1);
        anna.dig(ground)?;
        anna.flush().await?;
        sees(&mut anna, ground, "air").await?;
        anna.command("rangliste").await?;
        hears(&mut anna, "1. Anna: 1").await?;

        // Ein Schleimblock unter den Fuessen wird zum Sprungfeld.
        rcon.run(&format!("setblock {x} {} {z} slime_block", y - 1)).map_err(|e| e.to_string())?;
        sees(&mut anna, BlockPos::new(x, y - 1, z), "slime_block").await?;
        anna.walk_to(home, 0.0, true)?;
        anna.flush().await?;
        let motion = data.packets.play_out.set_entity_motion;
        anna.until("Absprung", |_, id| id == motion).await
    };
    check(run.await);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_real_proxy_may_forward_players() {
    let Some((data, path)) = data() else { return };
    let settings = "[proxy]\nvelocity = true\nvelocity-secret = \"streng geheim\"";
    let server = Running::start(&path, "proxy", "", settings);
    let run = async {
        let refused = |result: Result<Client, String>| match result {
            Ok(_) => Err("trotzdem eingelassen".to_owned()),
            Err(e) if e.contains("nur ueber den Proxy") => Ok(()),
            Err(e) => Err(format!("andere Ablehnung: {e}")),
        };
        refused(Client::join(data, &server.addr, "Anna", 4).await)?;
        refused(Client::join_as_proxy(data, &server.addr, "Anna", "203.0.113.7", "geraten!").await)?;
        let mut anna = Client::join_as_proxy(data, &server.addr, "Anna", "203.0.113.7", "streng geheim").await?;
        anna.until("Einstieg", |c, _| c.pos.is_some()).await
    };
    check(run.await);
    // Name, Kennung und Adresse stammen vom Proxy.
    server.wait_for("Anna[203.0.113.7:");
}

#[tokio::test(flavor = "multi_thread")]
async fn remote_console_answers_and_locks_out() {
    let Some((data, path)) = data() else { return };
    let server = Running::start(&path, "rcon", "", "");
    let mut rcon = Rcon::connect(&server.rcon, "geheim").expect("RCON");
    let run = async {
        let _anna = server.join(data, "Anna").await?;
        let list = rcon.run("list").map_err(|e| e.to_string())?;
        assert!(list.contains("Anna"), "{list}");
        // Lange Antworten kommen in mehreren Teilen an.
        let help = rcon.run("help").map_err(|e| e.to_string())?;
        assert!(help.contains("gamemode") && help.contains("whitelist"), "{help}");
        assert!(rcon.run("quatsch").map_err(|e| e.to_string())?.contains("quatsch"));
        Ok(())
    };
    check(run.await);
    assert!(Rcon::connect(&server.rcon, "falsch").is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn players_come_in_over_ipv4_and_ipv6() {
    let Some((data, path)) = data() else { return };
    if TcpListener::bind("[::1]:0").is_err() {
        eprintln!("uebersprungen: Dieser Rechner hat kein IPv6");
        return;
    }
    let server = Running::start(&path, "adressen", "server-ip=127.0.0.1, ::1", "");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        let other = server.addr.replace("127.0.0.1", "[::1]");
        let mut ben = Client::join(data, &other, "Ben", 4).await?;
        hears(&mut anna, "Ben ist dem Spiel beigetreten").await?;
        ben.until("Einstieg", |c, _| c.pos.is_some()).await?;
        ben.send(PlayIn::ChatCommand, |out| out.string("me winkt")).await?;
        hears(&mut anna, "Ben winkt").await
    };
    check(run.await);
}

#[tokio::test(flavor = "multi_thread")]
async fn abuse_is_cut_off() {
    let Some((data, path)) = data() else { return };
    let server = Running::start(&path, "missbrauch", "", "max-packets-per-second = 200\nmax-connections-per-ip = 2");
    let run = async {
        // Eine Paketflut trennt der Server, andere Spieler merken nichts davon.
        let mut anna = server.join(data, "Anna").await?;
        let mut flood = server.join(data, "Flut").await?;
        for _ in 0..5000 {
            flood.queue(PlayIn::Punch, |_| {})?;
        }
        let _ = flood.flush().await;
        let ended = flood.until("nie", |_, _| false).await;
        assert!(ended.is_err_and(|e| !e.contains("vergeblich")), "Flut wurde nicht getrennt");
        hears(&mut anna, "Flut hat das Spiel verlassen").await?;

        // Unlesbare Pakete ebenfalls.
        let mut junk = server.join(data, "Unfug").await?;
        junk.send(PlayIn::UseItemOn, |out| out.extend_from_slice(&[9; 3])).await?;
        assert!(junk.until("nie", |_, _| false).await.is_err_and(|e| !e.contains("vergeblich")));
        hears(&mut anna, "Unfug hat das Spiel verlassen").await?;

        // Doppelte Namen: die neue Verbindung ersetzt die alte.
        let _again = server.join(data, "Anna").await?;
        assert!(anna.until("nie", |_, _| false).await.is_err_and(|e| !e.contains("vergeblich")));
        Ok(())
    };
    check(run.await);
}

/// Kennung und Ort einer Entitaet dieser Art, falls das letzte Paket sie vorstellt.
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
    found.ok_or_else(|| "verloren".to_owned())
}

/// Wartet auf ein Ereignis dieser Entitaet, etwa 3 fuer ihren Tod.
async fn event(client: &mut Client, entity: i32, wanted: u8) -> Outcome {
    let kind = client.data.packets.play_out.entity_event;
    client
        .until(&format!("Ereignis {wanted}"), |c, id| {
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
        // Er kommt von allein und schlaegt zu.
        anna.until("Schaden durch den Zombie", |c, id| {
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
        // Die Erfahrung kommt kurz vor dem Umfallen an.
        anna.until("Erfahrung", |_, id| id == ids.set_experience).await?;
        event(&mut anna, zombie, 3).await?;
        Ok(())
    };
    check(run.await);
    server.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn cows_breed_and_survive_a_restart() {
    let Some((data, path)) = data() else { return };
    let mut server = Running::start(&path, "kuehe", QUIET, "");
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
    server.say("gamerule");
    let run = async {
        let mut anna = server.join(data, "Anna").await?;
        server.say("kill cow");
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
    let mut server = Running::start(&path, "nacht", QUIET, "");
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
        // In der Nacht erscheint bald etwas, aber nie in unmittelbarer Naehe.
        let mut far = None;
        let hostile = ["zombie", "skeleton", "creeper", "spider", "enderman", "witch", "slime", "zombie_villager"];
        anna.until("Monster", |c, id| {
            far = hostile.iter().find_map(|kind| appeared(c, id, kind));
            far.is_some()
        })
        .await?;
        let pos = far.map(|(_, pos)| pos).unwrap_or_default();
        let away = ((pos[0] - x).powi(2) + (pos[2] - z).powi(2)).sqrt();
        assert!(away > 20.0, "zu nah: {away}");
        Ok(())
    };
    check(run.await);
    server.stop();
}
