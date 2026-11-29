//! Build and test standalone mutants in separate worker directories.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::exec::{Ran, Tests};
use crate::mutant::Mutant;
use crate::prepare::{Single, SingleBuilder};
use crate::results::{MutantResult, Status, timeout_reason};

pub struct Parallelism {
    pub jobs: usize,
    pub build_threads: usize,
    pub test_threads: usize,
}

impl Parallelism {
    pub fn new(
        requested: usize,
        share: usize,
        explicit_test_threads: Option<usize>,
        mutants: usize,
        build_overrides: bool,
    ) -> Self {
        let build_budget = std::env::var_os("CARGO_BUILD_JOBS")
            .map(|value| value.to_str().and_then(|s| s.parse::<usize>().ok()))
            .unwrap_or(Some(share))
            .filter(|&n| n > 0);
        let build_budget = if build_overrides {
            1
        } else {
            build_budget.unwrap_or(1).min(share)
        };
        let jobs = requested
            .min(build_budget)
            .min(share / explicit_test_threads.unwrap_or(1))
            .min(mutants)
            .max(1);
        Self {
            jobs,
            build_threads: build_budget / jobs,
            test_threads: explicit_test_threads.unwrap_or(share / jobs),
        }
    }
}

fn run_one(
    builder: &mut SingleBuilder,
    mutant: &Mutant,
    tests: &Tests,
    job: &str,
    timeout: Duration,
) -> Result<(MutantResult, Duration)> {
    crate::interrupt::check()?;
    let start = Instant::now();
    let (status, duration, reason) = match builder.build(mutant, false)? {
        Single::Unviable(why) => (Status::Unviable, Duration::ZERO, Some(why)),
        Single::Built(bins) => {
            let (ran, took) = tests.run(&bins, None, job, Some(timeout))?;
            (
                crate::status_of(ran),
                took,
                (ran == Ran::Timeout).then(|| timeout_reason(timeout)),
            )
        }
    };
    Ok((
        MutantResult {
            id: mutant.id,
            status,
            duration,
            reason,
        },
        start.elapsed(),
    ))
}

pub fn run(
    mut builder: SingleBuilder,
    mutants: &[&Mutant],
    solo_tests: &Tests,
    parallelism: Parallelism,
    timeout: Duration,
    done: &(dyn Fn(&MutantResult, Duration) + Sync),
) -> Result<Vec<MutantResult>> {
    if parallelism.jobs == 1 {
        return mutants
            .iter()
            .map(|mutant| {
                let (result, took) = run_one(&mut builder, mutant, solo_tests, "0", timeout)?;
                done(&result, took);
                Ok(result)
            })
            .collect();
    }

    let tests = Tests {
        test_threads: Some(parallelism.test_threads),
        ..*solo_tests
    };
    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let batches = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..parallelism.jobs)
            .map(|index| {
                let mut worker = builder.worker(index, parallelism.build_threads);
                let job = format!("standalone-{index}");
                let (next, stop, tests) = (&next, &stop, &tests);
                scope.spawn(move || -> Result<Vec<_>> {
                    let mut batch = Vec::new();
                    while !stop.load(Ordering::Relaxed) {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        let Some(mutant) = mutants.get(index) else {
                            break;
                        };
                        match run_one(&mut worker, mutant, tests, &job, timeout) {
                            Ok((result, took)) => {
                                if result.status != Status::Timeout {
                                    done(&result, took);
                                }
                                batch.push((mutant, result));
                            }
                            Err(error) => {
                                stop.store(true, Ordering::Relaxed);
                                return Err(error);
                            }
                        }
                    }
                    Ok(batch)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("standalone worker"))
            .collect::<Result<Vec<_>>>()
    })?;

    batches
        .into_iter()
        .flatten()
        .map(|(mutant, result)| {
            if result.status == Status::Timeout {
                // Rebuild and retry with the original serial budget after
                // the other workers have stopped using their build trees.
                let (result, took) = run_one(&mut builder, mutant, solo_tests, "0", timeout)?;
                done(&result, took);
                return Ok(result);
            }
            Ok(result)
        })
        .collect()
}
