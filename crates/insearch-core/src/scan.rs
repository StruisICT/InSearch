//! The streaming search engine.
//!
//! [`search`] walks the given roots with ripgrep's parallel walker and searches
//! each file *inside the walker's own thread pool* (one fused pool — no
//! second rayon pool per file). Matches stream out over a bounded channel as
//! [`SearchEvent`]s tagged with a `generation`.
//!
//! Cancellation is a generation counter: the caller bumps a shared `AtomicU64`
//! to start a new search; every stale worker notices the mismatch at the next
//! file (or the next result) and quits on its own, so a fast typist never has to
//! join the previous run.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crossbeam_channel::Sender;
use grep_matcher::Matcher as _;
use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use grep_searcher::{Searcher, SearcherBuilder, Sink, SinkMatch};
use ignore::{DirEntry, WalkBuilder, WalkState};

use crate::extract::{default_registry, Source};
use crate::model::{CaseMode, Granularity, Match, MatchMode, Query, SearchEvent};
use crate::split::{strip_eol, BlockSplitter, Unit, UnitSplitter};

/// Cap block text length (in characters) held per match for display.
const BLOCK_DISPLAY_CAP: usize = 2000;

/// Block mode reads whole files into memory (the line path streams via
/// grep-searcher instead). Skip files above this to bound memory on huge logs.
const MAX_BLOCK_FILE_BYTES: u64 = 256 * 1024 * 1024;

/// Options controlling the walk. Sensible defaults for a document/log searcher:
/// see everything (don't honour `.gitignore`, do descend hidden dirs).
#[derive(Clone, Debug)]
pub struct ScanOptions {
    pub respect_gitignore: bool,
    pub include_hidden: bool,
    pub follow_links: bool,
    /// Prune well-known Windows system folders that sit at a drive root
    /// (`C:\Windows`, `C:\Program Files`, …) — see [`is_system_dir`]. A root
    /// the user picked explicitly is never pruned.
    pub skip_system_dirs: bool,
    /// Restrict which files are searched (name / extension / size / age).
    pub filter: FileFilter,
    /// Keep only matches whose *in-content* timestamp falls in a range
    /// (`None` = no entry-time filtering). See [`TimeFilter`].
    pub time: Option<TimeFilter>,
}

impl Default for ScanOptions {
    fn default() -> Self {
        ScanOptions {
            respect_gitignore: false,
            include_hidden: true,
            follow_links: false,
            skip_system_dirs: false,
            filter: FileFilter::default(),
            time: None,
        }
    }
}

/// Filters matches by the timestamp parsed from their *content* (the log
/// line/block), not the file's modification time. Bounds are epoch **seconds**,
/// inclusive. A match with no parseable leading timestamp is dropped while a
/// filter is active. Set `mtime_prefilter` to also skip whole files whose
/// last-modified time predates `after` (their newest entry can't be in range) —
/// a cheap accelerator that assumes the file's mtime tracks its content.
#[derive(Clone, Debug, Default)]
pub struct TimeFilter {
    pub after: Option<i64>,
    pub before: Option<i64>,
    pub mtime_prefilter: bool,
}

/// Restricts which files a search visits. Empty fields impose no restriction, so
/// `FileFilter::default()` matches everything.
#[derive(Clone, Debug, Default)]
pub struct FileFilter {
    /// Match the file *name* against this pattern (glob by default, or a regex
    /// if `name_is_regex`). Empty = no name filter. Case-insensitive.
    pub name_pattern: String,
    pub name_is_regex: bool,
    /// Lowercase extensions to include (without the dot). Empty = all.
    pub include_exts: Vec<String>,
    /// Lowercase extensions to exclude (takes precedence over include).
    pub exclude_exts: Vec<String>,
    /// Inclusive size bounds, in bytes.
    pub min_size: Option<u64>,
    pub max_size: Option<u64>,
    /// Only files modified within this many days (None = any age). A relative
    /// window; combined with `modified_after` by taking the later bound.
    pub modified_within_days: Option<u64>,
    /// Absolute lower bound: only files modified at/after this instant.
    pub modified_after: Option<SystemTime>,
    /// Absolute upper bound: only files modified at/before this instant.
    pub modified_before: Option<SystemTime>,
}

/// Translate a shell-style glob (`*`, `?`) into an anchored, case-insensitive
/// regex source. All other characters are treated literally.
fn glob_to_regex(glob: &str) -> String {
    let mut re = String::from("(?i)^");
    for ch in glob.chars() {
        match ch {
            '*' => re.push_str(".*"),
            '?' => re.push('.'),
            c => re.push_str(&regex::escape(&c.to_string())),
        }
    }
    re.push('$');
    re
}

/// A [`FileFilter`] with its name pattern compiled and its age bound resolved to
/// an absolute time, ready to test candidate files.
pub(crate) struct CompiledFilter {
    name: Option<regex::Regex>,
    include_exts: Vec<String>,
    exclude_exts: Vec<String>,
    min_size: Option<u64>,
    max_size: Option<u64>,
    modified_after: Option<SystemTime>,
    modified_before: Option<SystemTime>,
}

