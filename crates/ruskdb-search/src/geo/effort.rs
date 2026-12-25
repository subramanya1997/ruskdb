//! Work on shapes, which may have very many edges close to each other.

use std::fmt::Display;

use ruskdb_common::Problem;
use ruskdb_geo::{Stopped, Toll};

use crate::query::mishap::Mishap;
use crate::turn::Pace;

/// Goes on until the time of the request is up, or nobody waits for the
/// answer any more.
#[derive(Debug)]
pub(crate) struct Effort {
    pace: Pace,
    mishap: Mishap,
}

impl Effort {
    pub fn new(mishap: &Mishap) -> Self {
        Self { pace: Pace::new(), mishap: mishap.clone() }
    }

    /// Ends the work, as something could not be read.
    #[cold]
    pub fn fail(&self, why: impl Display) {
        self.mishap.set(Problem::new(500, "exception", why.to_string()));
    }

    /// Whether the work is to end. To be called before each step.
    #[inline]
    pub fn is_over(&mut self) -> bool {
        self.pay(1).is_err()
    }
}

impl Toll for Effort {
    #[inline]
    fn pay(&mut self, steps: u32) -> Result<(), Stopped> {
        self.pace.steps(steps, &self.mishap);
        if self.mishap.is_set() { Err(Stopped) } else { Ok(()) }
    }
}
