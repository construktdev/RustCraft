// /sethome merkt sich einen Ort, /home bringt den Spieler dorthin zurueck.

command("sethome", "Merkt sich deinen Standort als Zuhause", 0);
command("home", "Bringt dich nach Hause", 0);

fn on_command(sender, name, args) {
    if sender == () { return "&cDas geht nur im Spiel."; }
    if name == "sethome" {
        save(sender, position(sender));
        return "&aZuhause gespeichert.";
    }
    let home = load(sender);
    if home == () { return "&cSetze zuerst mit /sethome ein Zuhause."; }
    teleport(sender, home.x, home.y, home.z);
    play_sound(sender, "entity.enderman.teleport");
    "&aWillkommen daheim."
}
