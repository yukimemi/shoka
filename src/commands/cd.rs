//! `shoka cd` — resolve a shelf entry to its on-disk path.
//!
//! Doesn't actually change the parent shell's cwd — a child process
//! can't. Instead, the chosen repo's clone path is emitted via one
//! of two channels:
//!
//! - **`$SHOKA_CD_OUT` (wrapper contract)** — when this env var is
//!   set, the path is written to the named file and nothing goes to
//!   stdout. The shell wrapper installed by `shoka init-shell`
//!   creates a temp file, points the env var at it, runs shoka, and
//!   reads the temp file back to do the `cd`. The picker UI draws on
//!   stderr's alternate screen (via `kiri-tui`), so it never
//!   touches the stdout the path might otherwise be captured from.
//! - **stdout (manual contract)** — when the env var is unset, the
//!   path is printed to stdout. Useful when invoking `shoka cd`
//!   directly to feed a script or copy a path.
//!
//! Matching:
//!
//! - Arg omitted → fuzzy select over the entire shelf (optionally
//!   filtered by `--tag`).
//! - Arg given → filter candidates whose slug contains the hint as a
//!   substring (case-insensitive). One match ⇒ use it. Multiple ⇒
//!   fuzzy pick among them. Zero ⇒ error out instead of silently
//!   falling back to the full shelf — surprising "I typed the wrong
//!   thing and ended up somewhere else" beats a clear "no match".
//!
//! Sanity: the resolved path is verified to exist on disk before
//! being emitted. A stale shelf entry (repo moved / deleted)
//! produces a clear shoka error rather than the shell's confusing
//! `cd: No such file or directory`.

use std::{
    fs::{self, File},
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, bail};
use owo_colors::OwoColorize;

use kiri_tui::{
    InputMode, Options, Search,
    kiri_core::{
        CandidateInput, MatcherMode, Preview, PreviewOptions, ProviderEvent, Session,
        SessionOptions, Snapshot,
    },
};
use tokio::sync::watch;
use unicode_width::UnicodeWidthChar;

use crate::cli::CdArgs;
use crate::commands::ShokaContext;
#[cfg(test)]
use crate::config::ShokaConfig;
use crate::config::{PickerConfig, PickerMode, ResolvedConfig};
use crate::state::{Repo, Shelf};

/// Env var the shell wrapper uses to receive the resolved path
/// out-of-band from stdout. See module docs.
pub const CD_OUT_ENV: &str = "SHOKA_CD_OUT";

pub async fn run(ctx: &ShokaContext, args: CdArgs) -> Result<()> {
    let resolved = ctx.resolved_config()?;
    let shelf = Shelf::load(&ctx.paths)?;

    if shelf.is_empty() {
        bail!(
            "shelf is empty — nothing to cd into. `shoka clone <url>` or \
             `shoka import <dir>` first"
        );
    }

    // Tag filter first, then hint filter — mirrors `shoka list`'s
    // order so the two commands stay predictable together.
    let tag_filtered = shelf.filter_by_tags(&args.tags);
    if tag_filtered.is_empty() {
        bail!(
            "no repos matched the tag filter ({} on the shelf total)",
            shelf.len()
        );
    }

    let preview = PickerPreview::Contents(resolved);
    let chosen = match args.repo.as_deref() {
        Some(hint) => choose_by_hint(&tag_filtered, hint, &resolved.ui.picker, preview).await?,
        None => fuzzy_pick(&tag_filtered, "cd to", &resolved.ui.picker, preview).await?,
    };

    let path = resolved.clone_path_for_one(chosen)?;
    if !path.is_dir() {
        bail!(
            "{} resolves to {}, but that path doesn't exist — \
             the repo was probably moved or deleted; \
             try `shoka prune` to clean up the shelf",
            chosen.slug(),
            path.display()
        );
    }

    emit_path(&path)?;
    Ok(())
}