impl CompiledFilter {
    pub(crate) fn new(f: &FileFilter, now: SystemTime) -> Self {
        let name = if f.name_pattern.is_empty() {
            None
        } else {
            let src = if f.name_is_regex {
                format!("(?i){}", f.name_pattern)
            } else {
                glob_to_regex(&f.name_pattern)
            };
            regex::Regex::new(&src).ok()
        };
        // The relative "within N days" window and the absolute lower bound are
        // both lower bounds on modification time; the effective floor is the
        // later (more restrictive) of the two.
        let days_after = f
            .modified_within_days
            .map(|d| now - Duration::from_secs(d.saturating_mul(86_400)));
        let modified_after = match (days_after, f.modified_after) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        CompiledFilter {
            name,
            include_exts: f.include_exts.clone(),
            exclude_exts: f.exclude_exts.clone(),
            min_size: f.min_size,
            max_size: f.max_size,
            modified_after,
            modified_before: f.modified_before,
        }
    }

    /// Whether any check is active — lets the walker skip work when unfiltered.
    pub(crate) fn is_active(&self) -> bool {
        self.name.is_some()
            || !self.include_exts.is_empty()
            || !self.exclude_exts.is_empty()
            || self.min_size.is_some()
            || self.max_size.is_some()
            || self.modified_after.is_some()
            || self.modified_before.is_some()
    }

    fn needs_metadata(&self) -> bool {
        self.min_size.is_some()
            || self.max_size.is_some()
            || self.modified_after.is_some()
            || self.modified_before.is_some()
    }

    /// Does this walked entry pass the filter? Uses the walk's cached metadata.
    pub(crate) fn accepts(&self, entry: &DirEntry) -> bool {
        self.accepts_inner(entry.path(), || entry.metadata().ok())
    }

    /// Path-based variant for watch mode, where there's no `DirEntry` — stats
    /// the file fresh only if a size/date bound needs it.
    pub(crate) fn accepts_path(&self, path: &Path) -> bool {
        self.accepts_inner(path, || std::fs::metadata(path).ok())
    }

    fn accepts_inner(&self, path: &Path, meta: impl FnOnce() -> Option<std::fs::Metadata>) -> bool {
        // Extension include/exclude (cheap, from the path).
        if !self.include_exts.is_empty() || !self.exclude_exts.is_empty() {
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase())
                .unwrap_or_default();
            if self.exclude_exts.contains(&ext) {
                return false;
            }
            if !self.include_exts.is_empty() && !self.include_exts.contains(&ext) {
                return false;
            }
        }

        // Name pattern.
        if let Some(re) = &self.name {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            if !re.is_match(name) {
                return false;
            }
        }

        // Size / age (needs a stat, so only when those bounds are set).
        if self.needs_metadata() {
            let md = match meta() {
                Some(m) => m,
                None => return false,
            };
            let size = md.len();
            if self.min_size.is_some_and(|min| size < min) {
                return false;
            }
            if self.max_size.is_some_and(|max| size > max) {
                return false;
            }
            if self.modified_after.is_some() || self.modified_before.is_some() {
                let m = match md.modified() {
                    Ok(m) => m,
                    Err(_) => return false,
                };
                if self.modified_after.is_some_and(|after| m < after) {
                    return false;
                }
                if self.modified_before.is_some_and(|before| m > before) {
                    return false;
                }
            }
        }

        true
    }
}

/// A compiled entry-time filter: parser + inclusive epoch-second bounds.
struct CompiledTime {
    parser: crate::timestamp::TimestampParser,
    after: Option<i64>,
    before: Option<i64>,
    mtime_prefilter: bool,
}

impl CompiledTime {
    /// `None` when the filter imposes no bound (so it stays inactive).
    fn new(f: &TimeFilter) -> Option<Self> {
        if f.after.is_none() && f.before.is_none() {
            return None;
        }
        Some(CompiledTime {
            parser: crate::timestamp::TimestampParser::default(),
            after: f.after,
            before: f.before,
            mtime_prefilter: f.mtime_prefilter,
        })
    }

    fn in_range(&self, ts: i64) -> bool {
        self.after.is_none_or(|a| ts >= a) && self.before.is_none_or(|b| ts <= b)
    }
}

/// A query compiled into concrete matchers: a unit matches when *every*
/// `required` matcher matches and *no* `excluded` matcher does. `primary` (a
/// superset — the first required matcher) is used to drive grep-searcher's line
/// scan and to locate the matched line within a block. An optional `time` filter
/// further restricts matches by their in-content timestamp.
pub(crate) struct CompiledQuery {
    required: Vec<RegexMatcher>,
    excluded: Vec<RegexMatcher>,
    primary: RegexMatcher,
    time: Option<CompiledTime>,
    /// Whether a line found by `primary` still needs the full-query recheck.
    /// False for the common single-term, no-exclusion query — grep-searcher
    /// matching `primary` already proves the whole query, so the line-mode fast
    /// path can skip re-running `unit_matches` on every hit.
    recheck: bool,
}

impl CompiledQuery {
    /// Attach the entry-time filter from scan options (if any). Used by both the
    /// live scan and watch mode so they filter matches identically.
    pub(crate) fn attach_time(&mut self, time: &Option<TimeFilter>) {
        self.time = time.as_ref().and_then(CompiledTime::new);
    }

