//! Scripts that compute with the numbers of answers.

use std::cell::RefCell;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use ruskdb_common::{Problem, Result, StoredScripts};
use ruskdb_script::{Asked, Context, Env, Script};

use super::answer::Finishing;
use super::options::{Options, refused};
use crate::query::Occasion;
use crate::query::mishap::Mishap;
use crate::turn::Pace;

/// How long the scripts that finish the answers of a request may take
/// together.
const MOST: Duration = Duration::from_secs(10);

/// A script of an aggregation. Compiled once for a request, when it is first
/// needed.
pub(crate) struct Scripted {
    asked: Asked,
    context: Context,
    compiled: OnceLock<Script>,
}

impl Scripted {
    pub fn new(asked: Asked, context: Context) -> Self {
        Self { asked, context, compiled: OnceLock::new() }
    }

    pub fn parse(options: &Options<'_>, context: Context) -> Result<Self> {
        let asked = options.script("script")?.ok_or_else(|| options.lacks("script"))?;
        Ok(Self::new(asked, context))
    }

    pub fn asked(&self) -> &Asked {
        &self.asked
    }

    pub fn compile(&self, stored: &StoredScripts) -> Result<&Script> {
        if let Some(script) = self.compiled.get() {
            return Ok(script);
        }
        let script = self.asked.compile(stored, self.context)?;
        Ok(self.compiled.get_or_init(|| script))
    }

    /// The script, ready to be run again and again.
    pub fn start<'a>(&'a self, finishing: &'a Finishing<'_>) -> Result<Runs<'a>> {
        let Occasion { scripts, mishap, .. } = finishing.occasion;
        let env = self.compile(scripts)?.env(&self.asked.params).cancelled_by(mishap.flag());
        Ok(Runs { env, asked: &self.asked, mishap, pace: &finishing.pace })
    }
}

pub(crate) struct Runs<'a> {
    env: Env,
    asked: &'a Asked,
    mishap: &'a Mishap,
    pace: &'a RefCell<Pace>,
}

impl Runs<'_> {
    /// Runs the script once, with the parameters it came with and those that
    /// `set` adds.
    pub fn with<T, E>(
        &mut self,
        set: impl FnOnce(&mut Env),
        run: impl FnOnce(&mut Env) -> std::result::Result<T, E>,
    ) -> Result<T>
    where
        Problem: From<E>,
    {
        // One run may have changed them for the next.
        self.env.set_params(&self.asked.params);
        self.next(set, run)
    }

    /// The same with the parameters as the last run left them.
    pub fn next<T, E>(
        &mut self,
        set: impl FnOnce(&mut Env),
        run: impl FnOnce(&mut Env) -> std::result::Result<T, E>,
    ) -> Result<T>
    where
        Problem: From<E>,
    {
        self.pace.borrow_mut().step(self.mishap);
        if self.mishap.is_set() {
            return Err(refused(format!(
                "The scripts of aggregations that work on the answers of others took more than [{}s]",
                MOST.as_secs()
            )));
        }
        set(&mut self.env);
        run(&mut self.env).map_err(|error| Problem::from(error).into())
    }
}

/// When the scripts that finish the answers of a request have to be done.
pub(crate) fn deadline() -> Instant {
    Instant::now() + MOST
}
