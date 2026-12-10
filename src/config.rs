//! Configuration-file primitives ported from `portage.util`.
//!
//! This is the foundation of the config/profile layer: emerge reads
//! `make.globals`, `make.conf`, profile files, and `/etc/env.d` with a
//! shell-variable expander and a shell-like `KEY=value` parser. This module
//! starts with [`varexpand`], a faithful port of `portage.util.varexpand`
//! (`research/portage/lib/portage/util/__init__.py`).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use crate::atom::{Atom, AtomParseOptions};
use crate::util::{grabdict, stack_dictlist, stack_lists};

const MAX_CONFIG_FILE_BYTES: u64 = 1024 * 1024;
const MAX_CONFIG_TOTAL_BYTES: u64 = 16 * 1024 * 1024;
const MAX_CONFIG_FILES: usize = 1024;
const MAX_CONFIG_DEPTH: usize = 16;
const MAX_PROFILES: usize = 64;

// portage.package.ebuild._config.special_env_vars.env_blacklist plus
// global_only_vars. These may not be assigned by package.env snippets.
pub(crate) const PACKAGE_ENV_INTERNAL_VARIABLES: &[&str] = &[
    "A",
    "AA",
    "BASH_FUNC____in_portage_iuse%%",
    "BDEPEND",
    "BROOT",
    "CATEGORY",
    "CONFIG_PROTECT",
    "DEPEND",
    "DESCRIPTION",
    "DOCS",
    "EAPI",
    "EBUILD_FORCE_TEST",
    "EBUILD_PHASE",
    "EBUILD_PHASE_FUNC",
    "EBUILD_SKIP_MANIFEST",
    "ED",
    "EMERGE_FROM",
    "EPREFIX",
    "EROOT",
    "GREP_OPTIONS",
    "HOMEPAGE",
    "IDEPEND",
    "INHERITED",
    "IUSE",
    "IUSE_EFFECTIVE",
    "KEYWORDS",
    "LICENSE",
    "MERGE_TYPE",
    "PDEPEND",
    "PF",
    "PKGUSE",
    "PORTAGE_BACKGROUND",
    "PORTAGE_BACKGROUND_UNMERGE",
    "PORTAGE_BUILDDIR_LOCKED",
    "PORTAGE_BUILT_USE",
    "PORTAGE_CONFIGROOT",
    "PORTAGE_EXPLICIT_INHERIT",
    "PORTAGE_INTERNAL_CALLER",
    "PORTAGE_IUSE",
    "PORTAGE_NONFATAL",
    "PORTAGE_PIPE_FD",
    "PORTAGE_REPO_NAME",
    "PORTAGE_USE",
    "PROPERTIES",
    "RDEPEND",
    "REPOSITORY",
    "REQUIRED_USE",
    "RESTRICT",
    "ROOT",
    "SANDBOX_LOG",
    "SLOT",
    "SRC_URI",
    "_",
];

// config._setcpv_aux_keys plus CATEGORY/PF. USE is intentionally absent,
// matching Portage's protected_pkg_keys.discard("USE").
const PACKAGE_ENV_METADATA_VARIABLES: &[&str] = &[
    "BDEPEND",
    "CATEGORY",
    "DEFINED_PHASES",
    "DEPEND",
    "EAPI",
    "IDEPEND",
    "INHERITED",
    "IUSE",
    "KEYWORDS",
    "LICENSE",
    "PDEPEND",
    "PF",
    "PROPERTIES",
    "RDEPEND",
    "REQUIRED_USE",
    "RESTRICT",
    "SLOT",
    "repository",
];

/// Variables which Portage stacks instead of replacing between configuration
/// layers. USE_EXPAND variable names are added dynamically by [`VariableConfig`].
pub const INCREMENTAL_VARIABLES: &[&str] = &[
    "USE",
    "USE_EXPAND",
    "USE_EXPAND_HIDDEN",
    "USE_EXPAND_IMPLICIT",
    "USE_EXPAND_UNPREFIXED",
    "CONFIG_PROTECT",
    "CONFIG_PROTECT_MASK",
    "IUSE_IMPLICIT",
    "FEATURES",
    "ACCEPT_KEYWORDS",
    "ACCEPT_LICENSE",
    "ACCEPT_PROPERTIES",
    "ACCEPT_RESTRICT",
    "ENV_UNSET",
    "PRELINK_PATH",
    "PRELINK_PATH_MASK",
    "PROFILE_ONLY_VARIABLES",
];

/// Word characters allowed in a `$VAR` / `${VAR}` name: `[A-Za-z0-9_]`.
/// Mirrors upstream `_varexpand_word_chars`.
fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Port of `portage.util.varexpand`.
///
/// Expands `$VAR` and `${VAR}` references in `mystring` using `mydict`,
/// preserving quote characters (shlex performs quote removal upstream) and
/// reproducing bash-in-a-sourced-file backslash semantics: `\\` and `\$` are
/// unescaped, an escaped newline is dropped, and any other `\x` is preserved
/// verbatim. A reference to an unset variable expands to nothing.
///
/// On a malformed substitution (`${` with no closing `}`, or an empty name)
/// upstream writes a diagnostic and returns the empty string; this port
/// returns the empty string to match the observable value.
///
/// The backslash handling intentionally reproduces upstream's documented
/// bug-for-bug behavior (the `\\` look-ahead that consumes a following quote
/// or `$`).
pub fn varexpand(mystring: &str, mydict: &HashMap<String, String>) -> String {
    let chars: Vec<char> = mystring.chars().collect();
    let length = chars.len();
    let mut insing = false;
    let mut indoub = false;
    let mut pos = 0usize;
    let mut out = String::new();

    while pos < length {
        let current = chars[pos];

        if current == '\'' {
            // Quote removal is handled by shlex upstream; keep the quote.
            out.push('\'');
            if !indoub {
                insing = !insing;
            }
            pos += 1;
            continue;
        } else if current == '"' {
            out.push('"');
            if !insing {
                indoub = !indoub;
            }
            pos += 1;
            continue;
        }

        if insing {
            out.push(current);
            pos += 1;
            continue;
        }

        match current {
            '\n' => {
                // Convert newlines to spaces.
                out.push(' ');
                pos += 1;
            }
            '\\' => {
                if pos + 1 >= length {
                    out.push(current);
                    break;
                }
                let escaped = chars[pos + 1];
                pos += 2;
                match escaped {
                    '$' => out.push(escaped),
                    '\\' => {
                        out.push(escaped);
                        // Bug-for-bug compatible with upstream: a following
                        // quote or '$' is also consumed here.
                        if pos < length && matches!(chars[pos], '\'' | '"' | '$') {
                            out.push(chars[pos]);
                            pos += 1;
                        }
                    }
                    '\n' => { /* escaped newline is dropped */ }
                    other => {
                        // Upstream appends mystring[pos-2:pos]: backslash + char.
                        out.push('\\');
                        out.push(other);
                    }
                }
            }
            '$' => match expand_dollar(&chars, pos, mydict) {
                Expansion::Done(text, next) => {
                    out.push_str(&text);
                    pos = next;
                }
                Expansion::BadSubstitution => return String::new(),
            },
            other => {
                out.push(other);
                pos += 1;
            }
        }
    }

    out
}

/// Outcome of expanding a `$`-reference starting at the `$`.
enum Expansion {
    /// Text to append, and the position to continue from.
    Done(String, usize),
    /// Malformed `${...}` / empty name: `varexpand` returns "" overall.
    BadSubstitution,
}

/// Expands a single `$VAR` / `${VAR}` reference. `pos` indexes the `$`.
fn expand_dollar(chars: &[char], pos: usize, mydict: &HashMap<String, String>) -> Expansion {
    let length = chars.len();
    let mut pos = pos + 1;
    if pos == length {
        // Shells handle a trailing '$' like '\$'.
        return Expansion::Done("$".to_string(), pos);
    }

    let braced = chars[pos] == '{';
    if braced {
        pos += 1;
        if pos == length {
            return Expansion::BadSubstitution;
        }
    }

    let var_start = pos;
    loop {
        if !is_word_char(chars[pos]) {
            break;
        }
        if pos + 1 >= length {
            if braced {
                return Expansion::BadSubstitution;
            }
            pos += 1;
            break;
        }
        pos += 1;
    }

    let var_name: String = chars[var_start..pos].iter().collect();
    if braced {
        if chars[pos] != '}' {
            return Expansion::BadSubstitution;
        }
        pos += 1;
    }
    if var_name.is_empty() {
        return Expansion::BadSubstitution;
    }

    let text = mydict.get(&var_name).cloned().unwrap_or_default();
    Expansion::Done(text, pos)
}

// ---------------------------------------------------------------------------
// getconfig (portage.util.getconfig) — KEY=value shell config parser
// ---------------------------------------------------------------------------

/// Error returned when a config file cannot be parsed, mirroring upstream's
/// `ParseError` observable behavior.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError(pub String);

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ParseError {}

/// Parsed `/etc/portage/modules` values and non-fatal malformed-line errors.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PortageModulesFile {
    pub values: BTreeMap<String, String>,
    pub errors: Vec<ModulesFileError>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModulesFileError {
    pub line: usize,
    pub message: String,
}

impl PortageModulesFile {
    /// Loads a bounded regular file of `key=value` module selections.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, std::io::Error> {
        const MAX_MODULES_FILE_BYTES: u64 = 1024 * 1024;
        let path = path.as_ref();
        let metadata = std::fs::symlink_metadata(path)?;
        if !metadata.file_type().is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "portage modules path is not a regular file",
            ));
        }
        if metadata.len() > MAX_MODULES_FILE_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "portage modules file exceeds 1 MiB",
            ));
        }
        let contents = std::fs::read_to_string(path)?;
        Ok(Self::parse(&contents))
    }

    pub fn parse(contents: &str) -> Self {
        let mut parsed = Self::default();
        for (index, raw) in contents.lines().enumerate() {
            let line_number = index + 1;
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                parsed.errors.push(ModulesFileError {
                    line: line_number,
                    message: "missing '=' separator".to_string(),
                });
                continue;
            };
            let key = key.trim();
            if key.is_empty() {
                parsed.errors.push(ModulesFileError {
                    line: line_number,
                    message: "empty module key".to_string(),
                });
                continue;
            }
            parsed
                .values
                .insert(key.to_string(), value.trim().to_string());
        }
        parsed
    }
}

/// Word characters upstream assigns to the `getconfig` shlex lexer:
/// `string.digits + string.ascii_letters + r"~!@#$%*_\:;?,./-+{}"`.
fn is_shlex_wordchar(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || matches!(
            c,
            '~' | '!'
                | '@'
                | '#'
                | '$'
                | '%'
                | '*'
                | '_'
                | '\\'
                | ':'
                | ';'
                | '?'
                | ','
                | '.'
                | '/'
                | '-'
                | '+'
                | '{'
                | '}'
        )
}

