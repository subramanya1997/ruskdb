//! Lines of many straight parts, and rings of them.

use super::place::{Frame, Meeting, Place, meeting, side};
use super::tree::{Run, Stopped, Toll, Tree};
use crate::Lies;

/// Edges in the smallest runs. A look at a frame costs about as much as one
/// at an edge.
const RUN: usize = 8;

/// Places joined by edges, each to the next. It is a ring if the last one is
/// the first.
#[derive(Debug, Clone)]
pub(crate) struct Path {
    places: Vec<Place>,
    tree: Tree,
}

/// From one place to another.
pub(crate) type Edge = (Place, Place);

impl Path {
    /// Of one place it has an edge that goes nowhere.
    pub fn new(mut places: Vec<Place>) -> Self {
        if let [alone] = places[..] {
            places.push(alone);
        }
        let edges = places.len().saturating_sub(1);
        let tree = Tree::new(edges, RUN, |at| Frame::around(&places[at..at + 2]));
        Self { places, tree }
    }

    pub fn frame(&self) -> Frame {
        self.tree.frame()
    }

    pub fn places(&self) -> &[Place] {
        &self.places
    }

    fn edge(&self, at: usize) -> Edge {
        (self.places[at], self.places[at + 1])
    }

    /// How a place lies to what is within the ring: that is what has an odd
    /// number of edges to its right. A place on an edge is `Across`.
    pub fn lies<T: Toll>(&self, place: Place, toll: &mut T) -> Result<Lies, Stopped> {
        let Place { x, y } = place;
        let is_between = |from: Place, to: Place| (from.y > y) != (to.y > y);
        let is_inside = std::cell::Cell::new(false);
        let enter = |frame: &Frame, run: Run| {
            if y < frame.low.y || y > frame.high.y || x > frame.high.x {
                return false;
            }
            if x >= frame.low.x {
                return true;
            }
            // All of these edges are to the right. However they go to and
            // fro, only where they begin and end matters.
            if is_between(self.places[run.start], self.places[run.end]) {
                is_inside.set(!is_inside.get());
            }
            false
        };
        let is_on_edge = self.tree.any(toll, enter, |at, _| {
            let (from, to) = self.edge(at);
            if !Frame::around(&[from, to]).has(place) {
                if x < from.x.min(to.x) && is_between(from, to) {
                    is_inside.set(!is_inside.get());
                }
                return Ok(false);
            }
            let side = side(from, to, place);
            // It is to the right if the place is to the left of it, going up.
            if side != 0.0 && is_between(from, to) && (side > 0.0) == (to.y > from.y) {
                is_inside.set(!is_inside.get());
            }
            Ok(side == 0.0)
        })?;
        Ok(match (is_on_edge, is_inside.get()) {
            (true, _) => Lies::Across,
            (false, true) => Lies::Inside,
            (false, false) => Lies::Outside,
        })
    }

    /// Whether a place is on one of its edges.
    pub fn is_on<T: Toll>(&self, place: Place, toll: &mut T) -> Result<bool, Stopped> {
        self.tree.any(
            toll,
            |frame, _| frame.has(place),
            |at, _| {
                let (from, to) = self.edge(at);
                Ok(Frame::around(&[from, to]).has(place) && side(from, to, place) == 0.0)
            },
        )
    }

    /// Whether an edge meets another one like this, or in more than this way.
    pub fn meets<T: Toll>(&self, edge: Edge, least: Meeting, toll: &mut T) -> Result<bool, Stopped> {
        self.tree.any(
            toll,
            |frame, _| frame.may_meet(edge.0, edge.1),
            |at, _| Ok(meeting(self.edge(at), edge) >= least),
        )
    }

    /// Whether it has a place in the frame.
    pub fn is_in<T: Toll>(&self, frame: &Frame, toll: &mut T) -> Result<bool, Stopped> {
        self.tree.any(
            toll,
            |own, _| own.meets(frame),
            |at, _| {
                let (from, to) = self.edge(at);
                Ok(frame.has_some_of(from, to))
            },
        )
    }

    /// Shows `see` its edges that meet one of `other`, with both, until that
    /// is true.
    pub fn any_meeting<T: Toll>(
        &self,
        other: &Self,
        least: Meeting,
        toll: &mut T,
        mut see: impl FnMut(Edge, Edge, &mut T) -> Result<bool, Stopped>,
    ) -> Result<bool, Stopped> {
        self.tree.any_pair(&other.tree, false, toll, |at, other_at, toll| {
            let (edge, others) = (self.edge(at), other.edge(other_at));
            Ok(meeting(edge, others) >= least && see(edge, others, toll)?)
        })
    }

    /// Two of its own edges that cross each other.
    pub fn crossing<T: Toll>(&self, toll: &mut T) -> Result<Option<(Edge, Edge)>, Stopped> {
        let mut crossing = None;
        self.tree.any_pair(&self.tree, true, toll, |at, other, _| {
            let (one, other) = (self.edge(at), self.edge(other));
            if meeting(one, other) == Meeting::Cross {
                crossing = Some((one, other));
            }
            Ok(crossing.is_some())
        })?;
        Ok(crossing)
    }

    /// Shows `see` each edge, until that is true.
    pub fn any_edge<T: Toll>(
        &self,
        within: &Frame,
        toll: &mut T,
        mut see: impl FnMut(Edge, &mut T) -> Result<bool, Stopped>,
    ) -> Result<bool, Stopped> {
        self.tree.any(toll, |frame, _| frame.meets(within), |at, toll| see(self.edge(at), toll))
    }

    /// Twice the area within the ring, more than zero if it goes around it
    /// against the clock.
    pub fn twice_area(&self) -> f64 {
        let Some(first) = self.places.first() else { return 0.0 };
        let edges = self.places.windows(2);
        // Close to zero there is less to round.
        edges
            .map(|edge| {
                (edge[0].x - first.x) * (edge[1].y - first.y) - (edge[1].x - first.x) * (edge[0].y - first.y)
            })
            .sum()
    }
}