/// Emit the resolved path. When [`CD_OUT_ENV`] is set, write to that
/// file (and nothing to stdout — the wrapper rendered the prompt UI
/// on stdout-redirected-to-stderr, and reads the path back from this
/// file). When unset, write to stdout for the direct-invocation case.
///
/// Public so `shoka tui` can reuse the exact same sidechannel
/// contract for its Enter-to-cd flow: the same shell wrapper that
/// services `shoka cd` also picks up the path that `shoka tui`
/// writes when the user picks a repo.
pub fn emit_path(path: &Path) -> Result<()> {
    let rendered = path.to_string_lossy();
    match std::env::var_os(CD_OUT_ENV) {
        Some(out) if !out.is_empty() => {
            // Write the sidechannel path FIRST, then announce the cwd —
            // ordering matters. The wrapper only runs its `cd` when this
            // write succeeds and `emit_path` returns `Ok`; if the write
            // fails we propagate the error and no chdir happens, so the
            // OSC 7 hint must not have fired yet (else the terminal would
            // believe it moved into a dir the shell never entered). The
            // manual / stdout branch below deliberately stays silent:
            // there a script is just capturing a path string and may
            // never chdir, so announcing a cwd would be a lie.
            std::fs::write(&out, rendered.as_bytes()).with_context(|| {
                format!(
                    "writing path to ${CD_OUT_ENV}={}",
                    Path::new(&out).display()
                )
            })?;
            emit_osc7_cwd(path);
            Ok(())
        }
        // Trailing newline only on the stdout path: command substitution
        // strips it, while the sidechannel reader doesn't expect one.
        _ => {
            println!("{rendered}");
            Ok(())
        }
    }
}

/// Announce `path` to the terminal as the new working directory via
/// an OSC 7 escape — `ESC ] 7 ; file://<host>/<path> ST`. Terminals
/// that understand it (WezTerm, iTerm2, Kitty, Windows Terminal,
/// VTE-based GNOME / Tilix, …) use the hint to open new tabs / splits
/// already `cd`'d into the same repo. Terminals that don't simply
/// ignore the unknown sequence, so this is harmless everywhere.
///
/// Best-effort and side-effect-only:
///
/// - Written to **stderr**, never stdout. In the manual `shoka cd`
///   contract stdout carries the resolved path for `$(…)` capture and
///   must stay byte-clean; stderr reaches the same TTY in every shell
///   wrapper flow.
/// - Skipped unless stderr is a real terminal, so the escape never
///   leaks into a pipe / file when the caller redirected output.
/// - The host is left empty (`file:///…`), which terminals read as
///   "local". Emitting the real hostname would buy only marginal SSH
///   disambiguation at the cost of a `gethostname` dependency; the
///   empty-authority form is the widely-supported minimal shape.
/// - Write / flush errors are swallowed: a failed cwd hint must never
///   take down the actual `cd`.
fn emit_osc7_cwd(path: &Path) {
    use std::io::{IsTerminal, Write};

    let mut stderr = std::io::stderr();
    if !stderr.is_terminal() {
        return;
    }
    let _ = write!(stderr, "{}", osc7_sequence(&file_url(path)));
    let _ = stderr.flush();
}

/// Wrap a `file://` URL in the OSC 7 control sequence. The terminator
/// is ST (`ESC \`), the spec-correct string terminator — preferred
/// over the BEL (`\x07`) shorthand some emitters use.
fn osc7_sequence(url: &str) -> String {
    format!("\x1b]7;{url}\x1b\\")
}

/// Build a `file://` URL for `path` suitable for an OSC 7 hint.
///
/// A normal absolute path has its authority (host) omitted, yielding
/// `file:///…`, which terminals read as the local machine. A Windows
/// UNC path (`\\server\share\…`) normalises to a `//server/share/…`
/// url-path whose leading `//` already *is* the authority, so it's
/// joined as `file:<path>` (→ `file://server/share/…`) rather than
/// the invalid four-slash `file:////server/…` a blind `file://`
/// prefix would produce.
fn file_url(path: &Path) -> String {
    let url_path = to_url_path(&path.to_string_lossy());
    if url_path.starts_with("//") {
        // UNC: the `//server/share` prefix is already authority + path.
        format!("file:{url_path}")
    } else {
        format!("file://{url_path}")
    }
}

/// Normalise a filesystem path string into the path component of a
/// `file://` URL: backslashes become forward slashes (so Windows
/// `C:\a` → `/C:/a`), a single leading slash is guaranteed (Unix
/// paths already have one; a Windows drive path gains one so the
/// authority/path split is well-formed), and the result is
/// percent-encoded.
fn to_url_path(raw: &str) -> String {
    let mut slashed = raw.replace('\\', "/");
    if !slashed.starts_with('/') {
        slashed.insert(0, '/');
    }
    percent_encode_path(&slashed)
}

/// Percent-encode a URL path. The path-structural `/` and the Windows
/// drive `:` are kept literal along with the RFC 3986 unreserved set
/// (`ALPHA DIGIT - . _ ~`); every other byte — spaces, and each byte
/// of a multibyte UTF-8 char — becomes `%XX`.
fn percent_encode_path(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/' | b':') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(hex_upper(b >> 4));
            out.push(hex_upper(b & 0x0f));
        }
    }
    out
}