/// A faithful subset of Python's POSIX `shlex` as configured by
/// `getconfig`: whitespace `" \t\r\n"`, comment char `#`, escape `\`,
/// escaped-quote set `"`, quote set `"'`, and the wordchars above.
///
/// This is sufficient for `make.conf`/`make.globals`/profile parsing; the
/// `source` directive (allow_sourcing) is handled by `getconfig` at a higher
/// level and is not part of the token stream here.
struct ShlexLexer {
    chars: Vec<char>,
    pos: usize,
}

impl ShlexLexer {
    fn new(input: &str) -> Self {
        Self {
            chars: input.chars().collect(),
            pos: 0,
        }
    }

    fn is_whitespace(c: char) -> bool {
        matches!(c, ' ' | '\t' | '\r' | '\n')
    }

    /// Returns the next token, or `None` at end of input. Mirrors
    /// `shlex.get_token()` for the configured lexer. Returns `Err` on an
    /// unterminated quote (upstream raises `ValueError` -> `ParseError`).
    fn next_token(&mut self) -> Result<Option<String>, ParseError> {
        // Iterative (not recursive) so a long run of separators cannot overflow
        // the stack — every iteration makes forward progress on `self.pos`.
        loop {
            // Skip whitespace and full-line/inline comments.
            loop {
                while self.pos < self.chars.len() && Self::is_whitespace(self.chars[self.pos]) {
                    self.pos += 1;
                }
                if self.pos < self.chars.len() && self.chars[self.pos] == '#' {
                    while self.pos < self.chars.len() && self.chars[self.pos] != '\n' {
                        self.pos += 1;
                    }
                    continue;
                }
                break;
            }

            if self.pos >= self.chars.len() {
                return Ok(None);
            }

            // The `=` separator is its own token (it is not a wordchar).
            if self.chars[self.pos] == '=' {
                self.pos += 1;
                return Ok(Some("=".to_string()));
            }

            let mut token = String::new();
            let mut produced = false;

            while self.pos < self.chars.len() {
                let c = self.chars[self.pos];
                if c == '\'' || c == '"' {
                    produced = true;
                    self.pos += 1;
                    self.read_quote(c, &mut token)?;
                } else if c == '\\' {
                    // POSIX shlex escape: backslash removes itself and the next
                    // character is taken literally — including a newline, which
                    // becomes a literal newline in the token (it is NOT dropped).
                    produced = true;
                    self.pos += 1;
                    if let Some(next) = self.current() {
                        token.push(next);
                        self.pos += 1;
                    }
                } else if c == '#' {
                    // A comment terminates the current token.
                    break;
                } else if is_shlex_wordchar(c) {
                    produced = true;
                    token.push(c);
                    self.pos += 1;
                } else {
                    // A non-word separator (e.g. `(`, `)`, `&`, `|`, `<`, `>`):
                    // end of this token.
                    break;
                }
            }

            if produced {
                return Ok(Some(token));
            }

            // Landed on a single non-word separator char that the inner loop
            // did not consume. Consume it (guaranteeing progress) and continue
            // scanning for the next real token — mirroring the previous
            // recurse-and-skip intent without unbounded recursion.
            self.pos += 1;
        }
    }

    fn read_quote(&mut self, quote: char, token: &mut String) -> Result<(), ParseError> {
        // `\` only escapes inside double quotes (escapedquotes = '"').
        let allow_escape = quote == '"';
        while let Some(c) = self.current() {
            if c == quote {
                self.pos += 1;
                return Ok(());
            }
            if allow_escape && c == '\\' {
                if let Some(next) = self.peek(1)
                    && (next == '"' || next == '\\')
                {
                    token.push(next);
                    self.pos += 2;
                    continue;
                }
                token.push(c);
                self.pos += 1;
                continue;
            }
            token.push(c);
            self.pos += 1;
        }
        Err(ParseError(format!("No closing quotation for {quote}")))
    }

    fn current(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn peek(&self, ahead: usize) -> Option<char> {
        self.chars.get(self.pos + ahead).copied()
    }
}

/// A variable name is invalid when it starts with a digit or contains a
/// non-word character. Mirrors upstream `_invalid_var_name_re = ^\d|\W`.
fn invalid_var_name(key: &str) -> bool {
    let mut chars = key.chars();
    match chars.next() {
        None => true,
        Some(first) if first.is_ascii_digit() => true,
        Some(first) if !(first.is_ascii_alphanumeric() || first == '_') => true,
        _ => !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
    }
}

/// Port of `portage.util.getconfig` (non-recursive, no sourcing) operating on
/// already-read file `content`.
///
/// Parses `KEY=value` assignments (with an optional `export` prefix) the way
/// bash would when sourcing the file, returning the resulting variable map.
/// When `expand` is true, values are passed through [`varexpand`] using an
/// expand map seeded with `initial` and accumulated from earlier assignments
/// (so `B=$A` sees the value assigned to `A` above it).
///
/// Returns [`ParseError`] for an unexpected EOF, a token that should be `=`
/// but is not, or an unterminated quote — matching upstream's non-tolerant
/// behavior. An invalid variable name is skipped (its value is consumed),
/// also matching upstream.
pub fn getconfig(
    content: &str,
    expand: bool,
    initial: &HashMap<String, String>,
) -> Result<HashMap<String, String>, ParseError> {
    let mut owned = content.to_string();
    if !owned.is_empty() && !owned.ends_with('\n') {
        owned.push('\n');
    }

    let mut lexer = ShlexLexer::new(&owned);
    let mut mykeys: HashMap<String, String> = HashMap::new();
    let mut expand_map = initial.clone();

    loop {
        let mut key = match lexer.next_token()? {
            None => break,
            Some(token) => token,
        };
        if key == "export" {
            key = match lexer.next_token()? {
                None => break,
                Some(token) => token,
            };
        }

        let equ = lexer
            .next_token()?
            .ok_or_else(|| ParseError("Unexpected EOF".to_string()))?;
        if equ != "=" {
            return Err(ParseError(format!("Invalid token '{equ}' (not '=')")));
        }

        let val = lexer.next_token()?.ok_or_else(|| {
            ParseError(format!("Unexpected end of config file: variable '{key}'"))
        })?;

        if invalid_var_name(&key) {
            // Non-tolerant upstream raises here (value already read).
            return Err(ParseError(format!("Invalid variable name '{key}'")));
        }

        if expand {
            let expanded = varexpand(&val, &expand_map);
            expand_map.insert(key.clone(), expanded.clone());
            mykeys.insert(key, expanded);
        } else {
            mykeys.insert(key, val);
        }
    }

    Ok(mykeys)
}

// ---------------------------------------------------------------------------
// Rooted configuration loading
// ---------------------------------------------------------------------------

/// Error raised while reading a rooted Portage configuration input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigLoadError {
    Io {
        path: PathBuf,
        message: String,
    },
    UnsafePath {
        root: PathBuf,
        path: PathBuf,
    },
    InvalidFile {
        path: PathBuf,
        message: String,
    },
    TooLarge {
        path: PathBuf,
        limit: u64,
    },
    TooManyFiles {
        root: PathBuf,
        limit: usize,
    },
    Parse {
        path: PathBuf,
        error: ParseError,
    },
    InvalidValue {
        path: PathBuf,
        line: usize,
        message: String,
    },
    UnsupportedSyntax {
        path: PathBuf,
        line: usize,
        column: usize,
        syntax: String,
    },
}

impl fmt::Display for ConfigLoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, message } => write!(f, "{}: {message}", path.display()),
            Self::UnsafePath { root, path } => write!(
                f,
                "configuration path '{}' escapes root '{}'",
                path.display(),
                root.display()
            ),
            Self::InvalidFile { path, message } => {
                write!(f, "{}: {message}", path.display())
            }
            Self::TooLarge { path, limit } => write!(
                f,
                "{} exceeds the {limit}-byte configuration limit",
                path.display()
            ),
            Self::TooManyFiles { root, limit } => write!(
                f,
                "{} exceeds the {limit}-file configuration limit",
                root.display()
            ),
            Self::Parse { path, error } => write!(f, "{}: {error}", path.display()),
            Self::InvalidValue {
                path,
                line,
                message,
            } => {
                if *line == 0 {
                    write!(f, "{}: {message}", path.display())
                } else {
                    write!(f, "{}:{line}: {message}", path.display())
                }
            }
            Self::UnsupportedSyntax {
                path,
                line,
                column,
                syntax,
            } => write!(
                f,
                "{}:{line}:{column}: unsupported executable shell syntax {syntax}",
                path.display()
            ),
        }
    }
}

impl std::error::Error for ConfigLoadError {}

/// Bounded reader which permits symlinks only when their canonical target stays
/// beneath the supplied root.
pub(crate) struct RootedReader {
    requested_root: PathBuf,
    root: PathBuf,
    files: usize,
    bytes: u64,
}

impl RootedReader {
    pub(crate) fn new(root: impl AsRef<Path>) -> Result<Self, ConfigLoadError> {
        let requested_root = absolute_path(root.as_ref())?;
        let root = requested_root
            .canonicalize()
            .map_err(|error| io_error(&requested_root, error))?;
        let metadata = std::fs::metadata(&root).map_err(|error| io_error(&root, error))?;
        if !metadata.is_dir() {
            return Err(ConfigLoadError::InvalidFile {
                path: root,
                message: "configuration root is not a directory".to_string(),
            });
        }
        Ok(Self {
            requested_root,
            root,
            files: 0,
            bytes: 0,
        })
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn scoped_path(&self, value: &Path) -> Result<PathBuf, ConfigLoadError> {
        let candidate = if value.is_absolute() {
            if value.starts_with(&self.requested_root) || value.starts_with(&self.root) {
                value.to_path_buf()
            } else {
                self.requested_root
                    .join(value.strip_prefix(Path::new("/")).map_err(|_| {
                        ConfigLoadError::UnsafePath {
                            root: self.root.clone(),
                            path: value.to_path_buf(),
                        }
                    })?)
            }
        } else {
            self.requested_root.join(value)
        };
        validate_lexical_path(&candidate, &self.requested_root)?;
        match candidate.canonicalize() {
            Ok(canonical) => {
                self.ensure_contained(&canonical)?;
                Ok(canonical)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                reject_broken_symlink(&candidate)?;
                self.ensure_existing_parent(&candidate)?;
                Ok(candidate)
            }
            Err(error) => Err(io_error(&candidate, error)),
        }
    }

    pub(crate) fn read_optional(
        &mut self,
        path: impl AsRef<Path>,
    ) -> Result<Option<(PathBuf, String)>, ConfigLoadError> {
        let path = path.as_ref();
        let canonical = match path.canonicalize() {
            Ok(canonical) => canonical,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                reject_broken_symlink(path)?;
                self.ensure_existing_parent(path)?;
                return Ok(None);
            }
            Err(error) => return Err(io_error(path, error)),
        };
        self.ensure_contained(&canonical)?;
        let content = self.read_canonical(&canonical)?;
        Ok(Some((canonical, content)))
    }