    /// Does `bytes` satisfy all required matchers and no excluded matcher?
    pub(crate) fn unit_matches(&self, bytes: &[u8]) -> bool {
        self.required
            .iter()
            .all(|m| m.is_match(bytes).unwrap_or(false))
            && !self
                .excluded
                .iter()
                .any(|m| m.is_match(bytes).unwrap_or(false))
    }

    /// Whether `text`'s in-content timestamp passes the entry-time filter. Always
    /// `true` when no filter is set; a unit with no parseable timestamp is
    /// rejected while a filter is active.
    pub(crate) fn time_ok(&self, text: &str) -> bool {
        match &self.time {
            None => true,
            Some(t) => t
                .parser
                .parse_leading(text)
                .is_some_and(|ts| t.in_range(ts)),
        }
    }
}

/// Wrap a regex source in word boundaries when whole-word matching is on.
fn wrap_word(src: String, whole_word: bool) -> String {
    if whole_word {
        format!(r"\b(?:{src})\b")
    } else {
        src
    }
}

/// Regex source for a single literal term.
fn literal_term(term: &str, whole_word: bool) -> String {
    wrap_word(regex::escape(term), whole_word)
}

/// Build one matcher from an already-regex source, honouring the case policy.
fn build_one(src: &str, case: CaseMode) -> Result<RegexMatcher, String> {
    let mut b = RegexMatcherBuilder::new();
    match case {
        CaseMode::Smart => {
            b.case_smart(true);
        }
        CaseMode::Sensitive => {
            b.case_insensitive(false);
        }
        CaseMode::Insensitive => {
            b.case_insensitive(true);
        }
    }
    b.build(src).map_err(|e| e.to_string())
}

/// A compiled regex matching any of the query's *positive* terms, for UI match
/// highlighting. Returns `None` for an empty or invalid query.
pub fn highlight_regex(query: &Query) -> Option<regex::Regex> {
    let ww = query.whole_word;
    let mut alts: Vec<String> = Vec::new();
    match query.mode {
        MatchMode::Substring => alts.push(literal_term(&query.pattern, ww)),
        MatchMode::Regex => alts.push(wrap_word(query.pattern.clone(), ww)),
        MatchMode::AllWords | MatchMode::AnyWords => {
            for w in query.pattern.split_whitespace() {
                alts.push(literal_term(w, ww));
            }
        }
    }
    alts.retain(|s| !s.is_empty());
    if alts.is_empty() {
        return None;
    }
    let combined = alts.join("|");
    let insensitive = match query.case {
        CaseMode::Insensitive => true,
        CaseMode::Sensitive => false,
        CaseMode::Smart => !query.pattern.chars().any(|c| c.is_uppercase()),
    };
    let src = if insensitive {
        format!("(?i){combined}")
    } else {
        combined
    };
    regex::Regex::new(&src).ok()
}

/// Compile a [`Query`] into a [`CompiledQuery`].
pub(crate) fn build_compiled(query: &Query) -> Result<CompiledQuery, String> {
    let ww = query.whole_word;
    let mut required_src: Vec<String> = Vec::new();
    match query.mode {
        MatchMode::Substring => required_src.push(literal_term(&query.pattern, ww)),
        MatchMode::Regex => required_src.push(wrap_word(query.pattern.clone(), ww)),
        MatchMode::AllWords => {
            // Each word is a separate required matcher (order-independent AND).
            for w in query.pattern.split_whitespace() {
                required_src.push(literal_term(w, ww));
            }
        }
        MatchMode::AnyWords => {
            let alts: Vec<String> = query
                .pattern
                .split_whitespace()
                .map(|w| literal_term(w, ww))
                .collect();
            if !alts.is_empty() {
                required_src.push(alts.join("|"));
            }
        }
    }
    if required_src.is_empty() {
        return Err("empty query".into());
    }

    let required: Vec<RegexMatcher> = required_src
        .iter()
        .map(|s| build_one(s, query.case))
        .collect::<Result<_, _>>()?;
    let excluded: Vec<RegexMatcher> = query
        .exclude
        .split_whitespace()
        .map(|w| build_one(&literal_term(w, ww), query.case))
        .collect::<Result<_, _>>()?;
    let primary = required[0].clone();
    let recheck = required.len() > 1 || !excluded.is_empty();
    Ok(CompiledQuery {
        required,
        excluded,
        primary,
        time: None,
        recheck,
    })
}

