//! CI mode (DESIGN §5.3): `comte --ci <log>` after a build on a CI runner.
//!
//! It writes a Markdown job summary (the verdict, the problems, the build
//! and how much it grew since the last saved build), GitHub annotations for
//! the problems, and checks that can fail the step (errors, a crash, too much
//! growth). Everything it writes is redacted unless asked not to.
//!
//! [`run`] is pure: it gets the loaded log and the saved builds and returns
//! what to write. `cli::ci` does the files, environment and exit code.

use comte_core::{
    BuildComparison, BuildReport, FactKey, Redactor, Severity, VerdictKind, format_bytes,
    format_delta, parse_size,
};

use crate::build_history::{SavedBuild, project_name};
use crate::loader::Loaded;

/// How much a build may grow before the check fails.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GrowthLimit {
    Bytes(u64),
    /// Percent of the earlier build's size.
    Percent(f64),
}

impl GrowthLimit {
    /// `10MB`, `512 kb`, `2.5%`.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        if let Some(number) = text.strip_suffix('%') {
            let percent: f64 = number.trim().parse().ok()?;
            return (percent >= 0.0).then_some(Self::Percent(percent));
        }
        parse_size(text).map(Self::Bytes)
    }

    fn describe(self) -> String {
        match self {
            Self::Bytes(bytes) => format_bytes(bytes),
            Self::Percent(p) => format!("{p}%"),
        }
    }
}

/// When the log itself fails the check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FailOn {
    #[default]
    Never,
    /// Any error, exception or crash.
    Errors,
    /// Only a crash.
    Crash,
}

impl FailOn {
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "never" => Some(Self::Never),
            "errors" | "error" => Some(Self::Errors),
            "crash" | "crashes" => Some(Self::Crash),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CiOptions {
    pub max_growth: Option<GrowthLimit>,
    pub fail_on: FailOn,
    pub redact: bool,
    /// Write GitHub workflow commands (`::error …`) for the problems.
    pub annotations: bool,
    /// Problems listed in the summary and annotated, at most.
    pub max_problems: usize,
}

impl Default for CiOptions {
    fn default() -> Self {
        Self {
            max_growth: None,
            fail_on: FailOn::Never,
            redact: true,
            annotations: false,
            // GitHub shows at most 10 annotations of each level per step.
            max_problems: 10,
        }
    }
}

/// What CI mode writes.
#[derive(Debug, Clone, PartialEq)]
pub struct CiOutcome {
    /// The job summary.
    pub markdown: String,
    /// GitHub workflow commands, one per line.
    pub annotations: Vec<String>,
    /// Checks that failed, in words; the step fails when there are any.
    pub failures: Vec<String>,
    /// `name=value` lines for `$GITHUB_OUTPUT`.
    pub outputs: Vec<String>,
    /// The build that can be saved to the history (index into
    /// `doc.build_reports()`): the latest with sizes.
    pub build_to_save: Option<usize>,
    /// Values replaced, when redacting.
    pub redacted: Option<usize>,
}

fn verdict_icon(kind: VerdictKind) -> &'static str {
    match kind {
        VerdictKind::Crashed => "💥",
        VerdictKind::Stopped => "⏳",
        VerdictKind::Errors => "❌",
        VerdictKind::Warnings => "⚠️",
        VerdictKind::Clean => "✅",
    }
}

/// The saved build to compare `build` with: the newest one of the same
/// project saved before it (any saved build when the log names no project).
pub fn previous_saved<'a>(
    history: &'a [SavedBuild],
    build: &BuildReport,
    project: Option<&str>,
) -> Option<&'a SavedBuild> {
    let identity = build.identity();
    // History is newest first; skip this build and anything saved after it.
    let older = history
        .iter()
        .position(|s| s.build.identity() == identity)
        .map_or(0, |i| i + 1);
    history[older..]
        .iter()
        .find(|s| s.build.has_sizes() && (project.is_none() || s.project.as_deref() == project))
}

/// Escapes a value for a GitHub workflow command; `property` also escapes
/// the `:` and `,` that end a property.
fn escape(text: &str, property: bool) -> String {
    let mut out = text
        .replace('%', "%25")
        .replace('\r', "%0D")
        .replace('\n', "%0A");
    if property {
        out = out.replace(':', "%3A").replace(',', "%2C");
    }
    out
}

