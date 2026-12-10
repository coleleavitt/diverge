//! Port of `emerge --search`/`--searchdesc`: `_emerge/actions.py`
//! `action_search` and the `search` class of `_emerge/search.py`.
//!
//! Each search key prints a header, `Searching...`, one entry per matching
//! package (or package set) and the `[ Applications found : N ]` footer.
//! The databases are the ebuild repositories (left out under
//! `--usepkgonly`) and the installed packages, in that order (`_dbs`).

use std::collections::BTreeSet;
use std::fmt::Write as _;

use crate::cli::{EmergeRequest, YesNo};
use crate::dep::{UseReduceOptions, use_reduce_checked};
use crate::depgraph::{ResolveParams, Resolver};
use crate::pyregex::{PyRegex, PyRegexError};
use crate::session::Session;
use crate::version::{cpv_cmp, split_cpv};

/// `search._iter_search`'s regex for `--regex-search-auto`: a key with one
/// of these characters (or `.+`) is tried as a regular expression.
fn looks_like_regex(key: &str) -> bool {
    key.contains(['^', '$', '*', '[', ']', '{', '}', '|', '?']) || key.contains(".+")
}

/// How a key is matched against names (`self.searchre` plus the optional
/// fuzzy matcher).
enum KeyMatcher {
    Regex(PyRegex),
    /// `re.compile(re.escape(key), re.I)`: a case-insensitive substring.
    Literal(String),
    /// Valid Python syntax the port's matcher does not model: nothing
    /// matches.
    Unmodelled,
}

impl KeyMatcher {
    fn is_match(&self, text: &str) -> bool {
        match self {
            Self::Regex(regex) => regex.is_match(text),
            Self::Literal(key) => text.to_lowercase().contains(key.as_str()),
            Self::Unmodelled => false,
        }
    }
}

/// `difflib.SequenceMatcher` with `seq2` fixed to one key part, as
/// `fuzzy_search_part` uses it: `real_quick_ratio`, `quick_ratio` and
/// `ratio` must all reach the cutoff.
fn fuzzy_part_matches(key: &[char], text: &str, cutoff: f64) -> bool {
    let text: Vec<char> = text.to_lowercase().chars().collect();
    let total = text.len() + key.len();
    // SequenceMatcher._calculate_ratio: 1.0 for two empty sequences.
    let ratio = |matches: usize| {
        if total == 0 {
            1.0
        } else {
            2.0 * matches as f64 / total as f64
        }
    };
    if ratio(text.len().min(key.len())) < cutoff {
        return false;
    }
    let mut available: std::collections::HashMap<char, usize> = std::collections::HashMap::new();
    for c in key {
        *available.entry(*c).or_default() += 1;
    }
    let mut quick = 0;
    for c in &text {
        if let Some(count) = available.get_mut(c)
            && *count > 0
        {
            *count -= 1;
            quick += 1;
        }
    }
    ratio(quick) >= cutoff && ratio(crate::session::matching_characters(&text, key)) >= cutoff
}

/// `portage.catsplit`: `s.split("/", 1)`.
fn catsplit(text: &str) -> Vec<&str> {
    match text.split_once('/') {
        Some((category, package)) => vec![category, package],
        None => vec![text],
    }
}

/// `localized_size` (portage/localization.py:39-53): KiB rounded up,
/// formatted with `locale.format_string("%d", num_kib, grouping=True)`
/// under the locale emerge_main sets from the environment
/// (`locale.setlocale(locale.LC_ALL, "")`, _emerge/main.py:1247-1251).
pub(crate) fn localized_size(bytes: u64) -> String {
    let (thousands_sep, grouping) = numeric_locale();
    format!(
        "{} KiB",
        group_digits(&bytes.div_ceil(1024).to_string(), thousands_sep, grouping)
    )
}