/// Run a search to completion (blocking — call from a worker thread).
///
/// Streams [`SearchEvent::Match`] as hits are found and a final
/// [`SearchEvent::Done`] (or [`SearchEvent::Error`]). All events carry
/// `generation`; the consumer drops those that don't match the active search.
pub fn search(
    roots: &[PathBuf],
    query: &Query,
    generation: u64,
    current_gen: Arc<AtomicU64>,
    opts: ScanOptions,
    tx: Sender<SearchEvent>,
    scanned: Arc<AtomicUsize>,
) {
    let compiled = match build_compiled(query) {
        Ok(mut c) => {
            // Attach the entry-time filter (if any) from the scan options.
            c.attach_time(&opts.time);
            Arc::new(c)
        }
        Err(e) => {
            let _ = tx.send(SearchEvent::Error(generation, e));
            return;
        }
    };

    if roots.is_empty() {
        let _ = tx.send(SearchEvent::Done(generation));
        return;
    }

    let mut builder = WalkBuilder::new(&roots[0]);
    for r in &roots[1..] {
        builder.add(r);
    }
    builder
        .hidden(!opts.include_hidden)
        .git_ignore(opts.respect_gitignore)
        .git_global(opts.respect_gitignore)
        .git_exclude(opts.respect_gitignore)
        .ignore(opts.respect_gitignore)
        .parents(opts.respect_gitignore)
        .follow_links(opts.follow_links);
    if opts.skip_system_dirs {
        // Depth 0 is a root the user chose on purpose — never prune that.
        builder.filter_entry(|e| {
            e.depth() == 0 || !e.file_type().is_some_and(|t| t.is_dir()) || !is_system_dir(e.path())
        });
    }

    // Block mode uses our own splitter + matcher; line mode uses grep-searcher.
    let block_splitter = if query.granularity == Granularity::Block {
        Some(Arc::new(BlockSplitter::default()))
    } else {
        None
    };
    // Extractor registry: plain-text files search in place; binary formats
    // (pdf/xls/docx, when their features are enabled) decode to text first.
    let registry = Arc::new(default_registry());
    // File filter (name / extension / size / age), compiled once per search.
    let now = SystemTime::now();
    let filter = Arc::new(CompiledFilter::new(&opts.filter, now));
    let filter_active = filter.is_active();

    let walker = builder.build_parallel();
    walker.run(|| {
        let compiled = compiled.clone();
        let tx = tx.clone();
        let current_gen = current_gen.clone();
        let block_splitter = block_splitter.clone();
        let registry = registry.clone();
        let filter = filter.clone();
        let scanned = scanned.clone();
        // One reusable line searcher per worker thread (line mode) — avoids
        // rebuilding grep-searcher's buffers for every file in the walk.
        let mut searcher: Searcher = SearcherBuilder::new().line_number(true).build();
        Box::new(move |result| {
            // Cancelled? A newer search has started.
            if current_gen.load(Ordering::Relaxed) != generation {
                return WalkState::Quit;
            }
            let entry = match result {
                Ok(e) => e,
                Err(_) => return WalkState::Continue,
            };
            if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                return WalkState::Continue;
            }
            scanned.fetch_add(1, Ordering::Relaxed);
            if filter_active && !filter.accepts(&entry) {
                return WalkState::Continue;
            }
            // Entry-time accelerator: if enabled, a file whose last-modified time
            // predates the window's lower bound can't hold an in-range entry
            // (its newest line ≈ its mtime), so skip it without reading.
            if let Some(ct) = &compiled.time {
                if ct.mtime_prefilter {
                    if let Some(after) = ct.after {
                        let too_old = entry
                            .metadata()
                            .ok()
                            .and_then(|md| md.modified().ok())
                            .and_then(|mt| mt.duration_since(UNIX_EPOCH).ok())
                            .is_some_and(|d| (d.as_secs() as i64) < after);
                        if too_old {
                            return WalkState::Continue;
                        }
                    }
                }
            }
            let path = entry.path().to_path_buf();
            match registry.resolve(&path).extract(&path) {
                // Plain text / logs: search the file in place.
                Ok(Some(Source::Raw)) => match &block_splitter {
                    Some(bs) => {
                        search_file_blocks(&compiled, &path, bs, generation, &current_gen, &tx)
                    }
                    None => search_file_lines(
                        &mut searcher,
                        &compiled,
                        &path,
                        generation,
                        &current_gen,
                        &tx,
                    ),
                },
                // Decoded binary format: search the materialized text.
                Ok(Some(Source::Materialized(text))) => {
                    let cancelled = match &block_splitter {
                        Some(bs) => search_text_blocks(
                            &compiled,
                            &path,
                            bs,
                            &text,
                            generation,
                            &current_gen,
                            &tx,
                        ),
                        None => search_text_lines(
                            &compiled,
                            &path,
                            &text,
                            generation,
                            &current_gen,
                            &tx,
                        ),
                    };
                    if cancelled {
                        WalkState::Quit
                    } else {
                        WalkState::Continue
                    }
                }
                // Skip (unsupported / extraction failed).
                _ => WalkState::Continue,
            }
        })
    });

    let _ = tx.send(SearchEvent::Done(generation));
}

/// Search a single file's raw bytes with grep-searcher (line mode fast path).
/// grep-searcher scans for the `primary` matcher; the sink then verifies the
/// full compiled query (all required, no excluded) on each candidate line.
fn search_file_lines(
    searcher: &mut Searcher,
    compiled: &CompiledQuery,
    path: &Path,
    generation: u64,
    current_gen: &Arc<AtomicU64>,
    tx: &Sender<SearchEvent>,
) -> WalkState {
    let sink = MatchSink {
        compiled,
        path: Arc::from(path),
        generation,
        current_gen,
        tx,
        stop: false,
    };
    let _ = searcher.search_path(&compiled.primary, path, sink);
    if current_gen.load(Ordering::Relaxed) != generation {
        WalkState::Quit
    } else {
        WalkState::Continue
    }
}

