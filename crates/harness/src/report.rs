//! The report: `report.json` for tools and agents, `summary.md` for a quick
//! read (and the CI job summary), `index.html` with charts and frames for
//! people, and PNGs of sampled frames, their differences and 1:1 crops.

use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use serde::Serialize;
use serde_json::Value;

use crate::pattern::Rgba;
use crate::scenario::{Check, Outcome, Sample, Scenario};

/// Report layout version: bump when a field changes meaning.
pub const REPORT_VERSION: u32 = 1;

#[derive(Serialize)]
pub struct Report {
    pub report_version: u32,
    pub created_unix: u64,
    pub commit: Option<String>,
    pub machine: Machine,
    pub seconds_per_scenario: f64,
    pub baseline: Option<String>,
    pub scenarios: Vec<ScenarioReport>,
}

#[derive(Serialize)]
pub struct Machine {
    pub os: &'static str,
    pub arch: &'static str,
    pub cpus: usize,
    /// Cores kept busy while scenarios ran (`--load`).
    pub busy_cores: usize,
    /// The sender's payload rate to the receiver (`--link`); `None` is
    /// localhost.
    pub link_mbps: Option<f64>,
}

impl Machine {
    fn describe(&self) -> String {
        let link = self
            .link_mbps
            .map_or("localhost".to_string(), |m| format!("{m:.0} Mbit/s link"));
        format!(
            "{} {} · {} CPUs, {} kept busy · {link}",
            self.os, self.arch, self.cpus, self.busy_cores
        )
    }
}

#[derive(Serialize)]
pub struct ScenarioReport {
    pub scenario: Scenario,
    pub passed: bool,
    pub outcome: Outcome,
    pub images: Vec<Images>,
    pub baseline: Vec<Delta>,
}

/// Paths relative to the report folder.
#[derive(Serialize)]
pub struct Images {
    pub index: u32,
    pub psnr_db: f64,
    pub source: String,
    pub received: String,
    /// |source − received| × 8 as a heat map: black is identical.
    pub difference: String,
    pub crop_source: String,
    pub crop_received: String,
    pub crop_difference: String,
}

#[derive(Serialize)]
pub struct Delta {
    pub metric: &'static str,
    pub baseline: f64,
    pub current: f64,
    pub change_percent: f64,
    /// "better", "worse" or "same", against the metric's tolerance.
    pub verdict: &'static str,
}

impl Report {
    /// Failed checks outside scenarios with a known issue.
    pub fn failed_checks(&self) -> usize {
        self.scenarios
            .iter()
            .filter(|s| s.scenario.known_issue.is_none())
            .flat_map(|s| &s.outcome.checks)
            .filter(|c| !c.ok)
            .count()
    }

    fn known_failures(&self) -> usize {
        self.scenarios
            .iter()
            .filter(|s| s.scenario.known_issue.is_some() && !s.passed)
            .count()
    }

    fn headline(&self) -> String {
        let (failed, known) = (self.failed_checks(), self.known_failures());
        let mut text = if failed == 0 {
            "all checks pass".to_string()
        } else {
            format!("{failed} checks failed")
        };
        if known > 0 {
            text += &format!(
                " ({known} known issue{})",
                if known == 1 { "" } else { "s" }
            );
        }
        text
    }

    pub fn regressions(&self) -> usize {
        self.scenarios
            .iter()
            .flat_map(|s| &s.baseline)
            .filter(|d| d.verdict == "worse")
            .count()
    }
}

// --- Images -----------------------------------------------------------------

fn write_png(path: &Path, img: &Rgba) -> Result<(), String> {
    let file = fs::File::create(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), img.width, img.height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
    writer
        .write_image_data(&img.data)
        .map_err(|e| e.to_string())
}

