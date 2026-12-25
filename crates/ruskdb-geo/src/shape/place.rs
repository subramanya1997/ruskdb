//! Places on a flat map, and on which side of a line they are.

use std::cmp::Ordering;

/// A place on a flat map, with `x` to the right and `y` upwards.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Place {
    pub x: f64,
    pub y: f64,
}

impl Place {
    pub fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

/// What a shape, or a part of it, lies in. The sides belong to it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Frame {
    pub low: Place,
    pub high: Place,
}

impl Frame {
    /// Has nothing in it and meets nothing.
    pub const NOTHING: Self = Self {
        low: Place { x: f64::INFINITY, y: f64::INFINITY },
        high: Place { x: f64::NEG_INFINITY, y: f64::NEG_INFINITY },
    };

    pub fn around(places: &[Place]) -> Self {
        places.iter().fold(Self::NOTHING, |frame, place| frame.with(&Self { low: *place, high: *place }))
    }

    pub fn with(&self, other: &Self) -> Self {
        Self {
            low: Place::new(self.low.x.min(other.low.x), self.low.y.min(other.low.y)),
            high: Place::new(self.high.x.max(other.high.x), self.high.y.max(other.high.y)),
        }
    }

    pub fn meets(&self, other: &Self) -> bool {
        (self.low.x <= other.high.x)
            & (other.low.x <= self.high.x)
            & (self.low.y <= other.high.y)
            & (other.low.y <= self.high.y)
    }

    pub fn has(&self, place: Place) -> bool {
        self.meets(&Self { low: place, high: place })
    }

    pub fn has_all_of(&self, other: &Self) -> bool {
        self.low.x <= other.low.x
            && self.low.y <= other.low.y
            && self.high.x >= other.high.x
            && self.high.y >= other.high.y
    }

    fn corners(&self) -> [Place; 4] {
        let Self { low, high } = *self;
        [low, Place::new(high.x, low.y), high, Place::new(low.x, high.y)]
    }

    /// Whether a line from `a` to `b` may meet it. It does not if all corners
    /// are clearly on one side of the line.
    pub fn may_meet(&self, a: Place, b: Place) -> bool {
        if !self.meets(&Self::around(&[a, b])) {
            return false;
        }
        let sides = self.corners().map(|corner| near_side(a, b, corner));
        !(sides.iter().all(|side| side.is_some_and(|side| side > 0.0))
            || sides.iter().all(|side| side.is_some_and(|side| side < 0.0)))
    }

    /// Whether it has a part of the line from `a` to `b`.
    pub fn has_some_of(&self, a: Place, b: Place) -> bool {
        if !self.meets(&Self::around(&[a, b])) {
            return false;
        }
        let sides = self.corners().map(|corner| side(a, b, corner));
        !(sides.iter().all(|side| *side > 0.0) || sides.iter().all(|side| *side < 0.0))
    }
}

/// On which side of the line from `a` to `b` a place is: more than zero on
/// the left, zero on the line and less on the right. `None` where rounding
/// may make a difference.
fn near_side(a: Place, b: Place, place: Place) -> Option<f64> {
    let left = (b.x - a.x) * (place.y - a.y);
    let right = (b.y - a.y) * (place.x - a.x);
    // Differences and products are each off by at most half of the last bit.
    const MOST_OFF: f64 = 4e-16;
    let side = left - right;
    (side.abs() > MOST_OFF * (left.abs() + right.abs())).then_some(side)
}

/// The same, but always right.
pub(crate) fn side(a: Place, b: Place, place: Place) -> f64 {
    near_side(a, b, place).unwrap_or_else(|| exact_side(a, b, place))
}

/// Adds up the products without rounding anything.
#[cold]
fn exact_side(a: Place, b: Place, c: Place) -> f64 {
    if a == b || c == a || c == b {
        return 0.0;
    }
    let products =
        [(b.x, c.y), (-b.x, a.y), (-a.x, c.y), (-b.y, c.x), (b.y, a.x), (a.y, c.x)].map(|(one, other)| {
            let product = one * other;
            [product, one.mul_add(other, -product)]
        });
    // Numbers of which none has bits where another has some, the least first.
    let mut sum = [0.0; 12];
    for (count, term) in products.into_iter().flatten().enumerate() {
        let mut carried = term;
        for part in &mut sum[..count] {
            let whole = carried + *part;
            let of_part = whole - carried;
            *part = (carried - (whole - of_part)) + (*part - of_part);
            carried = whole;
        }
        sum[count] = carried;
    }
    sum.into_iter().rev().find(|part| *part != 0.0).unwrap_or(0.0)
}