/// Python's `locale._group` (Lib/locale.py): split `digits` from the right
/// into the intervals `_grouping_intervals` yields from `grouping` (a 0
/// repeats the previous interval, CHAR_MAX ends the grouping) and join them
/// with `thousands_sep`. An empty grouping (the C locale) groups nothing.
fn group_digits(digits: &str, thousands_sep: &str, grouping: &[u8]) -> String {
    // _localemodule.c copy_grouping: the C string's bytes up to and
    // including its terminator (CHAR_MAX or the NUL); none for "".
    let mut python_grouping: Vec<u8> = Vec::new();
    if !grouping.is_empty() {
        match grouping.iter().position(|&byte| byte == 127) {
            Some(end) => python_grouping.extend(&grouping[..=end]),
            None => python_grouping.extend(grouping.iter().copied().chain([0])),
        }
    }
    // _grouping_intervals: CHAR_MAX stops, 0 repeats the last interval.
    let mut intervals = Vec::new();
    let mut repeat = None;
    for &interval in &python_grouping {
        match interval {
            127 => break,
            0 => {
                repeat = intervals.last().copied();
                break;
            }
            interval => intervals.push(usize::from(interval)),
        }
    }
    let mut rest = digits;
    let mut groups = Vec::new();
    for interval in intervals.into_iter().chain(std::iter::repeat_n(
        repeat.unwrap_or(0),
        if repeat.is_some() { digits.len() } else { 0 },
    )) {
        if rest.is_empty() {
            break;
        }
        let split = rest.len().saturating_sub(interval);
        groups.push(&rest[split..]);
        rest = &rest[..split];
    }
    if !rest.is_empty() {
        groups.push(rest);
    }
    groups.reverse();
    groups.join(thousands_sep)
}

/// The LC_NUMERIC thousands separator and grouping in effect: the
/// environment's once [`set_locale_from_environment`] ran, as emerge_main
/// sets it, else the C locale's (no grouping), which is what Python uses
/// until a program calls setlocale.
fn numeric_locale() -> (&'static str, &'static [u8]) {
    NUMERIC_LOCALE
        .get()
        .map_or(("", &[][..]), |(sep, grouping)| {
            (sep.as_str(), grouping.as_slice())
        })
}

static NUMERIC_LOCALE: std::sync::OnceLock<(String, Vec<u8>)> = std::sync::OnceLock::new();

/// emerge_main's `locale.setlocale(locale.LC_ALL, "")` (_emerge/main.py:
/// 1247-1251), for what diverge formats by locale: the environment's
/// LC_NUMERIC thousands separator and grouping (`localeconv()`), read once;
/// the process's own C library locale is put back to "C" afterwards.
pub(crate) fn set_locale_from_environment() {
    NUMERIC_LOCALE.get_or_init(read_numeric_locale);
}

#[cfg(unix)]
fn read_numeric_locale() -> (String, Vec<u8>) {
    use std::ffi::{CStr, c_char, c_int};
    // The leading fields of `struct lconv` (locale.h).
    #[repr(C)]
    struct Lconv {
        decimal_point: *const c_char,
        thousands_sep: *const c_char,
        grouping: *const c_char,
    }
    unsafe extern "C" {
        fn setlocale(category: c_int, locale: *const c_char) -> *const c_char;
        fn localeconv() -> *const Lconv;
    }
    #[cfg(target_os = "linux")]
    const LC_NUMERIC: c_int = 1;
    #[cfg(not(target_os = "linux"))]
    const LC_NUMERIC: c_int = 4;
    // SAFETY: setlocale and localeconv get valid NUL-terminated strings;
    // the strings localeconv points to are copied before the second
    // setlocale call invalidates them.
    unsafe {
        if setlocale(LC_NUMERIC, c"".as_ptr()).is_null() {
            return (String::new(), Vec::new());
        }
        let conv = localeconv();
        let numeric = if conv.is_null() {
            (String::new(), Vec::new())
        } else {
            (
                CStr::from_ptr((*conv).thousands_sep)
                    .to_string_lossy()
                    .into_owned(),
                CStr::from_ptr((*conv).grouping).to_bytes().to_vec(),
            )
        };
        setlocale(LC_NUMERIC, c"C".as_ptr());
        numeric
    }
}

#[cfg(not(unix))]
fn read_numeric_locale() -> (String, Vec<u8>) {
    (String::new(), Vec::new())
}

/// `search.getVersion(cpv, VERSION_RELEASE)`: the version with its
/// revision, `-r0` left out.
fn release_version(cpv: &str) -> String {
    let version = split_cpv(cpv).1.unwrap_or_default();
    match version.strip_suffix("-r0") {
        Some(plain) => plain.to_string(),
        None => version,
    }
}

