// Around the center only operators may build and nobody may fight.

const RADIUS = 12;

fn inside(x, z) {
    x.abs() <= global::RADIUS && z.abs() <= global::RADIUS
}

fn allowed(name, x, z) {
    if is_op(name) || !inside(x, z) { return true; }
    action_bar(name, "&cThis area is protected.");
    false
}

fn on_break(name, x, y, z, block) { allowed(name, x, z) }

fn on_place(name, x, y, z, block) { allowed(name, x, z) }

fn on_attack(attacker, victim) {
    let at = position(victim);
    !inside(at.x, at.z)
}
