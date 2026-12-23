// Im Umkreis des Mittelpunkts duerfen nur Operatoren bauen und niemand kaempfen.

const RADIUS = 12;

fn inside(x, z) {
    x.abs() <= global::RADIUS && z.abs() <= global::RADIUS
}

fn allowed(name, x, z) {
    if is_op(name) || !inside(x, z) { return true; }
    action_bar(name, "&cDieses Gebiet ist geschuetzt.");
    false
}

fn on_break(name, x, y, z, block) { allowed(name, x, z) }

fn on_place(name, x, y, z, block) { allowed(name, x, z) }

fn on_attack(attacker, victim) {
    let at = position(victim);
    !inside(at.x, at.z)
}