/// `portdbapi._parse_uri_map`: SRC_URI reduced with the package's USE,
/// each URI's distfile in order (an arrow's target, else the basename).
fn uri_map_distfiles(
    cpv: &str,
    src_uri: &str,
    eapi: &str,
    use_flags: &BTreeSet<String>,
) -> Result<Vec<String>, String> {
    let uselist: Vec<&str> = use_flags.iter().map(String::as_str).collect();
    let options = UseReduceOptions {
        uselist: &uselist,
        is_src_uri: true,
        eapi: Some(eapi),
        ..UseReduceOptions::default()
    };
    let reduced = use_reduce_checked(src_uri, &options).map_err(|error| error.message)?;
    let tokens = crate::dep::flatten(&reduced);
    let mut distfiles: Vec<String> = Vec::new();
    let mut position = 0;
    while position < tokens.len() {
        let uri = &tokens[position];
        position += 1;
        let distfile = if tokens.get(position).map(String::as_str) == Some("->") {
            position += 2;
            tokens.get(position - 1).cloned().unwrap_or_default()
        } else {
            let name = uri.rsplit('/').next().unwrap_or_default().to_string();
            if name.is_empty() {
                return Err(format!(
                    "getFetchMap(): '{cpv}' SRC_URI has no file name: '{uri}'"
                ));
            }
            name
        };
        if !distfiles.contains(&distfile) {
            distfiles.push(distfile);
        }
    }
    Ok(distfiles)
}

/// One `search` instance (`search.__init__`).
struct Search<'s> {
    session: &'s Session,
    resolver: Resolver<'s>,
    params: ResolveParams,
    /// The ebuild repositories are in `_dbs` (not `--usepkgonly`).
    use_portdb: bool,
    searchdesc: bool,
    verbose: bool,
    fuzzy: bool,
    regex_auto: bool,
    cutoff: f64,
    sets: Vec<(&'static str, String)>,
}

impl<'s> Search<'s> {
    /// `_cp_all`: every category/package of the databases, sorted.
    fn cp_all(&self) -> BTreeSet<String> {
        let mut cps: BTreeSet<String> = self.session.installed.cp_all().into_iter().collect();
        if self.use_portdb {
            cps.extend(self.session.available.cp_all());
        }
        cps
    }

    fn matches(db: &crate::dbapi::PackageDb, cp: &str) -> Vec<String> {
        db.match_str(cp).unwrap_or_default()
    }

    /// `_first_cp`: the highest version of `cp` in the first database that
    /// has one, visible or not.
    fn first_cp(&self, cp: &str) -> Option<String> {
        if self.use_portdb
            && let Some(cpv) = Self::matches(&self.session.available, cp).pop()
        {
            return Some(cpv);
        }
        Self::matches(&self.session.installed, cp).pop()
    }

    /// `_aux_get`: the value from the first database holding `cpv`.
    fn aux_get(&self, cpv: &str, key: &str) -> Option<String> {
        let metadata = if self.use_portdb && self.session.available.metadata(cpv).is_some() {
            self.session.available.metadata(cpv)
        } else {
            self.session.installed.metadata(cpv)
        }?;
        Some(metadata.raw(key).unwrap_or_default().to_string())
    }

    /// `_xmatch("match-all", cp)`, highest last.
    fn match_all(&self, cp: &str) -> Vec<String> {
        let mut all: BTreeSet<String> = Self::matches(&self.session.installed, cp)
            .into_iter()
            .collect();
        if self.use_portdb {
            all.extend(Self::matches(&self.session.available, cp));
        }
        let mut all: Vec<String> = all.into_iter().collect();
        all.sort_by(|left, right| cpv_cmp(left, right));
        all
    }

    /// `_xmatch("bestmatch-visible", cp)`: each database's highest visible
    /// match, the best of them.
    fn bestmatch_visible(&self, cp: &str) -> Option<String> {
        let mut best: Option<String> = None;
        let mut consider = |cpv: String| {
            if best
                .as_deref()
                .is_none_or(|current| cpv_cmp(&cpv, current).is_ge())
            {
                best = Some(cpv);
            }
        };
        if self.use_portdb
            && let Some(cpv) = Self::matches(&self.session.available, cp)
                .into_iter()
                .rev()
                .find(|cpv| self.resolver.ebuild_visible(cpv))
        {
            consider(cpv);
        }
        if let Some(cpv) = Self::matches(&self.session.installed, cp)
            .into_iter()
            .rev()
            .find(|cpv| {
                self.session
                    .installed
                    .metadata(cpv)
                    .is_some_and(|metadata| self.resolver.installed_visible(cpv, metadata))
            })
        {
            consider(cpv);
        }
        best
    }