/// Uppercase hex digit for a nibble (`0..=15`). Used by the
/// percent-encoder; uppercase matches the RFC 3986 recommendation.
fn hex_upper(nibble: u8) -> char {
    match nibble {
        0..=9 => (b'0' + nibble) as char,
        _ => (b'A' + (nibble - 10)) as char,
    }
}

pub(crate) enum PickerPreview<'a> {
    Contents(&'a ResolvedConfig),
    CheckoutPath,
}

/// Match `hint` against the candidate slugs (case-insensitive
/// substring). One hit ⇒ return it directly. Multiple ⇒ open a
/// fuzzy picker pre-seeded with the narrowed set. Zero ⇒ error out.
pub(crate) async fn choose_by_hint<'a>(
    candidates: &[&'a Repo],
    hint: &str,
    picker: &PickerConfig,
    preview: PickerPreview<'_>,
) -> Result<&'a Repo> {
    let hint_lc = hint.to_lowercase();
    let matches: Vec<&'a Repo> = candidates
        .iter()
        .copied()
        .filter(|r| r.slug().to_lowercase().contains(&hint_lc))
        .collect();

    match matches.len() {
        0 => bail!(
            "no repos on the shelf match `{hint}` — \
             try `shoka list` to see what's there"
        ),
        1 => Ok(matches[0]),
        _ => {
            fuzzy_pick(
                &matches,
                &format!("multiple matches for `{hint}`"),
                picker,
                preview,
            )
            .await
        }
    }
}

/// Fuzzy-select among `candidates` with [`kiri_tui`] (Migemo-capable
/// fuzzy search, Vim Normal/Insert modes, one buffered write per frame)
/// and return the chosen [`Repo`] reference directly.
///
/// Each row renders as `slug` plus, when the entry has a path
/// override (`shoka import` for repos cloned with a non-default
/// dir name, or multiple checkouts of the same remote), the path
/// with `$HOME` tilde-shortened. Path-less entries (laid out by
/// `shoka clone` against the configured layout) render slug only.
///
/// The picker draws on stderr's alternate screen, never stdout, so
/// `$(shoka cd)` keeps a byte-clean stdout. It fills the terminal; the
/// number of visible rows follows the window height.
pub(crate) async fn fuzzy_pick<'a>(
    candidates: &[&'a Repo],
    prompt: &str,
    picker: &PickerConfig,
    preview: PickerPreview<'_>,
) -> Result<&'a Repo> {
    if candidates.is_empty() {
        // Defensive: callers already filter to non-empty, but in case
        // a future caller forgets, surface the empty-case explicitly.
        bail!("nothing to pick — candidate list is empty");
    }

    let (items, session, options) = picker_inputs(candidates, prompt, picker, preview)?;
    let (session, input) = Session::start(session);
    let search = PickerSearch {
        session,
        matcher: picker.matcher,
    };
    tokio::spawn(async move {
        for item in items {
            if input.send(ProviderEvent::Candidate(item)).await.is_err() {
                break;
            }
        }
    });
    let outcome = tokio::task::spawn_blocking(move || kiri_tui::run(&search, None, options))
        .await
        .context("terminal picker task failed")?
        .context("repo selection failed")?;
    let Some(picked) = outcome.accepted.and_then(|mut v| v.pop()) else {
        bail!("repo selection cancelled");
    };
    let index = usize::from_le_bytes(
        picked
            .value
            .as_slice()
            .try_into()
            .context("picker returned an unknown candidate")?,
    );
    let chosen = candidates[index];
    let detail = chosen.path.as_deref().map(tilde_shorten);

    // The alt screen leaves nothing behind, so echo the choice — a
    // line in scrollback saying where we went.
    eprintln!(
        "{} {} {}{}",
        "✔".green(),
        prompt.dimmed(),
        chosen.slug().bold(),
        detail.map_or_else(String::new, |path| format!("  {path}"))
    );
    Ok(chosen)
}

struct PickerSearch {
    session: Session,
    matcher: MatcherMode,
}

impl Search for PickerSearch {
    fn subscribe(&self) -> watch::Receiver<Arc<Snapshot>> {
        let mut snapshots = self.session.subscribe();
        // Only the hybrid modes can show fallback hits before Migemo expansion.
        if !matches!(
            self.matcher,
            MatcherMode::FuzzyMigemo | MatcherMode::ExactMigemo
        ) {
            return snapshots;
        }
        let (visible, receiver) = watch::channel(picker_snapshot(&snapshots.borrow_and_update()));
        tokio::spawn(async move {
            while snapshots.changed().await.is_ok() {
                if visible
                    .send(picker_snapshot(&snapshots.borrow_and_update()))
                    .is_err()
                {
                    break;
                }
            }
        });
        receiver
    }

