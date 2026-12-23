//! Saves results while a run goes on, so one that is stopped from outside loses
//! little: the same command goes on from there.

use std::time::{Duration, Instant};

use super::cache::Cache;
use super::scope::Scope;
use super::{fresh_outcomes, learned, Engine, Killers, Outcome, Reach, RunResult};
use crate::mutate::Target;

/// Told whenever mutants were decided.
pub type Keep<'a> = dyn FnMut(&RunResult, &Killers) + 'a;

/// How often results are saved.
const EVERY: Duration = Duration::from_secs(60);
/// Saving takes at most about one part in this many of a run.
const SHARE: u32 = 20;

/// What a language's results are saved with.
pub struct Keeper<'a> {
    pub cache: &'a mut Cache,
    pub targets: &'a [&'a Target],
    pub scope: &'a Scope,
    pub engine: &'a dyn Engine,
    pub reach: &'a Reach,
}

impl<'a> Keeper<'a> {
    /// Saves what `result` holds, when the last time is long enough ago.
    pub fn now_and_then(mut self) -> impl FnMut(&RunResult, &Killers) + 'a {
        let mut next = Instant::now() + EVERY;
        move |result, killers| {
            let started = Instant::now();
            if started < next {
                return;
            }
            self.save(result, killers);
            next = Instant::now() + EVERY.max(started.elapsed() * SHARE);
        }
    }

    pub(super) fn save(&mut self, result: &RunResult, killers: &Killers) {
        let mut outcomes = fresh_outcomes(result);
        // Some of these turn out to be not tested at the end of the run.
        outcomes.retain(|_, outcome| *outcome != Outcome::NoCoverage);
        self.cache.store(
            self.targets,
            self.scope,
            &outcomes,
            &learned(self.reach, self.scope, self.engine, result, killers),
            &result.reached_files,
            &result.reached,
        );
        match self.cache.save() {
            Ok(()) => debug!("cache", "{} results saved so far", outcomes.len()),
            // The end of the run tries again, and says so when it fails.
            Err(err) => debug!("cache", "not saved: {err}"),
        }
    }
}