    pub(crate) fn read_recursive(
        &mut self,
        path: impl AsRef<Path>,
    ) -> Result<Vec<(PathBuf, String)>, ConfigLoadError> {
        let paths = self.regular_files(path.as_ref())?;
        paths
            .into_iter()
            .map(|path| self.read_canonical(&path).map(|content| (path, content)))
            .collect()
    }

    pub(crate) fn validate_file(
        &mut self,
        path: impl AsRef<Path>,
    ) -> Result<Option<PathBuf>, ConfigLoadError> {
        let path = path.as_ref();
        let canonical = match path.canonicalize() {
            Ok(canonical) => canonical,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                reject_broken_symlink(path)?;
                self.ensure_existing_parent(path)?;
                return Ok(None);
            }
            Err(error) => return Err(io_error(path, error)),
        };
        self.ensure_contained(&canonical)?;
        let metadata =
            std::fs::metadata(&canonical).map_err(|error| io_error(&canonical, error))?;
        self.validate_metadata(&canonical, &metadata, false)?;
        self.account(&canonical, metadata.len())?;
        Ok(Some(canonical))
    }

    pub(crate) fn write_atomic(
        &self,
        path: impl AsRef<Path>,
        content: &[u8],
    ) -> Result<PathBuf, ConfigLoadError> {
        let requested = path.as_ref();
        if content.len() as u64 > MAX_CONFIG_FILE_BYTES {
            return Err(ConfigLoadError::TooLarge {
                path: requested.to_path_buf(),
                limit: MAX_CONFIG_FILE_BYTES,
            });
        }
        let path = self.scoped_path(requested)?;
        if path.exists() {
            let metadata = std::fs::metadata(&path).map_err(|error| io_error(&path, error))?;
            self.validate_metadata(&path, &metadata, false)?;
        } else {
            let parent = path.parent().ok_or_else(|| ConfigLoadError::UnsafePath {
                root: self.root.clone(),
                path: path.clone(),
            })?;
            let parent = parent
                .canonicalize()
                .map_err(|error| io_error(parent, error))?;
            self.ensure_contained(&parent)?;
            let metadata = std::fs::metadata(&parent).map_err(|error| io_error(&parent, error))?;
            self.validate_metadata(&parent, &metadata, true)?;
        }
        crate::util::write_atomic(&path, content).map_err(|error| io_error(&path, error))?;
        Ok(path)
    }

    fn regular_files(&self, path: &Path) -> Result<Vec<PathBuf>, ConfigLoadError> {
        let canonical = match path.canonicalize() {
            Ok(canonical) => canonical,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                reject_broken_symlink(path)?;
                self.ensure_existing_parent(path)?;
                return Ok(Vec::new());
            }
            Err(error) => return Err(io_error(path, error)),
        };
        self.ensure_contained(&canonical)?;
        let mut files = Vec::new();
        let mut visited = BTreeSet::new();
        self.collect_files(&canonical, 0, &mut visited, &mut files)?;
        Ok(files)
    }

    fn collect_files(
        &self,
        path: &Path,
        depth: usize,
        visited: &mut BTreeSet<PathBuf>,
        files: &mut Vec<PathBuf>,
    ) -> Result<(), ConfigLoadError> {
        if depth > MAX_CONFIG_DEPTH {
            return Err(ConfigLoadError::InvalidFile {
                path: path.to_path_buf(),
                message: format!("configuration directory exceeds depth {MAX_CONFIG_DEPTH}"),
            });
        }
        let metadata = std::fs::metadata(path).map_err(|error| io_error(path, error))?;
        if metadata.is_file() {
            self.validate_metadata(path, &metadata, false)?;
            files.push(path.to_path_buf());
            if files.len() > MAX_CONFIG_FILES {
                return Err(ConfigLoadError::TooManyFiles {
                    root: self.root.clone(),
                    limit: MAX_CONFIG_FILES,
                });
            }
            return Ok(());
        }
        self.validate_metadata(path, &metadata, true)?;
        let canonical = path.canonicalize().map_err(|error| io_error(path, error))?;
        self.ensure_contained(&canonical)?;
        if !visited.insert(canonical.clone()) {
            return Err(ConfigLoadError::InvalidFile {
                path: path.to_path_buf(),
                message: "configuration directory contains a symlink cycle".to_string(),
            });
        }
        let mut entries = std::fs::read_dir(&canonical)
            .map_err(|error| io_error(&canonical, error))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| io_error(&canonical, error))?;
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            // _recursive_file_list (util/__init__.py:648-665).
            if !crate::util::recursive_basename_filter(&name)
                || (crate::util::VCS_DIRS.contains(&name.as_ref()) && entry.path().is_dir())
            {
                continue;
            }
            let child = entry
                .path()
                .canonicalize()
                .map_err(|error| io_error(&entry.path(), error))?;
            self.ensure_contained(&child)?;
            self.collect_files(&child, depth + 1, visited, files)?;
        }
        visited.remove(&canonical);
        Ok(())
    }

    fn read_canonical(&mut self, path: &Path) -> Result<String, ConfigLoadError> {
        self.ensure_contained(path)?;
        let mut file = std::fs::File::open(path).map_err(|error| io_error(path, error))?;
        let metadata = file.metadata().map_err(|error| io_error(path, error))?;
        self.validate_metadata(path, &metadata, false)?;
        self.account(path, metadata.len())?;
        let mut bytes = Vec::with_capacity(metadata.len().min(MAX_CONFIG_FILE_BYTES) as usize);
        file.by_ref()
            .take(MAX_CONFIG_FILE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| io_error(path, error))?;
        if bytes.len() as u64 > MAX_CONFIG_FILE_BYTES {
            return Err(ConfigLoadError::TooLarge {
                path: path.to_path_buf(),
                limit: MAX_CONFIG_FILE_BYTES,
            });
        }
        String::from_utf8(bytes).map_err(|error| ConfigLoadError::InvalidFile {
            path: path.to_path_buf(),
            message: format!("configuration is not UTF-8: {error}"),
        })
    }

    fn validate_metadata(
        &self,
        path: &Path,
        metadata: &std::fs::Metadata,
        directory: bool,
    ) -> Result<(), ConfigLoadError> {
        if metadata.is_dir() != directory || (!directory && !metadata.is_file()) {
            return Err(ConfigLoadError::InvalidFile {
                path: path.to_path_buf(),
                message: if directory {
                    "configuration path is not a directory".to_string()
                } else {
                    "configuration path is not a regular file".to_string()
                },
            });
        }
        if !directory && metadata.len() > MAX_CONFIG_FILE_BYTES {
            return Err(ConfigLoadError::TooLarge {
                path: path.to_path_buf(),
                limit: MAX_CONFIG_FILE_BYTES,
            });
        }
        Ok(())
    }

    fn account(&mut self, path: &Path, bytes: u64) -> Result<(), ConfigLoadError> {
        self.files += 1;
        self.bytes = self.bytes.saturating_add(bytes);
        if self.files > MAX_CONFIG_FILES {
            return Err(ConfigLoadError::TooManyFiles {
                root: self.root.clone(),
                limit: MAX_CONFIG_FILES,
            });
        }
        if self.bytes > MAX_CONFIG_TOTAL_BYTES {
            return Err(ConfigLoadError::TooLarge {
                path: path.to_path_buf(),
                limit: MAX_CONFIG_TOTAL_BYTES,
            });
        }
        Ok(())
    }

    fn ensure_contained(&self, path: &Path) -> Result<(), ConfigLoadError> {
        if path.starts_with(&self.root) {
            Ok(())
        } else {
            Err(ConfigLoadError::UnsafePath {
                root: self.root.clone(),
                path: path.to_path_buf(),
            })
        }
    }

    fn ensure_existing_parent(&self, path: &Path) -> Result<(), ConfigLoadError> {
        validate_lexical_path(path, &self.requested_root)?;
        let mut parent = path;
        loop {
            match parent.canonicalize() {
                Ok(canonical) => return self.ensure_contained(&canonical),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    parent = parent.parent().ok_or_else(|| ConfigLoadError::UnsafePath {
                        root: self.root.clone(),
                        path: path.to_path_buf(),
                    })?;
                }
                Err(error) => return Err(io_error(parent, error)),
            }
        }
    }
}

fn absolute_path(path: &Path) -> Result<PathBuf, ConfigLoadError> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .map_err(|error| io_error(path, error))
    }
}