    fn set_query(&self, query: String) -> u64 {
        self.session.set_query(query)
    }
}

fn picker_snapshot(snapshot: &Arc<Snapshot>) -> Arc<Snapshot> {
    // The picker can accept any displayed row. Migemo expansion can remove a
    // provisional hit for a negated term, so hide such rows until matching ends.
    // Treat any `!` as potential negation rather than duplicating kiri's parser.
    if snapshot.matching && !snapshot.results.is_empty() && snapshot.query.contains('!') {
        Arc::new(Snapshot {
            revision: snapshot.revision,
            history_revision: snapshot.history_revision,
            query: snapshot.query.clone(),
            discovering: snapshot.discovering,
            matching: true,
            candidates: snapshot.candidates,
            matched: 0,
            results: Vec::new(),
            error: snapshot.error.clone(),
        })
    } else {
        Arc::clone(snapshot)
    }
}

enum PreviewTarget {
    Contents(Result<PathBuf>),
    CheckoutPath(String),
}

fn picker_inputs(
    candidates: &[&Repo],
    prompt: &str,
    picker: &PickerConfig,
    preview: PickerPreview<'_>,
) -> Result<(Vec<CandidateInput>, SessionOptions, Options)> {
    let theme = picker.theme()?;
    let mut targets = Vec::with_capacity(candidates.len());
    let mut engine = None;
    let items = candidates
        .iter()
        .enumerate()
        .map(|(i, repo)| {
            let slug = repo.slug();
            let path = repo.path.as_deref().map(tilde_shorten);
            let text = match &path {
                Some(path) => format!("{slug}  →  {path}"),
                None => slug,
            };
            targets.push(match preview {
                PickerPreview::Contents(config) => {
                    PreviewTarget::Contents(config.clone_path_for(repo, &mut engine))
                }
                PickerPreview::CheckoutPath => {
                    PreviewTarget::CheckoutPath(path.unwrap_or_else(|| text.clone()))
                }
            });
            CandidateInput::new(text, i.to_le_bytes().to_vec())
        })
        .collect();

    let session = SessionOptions {
        matcher: picker.matcher,
        case_sensitive: picker.case_sensitive,
        sort: picker.sort.clone(),
        empty_query_sort: picker.empty_query_sort.clone(),
        // Match ranges (the highlight) and progressive results are only
        // produced for a bounded session; the shelf is the bound.
        limit: Some(candidates.len().max(1)),
        ..Default::default()
    };
    let options = Options {
        prompt: Some(prompt.to_owned()),
        initial_mode: match picker.initial_mode {
            PickerMode::Insert => InputMode::Insert,
            PickerMode::Normal => InputMode::Normal,
        },
        theme,
        preview: Some(true),
        preview_provider: Some(Arc::new(move |value, options| {
            let index = usize::from_le_bytes(value.try_into().expect("candidate index"));
            match &targets[index] {
                PreviewTarget::Contents(Ok(path)) => contents_preview(path, &options),
                PreviewTarget::Contents(Err(_)) => preview_message("Cannot resolve checkout path"),
                PreviewTarget::CheckoutPath(path) => checkout_preview(path),
            }
        })),
        ..Default::default()
    };
    Ok((items, session, options))
}

fn contents_preview(path: &Path, options: &PreviewOptions) -> Preview {
    const README_NAMES: &[&str] = &[
        "README.md",
        "README.markdown",
        "README.rst",
        "README.adoc",
        "README.txt",
        "README",
    ];

    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return preview_message("Checkout not found");
        }
        Err(_) => return preview_message("Cannot read checkout"),
    };
    let mut readmes: Vec<_> = entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name();
            let rank = README_NAMES.iter().position(|candidate| {
                name.to_str()
                    .is_some_and(|n| n.eq_ignore_ascii_case(candidate))
            })?;
            entry
                .file_type()
                .ok()?
                .is_file()
                .then(|| (rank, entry.path()))
        })
        .collect();
    readmes.sort_unstable();

    let limit = options.before + options.after + 1;
    for (_, readme) in readmes {
        if let Some(preview) = readme_preview(&readme, limit) {
            return preview;
        }
    }
    tree_preview(path, limit)
}