/// Search a single file in block mode: read it, split into timestamp blocks,
/// and emit one match per block that contains a matching line. Reused by the
/// watch module for block-mode re-scans.
pub(crate) fn search_file_blocks(
    compiled: &CompiledQuery,
    path: &Path,
    splitter: &BlockSplitter,
    generation: u64,
    current_gen: &Arc<AtomicU64>,
    tx: &Sender<SearchEvent>,
) -> WalkState {
    // Bound memory: skip files too large to read whole into RAM in block mode.
    if std::fs::metadata(path)
        .map(|m| m.len() > MAX_BLOCK_FILE_BYTES)
        .unwrap_or(false)
    {
        return WalkState::Continue;
    }
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(_) => return WalkState::Continue,
    };
    // Cheap binary guard: a NUL byte in the head means "not text".
    if bytes.iter().take(8192).any(|&b| b == 0) {
        return WalkState::Continue;
    }
    let text = String::from_utf8_lossy(&bytes);
    if search_text_blocks(compiled, path, splitter, &text, generation, current_gen, tx) {
        WalkState::Quit
    } else {
        WalkState::Continue
    }
}

/// Split in-memory `text` into blocks and emit one match per block containing a
/// match. Returns `true` if cancelled mid-way. Shared by on-disk block search
/// and by extractor-materialized text (pdf/xls/docx).
pub(crate) fn search_text_blocks(
    compiled: &CompiledQuery,
    path: &Path,
    splitter: &BlockSplitter,
    text: &str,
    generation: u64,
    current_gen: &Arc<AtomicU64>,
    tx: &Sender<SearchEvent>,
) -> bool {
    // Allocate the path once; every block match in this file shares it.
    let path: Arc<Path> = Arc::from(path);
    let mut cancelled = false;
    splitter.split(text, &mut |unit| {
        if current_gen.load(Ordering::Relaxed) != generation {
            cancelled = true;
            return false;
        }
        // A block matches when the whole block satisfies the query (all required
        // terms present somewhere in it, no excluded term) and its leading
        // timestamp passes the entry-time filter; the reported line is the first
        // one containing the primary term.
        if compiled.unit_matches(unit.text.as_bytes()) && compiled.time_ok(unit.text) {
            let matched_line =
                first_matching_line(&compiled.primary, &unit).unwrap_or(unit.line_start);
            // Char-safe cap so we never split a multi-byte codepoint.
            let mut display: String = unit.text.chars().take(BLOCK_DISPLAY_CAP).collect();
            if display.len() < unit.text.len() {
                display.push('…');
            }
            let m = Match {
                path: path.clone(),
                line_start: unit.line_start,
                line_end: unit.line_end,
                byte_offset: unit.byte_offset,
                text: display,
                matched_line,
            };
            if tx.send(SearchEvent::Match(generation, m)).is_err() {
                cancelled = true;
                return false;
            }
        }
        true
    });
    cancelled
}

/// Line-search in-memory `text` (extractor-materialized formats). Returns `true`
/// if cancelled. The on-disk line path uses grep-searcher instead (see
/// [`search_file_lines`]).
pub(crate) fn search_text_lines(
    compiled: &CompiledQuery,
    path: &Path,
    text: &str,
    generation: u64,
    current_gen: &Arc<AtomicU64>,
    tx: &Sender<SearchEvent>,
) -> bool {
    // Allocate the path once; every line match in this file shares it.
    let path: Arc<Path> = Arc::from(path);
    let mut byte_offset: u64 = 0;
    for (idx, line) in text.split_inclusive('\n').enumerate() {
        if current_gen.load(Ordering::Relaxed) != generation {
            return true;
        }
        let content = strip_eol(line);
        if compiled.unit_matches(content.as_bytes()) && compiled.time_ok(content) {
            let ln = idx as u64 + 1;
            let m = Match {
                path: path.clone(),
                line_start: ln,
                line_end: ln,
                byte_offset,
                text: content.to_string(),
                matched_line: ln,
            };
            if tx.send(SearchEvent::Match(generation, m)).is_err() {
                return true;
            }
        }
        byte_offset += line.len() as u64;
    }
    false
}

/// The first line within a block (by absolute line number) that matches. The
/// block text is already free of its trailing terminator, so `split('\n')` won't
/// yield a dangling empty segment; `strip_eol` handles any interior `\r`.
fn first_matching_line(matcher: &RegexMatcher, unit: &Unit<'_>) -> Option<u64> {
    for (ln, line) in (unit.line_start..).zip(unit.text.split('\n')) {
        let line = strip_eol(line);
        if matcher.is_match(line.as_bytes()).unwrap_or(false) {
            return Some(ln);
        }
    }
    None
}

/// grep-searcher sink that turns each matching line into a `SearchEvent::Match`
/// and applies backpressure by riding the bounded channel's blocking send.
struct MatchSink<'a> {
    compiled: &'a CompiledQuery,
    path: Arc<Path>,
    generation: u64,
    current_gen: &'a Arc<AtomicU64>,
    tx: &'a Sender<SearchEvent>,
    stop: bool,
}