fn validate_lexical_path(path: &Path, root: &Path) -> Result<(), ConfigLoadError> {
    if !path.starts_with(root)
        || path.strip_prefix(root).is_err()
        || path.strip_prefix(root).is_ok_and(|relative| {
            relative
                .components()
                .any(|part| matches!(part, Component::ParentDir))
        })
    {
        return Err(ConfigLoadError::UnsafePath {
            root: root.to_path_buf(),
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

fn io_error(path: &Path, error: std::io::Error) -> ConfigLoadError {
    ConfigLoadError::Io {
        path: path.to_path_buf(),
        message: error.to_string(),
    }
}

fn reject_broken_symlink(path: &Path) -> Result<(), ConfigLoadError> {
    if std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return Err(ConfigLoadError::InvalidFile {
            path: path.to_path_buf(),
            message: "broken configuration symlink".to_string(),
        });
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SourceQuote {
    None,
    Single,
    Double,
}

fn parse_data_assignments_with_sources(
    reader: &mut RootedReader,
    path: &Path,
    content: &str,
    expand: bool,
    initial: &HashMap<String, String>,
) -> Result<BTreeMap<String, String>, ConfigLoadError> {
    let mut stack = vec![path.to_path_buf()];
    let content = expand_literal_sources(reader, path, content, 0, &mut stack)?;
    parse_data_assignments(path, &content, expand, initial)
}

fn expand_literal_sources(
    reader: &mut RootedReader,
    path: &Path,
    content: &str,
    depth: usize,
    stack: &mut Vec<PathBuf>,
) -> Result<String, ConfigLoadError> {
    if depth > MAX_CONFIG_DEPTH {
        return Err(ConfigLoadError::InvalidFile {
            path: path.to_path_buf(),
            message: format!("source nesting exceeds depth {MAX_CONFIG_DEPTH}"),
        });
    }

    let mut output = String::new();
    let mut local_content = String::new();
    let mut quote = SourceQuote::None;
    for (index, raw_line) in content.split_inclusive('\n').enumerate() {
        if quote == SourceQuote::None
            && let Some(target) = literal_source_target(path, index + 1, raw_line)?
        {
            local_content.push('\n');
            let requested = if target.is_absolute() {
                reader.scoped_path(&target)?
            } else {
                let parent = path.parent().ok_or_else(|| ConfigLoadError::UnsafePath {
                    root: reader.root().to_path_buf(),
                    path: path.to_path_buf(),
                })?;
                reader.scoped_path(&parent.join(target))?
            };
            let (source_path, source_content) =
                reader
                    .read_optional(&requested)?
                    .ok_or_else(|| ConfigLoadError::InvalidValue {
                        path: requested,
                        line: 0,
                        message: "source directive references a missing file".to_string(),
                    })?;
            if stack.contains(&source_path) {
                let mut cycle = stack.clone();
                cycle.push(source_path.clone());
                return Err(ConfigLoadError::InvalidFile {
                    path: source_path,
                    message: format!(
                        "source cycle: {}",
                        cycle
                            .iter()
                            .map(|entry| entry.display().to_string())
                            .collect::<Vec<_>>()
                            .join(" -> ")
                    ),
                });
            }
            stack.push(source_path.clone());
            let sourced =
                expand_literal_sources(reader, &source_path, &source_content, depth + 1, stack)?;
            stack.pop();
            output.push_str(&sourced);
            if !sourced.ends_with('\n') {
                output.push('\n');
            }
            continue;
        }

        local_content.push_str(raw_line);
        output.push_str(raw_line);
        update_source_quote(raw_line, &mut quote);
    }
    validate_shell_free(path, &local_content)?;
    Ok(output)
}

fn literal_source_target(
    path: &Path,
    line: usize,
    raw_line: &str,
) -> Result<Option<PathBuf>, ConfigLoadError> {
    let statement = strip_unquoted_comment(raw_line).trim();
    let is_source = statement == "source"
        || statement
            .strip_prefix("source")
            .is_some_and(|rest| rest.starts_with(char::is_whitespace));
    if !is_source {
        return Ok(None);
    }
    if statement
        .chars()
        .any(|value| matches!(value, '$' | '`' | ';' | '&' | '|' | '<' | '>' | '(' | ')'))
    {
        return Err(ConfigLoadError::UnsupportedSyntax {
            path: path.to_path_buf(),
            line,
            column: 1,
            syntax: "non-literal source directive".to_string(),
        });
    }
    let fields = shell_words::split(statement).map_err(|error| ConfigLoadError::InvalidValue {
        path: path.to_path_buf(),
        line,
        message: format!("invalid source directive: {error}"),
    })?;
    if fields.len() != 2 || fields[0] != "source" {
        return Err(ConfigLoadError::InvalidValue {
            path: path.to_path_buf(),
            line,
            message: "source directive requires exactly one literal path".to_string(),
        });
    }
    let target = &fields[1];
    if target.is_empty() || target.len() > 4096 || target.chars().any(char::is_control) {
        return Err(ConfigLoadError::InvalidValue {
            path: path.to_path_buf(),
            line,
            message: "invalid source path".to_string(),
        });
    }
    Ok(Some(PathBuf::from(target)))
}

fn strip_unquoted_comment(value: &str) -> &str {
    let mut quote = SourceQuote::None;
    let mut escaped = false;
    for (index, current) in value.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if current == '\\' && quote != SourceQuote::Single {
            escaped = true;
            continue;
        }
        if current == '\'' && quote != SourceQuote::Double {
            quote = if quote == SourceQuote::Single {
                SourceQuote::None
            } else {
                SourceQuote::Single
            };
            continue;
        }
        if current == '"' && quote != SourceQuote::Single {
            quote = if quote == SourceQuote::Double {
                SourceQuote::None
            } else {
                SourceQuote::Double
            };
            continue;
        }
        if current == '#' && quote == SourceQuote::None {
            return &value[..index];
        }
    }
    value
}

fn update_source_quote(value: &str, quote: &mut SourceQuote) {
    let mut escaped = false;
    for current in value.chars() {
        if current == '\n' {
            escaped = false;
            continue;
        }
        if escaped {
            escaped = false;
            continue;
        }
        if current == '\\' && *quote != SourceQuote::Single {
            escaped = true;
        } else if current == '\'' && *quote != SourceQuote::Double {
            *quote = if *quote == SourceQuote::Single {
                SourceQuote::None
            } else {
                SourceQuote::Single
            };
        } else if current == '"' && *quote != SourceQuote::Single {
            *quote = if *quote == SourceQuote::Double {
                SourceQuote::None
            } else {
                SourceQuote::Double
            };
        } else if current == '#' && *quote == SourceQuote::None {
            break;
        }
    }
}

fn parse_data_assignments(
    path: &Path,
    content: &str,
    expand: bool,
    initial: &HashMap<String, String>,
) -> Result<BTreeMap<String, String>, ConfigLoadError> {
    validate_shell_free(path, content)?;
    getconfig(content, expand, initial)
        .map(|values| values.into_iter().collect())
        .map_err(|error| ConfigLoadError::Parse {
            path: path.to_path_buf(),
            error,
        })
}

fn validate_shell_free(path: &Path, content: &str) -> Result<(), ConfigLoadError> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Quote {
        None,
        Single,
        Double,
    }

    let chars: Vec<char> = content.chars().collect();
    let (mut line, mut column, mut index) = (1, 1, 0);
    let mut quote = Quote::None;
    while index < chars.len() {
        let current = chars[index];
        if current == '\n' {
            line += 1;
            column = 1;
            index += 1;
            continue;
        }
        if quote == Quote::None && current == '#' {
            while index < chars.len() && chars[index] != '\n' {
                index += 1;
            }
            continue;
        }
        if current == '\\' && quote != Quote::Single {
            index += 1;
            column += 1;
            if index < chars.len() {
                index += 1;
                column += 1;
            }
            continue;
        }
        if current == '\'' && quote != Quote::Double {
            quote = if quote == Quote::Single {
                Quote::None
            } else {
                Quote::Single
            };
            index += 1;
            column += 1;
            continue;
        }
        if current == '"' && quote != Quote::Single {
            quote = if quote == Quote::Double {
                Quote::None
            } else {
                Quote::Double
            };
            index += 1;
            column += 1;
            continue;
        }
        let executable = quote != Quote::Single
            && (current == '`'
                || (current == '$' && chars.get(index + 1) == Some(&'('))
                || (quote == Quote::None && matches!(current, ';' | '&' | '|' | '<' | '>')));
        if executable {
            return Err(ConfigLoadError::UnsupportedSyntax {
                path: path.to_path_buf(),
                line,
                column,
                syntax: match current {
                    '$' => "command substitution".to_string(),
                    '`' => "backtick substitution".to_string(),
                    other => format!("{other:?}"),
                },
            });
        }
        if current == '$' && chars.get(index + 1) == Some(&'{') && quote != Quote::Single {
            let Some(end) = chars[index + 2..].iter().position(|item| *item == '}') else {
                return Err(ConfigLoadError::Parse {
                    path: path.to_path_buf(),
                    error: ParseError("bad substitution".to_string()),
                });
            };
            let name: String = chars[index + 2..index + 2 + end].iter().collect();
            if name.is_empty() || !name.chars().all(is_word_char) {
                return Err(ConfigLoadError::UnsupportedSyntax {
                    path: path.to_path_buf(),
                    line,
                    column,
                    syntax: "parameter expansion".to_string(),
                });
            }
        }
        if current.is_control() && !matches!(current, '\t' | '\r') {
            return Err(ConfigLoadError::InvalidValue {
                path: path.to_path_buf(),
                line,
                message: "configuration contains a control character".to_string(),
            });
        }
        index += 1;
        column += 1;
    }
    Ok(())
}

/// Effective `make.globals` + profile `make.defaults` + `make.conf` values.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VariableConfig {
    pub values: BTreeMap<String, String>,
    /// The `make.conf` files alone: Portage's "conf" configdict, the layer
    /// `config.regenerate` stacks USE and the USE_EXPAND variables in after
    /// the profile's "defaults" layer.
    pub conf_values: BTreeMap<String, String>,
    incrementals: BTreeSet<String>,
}

impl VariableConfig {
    /// [`Self::load_with_roots`] for a config root that is also ROOT, with
    /// no EPREFIX.
    pub fn load(
        config_root: impl AsRef<Path>,
        profiles: &[PathBuf],
    ) -> Result<Self, ConfigLoadError> {
        Self::load_with_roots(&PortageRoots::rooted(config_root.as_ref()), profiles)
    }

    /// Loads the variables of `roots.config_root`, expanding the root
    /// variables to `roots`' values (config.py:457-464).
    pub fn load_with_roots(
        roots: &PortageRoots,
        profiles: &[PathBuf],
    ) -> Result<Self, ConfigLoadError> {
        let config_root: &Path = &roots.config_root;
        if profiles.len() > MAX_PROFILES {
            return Err(ConfigLoadError::InvalidFile {
                path: config_root.to_path_buf(),
                message: format!("profile stack exceeds {MAX_PROFILES} entries"),
            });
        }
        let mut reader = RootedReader::new(config_root)?;
        let mut expansion = HashMap::new();
        let mut layers = Vec::<BTreeMap<String, String>>::new();

        let profile_env_path = reader.root().join("etc/profile.env");
        let mut profile_env =
            if let Some((path, content)) = reader.read_optional(&profile_env_path)? {
                let parsed = parse_data_assignments_with_sources(
                    &mut reader,
                    &path,
                    &content,
                    false,
                    &HashMap::new(),
                )?;
                expansion.extend(
                    parsed
                        .iter()
                        .map(|(key, value)| (key.clone(), value.clone())),
                );
                Some(parsed)
            } else {
                None
            };
        expansion.extend(root_expansion(roots));

        let globals = reader.root().join("usr/share/portage/config/make.globals");
        if let Some((path, content)) = reader.read_optional(&globals)? {
            push_variable_layer(
                &mut reader,
                &path,
                &content,
                &mut expansion,
                &mut layers,
                None,
            )?;
        }

        for profile in profiles {
            let profile = rooted_profile(&reader, profile)?;
            let boundary = profile_boundary(&profile);
            let mut profile_reader = RootedReader::new(&boundary)?;
            let make_defaults = profile.join("make.defaults");
            for (path, content) in profile_reader.read_recursive(&make_defaults)? {
                expansion.remove("USE");
                push_variable_layer(
                    &mut profile_reader,
                    &path,
                    &content,
                    &mut expansion,
                    &mut layers,
                    None,
                )?;
            }
        }

        let profile_only = stacked_layer_tokens(&layers, "PROFILE_ONLY_VARIABLES");
        if let Some(profile_env) = &mut profile_env {
            profile_env.retain(|name, _| {
                !profile_only.contains(name)
                    && (name == "CONFIG_PROTECT"
                        || !PACKAGE_ENV_INTERNAL_VARIABLES.contains(&name.as_str()))
            });
        }
        if let Some(profile_env) = profile_env {
            layers.insert(0, profile_env);
        }
        let conf_start = layers.len();
        for relative in ["etc/make.conf", "etc/portage/make.conf"] {
            for (path, content) in reader.read_recursive(reader.root().join(relative))? {
                push_variable_layer(
                    &mut reader,
                    &path,
                    &content,
                    &mut expansion,
                    &mut layers,
                    Some(&profile_only),
                )?;
            }
        }

        let mut incrementals: BTreeSet<String> = INCREMENTAL_VARIABLES
            .iter()
            .map(|value| (*value).to_string())
            .collect();
        for key in ["USE_EXPAND", "USE_EXPAND_UNPREFIXED"] {
            let values = layers
                .iter()
                .filter_map(|layer| layer.get(key))
                .map(|value| value.split_whitespace().map(str::to_string).collect())
                .collect::<Vec<Vec<String>>>();
            incrementals.extend(stack_lists(&values, true));
        }
        let merge = |layers: &[BTreeMap<String, String>]| {
            let mut values = BTreeMap::new();
            for layer in layers {
                for (key, value) in layer {
                    if incrementals.contains(key) && values.contains_key(key) {
                        values
                            .entry(key.clone())
                            .and_modify(|current: &mut String| {
                                current.push(' ');
                                current.push_str(value);
                            });
                    } else {
                        values.insert(key.clone(), value.clone());
                    }
                }
            }
            values
        };
        let values = merge(&layers);
        let conf_values = merge(&layers[conf_start..]);
        Ok(Self {
            values,
            conf_values,
            incrementals,
        })
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.values.get(name).map(String::as_str)
    }

    pub fn is_incremental(&self, name: &str) -> bool {
        self.incrementals.contains(name)
    }

    pub fn tokens(&self, name: &str) -> Vec<String> {
        self.get(name).map_or_else(Vec::new, |value| {
            stack_lists(
                &[value.split_whitespace().map(str::to_string).collect()],
                true,
            )
        })
    }
}

fn push_variable_layer(
    reader: &mut RootedReader,
    path: &Path,
    content: &str,
    expansion: &mut HashMap<String, String>,
    layers: &mut Vec<BTreeMap<String, String>>,
    non_user: Option<&BTreeSet<String>>,
) -> Result<(), ConfigLoadError> {
    let mut parsed = parse_data_assignments_with_sources(reader, path, content, true, expansion)?;
    if let Some(non_user) = non_user {
        parsed.retain(|name, _| !name.starts_with("__") && !non_user.contains(name));
    }
    expansion.extend(
        parsed
            .iter()
            .map(|(key, value)| (key.clone(), value.clone())),
    );
    layers.push(parsed);
    Ok(())
}

fn stacked_layer_tokens(layers: &[BTreeMap<String, String>], name: &str) -> BTreeSet<String> {
    let values = layers
        .iter()
        .filter_map(|layer| layer.get(name))
        .map(|value| value.split_whitespace().map(str::to_string).collect())
        .collect::<Vec<Vec<String>>>();
    stack_lists(&values, true).into_iter().collect()
}

/// The roots a config is loaded for, as Portage's LocationsManager derives
/// them (portage/package/ebuild/_config/LocationsManager.py): the config
/// root, `ROOT` (settings["ROOT"], the target root, "/" unless `--root` or
/// `ROOT` says otherwise) and `EPREFIX` (PORTAGE_OVERRIDE_EPREFIX). The
/// harness runs emerge with PORTAGE_OVERRIDE_EPREFIX=<tree>, so ROOT is "/"
/// while EROOT is the tree: the two must never be confused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortageRoots {
    pub config_root: PathBuf,
    pub target_root: PathBuf,
    pub eprefix: String,
}

impl PortageRoots {
    /// A root with no EPREFIX that is both the config root and ROOT.
    pub fn rooted(root: &Path) -> Self {
        Self {
            config_root: root.to_path_buf(),
            target_root: root.to_path_buf(),
            eprefix: String::new(),
        }
    }

    /// `normalize_path(...).rstrip(os.sep) + os.sep` (LocationsManager.py:
    /// 80-83, :383-386).
    fn with_slash(path: &Path) -> String {
        format!("{}/", path.to_string_lossy().trim_end_matches('/'))
    }

    /// settings["ROOT"], ending with a slash (LocationsManager.py:381-386).
    pub fn root(&self) -> String {
        Self::with_slash(&self.target_root)
    }

    /// settings["EROOT"]: `target_root.rstrip(os.sep) + eprefix + os.sep`
    /// (LocationsManager.py:402).
    pub fn eroot(&self) -> String {
        format!(
            "{}{}/",
            self.target_root.to_string_lossy().trim_end_matches('/'),
            self.eprefix
        )
    }

    /// settings["PORTAGE_CONFIGROOT"] (LocationsManager.py:80-83).
    pub fn config_root(&self) -> String {
        Self::with_slash(&self.config_root)
    }

    /// settings["BROOT"]: `portage.const.EPREFIX`, which
    /// PORTAGE_OVERRIDE_EPREFIX sets (LocationsManager.py:97-99).
    pub fn broot(&self) -> String {
        self.eprefix.clone()
    }

    /// settings["SYSROOT"]: "/" when no sysroot is given
    /// (LocationsManager.py:89-90); diverge takes no SYSROOT.
    pub fn sysroot(&self) -> String {
        "/".to_string()
    }

    /// settings["ESYSROOT"] (LocationsManager.py:406-411): with SYSROOT "/",
    /// `sysroot.rstrip(os.sep) + eprefix + os.sep` when ROOT is "/" too,
    /// else `broot + os.sep`.
    pub fn esysroot(&self) -> String {
        let sysroot = self.sysroot();
        if sysroot == self.root() {
            format!("{}{}/", sysroot.trim_end_matches('/'), self.eprefix)
        } else {
            format!("{}/", self.broot())
        }
    }
}

/// The root variables config.__init__ puts in the expand map make.globals,
/// make.defaults and make.conf are read with (config.py:457-464):
/// BROOT, EPREFIX, EROOT, ESYSROOT, PORTAGE_CONFIGROOT, ROOT and SYSROOT.
///
/// EPREFIX stays empty here: diverge reads the make.globals paths written
/// as `${EPREFIX}/var/...` (PKGDIR, DISTDIR, PORTAGE_TMPDIR, ...) relative
/// to its config root and roots them itself, so they name the same
/// directories as Portage's `<EPREFIX>/var/...`.
fn root_expansion(roots: &PortageRoots) -> HashMap<String, String> {
    HashMap::from([
        ("BROOT".to_string(), roots.broot()),
        ("EPREFIX".to_string(), String::new()),
        ("EROOT".to_string(), roots.eroot()),
        ("ESYSROOT".to_string(), roots.esysroot()),
        ("PORTAGE_CONFIGROOT".to_string(), roots.config_root()),
        ("ROOT".to_string(), roots.root()),
        ("SYSROOT".to_string(), roots.sysroot()),
    ])
}

fn profile_boundary(profile: &Path) -> PathBuf {
    profile
        .ancestors()
        .find(|ancestor| ancestor.file_name().is_some_and(|name| name == "profiles"))
        .and_then(Path::parent)
        .unwrap_or(profile)
        .to_path_buf()
}

// ---------------------------------------------------------------------------
// repos.conf
// ---------------------------------------------------------------------------

/// One resolved repository configuration. `masters` distinguishes an explicit
/// empty list from Portage's implicit-main-repository fallback via
/// `masters_explicit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ForcedRepositoryOption {
    Aliases,
    EclassOverrides,
    Masters,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepositorySyncConfig {
    pub sync_type: Option<String>,
    pub sync_uri: Option<String>,
    pub auto_sync: bool,
    pub options: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfiguredRepository {
    pub name: String,
    pub location: PathBuf,
    pub priority: Option<i32>,
    pub aliases: Vec<String>,
    pub force: BTreeSet<ForcedRepositoryOption>,
    pub masters: Vec<String>,
    pub masters_explicit: bool,
    pub eclass_overrides: Vec<String>,
    pub eclass_order: Vec<String>,
    pub sync: RepositorySyncConfig,
    pub options: BTreeMap<String, String>,
}

/// Priority-ordered repositories parsed from global and user `repos.conf`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepositoryConfigSet {
    pub main_repository: Option<String>,
    repositories: Vec<ConfiguredRepository>,
    aliases: BTreeMap<String, String>,
}

impl RepositoryConfigSet {
    pub fn load(
        config_root: impl AsRef<Path>,
        variables: &VariableConfig,
    ) -> Result<Self, ConfigLoadError> {
        let mut reader = RootedReader::new(config_root.as_ref())?;
        let mut ini = IniConfig::default();
        for relative in [
            "usr/share/portage/config/repos.conf",
            "etc/portage/repos.conf",
        ] {
            for (path, content) in reader.read_recursive(reader.root().join(relative))? {
                ini.parse_file(&path, &content)?;
            }
        }

        let defaults = materialize_ini_values(
            &ini.defaults,
            &ini.defaults,
            &root_ini_defaults(reader.root()),
        )?;
        let main_repository = defaults
            .get("main-repo")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let mut repositories = Vec::new();
        for (name, section) in ini.sections {
            validate_repository_name(&name, Path::new("repos.conf"), 0)?;
            let mut raw = ini.defaults.clone();
            raw.extend(section);
            let options = materialize_ini_values(&raw, &raw, &root_ini_defaults(reader.root()))?;
            let location = options
                .get("location")
                .map(|value| value.trim())
                .filter(|value| !value.is_empty())
                .ok_or_else(|| ConfigLoadError::InvalidValue {
                    path: reader.root().join("etc/portage/repos.conf"),
                    line: 0,
                    message: format!("repository [{name}] is missing location"),
                })?;
            let location = reader.scoped_path(Path::new(location))?;
            let layout = load_layout_options(&location)?;
            let aliases = stack_lists(
                &[
                    layout
                        .get("aliases")
                        .map_or_else(Vec::new, |value| split_names(value)),
                    options
                        .get("aliases")
                        .map_or_else(Vec::new, |value| split_names(value)),
                ],
                true,
            );
            for alias in &aliases {
                validate_repository_name(alias, &reader.root().join("etc/portage/repos.conf"), 0)?;
            }
            let force = parse_forced_repository_options(
                options.get("force").map(String::as_str).unwrap_or_default(),
                reader.root(),
                &name,
            )?;
            let sync = parse_repository_sync(&options, reader.root(), &name)?;
            let masters_explicit =
                options.contains_key("masters") || layout.contains_key("masters");
            let masters = options
                .get("masters")
                .or_else(|| layout.get("masters"))
                .map_or_else(Vec::new, |value| split_names(value));
            let eclass_overrides = options
                .get("eclass-overrides")
                .map_or_else(Vec::new, |value| split_names(value));
            let priority = options
                .get("priority")
                .map(|value| {
                    value
                        .trim()
                        .parse::<i32>()
                        .map_err(|_| ConfigLoadError::InvalidValue {
                            path: reader.root().join("etc/portage/repos.conf"),
                            line: 0,
                            message: format!("invalid priority {value:?} for repository [{name}]"),
                        })
                })
                .transpose()?;
            repositories.push(ConfiguredRepository {
                name,
                location,
                priority,
                aliases,
                force,
                masters,
                masters_explicit,
                eclass_overrides,
                eclass_order: Vec::new(),
                sync,
                options,
            });
        }

        if let Some(main) = &main_repository
            && !repositories
                .iter()
                .any(|repository| &repository.name == main)
        {
            return Err(ConfigLoadError::InvalidValue {
                path: reader.root().join("etc/portage/repos.conf"),
                line: 0,
                message: format!("main-repo references unknown repository {main:?}"),
            });
        }
        if main_repository.is_none()
            && let Some(portdir) = variables.get("PORTDIR")
            && let Ok(location) = reader.scoped_path(Path::new(portdir))
            && let Some(repository) = repositories
                .iter()
                .find(|repository| repository.location == location)
        {
            return finalize_repositories(Some(repository.name.clone()), repositories, &reader);
        }
        finalize_repositories(main_repository, repositories, &reader)
    }

    pub fn get(&self, name: &str) -> Option<&ConfiguredRepository> {
        self.repositories
            .iter()
            .find(|repository| repository.name == name)
            .or_else(|| {
                let canonical = self.aliases.get(name)?;
                self.repositories
                    .iter()
                    .find(|repository| &repository.name == canonical)
            })
    }

    pub fn canonical_name<'a>(&'a self, name: &'a str) -> Option<&'a str> {
        self.repositories
            .iter()
            .any(|repository| repository.name == name)
            .then_some(name)
            .or_else(|| self.aliases.get(name).map(String::as_str))
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &ConfiguredRepository> {
        self.repositories.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.repositories.is_empty()
    }
}

fn finalize_repositories(
    main_repository: Option<String>,
    mut repositories: Vec<ConfiguredRepository>,
    reader: &RootedReader,
) -> Result<RepositoryConfigSet, ConfigLoadError> {
    let names: BTreeSet<String> = repositories
        .iter()
        .map(|repository| repository.name.clone())
        .collect();
    for repository in &mut repositories {
        if !repository.masters_explicit
            && main_repository
                .as_ref()
                .is_some_and(|main| main != &repository.name)
        {
            repository
                .masters
                .push(main_repository.as_ref().expect("checked").clone());
        }
        for name in repository
            .masters
            .iter()
            .chain(&repository.eclass_overrides)
        {
            if !names.contains(name) {
                return Err(ConfigLoadError::InvalidValue {
                    path: reader.root().join("etc/portage/repos.conf"),
                    line: 0,
                    message: format!(
                        "repository [{}] references unknown repository {name:?}",
                        repository.name
                    ),
                });
            }
        }
    }
    reject_master_cycles(&repositories, reader.root())?;

    let locations: BTreeMap<String, PathBuf> = repositories
        .iter()
        .map(|repository| (repository.name.clone(), repository.location.clone()))
        .collect();
    for repository in &mut repositories {
        let mut order = repository.masters.clone();
        if !order.contains(&repository.name) {
            order.push(repository.name.clone());
        }
        order.extend(repository.eclass_overrides.iter().cloned());
        let mut seen = BTreeSet::new();
        repository.eclass_order = order
            .into_iter()
            .filter(|name| seen.insert(name.clone()))
            .collect();
        debug_assert!(
            repository
                .eclass_order
                .iter()
                .all(|name| locations.contains_key(name))
        );
        if repository.priority.is_none()
            && main_repository
                .as_ref()
                .is_some_and(|main| main == &repository.name)
        {
            repository.priority = Some(-1000);
        }
    }
    let real_names: BTreeSet<&str> = repositories
        .iter()
        .map(|repository| repository.name.as_str())
        .collect();
    let mut aliases = BTreeMap::new();
    for repository in &repositories {
        for alias in &repository.aliases {
            if real_names.contains(alias.as_str()) {
                continue;
            }
            aliases
                .entry(alias.clone())
                .or_insert_with(|| repository.name.clone());
        }
    }
    repositories.sort_by(|left, right| {
        left.priority
            .unwrap_or(0)
            .cmp(&right.priority.unwrap_or(0))
            .then_with(|| left.name.cmp(&right.name))
    });
    Ok(RepositoryConfigSet {
        main_repository,
        repositories,
        aliases,
    })
}

fn reject_master_cycles(
    repositories: &[ConfiguredRepository],
    root: &Path,
) -> Result<(), ConfigLoadError> {
    let masters: BTreeMap<&str, &[String]> = repositories
        .iter()
        .map(|repository| (repository.name.as_str(), repository.masters.as_slice()))
        .collect();
    fn visit<'a>(
        name: &'a str,
        masters: &BTreeMap<&'a str, &'a [String]>,
        visiting: &mut Vec<&'a str>,
        done: &mut BTreeSet<&'a str>,
        root: &Path,
    ) -> Result<(), ConfigLoadError> {
        if done.contains(name) {
            return Ok(());
        }
        if let Some(index) = visiting.iter().position(|value| *value == name) {
            let mut cycle = visiting[index..].to_vec();
            cycle.push(name);
            return Err(ConfigLoadError::InvalidValue {
                path: root.join("etc/portage/repos.conf"),
                line: 0,
                message: format!("repository master cycle: {}", cycle.join(" -> ")),
            });
        }
        visiting.push(name);
        for master in masters.get(name).copied().unwrap_or_default() {
            visit(master, masters, visiting, done, root)?;
        }
        visiting.pop();
        done.insert(name);
        Ok(())
    }
    let mut done = BTreeSet::new();
    for name in masters.keys().copied() {
        visit(name, &masters, &mut Vec::new(), &mut done, root)?;
    }
    Ok(())
}

fn load_layout_options(location: &Path) -> Result<BTreeMap<String, String>, ConfigLoadError> {
    if !location.is_dir() {
        return Ok(BTreeMap::new());
    }
    let mut reader = RootedReader::new(location)?;
    let path = reader.root().join("metadata/layout.conf");
    let Some((path, content)) = reader.read_optional(path)? else {
        return Ok(BTreeMap::new());
    };
    parse_key_value_file(&path, &content)
}

fn parse_key_value_file(
    path: &Path,
    content: &str,
) -> Result<BTreeMap<String, String>, ConfigLoadError> {
    let mut values = BTreeMap::new();
    for (index, raw) in content.lines().enumerate() {
        let line = raw.split_once('#').map_or(raw, |(line, _)| line).trim();
        if line.is_empty() {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(ConfigLoadError::InvalidValue {
                path: path.to_path_buf(),
                line: index + 1,
                message: "expected key = value".to_string(),
            });
        };
        let key = key.trim().to_ascii_lowercase();
        if key.is_empty() {
            return Err(ConfigLoadError::InvalidValue {
                path: path.to_path_buf(),
                line: index + 1,
                message: "empty key".to_string(),
            });
        }
        values.insert(key, value.trim().to_string());
    }
    Ok(values)
}

fn split_names(value: &str) -> Vec<String> {
    let mut names = Vec::new();
    for name in value.split_whitespace() {
        if !names.iter().any(|current| current == name) {
            names.push(name.to_string());
        }
    }
    names
}

fn parse_forced_repository_options(
    value: &str,
    root: &Path,
    repository: &str,
) -> Result<BTreeSet<ForcedRepositoryOption>, ConfigLoadError> {
    value
        .split_whitespace()
        .map(|option| match option {
            "aliases" => Ok(ForcedRepositoryOption::Aliases),
            "eclass-overrides" => Ok(ForcedRepositoryOption::EclassOverrides),
            "masters" => Ok(ForcedRepositoryOption::Masters),
            _ => Err(ConfigLoadError::InvalidValue {
                path: root.join("etc/portage/repos.conf"),
                line: 0,
                message: format!("invalid force option {option:?} for repository [{repository}]"),
            }),
        })
        .collect()
}

fn parse_repository_sync(
    options: &BTreeMap<String, String>,
    root: &Path,
    repository: &str,
) -> Result<RepositorySyncConfig, ConfigLoadError> {
    let sync_type = trimmed_option(options, "sync-type");
    let sync_uri = trimmed_option(options, "sync-uri");
    if sync_type.is_some() != sync_uri.is_some() {
        return Err(ConfigLoadError::InvalidValue {
            path: root.join("etc/portage/repos.conf"),
            line: 0,
            message: format!(
                "repository [{repository}] must specify sync-type and sync-uri together"
            ),
        });
    }
    let auto_sync = match options
        .get("auto-sync")
        .map(|value| value.trim().to_ascii_lowercase())
        .as_deref()
        .unwrap_or("yes")
    {
        "yes" | "true" => true,
        "no" | "false" => false,
        value => {
            return Err(ConfigLoadError::InvalidValue {
                path: root.join("etc/portage/repos.conf"),
                line: 0,
                message: format!("invalid auto-sync value {value:?} for repository [{repository}]"),
            });
        }
    };
    let module_options = options
        .iter()
        .filter(|(name, _)| {
            name.starts_with("sync-") && !matches!(name.as_str(), "sync-type" | "sync-uri")
        })
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    Ok(RepositorySyncConfig {
        sync_type,
        sync_uri,
        auto_sync,
        options: module_options,
    })
}

fn trimmed_option(options: &BTreeMap<String, String>, name: &str) -> Option<String> {
    options
        .get(name)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn validate_repository_name(name: &str, path: &Path, line: usize) -> Result<(), ConfigLoadError> {
    if name.is_empty()
        || name.len() > 128
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'+' | b'.' | b'-'))
    {
        return Err(ConfigLoadError::InvalidValue {
            path: path.to_path_buf(),
            line,
            message: format!("invalid repository name {name:?}"),
        });
    }
    Ok(())
}