fn readme_preview(path: &Path, limit: usize) -> Option<Preview> {
    const MAX_BYTES: usize = 64 * 1024;

    let mut bytes = Vec::new();
    File::open(path)
        .ok()?
        .take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    let clipped = bytes.len() > MAX_BYTES;
    bytes.truncate(MAX_BYTES);
    if bytes.contains(&0) {
        return None;
    }
    let text = String::from_utf8_lossy(&bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    if text.trim().is_empty() {
        return None;
    }
    let mut lines = text.lines();
    Some(Preview {
        start_line: 1,
        lines: lines.by_ref().take(limit).map(str::to_owned).collect(),
        truncated: clipped || lines.next().is_some(),
        ..Default::default()
    })
}

fn tree_preview(path: &Path, limit: usize) -> Preview {
    let mut entries = walkdir::WalkDir::new(path)
        .min_depth(1)
        .max_depth(2)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|entry| !matches!(entry.file_name().to_str(), Some(".git" | ".jj")))
        .filter_map(|entry| entry.ok())
        .peekable();
    if entries.peek().is_none() {
        return preview_message("No README or files");
    }

    let mut lines = vec!["No readable README".into()];
    lines.extend(entries.by_ref().take(limit - 1).map(|entry| {
        let indent = if entry.depth() == 1 { "" } else { "  " };
        let suffix = if entry.file_type().is_dir() { "/" } else { "" };
        format!("{indent}{}{suffix}", entry.file_name().to_string_lossy())
    }));
    Preview {
        start_line: 1,
        lines,
        truncated: entries.next().is_some(),
        ..Default::default()
    }
}

fn preview_message(message: &str) -> Preview {
    Preview {
        start_line: 1,
        lines: vec![message.to_owned()],
        ..Default::default()
    }
}

fn checkout_preview(path: &str) -> Preview {
    // kiri clips preview lines rather than wrapping them. Its smallest
    // visible pane is 30 columns, including borders and line numbers.
    // Wrap conservatively and focus the tail so distinct checkout names
    // are immediately visible; Shift-Up/Down exposes the rest.
    const WIDTH: usize = 20;
    let mut lines = Vec::new();
    let mut start = 0;
    let mut width = 0;
    for (i, ch) in path.char_indices() {
        let cells = if ch == '\t' {
            4
        } else {
            ch.width().unwrap_or(1)
        };
        if width + cells > WIDTH {
            lines.push(path[start..i].to_owned());
            start = i;
            width = 0;
        }
        width += cells;
    }
    lines.push(path[start..].to_owned());
    Preview {
        start_line: 1,
        focus: Some(lines.len() as u32),
        lines,
        ..Default::default()
    }
}

