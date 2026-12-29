//! How piglins and hoglins live together: whom they attack, when they flee, when they celebrate and what
//! they sound like meanwhile.

use crate::entity::{Entity, Kind};
use crate::mobs::{Creature, Mob, distance};
use crate::motion::Aabb;
use crate::packets::sound::HOSTILE;
use crate::server::Server;

/// They perceive others from this far away.
const SENSES: f64 = 16.0;
/// A piglin stays angry for this long, a hoglin for a third of that.
const WRATH: i32 = 600;
/// Piglins keep this far away from the undead.
const HORROR: f64 = 6.0;
/// A won fight is celebrated for this long.
const FEAST: i32 = 300;

/// What a creature is busy with. Changes can be heard.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mood {
    #[default]
    Idle,
    Fight,
    Flee,
    Feast,
    Awe,
}

/// Relationships of a piglin or a hoglin. Everyone else never uses them.
#[derive(Clone, Debug, Default)]
pub struct Tribe {
    /// Whom it is angry with, as long as its anger lasts
    pub grudge: Option<i32>,
    /// What it runs from, and for how much longer
    pub dread: Option<(i32, i32)>,
    /// Where a victory is celebrated, and for how much longer
    pub feast: Option<([f64; 3], i32)>,
    pub dances: bool,
    /// A small piglin rides on a small hoglin: who, and for how much longer
    outing: Option<(i32, i32)>,
    /// Neither hunts nor is hunted. Applies to the residents of bastions.
    pub tabu: bool,
    /// Where a brute belongs
    home: Option<[f64; 3]>,
    mood: Mood,
}

/// Someone a creature sees
struct Peer {
    who: Creature,
    name: &'static str,
    baby: bool,
    tabu: bool,
    /// Has it been hunting not long ago?
    sated: bool,
}

impl Peer {
    fn adult(&self, names: &[&str]) -> bool {
        !self.baby && names.contains(&self.name)
    }
}

const PIGLINS: [&str; 2] = ["piglin", "piglin_brute"];
const UNDEAD: [&str; 2] = ["zombified_piglin", "zoglin"];
const NEMESES: [&str; 2] = ["wither_skeleton", "wither"];

/// Do these rules apply to this species?
pub fn tribal(name: &str) -> bool {
    matches!(name, "piglin" | "piglin_brute" | "hoglin" | "zoglin")
}

impl Server {
    /// All creatures it sees, the nearest first
    fn peers(&self, entity: &Entity, mob: &Mob) -> Vec<Peer> {
        let eyes = mob.eyes(entity.pos);
        let peer = |index: usize| {
            let who = self.mob_creature(index)?;
            let other = self.entities.get(index)?;
            let Kind::Mob(theirs) = &other.kind else { return None };
            (distance(who.pos, entity.pos) <= SENSES && self.sees(eyes, who.eyes)).then(|| Peer {
                who,
                name: theirs.species.name,
                baby: theirs.baby(),
                tabu: theirs.tribe.tabu,
                sated: other.age < theirs.hoard.hunt,
            })
        };
        let area = Aabb::standing(entity.pos, 0.0, 0.0).grown([SENSES; 3]);
        let mut peers: Vec<Peer> = self.mobs_near(area).into_iter().filter_map(peer).collect();
        peers.sort_by(|a, b| distance(a.who.pos, entity.pos).total_cmp(&distance(b.who.pos, entity.pos)));
        peers
    }

    /// Can it be attacked at all?
    fn assailable(&self, entity: &Entity, foe: &Creature) -> bool {
        foe.id != entity.id
            && distance(foe.pos, entity.pos) <= SENSES
            && foe.player.is_none_or(|pid| self.players[pid].mode.mortal() && self.level.difficulty > 0)
    }

