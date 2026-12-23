//! Kollisionen zwischen beweglichen Koerpern und Bloecken.

use rc_protocol::BlockPos;

use crate::world::World;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Aabb {
    pub min: [f64; 3],
    pub max: [f64; 3],
}

impl Aabb {
    /// Koerper mit quadratischer Grundflaeche, `pos` ist die Mitte der Unterseite.
    pub fn standing(pos: [f64; 3], width: f64, height: f64) -> Self {
        let r = width / 2.0;
        Self { min: [pos[0] - r, pos[1], pos[2] - r], max: [pos[0] + r, pos[1] + height, pos[2] + r] }
    }

    pub fn shifted(self, by: [f64; 3]) -> Self {
        Self { min: std::array::from_fn(|i| self.min[i] + by[i]), max: std::array::from_fn(|i| self.max[i] + by[i]) }
    }

    pub fn grown(self, by: [f64; 3]) -> Self {
        Self { min: std::array::from_fn(|i| self.min[i] - by[i]), max: std::array::from_fn(|i| self.max[i] + by[i]) }
    }

    /// Umfasst Anfang und Ende einer Bewegung.
    fn swept(self, by: [f64; 3]) -> Self {
        Self {
            min: std::array::from_fn(|i| self.min[i] + by[i].min(0.0)),
            max: std::array::from_fn(|i| self.max[i] + by[i].max(0.0)),
        }
    }

    pub fn touches(&self, other: &Self) -> bool {
        (0..3).all(|i| self.min[i] < other.max[i] && self.max[i] > other.min[i])
    }

    /// Kuerzester Abstand eines Punkts zu diesem Koerper.
    pub fn distance(&self, point: [f64; 3]) -> f64 {
        (0..3).map(|i| (self.min[i] - point[i]).max(point[i] - self.max[i]).max(0.0).powi(2)).sum::<f64>().sqrt()
    }

    /// Kuerzester Abstand zwischen zwei Koerpern.
    pub fn gap(&self, other: &Self) -> f64 {
        (0..3)
            .map(|i| (self.min[i] - other.max[i]).max(other.min[i] - self.max[i]).max(0.0).powi(2))
            .sum::<f64>()
            .sqrt()
    }

    /// Entfernung und Seite, an der ein Strahl eintritt. Innerhalb beginnt er bei 0, dann
    /// ohne Seite.
    pub fn ray(&self, from: [f64; 3], aim: [f64; 3], range: f64) -> Option<(f64, Option<usize>)> {
        let (mut near, mut far, mut face) = (0.0f64, range, None);
        for axis in 0..3 {
            let (low, high) = (self.min[axis], self.max[axis]);
            if aim[axis].abs() < 1e-9 {
                if from[axis] < low || from[axis] > high {
                    return None;
                }
                continue;
            }
            let (a, b) = ((low - from[axis]) / aim[axis], (high - from[axis]) / aim[axis]);
            let (enter, exit) = if a < b { (a, b) } else { (b, a) };
            if enter > near {
                near = enter;
                face = Some(entry_face(axis, aim[axis] > 0.0));
            }
            far = far.min(exit);
        }
        (near <= far).then_some((near, face))
    }

    /// Alle Bloecke, die dieser Koerper beruehrt.
    pub fn blocks(&self) -> impl Iterator<Item = BlockPos> + use<> {
        let low: [i32; 3] = std::array::from_fn(|i| (self.min[i] + 1e-7).floor() as i32);
        let high: [i32; 3] = std::array::from_fn(|i| (self.max[i] - 1e-7).floor() as i32);
        (low[1]..=high[1]).flat_map(move |y| {
            (low[2]..=high[2]).flat_map(move |z| (low[0]..=high[0]).map(move |x| BlockPos::new(x, y, z)))
        })
    }
}

/// Seite eines Blocks, durch die ein Strahl entlang dieser Achse eintritt.
pub fn entry_face(axis: usize, forward: bool) -> usize {
    [[5, 4], [1, 0], [3, 2]][axis][usize::from(forward)]
}

/// So viel Weg auf einer Achse moeglich ist, bevor eine Box im Weg steht.
fn clip(body: &Aabb, boxes: &[Aabb], axis: usize, mut delta: f64) -> f64 {
    let (u, v) = ((axis + 1) % 3, (axis + 2) % 3);
    for block in boxes {
        if delta.abs() < 1e-7 {
            return 0.0;
        }
        let beside = body.max[u] - 1e-7 <= block.min[u]
            || body.min[u] + 1e-7 >= block.max[u]
            || body.max[v] - 1e-7 <= block.min[v]
            || body.min[v] + 1e-7 >= block.max[v];
        if beside {
            continue;
        }
        if delta > 0.0 && body.max[axis] <= block.min[axis] + 1e-7 {
            delta = delta.min(block.min[axis] - body.max[axis]).max(0.0);
        } else if delta < 0.0 && body.min[axis] >= block.max[axis] - 1e-7 {
            delta = delta.max(block.max[axis] - body.min[axis]).min(0.0);
        }
    }
    delta
}

fn slide(body: Aabb, boxes: &[Aabb], delta: [f64; 3]) -> [f64; 3] {
    let mut body = body;
    let mut out = [0.0; 3];
    // Hoehe zuerst, dann die laengere waagerechte Strecke.
    let order = if delta[0].abs() < delta[2].abs() { [1, 2, 0] } else { [1, 0, 2] };
    for axis in order {
        out[axis] = clip(&body, boxes, axis, delta[axis]);
        let mut by = [0.0; 3];
        by[axis] = out[axis];
        body = body.shifted(by);
    }
    out
}

