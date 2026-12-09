//! Saving the current log as a session file with a note and tags
//! (DESIGN §6.1–6.2). Pure functions; the dialog lives in `app.rs`.

use std::fs;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use comte_core::{
    FactKey, Pin, RedactionReport, Redactor, SessionContent, SessionHeader, kind_token,
    parse_header, parse_tags, read_head, write_session,
};

use crate::loader::Loaded;
use crate::pins::pins_for_saved_lines;
use crate::view::Filter;

/// Which lines go into the saved file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ContentChoice {
    /// The whole log.
    #[default]
    Full,
    /// Only the lines of entries matching the current filter (duplicates
    /// included, even when collapsed in the list).
    Visible,
    /// One build (index into `doc.build_reports()`): its lines, plus the
    /// lines naming the engine version and the project, so the saved file
    /// reads back as the same build (DESIGN §5.2).
    Build(usize),
}

/// What the user typed and chose in the save dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveRequest {
    pub note: String,
    /// Comma-separated.
    pub tags: String,
    pub content: ContentChoice,
    pub redact: bool,
    /// Pins of the open log (by its line numbers), with notes.
    pub pins: Vec<Pin>,
}

impl Default for SaveRequest {
    fn default() -> Self {
        Self {
            note: String::new(),
            tags: String::new(),
            content: ContentChoice::Full,
            redact: true, // DESIGN §0: redact by default
            pins: Vec::new(),
        }
    }
}

/// A session ready to be written.
#[derive(Debug, Clone)]
pub struct Prepared {
    pub header: SessionHeader,
    pub lines: Vec<String>,
    pub report: Option<RedactionReport>,
}

/// The original lines of every entry the filter shows, in file order.
pub fn visible_lines<'a>(loaded: &'a Loaded, filter: &Filter) -> Vec<&'a str> {
    visible_line_numbers(loaded, filter)
        .into_iter()
        .filter_map(|n| loaded.raw.get(n - 1).map(String::as_str))
        .collect()
}

/// The (1-based) numbers of the lines [`visible_lines`] returns.
pub fn visible_line_numbers(loaded: &Loaded, filter: &Filter) -> Vec<usize> {
    let query = filter.query();
    let mut ranges: Vec<std::ops::Range<usize>> = loaded
        .doc
        .entries()
        .iter()
        .filter(|e| filter.matches(e, &query))
        .map(|e| e.line_range.clone())
        .collect();
    ranges.sort_by_key(|r| r.start);
    let mut numbers = Vec::new();
    let mut next = 1; // first line not yet taken
    for range in ranges {
        let start = range.start.max(next);
        let end = range.end.min(loaded.raw.len() + 1);
        if start < end {
            numbers.extend(start..end);
            next = end;
        }
    }
    numbers
}

/// The (1-based) numbers of the lines that make up build `index`: the
/// engine version and project lines, then the build itself.
pub fn build_line_numbers(loaded: &Loaded, index: usize) -> Vec<usize> {
    let Some(build) = loaded.doc.build_reports().get(index) else {
        return Vec::new();
    };
    let range = build.line_range();
    let mut numbers: Vec<usize> = loaded
        .doc
        .facts()
        .iter()
        .filter(|f| matches!(f.key, FactKey::EngineVersion | FactKey::ProjectPath))
        .map(|f| f.line)
        .filter(|&n| n < *range.start())
        .collect();
    numbers.sort_unstable();
    numbers.dedup();
    numbers.extend(range.filter(|&n| n <= loaded.raw.len()));
    numbers
}

