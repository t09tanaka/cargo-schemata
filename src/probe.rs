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
    let try_ids =
        |ids: &[usize], rescue: bool| -> Result<HashMap<usize, Duration>> {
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
                            let began = Instant::now();
                            let hits = candidates.get(&id).map(Vec::as_slice).unwrap_or_default();
                            let named = hits.iter().take(if rescue { 0 } else { 6 }).map(
                                |(_, bin, name)| {
                                    let mut args = exact_args.clone();
                                    args.push(name.clone());
                                    (
                                        Step {
                                            bin: *bin,
                                            args: Some(args),
                                        },
                                        Duration::from_millis(250),
                                    )
                                },
                            );
                            let groups = order
                                .iter()
                                .filter_map(|&bin| group_step(bin, hits, exact_args, rescue));
                            let whole = order.iter().filter(|_| !rescue).map(|&bin| {
                                (Step { bin, args: None }, Duration::from_millis(2500))
                            });
                            for (step, limit) in named.chain(groups).chain(whole) {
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
                                    found.push((id, began.elapsed()));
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
        };
    let mut caught = try_ids(ids, false)?;
    let remaining: Vec<_> = ids
        .iter()
        .copied()
        .filter(|id| !caught.contains_key(id))
        .collect();
    // Spend the remainder of the same budget on longer named tests when
    // there are few unresolved mutants. Catching the last one saves a trace
    // of the entire suite.
    if !remaining.is_empty() && remaining.len() <= jobs.saturating_mul(4) {
        caught.extend(try_ids(&remaining, true)?);
    }
    Ok(caught)
}

fn group_step(
    bin: usize,
    hits: &[(u64, usize, String)],
    exact_args: &[String],
    rescue: bool,
) -> Option<(Step, Duration)> {
    let mut args = exact_args.to_vec();
    let mut estimated_micros = 0u64;
    let mut name_bytes = 0usize;
    for (time, _, name) in hits.iter().filter(|(_, b, _)| *b == bin).take(48) {
        estimated_micros = estimated_micros.saturating_add(*time);
        name_bytes += name.len() + 1;
        if name_bytes > 16 * 1024 || (!rescue && estimated_micros > 150_000) {
            break;
        }
        args.push(name.clone());
    }

    let (minimum, limit) = if rescue {
        (1, Duration::from_secs(8))
    } else {
        (2, Duration::from_millis(350))
    };
    (args.len() >= exact_args.len() + minimum).then_some((
        Step {
            bin,
            args: Some(args),
        },
        limit,
    ))
}