#[derive(Default)]
pub(crate) struct IniConfig {
    defaults: BTreeMap<String, String>,
    sections: BTreeMap<String, BTreeMap<String, String>>,
}

struct PendingIniOption {
    section: Option<String>,
    key: String,
    value: String,
    indent: usize,
}

impl IniConfig {
    pub(crate) fn sections(&self) -> &BTreeMap<String, BTreeMap<String, String>> {
        &self.sections
    }

    pub(crate) fn defaults(&self) -> &BTreeMap<String, String> {
        &self.defaults
    }

    pub(crate) fn parse_file(&mut self, path: &Path, content: &str) -> Result<(), ConfigLoadError> {
        let mut section = None::<String>;
        let mut saw_section = false;
        let mut sections_seen = BTreeSet::new();
        let mut options_seen = BTreeSet::<(Option<String>, String)>::new();
        let mut pending = None::<PendingIniOption>;
        for (index, raw) in content.lines().enumerate() {
            let line_number = index + 1;
            let line = raw.trim();
            if line.is_empty() {
                if let Some(option) = &mut pending {
                    option.value.push('\n');
                }
                continue;
            }
            if line.starts_with(['#', ';']) {
                continue;
            }
            let indent = raw
                .chars()
                .take_while(|value| value.is_whitespace())
                .count();
            if let Some(option) = &mut pending
                && indent > option.indent
            {
                if !option.value.ends_with('\n') {
                    option.value.push('\n');
                }
                option.value.push_str(line);
                continue;
            }
            if let Some(option) = pending.take() {
                self.insert_option(option);
            }
            if line.starts_with('[') {
                let name = line
                    .strip_prefix('[')
                    .and_then(|value| value.strip_suffix(']'))
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| ConfigLoadError::InvalidValue {
                        path: path.to_path_buf(),
                        line: line_number,
                        message: "invalid section header".to_string(),
                    })?;
                if !sections_seen.insert(name.to_string()) {
                    return Err(ConfigLoadError::InvalidValue {
                        path: path.to_path_buf(),
                        line: line_number,
                        message: format!("duplicate section [{name}]"),
                    });
                }
                saw_section = true;
                section = (name != "DEFAULT").then(|| name.to_string());
                if let Some(name) = &section {
                    self.sections.entry(name.clone()).or_default();
                }
                continue;
            }
            if !saw_section {
                return Err(ConfigLoadError::InvalidValue {
                    path: path.to_path_buf(),
                    line: line_number,
                    message: "repos.conf option appears before a section".to_string(),
                });
            }
            let Some((key, value)) = line.split_once(['=', ':']) else {
                return Err(ConfigLoadError::InvalidValue {
                    path: path.to_path_buf(),
                    line: line_number,
                    message: "expected option = value".to_string(),
                });
            };
            let key = key.trim().to_ascii_lowercase();
            if key.is_empty() || !options_seen.insert((section.clone(), key.clone())) {
                return Err(ConfigLoadError::InvalidValue {
                    path: path.to_path_buf(),
                    line: line_number,
                    message: format!("invalid or duplicate option {key:?}"),
                });
            }
            pending = Some(PendingIniOption {
                section: section.clone(),
                key,
                value: value.trim().to_string(),
                indent,
            });
        }
        if let Some(option) = pending {
            self.insert_option(option);
        }
        Ok(())
    }

    fn insert_option(&mut self, mut option: PendingIniOption) {
        option.value.truncate(option.value.trim_end().len());
        if let Some(section) = option.section {
            self.sections
                .entry(section)
                .or_default()
                .insert(option.key, option.value);
        } else {
            self.defaults.insert(option.key, option.value);
        }
    }
}