/// Box-filters `img` down by an integer factor so it is at most 960 wide.
fn shrink(img: &Rgba) -> Rgba {
    let f = img.width.div_ceil(960).max(1);
    if f == 1 {
        return img.clone();
    }
    let (w, h) = (img.width / f, img.height / f);
    let mut data = Vec::with_capacity(w as usize * h as usize * 4);
    for y in 0..h {
        for x in 0..w {
            let mut sum = [0u32; 4];
            for dy in 0..f {
                for dx in 0..f {
                    let i = (((y * f + dy) * img.width + x * f + dx) * 4) as usize;
                    for (s, v) in sum.iter_mut().zip(&img.data[i..i + 4]) {
                        *s += u32::from(*v);
                    }
                }
            }
            data.extend(sum.map(|s| (s / (f * f)) as u8));
        }
    }
    Rgba {
        width: w,
        height: h,
        data,
    }
}

/// Per-pixel error ×8 as black → red → yellow → white. Shrinks by keeping
/// each block's worst pixel, so isolated errors stay visible.
fn difference(a: &Rgba, b: &Rgba, f: u32) -> Rgba {
    let (w, h) = (a.width / f, a.height / f);
    let mut data = Vec::with_capacity(w as usize * h as usize * 4);
    for y in 0..h {
        for x in 0..w {
            let mut worst = 0u32;
            for dy in 0..f {
                for dx in 0..f {
                    let i = (((y * f + dy) * a.width + x * f + dx) * 4) as usize;
                    let d = (0..4)
                        .map(|c| u32::from(a.data[i + c].abs_diff(b.data[i + c])))
                        .max()
                        .unwrap_or(0);
                    worst = worst.max(d);
                }
            }
            let v = (worst * 8).min(765);
            let px = [
                v.min(255),
                v.saturating_sub(255).min(255),
                v.saturating_sub(510),
            ];
            data.extend([px[0] as u8, px[1] as u8, px[2] as u8, 255]);
        }
    }
    Rgba {
        width: w,
        height: h,
        data,
    }
}

/// A 1:1 window over the fine-detail tiles.
fn crop(img: &Rgba) -> Rgba {
    let (w, h) = (400.min(img.width), 225.min(img.height));
    let x0 = (img.width / 4).min(img.width - w);
    let y0 = (img.height / 6 + 8).min(img.height - h);
    let mut data = Vec::with_capacity(w as usize * h as usize * 4);
    for y in y0..y0 + h {
        let i = ((y * img.width + x0) * 4) as usize;
        data.extend_from_slice(&img.data[i..i + w as usize * 4]);
    }
    Rgba {
        width: w,
        height: h,
        data,
    }
}

