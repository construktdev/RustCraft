// Greets players and remembers how often they have been here. Values from save() are stored in
// plugins/greeting.json and survive restarts.

command("visits", "Shows how often you have been here", 0);

fn on_join(name) {
    let count = load(name);
    count = if count == () { 1 } else { count + 1 };
    save(name, count);
    if count == 1 {
        broadcast(`&d${name} is here for the first time. Welcome!`);
        give(name, "bread", 8);
    } else {
        tell(name, `&aWelcome back, ${name}! This is visit number ${count}.`);
    }
    title(name, "&6Welcome", "&7Have fun building");
}

fn on_command(sender, name, args) {
    // A returned text goes to the sender.
    if sender == () { return "The console has never visited."; }
    `&7Your visits so far: &f${load(sender)}`
}
