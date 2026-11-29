//! `--build-only` on a fixture crate: how mutants are classified, that the
//! embedded test binary reacts to `CARGO_SCHEMATA_MUTANT`, and that the source
//! tree is left alone.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/build_kit")
}

fn copy_dir(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for e in std::fs::read_dir(src).unwrap() {
        let e = e.unwrap();
        if e.file_name() == "target" {
            continue;
        }
        let to = dst.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &to);
        } else {
            std::fs::copy(e.path(), to).unwrap();
        }
    }
}

struct Built {
    dir: PathBuf,
    report: Value,
}

impl Drop for Built {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn build_only(dir: &Path, extra: &[&str]) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_cargo-schemata"))
        .args(["schemata", "--build-only", "--json", "-d"])
        .arg(dir)
        .args(extra)
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTFLAGS")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

fn built() -> Built {
    built_from("build_kit", &[])
}

fn copy_fixture(kit: &str) -> PathBuf {
    let thread = std::thread::current();
    let test = thread.name().unwrap_or("test");
    let dir = std::env::temp_dir().join(format!("schemata-b-{kit}-{test}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    copy_dir(
        &PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(kit),
        &dir,
    );
    dir
}

fn built_from(kit: &str, extra: &[&str]) -> Built {
    let dir = copy_fixture(kit);
    let report = build_only(&dir, extra);
    Built { dir, report }
}

#[test]
fn a_build_with_only_standalone_mutants_skips_the_redundant_check() {
    let b = built_from("build_kit", &["--re", "src/lib[.]rs:43:"]);
    assert_eq!(b.report["stats"]["embedded_runs"], 1);
    assert!(b.report["embedded"].as_array().unwrap().is_empty());
    assert!(!b.report["single"].as_array().unwrap().is_empty());
    assert!(run_behavior(&b.report["test_binaries"], None));
}

#[test]
fn baseline_probes_skip_tracing_when_they_catch_every_reached_mutant() {
    let dir = copy_fixture("build_kit");
    let _cleanup = Built {
        dir: dir.clone(),
        report: Value::Null,
    };
    let run = |output: &str, args: &[&str], test_args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_cargo-schemata"))
            .current_dir(&dir)
            .args(["schemata", "-j", "2", "-o", output])
            .args(args)
            .args(["--", "--lib", "--test", "behavior"])
            .args(test_args)
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .env_remove("RUSTFLAGS")
            .output()
            .unwrap()
    };

    let caught = run(
        "caught",
        &[
            "--probe-before-trace",
            "--re",
            "delete field a from struct Cfg",
        ],
        &[],
    );
    let stdout = String::from_utf8_lossy(&caught.stdout);
    assert!(
        caught.status.success(),
        "{}",
        String::from_utf8_lossy(&caught.stderr)
    );
    assert!(stdout.contains("baseline probe: caught 1/1"), "{stdout}");
    assert!(!stdout.contains("traced:"), "{stdout}");

    let selection = ["--", "cfg_keeps_a", "--exact"];
    let mutants = "delete field a from struct Cfg|replace limit -> usize with 0";
    let unreached = run(
        "unreached",
        &["--probe-before-trace", "--re", mutants],
        &selection,
    );
    let stdout = String::from_utf8_lossy(&unreached.stdout);
    assert_eq!(unreached.status.code(), Some(1), "{stdout}");
    assert!(stdout.contains("baseline probe: caught 1/2"), "{stdout}");
    assert!(!stdout.contains("traced:"), "{stdout}");
    assert!(
        stdout.contains("missed (not reached by any test)"),
        "{stdout}"
    );

    let fallback = run(
        "fallback",
        &[
            "--probe-before-trace",
            "--re",
            "replace limit -> usize with 1",
        ],
        &["--", "limit_is_positive", "--exact"],
    );
    let stdout = String::from_utf8_lossy(&fallback.stdout);
    assert_eq!(fallback.status.code(), Some(1), "{stdout}");
    assert!(stdout.contains("baseline probe: caught 0/1"), "{stdout}");
    assert!(stdout.contains("traced:"), "{stdout}");
    assert!(!stdout.contains("not reached by any test"), "{stdout}");

    let probe = run("probe", &["--probe-before-trace"], &[]);
    let stdout = String::from_utf8_lossy(&probe.stdout);
    assert!(stdout.contains("baseline probe: caught"), "{stdout}");
    let ordinary = run("ordinary", &[], &[]);
    assert_eq!(probe.status.code(), ordinary.status.code());
    for status in ["caught", "missed", "timeout", "unviable"] {
        let list = format!("{status}.txt");
        assert_eq!(
            std::fs::read(dir.join("probe").join(&list)).unwrap(),
            std::fs::read(dir.join("ordinary").join(&list)).unwrap(),
            "{status}"
        );
    }
    assert!(
        std::fs::metadata(dir.join("probe/missed.txt"))
            .unwrap()
            .len()
            > 0
    );
}

#[test]
fn standalone_workers_build_and_test_their_own_mutants() {
    let dir = copy_fixture("build_kit");
    let _cleanup = Built {
        dir: dir.clone(),
        report: Value::Null,
    };
    let run = |jobs: &str, output: &str| {
        let run = Command::new(env!("CARGO_BIN_EXE_cargo-schemata"))
            .current_dir(&dir)
            .args([
                "schemata",
                "--no-routing",
                "--standalone-jobs",
                jobs,
                "--output",
                output,
                "--re",
                r"replace \+ with - in sum_text|with ::std::iter::empty\(",
            ])
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("CARGO_BUILD_BUILD_DIR")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .env_remove("RUSTFLAGS")
            .env("RUST_TEST_THREADS", "4")
            .env("CARGO_BUILD_JOBS", "4")
            .output()
            .unwrap();
        assert!(
            run.status.success(),
            "{}",
            String::from_utf8_lossy(&run.stderr)
        );
        String::from_utf8(run.stdout).unwrap()
    };
    run("1", "serial");
    let parallel = run("2", "parallel");
    assert!(
        parallel.contains("standalone: 2 of 2 requested job(s)"),
        "{parallel}"
    );
    // Both fallback mutants must be built and caught, regardless of which
    // worker received each one or which mutant ran first.
    let caught = std::fs::read_to_string(dir.join("parallel/caught.txt")).unwrap();
    assert_eq!(caught.lines().count(), 2, "{caught}");
    assert_eq!(
        caught,
        std::fs::read_to_string(dir.join("serial/caught.txt")).unwrap()
    );
}

#[test]
fn standalone_timeouts_are_decided_again_with_the_full_thread_budget() {
    let dir = copy_fixture("tmp_kit");
    let _cleanup = Built {
        dir: dir.clone(),
        report: Value::Null,
    };
    std::fs::write(dir.join("src/lib.rs"), "pub const LIMIT: i32 = 4 + 2;\n").unwrap();
    std::fs::write(
        dir.join("tests/behavior.rs"),
        r#"
#[test]
fn checks_limit() {
    use std::io::Write;
    let value = tmp_kit::LIMIT;
    if value != 6 {
        let threads = std::env::var("RUST_TEST_THREADS").unwrap();
        let observation = format!("{threads}\n");
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(std::env::var_os("SCHEMATA_TEST_OBSERVATIONS").unwrap())
            .unwrap()
            .write_all(observation.as_bytes())
            .unwrap();
        if threads == "2" {
            std::thread::sleep(std::time::Duration::from_secs(30));
        }
    }
    assert_eq!(value, 6);
}
"#,
    )
    .unwrap();
    let temp = dir.join("observations.txt");
    let run = Command::new(env!("CARGO_BIN_EXE_cargo-schemata"))
        .current_dir(&dir)
        .args([
            "schemata",
            "--no-routing",
            "--standalone-jobs",
            "2",
            "--timeout",
            "1",
            "--re",
            r"replace \+ with [*-]",
        ])
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_BUILD_BUILD_DIR")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTFLAGS")
        .env("RUST_TEST_THREADS", "4")
        .env("CARGO_BUILD_JOBS", "4")
        .env("SCHEMATA_TEST_OBSERVATIONS", &temp)
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let caught = std::fs::read_to_string(dir.join("schemata.out/caught.txt")).unwrap();
    assert_eq!(caught.lines().count(), 2, "{caught}");
    let observations = std::fs::read_to_string(temp).unwrap();
    assert_eq!(
        observations.lines().collect::<Vec<_>>(),
        ["2", "2", "4", "4"]
    );
}