    /// Piglins, hoglins and zoglins choose their victims by rules of their own. `false` for everyone else.
    pub fn feud(&mut self, entity: &Entity, mob: &mut Mob) -> bool {
        let name = mob.species.name;
        if !tribal(name) {
            return false;
        }
        if mob.anger == 0 {
            mob.tribe.grudge = None;
        }
        let peers = self.peers(entity, mob);
        if name == "piglin" && mob.tribe.dread.is_none() {
            let undead = peers.iter().find(|p| UNDEAD.contains(&p.name));
            let undead = undead.filter(|p| distance(p.who.pos, entity.pos) < HORROR);
            let nemesis = peers.iter().find(|p| mob.baby() && NEMESES.contains(&p.name));
            if let Some(horror) = undead.or(nemesis) {
                mob.tribe.dread = Some((horror.who.id, 100 + self.rng.below(41) as i32));
            }
        }
        let grudge = mob.tribe.grudge.and_then(|id| self.creature(id)).filter(|foe| self.assailable(entity, foe));
        let grudge = grudge.map(|foe| foe.id);
        let nemesis = || peers.iter().find(|p| NEMESES.contains(&p.name)).map(|p| p.who.id);
        let player = |server: &Self| server.noticed(entity, mob).map(|pid| server.players[pid].entity);
        // Hoglins do not let go of someone they have seen that easily.
        let known = || {
            let foe = self.creature(mob.target?)?;
            let mortal = foe.player.is_none_or(|pid| self.players[pid].mode.mortal() && self.level.difficulty > 0);
            (mortal && distance(foe.pos, entity.pos) <= 2.0 * SENSES).then_some(foe.id)
        };
        let next = match name {
            _ if mob.tribe.dread.is_some() => None,
            "piglin" if mob.baby() => None,
            "piglin" => match grudge.or_else(nemesis).or_else(|| player(self)) {
                None => self.quarry(entity, mob, &peers),
                found => found,
            },
            "piglin_brute" => grudge.or_else(|| player(self)).or_else(nemesis),
            "hoglin" if mob.fiend.calm > 0 || mob.love > 0 => None,
            "hoglin" => grudge.or_else(known).or_else(|| player(self)),
            _ => grudge.or_else(known).or_else(|| {
                let prey = peers.iter().find(|p| !matches!(p.name, "zoglin" | "creeper")).map(|p| p.who);
                let pid = self.noticed(entity, mob);
                let away = |pos: [f64; 3]| distance(pos, entity.pos);
                match (prey, pid.map(|pid| &self.players[pid])) {
                    (Some(prey), Some(player)) if away(prey.pos) < away(player.pos) => Some(prey.id),
                    (prey, None) => prey.map(|p| p.id),
                    (_, Some(player)) => Some(player.entity),
                }
            }),
        };
        if next != mob.target {
            (mob.target, mob.dirty, mob.repath) = (next, true, 0);
            if next.is_none() {
                mob.halt();
            }
        }
        true
    }

    /// Now and then a group of piglins goes after a hoglin.
    fn quarry(&mut self, entity: &Entity, mob: &mut Mob, peers: &[Peer]) -> Option<i32> {
        if mob.hoard.hunt == 0 {
            mob.hoard.hunt = self.respite(entity.age);
        }
        if mob.tribe.tabu || entity.age < mob.hoard.hunt || peers.iter().any(|p| p.adult(&["piglin"]) && p.sated) {
            return None;
        }
        let prey = peers.iter().find(|p| p.adult(&["hoglin"]) && !p.tabu)?.who;
        mob.hoard.hunt = self.respite(entity.age);
        (mob.tribe.grudge, mob.anger) = (Some(prey.id), WRATH);
        self.incite(entity, &prey, true);
        for peer in peers.iter().filter(|p| p.adult(&["piglin"])) {
            self.appease(peer.who.index);
        }
        Some(prey.id)
    }

    /// Age from which a piglin of this age hunts again
    fn respite(&mut self, age: u32) -> u32 {
        age + 600 + self.rng.below(1801)
    }

    fn appease(&mut self, index: Option<usize>) {
        let Some(age) = index.and_then(|i| self.entities.get(i)).map(|e| e.age) else { return };
        let next = self.respite(age);
        if let Some(Kind::Mob(mob)) = index.and_then(|i| self.entities.get_mut(i)).map(|e| &mut e.kind) {
            mob.hoard.hunt = next;
        }
    }