/// "errors and warnings, noise hidden, search "save""-style description.
pub fn describe_filter(filter: &Filter) -> String {
    let severities: Vec<&str> = [
        (filter.show_errors, "errors"),
        (filter.show_warnings, "warnings"),
        (filter.show_info, "info"),
    ]
    .into_iter()
    .filter_map(|(on, name)| on.then_some(name))
    .collect();
    let mut parts = vec![match severities.as_slice() {
        [] => "nothing".to_owned(),
        [one] => (*one).to_owned(),
        [init @ .., last] => format!("{} and {last}", init.join(", ")),
    }];
    parts.push(
        if filter.show_noise {
            "with engine noise"
        } else {
            "noise hidden"
        }
        .to_owned(),
    );
    if !filter.hidden_categories.is_empty() {
        let mut hidden: Vec<String> = filter
            .hidden_categories
            .iter()
            .map(|c| c.label().to_lowercase())
            .collect();
        hidden.sort();
        parts.push(format!("hiding {}", hidden.join(", ")));
    }
    if filter.search_filters && !filter.search.trim().is_empty() {
        let mode = match (filter.search_regex, filter.search_case) {
            (true, true) => " (regex, case-sensitive)",
            (true, false) => " (regex)",
            (false, true) => " (case-sensitive)",
            (false, false) => "",
        };
        parts.push(format!("search \"{}\"{mode}", filter.search.trim()));
    }
    parts.join(", ")
}

/// Builds the header and the (optionally redacted) lines to save.
pub fn prepare(
    loaded: &Loaded,
    filter: &Filter,
    request: &SaveRequest,
    saved_at: String,
    user_names: &[&str],
) -> Prepared {
    let (selected, pins): (Vec<&str>, Vec<Pin>) = match request.content {
        ContentChoice::Full => (
            loaded.raw.iter().map(String::as_str).collect(),
            request.pins.clone(),
        ),
        ContentChoice::Visible | ContentChoice::Build(_) => {
            let numbers = match request.content {
                ContentChoice::Build(index) => build_line_numbers(loaded, index),
                _ => visible_line_numbers(loaded, filter),
            };
            (
                numbers
                    .iter()
                    .map(|&n| loaded.raw[n - 1].as_str())
                    .collect(),
                pins_for_saved_lines(&request.pins, &numbers),
            )
        }
    };
    // A reopened session keeps pointing at the log it was made from.
    let (source, source_path) = match &loaded.session {
        Some(s) => (s.source.clone(), s.source_path.clone()),
        None => (loaded.title.clone(), loaded.path.display().to_string()),
    };

    let mut header = SessionHeader {
        comte_version: env!("CARGO_PKG_VERSION").to_owned(),
        source,
        source_path,
        kind: loaded
            .kind
            .map(|(engine, kind)| kind_token(engine, kind))
            .unwrap_or_else(|| "plain".to_owned()),
        saved_at,
        engine_version: loaded.doc.fact(&FactKey::EngineVersion).map(str::to_owned),
        content: match (request.content, loaded.truncated) {
            // "Whole log" of a huge log is only the part that was read.
            (ContentChoice::Full, Some(cut)) => SessionContent::Filtered(format!(
                "last {} of a {} log",
                comte_core::format_bytes(cut.shown_bytes),
                comte_core::format_bytes(cut.total_bytes)
            )),
            (ContentChoice::Full, None) => SessionContent::Full,
            (ContentChoice::Visible, _) => SessionContent::Filtered(describe_filter(filter)),
            (ContentChoice::Build(index), _) => SessionContent::Filtered(format!(
                "build: {}",
                loaded
                    .doc
                    .build_reports()
                    .get(index)
                    .map(comte_core::BuildReport::label)
                    .unwrap_or_default()
            )),
        },
        redacted: None,
        tags: parse_tags(&request.tags),
        note: request.note.trim_end().to_owned(),
        pins,
    };

    if !request.redact {
        return Prepared {
            header,
            lines: selected.iter().map(|l| (*l).to_owned()).collect(),
            report: None,
        };
    }
    // One redactor for everything written: it learns names from the whole
    // log (not just the saved part) and from what was typed into the header,
    // so a user folder in a note is masked in the body too, and its report
    // counts every replacement.
    let mut redactor = header_aware_redactor(loaded, &header.texts(), user_names);
    let lines: Vec<String> = selected
        .iter()
        .map(|l| redactor.redact_line(l).into_owned())
        .collect();
    header.redact(&mut redactor);
    let report = redactor.report().clone();
    header.redacted = Some(report.total);
    Prepared {
        header,
        lines,
        report: Some(report),
    }
}