/// Escapes `|` so a value can sit in a Markdown table cell.
fn cell(text: &str) -> String {
    text.replace('|', "\\|").replace(['\r', '\n'], " ")
}

/// Pushes every heading of `markdown` one level down.
fn demote(markdown: &str) -> String {
    markdown
        .lines()
        .map(|line| {
            if line.starts_with('#') {
                format!("#{line}")
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn run(
    loaded: &Loaded,
    history: &[SavedBuild],
    options: &CiOptions,
    user_names: &[&str],
) -> CiOutcome {
    let doc = &loaded.doc;
    let verdict = &loaded.insights.verdict;
    let counts = doc.counts();
    let mut md = String::new();
    let mut failures = Vec::new();
    let mut outputs = vec![
        format!("verdict={}", format!("{:?}", verdict.kind).to_lowercase()),
        format!("errors={}", counts.errors()),
        format!("warnings={}", counts.warning),
    ];

    md.push_str(&format!(
        "## {} Comte: {}\n\n",
        verdict_icon(verdict.kind),
        verdict.headline
    ));
    for detail in &verdict.details {
        md.push_str(&format!("> {detail}\n"));
    }
    if !verdict.details.is_empty() {
        md.push('\n');
    }
    let project = project_name(doc);
    let mut about = vec![format!("`{}`", loaded.title), loaded.kind_label.clone()];
    if let Some(version) = doc.fact(&FactKey::EngineVersion) {
        about.push(version.to_owned());
    }
    if let Some(project) = &project {
        about.push(project.clone());
    }
    about.push(format!("{} lines", doc.line_count()));
    md.push_str(&format!("{}\n\n", about.join(" · ")));
    md.push_str(&format!(
        "| Crashes | Exceptions | Errors | Warnings |\n|---:|---:|---:|---:|\n| {} | {} | {} | {} |\n\n",
        counts.crash, counts.exception, counts.error, counts.warning
    ));

    // Problems: every distinct one, worst first.
    let problems = &loaded.insights.problems;
    let mut annotations = Vec::new();
    if !problems.is_empty() {
        md.push_str(
            "### Problems\n\n| | Count | Problem | Where | Line |\n|---|---:|---|---|---:|\n",
        );
        for problem in problems.iter().take(options.max_problems) {
            let entry = doc.entry(problem.entry);
            let line = entry.map_or(0, |e| e.line_range.start);
            md.push_str(&format!(
                "| {} | ×{} | {} | {} | {} |\n",
                problem.severity.label(),
                problem.count,
                cell(&problem.headline),
                problem
                    .location
                    .as_deref()
                    .map(|l| format!("`{}`", cell(l)))
                    .unwrap_or_default(),
                line
            ));
            if options.annotations {
                let level = if problem.severity.is_error_like() {
                    "error"
                } else {
                    "warning"
                };
                let mut properties = Vec::new();
                if let Some(source) = entry.and_then(|e| e.culprit()) {
                    properties.push(format!("file={}", escape(&source.path, true)));
                    if let Some(line) = source.line {
                        properties.push(format!("line={line}"));
                    }
                }
                let title = if problem.count > 1 {
                    format!(
                        "{} {} ×{}",
                        loaded.kind_label,
                        problem.severity.label(),
                        problem.count
                    )
                } else {
                    format!("{} {}", loaded.kind_label, problem.severity.label())
                };
                properties.push(format!("title={}", escape(&title, true)));
                annotations.push(format!(
                    "::{level} {}::{} (log line {line})",
                    properties.join(","),
                    escape(&problem.headline, false)
                ));
            }
        }
        if problems.len() > options.max_problems {
            md.push_str(&format!(
                "\n…and {} more.\n",
                problems.len() - options.max_problems
            ));
        }
        md.push('\n');
    }
    match options.fail_on {
        FailOn::Errors if counts.errors() > 0 => failures.push(match counts.errors() {
            1 => "The log has an error (exceptions and crashes count too)".to_owned(),
            n => format!("The log has {n} errors (exceptions and crashes count too)"),
        }),
        FailOn::Crash | FailOn::Errors if verdict.kind == VerdictKind::Crashed => {
            failures.push(format!("The log ends in a crash: {}", verdict.headline));
        }
        _ => {}
    }

    // The build: the latest, with the latest that has sizes for the numbers.
    let builds = doc.build_reports();
    let sized = builds.iter().rposition(BuildReport::has_sizes);
    if let Some(latest) = builds.last() {
        md.push_str("### Build\n\n");
        md.push_str(&format!("**{}**", latest.label()));
        if builds.len() > 1 {
            md.push_str(&format!(
                " (the latest of {} builds in this log)",
                builds.len()
            ));
        }
        md.push_str("\n\n");
        if !latest.has_sizes() {
            md.push_str(if latest.sizes_unavailable {
                "No sizes for this build: Unity lists them only after a clean build.\n\n"
            } else {
                "No size report for this build.\n\n"
            });
        }
        if let Some(index) = sized {
            let build = &builds[index];
            let mut sizes = Vec::new();
            if let Some(total) = build.total {
                sizes.push(format!("{} complete build", format_bytes(total)));
            }
            if let Some(user) = build.user_assets {
                sizes.push(format!("{} of your assets", format_bytes(user)));
            }
            sizes.push(format!("{} assets", build.assets.len()));
            if index + 1 != builds.len() {
                md.push_str(&format!("Sizes from {}: ", build.label()));
            }
            md.push_str(&format!("{}.\n\n", sizes.join(", ")));

            match previous_saved(history, build, project.as_deref()) {
                Some(before) => {
                    let comparison = BuildComparison::of(&before.build, build);
                    md.push_str(&demote(&comparison.to_markdown(
                        &before.label(),
                        &build.label(),
                        options.max_problems,
                    )));
                    md.push_str("\n\n");
                    if let Some((growth, _)) = comparison.growth() {
                        outputs.push(format!("growth-bytes={growth}"));
                        if let Some(limit) = options.max_growth {
                            let base = before.build.user_assets.or(before.build.total);
                            let over = match limit {
                                GrowthLimit::Bytes(max) => growth > max as i64,
                                GrowthLimit::Percent(max) => base.is_some_and(|b| {
                                    b > 0 && growth as f64 * 100.0 / b as f64 > max
                                }),
                            };
                            if over {
                                failures.push(format!(
                                    "The build grew by {}, over the limit of {}",
                                    format_delta(growth),
                                    limit.describe()
                                ));
                            }
                        }
                    }
                }
                None => md.push_str(
                    "No earlier build of this project in the history to compare with. \
                     Save one with `--save-build` (the GitHub Action does that on pushes \
                     to the default branch).\n\n",
                ),
            }
        }
    }

    if !failures.is_empty() {
        md.push_str("### Checks\n\n");
        for failure in &failures {
            md.push_str(&format!("- ❌ {failure}\n"));
            if options.annotations {
                annotations.push(format!("::error title=Comte::{}", escape(failure, false)));
            }
        }
        md.push('\n');
    }

    let mut redacted = None;
    if options.redact {
        let mut redactor = Redactor::for_lines(&loaded.raw, user_names);
        md = redactor.redact_value(&md);
        annotations = annotations
            .iter()
            .map(|a| redactor.redact_value(a))
            .collect();
        failures = failures.iter().map(|f| redactor.redact_value(f)).collect();
        redacted = Some(redactor.report().total);
    }
    md.push_str(&format!(
        "<sub>Comte Log Analyzer {} · {}</sub>\n",
        env!("CARGO_PKG_VERSION"),
        match redacted {
            Some(0) => "nothing to redact".to_owned(),
            Some(n) => format!("redacted ({n} values)"),
            None => "not redacted".to_owned(),
        }
    ));
    let worst = doc
        .entries()
        .iter()
        .map(|e| e.severity)
        .max()
        .unwrap_or(Severity::Info);
    outputs.push(format!("worst={}", worst.label().to_lowercase()));
    outputs.push(format!("failed={}", !failures.is_empty()));

    CiOutcome {
        markdown: md,
        annotations,
        failures,
        outputs,
        build_to_save: sized,
        redacted,
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::loader::load;

    fn fixture(name: &str) -> Loaded {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../comte-unity/tests/fixtures")
            .join(name);
        load(&path, name).unwrap()
    }

    /// A temp log from the build fixture, with `edit` applied.
    fn edited_build_log(name: &str, edit: impl Fn(String) -> String) -> (PathBuf, Loaded) {
        let text = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../comte-unity/tests/fixtures/editor_build.log"),
        )
        .unwrap()
        .replace("\r\n", "\n");
        let dir = std::env::temp_dir().join(format!("comte-ci-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("Editor.log");
        std::fs::write(&path, edit(text)).unwrap();
        let loaded = load(&path, "Editor.log").unwrap();
        (dir, loaded)
    }

    /// The fixture's clean build after a change: one texture grew by 28 MB
    /// and one 13 MB texture was added; your assets grew by 41 MB.
    fn grown(text: String) -> String {
        text.replace("Textures               575.0 mb", "Textures               616.0 mb")
            .replace("Total User Assets      590.2 mb", "Total User Assets      631.2 mb")
            .replace(
                " 20.0 mb\t 1.6% Assets/Game/Textures/item_0001.png",
                " 48.0 mb\t 3.8% Assets/Game/Textures/item_0001.png\n 13.0 mb\t 1.0% Assets/Game/Textures/item_0051.png",
            )
            .replace("11/24/2026 11:24:23 PM", "11/26/2026 10:02:11 AM")
    }

    #[test]
    fn limits_and_fail_on_parse() {
        assert_eq!(
            GrowthLimit::parse("10MB"),
            Some(GrowthLimit::Bytes(10 * 1024 * 1024))
        );
        assert_eq!(
            GrowthLimit::parse(" 512 kb "),
            Some(GrowthLimit::Bytes(512 * 1024))
        );
        assert_eq!(GrowthLimit::parse("2.5%"), Some(GrowthLimit::Percent(2.5)));
        assert_eq!(GrowthLimit::parse("lots"), None);
        assert_eq!(FailOn::parse("Errors"), Some(FailOn::Errors));
        assert_eq!(FailOn::parse("crash"), Some(FailOn::Crash));
        assert_eq!(FailOn::parse("sometimes"), None);
    }

    #[test]
    fn a_summary_with_problems_and_annotations() {
        let loaded = fixture("editor_session.log");
        let outcome = run(
            &loaded,
            &[],
            &CiOptions {
                annotations: true,
                ..CiOptions::default()
            },
            &[],
        );
        let md = &outcome.markdown;
        assert!(md.starts_with("## "), "{md}");
        assert!(md.contains("| Crashes | Exceptions | Errors | Warnings |"));
        assert!(md.contains("### Problems"), "{md}");
        assert!(md.contains("6000.3.11f1"));
        assert!(outcome.failures.is_empty(), "no checks asked for");
        assert!(!outcome.annotations.is_empty());
        for annotation in &outcome.annotations {
            assert!(
                annotation.starts_with("::error ") || annotation.starts_with("::warning "),
                "{annotation}"
            );
            assert!(!annotation.contains('\n'));
        }
        // A user script in the stack becomes the annotation's file and line.
        assert!(
            outcome
                .annotations
                .iter()
                .any(|a| a.contains("file=Assets/") && a.contains(",line=")),
            "{:#?}",
            outcome.annotations
        );
        assert!(outcome.outputs.contains(&"failed=false".to_owned()));
    }

    #[test]
    fn fail_on_errors_and_crash() {
        let loaded = fixture("editor_session.log");
        let errors = run(
            &loaded,
            &[],
            &CiOptions {
                fail_on: FailOn::Errors,
                annotations: true,
                ..CiOptions::default()
            },
            &[],
        );
        assert_eq!(errors.failures.len(), 1, "{:?}", errors.failures);
        assert!(errors.markdown.contains("### Checks"));
        assert!(
            errors
                .annotations
                .last()
                .unwrap()
                .starts_with("::error title=Comte::")
        );

        let crash = run(
            &loaded,
            &[],
            &CiOptions {
                fail_on: FailOn::Crash,
                ..CiOptions::default()
            },
            &[],
        );
        assert!(crash.failures.is_empty(), "the editor log didn't crash");
        let player = fixture("player_session.log");
        let crashed = run(
            &player,
            &[],
            &CiOptions {
                fail_on: FailOn::Crash,
                ..CiOptions::default()
            },
            &[],
        );
        assert_eq!(crashed.failures.len(), 1);
        assert!(crashed.markdown.starts_with("## 💥 Comte: Crashed"));
    }

    #[test]
    fn build_growth_against_the_history() {
        let (dir_a, before) = edited_build_log("before", |t| t);
        let history_dir = dir_a.join("builds");
        let now = chrono::Local::now();
        crate::build_history::save_build(&before, 1, &history_dir, "", &[], &now).unwrap();
        let history = crate::build_history::discover(&history_dir);
        assert_eq!(history.len(), 1);

        let (dir_b, after) = edited_build_log("after", grown);
        let outcome = run(&after, &history, &CiOptions::default(), &[]);
        let md = &outcome.markdown;
        assert!(md.contains("### Build"), "{md}");
        assert!(md.contains("### Your build grew by 41.0 MB"), "{md}");
        assert!(md.contains("`Assets/Game/Textures/item_0001.png`"));
        assert!(
            outcome
                .outputs
                .contains(&format!("growth-bytes={}", 41 * 1024 * 1024))
        );
        assert_eq!(outcome.build_to_save, Some(1));

        let limited = |limit: &str| {
            run(
                &after,
                &history,
                &CiOptions {
                    max_growth: GrowthLimit::parse(limit),
                    ..CiOptions::default()
                },
                &[],
            )
            .failures
        };
        assert_eq!(limited("50MB"), Vec::<String>::new());
        assert_eq!(
            limited("10MB"),
            ["The build grew by +41.0 MB, over the limit of 10.0 MB"]
        );
        assert_eq!(limited("10%").len(), 0, "41 MB of 590 MB is 6.9%");
        assert_eq!(limited("5%").len(), 1);

        // The same build again: compared with nothing but itself, so no
        // earlier build.
        let same = run(&before, &history, &CiOptions::default(), &[]);
        assert!(
            same.markdown.contains("No earlier build of this project"),
            "{}",
            same.markdown
        );
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    #[test]
    fn summaries_and_annotations_are_redacted() {
        // An earlier build in the history, then one whose largest asset now
        // sits under a user's folder: the comparison table names it.
        let (dir_a, before) = edited_build_log("redact-before", |t| t);
        let history_dir = dir_a.join("builds");
        crate::build_history::save_build(&before, 1, &history_dir, "", &[], &chrono::Local::now())
            .unwrap();
        let history = crate::build_history::discover(&history_dir);
        let (dir_b, after) = edited_build_log("redact-after", |t| {
            grown(t).replace(
                "Assets/Game/Textures/item_0051.png",
                "C:/Users/jdoe.smith/Art/item_0051.png",
            )
        });
        let options = CiOptions {
            annotations: true,
            fail_on: FailOn::Errors,
            ..CiOptions::default()
        };
        let outcome = run(&after, &history, &options, &[]);
        let all = format!(
            "{}\n{}\n{}",
            outcome.markdown,
            outcome.annotations.join("\n"),
            outcome.failures.join("\n")
        );
        assert!(!all.contains("jdoe"), "{all}");
        assert!(all.contains("`C:/Users/<user>/Art/item_0051.png`"), "{all}");
        assert!(outcome.redacted.unwrap() > 0, "{all}");
        assert!(outcome.markdown.contains("· redacted ("));

        let plain = run(
            &after,
            &history,
            &CiOptions {
                redact: false,
                ..options
            },
            &[],
        );
        assert!(
            plain
                .markdown
                .contains("C:/Users/jdoe.smith/Art/item_0051.png")
        );
        assert!(plain.markdown.contains("not redacted"));
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    #[test]
    fn workflow_command_values_are_escaped() {
        assert_eq!(escape("50% done\nnext", false), "50%25 done%0Anext");
        assert_eq!(escape("C:/a,b", true), "C%3A/a%2Cb");
        assert_eq!(cell("a|b\nc"), "a\\|b c");
        assert_eq!(demote("## A\n### B\ntext"), "### A\n#### B\ntext");
    }
}