    /// All grown-up piglins nearby turn against someone, unless they are already angry with someone closer.
    fn incite(&mut self, entity: &Entity, foe: &Creature, hoglin: bool) {
        for index in self.mobs_near(Aabb::standing(entity.pos, 0.0, 0.0).grown([SENSES; 3])) {
            let Some(friend) = self.entities.get(index) else { continue };
            let Kind::Mob(mob) = &friend.kind else { continue };
            if !PIGLINS.contains(&mob.species.name)
                || mob.baby()
                || hoglin && (mob.tribe.tabu || mob.species.name == "piglin_brute")
                || !self.assailable(friend, foe)
            {
                continue;
            }
            let old = mob.tribe.grudge.and_then(|id| self.creature(id));
            if old.is_some_and(|old| distance(old.pos, friend.pos) <= distance(foe.pos, friend.pos)) {
                continue;
            }
            if let Some(Kind::Mob(mob)) = self.entities.get_mut(index).map(|e| &mut e.kind) {
                (mob.tribe.grudge, mob.anger) = (Some(foe.id), WRATH);
                if mob.tribe.dread.is_none() {
                    (mob.target, mob.repath, mob.dirty) = (Some(foe.id), 0, true);
                }
            }
            if hoglin {
                self.appease(Some(index));
            }
        }
    }

    /// A piglin takes offence at a player.
    pub fn resent(mob: &mut Mob, foe: i32) {
        (mob.tribe.grudge, mob.anger) = (Some(foe), WRATH);
        (mob.target, mob.repath, mob.dirty) = (Some(foe), 0, true);
    }

    /// Someone has hurt it. `false` if it has no rules of its own for that.
    pub fn affront(&mut self, entity: &Entity, mob: &mut Mob, foe: &Creature) -> bool {
        let name = mob.species.name;
        if !tribal(name) {
            return false;
        }
        let kind = foe.index.and_then(|i| self.entities.get(i)).and_then(|e| match &e.kind {
            Kind::Mob(mob) => Some(mob.species.name),
            _ => None,
        });
        let kind = kind.unwrap_or("player");
        if name == "piglin" && kind == "piglin" || name == "piglin_brute" && PIGLINS.contains(&kind) {
            return true;
        }
        if name == "piglin" {
            self.startle(entity, mob, foe.player.is_some());
            (mob.tribe.feast, mob.tribe.dances, mob.dirty) = (None, false, true);
        }
        let valid = self.assailable(entity, foe);
        if mob.baby() && matches!(name, "piglin" | "hoglin") {
            let time = if name == "piglin" { 100 } else { 100 + self.rng.below(301) as i32 };
            (mob.tribe.dread, mob.target) = (Some((foe.id, time)), None);
            if name == "piglin" && valid {
                self.incite(entity, foe, kind == "hoglin");
            }
            return true;
        }
        let peers = self.peers(entity, mob);
        let count = |names: &[&str]| peers.iter().filter(|p| p.adult(names)).count();
        if name == "piglin" && kind == "hoglin" && count(&["hoglin"]) > count(&PIGLINS) + 1 {
            self.scatter_tribe(entity, mob, foe, &peers);
            return true;
        }
        let flees = mob.tribe.dread.is_some();
        let spared = match name {
            "hoglin" => kind == "hoglin" || flees && kind == "piglin" || !self.sees(mob.eyes(entity.pos), foe.eyes),
            _ => flees,
        };
        // Someone who stands much closer stays the more important one.
        let square = |pos: [f64; 3]| distance(pos, entity.pos).powi(2);
        let closer = mob.target.and_then(|id| self.creature(id));
        let closer = closer.is_some_and(|other| square(foe.pos) > square(other.pos) + 16.0);
        if spared || closer || !valid {
            return true;
        }
        mob.tribe.dread = None;
        Self::resent(mob, foe.id);
        match name {
            "hoglin" => {
                mob.anger = 200;
                self.rouse(entity, foe, &peers);
            }
            "zoglin" => mob.anger = 200,
            _ => {
                if kind == "hoglin" {
                    mob.hoard.hunt = self.respite(entity.age);
                }
                self.incite(entity, foe, kind == "hoglin");
            }
        }
        true
    }