/// How two straight lines with ends lie to each other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Meeting {
    Apart,
    /// They have a place in common, but neither goes to the other side of the
    /// other.
    Touch,
    Cross,
}

pub(crate) fn meeting((a, b): (Place, Place), (c, d): (Place, Place)) -> Meeting {
    let (frame, other) = (Frame::around(&[a, b]), Frame::around(&[c, d]));
    if !frame.meets(&other) {
        return Meeting::Apart;
    }
    let (of_c, of_d) = (side(a, b, c), side(a, b, d));
    if of_c > 0.0 && of_d > 0.0 || of_c < 0.0 && of_d < 0.0 {
        return Meeting::Apart;
    }
    let (of_a, of_b) = (side(c, d, a), side(c, d, b));
    if of_a > 0.0 && of_b > 0.0 || of_a < 0.0 && of_b < 0.0 {
        return Meeting::Apart;
    }
    let are_apart = |one: f64, other: f64| {
        one.partial_cmp(&0.0).map(Ordering::reverse) == other.partial_cmp(&0.0) && one != 0.0
    };
    if are_apart(of_c, of_d) && are_apart(of_a, of_b) {
        return Meeting::Cross;
    }
    let touches = of_c == 0.0 && frame.has(c)
        || of_d == 0.0 && frame.has(d)
        || of_a == 0.0 && other.has(a)
        || of_b == 0.0 && other.has(b);
    if touches { Meeting::Touch } else { Meeting::Apart }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sides_are_right_where_rounding_is_not() {
        // On a line through whole numbers so large that products round.
        let (a, b) = (Place::new(-2147483647.0, -2147483645.0), Place::new(2147483641.0, 2147483643.0));
        let on = Place::new(17.0, 19.0);
        assert_eq!(side(a, b, on), 0.0);
        assert!(side(a, b, Place::new(17.0, 20.0)) > 0.0 && side(a, b, Place::new(18.0, 19.0)) < 0.0);
        let (a, b) = (Place::new(0.1, 0.1), Place::new(0.3, 0.3));
        assert_eq!(side(a, b, Place::new(0.2, 0.2)), 0.0);
        assert!(side(a, b, Place::new(0.2, 0.2 + 1e-17 * 4.0)) > 0.0);
        // Small and large ones together, as short floating point numbers are.
        let (a, b) = (Place::new(1e-30, 0.0), Place::new(1e30, 1e30));
        assert!(side(a, b, Place::new(1.0, 1.0)) > 0.0);
    }

    #[test]
    fn lines_cross_touch_or_are_apart() {
        let line = |x, y, to_x, to_y| (Place::new(x, y), Place::new(to_x, to_y));
        let one = line(0.0, 0.0, 10.0, 10.0);
        for (other, wanted) in [
            (line(0.0, 10.0, 10.0, 0.0), Meeting::Cross),
            (line(5.0, 5.0, 10.0, 0.0), Meeting::Touch),
            (line(0.0, 10.0, 5.0, 5.0), Meeting::Touch),
            (line(10.0, 10.0, 11.0, 0.0), Meeting::Touch),
            (line(5.0, 5.0, 20.0, 20.0), Meeting::Touch),
            (line(2.0, 2.0, 3.0, 3.0), Meeting::Touch),
            (line(11.0, 11.0, 20.0, 20.0), Meeting::Apart),
            (line(6.0, 5.0, 10.0, 0.0), Meeting::Apart),
            (line(0.0, 1.0, 9.0, 10.0), Meeting::Apart),
            (line(5.0, 5.0, 5.0, 5.0), Meeting::Touch),
            (line(5.0, 6.0, 5.0, 6.0), Meeting::Apart),
        ] {
            let (from, to) = other;
            for (one, other) in [(one, other), (other, one), (one, (to, from)), ((one.1, one.0), other)] {
                assert_eq!(meeting(one, other), wanted, "{one:?} {other:?}");
            }
        }
    }
}
