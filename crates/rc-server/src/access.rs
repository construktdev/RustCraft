//! Operatoren, Whitelist und Sperren in den ueblichen JSON-Dateien.

use std::fs;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use rc_protocol::Uuid;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Named {
    pub uuid: String,
    pub name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Operator {
    pub uuid: String,
    pub name: String,
    pub level: u8,
    #[serde(default)]
    pub bypasses_player_limit: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Ban {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub uuid: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ip: String,
    pub created: String,
    pub source: String,
    pub expires: String,
    pub reason: String,
}

const DATE: &str = "%Y-%m-%d %H:%M:%S %z";

impl Ban {
    fn new(source: &str, reason: &str) -> Self {
        Self {
            uuid: String::new(),
            name: String::new(),
            ip: String::new(),
            created: chrono::Local::now().format(DATE).to_string(),
            source: source.into(),
            expires: "forever".into(),
            reason: if reason.is_empty() { "Vom Server gesperrt".into() } else { reason.into() },
        }
    }

    fn active(&self) -> bool {
        chrono::DateTime::parse_from_str(&self.expires, DATE).map_or(true, |end| end > chrono::Local::now())
    }
}

#[derive(Default)]
pub struct Access {
    dir: PathBuf,
    pub ops: Vec<Operator>,
    pub whitelist: Vec<Named>,
    pub players: Vec<Ban>,
    pub ips: Vec<Ban>,
    pub enforce_whitelist: bool,
}

fn load<T: DeserializeOwned>(path: &Path) -> Result<Vec<T>, String> {
    match fs::read_to_string(path) {
        Ok(text) if text.trim().is_empty() => Ok(Vec::new()),
        Ok(text) => serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

fn save<T: Serialize>(path: &Path, entries: &[T]) -> Result<(), String> {
    let text = serde_json::to_string_pretty(entries).map_err(|e| e.to_string())?;
    let temporary = path.with_extension("tmp");
    fs::write(&temporary, text)
        .and_then(|()| fs::rename(&temporary, path))
        .map_err(|e| format!("{}: {e}", path.display()))
}

impl Access {
    pub fn open(dir: &Path, enforce_whitelist: bool) -> Result<Self, String> {
        Ok(Self {
            ops: load(&dir.join("ops.json"))?,
            whitelist: load(&dir.join("whitelist.json"))?,
            players: load(&dir.join("banned-players.json"))?,
            ips: load(&dir.join("banned-ips.json"))?,
            dir: dir.to_owned(),
            enforce_whitelist,
        })
    }

    pub fn level(&self, id: Uuid) -> u8 {
        let id = id.to_string();
        self.ops.iter().find(|op| op.uuid == id).map_or(0, |op| op.level)
    }

    /// Grund, warum dieser Spieler nicht beitreten darf.
    pub fn refusal(&self, id: Uuid, ip: IpAddr) -> Option<String> {
        let (id, address) = (id.to_string(), ip.to_canonical().to_string());
        if let Some(ban) = self.players.iter().find(|b| b.uuid == id && b.active()) {
            return Some(format!("Du bist auf diesem Server gesperrt.\nGrund: {}", ban.reason));
        }
        if let Some(ban) = self.ips.iter().find(|b| b.ip == address && b.active()) {
            return Some(format!("Deine Adresse ist auf diesem Server gesperrt.\nGrund: {}", ban.reason));
        }
        let listed = self.whitelist.iter().any(|w| w.uuid == id) || self.ops.iter().any(|op| op.uuid == id);
        (self.enforce_whitelist && !listed).then(|| "Du stehst nicht auf der Whitelist dieses Servers.".into())
    }

    pub fn op(&mut self, id: Uuid, name: &str, level: u8) -> Result<bool, String> {
        let uuid = id.to_string();
        if self.ops.iter().any(|op| op.uuid == uuid && op.level == level) {
            return Ok(false);
        }
        self.ops.retain(|op| op.uuid != uuid);
        self.ops.push(Operator { uuid, name: name.into(), level, bypasses_player_limit: false });
        save(&self.dir.join("ops.json"), &self.ops).map(|()| true)
    }

    pub fn deop(&mut self, name: &str) -> Result<bool, String> {
        let before = self.ops.len();
        self.ops.retain(|op| !op.name.eq_ignore_ascii_case(name));
        save(&self.dir.join("ops.json"), &self.ops)?;
        Ok(self.ops.len() < before)
    }

    pub fn whitelist_add(&mut self, id: Uuid, name: &str) -> Result<bool, String> {
        let uuid = id.to_string();
        if self.whitelist.iter().any(|w| w.uuid == uuid) {
            return Ok(false);
        }
        self.whitelist.push(Named { uuid, name: name.into() });
        save(&self.dir.join("whitelist.json"), &self.whitelist).map(|()| true)
    }

    pub fn whitelist_remove(&mut self, name: &str) -> Result<bool, String> {
        let before = self.whitelist.len();
        self.whitelist.retain(|w| !w.name.eq_ignore_ascii_case(name));
        save(&self.dir.join("whitelist.json"), &self.whitelist)?;
        Ok(self.whitelist.len() < before)
    }

    pub fn ban(&mut self, id: Uuid, name: &str, source: &str, reason: &str) -> Result<(), String> {
        let uuid = id.to_string();
        self.players.retain(|b| b.uuid != uuid);
        self.players.push(Ban { uuid, name: name.into(), ..Ban::new(source, reason) });
        save(&self.dir.join("banned-players.json"), &self.players)
    }

    pub fn ban_ip(&mut self, ip: IpAddr, source: &str, reason: &str) -> Result<(), String> {
        let ip = ip.to_canonical().to_string();
        self.ips.retain(|b| b.ip != ip);
        self.ips.push(Ban { ip, ..Ban::new(source, reason) });
        save(&self.dir.join("banned-ips.json"), &self.ips)
    }

    pub fn pardon(&mut self, name: &str) -> Result<bool, String> {
        let before = self.players.len();
        self.players.retain(|b| !b.name.eq_ignore_ascii_case(name));
        save(&self.dir.join("banned-players.json"), &self.players)?;
        Ok(self.players.len() < before)
    }

    pub fn pardon_ip(&mut self, ip: &str) -> Result<bool, String> {
        let before = self.ips.len();
        self.ips.retain(|b| b.ip != ip);
        save(&self.dir.join("banned-ips.json"), &self.ips)?;
        Ok(self.ips.len() < before)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bans_and_whitelist_survive_reloading() {
        let dir = std::env::temp_dir().join(format!("rustcraft-access-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (good, bad) = (Uuid::offline("Gut"), Uuid::offline("Boese"));
        let ip: IpAddr = "10.1.2.3".parse().unwrap();
        let mut access = Access::open(&dir, false).unwrap();
        access.ban(bad, "Boese", "Konsole", "Griefing").unwrap();
        access.ban_ip(ip, "Konsole", "").unwrap();
        assert!(access.op(good, "Gut", 4).unwrap() && !access.op(good, "Gut", 4).unwrap());

        let mut access = Access::open(&dir, true).unwrap();
        let home: IpAddr = "127.0.0.1".parse().unwrap();
        assert!(access.refusal(bad, home).unwrap().contains("Griefing"));
        assert!(access.refusal(good, ip).unwrap().contains("Adresse"));
        // Auch als IPv6 verpackt greift die Adresssperre.
        assert!(access.refusal(good, "::ffff:10.1.2.3".parse().unwrap()).is_some());
        assert!(access.refusal(good, home).is_none(), "Operatoren brauchen keinen Whitelist-Eintrag");
        assert!(access.refusal(Uuid::offline("Neu"), home).unwrap().contains("Whitelist"));
        assert!(access.pardon("boese").unwrap() && access.pardon_ip("10.1.2.3").unwrap());
        assert_eq!(access.level(good), 4);
        access.players.push(Ban {
            uuid: bad.to_string(),
            expires: "2001-01-01 00:00:00 +0000".into(),
            ..Ban::new("x", "y")
        });
        access.enforce_whitelist = false;
        assert!(access.refusal(bad, home).is_none(), "abgelaufene Sperre");
        fs::remove_dir_all(&dir).unwrap();
    }
}