/// A redactor that learns names from the log's lines and from `extra`
/// values (header fields, a title, a note).
pub fn header_aware_redactor(loaded: &Loaded, extra: &[&str], user_names: &[&str]) -> Redactor {
    let learn: Vec<&str> = loaded
        .raw
        .iter()
        .map(String::as_str)
        .chain(extra.iter().copied())
        .collect();
    Redactor::for_lines(&learn, user_names)
}

/// The title to build a suggested file name from: redacted like the file's
/// content when `redact` is on, so `alice@example.com.log` doesn't come back
/// in the name of a session, report or support pack.
pub fn shareable_title(loaded: &Loaded, title: &str, user_names: &[&str], redact: bool) -> String {
    if !redact {
        return title.to_owned();
    }
    header_aware_redactor(loaded, &[title], user_names).redact_file_name(title)
}

pub fn write(path: &Path, prepared: &Prepared) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut out = BufWriter::new(fs::File::create(path)?);
    write_session(
        &mut out,
        &prepared.header,
        prepared.lines.iter().map(String::as_str),
    )?;
    out.flush()
}

/// `Documents\ComteLogAnalyzer\sessions` (follows OneDrive folder redirection).
pub fn default_dir() -> PathBuf {
    directories::UserDirs::new()
        .and_then(|dirs| dirs.document_dir().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("ComteLogAnalyzer")
        .join("sessions")
}

/// `2026-11-08_14-05_Flanne-MinutesTillDawn.log`
pub fn default_file_name(title: &str, now: &chrono::DateTime<chrono::Local>) -> String {
    let base = title
        .trim_end_matches(".log")
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect::<String>();
    let slug = base
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let slug = if slug.is_empty() {
        "log".to_owned()
    } else {
        slug
    };
    format!("{}_{slug}.log", now.format("%Y-%m-%d_%H-%M"))
}

/// The current Windows/Unix user, to redact even where no path reveals it.
pub fn current_user_name() -> Option<String> {
    std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .ok()
        .filter(|n| !n.trim().is_empty())
}

/// A saved session found in the sessions folder.
#[derive(Debug, Clone)]
pub struct SessionFile {
    pub path: PathBuf,
    pub title: String,
    pub modified: Option<SystemTime>,
    pub tags: Vec<String>,
    pub note: String,
}

/// Saved sessions in `dir`, newest first. Files that are not sessions are skipped.
pub fn discover_sessions(dir: &Path) -> Vec<SessionFile> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut sessions: Vec<SessionFile> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("log"))
        })
        .filter_map(|path| {
            let head = read_head(&path, 200).ok()?;
            let (header, _) = parse_header(&head)?;
            Some(SessionFile {
                title: path.file_name()?.to_string_lossy().into_owned(),
                modified: fs::metadata(&path).and_then(|m| m.modified()).ok(),
                tags: header.tags,
                note: header.note,
                path,
            })
        })
        .collect();
    sessions.sort_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| a.title.cmp(&b.title))
    });
    sessions
}

#[cfg(test)]
mod tests {
    use comte_core::{Category, Severity};