impl World {
    fn boxes(&self, area: Aabb, out: &mut Vec<Aabb>) {
        out.clear();
        // Zaeune und Mauern ragen einen halben Block ueber ihr Feld hinaus.
        let area = Aabb { min: [area.min[0], area.min[1] - 0.5, area.min[2]], max: area.max };
        for pos in area.blocks() {
            let corner = [f64::from(pos.x), f64::from(pos.y), f64::from(pos.z)];
            for shape in self.data.collision(self.block(pos)) {
                out.push(Aabb {
                    min: std::array::from_fn(|i| corner[i] + f64::from(shape[i])),
                    max: std::array::from_fn(|i| corner[i] + f64::from(shape[i + 3])),
                });
            }
        }
    }

    /// Bewegt einen Koerper so weit wie moeglich und liefert den tatsaechlichen Weg.
    pub fn sweep(&self, body: Aabb, delta: [f64; 3]) -> [f64; 3] {
        let mut boxes = Vec::new();
        self.boxes(body.swept(delta), &mut boxes);
        if boxes.is_empty() { delta } else { slide(body, &boxes, delta) }
    }

    /// Wie [`Self::sweep`], steigt dabei aber Stufen bis `step` hinauf.
    pub fn walk(&self, body: Aabb, delta: [f64; 3], step: f64) -> [f64; 3] {
        let mut boxes = Vec::new();
        self.boxes(
            body.swept([delta[0], delta[1].max(step), delta[2]]).swept([0.0, delta[1].min(0.0), 0.0]),
            &mut boxes,
        );
        if boxes.is_empty() {
            return delta;
        }
        let flat = slide(body, &boxes, delta);
        let length = |d: [f64; 3]| d[0] * d[0] + d[2] * d[2];
        if length(flat) + 1e-9 >= length(delta) {
            return flat;
        }
        let up = clip(&body, &boxes, 1, step);
        let raised = body.shifted([0.0, up, 0.0]);
        let across = slide(raised, &boxes, [delta[0], 0.0, delta[2]]);
        if length(across) <= length(flat) + 1e-9 {
            return flat;
        }
        let down = clip(&raised.shifted(across), &boxes, 1, delta[1].min(0.0) - up);
        [across[0], up + down, across[2]]
    }

    /// Steckt der Koerper in einem Block?
    pub fn collides(&self, body: Aabb) -> bool {
        let mut boxes = Vec::new();
        self.boxes(body, &mut boxes);
        boxes.iter().any(|b| b.touches(&body))
    }

    /// Steckt `now` in einem Block, den `old` noch nicht beruehrte?
    pub fn enters(&self, old: Aabb, now: Aabb) -> bool {
        let mut boxes = Vec::new();
        self.boxes(now, &mut boxes);
        boxes.iter().any(|b| b.touches(&now) && !b.touches(&old))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(x: f64, y: f64, z: f64) -> Aabb {
        Aabb { min: [x, y, z], max: [x + 1.0, y + 1.0, z + 1.0] }
    }

    #[test]
    fn bodies_stop_at_walls_and_slide_along_them() {
        let floor: Vec<Aabb> =
            (-3..4).flat_map(|x| (-3..4).map(move |z| block(f64::from(x), -1.0, f64::from(z)))).collect();
        let mut boxes = floor;
        boxes.push(block(1.0, 0.0, 0.0));
        let body = Aabb::standing([0.5, 0.0, 0.5], 0.6, 1.8);
        let moved = slide(body, &boxes, [1.0, -0.5, 0.3]);
        assert!((moved[0] - 0.2).abs() < 1e-6 && moved[1] == 0.0 && (moved[2] - 0.3).abs() < 1e-9, "{moved:?}");
        assert_eq!(slide(body, &boxes, [-1.0, 0.0, 0.0]), [-1.0, 0.0, 0.0]);
        assert_eq!(slide(body.shifted([0.0, 3.0, 0.0]), &boxes, [0.0, -9.0, 0.0])[1], -3.0);
    }

    #[test]
    fn distance_is_zero_inside() {
        let body = block(0.0, 0.0, 0.0);
        assert_eq!(body.distance([0.5, 0.5, 0.5]), 0.0);
        assert_eq!(body.distance([0.5, 3.0, 0.5]), 2.0);
        assert_eq!(body.gap(&block(4.0, 0.5, 5.0)), 5.0);
        assert_eq!(body.gap(&block(0.5, -0.5, 0.0)), 0.0);
        assert_eq!(body.blocks().count(), 1);
    }

    #[test]
    fn rays_report_where_they_enter() {
        let body = block(2.0, 0.0, 0.0);
        assert_eq!(body.ray([0.0, 0.5, 0.5], [1.0, 0.0, 0.0], 5.0), Some((2.0, Some(4))));
        assert_eq!(body.ray([5.0, 0.5, 0.5], [-1.0, 0.0, 0.0], 5.0), Some((2.0, Some(5))));
        assert_eq!(body.ray([0.0, 0.5, 0.5], [1.0, 0.0, 0.0], 1.5), None);
        assert_eq!(body.ray([0.0, 1.5, 0.5], [1.0, 0.0, 0.0], 5.0), None);
        assert_eq!(body.ray([2.5, 0.5, 0.5], [0.0, 1.0, 0.0], 5.0), Some((0.0, None)));
    }
}
