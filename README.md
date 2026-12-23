# RustCraft

Ein eigenständiger, Minecraft-kompatibler Server in Rust, im Geist von Paper: schnell, konfigurierbar und mit den
Verwaltungsfunktionen, die man von dort kennt. Spieler verbinden sich mit dem unveränderten Spiel, **Java Edition 26.3**
(Protokoll 777).

RustCraft ist eine Neuentwicklung anhand des öffentlich dokumentierten Netzwerkprotokolls. Es enthält keinen Code und
keine Spieldateien von Mojang oder PaperMC und steht mit beiden in keiner Verbindung.

> **Vorab:** Der Schwerpunkt liegt auf Bauen, Überleben und Spieler gegen Spieler in der Oberwelt. Mobs, Dörfer,
> Redstone, Nether und Ende gibt es nicht, und Bukkit- oder Paper-Plugins (`.jar`) laufen hier nicht.
> Alles Weitere steht unter [Grenzen](#grenzen).

## Schnellstart

Du brauchst Rust, eine Installation von Minecraft 26.3 (einmal im Launcher gestartet) und ein JDK ab Version 25.

```powershell
cargo run --release -- setup
```

Das liest einmalig Kennungen, Rezepte, Beutetabellen und Blockeigenschaften aus deiner eigenen Spielinstallation und
legt sie in `data/26.3.rcdata` ab. Dauert etwa 15 Sekunden. Die Datei stammt aus dem Spiel und ist nur für dich
bestimmt, gib sie nicht weiter (`.gitignore` schließt sie aus).

```powershell
cargo run --release -- --dir run
```

Der Server legt im Ordner `run` seine Einstellungen und die Welt an und ist dann unter `localhost` erreichbar. Fragt
die Windows-Firewall nach, entscheidest du damit, ob auch andere Geräte im Netz beitreten können. In die Konsole tippst
du Befehle ohne Schrägstrich, zum Beispiel `op DeinName`. `stop` beendet den Server geordnet.

Das fertige Programm liegt nach dem Bauen unter `target/release/rustcraft.exe` und läuft auch ohne Rust und Java. Es
braucht nur die Datendatei, entweder in einem Ordner `data` daneben oder per `--data DATEI`.

Wer den Server für andere öffnet, für den gelten die
[Nutzungsrichtlinien von Minecraft](https://www.minecraft.net/de-de/usage-guidelines).

## Was es kann

| Bereich | Umfang |
|---|---|
| **Welt** | Eigener Geländegenerator mit Biomen, Höhlen, Erzen, Bäumen und Pflanzen sowie Flachwelten; Himmels- und Blocklicht; Speicherung im Regionsformat des Spiels |
| **Überleben** | Abbauen mit Werkzeugen und Verzauberungen, Beutetabellen, Hunger, Heilung, Fallschaden, Ertrinken, Feuer, Lava, Betten, Tod und Wiedereinstieg, Erfahrung |
| **Herstellen** | 1185 Handwerksrezepte, Werkbank, Ofen, Schmelzofen, Räucherofen, Komposter, Truhen, Doppeltruhen, Endertruhen, Fässer, Shulkerkisten |
| **Kampf** | Angriffsladung, kritische und Rundumschläge, Rüstung, Schilde, Verzauberungen, Bogen, Schneebälle, Enderperlen, Wurftränke, TNT |
| **Wirkungen** | Statuswirkungen aus Speisen, Tränken, Pfeilen und `/effect` samt ihrer Zuschläge |
| **Natur** | Fließendes Wasser und Lava, fallende Blöcke, Pflanzenwachstum, Knochenmehl, Grasausbreitung, Laubverfall, Tageszeit, Wetter |
| **Verwaltung** | 40 Befehle mit Vorschlägen beim Tippen, Operatoren, Whitelist, Sperren nach Name und Adresse, RCON, geschützter Einstiegsbereich |
| **Schutz** | Bewegungsprüfung (Tempo, Fliegen, durch Wände), Reichweitenprüfung, Anti-Xray, Paket-, Verbindungs- und Chatbegrenzung |
| **Netz** | Verschlüsselte Anmeldung mit Microsoft-Konto, Kompression, Velocity-Weiterleitung |

## Warum es schnell ist

- **Ein Takt, viele Helfer.** Das Spielgeschehen läuft in einem eigenen Faden mit 20 Takten je Sekunde. Erzeugen,
  Beleuchten, Kodieren und Speichern von Chunks erledigen Hintergrundfäden, der Takt wartet nie auf sie.
- **Einmal kodieren, an alle senden.** Was mehrere Spieler sehen, wird genau einmal verpackt und komprimiert. Alle
  Empfänger teilen sich denselben Speicher.
- **Chunks im Format der Leitung.** Blöcke liegen im Arbeitsspeicher so, wie das Protokoll sie überträgt. Fertige
  Chunk-Pakete werden aufgehoben und erst nach einer Änderung neu gebaut.
- **Kopieren nur bei Bedarf.** Zum Speichern bekommen die Hintergrundfäden eine Momentaufnahme, ohne dass die Welt
  anhält oder verdoppelt wird.
- **Dosierte Chunks.** Jeder Client bekommt so viele Chunks, wie er laut eigener Rückmeldung verarbeitet.

### Gemessen

Ein Takt darf höchstens 50 ms dauern, damit das Spiel mit 20 TPS läuft. In allen Fällen waren es glatte 20 TPS:

| Testclients | Takt im Mittel | 95 % darunter | Höchstwert | Arbeitsspeicher |
|---|---:|---:|---:|---:|
| 50 laufen auf engem Raum durcheinander | 0,37 ms | 0,45 ms | 0,54 ms | 58 MiB |
| 300 laufen auf engem Raum durcheinander | 1,29 ms | 1,54 ms | 1,80 ms | 98 MiB |
| 1.000 laufen im Umkreis von 64 Blöcken durcheinander | 4,26 ms | 5,40 ms | 6,29 ms | 249 MiB |
| 200 bauen, rund 1.000 Blockänderungen je Sekunde | 0,44 ms | 0,54 ms | 0,59 ms | 46 MiB |
| 100 fliegen in neues Gelände, Sichtweite 10 | 1,73 ms | 2,17 ms | 2,68 ms | 210 MiB |

Ohne Spieler belegt der Server etwa 40 MiB. Im Median dauerte ein Beitritt 30 bis 80 ms, die volle Sicht stand nach
0,4 bis 0,6 Sekunden.

Gemessen auf einem Ryzen 5 7500F mit 32 GB unter Windows 11. Server und Testclients liefen auf demselben Rechner, ein
echtes Netz war nicht beteiligt. Einen Vergleich mit Paper habe ich nicht gemessen. Er wäre auch schief, denn Paper
berechnet Mobs, Redstone und vieles mehr, was hier fehlt.

Selbst messen, bei einem Testserver auf demselben Rechner mit `online-mode=false`, `gamemode=creative` und
`max-players=300`:

```powershell
cargo run --release -p rc-bot -- --bots 300 --mode crowd
```

`--mode explore` lässt die Bots in alle Richtungen fliegen, `--mode build` bauen, `--help` zeigt den Rest.

## Einstellungen

Beide Dateien entstehen beim ersten Start mit allen Vorgaben. Bestehende `server.properties` anderer Server
funktionieren, unbekannte Einträge bleiben unangetastet.

**`server.properties`** enthält das Übliche: `server-ip`, `server-port`, `motd`, `max-players`, `online-mode`,
`white-list`, `level-name`, `level-seed`, `level-type` (`normal` oder `flat`), `generator-settings` (Schichten und Biom
der Flachwelt, etwa `bedrock,2*dirt,grass_block;plains`), `gamemode`, `difficulty`, `hardcore`, `pvp`,
`spawn-protection`, `view-distance`, `simulation-distance`, `player-idle-timeout`, `enable-rcon` und weitere. Angaben
zur Welt wie `level-seed`, `difficulty` und `hardcore` gelten nur beim Anlegen, danach zählt, was in der Welt
gespeichert ist.

Ohne `server-ip` nimmt der Server Spieler auf allen Adressen des Rechners an, über IPv4 und IPv6. Mehrere Adressen
trennst du mit Komma. Ein `server-icon.png` mit 64 mal 64 Pixeln im Serverordner erscheint in der Serverliste.

**`rustcraft.toml`** enthält alles darüber hinaus:

| Abschnitt | Wichtigste Einträge |
|---|---|
| `[performance]` | `worker-threads`, `network-threads` (0 = automatisch), `max-chunks-per-tick`, `autosave-seconds`, `pregenerate-spawn-radius` |
| `[anti-xray]` | `enabled`, `hidden-blocks`: Erze ohne freie Seite sieht der Client als Stein |
| `[network]` | `compression-level`, `max-packets-per-second`, `connection-throttle-ms` (Abstand zweier Anmeldungen), `max-connections-per-ip` |
| `[proxy]` | `velocity`, `velocity-secret` |
| `[chat]` | `format`, Beitritts- und Abschiedstext, Kopf und Fuß der Spielerliste, `boss-bar` (Leiste mit RAM in MB und TPS, leer = aus), Begrenzung der Nachrichten |
| `[game]` | `item-despawn-seconds`, `max-entity-items-per-chunk` |

`/reload` übernimmt `[chat]`, `[game]`, Listen und Skripte im Betrieb, alles andere gilt nach einem Neustart.

**Hinter Velocity:** `velocity = true` setzen und als `velocity-secret` den Inhalt der Datei `forwarding.secret` des
Proxys eintragen (dort `player-info-forwarding-mode = "modern"`). Der Server nimmt dann nur noch Verbindungen mit
gültiger Signatur an.

**RCON** überträgt Passwort und Befehle unverschlüsselt, so ist das Protokoll. Gib den Port nicht ins Internet frei.

## Befehle

`/help` listet alles auf, was man selbst darf.

- **Für alle:** `help`, `list`, `tps`, `version`, `plugins`, `spawn`, `me`, `msg`
- **Stufe 2:** `gamemode`, `tp`, `give`, `clear`, `enchant`, `effect`, `xp`, `kill`, `say`, `title`, `time`, `weather`,
  `difficulty`, `gamerule`, `seed`, `setblock`, `fill`, `setworldspawn`, `spawnpoint`, `mspt`
- **Stufe 3:** `kick`, `ban`, `ban-ip`, `pardon`, `pardon-ip`, `banlist`, `whitelist`, `op`, `deop`, `reload`
- **Stufe 4:** `save-all`, `stop`

Tränke gibt es mit `/give @s splash_potion[potion_contents=strong_healing]`.

## Erweiterungen

### Skripte

Lege Dateien mit der Endung `.rhai` in den Ordner `plugins` des Servers, `/reload` lädt sie im Betrieb neu. Die Sprache
[Rhai](https://rhai.rs/book/) ähnelt JavaScript und Rust. Skripte laufen abgeschottet: kein Zugriff auf Dateien oder
Netz, und eine Endlosschleife bricht der Server ab.

```rust
command("heilung", "Heilt dich", 0);

fn on_command(sender, name, args) {
    if sender == () { return "Das geht nur im Spiel."; }   // die Konsole
    heal(sender);
    effect(sender, "regeneration", 10, 2);
    "&aAlles wieder gut."
}

fn on_break(player, x, y, z, block) {
    if block == "diamond_ore" { broadcast(`&b${player} hat Diamanten gefunden!`); }
    true   // false verbietet das Abbauen
}
```

| | |
|---|---|
| **Ereignisse** | `on_enable()`, `on_disable()`, `on_tick(tick)`, `on_join(name)`, `on_quit(name)`, `on_chat(name, text)`, `on_break`/`on_place`/`on_interact(name, x, y, z, block)`, `on_attack(attacker, victim)`, `on_death(name, killer)`, `on_command(sender, name, args)` |
| **Abfragen** | `players()` (Liste), `online()` (Anzahl), `time()`, `tps()`, `position(name)`, `health(name)`, `gamemode(name)`, `is_op(name)`, `held_item(name)`, `block(x, y, z)`, `surface(x, z)` |
| **Handeln** | `tell`, `action_bar`, `title`, `broadcast`, `give`, `teleport`, `kick`, `heal`, `damage`, `effect`, `clear_effects`, `set_gamemode`, `play_sound`, `set_block`, `run` (Konsolenbefehl) |
| **Merken** | `save(key, value)`, `load(key)` dauerhaft in `plugins/<name>.json`, `this` bis zum Neuladen |

Beispiele zum Kopieren liegen in [`examples/plugins`](examples/plugins): Begrüßung mit Besuchszähler, `/sethome` und
`/home`, geschützter Bereich. Konstanten einer Datei erreichen Funktionen als `global::NAME`.

### Rust

Für mehr Tempo und vollen Zugriff bindet man `rc-server` als Bibliothek ein und übergibt eigene Erweiterungen beim
Start. [`native_plugin.rs`](crates/rc-server/examples/native_plugin.rs) baut Schleimblöcke zu Sprungfeldern um und führt
eine Rangliste:

```powershell
cargo run --release --example native_plugin -- --dir run
```

## Bestehende Welten

RustCraft liest und schreibt das Weltformat von 26.3, und das Spiel kann Welten von RustCraft öffnen. Lege den
Weltordner in den Serverordner und trage seinen Namen als `level-name` ein. **Arbeite mit einer Kopie der Welt.**

- Startwert, Spielregeln, Uhrzeit, Wetter, Schwierigkeit und Einstiegspunkt übernimmt der Server. Was er davon nicht
  kennt, zum Beispiel Regeln für Mobs oder das Rezeptbuch, schreibt er unverändert zurück.
- Mobs, Nether und Ende liegen in eigenen Dateien. RustCraft lädt sie nicht und rührt sie nicht an.
- Neue Chunks erzeugt der eigene Generator, an der Grenze zum alten Gelände sieht man das.
- Wer in Nether oder Ende stand, erscheint am Einstiegspunkt.
- Welten von vor 26.1 haben einen anderen Aufbau. Öffne sie einmal mit Minecraft 26.3, das stellt sie um. Bis dahin
  lehnt RustCraft sie ab, ebenso Welten aus neueren Versionen.

## Aufbau

| Ordner | Inhalt |
|---|---|
| `crates/rc-protocol` | Pakete, NBT, Textkomponenten, Kompression, Verschlüsselung |
| `crates/rc-data` | Spieldaten und deren Gewinnung (`setup`) |
| `crates/rc-world` | Chunks, Paletten, Licht, Generator, Speicherformat, Anti-Xray |
| `crates/rc-server` | Spielablauf, Netzwerk, Befehle, Erweiterungen |
| `crates/rc-bot` | Testclient und Lasttest |
| `tools/java` | Auslesen der Blockeigenschaften, Prüfung gegen die Klassen des echten Clients |

```powershell
cargo test --workspace
```

Die Ende-zu-Ende-Tests starten echte Server auf freien Ports und spielen mit Testclients darauf. Ohne Datendatei
werden sie übersprungen. Ob die Anmeldedienste von Mojang antworten, prüft auf Wunsch
`cargo test -p rc-server --lib -- --ignored`.

Zwei Prüfprogramme nutzen die Klassen des installierten Spiels: `tools/java/ClientCheck.java` meldet sich als
Client an, sodass jedes Paket durch die echten Decoder läuft. `tools/java/WorldCheck.java` legt Welten an, wie es das
Spiel tut, und liest die von RustCraft mit dessen eigenem Lader zurück.

## Bauen unter Windows ohne Visual Studio

Dieses Projekt ist für die Toolchain `x86_64-pc-windows-gnu` eingerichtet, die ohne Visual Studio auskommt. Rust ruft
dabei ein Hilfsprogramm `dlltool` auf, das sonst aus MinGW käme. Hier übernimmt das ein kleiner eigener Ersatz, auf den
`.cargo/config.toml` mit festem Pfad zeigt. Nach einem Umzug des Projektordners den Pfad dort anpassen und neu bauen:

```powershell
rustc --edition 2024 -O tools/dlltool/main.rs -o .cargo/dlltool.exe
```

Mit der MSVC-Toolchain, unter Linux oder macOS wird beides nicht gebraucht. Linux verlangt zum Bauen die
Entwicklungspakete von OpenSSL. Getestet ist bisher nur Windows 11.

## Grenzen

- **Keine Mobs**, also auch keine Tiere, Dorfbewohner oder Monster, und keine Bauwerke wie Dörfer oder Festungen.
- **Kein Redstone.** Hebel, Knöpfe und Türen lassen sich von Hand bedienen, schalten aber nichts. Trichter, Werfer und
  Spender lagern Gegenstände, bewegen sie aber nicht. Kolben bleiben stehen.
- **Nur die Oberwelt.** Portale führen nirgendwohin.
- **Werkblöcke ohne Funktion:** Zaubertisch, Amboss, Schleifstein, Steinsäge, Schmiedetisch, Webstuhl, Kartentisch,
  Braustand, Leuchtfeuer. Verzaubern und Tränke gehen über `/enchant` und `/give`.
- **Nur Zierde:** Kessel, Lagerfeuer, Blumentopf, Schwamm, Notenblock, Plattenspieler, Lesepult, gemeißeltes
  Bücherregal, Seelenanker und Bienenstock.
- **Gegenstände ohne Wirkung:** Armbrust, Dreizack, Angel, Feuerwerk, Windkugeln, Verweiltränke, Elytren, Boote,
  Loren, Rüstungsständer, Rahmen und Gemälde. Auch Rezepte mit Sonderregeln fehlen, etwa Rüstung färben, Reparieren
  im Handwerksfeld und Karten.
- **Vereinfacht:** Erfahrung geht direkt an Spieler statt über Kugeln, Kupfer altert nicht, Fortschritte und
  Statistiken werden nicht geführt.
- **Chat ohne Signaturen.** Das Spiel weist beim Beitritt darauf hin, dass Nachrichten nicht überprüfbar sind.
- **Verschlüsselung:** Die Verbindung nutzt AES-128-CFB8, weil der Client nichts anderes unterstützt.