/// Render `p` with the user's home dir collapsed to `~`. Falls back
/// to the verbatim path string if home can't be resolved or if `p`
/// doesn't start under it — the worst case is "the path shows in
/// full", which is still readable, just longer.
///
/// The home-dir lookup is cached in a `OnceLock` because the picker
/// formatter calls this once per candidate per repaint, and
/// `BaseDirs::new()` does a system / env query under the hood. One
/// resolution per process is plenty — `$HOME` doesn't change at
/// runtime.
fn tilde_shorten(p: &Path) -> String {
    static HOME: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    let home =
        HOME.get_or_init(|| directories::BaseDirs::new().map(|b| b.home_dir().to_path_buf()));
    match home {
        Some(h) => match p.strip_prefix(h) {
            Ok(rest) => {
                let sep = std::path::MAIN_SEPARATOR;
                if rest.as_os_str().is_empty() {
                    "~".to_string()
                } else {
                    format!("~{sep}{}", rest.display())
                }
            }
            Err(_) => p.display().to_string(),
        },
        None => p.display().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{GlobalConfig, VcsDefault};
    use std::collections::BTreeMap;

    fn r(name: &str) -> Repo {
        Repo::new("github.com", "yukimemi", name)
    }

    fn r_owned(owner: &str, name: &str) -> Repo {
        Repo::new("github.com", owner, name)
    }

    #[tokio::test]
    async fn picker_reports_match_ranges_for_highlighting() {
        let repo = r("kiri");
        let (items, mut options, _) = picker_inputs(
            &[&repo],
            "cd to",
            &PickerConfig::default(),
            PickerPreview::CheckoutPath,
        )
        .unwrap();
        options.query = "kir".into();
        let (session, input) = Session::start(options);
        let mut snapshots = session.subscribe();
        for item in items {
            input.send(ProviderEvent::Candidate(item)).await.unwrap();
        }
        drop(input);
        let snapshot = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            snapshots.wait_for(|s| !s.discovering && !s.matching),
        )
        .await
        .unwrap()
        .unwrap();
        let hit = &snapshot.results[0];
        let (start, end) = hit.ranges[0];
        assert_eq!(&hit.candidate.text[start..end], "kir");
    }

    #[tokio::test]
    async fn picker_matches_and_excludes_romanized_checkout_path() {
        let mut japanese = r("project");
        japanese.path = Some("/checkouts/議事録".into());
        let other = r("other");
        for (query, expected) in [("giji", 0usize), ("!giji", 1usize)] {
            let picker = PickerConfig::default();
            let (items, mut options, _) = picker_inputs(
                &[&japanese, &other],
                "remove",
                &picker,
                PickerPreview::CheckoutPath,
            )
            .unwrap();
            options.query = query.into();
            let (session, input) = Session::start(options);
            let search = PickerSearch {
                session,
                matcher: picker.matcher,
            };
            let mut snapshots = search.subscribe();
            for item in items {
                input.send(ProviderEvent::Candidate(item)).await.unwrap();
            }
            drop(input);
            let snapshot = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                snapshots.wait_for(|s| !s.discovering && !s.matching),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(snapshot.results.len(), 1);
            assert_eq!(snapshot.results[0].candidate.value, expected.to_le_bytes());
        }
    }

    #[test]
    fn picker_hides_provisional_negation_hits() {
        use kiri_tui::kiri_core::{Candidate, MatchKind, SearchMatch};

        let mut snapshot = Arc::new(Snapshot {
            revision: 1,
            history_revision: 0,
            query: "!giji".into(),
            discovering: false,
            matching: true,
            candidates: 1,
            matched: 1,
            results: vec![SearchMatch {
                candidate: Arc::new(Candidate {
                    id: 0,
                    text: "project  →  /checkouts/議事録".into(),
                    value: 0usize.to_le_bytes().to_vec(),
                    size: None,
                    modified: None,
                    location: None,
                }),
                score: 0,
                kind: MatchKind::All,
                ranges: Vec::new(),
            }],
            error: None,
        });
        // A first-pass hit is enough for kiri's Enter handler, even if matching
        // is still in progress. Do not let the checkout reach that list.
        assert!(picker_snapshot(&snapshot).results.is_empty());

        // A positive query's first-pass highlight can be shown while Migemo runs.
        let positive = Arc::get_mut(&mut snapshot).unwrap();
        positive.query = "project".into();
        positive.results[0].kind = MatchKind::Fuzzy;
        positive.results[0].ranges = vec![(0, 7)];
        assert_eq!(picker_snapshot(&snapshot).results[0].ranges, [(0, 7)]);
    }

    #[test]
    fn preview_reveals_distinct_long_checkout_paths() {
        use unicode_width::UnicodeWidthStr;

        let prefix = format!("/checkouts/{}/", "共通".repeat(50));
        let mut first = r("project");
        first.path = Some(format!("{prefix}first").into());
        let mut second = r("project");
        second.path = Some(format!("{prefix}second").into());
        let (items, _, options) = picker_inputs(
            &[&first, &second],
            "remove",
            &PickerConfig::default(),
            PickerPreview::CheckoutPath,
        )
        .unwrap();
        let provider = options.preview_provider.unwrap();
        for (item, suffix) in items.iter().zip(["first", "second"]) {
            let preview = provider(&item.value, Default::default());
            assert_eq!(preview.lines.concat(), format!("{prefix}{suffix}"));
            assert!(preview.lines.iter().all(|line| line.width() <= 20));
            assert!(
                preview.lines[preview.lines.len() - 2..]
                    .concat()
                    .ends_with(suffix)
            );
            assert_eq!(preview.focus, Some(preview.lines.len() as u32));
        }
    }

    #[test]
    fn cd_preview_reads_the_selected_checkouts_readme() {
        let temp = tempfile::tempdir().unwrap();
        let resolved = resolved_with_layout("{{ root }}/{{ name }}", temp.path().to_str().unwrap());
        let first = r("layout");
        let second = r("imported").with_path(temp.path().join("override"));

        let layout = temp.path().join("layout");
        fs::create_dir(&layout).unwrap();
        fs::write(layout.join("README"), "not the preferred README").unwrap();
        fs::write(layout.join("Readme.Md"), "# Layout\r\n\r\n説明\r\n").unwrap();
        let imported = second.path.as_ref().unwrap();
        fs::create_dir(imported).unwrap();
        fs::write(imported.join("README.rst"), "Imported project\n").unwrap();

        let (items, _, options) = picker_inputs(
            &[&first, &second],
            "cd to",
            &resolved.ui.picker,
            PickerPreview::Contents(&resolved),
        )
        .unwrap();
        let provider = options.preview_provider.unwrap();
        assert_eq!(
            provider(&items[0].value, PreviewOptions::default()).lines,
            ["# Layout", "", "説明"]
        );
        assert_eq!(
            provider(&items[1].value, PreviewOptions::default()).lines,
            ["Imported project"]
        );
    }

    #[test]
    fn cd_preview_shows_a_shallow_tree_without_a_readable_readme() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("src").join("nested")).unwrap();
        fs::create_dir(root.join(".git")).unwrap();
        fs::write(root.join(".jj"), "").unwrap();
        fs::write(root.join("src").join("lib.rs"), "").unwrap();
        fs::write(root.join("src").join("nested").join("deeper.rs"), "").unwrap();
        let expected = ["No readable README", "src/", "  lib.rs", "  nested/"];

        let options = PreviewOptions::default();
        assert_eq!(contents_preview(root, &options).lines, expected);

        fs::write(root.join("README.md"), b"not\0text").unwrap();
        let preview = contents_preview(root, &options);
        assert_eq!(
            preview.lines,
            [
                "No readable README",
                "README.md",
                "src/",
                "  lib.rs",
                "  nested/"
            ]
        );
        let short = contents_preview(
            root,
            &PreviewOptions {
                before: 0,
                after: 2,
                ..options
            },
        );
        assert_eq!(short.lines, ["No readable README", "README.md", "src/"]);
        assert!(short.truncated);
    }

    #[test]
    fn cd_preview_distinguishes_empty_and_missing_checkouts() {
        let temp = tempfile::tempdir().unwrap();
        let options = PreviewOptions::default();
        assert_eq!(
            contents_preview(temp.path(), &options).lines,
            ["No README or files"]
        );
        assert_eq!(
            contents_preview(&temp.path().join("missing"), &options).lines,
            ["Checkout not found"]
        );
    }

    #[test]
    fn cd_preview_reports_truncated_readme_content() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("README.md"), "first\nsecond\nthird\n").unwrap();
        let preview = contents_preview(
            temp.path(),
            &PreviewOptions {
                before: 0,
                after: 1,
                ..Default::default()
            },
        );
        assert_eq!(preview.lines, ["first", "second"]);
        assert!(preview.truncated);
    }

    #[tokio::test]
    async fn hint_filters_to_substring_case_insensitive() {
        let a = r("shoka");
        let b = r("renri");
        let c = r("kanade");
        let candidates: Vec<&Repo> = vec![&a, &b, &c];

        // Unique substring match → returns the unique candidate.
        let picked = choose_by_hint(
            &candidates,
            "ren",
            &PickerConfig::default(),
            PickerPreview::CheckoutPath,
        )
        .await
        .unwrap();
        assert_eq!(picked.name, "renri");

        // Case-insensitive — uppercase hint still matches.
        let picked = choose_by_hint(
            &candidates,
            "RENRI",
            &PickerConfig::default(),
            PickerPreview::CheckoutPath,
        )
        .await
        .unwrap();
        assert_eq!(picked.name, "renri");
    }

    #[tokio::test]
    async fn hint_with_zero_matches_errors_cleanly() {
        let a = r("shoka");
        let candidates: Vec<&Repo> = vec![&a];
        let err = choose_by_hint(
            &candidates,
            "no-such-thing",
            &PickerConfig::default(),
            PickerPreview::CheckoutPath,
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("no repos on the shelf match"),
            "expected no-match error, got: {msg}"
        );
    }

    #[tokio::test]
    async fn hint_substring_matches_owner_or_host() {
        // The hint matches against the full slug, not just the name —
        // so a hint that matches by owner works too. Useful when the
        // user remembers "the rust-org one" but not the project name.
        let a = r_owned("rust-org", "alpha");
        let b = r_owned("other-org", "beta");
        let candidates: Vec<&Repo> = vec![&a, &b];
        let picked = choose_by_hint(
            &candidates,
            "rust-org",
            &PickerConfig::default(),
            PickerPreview::CheckoutPath,
        )
        .await
        .unwrap();
        assert_eq!(picked.name, "alpha");
    }

    fn resolved_with_layout(layout: &str, root: &str) -> crate::config::ResolvedConfig {
        ShokaConfig {
            global: GlobalConfig {
                root: Some(root.into()),
                layout: layout.into(),
                ..Default::default()
            },
            routes: vec![],
            profiles: BTreeMap::new(),
            pinned: vec![],
        }
        .resolve(None)
        .expect("resolve")
    }

    #[test]
    fn tilde_shorten_collapses_home_dir_prefix() {
        // We can't know the test runner's actual home dir, but we
        // can exercise the strip-prefix branch by passing the home
        // dir back in as the prefix. Two checks:
        // 1. A path with no home prefix renders verbatim (no panic).
        // 2. The home dir itself collapses to `~`.
        // 3. A nested path under home renders with `~/…` (or
        //    `~\…` on Windows — `MAIN_SEPARATOR` keeps the test
        //    platform-agnostic).
        let home = match directories::BaseDirs::new() {
            Some(b) => b.home_dir().to_path_buf(),
            None => return, // sandboxed CI without a home dir — skip silently.
        };
        let sep = std::path::MAIN_SEPARATOR;

        assert_eq!(tilde_shorten(&home), "~");

        let nested = home
            .join("src")
            .join("github.com")
            .join("yukimemi")
            .join("shoka");
        let rendered = tilde_shorten(&nested);
        assert!(
            rendered.starts_with(&format!("~{sep}src")),
            "expected `~{sep}src…`, got {rendered:?}"
        );

        // A path outside home falls back to verbatim — pick a path
        // that can't plausibly be a subpath of the test runner's home.
        let outside = std::path::PathBuf::from(if cfg!(windows) {
            r"C:\definitely\not\home"
        } else {
            "/definitely/not/home"
        });
        let rendered = tilde_shorten(&outside);
        assert!(
            !rendered.starts_with('~'),
            "outside-home path must not tilde-shorten, got {rendered:?}"
        );
    }

    #[test]
    fn percent_encode_keeps_path_structure_and_escapes_the_rest() {
        // `/`, `:` and the unreserved set survive verbatim so the URL
        // path stays readable; a space (the common offender) escapes.
        assert_eq!(
            percent_encode_path("/home/user/a-b._~/c"),
            "/home/user/a-b._~/c"
        );
        assert_eq!(
            percent_encode_path("/C:/Program Files"),
            "/C:/Program%20Files"
        );
        // Each byte of a multibyte UTF-8 char is percent-encoded — a
        // Japanese path must round-trip through a byte-wise encoder,
        // not a char-wise one. `雪` is E9 9B AA in UTF-8.
        assert_eq!(percent_encode_path("/雪"), "/%E9%9B%AA");
    }

    #[test]
    fn to_url_path_normalises_unix_and_windows_shapes() {
        // Unix path already absolute → untouched but for encoding.
        assert_eq!(to_url_path("/home/u/a b"), "/home/u/a%20b");
        // Windows path: backslashes → slashes, and a leading slash is
        // prepended so the drive letter lands in the path, not the
        // authority — `C:\Users\a b` → `/C:/Users/a%20b`.
        assert_eq!(to_url_path(r"C:\Users\a b"), "/C:/Users/a%20b");
    }

    #[test]
    fn file_url_and_osc7_sequence_have_the_expected_envelope() {
        // Forward-slash input keeps this assertion platform-agnostic
        // (no backslash branch), so it holds on the Linux CI runner
        // and a Windows dev box alike.
        let url = file_url(Path::new("/home/u/repo"));
        assert_eq!(url, "file:///home/u/repo");
        // OSC 7 envelope: `ESC ] 7 ; <url> ST`, ST = ESC `\`.
        let seq = osc7_sequence(&url);
        assert_eq!(seq, "\x1b]7;file:///home/u/repo\x1b\\");
        assert!(seq.starts_with("\x1b]7;"), "must open with OSC 7: {seq:?}");
        assert!(seq.ends_with("\x1b\\"), "must close with ST: {seq:?}");
    }

    #[test]
    fn file_url_keeps_windows_unc_paths_well_formed() {
        // A UNC path normalises to a `//server/share/…` url-path; the
        // leading `//` is the authority, so the join must NOT add its
        // own `//` (that yields the invalid `file:////server/…`). The
        // host segment carries the server name: `file://server/share`.
        assert_eq!(
            file_url(Path::new(r"\\server\share\repo")),
            "file://server/share/repo"
        );
        // A space in a UNC path still percent-encodes inside the path.
        assert_eq!(
            file_url(Path::new(r"\\nas\team share\repo")),
            "file://nas/team%20share/repo"
        );
    }

    #[test]
    fn clone_path_uses_layout_so_cd_lands_where_clone_left_it() {
        // Sanity: cd and clone share the same path-resolution machine.
        // If they ever drift apart, this test fails with a path
        // mismatch — easier to debug than a runtime cd-to-empty-dir.
        let r = r("shoka");
        let resolved = resolved_with_layout("{{ root }}/{{ name }}", "/data");
        let p = resolved.clone_path_for_one(&r).unwrap();
        let s = p.to_string_lossy().replace('\\', "/");
        assert!(
            s.ends_with("/data/shoka"),
            "cd path should follow the configured layout, got {s:?}"
        );
        // Touch the unused VcsDefault import so this stays a no-op
        // compile dependency rather than a dead import.
        let _ = VcsDefault::Auto;
    }
}
