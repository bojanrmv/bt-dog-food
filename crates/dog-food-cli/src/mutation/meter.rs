//! Shows how far a mutation run is: a line that is written over in a terminal,
//! and one now and then elsewhere.

use std::io::IsTerminal as _;
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How often the line is told: in a terminal, and elsewhere.
const TERMINAL: Duration = Duration::from_secs(1);
const ELSEWHERE: Duration = Duration::from_secs(30);

/// Counts what a run did. One language at a time uses it.
#[derive(Debug, Default)]
pub struct Meter(Mutex<Counts>);

#[derive(Debug, Default, Clone, Copy)]
struct Counts {
    mutants: usize,
    decided: usize,
    /// Test runs that ended, and those that go on.
    runs: usize,
    going: usize,
}

impl Counts {
    fn line(self, time: Duration) -> String {
        let going = match self.going {
            0 => String::new(),
            n => format!(", {n} going on"),
        };
        format!(
            "{} of {} mutants tested, {} left; {} test runs{going}; {}",
            self.decided,
            self.mutants,
            self.mutants.saturating_sub(self.decided),
            self.runs,
            clock(time)
        )
    }
}

/// `4:07`, or `1:04:07` from an hour on.
fn clock(time: Duration) -> String {
    let seconds = time.as_secs();
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    match hours {
        0 => format!("{minutes}:{seconds:02}"),
        _ => format!("{hours}:{minutes:02}:{seconds:02}"),
    }
}

impl Meter {
    fn counts(&self) -> MutexGuard<'_, Counts> {
        self.0.lock().unwrap_or_else(|broken| broken.into_inner())
    }

    /// Does `work` on so many `mutants` while the line is told.
    pub fn during<T>(&self, mutants: usize, work: impl FnOnce() -> T) -> T {
        *self.counts() = Counts {
            mutants,
            ..Counts::default()
        };
        let started = Instant::now();
        let terminal = std::io::stderr().is_terminal();
        let (over, wait) = channel::<()>();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let every = if terminal { TERMINAL } else { ELSEWHERE };
                while wait.recv_timeout(every) == Err(RecvTimeoutError::Timeout) {
                    self.tell(started, terminal, false);
                }
                self.tell(started, terminal, true);
            });
            let done = work();
            drop(over);
            done
        })
    }

    fn tell(&self, started: Instant, terminal: bool, last: bool) {
        let line = self.counts().line(started.elapsed());
        match (terminal, last) {
            // Longer lines before it leave nothing behind.
            (true, false) => tell!("\r  {line:<76}"),
            (true, true) => tellln!("\r  {line:<76}"),
            (false, _) => tellln!("  {line}"),
        }
    }

    /// A test run that goes on until the guard is dropped.
    pub fn run(&self) -> Going<'_> {
        self.counts().going += 1;
        Going(self)
    }

    /// How many mutants have an outcome now.
    pub fn decided(&self, mutants: usize) {
        self.counts().decided = mutants;
    }

    pub fn decided_more(&self, mutants: usize) {
        self.counts().decided += mutants;
    }
}

pub struct Going<'a>(&'a Meter);

impl Drop for Going<'_> {
    fn drop(&mut self) {
        let mut counts = self.0.counts();
        counts.going -= 1;
        counts.runs += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_says_what_is_left_and_what_goes_on() {
        let meter = Meter::default();
        meter.during(10, || {
            drop(meter.run());
            let going = meter.run();
            meter.decided(3);
            meter.decided_more(1);
            let line = meter.counts().line(Duration::from_secs(247));
            assert_eq!(
                line,
                "4 of 10 mutants tested, 6 left; 1 test runs, 1 going on; 4:07"
            );
            drop(going);
        });
        let line = meter.counts().line(Duration::from_secs(3847));
        assert_eq!(line, "4 of 10 mutants tested, 6 left; 2 test runs; 1:04:07");
    }
}