    /// All grown-up hoglins it sees join its fight.
    fn rouse(&mut self, entity: &Entity, foe: &Creature, peers: &[Peer]) {
        for index in peers.iter().filter(|p| p.adult(&["hoglin"])).filter_map(|p| p.who.index) {
            let Some(friend) = self.entities.get(index).filter(|_| foe.id != entity.id) else { continue };
            let Kind::Mob(mob) = &friend.kind else { continue };
            let old = mob.target.and_then(|id| self.creature(id));
            let closer = old.is_some_and(|old| distance(old.pos, friend.pos) <= distance(foe.pos, friend.pos));
            if mob.fiend.calm > 0 || closer || mob.tribe.dread.is_some() {
                continue;
            }
            if let Some(Kind::Mob(mob)) = self.entities.get_mut(index).map(|e| &mut e.kind) {
                Self::resent(mob, foe.id);
                mob.anger = 200;
            }
        }
    }

    /// It and all grown-ups of its kind it sees run from a superior enemy.
    fn scatter_tribe(&mut self, entity: &Entity, mob: &mut Mob, foe: &Creature, peers: &[Peer]) {
        let name = mob.species.name;
        let mut flee = |mob: &mut Mob| {
            mob.tribe.dread = Some((foe.id, 100 + self.rng.below(301) as i32));
            (mob.tribe.grudge, mob.target, mob.anger, mob.dirty) = (None, None, 0, true);
            mob.halt();
        };
        flee(mob);
        for index in peers.iter().filter(|p| p.adult(&[name])).filter_map(|p| p.who.index) {
            if let Some(Kind::Mob(mob)) = self.entities.get_mut(index).map(|e| &mut e.kind) {
                flee(mob);
            }
        }
        if name == "piglin" {
            mob.hoard.hunt = self.respite(entity.age);
            for peer in peers.iter().filter(|p| p.adult(&[name])) {
                self.appease(peer.who.index);
            }
        }
    }

    /// A grown-up hoglin has hit someone: either everyone joins in, or they flee from too many piglins.
    pub fn gore(&mut self, entity: &Entity, mob: &mut Mob, foe: &Creature) {
        if mob.species.name != "hoglin" || mob.baby() {
            return;
        }
        let peers = self.peers(entity, mob);
        let count = |name: &str| peers.iter().filter(|p| p.adult(&[name])).count();
        let piglin = peers.iter().any(|p| p.who.id == foe.id && p.name == "piglin");
        if piglin && count("piglin") > count("hoglin") + 1 {
            self.scatter_tribe(entity, mob, foe, &peers);
        } else {
            self.rouse(entity, foe, &peers);
        }
    }

    /// Runs from what it dreads. `true` as long as it is too close.
    pub fn cower(&mut self, entity: &Entity, mob: &mut Mob) -> bool {
        let Some((id, left)) = mob.tribe.dread else { return false };
        let foe = self.creature(id);
        let Some(foe) = foe.filter(|foe| left > 1 && !self.regains_courage(entity, mob, foe)) else {
            mob.tribe.dread = None;
            mob.halt();
            return false;
        };
        mob.tribe.dread = Some((id, left - 1));
        let (far, pace) = if mob.species.name == "hoglin" { (15.0, 1.3) } else { (12.0, 1.0) };
        if distance(foe.pos, entity.pos) >= far {
            return false;
        }
        if mob.resting() || entity.age.is_multiple_of(20) {
            let goal = self.stroll_goal(entity.pos, 16, Some(foe.pos));
            mob.repath = 0;
            self.go(entity, mob, goal, pace);
        }
        true
    }