    use super::*;
    use crate::loader::load;

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../comte-unity/tests/fixtures")
            .join(name)
    }

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("comte-save-{}-{name}", std::process::id()))
    }

    /// Made-up sensitive values planted in the log and in everything typed
    /// into the header (issue #3). None of them may reach the saved file.
    const PLANTED: &[&str] = &[
        "alice@example.com",
        "bob.jones",
        "carol",
        "10.1.2.3",
        "abcdefghijklmnop1234",
        "hunter22",
        "secretword",
    ];

    /// A small log saved under a file name that is an email.
    fn log_named_after_an_email(body: &str) -> (PathBuf, Loaded) {
        // Tests run in parallel: each gets its own folder.
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = temp_path(&format!("issue3-{n}"));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("alice@example.com.log");
        fs::write(&path, body).unwrap();
        let loaded = load(&path, "alice@example.com.log").unwrap();
        (dir, loaded)
    }

    fn saved_text(prepared: &Prepared) -> String {
        let mut out = Vec::new();
        comte_core::write_session(
            &mut out,
            &prepared.header,
            prepared.lines.iter().map(String::as_str),
        )
        .unwrap();
        String::from_utf8(out).unwrap()
    }

    fn metadata_request() -> SaveRequest {
        SaveRequest {
            note: "Contact alice@example.com from 10.1.2.3\n\
                   my folder is C:/Users/carol/Game\n\
                   Bearer abcdefghijklmnop1234\n\
                   -password\nhunter22\nsecretword"
                .to_owned(),
            tags: "alice@example.com, 10.1.2.3, secretword, crash".to_owned(),
            content: ContentChoice::Full,
            redact: true,
            pins: vec![
                Pin {
                    line: 1,
                    note: "bob.jones sees this, mail alice@example.com".to_owned(),
                },
                Pin {
                    line: 2,
                    note: "carol too".to_owned(),
                },
            ],
        }
    }

    #[test]
    fn every_header_field_is_redacted() {
        let (dir, loaded) = log_named_after_an_email(
            "Loading C:/Users/bob.jones/Game/a.txt\ncarol opened the project\nall good\n",
        );
        let request = metadata_request();
        let prepared = prepare(
            &loaded,
            &Filter::default(),
            &request,
            "now".to_owned(),
            &["secretword"],
        );
        let text = saved_text(&prepared);
        // On failure, say which value and where, without printing the value
        // or the file: test output is a log too.
        for (i, value) in PLANTED.iter().enumerate() {
            let found = text.lines().position(|line| line.contains(value));
            assert_eq!(
                found.map(|n| n + 1),
                None,
                "planted value #{i} is still in the saved file (at that line)"
            );
        }
        let header = &prepared.header;
        assert_eq!(header.source, "<email>.log");
        assert!(
            header.source_path.ends_with("<email>.log"),
            "{}",
            header.source_path
        );
        assert_eq!(header.tags, ["<email>", "<ip>", "<user>", "crash"]);
        assert_eq!(
            header.note,
            "Contact <email> from <ip>\nmy folder is C:/Users/<user>/Game\n\
             Bearer <token>\n-password\n<redacted>\n<user>"
        );
        assert_eq!(header.pins[0].note, "<user> sees this, mail <email>");
        // "carol" was only in the note's path: learned there, masked in the
        // body and in a pin.
        assert_eq!(prepared.lines[1], "<user> opened the project");
        assert_eq!(header.pins[1].note, "<user> too");

        // The count covers what was typed into the header as well as the
        // log: at least 6 replacements in the note, 3 in the tags and 3 in
        // the pin notes, on top of a save without any of them.
        let report = prepared.report.as_ref().unwrap();
        assert_eq!(header.redacted, Some(report.total));
        let without_metadata = prepare(
            &loaded,
            &Filter::default(),
            &SaveRequest::default(),
            "now".to_owned(),
            &["secretword"],
        );
        let baseline = without_metadata.report.unwrap().total;
        assert!(
            report.total >= baseline + 12,
            "{} vs {baseline}",
            report.total
        );
        assert!(
            report.by_rule.contains_key("emails") && report.by_rule.contains_key("IP addresses")
        );
        assert!(text.contains(&format!("# redacted:      yes ({} values)", report.total)));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_text_in_the_content_description_is_redacted() {
        let (dir, loaded) = log_named_after_an_email("one line\n");
        let filter = Filter {
            search: "alice@example.com".to_owned(),
            search_filters: true,
            ..Filter::default()
        };
        let request = SaveRequest {
            content: ContentChoice::Visible,
            ..SaveRequest::default()
        };
        let prepared = prepare(&loaded, &filter, &request, "now".to_owned(), &[]);
        assert_eq!(
            prepared.header.content,
            SessionContent::Filtered(
                "errors, warnings and info, noise hidden, search \"<email>\"".to_owned()
            )
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_flag_in_one_field_never_masks_the_next() {
        // The body ends with a flag whose value would be on the next line.
        let (dir, loaded) = log_named_after_an_email("hello\nworld\n-accessToken\n");
        let request = SaveRequest {
            pins: vec![
                Pin {
                    line: 1,
                    note: "first pin, harmless".to_owned(),
                },
                Pin {
                    line: 2,
                    note: "-password".to_owned(),
                },
                Pin {
                    line: 3,
                    note: "after it".to_owned(),
                },
            ],
            tags: "-token, release".to_owned(),
            note: "the end".to_owned(),
            ..SaveRequest::default()
        };
        let prepared = prepare(&loaded, &Filter::default(), &request, "now".to_owned(), &[]);
        let notes: Vec<&str> = prepared
            .header
            .pins
            .iter()
            .map(|p| p.note.as_str())
            .collect();
        assert_eq!(notes, ["first pin, harmless", "-password", "after it"]);
        assert_eq!(prepared.header.tags, ["-token", "release"]);
        assert_eq!(prepared.header.note, "the end");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_redacted_session_reopens_with_its_structure_and_pins() {
        let (dir, loaded) = log_named_after_an_email(
            "Loading C:/Users/bob.jones/Game/a.txt\ncarol opened the project\nall good\n",
        );
        let prepared = prepare(
            &loaded,
            &Filter::default(),
            &metadata_request(),
            "now".to_owned(),
            &["secretword"],
        );
        let path = dir.join("saved.log");
        write(&path, &prepared).unwrap();
        let reopened = load(&path, "saved.log").unwrap();
        let session = reopened.session.as_ref().expect("still a session");
        assert_eq!(session, &prepared.header);
        assert_eq!(
            session.pins.iter().map(|p| p.line).collect::<Vec<_>>(),
            [1, 2]
        );
        assert_eq!(reopened.raw, prepared.lines);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn without_redaction_the_header_is_kept_as_typed() {
        let (dir, loaded) = log_named_after_an_email("Loading C:/Users/bob.jones/Game/a.txt\n");
        let request = SaveRequest {
            redact: false,
            ..metadata_request()
        };
        let prepared = prepare(
            &loaded,
            &Filter::default(),
            &request,
            "now".to_owned(),
            &["secretword"],
        );
        let header = &prepared.header;
        assert_eq!(header.source, "alice@example.com.log");
        assert!(header.source_path.contains("alice@example.com.log"));
        assert_eq!(header.note, request.note);
        assert_eq!(
            header.tags,
            ["alice@example.com", "10.1.2.3", "secretword", "crash"]
        );
        assert_eq!(header.pins, request.pins);
        assert_eq!(header.redacted, None);
        assert!(prepared.report.is_none());
        assert_eq!(prepared.lines, loaded.raw);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn suggested_file_names_are_redacted_too() {
        use chrono::TimeZone;
        let (dir, loaded) = log_named_after_an_email("one line\n");
        let now = chrono::Local
            .with_ymd_and_hms(2026, 12, 8, 9, 30, 0)
            .unwrap();
        let redacted = shareable_title(&loaded, &loaded.title, &[], true);
        assert_eq!(
            default_file_name(&redacted, &now),
            "2026-12-08_09-30_email.log"
        );
        assert_eq!(
            crate::report_export::report_file_name(&redacted, &now),
            "2026-12-08_09-30_email.md"
        );
        assert_eq!(
            crate::pack::pack_file_name(&redacted, &now),
            "2026-12-08_09-30_email_support.zip"
        );
        // Words from "Also redact" too.
        assert_eq!(
            shareable_title(&loaded, "secretword crash.log", &["secretword"], true),
            "<user> crash.log"
        );
        // Redaction off: the name is as before.
        let plain = shareable_title(&loaded, &loaded.title, &[], false);
        assert_eq!(
            default_file_name(&plain, &now),
            "2026-12-08_09-30_alice-example-com.log"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn round_trip_keeps_note_tags_and_parses_the_same() {
        let original = load(&fixture("editor_session.log"), "Editor.log").unwrap();
        let request = SaveRequest {
            note: "Play mode broke after the save system change.\nRepro: end turn twice."
                .to_owned(),
            tags: "save, play mode, , Save".to_owned(),
            content: ContentChoice::Full,
            redact: true,
            pins: vec![Pin {
                line: 75,
                note: "obsolete API; was this before the crash?".to_owned(),
            }],
        };
        let prepared = prepare(
            &original,
            &Filter::default(),
            &request,
            "2026-11-08T14:05:00+03:00".to_owned(),
            &[],
        );
        let path = temp_path("roundtrip.log");
        write(&path, &prepared).unwrap();

        let reopened = load(&path, "roundtrip.log").unwrap();
        let _ = fs::remove_file(&path);
        let session = reopened.session.as_ref().expect("read back as a session");
        assert_eq!(session.note, request.note);
        assert_eq!(session.tags, ["save", "play mode"]);
        assert_eq!(session.kind, "unity-editor");
        assert_eq!(session.source, "Editor.log");
        assert_eq!(session.engine_version.as_deref(), Some("6000.3.11f1"));
        assert!(reopened.kind_label.ends_with("saved session"));
        // The pin still points at the same entry in the saved file.
        assert_eq!(session.pins, request.pins);
        let pinned = reopened.doc.entry_starting_at(75).expect("pinned entry");
        assert!(pinned.message.contains("CS0618"));

        // Same structure as the original: redaction keeps the log parseable.
        assert_eq!(reopened.doc.entries().len(), original.doc.entries().len());
        assert_eq!(reopened.doc.sections().len(), original.doc.sections().len());
        assert_eq!(reopened.doc.counts(), original.doc.counts());
        assert_eq!(reopened.raw.len(), original.raw.len());
    }

    #[test]
    fn redaction_masks_the_fixture_user_and_token() {
        let loaded = load(&fixture("editor_session.log"), "Editor.log").unwrap();
        let prepared = prepare(
            &loaded,
            &Filter::default(),
            &SaveRequest::default(),
            String::new(),
            &[],
        );
        let text = prepared.lines.join("\n");
        assert!(!text.contains(r"Users\dev"), "user name in paths");
        assert!(text.contains(r"C:\Users\<user>\Projects\Sample Game"));
        let report = prepared.report.unwrap();
        assert!(report.total > 0);
        assert_eq!(prepared.header.redacted, Some(report.total));
        assert!(!prepared.header.source_path.contains("cosgu"));
    }

    #[test]
    fn unredacted_full_save_is_byte_identical_body() {
        let loaded = load(&fixture("player_session.log"), "Player.log").unwrap();
        let request = SaveRequest {
            redact: false,
            ..SaveRequest::default()
        };
        let prepared = prepare(&loaded, &Filter::default(), &request, String::new(), &[]);
        assert_eq!(prepared.lines, loaded.raw);
        assert_eq!(prepared.header.redacted, None);
        assert_eq!(prepared.header.content, SessionContent::Full);
    }

    #[test]
    fn visible_content_keeps_whole_entries_only() {
        let loaded = load(&fixture("player_session.log"), "Player.log").unwrap();
        let filter = Filter {
            show_info: false,
            ..Filter::default()
        };
        let lines = visible_lines(&loaded, &filter);
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("NullReferenceException"))
        );
        assert!(lines.iter().any(|l| l.starts_with("Crash!!!")));
        assert!(
            !lines.iter().any(|l| l.starts_with("UnloadTime")),
            "info entries left out"
        );

        // The saved part re-parses into the same problems, and pins move to
        // the saved file's line numbers (a pin on a left-out line is dropped).
        let crash = loaded
            .doc
            .entries()
            .iter()
            .find(|e| e.severity == Severity::Crash)
            .unwrap();
        let info = loaded
            .doc
            .entries()
            .iter()
            .find(|e| e.severity == Severity::Info)
            .unwrap();
        let request = SaveRequest {
            content: ContentChoice::Visible,
            redact: false,
            pins: vec![
                Pin {
                    line: info.line_range.start,
                    note: "not saved".to_owned(),
                },
                Pin {
                    line: crash.line_range.start,
                    note: "here".to_owned(),
                },
            ],
            ..SaveRequest::default()
        };
        let prepared = prepare(&loaded, &filter, &request, String::new(), &[]);
        assert_eq!(
            prepared.header.content,
            SessionContent::Filtered("errors and warnings, noise hidden".to_owned())
        );
        let path = temp_path("visible.log");
        write(&path, &prepared).unwrap();
        let reopened = load(&path, "visible.log").unwrap();
        let _ = fs::remove_file(&path);
        let original = loaded.doc.counts();
        let saved = reopened.doc.counts();
        assert_eq!(saved.errors(), original.errors());
        assert_eq!(saved.warning, original.warning);
        let pins = &reopened.session.as_ref().unwrap().pins;
        assert_eq!(pins.len(), 1);
        assert_eq!(pins[0].note, "here");
        let pinned = reopened.doc.entry_starting_at(pins[0].line).unwrap();
        assert_eq!(pinned.severity, Severity::Crash);
    }

    #[test]
    fn filter_descriptions() {
        let mut filter = Filter::default();
        assert_eq!(
            describe_filter(&filter),
            "errors, warnings and info, noise hidden"
        );
        filter.show_info = false;
        filter.show_noise = true;
        filter.search = " save ".to_owned();
        filter.hidden_categories.insert(Category::Compiler);
        assert_eq!(
            describe_filter(&filter),
            "errors and warnings, with engine noise, hiding compiler, search \"save\""
        );
        let _ = Severity::Info;
    }

    #[test]
    fn file_names_and_session_discovery() {
        use chrono::TimeZone;
        let now = chrono::Local
            .with_ymd_and_hms(2026, 11, 8, 14, 5, 0)
            .unwrap();
        assert_eq!(
            default_file_name("Flanne › MinutesTillDawn", &now),
            "2026-11-08_14-05_Flanne-MinutesTillDawn.log"
        );
        assert_eq!(
            default_file_name("Editor.log", &now),
            "2026-11-08_14-05_Editor.log"
        );
        assert_eq!(default_file_name("›››", &now), "2026-11-08_14-05_log.log");

        let dir = temp_path("sessions-dir");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let loaded = load(&fixture("player_session.log"), "Player.log").unwrap();
        let request = SaveRequest {
            note: "crash in scene 3".to_owned(),
            tags: "crash".to_owned(),
            ..SaveRequest::default()
        };
        write(
            &dir.join("a.log"),
            &prepare(&loaded, &Filter::default(), &request, String::new(), &[]),
        )
        .unwrap();
        fs::write(dir.join("plain.log"), "not a session\n").unwrap();
        let found = discover_sessions(&dir);
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].tags, ["crash"]);
        assert_eq!(found[0].note, "crash in scene 3");
    }

    /// Checks redaction on a real log, e.g.
    /// `COMTE_REAL_LOG=%LOCALAPPDATA%\Unity\Editor\Editor.log cargo test -p comte-app -- --ignored`.
    #[test]
    #[ignore = "needs COMTE_REAL_LOG pointing at a real log"]
    fn real_log_redaction_leaves_no_user_name() {
        let path = std::env::var("COMTE_REAL_LOG").expect("set COMTE_REAL_LOG");
        let loaded = load(Path::new(&path), "real").unwrap();
        let user = current_user_name().unwrap_or_default();
        let names: Vec<&str> = vec![user.as_str()];
        let prepared = prepare(
            &loaded,
            &Filter::default(),
            &SaveRequest::default(),
            String::new(),
            &names,
        );
        let leaks: Vec<&String> = prepared
            .lines
            .iter()
            .filter(|l| !user.is_empty() && l.to_lowercase().contains(&user.to_lowercase()))
            .collect();
        println!("{}", prepared.report.as_ref().unwrap().describe());
        assert!(leaks.is_empty(), "user name still present: {leaks:#?}");
    }
}
