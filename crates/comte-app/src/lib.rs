//! Comte Log Analyzer: a human-friendly log analyzer for game engines.
//!
//! This library backs two programs:
//! - `comte-log-analyzer` (`src/main.rs`): the desktop app. On Windows it is a GUI
//!   program, so no console window opens next to it.
//! - `comte` (`src/bin/comte.rs`): the command line (`--list`, `--summary`,
//!   `--compare`, `--report`, `--save-build`, `--compare-builds`, `--ci`).

// Without the desktop app (`--no-default-features`), code only it uses is
// unused; that is expected, not dead.
#![cfg_attr(not(feature = "gui"), allow(dead_code))]

#[cfg(feature = "gui")]
mod app;
mod build_history;
#[cfg(feature = "gui")]
mod build_view;
mod ci;
mod cli;
#[cfg(feature = "gui")]
mod compare_view;
#[cfg(feature = "gui")]
mod devtools;
mod engines;
mod files;
mod history;
#[cfg(feature = "gui")]
mod icon;
mod ide;
#[cfg(feature = "gui")]
mod live;
mod loader;
#[cfg(feature = "gui")]
mod overview;
mod pack;
mod pins;
mod report_export;
mod save;
mod search;
mod settings;
#[cfg(feature = "gui")]
mod strip;
#[cfg(feature = "gui")]
mod theme;
mod view;
mod zip;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[cfg(feature = "gui")]
use eframe::egui;

const USAGE: &str = "Usage:
  comte --list                      list the logs found on this machine
  comte --summary <log file>        print a parse summary
  comte --compare <A> <B>           print what changed from log A to log B
  comte --report <log file> [--slack] [--no-redact]
                                    print a Markdown (or Slack) report
  comte --save-build <log file> [--note <text>] [--to <folder>]
                                    save the log's latest build with sizes to
                                    the build history (redacted)
  comte --compare-builds <A> <B> [--no-redact]
                                    print what changed from build A to build B
                                    (Editor logs or saved builds; the latest
                                    build with sizes of each) as Markdown
  comte --compare-builds <log file> --last-saved
                                    the same, against the newest saved build of
                                    the same project
  comte --ci <log file> [--history <folder>] [--save-build]
             [--max-growth <10MB|5%>] [--fail-on <errors|crash>]
             [--summary-file <file>] [--no-redact]
                                    after a CI build: a Markdown job summary
                                    (GitHub's step summary when run there),
                                    annotations, and checks that exit with 2
                                    when they fail

The desktop app is comte-log-analyzer [log file].";

/// Opens the desktop app, optionally with a log file.
#[cfg(feature = "gui")]
pub fn run_gui(open: Option<PathBuf>) -> ExitCode {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Comte Log Analyzer")
            .with_app_id("comte-log-analyzer")
            .with_icon(icon::window_icon())
            .with_inner_size([1440.0, 880.0])
            .with_min_inner_size([960.0, 540.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };
    let result = eframe::run_native(
        "Comte Log Analyzer",
        options,
        Box::new(move |cc| Ok(Box::new(app::ComteApp::new(cc, open)))),
    );
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

/// The `comte` command line. `args` excludes the program name.
pub fn run_cli(args: &[std::ffi::OsString]) -> ExitCode {
    let path = |i: usize| args.get(i).map(Path::new);
    let report_error = |result: std::io::Result<()>| match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    };
    match args.first().and_then(|a| a.to_str()) {
        Some("--list") => {
            cli::list_sources();
            ExitCode::SUCCESS
        }
        Some("--summary") => match path(1) {
            Some(file) => report_error(cli::summarize(file)),
            None => usage_error(),
        },
        Some("--compare") => match (path(1), path(2)) {
            (Some(a), Some(b)) => report_error(cli::compare(a, b)),
            _ => usage_error(),
        },
        Some("--report") => match path(1) {
            Some(file) => {
                let flag = |name: &str| args.iter().skip(2).any(|a| a == name);
                report_error(cli::report(file, flag("--slack"), !flag("--no-redact")))
            }
            None => usage_error(),
        },
        Some("--save-build") => match path(1) {
            Some(file) => {
                let value = |name: &str| {
                    args.iter()
                        .position(|a| a == name)
                        .and_then(|i| args.get(i + 1))
                        .map(|v| v.to_string_lossy().into_owned())
                };
                report_error(cli::save_build(
                    file,
                    &value("--note").unwrap_or_default(),
                    value("--to").map(PathBuf::from),
                ))
            }
            None => usage_error(),
        },
        Some("--compare-builds") => {
            let flag = |name: &str| args.iter().skip(2).any(|a| a == name);
            match (path(1), path(2)) {
                (Some(b), _) if flag("--last-saved") => {
                    report_error(cli::compare_builds(None, b, !flag("--no-redact")))
                }
                (Some(a), Some(b)) if !a.as_os_str().to_string_lossy().starts_with("--") => {
                    report_error(cli::compare_builds(Some(a), b, !flag("--no-redact")))
                }
                _ => usage_error(),
            }
        }
        Some("--ci") => match path(1) {
            Some(file) => {
                let value = |name: &str| {
                    args.iter()
                        .position(|a| a == name)
                        .and_then(|i| args.get(i + 1))
                        .map(|v| v.to_string_lossy().into_owned())
                };
                let flag = |name: &str| args.iter().skip(2).any(|a| a == name);
                let max_growth = match value("--max-growth") {
                    Some(text) => match ci::GrowthLimit::parse(&text) {
                        Some(limit) => Some(limit),
                        None => {
                            eprintln!(
                                "--max-growth: expected a size like 10MB or a percent like 5%, got {text}"
                            );
                            return ExitCode::FAILURE;
                        }
                    },
                    None => None,
                };
                let fail_on = match value("--fail-on") {
                    Some(text) => match ci::FailOn::parse(&text) {
                        Some(fail_on) => fail_on,
                        None => {
                            eprintln!("--fail-on: expected errors, crash or never, got {text}");
                            return ExitCode::FAILURE;
                        }
                    },
                    None => ci::FailOn::Never,
                };
                let ci_args = cli::CiArgs {
                    log: file.to_path_buf(),
                    history: value("--history").map(PathBuf::from),
                    save_build: flag("--save-build"),
                    summary_file: value("--summary-file").map(PathBuf::from),
                    options: ci::CiOptions {
                        max_growth,
                        fail_on,
                        redact: !flag("--no-redact"),
                        ..ci::CiOptions::default()
                    },
                };
                match cli::ci(&ci_args) {
                    Ok(true) => ExitCode::SUCCESS,
                    // A failed check is not a broken run: 2, not 1.
                    Ok(false) => ExitCode::from(2),
                    Err(err) => {
                        eprintln!("error: {err}");
                        ExitCode::FAILURE
                    }
                }
            }
            None => usage_error(),
        },
        Some("--version" | "-V") => {
            println!("comte {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some("--help" | "-h") | None => {
            println!("Comte Log Analyzer {}\n{USAGE}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("unknown option: {other}\n{USAGE}");
            ExitCode::FAILURE
        }
    }
}

fn usage_error() -> ExitCode {
    eprintln!("{USAGE}");
    ExitCode::FAILURE
}
