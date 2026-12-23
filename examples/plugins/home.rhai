// /sethome remembers a place, /home takes the player back there.

command("sethome", "Remembers your location as home", 0);
command("home", "Takes you home", 0);

fn on_command(sender, name, args) {
    if sender == () { return "&cThis only works in the game."; }
    if name == "sethome" {
        save(sender, position(sender));
        return "&aHome saved.";
    }
    let home = load(sender);
    if home == () { return "&cFirst set a home with /sethome."; }
    teleport(sender, home.x, home.y, home.z);
    play_sound(sender, "entity.enderman.teleport");
    "&aWelcome home."
}