fn root_ini_defaults(root: &Path) -> BTreeMap<String, String> {
    let value = root.to_string_lossy().into_owned();
    BTreeMap::from([
        ("eprefix".to_string(), String::new()),
        ("eroot".to_string(), value.clone()),
        ("portage_configroot".to_string(), value.clone()),
        ("root".to_string(), value),
    ])
}

pub(crate) fn materialize_ini_values(
    values: &BTreeMap<String, String>,
    scope: &BTreeMap<String, String>,
    builtins: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, ConfigLoadError> {
    values
        .iter()
        .map(|(key, value)| {
            interpolate_ini(value, scope, builtins, &mut Vec::new())
                .map(|value| (key.clone(), value))
        })
        .collect()
}

fn interpolate_ini(
    value: &str,
    scope: &BTreeMap<String, String>,
    builtins: &BTreeMap<String, String>,
    stack: &mut Vec<String>,
) -> Result<String, ConfigLoadError> {
    if stack.len() > 16 {
        return Err(ConfigLoadError::InvalidValue {
            path: PathBuf::from("repos.conf"),
            line: 0,
            message: "repos.conf interpolation exceeds depth 16".to_string(),
        });
    }
    let mut output = String::new();
    let mut rest = value;
    while let Some(index) = rest.find('%') {
        output.push_str(&rest[..index]);
        rest = &rest[index + 1..];
        if let Some(tail) = rest.strip_prefix('%') {
            output.push('%');
            rest = tail;
            continue;
        }
        let Some(tail) = rest.strip_prefix('(') else {
            return Err(invalid_interpolation(value));
        };
        let Some(end) = tail.find(")s") else {
            return Err(invalid_interpolation(value));
        };
        let key = tail[..end].to_ascii_lowercase();
        if stack.contains(&key) {
            return Err(ConfigLoadError::InvalidValue {
                path: PathBuf::from("repos.conf"),
                line: 0,
                message: format!("repos.conf interpolation cycle through {key:?}"),
            });
        }
        let replacement = scope
            .get(&key)
            .or_else(|| builtins.get(&key))
            .ok_or_else(|| ConfigLoadError::InvalidValue {
                path: PathBuf::from("repos.conf"),
                line: 0,
                message: format!("unknown repos.conf interpolation key {key:?}"),
            })?;
        stack.push(key);
        output.push_str(&interpolate_ini(replacement, scope, builtins, stack)?);
        stack.pop();
        rest = &tail[end + 2..];
    }
    output.push_str(rest);
    Ok(output)
}

fn invalid_interpolation(value: &str) -> ConfigLoadError {
    ConfigLoadError::InvalidValue {
        path: PathBuf::from("repos.conf"),
        line: 0,
        message: format!("invalid repos.conf interpolation in {value:?}"),
    }
}

// ---------------------------------------------------------------------------
// package.env and profile bashrc metadata
// ---------------------------------------------------------------------------

const PACKAGE_FILE_ATOM_OPTIONS: AtomParseOptions = AtomParseOptions {
    allow_wildcard: true,
    allow_repo: true,
};

/// Package atom mapped to one or more names under `/etc/portage/env`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageEnvRule {
    pub atom: Atom,
    pub files: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EnvSnippet {
    path: PathBuf,
    content: String,
}

/// Validated package.env rules and their data-only env snippets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageEnvironment {
    pub rules: Vec<PackageEnvRule>,
    snippets: BTreeMap<String, EnvSnippet>,
    protected_variables: BTreeSet<String>,
    incrementals: BTreeSet<String>,
}