    /// `_iter_search` for one key: the matches, or the `re.error` an
    /// explicit regular expression raised.
    fn iter_search(&self, key: &str) -> Result<Vec<(&'static str, String)>, String> {
        let mut key = key;
        let mut regexsearch = false;
        let mut match_category = false;
        if let Some(rest) = key.strip_prefix('%') {
            regexsearch = true;
            key = rest;
        }
        if let Some(rest) = key.strip_prefix('@') {
            match_category = true;
            key = rest;
        }
        // Automatic category match mode.
        if key.contains('/') {
            match_category = true;
        }
        let mut matcher = None;
        if regexsearch {
            matcher = Some(match PyRegex::compile(key) {
                Ok(regex) => KeyMatcher::Regex(regex),
                Err(PyRegexError::Syntax(message)) => return Err(message),
                Err(PyRegexError::Unsupported(_)) => KeyMatcher::Unmodelled,
            });
        } else if self.regex_auto
            && looks_like_regex(key)
            && let Ok(regex) = PyRegex::compile(key)
        {
            regexsearch = true;
            matcher = Some(KeyMatcher::Regex(regex));
        }
        let matcher = matcher.unwrap_or_else(|| KeyMatcher::Literal(key.to_lowercase()));
        // Fuzzy search does not support regular expressions.
        let fuzzy = !regexsearch && self.fuzzy;
        let part_split = |text: &'_ str| -> Vec<String> {
            if match_category {
                catsplit(text).into_iter().map(str::to_string).collect()
            } else {
                vec![text.to_string()]
            }
        };
        let key_parts: Vec<Vec<char>> = part_split(key)
            .iter()
            .map(|part| part.to_lowercase().chars().collect())
            .collect();
        let fuzzy_search = |text: &str| {
            key_parts
                .iter()
                .zip(part_split(text))
                .all(|(key_part, part)| fuzzy_part_matches(key_part, &part, self.cutoff))
        };