    fn regains_courage(&self, entity: &Entity, mob: &Mob, foe: &Creature) -> bool {
        if !entity.age.is_multiple_of(20) || mob.species.name == "hoglin" && mob.baby() {
            return false;
        }
        let peers = self.peers(entity, mob);
        let count = |names: &[&str]| peers.iter().filter(|p| p.adult(names)).count();
        if mob.species.name == "hoglin" {
            return count(&["piglin"]) <= count(&["hoglin"]) + 1;
        }
        let feared = foe.index.and_then(|i| self.entities.get(i));
        match feared.map(|e| &e.kind) {
            Some(Kind::Mob(other)) if other.species.name == "hoglin" => count(&["hoglin"]) <= count(&PIGLINS) + 1,
            Some(Kind::Mob(other)) if UNDEAD.contains(&other.species.name) => {
                peers.iter().find(|p| UNDEAD.contains(&p.name)).is_none_or(|p| p.who.id != foe.id)
            }
            _ => false,
        }
    }

    /// The victim of a piglin is dead: that is worth a celebration, after a hunt sometimes even with a dance.
    pub fn triumph(&mut self, mob: &mut Mob) {
        let Some(id) = mob.target.filter(|_| mob.species.name == "piglin") else { return };
        let fallen = self.entities.by_id(id).and_then(|i| self.entities.get(i));
        let fallen = fallen.and_then(|e| match &e.kind {
            Kind::Mob(other) if !other.alive() => Some((e.pos, other.species.name == "hoglin")),
            _ => None,
        });
        let player = self.players.by_entity(id).and_then(|pid| self.players.get(pid));
        let player = player.filter(|p| !p.alive()).map(|p| (p.pos, false));
        let Some((place, hoglin)) = fallen.or(player) else { return };
        mob.tribe.feast = Some((place, FEAST));
        mob.tribe.dances = hoglin && self.rng.below(10) == 0;
        (mob.target, mob.tribe.grudge, mob.anger, mob.dirty) = (None, None, 0, true);
        mob.halt();
    }

    /// Celebrates at the place of the victory. `true` as long as that lasts.
    pub fn revel(&mut self, entity: &Entity, mob: &mut Mob) -> bool {
        let Some((place, left)) = mob.tribe.feast else { return false };
        if left <= 1 {
            (mob.tribe.feast, mob.tribe.dances, mob.dirty) = (None, false, true);
            return false;
        }
        mob.tribe.feast = Some((place, left - 1));
        let (near, pace) = if mob.tribe.dances { (4.0, 0.6) } else { (2.0, 1.0) };
        if distance(place, entity.pos) > near {
            self.go(entity, mob, place, pace);
        } else if mob.resting() && self.rng.below(40) == 0 {
            let goal = self.stroll_goal(entity.pos, 2, None);
            self.go(entity, mob, goal, 0.6);
        }
        true
    }

    /// Hoglins keep their distance from piglins, brutes return to their place. `true` if it sets off.
    pub fn roam(&mut self, entity: &Entity, mob: &mut Mob) -> bool {
        let clock = entity.age.wrapping_add(entity.id as u32);
        match mob.species.name {
            "hoglin" if !mob.baby() && mob.resting() && clock.is_multiple_of(20) => {
                let peers = self.peers(entity, mob);
                let near = peers.iter().find(|p| p.adult(&["piglin"])).map(|p| p.who.pos);
                let Some(place) = near.filter(|pos| distance(*pos, entity.pos) < 8.0) else { return false };
                let goal = self.stroll_goal(entity.pos, 16, Some(place));
                self.go(entity, mob, goal, 0.4);
                true
            }
            "piglin_brute" => {
                let home = *mob.tribe.home.get_or_insert(entity.pos);
                if !mob.resting() || self.rng.below(300) != 0 || distance(home, entity.pos) > 100.0 {
                    return false;
                }
                let goal = self.stroll_goal(home, 5, None);
                self.go(entity, mob, goal, 0.6);
                true
            }
            _ => false,
        }
    }

