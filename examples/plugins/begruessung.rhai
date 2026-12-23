// Begruesst Spieler und merkt sich, wie oft sie schon da waren.
// Werte aus save() liegen in plugins/begruessung.json und ueberleben Neustarts.

command("besuche", "Zeigt, wie oft du schon hier warst", 0);

fn on_join(name) {
    let count = load(name);
    count = if count == () { 1 } else { count + 1 };
    save(name, count);
    if count == 1 {
        broadcast(`&d${name} ist zum ersten Mal hier. Herzlich willkommen!`);
        give(name, "bread", 8);
    } else {
        tell(name, `&aWillkommen zurueck, ${name}! Das ist dein ${count}. Besuch.`);
    }
    title(name, "&6Willkommen", "&7Viel Spass beim Bauen");
}

fn on_command(sender, name, args) {
    // Ein zurueckgegebener Text geht an den Absender.
    if sender == () { return "Die Konsole war noch nie zu Besuch."; }
    `&7Du warst schon &f${load(sender)}&7-mal hier.`
}