        let mut found = Vec::new();
        for package in self.cp_all() {
            let match_string = if match_category {
                package.as_str()
            } else {
                package.rsplit('/').next().unwrap_or_default()
            };
            if matcher.is_match(match_string) || (fuzzy && fuzzy_search(match_string)) {
                found.push(("pkg", package));
            } else if self.searchdesc {
                // DESCRIPTION searching, through _first_cp.
                let Some(full_package) = self.first_cp(&package) else {
                    continue;
                };
                let description = self
                    .aux_get(&full_package, "DESCRIPTION")
                    .unwrap_or_default();
                if matcher.is_match(&description) {
                    found.push(("desc", package));
                }
            }
        }
        for (name, description) in &self.sets {
            let match_string = if match_category {
                *name
            } else {
                name.rsplit('/').next().unwrap_or_default()
            };
            if matcher.is_match(match_string) || (self.searchdesc && matcher.is_match(description))
            {
                found.push(("set", (*name).to_string()));
            }
        }
        Ok(found)
    }

    /// `search.output()` for one key.
    fn output(&self, key: &str, out: &mut String) -> Result<(), String> {
        let _ = write!(out, "\x08\x08  \n[ Results for search key : {key} ]\n");
        out.push_str("Searching...\n\n");
        let found = self.iter_search(key)?;
        self.output_found(found, out);
        Ok(())
    }

    /// `search.output()` when `addCP` specified the results
    /// (`_results_specified`, search.py:388-394): the header, then the
    /// given matches, without `_iter_search`'s "Searching..." line.
    fn output_matches(&self, key: &str, found: Vec<(&'static str, String)>, out: &mut String) {
        let _ = write!(out, "\x08\x08  \n[ Results for search key : {key} ]\n");
        self.output_found(found, out);
    }

    /// `search.output()`'s loop over the matches and its footer.
    fn output_found(&self, found: Vec<(&'static str, String)>, out: &mut String) {
        let mut count = 0;
        for (kind, name) in found {
            count += 1;
            if kind == "set" {
                let _ = writeln!(out, "*  {name}");
                if self.verbose {
                    let description = self
                        .sets
                        .iter()
                        .find(|(set, _)| *set == name)
                        .map(|(_, description)| description.as_str())
                        .unwrap_or_default();
                    let _ = writeln!(out, "      Description:   {description}");
                    out.push('\n');
                }
                continue;
            }
            let (full_package, masked) = match self.bestmatch_visible(&name) {
                Some(cpv) => (Some(cpv), false),
                None => (self.match_all(&name).pop(), true),
            };
            let Some(full_package) = full_package else {
                continue;
            };
            self.package_entry(&name, &full_package, masked, out);
        }
        let _ = write!(out, "[ Applications found : {count} ]\n\n");
    }

    fn package_entry(&self, cp: &str, full_package: &str, masked: bool, out: &mut String) {
        if masked {
            let _ = writeln!(out, "*  {cp} [ Masked ]");
        } else {
            let _ = writeln!(out, "*  {cp}");
        }
        let version = release_version(full_package);
        let mycpv = format!("{cp}-{version}");
        // _findname: only an ebuild of the repositories counts.
        let ebuild = self
            .use_portdb
            .then(|| self.session.available.metadata(&mycpv))
            .flatten();
        let file_size = ebuild.map(|metadata| self.files_size(&mycpv, metadata));
        // A database other than the installed one has mycpv.
        let available = ebuild.is_some();
        if !self.verbose {
            return;
        }
        if available {
            let _ = writeln!(out, "      Latest version available: {version}");
        }
        let _ = writeln!(out, "      {}", self.installation_status(cp));
        if let Some(size) = file_size {
            let _ = writeln!(out, "      Size of files: {size}");
        }
        let field = |key: &str| self.aux_get(full_package, key).unwrap_or_default();
        let _ = writeln!(out, "      Homepage:      {}", field("HOMEPAGE"));
        let _ = writeln!(out, "      Description:   {}", field("DESCRIPTION"));
        let _ = writeln!(out, "      License:       {}", field("LICENSE"));
        out.push('\n');
    }

    /// The `Size of files` value: the Manifest's DIST sizes of the
    /// package's distfiles (`getDistfilesSize`), or why it is unknown.
    fn files_size(&self, cpv: &str, metadata: &crate::dbapi::PackageMetadata) -> String {
        let use_flags = self.params.effective_use_for(cpv, metadata);
        let eapi = metadata.eapi.as_deref().unwrap_or("0");
        let distfiles = match uri_map_distfiles(
            cpv,
            metadata.raw("SRC_URI").unwrap_or_default(),
            eapi,
            &use_flags,
        ) {
            Ok(distfiles) => distfiles,
            Err(message) => return format!("Unknown ({message})"),
        };
        let manifest = self.package_manifest(cpv, metadata);
        let mut total = 0;
        for distfile in &distfiles {
            let size = manifest.as_ref().and_then(|manifest| {
                manifest
                    .entries_of(crate::manifest::ManifestType::Dist)
                    .into_iter()
                    .find(|entry| &entry.name == distfile)
                    .map(|entry| entry.size)
            });
            match size {
                Some(size) => total += size,
                // KeyError(distfile): str() quotes the name.
                None => return format!("Unknown (missing digest for '{distfile}')"),
            }
        }
        localized_size(total)
    }

    fn package_manifest(
        &self,
        cpv: &str,
        metadata: &crate::dbapi::PackageMetadata,
    ) -> Option<crate::manifest::Manifest> {
        let repository = metadata.repo.as_deref()?;
        let location = &self
            .session
            .repos
            .iter()
            .find(|repo| repo.name == repository)?
            .location;
        let text =
            std::fs::read_to_string(location.join(split_cpv(cpv).0).join("Manifest")).ok()?;
        crate::manifest::Manifest::parse(&text).ok()
    }

    /// `getInstallationStatus`: the best installed version.
    fn installation_status(&self, cp: &str) -> String {
        match Self::matches(&self.session.installed, cp).pop() {
            Some(cpv) => format!("Latest version installed: {}", release_version(&cpv)),
            None => "Latest version installed: [ Not Installed ]".to_string(),
        }
    }
}

impl Session {
    /// Searches for `terms` as `--search` does with default options and
    /// returns what it prints (stdout, then stderr).
    pub fn search(&self, terms: &[String]) -> String {
        let args = ["--search", "--"]
            .into_iter()
            .map(str::to_string)
            .chain(terms.iter().cloned());
        match EmergeRequest::parse(args) {
            Ok(request) => {
                let (stdout, stderr) = self.search_streams(&request);
                stdout + &stderr
            }
            Err(error) => format!("{error}\n"),
        }
    }

    /// `action_search`: runs `execute` and `output` for each key, in
    /// order. An invalid explicit regular expression stops the run (Portage
    /// raises its `re.error` out of `output()`).
    pub(crate) fn search_streams(&self, request: &EmergeRequest) -> (String, String) {
        let search = self.searcher(request);
        let mut stdout = String::new();
        for key in &request.raw_targets {
            if let Err(message) = search.output(key, &mut stdout) {
                return (
                    stdout,
                    format!("!!! Regular expression error in \"{key}\": {message}\n"),
                );
            }
        }
        (stdout, String::new())
    }

    /// depgraph.ambiguous_package_name (depgraph.py:12173-12213) for the
    /// argument `arg` that `_dep_expand` expanded into the categories of
    /// `cps` (sorted): `spinner.cancel_notice()` ends the pending
    /// "Calculating dependencies" notice (STATIC mode writes "\n",
    /// stdout_spinner.py:141-159). Under --quiet the names go to stderr
    /// with writemsg; otherwise a `search` with `addCP` for each cp writes
    /// its `output()` to stdout (writemsg_stdout, search.py:372-382) and the
    /// two `!!!` lines go to stderr. Returns (stdout, stderr).
    pub(crate) fn ambiguous_package_name_streams(
        &self,
        request: &EmergeRequest,
        arg: &str,
        cps: &[String],
    ) -> (String, String) {
        let mut stdout = crate::session::resolution_notice_start(request);
        if crate::session::shows_dependency_spinner(&request.options) {
            // interrupt_notice of the pending notice.
            stdout.push('\n');
        }
        let mut stderr = String::new();
        if request.options.quiet.is_yes() {
            stderr.push_str("\n\n");
            let _ = writeln!(
                stderr,
                "!!! The short ebuild name \"{arg}\" is ambiguous. Please specify"
            );
            stderr.push_str("!!! one of the following fully-qualified ebuild names instead:\n\n");
            for cp in cps {
                let _ = writeln!(stderr, "    {cp}");
            }
            return (stdout, stderr);
        }
        // search(root_config, "--searchdesc" in myopts, "--quiet" not in
        // myopts, ...): verbose here, since --quiet returned above.
        let search = self.searcher(request);
        // null_cp = dep_getkey(insert_category_into_atom(arg, "null")).
        let searchkey = crate::atom::insert_category_into_atom(arg, "null")
            .and_then(|null_atom| {
                crate::atom::Atom::parse_with_options(
                    &null_atom,
                    crate::session::SESSION_DEPENDENCY_ATOM_OPTIONS,
                )
                .ok()
            })
            .map_or_else(
                || arg.to_string(),
                |atom| atom.cp().rsplit('/').next().unwrap_or_default().to_string(),
            );
        // addCP keeps a cp only when `_xmatch("match-all", cp)` has a match.
        let matches: Vec<(&'static str, String)> = cps
            .iter()
            .filter(|cp| !search.match_all(cp).is_empty())
            .map(|cp| ("pkg", cp.clone()))
            .collect();
        search.output_matches(&searchkey, matches, &mut stdout);
        let _ = writeln!(
            stderr,
            "!!! The short ebuild name \"{arg}\" is ambiguous. Please specify"
        );
        stderr.push_str("!!! one of the above fully-qualified ebuild names instead.\n\n");
        (stdout, stderr)
    }

    /// `search.__init__` with action_search's options (actions.py:2728-2738;
    /// ambiguous_package_name passes the same searchdesc, verbose and
    /// usepkg values, depgraph.py:12193-12200).
    fn searcher(&self, request: &EmergeRequest) -> Search<'_> {
        let params = self.resolve_params(request);
        let options = &request.options;
        let profile = self
            .profile_location()
            .map_or_else(|| "None".to_string(), |path| path.display().to_string());
        let sets = crate::sets::DEFAULT_SETS
            .iter()
            .map(|(name, class)| {
                let description = match (class.description(), *name) {
                    (Some(description), _) => description.to_string(),
                    (None, "system") => format!("System packages for profile {profile}"),
                    (None, _) => format!("Profile packages for profile {profile}"),
                };
                (*name, description)
            })
            .collect();
        Search {
            session: self,
            resolver: Resolver::new(&self.available, &self.installed, params.clone()),
            params,
            use_portdb: !options.usepkgonly,
            searchdesc: options.searchdesc,
            verbose: !options.quiet.is_yes(),
            fuzzy: options.fuzzy_search != YesNo::No,
            regex_auto: options.regex_search_auto != YesNo::No,
            cutoff: options.search_similarity.unwrap_or(80.0) / 100.0,
            sets,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::{fuzzy_part_matches, looks_like_regex, release_version, uri_map_distfiles};

    // difflib: SequenceMatcher(None, "qqtol", "qqtool").ratio() == 10/11.
    #[test]
    fn fuzzy_parts_use_the_three_ratios() {
        let key: Vec<char> = "pkgtol".chars().collect();
        assert!(fuzzy_part_matches(&key, "pkgtool", 0.8));
        assert!(!fuzzy_part_matches(&key, "pkg", 0.8));
        assert!(fuzzy_part_matches(&[], "", 0.8));
    }

    #[test]
    fn regex_auto_characters() {
        assert!(looks_like_regex("^lib"));
        assert!(looks_like_regex("a.+"));
        assert!(!looks_like_regex("a.b"));
    }

    #[test]
    fn versions_drop_only_r0() {
        assert_eq!(release_version("cat/pkg-1-r2"), "1-r2");
        assert_eq!(release_version("cat/pkg-1.0"), "1.0");
    }

    // portdbapi._parse_uri_map: an arrow names the distfile; duplicates keep
    // their first position.
    #[test]
    fn distfiles_follow_the_uri_map() {
        let use_flags: BTreeSet<String> = ["on".to_string()].into();
        assert_eq!(
            uri_map_distfiles(
                "c/p-1",
                "on? ( http://h/x.tgz ) off? ( http://h/y.tgz ) http://h/z -> w.tgz x.tgz",
                "8",
                &use_flags
            ),
            Ok(vec!["x.tgz".to_string(), "w.tgz".to_string()])
        );
        assert_eq!(
            uri_map_distfiles("c/p-1", "http://h/z -> w.tgz", "1", &use_flags),
            Err("SRC_URI arrow not allowed in EAPI 1: token 2".to_string())
        );
        assert_eq!(
            uri_map_distfiles("c/p-1", "http://h/", "8", &use_flags),
            Err("getFetchMap(): 'c/p-1' SRC_URI has no file name: 'http://h/'".to_string())
        );
    }
}

#[cfg(test)]
mod localized_size_tests {
    use super::group_digits;

    // Python's locale._group / _grouping_intervals, as
    // locale.format_string("%d", n, grouping=True) applies them for
    // localized_size (portage/localization.py:39-53).
    #[test]
    fn digits_are_grouped_as_python_groups_them() {
        // The C locale: grouping "" (no grouping).
        assert_eq!(group_digits("1152", "", b""), "1152");
        // en_US (glibc): "\x03" -> [3, 0], 3 repeated.
        assert_eq!(group_digits("1234567", ",", b"\x03"), "1,234,567");
        // "\x03\x03" -> [3, 3, 0].
        assert_eq!(group_digits("1152", ",", b"\x03\x03"), "1,152");
        assert_eq!(group_digits("1234567", ",", b"\x03\x03"), "1,234,567");
        assert_eq!(group_digits("56", ",", b"\x03\x03"), "56");
        // hi_IN: "\x03\x02" -> [3, 2, 0].
        assert_eq!(group_digits("1234567", ",", b"\x03\x02"), "12,34,567");
        // CHAR_MAX ends the grouping.
        assert_eq!(group_digits("1234567", ".", b"\x03\x7f"), "1234.567");
    }
}