impl<'a> Sink for MatchSink<'a> {
    type Error = std::io::Error;

    fn matched(&mut self, _searcher: &Searcher, mat: &SinkMatch<'_>) -> Result<bool, Self::Error> {
        if self.stop || self.current_gen.load(Ordering::Relaxed) != self.generation {
            return Ok(false);
        }
        // grep-searcher matched the primary term. For a single-term query with
        // no exclusions that already proves the whole query; otherwise confirm
        // the full query (all required, no excluded) before emitting.
        if self.compiled.recheck && !self.compiled.unit_matches(mat.bytes()) {
            return Ok(true);
        }
        let text = String::from_utf8_lossy(mat.bytes())
            .trim_end_matches(['\r', '\n'])
            .to_string();
        // Entry-time filter: drop lines whose in-content timestamp is out of
        // range (or absent while the filter is active).
        if !self.compiled.time_ok(&text) {
            return Ok(true);
        }
        let line_start = mat.line_number().unwrap_or(0);
        let byte_offset = mat.absolute_byte_offset();
        let m = Match {
            path: self.path.clone(),
            line_start,
            line_end: line_start,
            byte_offset,
            text,
            matched_line: line_start,
        };
        // Blocking send == natural backpressure. If the receiver is gone
        // (UI closed / superseded), stop this file.
        match self.tx.send(SearchEvent::Match(self.generation, m)) {
            Ok(()) => Ok(true),
            Err(_) => {
                self.stop = true;
                Ok(false)
            }
        }
    }
}

/// Convenience for the CLI and tests: run a search on the current thread and
/// collect all matches. Uses a private generation, so cancellation is a no-op.
pub fn search_collect(roots: &[PathBuf], query: &Query, opts: ScanOptions) -> Vec<Match> {
    let (tx, rx) = crossbeam_channel::unbounded();
    let gen = Arc::new(AtomicU64::new(1));
    let scanned = Arc::new(AtomicUsize::new(0));
    search(roots, query, 1, gen, opts, tx, scanned);
    let mut out = Vec::new();
    for ev in rx.try_iter() {
        if let SearchEvent::Match(_, m) = ev {
            out.push(m);
        }
    }
    out
}

/// Folder names that Windows itself owns at the root of a drive. Searching
/// them is almost never what a user means by "search C:\" and costs minutes.
const SYSTEM_DIR_NAMES: &[&str] = &[
    "windows",
    "program files",
    "program files (x86)",
    "programdata",
    "perflogs",
    "recovery",
    "system volume information",
    "$recycle.bin",
    "$winreagent",
    "$sysreset",
    "config.msi",
    "msocache",
];

/// Is `path` one of the well-known Windows system folders, sitting directly
/// under a drive root (`C:\Windows`, `D:\$Recycle.Bin`)? Matching is
/// case-insensitive on the final component only, and the parent must be a
/// filesystem root — so a project's own `src\Windows` folder is never pruned.
pub fn is_system_dir(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let at_root = path.parent().is_some_and(|p| p.parent().is_none());
    at_root && SYSTEM_DIR_NAMES.contains(&name.to_ascii_lowercase().as_str())
}

/// Does `path` live inside a folder that [`is_system_dir`] would prune?
/// (Watch mode has no walker, so it checks changed paths with this.)
pub fn under_system_dir(path: &Path) -> bool {
    path.ancestors().skip(1).any(is_system_dir)
}

/// Does any component of `path` look hidden (dot-prefixed)? Watch-mode stand-in
/// for the walker's hidden filter; on Windows the file's Hidden attribute is
/// checked as well.
pub fn looks_hidden(path: &Path) -> bool {
    let dotted = path.components().any(|c| {
        matches!(c, std::path::Component::Normal(n)
            if n.to_str().is_some_and(|s| s.starts_with('.') && s != "." && s != ".."))
    });
    dotted || has_hidden_attribute(path)
}

#[cfg(windows)]
fn has_hidden_attribute(path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
    std::fs::metadata(path).is_ok_and(|m| m.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0)
}

