//! Build and test standalone mutants in separate worker directories.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::exec::{Ran, Step, Tests};
use crate::mutant::Mutant;
use crate::prepare::{Single, SingleBuilder, TestBinary};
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

/// The order of the baseline's binaries, fastest first. Cargo may emit its
/// artifacts in a different order on each build.
pub struct TestOrder<'a> {
    rank: HashMap<(&'a str, &'a str), usize>,
}

impl<'a> TestOrder<'a> {
    pub fn new(bins: &'a [TestBinary], times: &[Duration]) -> Option<Self> {
        if bins.len() < 2 || bins.len() != times.len() {
            return None;
        }
        let mut by_time: Vec<_> = bins.iter().zip(times).collect();
        by_time.sort_by_key(|(_, time)| **time);
        let rank: HashMap<_, _> = by_time
            .into_iter()
            .enumerate()
            .map(|(index, (bin, _))| ((bin.package.as_str(), bin.target.as_str()), index))
            .collect();
        // Two Cargo targets can have the same name within a package.
        (rank.len() == bins.len()).then_some(Self { rank })
    }

    fn steps(&self, bins: &[TestBinary]) -> Option<Vec<Step>> {
        if self.rank.len() != bins.len() {
            return None;
        }
        let mut steps = vec![None; bins.len()];
        for (index, bin) in bins.iter().enumerate() {
            let rank = *self
                .rank
                .get(&(bin.package.as_str(), bin.target.as_str()))?;
            let step = Step {
                bin: index,
                args: None,
            };
            if steps[rank].replace(step).is_some() {
                return None;
            }
        }
        let steps: Vec<Step> = steps.into_iter().collect::<Option<_>>()?;
        steps
            .iter()
            .enumerate()
            .any(|(index, step)| index != step.bin)
            .then_some(steps)
    }
}

fn run_binaries(
    tests: &Tests,
    bins: &[TestBinary],
    job: &str,
    timeout: Duration,
    order: Option<&TestOrder<'_>>,
) -> Result<(Ran, Duration)> {
    let mut spent = Duration::ZERO;
    if let Some(steps) = order.and_then(|order| order.steps(bins)) {
        let (ran, took) = tests.run_steps(bins, &steps, None, job, Some(timeout), false)?;
        if ran != Ran::Timeout {
            return Ok((ran, took));
        }
        // The faster order could have placed a hanging test before a failure
        // that the usual run would have seen. Decide in the original order.
        spent = took;
    }
    let (ran, took) = tests.run(bins, None, job, Some(timeout))?;
    Ok((ran, spent + took))
}

fn run_one(
    builder: &mut SingleBuilder,
    mutant: &Mutant,
    tests: &Tests,
    job: &str,
    timeout: Duration,
    order: Option<&TestOrder<'_>>,
) -> Result<(MutantResult, Duration)> {
    crate::interrupt::check()?;
    let start = Instant::now();
    let (status, duration, reason) = match builder.build(mutant, false)? {
        Single::Unviable(why) => (Status::Unviable, Duration::ZERO, Some(why)),
        Single::Built(bins) => {
            let (ran, took) = run_binaries(tests, &bins, job, timeout, order)?;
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
    order: Option<&TestOrder<'_>>,
    done: &(dyn Fn(&MutantResult, Duration) + Sync),
) -> Result<Vec<MutantResult>> {
    if parallelism.jobs == 1 {
        return mutants
            .iter()
            .map(|mutant| {
                let (result, took) =
                    run_one(&mut builder, mutant, solo_tests, "0", timeout, order)?;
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
                        match run_one(&mut worker, mutant, tests, &job, timeout, order) {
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
                let (result, took) =
                    run_one(&mut builder, mutant, solo_tests, "0", timeout, order)?;
                done(&result, took);
                return Ok(result);
            }
            Ok(result)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_baseline_ranks_match_rebuilt_binaries_by_unique_target() {
        let binary = |target: &str| TestBinary {
            package: "pkg".into(),
            target: target.into(),
            path: String::new(),
            cwd: String::new(),
            env: Vec::new(),
        };
        let baseline = [binary("a"), binary("b"), binary("c")];
        let times = [
            Duration::from_secs(1),
            Duration::from_secs(2),
            Duration::from_secs(3),
        ];
        let order = TestOrder::new(&baseline, &times).unwrap();
        let rebuilt = [binary("b"), binary("c"), binary("a")];
        let steps = order.steps(&rebuilt).unwrap();
        assert_eq!(
            steps.into_iter().map(|step| step.bin).collect::<Vec<_>>(),
            [2, 0, 1]
        );
        assert!(order.steps(&baseline).is_none());
        assert!(
            order
                .steps(&[binary("a"), binary("a"), binary("c")])
                .is_none()
        );
        assert!(
            order
                .steps(&[binary("a"), binary("b"), binary("d")])
                .is_none()
        );
        assert!(TestOrder::new(&[binary("a"), binary("a"), binary("c")], &times).is_none());
    }
    #[test]
    fn a_timeout_with_the_fast_order_runs_again_in_cargo_order() {
        let tmp = crate::tmpdir::RunTmp::create().unwrap();
        let bin = |target: &str, command: &str| TestBinary {
            path: "/bin/sh".into(),
            cwd: "/".into(),
            env: vec![("SCHEMATA_TEST_COMMAND".into(), command.into())],
            package: "pkg".into(),
            target: target.into(),
        };
        let bins = [bin("failure", "exit 1"), bin("hang", "exec sleep 30")];
        let order =
            TestOrder::new(&bins, &[Duration::from_secs(2), Duration::from_secs(1)]).unwrap();
        let args = [
            "-c".to_owned(),
            "eval \"$SCHEMATA_TEST_COMMAND\"".to_owned(),
        ];
        let tests = Tests {
            bin_args: &args,
            tmp_root: tmp.path(),
            early_kill: false,
            test_threads: None,
        };
        let timeout = Duration::from_millis(500);
        let (ran, took) = run_binaries(&tests, &bins, "order-test", timeout, Some(&order)).unwrap();
        assert_eq!(ran, Ran::Caught);
        assert!(took >= timeout);
    }
}
