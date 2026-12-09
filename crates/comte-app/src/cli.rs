//! Command-line mode: `--list` and `--summary <file>`.

use std::path::Path;
use std::time::SystemTime;

use comte_core::{LogSource, SourceRole, format_duration};

use crate::engines::engines;
use crate::loader::load;

pub fn list_sources() {
    for engine in engines() {
        let sources = engine.locator().discover();
        println!("{} ({} logs)", engine.id(), sources.len());
        for source in &sources {
            print_source(source);
        }
    }
}

fn print_source(source: &LogSource) {
    let role = match source.role {
        SourceRole::Current => "",
        SourceRole::Previous => " (previous)",
        SourceRole::Other => " (other)",
    };
    let status = match (source.size, source.modified) {
        (Some(size), modified) => format!(
            "{:>9}  {}",
            human_size(size),
            modified.map(age).unwrap_or_default()
        ),
        (None, _) => "  missing".to_owned(),
    };
    println!(
        "  {:<7} {:<55} {status}",
        source.kind.label(),
        format!("{}{role}", source.title)
    );
}

pub fn human_size(bytes: u64) -> String {
    match bytes {
        b if b >= 1 << 20 => format!("{:.1} MB", b as f64 / (1 << 20) as f64),
        b if b >= 1 << 10 => format!("{:.0} KB", b as f64 / (1 << 10) as f64),
        b => format!("{b} B"),
    }
}

pub fn age(modified: SystemTime) -> String {
    let secs = SystemTime::now()
        .duration_since(modified)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    match secs {
        s if s < 60 => "just now".to_owned(),
        s if s < 3600 => format!("{} min ago", s / 60),
        s if s < 86_400 => format!("{} h ago", s / 3600),
        s => format!("{} days ago", s / 86_400),
    }
}

pub fn summarize(path: &Path) -> std::io::Result<()> {
    // Same loading as the app: detection, saved-session headers, plain text.
    let loaded = load(path, &path.display().to_string())?;
    let doc = &loaded.doc;
    let elapsed = loaded.elapsed;

    let counts = doc.counts();
    println!("file:     {}", path.display());
    println!("kind:     {}", loaded.kind_label);
    if let Some(session) = &loaded.session {
        println!("tags:     {}", session.tags.join(", "));
        if let Some(first) = session.note.lines().next() {
            println!("note:     {first}");
        }
    }
    println!(
        "parsed:   {} lines -> {} entries in {}",
        doc.line_count(),
        doc.entries().len(),
        format_duration(elapsed)
    );
    println!(
        "severity: {} errors, {} warnings, {} info",
        counts.errors(),
        counts.warning,
        counts.info
    );
    for fact in doc.facts() {
        println!("fact:     {}: {}", fact.key.label(), fact.value);
    }
    if !doc.build_reports().is_empty() {
        println!("builds:");
        for build in doc.build_reports() {
            let sizes = if build.has_sizes() {
                format!(
                    "{} complete, {} assets",
                    build
                        .total
                        .map_or_else(|| "?".to_owned(), comte_core::format_bytes),
                    build.assets.len()
                )
            } else if build.sizes_unavailable {
                "no sizes: incremental build".to_owned()
            } else {
                "no size report".to_owned()
            };
            println!("  L{}  {}  ({sizes})", build.line, build.label());
        }
    }
    println!("sections:");
    for section in doc.sections() {
        let duration = section
            .duration
            .map(|d| format!(" ({})", format_duration(d)))
            .unwrap_or_default();
        println!(
            "  {}{} L{}-{}{duration}  errors={} warnings={}",
            "  ".repeat(section.depth as usize),
            section.title,
            section.line_range.start,
            section.line_range.end - 1,
            section.counts.errors(),
            section.counts.warning
        );
    }
    println!("problems:");
    for entry in doc
        .entries()
        .iter()
        .filter(|e| e.severity.is_error_like() || e.severity == comte_core::Severity::Warning)
    {
        let culprit = entry
            .culprit()
            .map(|c| format!(" @ {}", c.short()))
            .unwrap_or_default();
        let message: String = entry.message.chars().take(100).collect();
        println!(
            "  L{:<6} {:<9} {message}{culprit}",
            entry.line_range.start,
            entry.severity.label()
        );
    }
    Ok(())
}

