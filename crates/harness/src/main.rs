//! `cargo harness`: streams a test card through the real sender and receiver
//! on localhost in a set of scenarios and writes a report to look at.
//!
//! ```text
//! cargo harness [--out <dir>] [--seconds <s>] [--only <scenario>]...
//!               [--load <cores>] [--link <Mbit/s>] [--jpeg-quality <1..100>]
//!               [--baseline <report.json>] [--check]
//!               [--fail-on-regression] [--list]
//! cargo harness --soak <duration> [--fast [--cpu <percent>]] [--only <scenario>]
//!               [--link <Mbit/s>] [--check]
//! cargo harness --chaos <duration> [--seed <n>] [--only <scenario>]... [--check]
//! cargo harness --simulate <count> [--seed <n>] | --replay-fuzz <input> | --replay <trace> | --minimize <trace>
//! cargo harness --scenario <profile> [--only <scenario>] [--check]
//! cargo harness --chaos <duration> --overlap [--seed <n>] [--check]
//! cargo harness --sync <duration> [--link <Mbit/s>] [--check]
//! cargo harness --rate [--only <scenario>] [--link <Mbit/s>] [--check]
//! ```
//!
//! - `--soak` streams one scenario (default `game-1440p60`) for hours and
//!   appends a row per minute to `soak.csv` (see `soak.rs`). With `--fast`
//!   it pushes video as fast as the harness can while using at most
//!   `--cpu` percent of the machine (default 50).
//! - `--chaos` (alias `--xqc`) streams each scenario (default `game-1080p60`, plus
//!   `h264-game-1080p60` where VideoToolbox exists) for the duration while
//!   seeded faults fire (see `chaos.rs`).
//! - `--sync` checks that an audio-only receiver stamps audio within 1 ms
//!   of a video receiver of the same sender (see `sync.rs`).
//! - `--rate` halves the link's rate for 30 s, once at fixed JPEG quality
//!   and once with the sender adapting it, and compares drops (see
//!   `rate.rs`).
//! - `--jpeg-quality` overrides the quality of JPEG scenarios, including
//!   the ceiling in `--rate`. It leaves the separate `--sync` test alone.
//!
//! - `--load` keeps that many cores busy in child processes while scenarios
//!   run (default 1), the way OBS's own rendering does on a streaming
//!   machine. An idle machine lets its cores slow down between frames, which
//!   makes every frame wake cold cores; `--load 0` measures that worst case.
//! - `--link` sends the sender's bytes through a relay limited to that
//!   payload rate, as a real network would (`--link 940` for gigabit
//!   Ethernet, 2350 for 2.5 GbE). Without it the stream crosses localhost,
//!   which takes no measurable time.
//! - `--check` exits 1 if a correctness check fails (delivery, order, stamps,
//!   PSNR, latency bounds, encryption).
//! - `--baseline` compares speed and quality with an earlier `report.json`;
//!   `--fail-on-regression` exits 1 if a metric got worse than its tolerance.
//!
//! Output: `<dir>/index.html`, `report.json`, `summary.md` and frame PNGs.
//! With `GITHUB_STEP_SUMMARY` set, the summary is appended to the job page.

mod audio;
mod chaos;
mod fanout;
mod link;
mod live;
mod pattern;
mod profiles;
mod rate;
mod report;
mod scenario;
mod soak;
mod sync;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use engine::Discovery;
use harness::simulate;

struct Args {
    out: PathBuf,
    seconds: f64,
    only: Vec<String>,
    baseline: Option<PathBuf>,
    load: usize,
    link_mbps: Option<f64>,
    jpeg_quality: Option<u8>,
    check: bool,
    fail_on_regression: bool,
    list: bool,
    /// Frames to keep as `<scenario>/clip/*.png`, 0 for none.
    clip: usize,
    soak: Option<Duration>,
    /// `--fast`'s CPU budget, percent of all cores.
    fast_cpu: Option<f64>,
    cpu: Option<f64>,
    chaos: Option<Duration>,
    seed: Option<u64>,
    sync: Option<Duration>,
    rate: bool,
    simulation: Option<simulate::Mode>,
    profile: Option<String>,
}