impl Default for PackageEnvironment {
    fn default() -> Self {
        Self {
            rules: Vec::new(),
            snippets: BTreeMap::new(),
            protected_variables: package_env_protected_variables(),
            incrementals: INCREMENTAL_VARIABLES
                .iter()
                .map(|value| (*value).to_string())
                .collect(),
        }
    }
}

impl PackageEnvironment {
    pub fn load(config_root: impl AsRef<Path>) -> Result<Self, ConfigLoadError> {
        Self::load_with_policy(config_root, BTreeSet::new(), None)
    }

    pub fn load_with_variables(
        config_root: impl AsRef<Path>,
        variables: &VariableConfig,
    ) -> Result<Self, ConfigLoadError> {
        Self::load_with_policy(
            config_root,
            variables
                .tokens("PROFILE_ONLY_VARIABLES")
                .into_iter()
                .collect(),
            Some(variables.incrementals.clone()),
        )
    }

    fn load_with_policy(
        config_root: impl AsRef<Path>,
        profile_only: BTreeSet<String>,
        incrementals: Option<BTreeSet<String>>,
    ) -> Result<Self, ConfigLoadError> {
        let mut reader = RootedReader::new(config_root.as_ref())?;
        let package_env = reader.root().join("etc/portage/package.env");
        let mut raw_rules = Vec::<(String, Vec<String>)>::new();
        for (path, content) in reader.read_recursive(package_env)? {
            for (atom, files) in grabdict(&content, true, false) {
                if let Some((_, current)) = raw_rules.iter_mut().find(|(raw, _)| raw == &atom) {
                    current.extend(files);
                } else {
                    raw_rules.push((atom, files));
                }
            }
            if content.lines().any(|line| {
                let line = line.trim();
                !line.is_empty() && !line.starts_with('#') && line.split_whitespace().count() < 2
            }) {
                return Err(ConfigLoadError::InvalidValue {
                    path,
                    line: 0,
                    message: "package.env entry requires an atom and env file".to_string(),
                });
            }
        }

        let mut rules = Vec::new();
        let mut snippets = BTreeMap::new();
        for (raw_atom, files) in raw_rules {
            let atom = Atom::parse_with_options(&raw_atom, PACKAGE_FILE_ATOM_OPTIONS).map_err(
                |error| ConfigLoadError::InvalidValue {
                    path: reader.root().join("etc/portage/package.env"),
                    line: 0,
                    message: format!("invalid package.env atom {raw_atom:?}: {error}"),
                },
            )?;
            let mut unique = Vec::new();
            for name in files {
                validate_relative_reference(&name, &reader.root().join("etc/portage/env"))?;
                if !unique.contains(&name) {
                    unique.push(name.clone());
                }
                if snippets.contains_key(&name) {
                    continue;
                }
                let requested = reader.root().join("etc/portage/env").join(&name);
                let (path, content) = reader.read_optional(&requested)?.ok_or_else(|| {
                    ConfigLoadError::InvalidValue {
                        path: requested,
                        line: 0,
                        message: format!("package.env references missing env file {name:?}"),
                    }
                })?;
                let mut stack = vec![path.clone()];
                let content = expand_literal_sources(&mut reader, &path, &content, 0, &mut stack)?;
                parse_data_assignments(&path, &content, false, &HashMap::new())?;
                snippets.insert(name, EnvSnippet { path, content });
            }
            rules.push(PackageEnvRule {
                atom,
                files: unique,
            });
        }
        let mut protected_variables = package_env_protected_variables();
        protected_variables.extend(profile_only);
        Ok(Self {
            rules,
            snippets,
            protected_variables,
            incrementals: incrementals.unwrap_or_else(|| {
                INCREMENTAL_VARIABLES
                    .iter()
                    .map(|value| (*value).to_string())
                    .collect()
            }),
        })
    }