/// Prints what changed from log `a` to log `b`.
pub fn compare(a: &Path, b: &Path) -> std::io::Result<()> {
    let la = load(a, &a.display().to_string())?;
    let lb = load(b, &b.display().to_string())?;
    let c = comte_core::Comparison::of(&la.doc, &lb.doc);
    println!("A: {}", a.display());
    println!("B: {}", b.display());
    println!(
        "errors {} -> {}, warnings {} -> {}",
        c.counts_a.errors(),
        c.counts_b.errors(),
        c.counts_a.warning,
        c.counts_b.warning
    );
    let row = |d: &comte_core::ProblemDiff| {
        format!(
            "x{} -> x{}  {}{}",
            d.count_a,
            d.count_b,
            d.headline,
            d.location
                .as_ref()
                .map(|l| format!(" @ {l}"))
                .unwrap_or_default()
        )
    };
    for (title, list) in [
        ("new in B", &c.new),
        ("gone since A", &c.gone),
        ("in both", &c.common),
    ] {
        println!("{title} ({}):", list.len());
        for d in list {
            println!("  {}", row(d));
        }
    }
    println!("timings (average A -> B):");
    for t in &c.timings {
        let avg = |x: &Option<comte_core::TimingTotal>| {
            x.as_ref()
                .map_or("-".to_owned(), |t| format_duration(t.average()))
        };
        let flag = if t.is_regression() {
            "  SLOWER"
        } else if t.is_improvement() {
            "  faster"
        } else {
            ""
        };
        println!(
            "  {}: {} -> {}{}{flag}",
            t.kind.label(),
            avg(&t.a),
            avg(&t.b),
            t.change_percent()
                .map(|p| format!(" ({})", comte_core::compare::format_percent(p)))
                .unwrap_or_default()
        );
    }
    for f in &c.facts {
        println!(
            "changed {}: {} -> {}",
            f.key.label(),
            f.a.as_deref().unwrap_or("-"),
            f.b.as_deref().unwrap_or("-")
        );
    }
    Ok(())
}

/// The latest build that lists sizes, and its index.
fn latest_sized_build(loaded: &crate::loader::Loaded) -> Option<(usize, &comte_core::BuildReport)> {
    let builds = loaded.doc.build_reports();
    let index = builds
        .iter()
        .rposition(comte_core::BuildReport::has_sizes)?;
    Some((index, &builds[index]))
}

fn no_build(path: &Path) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!(
            "{} has no build with sizes (Unity lists them only after a clean build)",
            path.display()
        ),
    )
}

/// Where builds are saved: the app's history folder.
fn history_dir() -> std::path::PathBuf {
    let settings = crate::settings::Settings::load();
    crate::build_history::builds_dir(
        &settings
            .sessions_dir
            .unwrap_or_else(crate::save::default_dir),
    )
}

/// Saves the log's latest build with sizes to the build history.
pub fn save_build(path: &Path, note: &str, to: Option<std::path::PathBuf>) -> std::io::Result<()> {
    let loaded = load(path, &file_name(path))?;
    let (index, build) = latest_sized_build(&loaded).ok_or_else(|| no_build(path))?;
    let user = crate::save::current_user_name();
    let names: Vec<&str> = user.iter().map(String::as_str).collect();
    let dir = to.unwrap_or_else(history_dir);
    let saved = crate::build_history::save_build(
        &loaded,
        index,
        &dir,
        note,
        &names,
        &chrono::Local::now(),
    )?;
    println!("saved {} to {}", build.label(), saved.display());
    Ok(())
}

/// Prints what changed from build A to build B as Markdown. Without A, B is
/// compared with the newest saved build of the same project.
pub fn compare_builds(a: Option<&Path>, b: &Path, redact: bool) -> std::io::Result<()> {
    let lb = load(b, &file_name(b))?;
    let (_, build_b) = latest_sized_build(&lb).ok_or_else(|| no_build(b))?;
    let saved_a;
    let la;
    let (label_a, build_a, raw_a): (String, &comte_core::BuildReport, &[String]) = match a {
        Some(a) => {
            la = load(a, &file_name(a))?;
            let (_, build) = latest_sized_build(&la).ok_or_else(|| no_build(a))?;
            (
                format!("{} ({})", build.label(), file_name(a)),
                build,
                &la.raw,
            )
        }
        None => {
            let project = crate::build_history::project_name(&lb.doc);
            let identity = build_b.identity();
            let history = crate::build_history::discover(&history_dir());
            // Newest first: only builds saved before B, when B is saved.
            let older = history
                .iter()
                .position(|s| s.build.identity() == identity)
                .map_or(0, |i| i + 1);
            saved_a = history
                .into_iter()
                .skip(older)
                .find(|s| {
                    s.build.has_sizes()
                        && s.build.identity() != identity
                        && (project.is_none() || s.project == project)
                })
                .ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "no saved build of this project to compare with (save one with --save-build)",
                    )
                })?;
            (saved_a.label(), &saved_a.build, &[])
        }
    };
    let user = crate::save::current_user_name();
    let names: Vec<&str> = user.iter().map(String::as_str).collect();
    let text = crate::report_export::build_comparison_markdown(
        (&label_a, build_a, raw_a),
        (
            &format!("{} ({})", build_b.label(), file_name(b)),
            build_b,
            &lb.raw,
        ),
        &names,
        redact,
    );
    print!("{text}");
    Ok(())
}