    /// Small piglins like to ride on small hoglins.
    pub fn frolic(&mut self, entity: &mut Entity, mob: &mut Mob) {
        if mob.species.name != "hoglin" || !mob.baby() && entity.riders.is_empty() {
            return;
        }
        let shaken = mob.hurt_at.is_some_and(|at| entity.age < at + 20);
        let Some((id, left)) = mob.tribe.outing.filter(|_| mob.baby() && !shaken) else {
            mob.tribe.outing = None;
            if !entity.riders.is_empty() {
                self.unload(entity);
            } else if mob.baby() && self.rng.below(500) == 0 {
                let fits = |other: &Mob| {
                    other.species.name == "piglin"
                        && other.baby()
                        && other.tribe.dread.is_none()
                        && other.hoard.prize.is_empty()
                };
                let friend = self.nearest_mob(entity.pos, SENSES, fits);
                let friend = friend.filter(|friend| self.sees(mob.eyes(entity.pos), friend.eyes));
                mob.tribe.outing = friend.map(|friend| (friend.id, 200 + self.rng.below(401) as i32));
            }
            return;
        };
        mob.tribe.outing = Some((id, left - 1)).filter(|_| left > 1);
        if entity.riders.contains(&id) {
            return;
        }
        let Some(friend) = self.creature(id) else {
            mob.tribe.outing = None;
            return;
        };
        if distance(friend.pos, entity.pos) < 1.3 {
            self.board(entity, id);
        } else if let Some(Kind::Mob(friend)) = friend.index.and_then(|i| self.entities.get_mut(i)).map(|e| &mut e.kind)
        {
            friend.errand = Some((entity.pos, 0.8));
        }
    }

    // ---- Voices ----------------------------------------------------------------------

    /// What it is up to right now
    fn mood(&self, mob: &Mob) -> Mood {
        match () {
            () if !mob.hoard.prize.is_empty() => Mood::Awe,
            () if mob.target.is_some() => Mood::Fight,
            () if mob.tribe.dread.is_some() => Mood::Flee,
            () if mob.tribe.feast.is_some() => Mood::Feast,
            () => Mood::Idle,
        }
    }

    /// Name of the sound it makes at the moment
    fn tone(&self, entity: &Entity, mob: &Mob) -> &'static str {
        let mood = self.mood(mob);
        match (mob.species.name, mood) {
            (_, Mood::Fight) => "angry",
            ("piglin_brute" | "zoglin", _) => "ambient",
            _ if mood == Mood::Flee || mob.fiend.turning > 0 => "retreat",
            ("piglin", Mood::Awe) => "admiring_item",
            ("piglin", Mood::Feast) => "celebrate",
            ("piglin", _) if self.envies(entity, mob) => "jealous",
            _ if mob.fiend.wary => "retreat",
            _ => "ambient",
        }
    }

    /// Does a player nearby hold something it would like to have?
    fn envies(&self, entity: &Entity, mob: &Mob) -> bool {
        let holds = |p: &crate::player::Player| {
            [false, true].iter().any(|hand| self.item_tagged(p.hand(*hand), "piglin_loved"))
        };
        self.nearest_player(entity.pos, SENSES, holds)
            .is_some_and(|(pid, _)| self.sees(mob.eyes(entity.pos), self.players[pid].eyes()))
    }

    /// Voice of a tribe member, `None` for everyone else
    pub fn chatter(&self, entity: &Entity, mob: &Mob) -> Option<String> {
        tribal(mob.species.name).then(|| format!("entity.{}.{}", mob.species.name, self.tone(entity, mob)))
    }

    /// Whoever starts something else says so.
    pub fn exclaim(&mut self, entity: &Entity, mob: &mut Mob) {
        let mood = self.mood(mob);
        if !tribal(mob.species.name) || std::mem::replace(&mut mob.tribe.mood, mood) == mood {
            return;
        }
        if mood == Mood::Idle && !matches!(mob.species.name, "piglin" | "hoglin") {
            return;
        }
        if let Some(name) = self.chatter(entity, mob) {
            let pitch = if mob.baby() { 1.5 } else { 1.0 } + (self.rng.f32() - self.rng.f32()) * 0.2;
            self.sound(&name, HOSTILE, entity.pos, 1.0, pitch);
        }
    }
}