    pub fn snippet_path(&self, name: &str) -> Option<&Path> {
        self.snippets
            .get(name)
            .map(|snippet| snippet.path.as_path())
    }

    pub fn protected_variables(&self) -> &BTreeSet<String> {
        &self.protected_variables
    }

    /// Stacks selected env snippets in order. Incremental variables append;
    /// ordinary variables use the last assignment.
    pub fn settings<I, S>(
        &self,
        files: I,
        initial: &BTreeMap<String, String>,
    ) -> Result<BTreeMap<String, String>, ConfigLoadError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.settings_with_protected(files, initial, &BTreeSet::new())
    }

    /// Applies package.env while preserving package-specific metadata supplied
    /// by the caller. Illegal assignments are ignored, as Portage does after
    /// emitting its diagnostic.
    pub fn settings_with_protected<I, S>(
        &self,
        files: I,
        initial: &BTreeMap<String, String>,
        protected_keys: &BTreeSet<String>,
    ) -> Result<BTreeMap<String, String>, ConfigLoadError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut values = BTreeMap::new();
        let mut expansion: HashMap<String, String> = initial
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        for name in files {
            let name = name.as_ref();
            let snippet = self
                .snippets
                .get(name)
                .ok_or_else(|| ConfigLoadError::InvalidValue {
                    path: PathBuf::from(name),
                    line: 0,
                    message: "unknown package.env snippet".to_string(),
                })?;
            let parsed = parse_data_assignments(&snippet.path, &snippet.content, true, &expansion)?;
            expansion.extend(
                parsed
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone())),
            );
            for (key, value) in parsed {
                if self.protected_variables.contains(&key) || protected_keys.contains(&key) {
                    continue;
                }
                if self.incrementals.contains(&key) && values.contains_key(&key) {
                    values.entry(key).and_modify(|current: &mut String| {
                        current.push(' ');
                        current.push_str(&value);
                    });
                } else {
                    values.insert(key, value);
                }
            }
        }
        Ok(values)
    }
}

fn package_env_protected_variables() -> BTreeSet<String> {
    PACKAGE_ENV_INTERNAL_VARIABLES
        .iter()
        .chain(PACKAGE_ENV_METADATA_VARIABLES)
        .map(|value| (*value).to_string())
        .collect()
}

/// Package atom mapped to validated profile bashrc paths. The files are
/// selection metadata only; this module never executes or sources them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageBashrcRule {
    pub atom: Atom,
    pub files: Vec<PathBuf>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BashrcSelection {
    pub global: Option<PathBuf>,
    pub profile: Vec<PathBuf>,
    pub package: Vec<PackageBashrcRule>,
}

impl BashrcSelection {
    pub fn load(
        config_root: impl AsRef<Path>,
        profiles: &[PathBuf],
    ) -> Result<Self, ConfigLoadError> {
        let mut config_reader = RootedReader::new(config_root.as_ref())?;
        let global =
            config_reader.validate_file(config_reader.root().join("etc/portage/bashrc"))?;
        let mut selection = Self {
            global,
            ..Self::default()
        };
        for profile in profiles {
            let profile = rooted_profile(&config_reader, profile)?;
            let boundary = profile_boundary(&profile);
            let mut reader = RootedReader::new(&boundary)?;
            if let Some(path) = reader.validate_file(profile.join("profile.bashrc"))? {
                selection.profile.push(path);
            }
            if !profile_bashrcs_enabled(&profile, &mut reader)? {
                continue;
            }
            for (mapping_path, content) in reader.read_recursive(profile.join("package.bashrc"))? {
                for (raw_atom, names) in grabdict(&content, true, false) {
                    let atom = Atom::parse_with_options(&raw_atom, PACKAGE_FILE_ATOM_OPTIONS)
                        .map_err(|error| ConfigLoadError::InvalidValue {
                            path: mapping_path.clone(),
                            line: 0,
                            message: format!("invalid package.bashrc atom {raw_atom:?}: {error}"),
                        })?;
                    let mut files = Vec::new();
                    for name in names {
                        validate_relative_reference(&name, &profile.join("bashrc"))?;
                        let requested = profile.join("bashrc").join(&name);
                        let path = reader.validate_file(&requested)?.ok_or_else(|| {
                            ConfigLoadError::InvalidValue {
                                path: requested,
                                line: 0,
                                message: format!(
                                    "package.bashrc references missing bashrc file {name:?}"
                                ),
                            }
                        })?;
                        if !files.contains(&path) {
                            files.push(path);
                        }
                    }
                    selection.package.push(PackageBashrcRule { atom, files });
                }
            }
        }
        Ok(selection)
    }
}

fn rooted_profile(reader: &RootedReader, profile: &Path) -> Result<PathBuf, ConfigLoadError> {
    let canonical = profile
        .canonicalize()
        .map_err(|error| io_error(profile, error))?;
    reader.ensure_contained(&canonical)?;
    Ok(canonical)
}

fn profile_bashrcs_enabled(
    profile: &Path,
    reader: &mut RootedReader,
) -> Result<bool, ConfigLoadError> {
    let repository = profile_boundary(profile);
    let path = repository.join("metadata/layout.conf");
    let Some((path, content)) = reader.read_optional(path)? else {
        return Ok(false);
    };
    Ok(parse_key_value_file(&path, &content)?
        .get("profile-formats")
        .is_some_and(|formats| {
            formats
                .split_whitespace()
                .any(|value| value == "profile-bashrcs")
        }))
}

fn validate_relative_reference(value: &str, base: &Path) -> Result<(), ConfigLoadError> {
    let path = Path::new(value);
    if value.is_empty()
        || value.len() > 4096
        || path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(ConfigLoadError::UnsafePath {
            root: base.to_path_buf(),
            path: base.join(path),
        });
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Mirror policy and complete handoff snapshot
// ---------------------------------------------------------------------------

/// User mirror groups followed separately from repository-provided groups so
/// fetch can preserve Portage's user-first ordering.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MirrorPolicy {
    pub custom: BTreeMap<String, Vec<String>>,
    pub third_party: BTreeMap<String, Vec<String>>,
}

impl MirrorPolicy {
    pub fn load(
        config_root: impl AsRef<Path>,
        repositories: &RepositoryConfigSet,
    ) -> Result<Self, ConfigLoadError> {
        let mut reader = RootedReader::new(config_root.as_ref())?;
        let mut custom_layers = Vec::new();
        for (path, content) in reader.read_recursive(reader.root().join("etc/portage/mirrors"))? {
            let values = grabdict(&content, true, false);
            validate_mirror_map(&path, &values)?;
            custom_layers.push(Some(values));
        }
        let custom = stack_dictlist(&custom_layers, true, &[]);
        let roots = repositories
            .iter()
            .rev()
            .filter(|repository| repository.location.is_dir())
            .map(|repository| repository.location.as_path());
        let third_party = crate::repository::RepositoryMirrors::load(roots)?.into_groups();
        Ok(Self {
            custom,
            third_party,
        })
    }

    pub fn named(&self, name: &str) -> impl Iterator<Item = &str> {
        self.custom
            .get(name)
            .into_iter()
            .flatten()
            .chain(self.third_party.get(name).into_iter().flatten())
            .map(String::as_str)
    }
}

pub(crate) fn validate_mirror_map(
    path: &Path,
    values: &BTreeMap<String, Vec<String>>,
) -> Result<(), ConfigLoadError> {
    for (name, mirrors) in values {
        if name.is_empty()
            || name.len() > 128
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        {
            return Err(ConfigLoadError::InvalidValue {
                path: path.to_path_buf(),
                line: 0,
                message: format!("invalid mirror name {name:?}"),
            });
        }
        for mirror in mirrors {
            let value = mirror.strip_prefix('-').unwrap_or(mirror);
            if mirror == "-*" {
                continue;
            }
            if value.is_empty() || value.len() > 8192 || value.chars().any(char::is_control) {
                return Err(ConfigLoadError::InvalidValue {
                    path: path.to_path_buf(),
                    line: 0,
                    message: format!("invalid mirror location {mirror:?}"),
                });
            }
        }
    }
    Ok(())
}

/// Rooted configuration state ready to hand to Session and SessionFetcher.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PortageConfig {
    pub variables: VariableConfig,
    pub repositories: RepositoryConfigSet,
    pub mirrors: MirrorPolicy,
    pub package_environment: PackageEnvironment,
    pub bashrc: BashrcSelection,
}

impl PortageConfig {
    pub fn load<I, P>(config_root: impl AsRef<Path>, profiles: I) -> Result<Self, ConfigLoadError>
    where
        I: IntoIterator<Item = P>,
        P: AsRef<Path>,
    {
        Self::load_with_roots(&PortageRoots::rooted(config_root.as_ref()), profiles)
    }

    /// Loads `roots.config_root`'s configuration with the root variables
    /// expanded to `roots`' values (see [`VariableConfig::load_with_roots`]).
    pub fn load_with_roots<I, P>(roots: &PortageRoots, profiles: I) -> Result<Self, ConfigLoadError>
    where
        I: IntoIterator<Item = P>,
        P: AsRef<Path>,
    {
        let config_root: &Path = &roots.config_root;
        let profiles: Vec<PathBuf> = profiles
            .into_iter()
            .map(|profile| profile.as_ref().to_path_buf())
            .collect();
        let variables = VariableConfig::load_with_roots(roots, &profiles)?;
        let repositories = RepositoryConfigSet::load(config_root, &variables)?;
        let mirrors = MirrorPolicy::load(config_root, &repositories)?;
        let package_environment = PackageEnvironment::load_with_variables(config_root, &variables)?;
        let bashrc = BashrcSelection::load(config_root, &profiles)?;
        Ok(Self {
            variables,
            repositories,
            mirrors,
            package_environment,
            bashrc,
        })
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::{MetadataExt, chown};

    use super::RootedReader;

    #[test]
    fn rooted_reader_accepts_a_contained_file_owned_by_a_different_uid() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), "USE=example\n").unwrap();

        let root_uid = std::fs::metadata("/").unwrap().uid();
        if std::fs::metadata(file.path()).unwrap().uid() == root_uid {
            chown(file.path(), Some(root_uid.saturating_add(1)), None).unwrap();
        }
        assert_ne!(std::fs::metadata(file.path()).unwrap().uid(), root_uid);

        let mut reader = RootedReader::new("/").unwrap();
        let (_, content) = reader.read_optional(file.path()).unwrap().unwrap();
        assert_eq!(content, "USE=example\n");
    }
}