/// What `comte --ci` was asked to do.
#[derive(Debug, Clone, Default)]
pub struct CiArgs {
    pub log: std::path::PathBuf,
    /// The build history folder; default: the app's.
    pub history: Option<std::path::PathBuf>,
    /// Save the log's build to the history after comparing.
    pub save_build: bool,
    /// Where to append the Markdown summary; default: `$GITHUB_STEP_SUMMARY`,
    /// else standard output.
    pub summary_file: Option<std::path::PathBuf>,
    pub options: crate::ci::CiOptions,
}

fn append(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    file.write_all(text.as_bytes())
}

/// CI mode. Returns whether every check passed.
pub fn ci(args: &CiArgs) -> std::io::Result<bool> {
    let loaded = load(&args.log, &file_name(&args.log))?;
    let dir = args.history.clone().unwrap_or_else(history_dir);
    let history = crate::build_history::discover(&dir);
    let user = crate::save::current_user_name();
    let names: Vec<&str> = user.iter().map(String::as_str).collect();
    let mut options = args.options.clone();
    options.annotations = std::env::var("GITHUB_ACTIONS").as_deref() == Ok("true");
    let outcome = crate::ci::run(&loaded, &history, &options, &names);

    let summary = args
        .summary_file
        .clone()
        .or_else(|| std::env::var_os("GITHUB_STEP_SUMMARY").map(Into::into));
    match &summary {
        Some(path) => {
            append(
                path,
                &format!(
                    "{}
",
                    outcome.markdown
                ),
            )?;
            println!(
                "comte: {} (summary written to {})",
                outcome
                    .markdown
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .trim_start_matches("## "),
                path.display()
            );
        }
        None => print!("{}", outcome.markdown),
    }
    for annotation in &outcome.annotations {
        println!("{annotation}");
    }
    if let Some(path) = std::env::var_os("GITHUB_OUTPUT") {
        append(Path::new(&path), &(outcome.outputs.join("\n") + "\n"))?;
    }
    if args.save_build {
        match outcome.build_to_save {
            Some(index) => {
                let build = &loaded.doc.build_reports()[index];
                if crate::build_history::find_saved(&history, build).is_some() {
                    println!("comte: this build is already in the history");
                } else {
                    let saved = crate::build_history::save_build(
                        &loaded,
                        index,
                        &dir,
                        "",
                        &names,
                        &chrono::Local::now(),
                    )?;
                    println!("comte: saved the build to {}", saved.display());
                }
            }
            None => println!("comte: no build with sizes to save (make a clean build)"),
        }
    }
    for failure in &outcome.failures {
        eprintln!("comte: check failed: {failure}");
    }
    Ok(outcome.failures.is_empty())
}

/// Prints a report of a log (redacted unless asked not to).
pub fn report(path: &Path, slack: bool, redact: bool) -> std::io::Result<()> {
    let loaded = load(path, &file_name(path))?;
    let options = crate::report_export::ReportOptions {
        style: if slack {
            comte_core::ReportStyle::Slack
        } else {
            comte_core::ReportStyle::Markdown
        },
        note: loaded
            .session
            .as_ref()
            .map(|s| s.note.clone())
            .unwrap_or_default(),
        tags: loaded
            .session
            .as_ref()
            .map(|s| s.tags.join(", "))
            .unwrap_or_default(),
        pins: loaded
            .session
            .as_ref()
            .map(|s| s.pins.clone())
            .unwrap_or_default(),
        redact,
        ..Default::default()
    };
    let user = crate::save::current_user_name();
    let names: Vec<&str> = user.iter().map(String::as_str).collect();
    let now = chrono::Local::now().format("%Y-%m-%d %H:%M").to_string();
    let built = crate::report_export::build_report(&loaded, None, &options, &now, &names);
    print!("{}", built.text);
    if let Some(redaction) = built.redaction {
        eprintln!("redacted: {}", redaction.describe());
    }
    Ok(())
}

fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}