#[cfg(not(windows))]
fn has_hidden_attribute(_path: &Path) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn system_dir_detection_is_root_only_and_case_insensitive() {
        if cfg!(windows) {
            assert!(is_system_dir(Path::new("C:\\Windows")));
            assert!(is_system_dir(Path::new("d:\\program files (X86)")));
            assert!(is_system_dir(Path::new("C:\\$Recycle.Bin")));
            assert!(!is_system_dir(Path::new("C:\\Repos\\app\\Windows")));
            assert!(!is_system_dir(Path::new("C:\\Users")));
            assert!(under_system_dir(Path::new(
                "C:\\Windows\\System32\\drivers\\etc\\hosts"
            )));
            assert!(!under_system_dir(Path::new("C:\\Repos\\Windows\\x.log")));
        } else {
            // The names are Windows-specific but the root rule is portable.
            assert!(is_system_dir(Path::new("/Windows")));
            assert!(!is_system_dir(Path::new("/home/me/Windows")));
        }
        assert!(looks_hidden(Path::new("/x/.git/config")));
        assert!(looks_hidden(Path::new("/x/.env")));
        assert!(!looks_hidden(Path::new("/x/env")));
    }

    #[test]
    fn skip_system_dirs_never_prunes_an_explicit_root() {
        let dir = tmpdir();
        write(&dir, "a.log", "needle\n");
        // A root the user picked is searched even when the option is on —
        // depth-0 entries bypass the filter. (We can't create C:\Windows in a
        // test, so this guards that the option doesn't break a normal scan.)
        let opts = ScanOptions {
            skip_system_dirs: true,
            ..ScanOptions::default()
        };
        let hits = search_collect(std::slice::from_ref(&dir), &Query::literal("needle"), opts);
        assert_eq!(hits.len(), 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    fn tmpdir() -> PathBuf {
        // A unique-enough temp dir without external crates: PID + address.
        let base = std::env::temp_dir();
        let uniq = format!("insearch-test-{}-{:p}", std::process::id(), &base);
        let dir = base.join(uniq);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(dir: &Path, name: &str, contents: &str) -> PathBuf {
        let p = dir.join(name);
        let mut f = std::fs::File::create(&p).unwrap();
        f.write_all(contents.as_bytes()).unwrap();
        p
    }

    #[test]
    fn finds_literal_matches_across_files() {
        let dir = tmpdir();
        write(&dir, "a.log", "hello world\nno match here\nhello again\n");
        write(&dir, "b.txt", "nothing\nHELLO upper\n");
        let q = Query::literal("hello");
        let mut hits = search_collect(std::slice::from_ref(&dir), &q, ScanOptions::default());
        hits.sort_by_key(|m| (m.path.clone(), m.line_start));
        // smart-case: "hello" (lowercase) matches case-insensitively -> 3 hits.
        assert_eq!(hits.len(), 3, "hits: {hits:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn smart_case_respects_uppercase_in_query() {
        let dir = tmpdir();
        write(&dir, "a.log", "hello\nHELLO\nHello\n");
        let q = Query {
            pattern: "HELLO".into(),
            mode: MatchMode::Substring,
            case: CaseMode::Smart,
            granularity: crate::model::Granularity::Line,
            ..Query::literal("")
        };
        let hits = search_collect(std::slice::from_ref(&dir), &q, ScanOptions::default());
        // Uppercase in query -> case-sensitive -> only the exact "HELLO".
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line_start, 2);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn block_mode_returns_one_hit_per_matching_block() {
        let dir = tmpdir();
        write(
            &dir,
            "app.log",
            "2026-01-01 00:00:01 start\n\
             2026-01-01 00:00:02 boom\n\
             \tcaused by: X\n\
             2026-01-01 00:00:03 done\n",
        );
        let q = Query {
            granularity: Granularity::Block,
            ..Query::literal("caused by")
        };
        let hits = search_collect(std::slice::from_ref(&dir), &q, ScanOptions::default());
        assert_eq!(hits.len(), 1, "hits: {hits:?}");
        // The match lives on the continuation line of the block spanning lines 2-3.
        assert_eq!(hits[0].line_start, 2);
        assert_eq!(hits[0].line_end, 3);
        assert_eq!(hits[0].matched_line, 3);
        assert!(hits[0].text.contains("boom") && hits[0].text.contains("caused by"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn glob_translation_matches_expected_names() {
        let re = regex::Regex::new(&glob_to_regex("*.log")).unwrap();
        assert!(re.is_match("app.log"));
        assert!(re.is_match("APP.LOG")); // case-insensitive
        assert!(!re.is_match("app.txt"));
        let re2 = regex::Regex::new(&glob_to_regex("data?.json")).unwrap();
        assert!(re2.is_match("data1.json"));
        assert!(!re2.is_match("data12.json")); // ? is exactly one char
    }

    #[test]
    fn file_filter_restricts_by_extension() {
        let dir = tmpdir();
        write(&dir, "a.log", "hello ERROR\n");
        write(&dir, "b.txt", "hello ERROR\n");
        write(&dir, "notes.md", "ERROR here\n");
        let opts = ScanOptions {
            filter: FileFilter {
                include_exts: vec!["log".into(), "txt".into()],
                ..FileFilter::default()
            },
            ..ScanOptions::default()
        };
        let q = Query::literal("ERROR");
        let hits = search_collect(std::slice::from_ref(&dir), &q, opts);
        let names: Vec<String> = hits
            .iter()
            .filter_map(|m| m.path.file_name().map(|s| s.to_string_lossy().into_owned()))
            .collect();
        assert!(names.iter().any(|n| n == "a.log"));
        assert!(names.iter().any(|n| n == "b.txt"));
        assert!(!names.iter().any(|n| n == "notes.md"), "names: {names:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn entry_time_filter_slices_a_multi_day_log() {
        let dir = tmpdir();
        // One file spanning three days; mtime is "now" (recent) regardless.
        write(
            &dir,
            "multi.log",
            "2026-08-20 08:00:00 ERROR one\n\
             2026-08-21 09:00:00 ERROR two\n\
             2026-08-22 10:00:00 ERROR three\n",
        );
        let q = Query::literal("ERROR");
        // Bounds via the same parser used by the filter → zone-consistent.
        let p = crate::timestamp::TimestampParser::default();
        let after = p.parse_leading("2026-08-21 00:00:00").unwrap();
        let before = p.parse_leading("2026-08-21 23:59:59").unwrap();

        // Keep only the 2026-08-21 entry.
        let opts = ScanOptions {
            time: Some(TimeFilter {
                after: Some(after),
                before: Some(before),
                mtime_prefilter: false,
            }),
            ..ScanOptions::default()
        };
        let hits = search_collect(std::slice::from_ref(&dir), &q, opts);
        assert_eq!(hits.len(), 1, "hits: {hits:?}");
        assert!(hits[0].text.contains("two"), "text: {}", hits[0].text);

        // The mtime accelerator must NOT drop this file: its mtime is recent, so
        // it can't predate an old lower bound — all three still visible with a
        // wide-open range.
        let opts = ScanOptions {
            time: Some(TimeFilter {
                after: Some(after - 10 * 86_400),
                before: None,
                mtime_prefilter: true,
            }),
            ..ScanOptions::default()
        };
        let hits = search_collect(std::slice::from_ref(&dir), &q, opts);
        assert_eq!(hits.len(), 3, "mtime accelerator wrongly dropped rows");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn file_filter_by_absolute_date() {
        let dir = tmpdir();
        write(&dir, "now.log", "ERROR fresh\n"); // mtime ≈ now
        let q = Query::literal("ERROR");
        let count = |f: FileFilter| {
            let opts = ScanOptions {
                filter: f,
                ..ScanOptions::default()
            };
            search_collect(std::slice::from_ref(&dir), &q, opts).len()
        };

        // 2000-01-01 UTC — comfortably before the just-written file.
        let past = SystemTime::UNIX_EPOCH + Duration::from_secs(946_684_800);
        let future = SystemTime::now() + Duration::from_secs(86_400 * 3650);

        // "before a past date" excludes it; "after a past date" includes it.
        assert_eq!(
            count(FileFilter {
                modified_before: Some(past),
                ..FileFilter::default()
            }),
            0
        );
        assert_eq!(
            count(FileFilter {
                modified_after: Some(past),
                ..FileFilter::default()
            }),
            1
        );
        // "after a far-future date" excludes it.
        assert_eq!(
            count(FileFilter {
                modified_after: Some(future),
                ..FileFilter::default()
            }),
            0
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn file_filter_by_name_glob() {
        let dir = tmpdir();
        write(&dir, "server.log", "ERROR boot\n");
        write(&dir, "client.log", "ERROR boot\n");
        let opts = ScanOptions {
            filter: FileFilter {
                name_pattern: "server.*".into(),
                ..FileFilter::default()
            },
            ..ScanOptions::default()
        };
        let q = Query::literal("ERROR");
        let hits = search_collect(std::slice::from_ref(&dir), &q, opts);
        assert_eq!(hits.len(), 1);
        assert!(hits[0].path.ends_with("server.log"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn all_words_requires_every_term_on_line() {
        let dir = tmpdir();
        write(
            &dir,
            "a.log",
            "alpha and beta together\nonly alpha here\nbeta only\n",
        );
        let q = Query {
            mode: MatchMode::AllWords,
            ..Query::literal("alpha beta")
        };
        let hits = search_collect(std::slice::from_ref(&dir), &q, ScanOptions::default());
        assert_eq!(hits.len(), 1, "hits: {hits:?}");
        assert_eq!(hits[0].line_start, 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn any_words_matches_either_term() {
        let dir = tmpdir();
        write(&dir, "a.log", "has alpha\nhas beta\nhas gamma\n");
        let q = Query {
            mode: MatchMode::AnyWords,
            ..Query::literal("alpha beta")
        };
        let hits = search_collect(std::slice::from_ref(&dir), &q, ScanOptions::default());
        assert_eq!(hits.len(), 2, "hits: {hits:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn exclude_term_rejects_matching_lines() {
        let dir = tmpdir();
        write(&dir, "a.log", "error in module\nerror but ignored\n");
        let q = Query {
            exclude: "ignored".into(),
            ..Query::literal("error")
        };
        let hits = search_collect(std::slice::from_ref(&dir), &q, ScanOptions::default());
        assert_eq!(hits.len(), 1, "hits: {hits:?}");
        assert_eq!(hits[0].line_start, 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn whole_word_does_not_match_substrings() {
        let dir = tmpdir();
        write(&dir, "a.log", "cat\ncategory\nscattered\n");
        let q = Query {
            whole_word: true,
            ..Query::literal("cat")
        };
        let hits = search_collect(std::slice::from_ref(&dir), &q, ScanOptions::default());
        assert_eq!(hits.len(), 1, "hits: {hits:?}");
        assert_eq!(hits[0].line_start, 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn invalid_regex_reports_error() {
        let q = Query {
            mode: MatchMode::Regex,
            ..Query::literal("(unclosed")
        };
        assert!(build_compiled(&q).is_err());
    }
}