fn find<'a>(report: &'a Value, class: &str, name_part: &str) -> &'a Value {
    let hits: Vec<&Value> = report[class]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["name"].as_str().unwrap().contains(name_part))
        .collect();
    assert_eq!(hits.len(), 1, "{class} {name_part}: {hits:?}");
    hits[0]
}

fn run_behavior(bins: &Value, mutant: Option<u64>) -> bool {
    let bin = bins
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["target"] == "behavior")
        .expect("behavior test binary");
    let mut cmd = Command::new(bin["path"].as_str().unwrap());
    cmd.current_dir(bin["cwd"].as_str().unwrap())
        .env_remove("CARGO_SCHEMATA_MUTANT");
    for kv in bin["env"].as_array().unwrap() {
        cmd.env(kv[0].as_str().unwrap(), kv[1].as_str().unwrap());
    }
    if let Some(id) = mutant {
        cmd.env("CARGO_SCHEMATA_MUTANT", id.to_string());
    }
    cmd.output().unwrap().status.success()
}

#[test]
fn mutants_are_classified_and_embedded_ones_take_effect() {
    let b = built();
    let r = &b.report;
    let src_before = std::fs::read(fixture().join("src/lib.rs")).unwrap();
    assert_eq!(std::fs::read(b.dir.join("src/lib.rs")).unwrap(), src_before);

    // embedded: plain values, operators, nested operators, arms, guards, `?`
    for part in [
        "replace sum_text -> String with String::new()",
        "replace * with + in poly",
        "replace + with - in poly",
        "replace - with / in poly",
        "delete match arm 1 in name",
        "replace match guard x < 0 with true",
        "replace == with != in evens",
        "with Ok(0)",
        "replace * with / in double",
        "delete field a from struct Cfg",
    ] {
        find(r, "embedded", part);
    }
    // the type changes (`P + P` is `P`, `P - P` is a number), so it is built on its own and works
    let swap = find(r, "single", "replace + with - in sum_text");
    assert!(swap["why"].as_str().unwrap().contains("E0308"));
    // `-> impl Iterator`: another concrete type than the body
    let it = find(r, "single", "with ::std::iter::empty()");
    assert!(it["why"].as_str().unwrap().contains("E0308"));
    // Const contexts are built on their own.
    let consts: Vec<&Value> = r["single"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["why"].as_str().unwrap().contains("Const"))
        .collect();
    assert_eq!(consts.len(), 1, "{consts:?}");
    // do not compile in any form
    let times = find(r, "unviable", "replace + with * in sum_text");
    assert!(times["reason"].as_str().unwrap().contains("E0369"));
    let chains: Vec<&Value> = r["unviable"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|u| {
            u["name"]
                .as_str()
                .unwrap()
                .contains("replace && with || in both")
        })
        .collect();
    assert_eq!(chains.len(), 2, "{chains:?}");
    assert!(
        chains
            .iter()
            .all(|u| u["reason"].as_str().unwrap().contains("let chain"))
    );
    assert!(
        r["unviable"]
            .as_array()
            .unwrap()
            .iter()
            .any(|u| u["reason"].as_str().unwrap().contains("E0080")),
        "const overflow is unviable"
    );
    let total = r["embedded"].as_array().unwrap().len()
        + r["single"].as_array().unwrap().len()
        + r["unviable"].as_array().unwrap().len();
    assert_eq!(total, 71);
    assert!(!r["stats"]["budget_exhausted"].as_bool().unwrap());

    // the deleted arms that leave their match non-exhaustive are found among
    // the arms of that match, not among every deleted arm of the package
    find(r, "embedded", "delete match arm Some(0) in first");
    for arm in ["Some(x)", "None"] {
        let u = find(r, "unviable", &format!("delete match arm {arm} in first"));
        assert!(u["reason"].as_str().unwrap().starts_with("E0004"), "{u}");
    }
    // 12 when the candidates were all the deleted arms
    assert!(
        r["stats"]["probe_runs"].as_u64().unwrap() <= 10,
        "{}",
        r["stats"]
    );

    // the embedded binaries: nothing selected passes, the selected mutant is caught
    let bins = &r["test_binaries"];
    assert!(run_behavior(bins, None));
    assert!(run_behavior(bins, Some(1_000_000)));
    for part in [
        "replace sum_text -> String with String::new()",
        "replace * with + in poly",
        "replace - with / in poly",
        "delete match arm 1 in name",
        "replace match guard x < 0 with true",
        "replace == with != in evens",
        "with Ok(0)",
        "replace * with / in double",
        "delete field a from struct Cfg",
    ] {
        let id = find(r, "embedded", part)["id"].as_u64().unwrap();
        assert!(!run_behavior(bins, Some(id)), "{part} survived");
    }

    // single builds carry their own binaries with the mutation compiled in
    let swap = find(r, "single", "replace + with - in sum_text");
    assert!(!run_behavior(&swap["test_binaries"], None));
    let it = find(r, "single", "with ::std::iter::empty()");
    assert!(!run_behavior(&it["test_binaries"], None));

    // a second run reuses the work directory and gives the same classification
    let again = build_only(&b.dir, &[]);
    for class in ["embedded", "single", "unviable"] {
        let ids = |v: &Value| -> Vec<u64> {
            v[class]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| m["id"].as_u64().unwrap())
                .collect()
        };
        assert_eq!(ids(&again), ids(r), "{class}");
    }
}

#[test]
fn an_error_of_another_match_does_not_pick_the_arm() {
    // Both matches are over `Option<u8>`, so their E0004 read alike. Which arm
    // is the culprit has to be found from the error of its own match: the other
    // match keeps failing while the candidates of this one are taken away.
    let b = built_from("twin_match_kit", &[]);
    let r = &b.report;
    for f in ["earlier", "later"] {
        find(r, "embedded", &format!("delete match arm Some(0) in {f}"));
        for arm in ["Some(x)", "None"] {
            let u = find(r, "unviable", &format!("delete match arm {arm} in {f}"));
            assert!(u["reason"].as_str().unwrap().starts_with("E0004"), "{u}");
        }
    }
    assert!(!r["stats"]["budget_exhausted"].as_bool().unwrap());
}