/// Child processes that each keep a core busy, stopped on drop. A child
/// also exits when its stdin closes, so it never outlives the harness.
struct Load(Vec<std::process::Child>);

impl Load {
    fn start(cores: usize) -> Load {
        use std::process::{Command, Stdio};
        let Ok(exe) = std::env::current_exe() else {
            return Load(Vec::new());
        };
        Load(
            (0..cores)
                .filter_map(|_| {
                    Command::new(&exe)
                        .arg("--spin")
                        .stdin(Stdio::piped())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .spawn()
                        .ok()
                })
                .collect(),
        )
    }
}

impl Drop for Load {
    fn drop(&mut self) {
        for child in &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// The child side of [`Load`]: spin until stdin closes.
fn spin() -> ! {
    std::thread::spawn(|| {
        let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
        std::process::exit(0);
    });
    let mut n = 0u64;
    loop {
        n = std::hint::black_box(n.wrapping_add(1));
    }
}

fn parse() -> Result<Args, String> {
    let mut args = Args {
        out: PathBuf::from("harness-report"),
        seconds: 5.0,
        only: Vec::new(),
        load: 1,
        link_mbps: None,
        jpeg_quality: None,
        baseline: None,
        check: false,
        fail_on_regression: false,
        list: false,
        clip: 0,
        soak: None,
        fast_cpu: None,
        cpu: None,
        chaos: None,
        seed: None,
        sync: None,
        rate: false,
        simulation: None,
        profile: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = || it.next().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--out" => args.out = value()?.into(),
            "--seconds" => {
                args.seconds = value()?
                    .parse()
                    .map_err(|_| "--seconds takes a number".to_string())?;
            }
            "--only" => args.only.push(value()?),
            "--jpeg-quality" => {
                let q = value()?
                    .parse::<u8>()
                    .ok()
                    .filter(|q| (1..=100).contains(q))
                    .ok_or("--jpeg-quality takes a number from 1 to 100")?;
                args.jpeg_quality = Some(q);
            }
            "--load" => {
                args.load = value()?
                    .parse()
                    .map_err(|_| "--load takes a number of cores".to_string())?;
            }
            "--link" => {
                args.link_mbps = Some(
                    value()?
                        .parse()
                        .map_err(|_| "--link takes a rate in Mbit/s".to_string())?,
                );
            }
            "--baseline" => args.baseline = Some(value()?.into()),
            "--clip" => {
                args.clip = value()?
                    .parse()
                    .map_err(|_| "--clip takes a number of frames".to_string())?;
            }
            "--check" => args.check = true,
            "--fail-on-regression" => args.fail_on_regression = true,
            "--list" => args.list = true,
            "--soak" => args.soak = Some(live::parse_duration(&value()?)?),
            "--fast" => args.fast_cpu = Some(DEFAULT_FAST_CPU_PERCENT),
            "--cpu" => {
                let cpu: f64 = value()?
                    .trim_end_matches('%')
                    .parse()
                    .map_err(|_| "--cpu takes a percentage".to_string())?;
                if !(1.0..=100.0).contains(&cpu) {
                    return Err("--cpu takes a percentage from 1 to 100".into());
                }
                args.cpu = Some(cpu);
            }
            "--chaos" | "--xqc" => args.chaos = Some(live::parse_duration(&value()?)?),
            "--sync" => args.sync = Some(live::parse_duration(&value()?)?),
            "--rate" => args.rate = true,
            "--simulate" | "--replay-fuzz" | "--replay" | "--minimize" => {
                if args.simulation.is_some() {
                    return Err("select one simulation mode".into());
                }
                args.simulation = Some(simulate::Mode::parse(&arg, &value()?)?);
            }
            "--scenario" | "--overlap" => {
                if args.profile.is_some() {
                    return Err("select one chaos profile".into());
                }
                let name = if arg == "--overlap" {
                    "overlap".to_string()
                } else {
                    value()?
                };
                if name != "overlap" && !profiles::NAMES.contains(&name.as_str()) {
                    return Err(format!(
                        "unknown profile {name}, choose {}",
                        profiles::NAMES.join(", ")
                    ));
                }
                args.profile = Some(name);
            }
            "--seed" => {
                args.seed = Some(
                    value()?
                        .parse()
                        .map_err(|_| "--seed takes a whole number".to_string())?,
                );
            }
            other => {
                return Err(format!(
                    "unknown argument {other}; see crates/harness/src/main.rs"
                ));
            }
        }
    }
    if let Some(name) = &args.profile {
        if name == "overlap" && args.chaos.is_none() {
            return Err("--overlap requires --chaos <duration>".into());
        }
        if args.chaos.is_some()
            && !matches!(
                name.as_str(),
                "overlap" | "overnight-stream" | "idle-to-motion"
            )
        {
            return Err(format!("{name} runs one fixed sequence, omit --chaos"));
        }
        let duration =
            args.chaos
                .get_or_insert(Duration::from_secs(if name == "overnight-stream" {
                    8 * 3600
                } else if name == "idle-to-motion" {
                    1820
                } else {
                    30
                }));
        if *duration < Duration::from_secs(21) || *duration > Duration::from_secs(24 * 3600) {
            return Err("profile duration must be between 21s and 24h".into());
        }
        if args.only.is_empty() {
            args.only.push("game-1440p60".into())
        }
    }
    if let Some(cpu) = args.cpu {
        if args.fast_cpu.is_none() {
            return Err("--cpu is the budget for --fast".into());
        }
        args.fast_cpu = Some(cpu);
    }
    if args.fast_cpu.is_some() {
        if args.soak.is_none() {
            return Err("--fast goes with --soak".into());
        }
        if live::cpu_seconds().is_none() {
            return Err("--fast needs this process's CPU time, read on Linux and macOS".into());
        }
    }
    Ok(args)
}

/// `--fast`'s CPU budget without `--cpu`: half the machine, so the run
/// leaves the other half to whatever else runs.
const DEFAULT_FAST_CPU_PERCENT: f64 = 50.0;

fn commit() -> Option<String> {
    let run = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    let sha = run(&["rev-parse", "--short", "HEAD"])?;
    let dirty =
        run(&["status", "--porcelain", "--untracked-files=no"]).is_some_and(|s| !s.is_empty());
    Some(if dirty { format!("{sha}-dirty") } else { sha })
}

/// Writes a `--soak` or `--chaos` report and picks the exit code: 2 if the
/// run could not stream at all, 1 for failed checks with `--check`.
fn finish_long_run(
    args: &Args,
    summary: &str,
    json: &impl serde::Serialize,
    failed: usize,
    errored: bool,
) -> ExitCode {
    if let Err(e) = report::write_long_run(&args.out, summary, json) {
        eprintln!("harness: writing the report: {e}");
        return ExitCode::from(2);
    }
    if let Some(path) = std::env::var_os("GITHUB_STEP_SUMMARY") {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(path) {
            let _ = f.write_all(summary.as_bytes());
        }
    }
    print!("{summary}");
    eprintln!("harness: report in {}", args.out.display());
    if errored {
        ExitCode::from(2)
    } else if args.check && failed > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn main() -> ExitCode {
    if std::env::args().nth(1).as_deref() == Some("--spin") {
        spin();
    }
    let args = match parse() {
        Ok(args) => args,
        Err(e) => {
            eprintln!("harness: {e}");
            return ExitCode::from(2);
        }
    };
    if [args.soak, args.chaos, args.sync]
        .iter()
        .filter(|m| m.is_some())
        .count()
        + usize::from(args.rate)
        + usize::from(args.simulation.is_some())
        > 1
    {
        eprintln!("harness: select one run mode");
        return ExitCode::from(2);
    }
    if let Some(mode) = args.simulation {
        return match simulate::run(mode, args.seed.unwrap_or(7), &args.out) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("harness: {e}");
                ExitCode::FAILURE
            }
        };
    }
    // The long-run modes pick their own defaults.
    let default_only: Vec<String> = if !args.only.is_empty() {
        Vec::new()
    } else if args.soak.is_some() || args.rate {
        vec!["game-1440p60".into()]
    } else if args.chaos.is_some() {
        vec!["game-1080p60".into(), "h264-game-1080p60".into()]
    } else {
        Vec::new()
    };
    let only = if default_only.is_empty() {
        &args.only
    } else {
        &default_only
    };
    let mut scenarios: Vec<_> = scenario::all()
        .into_iter()
        .filter(|s| only.is_empty() || only.iter().any(|o| o == s.name))
        .collect();
    if args.soak.is_some() && scenarios.len() > 1 {
        eprintln!("harness: --soak runs one scenario; give one --only");
        return ExitCode::from(2);
    }
    if args.list {
        println!(
            "Chaos profiles (--scenario): {}",
            profiles::NAMES.join(", ")
        );
    }
    if args.chaos.is_some()
        && scenarios
            .iter()
            .any(|s| s.paired || s.slow_sink_ms.is_some())
    {
        eprintln!("chaos needs an open stream without a fixed slow receiver");
        return ExitCode::from(2);
    }
    if args.list || scenarios.is_empty() {
        for s in scenario::all() {
            println!("{:22} {}", s.name, s.description);
        }
        return if args.list {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(2)
        };
    }
    if let Some(quality) = args.jpeg_quality {
        for scenario in scenarios.iter_mut().filter(|s| s.encoder.is_none()) {
            scenario.quality = quality;
        }
    }
    let baseline = match &args.baseline {
        Some(path) => match std::fs::read_to_string(path)
            .map_err(|e| e.to_string())
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).map_err(|e| e.to_string()))
        {
            Ok(v) => Some(v),
            Err(e) => {
                eprintln!("harness: baseline {}: {e}", path.display());
                return ExitCode::from(2);
            }
        },
        None => None,
    };
    let discovery = match Discovery::new() {
        Ok(d) => Arc::new(d),
        Err(e) => {
            eprintln!("harness: discovery: {e}");
            return ExitCode::from(2);
        }
    };
    if let Err(e) = std::fs::create_dir_all(&args.out) {
        eprintln!("harness: {}: {e}", args.out.display());
        return ExitCode::from(2);
    }

    if let Some(duration) = args.sync {
        if duration < Duration::from_secs(20) {
            eprintln!("harness: --sync needs 20 s or more; the first 8 s are left out");
            return ExitCode::from(2);
        }
        let _load = Load::start(args.load);
        eprintln!("harness: sync for {duration:?}…");
        let report = sync::run(duration, &discovery, args.link_mbps, commit());
        let summary = sync::summary_markdown(&report);
        let failed = report.checks.iter().filter(|c| !c.ok).count();
        return finish_long_run(&args, &summary, &report, failed, report.error.is_some());
    }
    if args.rate {
        let [s] = &scenarios[..] else {
            eprintln!("harness: --rate runs one JPEG scenario; give one --only");
            return ExitCode::from(2);
        };
        let _load = Load::start(args.load);
        let report = rate::run(s, &discovery, args.link_mbps, commit());
        let summary = rate::summary_markdown(&report);
        let failed = report.checks.iter().filter(|c| !c.ok).count();
        return finish_long_run(&args, &summary, &report, failed, report.error.is_some());
    }
    if let Some(duration) = args.soak {
        // Frame stamps carry 24 bits: 77 hours at 60 fps. A fast run stops
        // at the limit by itself.
        if args.fast_cpu.is_none() && duration > Duration::from_secs(72 * 3600) {
            eprintln!("harness: --soak runs at most 72h; the frame stamp has 24 bits");
            return ExitCode::from(2);
        }
        let _load = Load::start(args.load);
        let s = &scenarios[0];
        eprintln!("harness: soak {} for {:?}…", s.name, duration);
        let report = soak::run(
            s,
            duration,
            &discovery,
            args.link_mbps,
            &args.out,
            commit(),
            args.load,
            args.fast_cpu,
        );
        let summary = soak::summary_markdown(&report);
        let failed = report.checks.iter().filter(|c| !c.ok).count();
        return finish_long_run(&args, &summary, &report, failed, report.error.is_some());
    }
    if let Some(duration) = args.chaos {
        let _load = Load::start(args.load);
        let seed = args.seed.unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(1, |d| d.as_secs())
        });
        let mut runs = Vec::new();
        for s in &scenarios {
            match &args.profile {
                Some(name) => eprintln!("harness: {name} on {}, seed {seed}…", s.name),
                None => eprintln!("harness: chaos {} for {duration:?}, seed {seed}…", s.name),
            }
            runs.push(chaos::run(
                s,
                duration,
                seed,
                &discovery,
                args.link_mbps,
                &args.out,
                args.profile.as_deref(),
            ));
        }
        let report = chaos::ChaosReport {
            mode: "chaos",
            seed,
            commit: commit(),
            link_mbps: args.link_mbps.unwrap_or(live::CHAOS_LINK_MBPS),
            busy_cores: args.load,
            scenarios: runs,
        };
        let summary = chaos::summary_markdown(&report);
        let errored = report.scenarios.iter().any(|s| s.error.is_some());
        return finish_long_run(&args, &summary, &report, report.failed_checks(), errored);
    }

    let mut results = Vec::new();
    let load = Load::start(args.load);
    for s in &scenarios {
        eprintln!("harness: {} ({} s)…", s.name, args.seconds);
        let (outcome, samples, clip) =
            scenario::run(s, args.seconds, &discovery, args.link_mbps, args.clip);
        if let Err(e) = report::write_clip(&args.out, s, &clip) {
            eprintln!("harness: clip for {}: {e}", s.name);
        }
        let images =
            report::write_images(&args.out, s, &samples, &outcome.psnr_db).unwrap_or_else(|e| {
                eprintln!("harness: images for {}: {e}", s.name);
                Vec::new()
            });
        let deltas = baseline
            .as_ref()
            .map(|b| report::compare(&outcome, s.name, b))
            .unwrap_or_default();
        let passed = outcome.checks.iter().all(|c| c.ok);
        let link = outcome
            .engine
            .as_ref()
            .and_then(|e| e.link_estimate_mbps)
            .map_or(String::new(), |mbps| {
                format!(", link estimate {mbps:.0} Mbit/s")
            });
        eprintln!(
            "harness: {} {}: {:.1} fps, latency p50 {:.1} / p95 {:.1} ms, {} missing, {} skipped at start{link}; audio {}",
            s.name,
            if passed { "pass" } else { "FAIL" },
            outcome.fps_received,
            outcome.latency_ms.p50,
            outcome.latency_ms.p95,
            outcome.missing,
            outcome.skipped_at_start,
            report::audio_summary(&outcome.audio),
        );
        results.push(report::ScenarioReport {
            scenario: s.clone(),
            passed,
            outcome,
            images,
            baseline: deltas,
        });
    }

    drop(load);

    let report = report::Report {
        report_version: report::REPORT_VERSION,
        created_unix: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs()),
        commit: commit(),
        machine: report::Machine {
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            cpus: std::thread::available_parallelism().map_or(1, |n| n.get()),
            busy_cores: args.load,
            link_mbps: args.link_mbps,
        },
        seconds_per_scenario: args.seconds,
        baseline: args.baseline.as_ref().map(|p| p.display().to_string()),
        scenarios: results,
    };
    let summary = report::summary_markdown(&report);
    let written = std::fs::write(
        args.out.join("report.json"),
        serde_json::to_string_pretty(&report).unwrap_or_default(),
    )
    .and_then(|()| std::fs::write(args.out.join("summary.md"), &summary))
    .and_then(|()| std::fs::write(args.out.join("index.html"), report::html(&report)));
    if let Err(e) = written {
        eprintln!("harness: writing the report: {e}");
        return ExitCode::from(2);
    }
    if let Some(path) = std::env::var_os("GITHUB_STEP_SUMMARY") {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(path) {
            let _ = f.write_all(summary.as_bytes());
        }
    }
    print!("{summary}");
    eprintln!(
        "harness: report in {}",
        args.out.join("index.html").display()
    );

    let failed = args.check && report.failed_checks() > 0;
    let regressed = args.fail_on_regression && report.regressions() > 0;
    if failed || regressed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
