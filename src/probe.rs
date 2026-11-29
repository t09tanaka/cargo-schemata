//! Try to catch mutants before paying for one isolated trace per test.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::exec::{Ran, Step, Tests};
use crate::prepare::TestBinary;
use crate::proc::{Sink, run_group};
use crate::route::{BaselineRun, parse_list, split_libtest_args};

pub fn budget(baseline: Duration) -> Duration {
    (baseline / 2).clamp(Duration::from_secs(3), Duration::from_secs(35))
}

/// Return only confirmed failures. The normal routing path decides all other
/// mutants, including those whose tests passed or timed out here.
pub fn run(
    tests: &Tests,
    bins: &[TestBinary],
    ids: &[usize],
    baseline: &BaselineRun,
    root: &Path,
    jobs: usize,
    budget: Duration,
) -> Result<HashMap<usize, Duration>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut selected = HashMap::<(usize, usize, String), u64>::new();
    let mut order: Vec<_> = (0..bins.len()).filter(|&i| baseline.libtest[i]).collect();
    order.sort_by_key(|&i| baseline.took[i]);
    let started = Instant::now();
    let tmp = tests.tmp("probe-list")?;
    for &bin in &order {
        let left = budget.saturating_sub(started.elapsed());
        if left.is_zero() {
            break;
        }
        let Ok(text) = std::fs::read_to_string(root.join(format!("bin-{bin}.tsv"))) else {
            continue;
        };
        let mut args = tests.bin_args.to_vec();
        args.push("--list".into());
        let listed = run_group(
            &mut tests.command(&bins[bin], &args, None, None, &tmp),
            Some(Duration::from_secs(3).min(left)),
            &Sink::Capture,
        )?;
        if !listed.status.is_some_and(|s| s.success()) {
            continue;
        }
        let listed: HashSet<_> = parse_list(&String::from_utf8_lossy(&listed.stdout))
            .into_iter()
            .collect();
        for line in text.lines() {
            let Some((id, data)) = line.split_once('\t') else {
                continue;
            };
            let Some((micros, name)) = data.split_once('\t') else {
                continue;
            };
            if !listed.contains(name) {
                continue;
            }
            let (Ok(id), Ok(micros)) = (id.parse::<usize>(), micros.parse::<u64>()) else {
                continue;
            };
            let entry = selected.entry((id, bin, name.to_owned())).or_insert(micros);
            *entry = (*entry).max(micros);
        }
    }
    let mut candidates = HashMap::<usize, Vec<(u64, usize, String)>>::new();
    for ((id, bin, name), cost) in selected {
        candidates.entry(id).or_default().push((cost, bin, name));
    }
    for tests in candidates.values_mut() {
        tests.sort();
    }
    let mut exact_args = split_libtest_args(tests.bin_args).rest;
    if !exact_args.iter().any(|v| v == "--exact") {
        exact_args.push("--exact".into());
    }
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| -> Result<_> {
        let mut workers = Vec::new();
        for i in 0..jobs.min(ids.len()) {
            let next = &next;
            let candidates = &candidates;
            let order = &order;
            let exact_args = &exact_args;
            workers.push(scope.spawn(move || -> Result<_> {
                let mut found = Vec::new();
                let job = format!("probe-{i}");
                while let Some(&id) = ids.get(next.fetch_add(1, Ordering::Relaxed)) {
                    if started.elapsed() >= budget {
                        break;
                    }
                    let mutant_start = Instant::now();
                    let named =
                        candidates
                            .get(&id)
                            .into_iter()
                            .flatten()
                            .take(6)
                            .map(|(_, bin, name)| {
                                let mut args = exact_args.clone();
                                args.push(name.clone());
                                (
                                    Step {
                                        bin: *bin,
                                        args: Some(args),
                                    },
                                    Duration::from_millis(250),
                                )
                            });
                    let whole = order
                        .iter()
                        .map(|&bin| (Step { bin, args: None }, Duration::from_millis(2500)));
                    for (step, limit) in named.chain(whole) {
                        let left = budget.saturating_sub(started.elapsed());
                        if left.is_zero() {
                            break;
                        }
                        let (outcome, _) = tests.run_steps(
                            bins,
                            &[step],
                            Some(id),
                            &job,
                            Some(left.min(limit)),
                            false,
                        )?;
                        if outcome == Ran::Caught {
                            found.push((id, mutant_start.elapsed()));
                            break;
                        }
                    }
                }
                Ok(found)
            }));
        }
        let mut caught = HashMap::new();
        for worker in workers {
            caught.extend(worker.join().expect("probe worker")?);
        }
        Ok(caught)
    })
}