/// Writes `--clip` frames as `<scenario>/clip/000000.png` onwards, shrunk
/// like the sampled frames, replacing an earlier clip.
pub fn write_clip(out: &Path, scenario: &Scenario, clip: &[Rgba]) -> Result<(), String> {
    let dir = out.join(scenario.name).join("clip");
    if dir.exists() {
        fs::remove_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    if clip.is_empty() {
        return Ok(());
    }
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    for (n, frame) in clip.iter().enumerate() {
        write_png(&dir.join(format!("{n:06}.png")), &shrink(frame))?;
    }
    Ok(())
}

pub fn write_images(
    out: &Path,
    scenario: &Scenario,
    samples: &[Sample],
    psnr: &[f64],
) -> Result<Vec<Images>, String> {
    let dir = out.join(scenario.name);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let mut images = Vec::new();
    for (sample, &psnr_db) in samples.iter().zip(psnr) {
        let name = |kind: &str| format!("{}/{:06}-{kind}.png", scenario.name, sample.index);
        let f = sample.source.width.div_ceil(960).max(1);
        let same_size = (sample.source.width, sample.source.height)
            == (sample.received.width, sample.received.height);
        let entry = Images {
            index: sample.index,
            psnr_db,
            source: name("source"),
            received: name("received"),
            difference: name("difference"),
            crop_source: name("crop-source"),
            crop_received: name("crop-received"),
            crop_difference: name("crop-difference"),
        };
        write_png(&out.join(&entry.source), &shrink(&sample.source))?;
        write_png(&out.join(&entry.received), &shrink(&sample.received))?;
        let (cs, cr) = (crop(&sample.source), crop(&sample.received));
        write_png(&out.join(&entry.crop_source), &cs)?;
        write_png(&out.join(&entry.crop_received), &cr)?;
        if same_size {
            write_png(
                &out.join(&entry.difference),
                &difference(&sample.source, &sample.received, f),
            )?;
            write_png(&out.join(&entry.crop_difference), &difference(&cs, &cr, 1))?;
        }
        images.push(entry);
    }
    Ok(images)
}

// --- Baseline ---------------------------------------------------------------

/// (metric, JSON path in the outcome, lower is better, tolerance %,
/// smallest absolute change that counts). Both limits must be exceeded, so
/// sub-millisecond jitter on tiny values is not a regression.
const METRICS: &[(&str, &[&str], bool, f64, f64)] = &[
    ("latency p50 ms", &["latency_ms", "p50"], true, 25.0, 1.0),
    ("latency p95 ms", &["latency_ms", "p95"], true, 25.0, 2.0),
    ("fps received", &["fps_received"], false, 5.0, 1.0),
    ("push p95 ms", &["push_ms", "p95"], true, 50.0, 0.5),
    ("encode ms", &["engine", "encode_ms"], true, 25.0, 0.5),
    ("decode ms", &["engine", "decode_ms"], true, 25.0, 0.5),
    ("Mbit/s", &["engine", "mbit_per_s"], true, 10.0, 5.0),
    ("CPU %", &["cpu_percent"], true, 25.0, 5.0),
    ("missing frames", &["missing"], true, 0.0, 2.0),
    (
        "audio latency p95 ms",
        &["audio", "latency_ms", "p95"],
        true,
        25.0,
        1.0,
    ),
    (
        "audio timestamp step ms",
        &["audio", "max_timestamp_step_ms"],
        true,
        50.0,
        0.25,
    ),
    (
        "missing audio packets",
        &["audio", "missing"],
        true,
        0.0,
        0.5,
    ),
];

/// The audio column: packets through, or what went wrong, and latency.
pub fn audio_summary(a: &crate::scenario::AudioOutcome) -> String {
    let faults = a.missing + a.out_of_order + a.repeated + a.damaged + a.unreadable;
    let through = if faults == 0 {
        format!("{}/{} exact", a.received, a.sent)
    } else {
        format!("{faults} bad of {}", a.sent)
    };
    format!("{through}, p95 {:.1} ms", a.latency_ms.p95)
}

fn lookup(value: &Value, path: &[&str]) -> Option<f64> {
    path.iter().try_fold(value, |v, key| v.get(key))?.as_f64()
}

pub fn compare(current: &Outcome, scenario: &str, baseline: &Value) -> Vec<Delta> {
    let Some(base) = baseline["scenarios"]
        .as_array()
        .and_then(|s| s.iter().find(|s| s["scenario"]["name"] == scenario))
    else {
        return Vec::new();
    };
    let current = serde_json::to_value(current).unwrap_or_default();
    let mut deltas = Vec::new();
    for &(metric, path, lower_better, tolerance, floor) in METRICS {
        let (Some(b), Some(c)) = (lookup(&base["outcome"], path), lookup(&current, path)) else {
            continue;
        };
        let change = if b == 0.0 {
            if c == 0.0 { 0.0 } else { 100.0 }
        } else {
            100.0 * (c - b) / b.abs()
        };
        let worse = if lower_better { change } else { -change };
        let verdict = if (c - b).abs() < floor {
            "same"
        } else if worse > tolerance {
            "worse"
        } else if worse < -tolerance {
            "better"
        } else {
            "same"
        };
        deltas.push(Delta {
            metric,
            baseline: b,
            current: c,
            change_percent: change,
            verdict,
        });
    }
    // Quality is compared in dB, not percent.
    let min_psnr = |v: &Value| {
        v["psnr_db"]
            .as_array()
            .and_then(|a| a.iter().filter_map(Value::as_f64).reduce(f64::min))
    };
    if let (Some(b), Some(c)) = (min_psnr(&base["outcome"]), min_psnr(&current)) {
        let verdict = if c < b - 0.5 {
            "worse"
        } else if c > b + 0.5 {
            "better"
        } else {
            "same"
        };
        deltas.push(Delta {
            metric: "min PSNR dB",
            baseline: b,
            current: c,
            change_percent: 100.0 * (c - b) / b,
            verdict,
        });
    }
    deltas
}

// --- Text -------------------------------------------------------------------

/// CPU in the tables is a share of the whole machine (100 % = every core
/// busy); `cpu_percent` in report.json stays per core (100 % = one core).
fn opt(v: Option<f64>, digits: usize) -> String {
    v.map_or("–".into(), |v| format!("{v:.digits$}"))
}

/// "pass", "FAIL (known issue)" or `fail`.
fn status(s: &ScenarioReport, fail: &'static str) -> &'static str {
    match (s.passed, s.scenario.known_issue.is_some()) {
        (true, _) => "pass",
        (false, true) => "FAIL (known issue)",
        (false, false) => fail,
    }
}

fn min_psnr(o: &Outcome) -> Option<f64> {
    o.psnr_db.iter().copied().reduce(f64::min)
}

pub fn summary_markdown(report: &Report) -> String {
    let mut md = String::new();
    let _ = writeln!(md, "# Teleport RS harness: {}\n", report.headline());
    let _ = writeln!(
        md,
        "Commit {} · {} · {} s per scenario{}\n",
        report.commit.as_deref().unwrap_or("unknown"),
        report.machine.describe(),
        report.seconds_per_scenario,
        report
            .baseline
            .as_ref()
            .map_or(String::new(), |b| format!(" · baseline {b}"))
    );
    if let Some(s) = report
        .scenarios
        .iter()
        .find(|s| s.scenario.encoder.is_none())
    {
        let _ = writeln!(md, "{}\n", s.scenario.encoder_setting());
    }
    md += "| Scenario | Checks | fps in | Latency p50 / p95 ms | Encode / decode ms | Mbit/s | CPU % of machine | Min PSNR dB | Missing | Audio |\n";
    md += "|---|---|---|---|---|---|---|---|---|---|\n";
    for s in &report.scenarios {
        let o = &s.outcome;
        let e = o.engine.as_ref();
        let _ = writeln!(
            md,
            "| {} | {} | {:.1} | {:.1} / {:.1} | {} / {} | {} | {} | {} | {} | {} |",
            s.scenario.name,
            status(s, "**FAIL**"),
            o.fps_received,
            o.latency_ms.p50,
            o.latency_ms.p95,
            opt(e.and_then(|e| e.encode_ms), 1),
            opt(e.map(|e| e.decode_ms), 1),
            opt(e.map(|e| e.mbit_per_s), 0),
            opt(
                o.cpu_percent.map(|c| c / report.machine.cpus.max(1) as f64),
                1
            ),
            opt(min_psnr(o), 1),
            o.missing,
            audio_summary(&o.audio),
        );
    }
    for s in &report.scenarios {
        let failed: Vec<_> = s.outcome.checks.iter().filter(|c| !c.ok).collect();
        let worse: Vec<_> = s.baseline.iter().filter(|d| d.verdict == "worse").collect();
        if failed.is_empty() && worse.is_empty() {
            continue;
        }
        let _ = writeln!(md, "\n## {}\n", s.scenario.name);
        if let Some(issue) = s.scenario.known_issue {
            let _ = writeln!(md, "Known issue: {issue}\n");
        }
        for c in failed {
            let _ = writeln!(md, "- FAIL {}: {}", c.name, c.detail);
        }
        for d in worse {
            let _ = writeln!(
                md,
                "- Worse than baseline: {} {:.2} → {:.2} ({:+.0}%)",
                d.metric, d.baseline, d.current, d.change_percent
            );
        }
    }
    md += "\nOpen index.html for charts and frames; report.json has every number.\n";
    md
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Latency over the run, with p50 and p95 lines.
fn latency_chart(o: &Outcome) -> String {
    let (w, h, pad) = (640.0, 200.0, 36.0);
    let span = o.latency_series.last().map_or(1.0, |p| p[0]).max(0.001);
    let top = (o.latency_ms.p99 * 1.3)
        .max(o.latency_ms.p50 * 2.0)
        .max(1.0);
    let x = |t: f64| pad + (t / span) * (w - pad - 8.0);
    let y = |ms: f64| h - pad / 2.0 - (ms.min(top) / top) * (h - pad);
    let points: String = o
        .latency_series
        .iter()
        .map(|p| format!("{:.1},{:.1} ", x(p[0]), y(p[1])))
        .collect();
    let mut svg = format!(
        r#"<svg viewBox="0 0 {w} {h}" class="chart" role="img" aria-label="Latency over time">"#
    );
    // p50 labelled on the left, p95 on the right, so close values stay legible.
    for (label, ms, class, lx, anchor) in [
        ("p50", o.latency_ms.p50, "p50", pad + 4.0, "start"),
        ("p95", o.latency_ms.p95, "p95", w - 8.0, "end"),
    ] {
        let _ = write!(
            svg,
            r#"<line x1="{pad}" x2="{}" y1="{y:.1}" y2="{y:.1}" class="{class}"/><text x="{lx}" y="{:.1}" class="lbl {class}" text-anchor="{anchor}">{label} {ms:.1} ms</text>"#,
            w - 8.0,
            y(ms) - 3.0,
            y = y(ms),
        );
    }
    let _ = write!(
        svg,
        r#"<polyline points="{points}" class="series"/><text x="4" y="14" class="lbl">{top:.0} ms</text><text x="4" y="{:.0}" class="lbl">0</text><text x="{:.0}" y="{h}" class="lbl">{span:.1} s</text></svg>"#,
        h - pad / 2.0,
        w - 40.0,
    );
    svg
}

/// Latency histogram, 40 bins up to the p99 × 1.3.
fn histogram(o: &Outcome) -> String {
    let (w, h) = (320.0, 200.0);
    let top = (o.latency_ms.p99 * 1.3).max(1.0);
    let mut bins = [0u32; 40];
    for p in &o.latency_series {
        let i = ((p[1] / top) * 40.0) as usize;
        bins[i.min(39)] += 1;
    }
    let most = f64::from(*bins.iter().max().unwrap_or(&1).max(&1));
    let mut svg = format!(
        r#"<svg viewBox="0 0 {w} {h}" class="chart" role="img" aria-label="Latency histogram">"#
    );
    for (i, &n) in bins.iter().enumerate() {
        let bh = f64::from(n) / most * (h - 30.0);
        let _ = write!(
            svg,
            r#"<rect x="{:.1}" y="{:.1}" width="{:.1}" height="{bh:.1}" class="bar"><title>{:.1}–{:.1} ms: {n}</title></rect>"#,
            8.0 + i as f64 * (w - 16.0) / 40.0,
            h - 18.0 - bh,
            (w - 16.0) / 40.0 - 1.0,
            top * i as f64 / 40.0,
            top * (i + 1) as f64 / 40.0,
        );
    }
    let _ = write!(
        svg,
        r#"<text x="8" y="{h}" class="lbl">0</text><text x="{:.0}" y="{h}" class="lbl">{top:.0} ms</text></svg>"#,
        w - 50.0
    );
    svg
}

const STYLE: &str = r#"
:root{color-scheme:light dark;--bg:#fff;--fg:#1b1b1f;--muted:#6b6b76;--line:#e3e3e8;--ok:#1a7f37;--bad:#cf222e;--accent:#3b6fd8;--warn:#b26a00}
@media (prefers-color-scheme:dark){:root{--bg:#16161a;--fg:#e9e9ee;--muted:#9a9aa6;--line:#2c2c33;--ok:#3fb950;--bad:#ff6b6b;--accent:#7aa2ff;--warn:#e3a33b}}
body{font:14px/1.45 system-ui,sans-serif;background:var(--bg);color:var(--fg);margin:0 auto;max-width:1180px;padding:24px}
h1{font-size:22px;margin:0 0 4px}h2{font-size:18px;margin:36px 0 4px;padding-top:12px;border-top:1px solid var(--line)}
.muted{color:var(--muted)}table{border-collapse:collapse;width:100%;margin:12px 0}
th,td{text-align:left;padding:5px 8px;border-bottom:1px solid var(--line);font-variant-numeric:tabular-nums}
.ok{color:var(--ok)}.bad{color:var(--bad);font-weight:600}.better{color:var(--ok)}.worse{color:var(--bad)}
.charts{display:flex;gap:16px;flex-wrap:wrap}.chart{width:100%;max-width:640px;height:auto;border:1px solid var(--line);border-radius:6px}
.series{fill:none;stroke:var(--accent);stroke-width:1.2}.p50{stroke:var(--ok);stroke-dasharray:4 3;fill:var(--ok)}.p95{stroke:var(--warn);stroke-dasharray:4 3;fill:var(--warn)}
.bar{fill:var(--accent)}.lbl{font-size:11px;fill:var(--muted)}
.frames{display:grid;grid-template-columns:repeat(3,1fr);gap:8px;margin:8px 0 20px}.frames figure{margin:0}
.frames img{width:100%;image-rendering:pixelated;border-radius:4px;background:repeating-conic-gradient(#999 0 25%,#ccc 0 50%) 0 0/16px 16px}
figcaption{font-size:12px;color:var(--muted)}a{color:var(--accent)}
.warn-box{border-left:3px solid var(--warn);padding:6px 10px;background:color-mix(in srgb,var(--warn) 10%,transparent)}
"#;

pub fn html(report: &Report) -> String {
    let failed = report.failed_checks();
    let mut h = String::new();
    let _ = write!(
        h,
        "<!doctype html><html lang=en><meta charset=utf-8><meta name=viewport content='width=device-width,initial-scale=1'><title>Teleport RS harness</title><style>{STYLE}</style><body>"
    );
    let _ = write!(
        h,
        "<h1>Teleport RS harness <span class='{}'>{}</span></h1><p class=muted>Commit {} · {} · {} s per scenario{}. Every frame goes through the real sender and receiver over localhost.</p>",
        if failed == 0 { "ok" } else { "bad" },
        report.headline(),
        esc(report.commit.as_deref().unwrap_or("unknown")),
        report.machine.describe(),
        report.seconds_per_scenario,
        report
            .baseline
            .as_ref()
            .map_or(String::new(), |b| format!(" · compared with {}", esc(b))),
    );
    h += "<table><tr><th>Scenario<th>Checks<th>fps in<th>Latency p50 / p95 ms<th>Encode / decode ms<th>Mbit/s<th>CPU % of machine<th>Min PSNR dB<th>Missing<th>Audio</tr>";
    for s in &report.scenarios {
        let o = &s.outcome;
        let e = o.engine.as_ref();
        let _ = write!(
            h,
            "<tr><td><a href='#{n}'>{n}</a><td class={c}>{p}<td>{:.1}<td>{:.1} / {:.1}<td>{} / {}<td>{}<td>{}<td>{}<td>{}<td>{}</tr>",
            o.fps_received,
            o.latency_ms.p50,
            o.latency_ms.p95,
            opt(e.and_then(|e| e.encode_ms), 1),
            opt(e.map(|e| e.decode_ms), 1),
            opt(e.map(|e| e.mbit_per_s), 0),
            opt(
                o.cpu_percent.map(|c| c / report.machine.cpus.max(1) as f64),
                1
            ),
            opt(min_psnr(o), 1),
            o.missing,
            esc(&audio_summary(&o.audio)),
            n = s.scenario.name,
            c = if s.passed { "ok" } else { "bad" },
            p = status(s, "FAIL"),
        );
    }
    h += "</table>";

    for s in &report.scenarios {
        let sc = &s.scenario;
        let o = &s.outcome;
        let _ = write!(
            h,
            "<h2 id='{n}'>{n}</h2><p>{}</p><p class=muted>{:?} {}×{} at {} fps · {} · {} · {} sent, {} received, {} missing, {} skipped at start, {} dropped by the sender · push p95 {:.2} ms</p>",
            esc(sc.description),
            sc.format,
            sc.width,
            sc.height,
            sc.fps,
            sc.encoder_setting(),
            if sc.paired {
                "paired (encrypted)"
            } else {
                "open"
            },
            o.sent,
            o.received,
            o.missing,
            o.skipped_at_start,
            o.sender_dropped,
            o.push_ms.p95,
            n = sc.name,
        );
        if let Some(issue) = sc.known_issue {
            let _ = write!(
                h,
                "<p class=warn-box><b>Known issue.</b> {}</p>",
                esc(issue)
            );
        }
        if let Some(e) = &o.error {
            let _ = write!(h, "<p class=bad>{}</p>", esc(e));
        }
        h += "<table><tr><th>Check<th>Result<th>Detail</tr>";
        for c in &o.checks {
            let _ = write!(
                h,
                "<tr><td>{}<td class={}>{}<td>{}</tr>",
                esc(&c.name),
                if c.ok { "ok" } else { "bad" },
                if c.ok { "pass" } else { "FAIL" },
                esc(&c.detail)
            );
        }
        h += "</table>";
        if !s.baseline.is_empty() {
            h += "<table><tr><th>Metric<th>Baseline<th>Now<th>Change</tr>";
            for d in &s.baseline {
                let _ = write!(
                    h,
                    "<tr><td>{}<td>{:.2}<td>{:.2}<td class={}>{:+.1}% ({})</tr>",
                    d.metric, d.baseline, d.current, d.verdict, d.change_percent, d.verdict
                );
            }
            h += "</table>";
        }
        if let Some(e) = &o.engine {
            let _ = write!(
                h,
                "<p class=muted>Engine stats: transit {:.1} ms · receive {:.1} ms · decode {:.1} ms · sender encode {} ms · RTT {} ms · {:.0} Mbit/s</p>",
                e.transit_ms,
                e.receive_ms,
                e.decode_ms,
                opt(e.encode_ms, 1),
                opt(e.rtt_ms, 2),
                e.mbit_per_s
            );
        }
        let _ = write!(
            h,
            "<div class=charts>{}{}</div>",
            latency_chart(o),
            histogram(o)
        );
        for img in &s.images {
            let _ = write!(
                h,
                "<p><b>Frame {}</b> · PSNR {:.1} dB</p><div class=frames>\
                 <figure><img src='{}' alt='sent'><figcaption>Sent</figcaption></figure>\
                 <figure><img src='{}' alt='received'><figcaption>Received</figcaption></figure>\
                 <figure><img src='{}' alt='difference'><figcaption>Difference ×8 (black is identical)</figcaption></figure>\
                 <figure><img src='{}' alt='sent, 1:1'><figcaption>Sent, 1:1</figcaption></figure>\
                 <figure><img src='{}' alt='received, 1:1'><figcaption>Received, 1:1</figcaption></figure>\
                 <figure><img src='{}' alt='difference, 1:1'><figcaption>Difference ×8, 1:1</figcaption></figure></div>",
                img.index,
                img.psnr_db,
                img.source,
                img.received,
                img.difference,
                img.crop_source,
                img.crop_received,
                img.crop_difference
            );
        }
    }
    h += "</body></html>\n";
    h
}

/// `3600` as "1 h", `90` as "1 min 30 s": for the long-run modes' titles.
pub fn human_duration(seconds: f64) -> String {
    let s = seconds.round() as u64;
    let (h, m, s) = (s / 3600, s / 60 % 60, s % 60);
    let mut parts = Vec::new();
    if h > 0 {
        parts.push(format!("{h} h"));
    }
    if m > 0 {
        parts.push(format!("{m} min"));
    }
    if s > 0 || parts.is_empty() {
        parts.push(format!("{s} s"));
    }
    parts.join(" ")
}

/// A pass/fail list for `--soak` and `--chaos`.
pub fn checks_markdown(checks: &[Check]) -> String {
    let mut md = String::new();
    for c in checks {
        let _ = writeln!(
            md,
            "- {} {}: {}",
            if c.ok { "pass" } else { "**FAIL**" },
            c.name,
            c.detail
        );
    }
    md
}

/// `summary.md`, `report.json` and an `index.html` that shows the summary,
/// for `--soak` and `--chaos`.
pub fn write_long_run(out: &Path, summary: &str, json: &impl Serialize) -> Result<(), String> {
    let html = format!(
        "<!doctype html><html lang=en><meta charset=utf-8><meta name=viewport content='width=device-width,initial-scale=1'><title>Teleport RS harness</title><style>{STYLE}</style><body><pre style='white-space:pre-wrap'>{}</pre><p class=muted>report.json has every number.</p></body></html>",
        esc(summary)
    );
    std::fs::write(
        out.join("report.json"),
        serde_json::to_string_pretty(json).unwrap_or_default(),
    )
    .and_then(|()| std::fs::write(out.join("summary.md"), summary))
    .and_then(|()| std::fs::write(out.join("index.html"), html))
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scenario::Percentiles;

    /// Recreate the README comparison without bundling the full recording.
    /// Use the same RGB conversion and error map as the synthetic samples.
    #[test]
    #[ignore = "requires a 2560×1440 NV12 frame, see docs/HARNESS.md"]
    fn gameplay_screenshot() {
        use crate::pattern::to_rgba;
        use engine::media::{FrameRef, OwnedFrame, PixelFormat, Plane, jpeg};

        const W: usize = 2560;
        const H: usize = 1440;
        let input = std::env::var_os("TELEPORT_GAME_FRAME").expect("set TELEPORT_GAME_FRAME");
        let path = Path::new(&input);
        let bytes = fs::read(path).unwrap();
        assert_eq!(bytes.len(), W * H * 3 / 2);
        let (y, uv) = bytes.split_at(W * H);
        let frame = FrameRef::new(
            PixelFormat::Nv12,
            W as u32,
            H as u32,
            &[
                Plane {
                    data: y,
                    linesize: W,
                },
                Plane {
                    data: uv,
                    linesize: W,
                },
            ],
        )
        .unwrap();
        let mut encoded = Vec::new();
        jpeg::Encoder::new()
            .unwrap()
            .encode_parts(&frame, 90, &mut encoded, &mut |_| {})
            .unwrap();
        let mut output = OwnedFrame::new();
        jpeg::Decoder::new()
            .unwrap()
            .decode(&encoded, &mut output)
            .unwrap();
        let source = to_rgba(&frame).unwrap();
        let received = to_rgba(&output.as_frame_ref().unwrap()).unwrap();
        let error = difference(&source, &received, 1);
        for (name, image) in [
            ("source", &source),
            ("received", &received),
            ("difference", &error),
        ] {
            write_png(&path.with_extension(format!("{name}.png")), image).unwrap();
        }
        println!(
            "{} bytes, {:.6} dB RGB PSNR",
            encoded.len(),
            crate::scenario::psnr(&source, &received).0
        );
    }

    fn outcome(p95: f64, push_p95: f64, psnr: f64) -> Outcome {
        Outcome {
            latency_ms: Percentiles {
                p50: p95 / 2.0,
                p95,
                ..Percentiles::default()
            },
            push_ms: Percentiles {
                p95: push_p95,
                ..Percentiles::default()
            },
            psnr_db: vec![psnr],
            ..Outcome::default()
        }
    }

    fn baseline(o: &Outcome) -> Value {
        serde_json::json!({
            "scenarios": [{"scenario": {"name": "s"}, "outcome": serde_json::to_value(o).unwrap()}]
        })
    }

    fn verdict<'a>(deltas: &'a [Delta], metric: &str) -> &'a str {
        deltas.iter().find(|d| d.metric == metric).unwrap().verdict
    }

    #[test]
    fn a_real_slowdown_is_worse_but_jitter_on_tiny_values_is_not() {
        let base = baseline(&outcome(10.0, 0.05, 36.0));
        // Latency +50 % and 5 ms; push time doubles but by 0.05 ms only.
        let deltas = compare(&outcome(15.0, 0.10, 36.0), "s", &base);
        assert_eq!(verdict(&deltas, "latency p95 ms"), "worse");
        assert_eq!(verdict(&deltas, "push p95 ms"), "same");
    }

    #[test]
    fn quality_is_judged_in_decibels() {
        let base = baseline(&outcome(10.0, 0.1, 36.0));
        assert_eq!(
            verdict(
                &compare(&outcome(10.0, 0.1, 35.7), "s", &base),
                "min PSNR dB"
            ),
            "same"
        );
        assert_eq!(
            verdict(
                &compare(&outcome(10.0, 0.1, 35.0), "s", &base),
                "min PSNR dB"
            ),
            "worse"
        );
    }

    #[test]
    fn a_scenario_missing_from_the_baseline_has_no_deltas() {
        let base = baseline(&outcome(10.0, 0.1, 36.0));
        assert!(compare(&outcome(10.0, 0.1, 36.0), "other", &base).is_empty());
    }
}
