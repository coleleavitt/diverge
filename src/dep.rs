//! Dependency-string domain helpers ported from Portage's `portage/dep`.
//!
//! These mirror the observable behavior of the upstream functions in
//! `research/portage/lib/portage/dep/__init__.py`. Each port cites the
//! upstream function it reproduces. The parsers operate on the same token
//! grammar emerge uses for `DEPEND`/`RDEPEND`/`REQUIRED_USE` strings.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::fmt;

use crate::atom::{Atom, AtomParseOptions, DEPENDENCY_ATOM_OPTIONS};
use crate::version::{is_version, split_cpv, vercmp};

/// A reduced dependency node: either a bare token (atom, operator such as
/// `||`, or a `use?` conditional) or a parenthesized group. Mirrors the
/// nested list/str structure Portage's `paren_reduce`/`use_reduce` return.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Dep {
    Token(String),
    Group(Vec<Dep>),
}

impl Dep {
    fn token(value: &str) -> Self {
        Dep::Token(value.to_string())
    }

    fn is_or(&self) -> bool {
        matches!(self, Dep::Token(t) if t == "||")
    }

    fn ends_with_question(&self) -> bool {
        matches!(self, Dep::Token(t) if t.ends_with('?'))
    }
}

/// Error raised for malformed dependency strings, mirroring Portage's
/// `InvalidDependString`/`InvalidAtom` failure paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DepError(pub String);

impl fmt::Display for DepError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DepError {}

/// An error Portage raises with a `category` (InvalidData / InvalidAtom
/// `category=`), e.g. `IUSE.missing` or `EAPI.incompatible`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CategorizedError {
    pub category: &'static str,
    pub message: String,
}

/// Portage's `InvalidDependString`: its message plus the categorized errors
/// it carries in `errors`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidDependString {
    pub message: String,
    pub errors: Vec<CategorizedError>,
}

impl InvalidDependString {
    fn plain(message: String) -> Self {
        Self {
            message,
            errors: Vec::new(),
        }
    }
}

impl From<DepError> for InvalidDependString {
    fn from(error: DepError) -> Self {
        Self::plain(error.0)
    }
}

impl From<InvalidDependString> for DepError {
    fn from(error: InvalidDependString) -> Self {
        DepError(error.message)
    }
}

impl fmt::Display for InvalidDependString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

/// Portage's `InvalidAtom` as a `token_class` raises it: `str(e)` (the atom
/// itself for a malformed atom) and its `category`, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidAtomError {
    pub message: String,
    pub category: Option<&'static str>,
}

/// A binary-package SONAME dependency, keyed by multilib category and name.
///
/// This mirrors Portage's `SonameAtom`; unlike package atoms, it matches the
/// `PROVIDES` metadata of built packages.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SonameAtom {
    pub multilib_category: String,
    pub soname: String,
}

impl SonameAtom {
    pub fn new(multilib_category: impl Into<String>, soname: impl Into<String>) -> Self {
        Self {
            multilib_category: multilib_category.into(),
            soname: soname.into(),
        }
    }

    /// Serializes the atom as a Python-compatible pickle tuple of strings.
    ///
    /// This portable representation intentionally excludes Python class and
    /// callable metadata, which Rust cannot safely execute or reconstruct.
    pub fn to_portable_pickle(&self) -> Result<Vec<u8>, DepError> {
        serde_pickle::to_vec(
            &(self.multilib_category.as_str(), self.soname.as_str()),
            serde_pickle::SerOptions::new(),
        )
        .map_err(|error| DepError(format!("failed to pickle SONAME atom: {error}")))
    }

    /// Deserializes the exact two-string tuple emitted by
    /// [`Self::to_portable_pickle`].
    pub fn from_portable_pickle(input: &[u8]) -> Result<Self, DepError> {
        const MAX_PICKLE_BYTES: usize = 16 * 1024;
        if input.len() > MAX_PICKLE_BYTES {
            return Err(DepError(format!(
                "SONAME atom pickle exceeds {MAX_PICKLE_BYTES} bytes"
            )));
        }
        let (category, soname): (String, String) =
            serde_pickle::from_slice(input, serde_pickle::DeOptions::new())
                .map_err(|error| DepError(format!("invalid SONAME atom pickle: {error}")))?;
        if !valid_soname_component(&category) || !valid_soname_component(&soname) {
            return Err(DepError(
                "SONAME atom fields must be non-empty metadata tokens".to_string(),
            ));
        }
        Ok(Self::new(category, soname))
    }
}

fn valid_soname_component(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 4096
        && !value
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
}

impl fmt::Display for SonameAtom {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.multilib_category, self.soname)
    }
}

/// Parses Portage `PROVIDES`/`REQUIRES` metadata into typed SONAME atoms.
/// Categories may contain multiple names, but each category may occur once.
pub fn parse_soname_deps(input: &str) -> Result<Vec<SonameAtom>, DepError> {
    let mut atoms = Vec::new();
    let mut categories = HashSet::new();
    let mut category: Option<&str> = None;
    let mut category_has_soname = false;

    for token in input.split_whitespace() {
        if let Some(next_category) = token.strip_suffix(':') {
            if let Some(category) = category
                && !category_has_soname
            {
                return Err(DepError(format!(
                    "multilib category has no SONAME: {category}"
                )));
            }
            if next_category.is_empty() {
                return Err(DepError("multilib category is empty".to_string()));
            }
            if !categories.insert(next_category) {
                return Err(DepError(format!(
                    "multilib category occurs more than once: {next_category}"
                )));
            }
            category = Some(next_category);
            category_has_soname = false;
        } else {
            let Some(category) = category else {
                return Err(DepError(format!(
                    "multilib category missing for SONAME: {token}"
                )));
            };
            atoms.push(SonameAtom::new(category, token));
            category_has_soname = true;
        }
    }

    if let Some(category) = category
        && !category_has_soname
    {
        return Err(DepError(format!(
            "multilib category has no SONAME: {category}"
        )));
    }
    Ok(atoms)
}

/// Parses one active `soname.provided` profile entry. Profile stacking must
/// apply incremental removal tokens before values reach this typed boundary.
pub fn parse_soname_provided_entry(input: &str) -> Result<Vec<SonameAtom>, DepError> {
    let mut tokens = input.split_whitespace();
    let category = tokens
        .next()
        .ok_or_else(|| DepError("soname.provided entry is empty".to_string()))?;
    if category.starts_with(['#', '-']) || category.ends_with(':') {
        return Err(DepError(format!(
            "invalid soname.provided multilib category: {category}"
        )));
    }

    let mut atoms = Vec::new();
    for soname in tokens {
        if soname.starts_with(['#', '-']) || soname.ends_with(':') {
            return Err(DepError(format!(
                "invalid soname.provided SONAME: {soname}"
            )));
        }
        atoms.push(SonameAtom::new(category, soname));
    }
    if atoms.is_empty() {
        return Err(DepError(format!(
            "multilib category has no SONAME: {category}"
        )));
    }
    Ok(atoms)
}

fn malformed(input: &str) -> DepError {
    DepError(format!("malformed syntax: '{input}'"))
}

// ----------------------------------------------------------------------------
// Atom accessors (portage.dep.dep_get*)
// ----------------------------------------------------------------------------

/// Port of `portage.dep.get_operator`: returns the operator of an atom, with
/// `=*` for the equal-glob form, or `None` when there is no operator.
///
/// Mirrors upstream's bare `Atom(mydep)` construction (no repo/wildcard
/// allowance), so repository-qualified input is treated as invalid.
pub fn get_operator(mydep: &str) -> Option<String> {
    Atom::parse_with_options(mydep, AtomParseOptions::default())
        .ok()?
        .operator
        .map(|op| op.as_portage_str().to_string())
}

/// Port of `portage.dep.dep_getcpv`: strips operator/slot/use/repo and returns
/// the bare `category/package-version`. Mirrors upstream's bare `Atom(mydep)`.
pub fn dep_getcpv(mydep: &str) -> Option<String> {
    Atom::parse_with_options(mydep, AtomParseOptions::default())
        .ok()
        .map(|atom| atom.cpv())
}

/// Port of `portage.dep.dep_getkey`: returns `category/package`.
pub fn dep_getkey(mydep: &str) -> Option<String> {
    Atom::parse_with_options(
        mydep,
        AtomParseOptions {
            allow_wildcard: true,
            allow_repo: true,
        },
    )
    .ok()
    .map(|atom| atom.cp())
}

/// Port of `portage.dep.dep_getslot`: returns the slot text (`slot`,
/// `slot/sub`, or with a `=`/`*` operator) or `None`.
///
/// String-based to match Portage's `dep_getslot`, which scans for the slot
/// separator after removing any repository qualifier.
pub fn dep_getslot(mydep: &str) -> Option<String> {
    let without_repo = mydep.split("::").next().unwrap_or(mydep);
    let colon = without_repo.find(':')?;
    let after = &without_repo[colon + 1..];
    match after.find('[') {
        Some(bracket) => Some(after[..bracket].to_string()),
        None => Some(after.to_string()),
    }
}

/// Port of `portage.dep.dep_getrepo`: returns the repository qualifier that
/// follows `::`, or `None`.
pub fn dep_getrepo(mydep: &str) -> Option<String> {
    let colon = mydep.find("::")?;
    let after = &mydep[colon + 2..];
    match after.find('[') {
        Some(bracket) => Some(after[..bracket].to_string()),
        None => Some(after.to_string()),
    }
}

/// Port of `portage.dep.dep_getusedeps`: returns the USE-dependency flags in
/// the single allowed `[...]` group.
pub fn dep_getusedeps(depend: &str) -> Result<Vec<String>, DepError> {
    let mut use_list = Vec::new();
    let mut comma_separated = false;
    let mut bracket_count = 0u32;
    let mut search_from = 0usize;

    while let Some(rel) = depend[search_from..].find('[') {
        let open = search_from + rel;
        bracket_count += 1;
        if bracket_count > 1 {
            return Err(DepError(format!(
                "USE Dependency with more than one set of brackets: {depend}"
            )));
        }
        let close = depend[open..]
            .find(']')
            .map(|rel| open + rel)
            .ok_or_else(|| DepError(format!("USE Dependency with no closing bracket: {depend}")))?;
        let use_str = &depend[open + 1..close];
        if use_str.is_empty() {
            return Err(DepError(format!(
                "USE Dependency with no use flag ([]): {depend}"
            )));
        }
        if !comma_separated {
            comma_separated = use_str.contains(',');
        }
        if comma_separated {
            for flag in use_str.split(',') {
                if flag.is_empty() {
                    return Err(DepError(format!(
                        "USE Dependency with no use flag next to comma: {depend}"
                    )));
                }
                use_list.push(flag.to_string());
            }
        } else {
            use_list.push(use_str.to_string());
        }
        search_from = open + 1;
    }

    Ok(use_list)
}

/// Port of `portage.dep.isjustname`: true when the package string carries no
/// version component.
pub fn isjustname(mypkg: &str) -> bool {
    if let Ok(atom) = Atom::parse_with_options(mypkg, AtomParseOptions::default()) {
        return atom.operator.is_none()
            && atom.version.is_none()
            && atom.slot.is_none()
            && atom.use_deps.is_none()
            && atom.repo.is_none()
            && atom.blocker.is_none();
    }
    !mypkg.split('-').rev().take(2).any(is_version)
}

// ----------------------------------------------------------------------------
// paren_reduce (portage.dep.paren_reduce)
// ----------------------------------------------------------------------------

/// Port of `portage.dep.paren_reduce`: parses a dependency string into nested
/// groups, dropping redundant brackets exactly as Portage does.
pub fn paren_reduce(mystr: &str) -> Result<Vec<Dep>, DepError> {
    let mysplit = mystr.split_whitespace();
    let mut stack: Vec<Vec<Dep>> = vec![Vec::new()];
    let mut level = 0usize;
    let mut need_bracket = false;

    for token in mysplit {
        if token == "(" {
            need_bracket = false;
            stack.push(Vec::new());
            level += 1;
        } else if token == ")" {
            if need_bracket {
                return Err(malformed(mystr));
            }
            if level == 0 {
                return Err(malformed(mystr));
            }
            level -= 1;
            let l = stack.pop().expect("stack always has the child level");
            let is_single =
                l.len() == 1 || (l.len() == 2 && (l[0].is_or() || l[0].ends_with_question()));

            if !l.is_empty() {
                let ends_any_below = level >= 1 && stack[level - 1].last().is_some_and(Dep::is_or);
                let ends_op_here = stack[level]
                    .last()
                    .is_some_and(|d| d.is_or() || d.ends_with_question());
                let ends_any_here = stack[level].last().is_some_and(Dep::is_or);
                let last_eq_l0_or_or = stack[level]
                    .last()
                    .is_some_and(|last| *last == l[0] || last.is_or());
                let l0_is_or_or_q = l[0].is_or() || l[0].ends_with_question();

                if !ends_any_below && !ends_op_here {
                    stack[level].extend(l);
                } else {
                    let optimize_pop = !stack[level].is_empty()
                        && ((l.len() == 1 && ends_any_here)
                            || (l.len() == 2 && l0_is_or_or_q && last_eq_l0_or_or));
                    if optimize_pop {
                        stack[level].pop();
                    }
                    pr_special_append(&mut stack[level], l, is_single);
                }
            } else if stack[level]
                .last()
                .is_some_and(|d| d.is_or() || d.ends_with_question())
            {
                stack[level].pop();
            }
        } else if token == "||" {
            if need_bracket {
                return Err(malformed(mystr));
            }
            need_bracket = true;
            stack[level].push(Dep::token(token));
        } else {
            if need_bracket {
                return Err(malformed(mystr));
            }
            if token.ends_with('?') {
                need_bracket = true;
            }
            stack[level].push(Dep::token(token));
        }
    }

    if level != 0 || need_bracket {
        return Err(malformed(mystr));
    }

    Ok(stack.pop().expect("base level always present"))
}

fn pr_special_append(target: &mut Vec<Dep>, l: Vec<Dep>, is_single: bool) {
    let last_is_q = target.last().is_some_and(Dep::ends_with_question);
    if !is_single || last_is_q {
        target.push(Dep::Group(l));
        return;
    }
    match single_inner_group(l) {
        Ok(inner) => target.extend(inner),
        Err(l) => target.extend(l),
    }
}

/// If `l` is exactly `[Group(inner)]`, returns `inner`; otherwise returns `l`
/// unchanged. Replaces Portage's `l = [[...]]` flattening check.
fn single_inner_group(l: Vec<Dep>) -> Result<Vec<Dep>, Vec<Dep>> {
    if l.len() == 1 && matches!(l[0], Dep::Group(_)) {
        let mut l = l;
        match l.pop() {
            Some(Dep::Group(inner)) => Ok(inner),
            Some(other) => Err(vec![other]),
            None => Err(Vec::new()),
        }
    } else {
        Err(l)
    }
}

/// Port of `portage.dep.paren_enclose`: renders a reduced structure back into
/// a dependency string (used by `use_reduce`'s subset preprocessing).
pub fn paren_enclose(mylist: &[Dep]) -> String {
    let mut parts = Vec::new();
    for node in mylist {
        match node {
            Dep::Group(inner) => parts.push(format!("( {} )", paren_enclose(inner))),
            Dep::Token(token) => parts.push(token.clone()),
        }
    }
    parts.join(" ")
}

// ----------------------------------------------------------------------------
// use_reduce (portage.dep.use_reduce) — core subset
// ----------------------------------------------------------------------------

/// Options for [`use_reduce`]. This is a faithful core subset of Portage's
/// `use_reduce`: it supports `uselist`, `masklist`, `matchall`, `matchnone`,
/// `excludeall`, `subset`, `is_valid_flag`, and EAPI empty-group handling.
///
/// `token_class` is a validation hook (the token itself is kept as a
/// string); the `opconvert` and `flat` modes are not yet
/// ported. Constructing this struct keeps the supported surface explicit.
pub struct UseReduceOptions<'a> {
    pub uselist: &'a [&'a str],
    pub masklist: &'a [&'a str],
    pub matchall: bool,
    pub matchnone: bool,
    pub excludeall: &'a [&'a str],
    pub subset: Option<&'a [&'a str]>,
    pub is_valid_flag: Option<&'a dyn Fn(&str) -> bool>,
    /// Portage's `token_class` (Atom with `eapi` and `is_valid_flag`):
    /// called on every plain token as it is read, before the enclosing
    /// conditional's flag is checked at its closing paren.
    pub token_class: Option<&'a dyn Fn(&str) -> Result<(), InvalidAtomError>>,
    pub empty_groups_always_true: bool,
    /// Portage's `is_src_uri`: `->` rename arrows are allowed (if the
    /// EAPI has `src_uri_arrows`) and `||` groups are not.
    pub is_src_uri: bool,
    /// The `eapi` argument, so far only read for `src_uri_arrows`
    /// (`None` is `_get_eapi_attrs(None)`: every feature on).
    pub eapi: Option<&'a str>,
}

/// Portage eapi.py `eapi_has_src_uri_arrows`: every EAPI but 0 and 1.
pub fn eapi_has_src_uri_arrows(eapi: &str) -> bool {
    !matches!(eapi, "0" | "1")
}
/// Matches Portage's permissive `_get_eapi_attrs(None)` default: empty
/// any-of groups are not implicitly satisfied, and no flags are enabled.
impl Default for UseReduceOptions<'_> {
    fn default() -> Self {
        Self {
            uselist: &[],
            masklist: &[],
            matchall: false,
            matchnone: false,
            excludeall: &[],
            subset: None,
            is_valid_flag: None,
            token_class: None,
            empty_groups_always_true: false,
            is_src_uri: false,
            eapi: None,
        }
    }
}

struct UseReduceCtx<'a> {
    uselist: HashSet<&'a str>,
    masklist: HashSet<&'a str>,
    excludeall: HashSet<&'a str>,
    subset: Option<HashSet<&'a str>>,
    matchall: bool,
    matchnone: bool,
    is_valid_flag: Option<&'a dyn Fn(&str) -> bool>,
    token_class: Option<&'a dyn Fn(&str) -> Result<(), InvalidAtomError>>,
    empty_groups_always_true: bool,
    is_src_uri: bool,
    eapi: Option<&'a str>,
}

fn valid_use_flag(flag: &str) -> bool {
    // ^[A-Za-z0-9][A-Za-z0-9+_@-]*$
    let mut chars = flag.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '_' | '@' | '-'))
}

impl UseReduceCtx<'_> {
    fn is_active(&self, conditional: &str) -> Result<bool, InvalidDependString> {
        let (flag, is_negated) = match conditional.strip_prefix('!') {
            Some(rest) => (rest.strip_suffix('?').unwrap_or(rest), true),
            None => (conditional.strip_suffix('?').unwrap_or(conditional), false),
        };

        match self.is_valid_flag {
            Some(check) => {
                if !check(flag) {
                    // is_active: `e = InvalidData(msg, category="IUSE.missing")`,
                    // `raise InvalidDependString(msg, errors=(e,))`.
                    let message = format!(
                        "USE flag '{flag}' referenced in conditional '{conditional}' is not in IUSE"
                    );
                    return Err(InvalidDependString {
                        message: message.clone(),
                        errors: vec![CategorizedError {
                            category: "IUSE.missing",
                            message,
                        }],
                    });
                }
            }
            None => {
                if !valid_use_flag(flag) {
                    return Err(InvalidDependString::plain(format!(
                        "invalid use flag '{flag}' in conditional '{conditional}'"
                    )));
                }
            }
        }

        if is_negated && self.excludeall.contains(flag) {
            return Ok(false);
        }
        if self.masklist.contains(flag) {
            return Ok(is_negated);
        }
        if self.matchall {
            return Ok(true);
        }
        if self.matchnone {
            return Ok(false);
        }
        Ok((self.uselist.contains(flag) && !is_negated)
            || (!self.uselist.contains(flag) && is_negated))
    }
}

/// use_reduce's `flat=True` result: the reduced tree's tokens in order,
/// groups dissolved.
pub fn flatten(nodes: &[Dep]) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack: Vec<std::slice::Iter<'_, Dep>> = vec![nodes.iter()];
    while let Some(iter) = stack.last_mut() {
        match iter.next() {
            Some(Dep::Token(token)) => out.push(token.clone()),
            Some(Dep::Group(children)) => stack.push(children.iter()),
            None => {
                stack.pop();
            }
        }
    }
    out
}

/// Port of `portage.dep.use_reduce` (core subset): reduces a dependency
/// string by evaluating USE conditionals against the enabled flags.
pub fn use_reduce(depstr: &str, options: &UseReduceOptions<'_>) -> Result<Vec<Dep>, DepError> {
    Ok(use_reduce_checked(depstr, options)?)
}

/// `use_reduce` keeping Portage's InvalidDependString with its `errors`, for
/// callers that file the errors by category (`Package._metadata_exception`).
pub fn use_reduce_checked(
    depstr: &str,
    options: &UseReduceOptions<'_>,
) -> Result<Vec<Dep>, InvalidDependString> {
    if options.matchall && options.matchnone {
        return Err(InvalidDependString::plain(
            "use_reduce: 'matchall' and 'matchnone' are mutually exclusive".to_string(),
        ));
    }

    let ctx = use_reduce_ctx(options);

    let working = if ctx.subset.is_some() {
        let reduced = paren_reduce(depstr)?;
        let selected = select_subset(&ctx, &reduced, false, false)?;
        paren_enclose(&selected)
    } else {
        depstr.to_string()
    };

    Ok(reduce_tokens(&ctx, &working)?)
}

fn use_reduce_ctx<'a>(options: &UseReduceOptions<'a>) -> UseReduceCtx<'a> {
    UseReduceCtx {
        uselist: options.uselist.iter().copied().collect(),
        masklist: options.masklist.iter().copied().collect(),
        excludeall: options.excludeall.iter().copied().collect(),
        subset: options
            .subset
            .map(|subset| subset.iter().copied().collect()),
        matchall: options.matchall,
        matchnone: options.matchnone,
        is_valid_flag: options.is_valid_flag,
        token_class: options.token_class,
        empty_groups_always_true: options.empty_groups_always_true,
        is_src_uri: options.is_src_uri,
        eapi: options.eapi,
    }
}

/// Reduces USE conditionals and converts `|| ( ... )` pairs into canonical
/// disjunction groups of the form `Group([Token("||"), ...])`.
pub fn use_reduce_opconvert(
    depstr: &str,
    options: &UseReduceOptions<'_>,
) -> Result<Vec<Dep>, DepError> {
    validate_dep_input(depstr)?;
    let reduced = use_reduce(depstr, options)?;
    opconvert_sequence(&reduced, 0)
}

fn reduce_tokens(ctx: &UseReduceCtx<'_>, depstr: &str) -> Result<Vec<Dep>, InvalidDependString> {
    let mysplit: Vec<&str> = depstr.split_whitespace().collect();
    let mut stack: Vec<Vec<Dep>> = vec![Vec::new()];
    let mut level = 0usize;
    let mut need_bracket = false;
    // Set after a SRC_URI arrow: the next token must be a simple file name.
    let mut need_simple_token = false;
    let file_name_expected = |token: &str, pos: usize| {
        InvalidDependString::plain(format!(
            "expected: file name, got: '{token}', token {}",
            pos + 1
        ))
    };

    for (pos, &token) in mysplit.iter().enumerate() {
        if token == "(" {
            if need_simple_token {
                return Err(file_name_expected(token, pos));
            }
            if mysplit.get(pos + 1) == Some(&")") {
                return Err(InvalidDependString::plain(format!(
                    "expected: dependency string, got: ')', token {}",
                    pos + 1
                )));
            }
            need_bracket = false;
            stack.push(Vec::new());
            level += 1;
        } else if token == ")" {
            if need_bracket {
                return Err(InvalidDependString::plain(format!(
                    "expected: '(', got: ')', token {}",
                    pos + 1
                )));
            }
            if need_simple_token {
                return Err(file_name_expected(token, pos));
            }
            if level == 0 {
                return Err(InvalidDependString::plain(format!(
                    "no matching '(' for ')', token {}",
                    pos + 1
                )));
            }
            level -= 1;
            let mut l = stack.pop().expect("child level present");
            let mut is_single = l.len() == 1 || (l.len() == 2 && l[0].is_or());
            let mut ignore = false;

            let last_token = match stack[level].last() {
                Some(Dep::Token(token)) => Some(token.clone()),
                _ => None,
            };
            if let Some(last_token) = last_token {
                if last_token == "||" && l.is_empty() {
                    if !ctx.empty_groups_always_true {
                        l.push(Dep::token("__const__/empty-any-of"));
                        is_single = l.len() == 1;
                    }
                    stack[level].pop();
                } else if last_token.ends_with('?') {
                    if !ctx.is_active(&last_token)? {
                        ignore = true;
                    }
                    stack[level].pop();
                }
            }

            if !l.is_empty() && !ignore {
                let ends_below = level >= 1 && stack[level - 1].last().is_some_and(Dep::is_or);
                let ends_here = stack[level].last().is_some_and(Dep::is_or);
                let last_op_below = last_any_of_operator_level(&stack, level);

                if !ends_below && !ends_here {
                    stack[level].extend(l);
                } else if stack[level].is_empty() {
                    ur_special_append(&mut stack[level], l, is_single, ends_below, last_op_below);
                } else if is_single && ends_here {
                    stack[level].pop();
                    ur_special_append(&mut stack[level], l, is_single, ends_below, last_op_below);
                } else if ends_here && ends_below {
                    stack[level].pop();
                    stack[level].extend(l);
                } else {
                    ur_special_append(&mut stack[level], l, is_single, ends_below, last_op_below);
                }
            }
        } else if token == "||" {
            if ctx.is_src_uri {
                return Err(InvalidDependString::plain(format!(
                    "any-of dependencies are not allowed in SRC_URI: token {}",
                    pos + 1
                )));
            }
            if need_bracket {
                return Err(InvalidDependString::plain(format!(
                    "expected: '(', got: '||', token {}",
                    pos + 1
                )));
            }
            need_bracket = true;
            stack[level].push(Dep::token(token));
        } else if token == "->" {
            if need_simple_token {
                return Err(file_name_expected(token, pos));
            }
            if !ctx.is_src_uri {
                return Err(InvalidDependString::plain(format!(
                    "SRC_URI arrow are only allowed in SRC_URI: token {}",
                    pos + 1
                )));
            }
            if let Some(eapi) = ctx.eapi
                && !eapi_has_src_uri_arrows(eapi)
            {
                return Err(InvalidDependString::plain(format!(
                    "SRC_URI arrow not allowed in EAPI {eapi}: token {}",
                    pos + 1
                )));
            }
            need_simple_token = true;
            stack[level].push(Dep::token(token));
        } else {
            if need_bracket {
                return Err(InvalidDependString::plain(format!(
                    "expected: '(', got: '{token}', token {}",
                    pos + 1
                )));
            }
            if need_simple_token && token.contains('/') {
                // The last token was a SRC_URI arrow: a simple file name.
                return Err(file_name_expected(token, pos));
            }
            if token.ends_with('?') {
                need_bracket = true;
            } else if ctx.is_src_uri {
                need_simple_token = false;
            } else if let Some(token_class) = ctx.token_class {
                // use_reduce: `token = token_class(token, eapi=eapi,
                // is_valid_flag=is_valid_flag)`; an InvalidAtom is re-raised as
                // InvalidDependString("Invalid atom (%s), token %s" % (e, pos + 1),
                // errors=(e,)).
                if let Err(error) = token_class(token) {
                    return Err(InvalidDependString {
                        message: format!("Invalid atom ({}), token {}", error.message, pos + 1),
                        errors: error
                            .category
                            .map(|category| CategorizedError {
                                category,
                                message: error.message,
                            })
                            .into_iter()
                            .collect(),
                    });
                }
            }
            stack[level].push(Dep::token(token));
        }
    }

    if level != 0 {
        return Err(InvalidDependString::plain(
            "Missing ')' at end of string".to_string(),
        ));
    }
    if need_bracket {
        return Err(InvalidDependString::plain(
            "Missing '(' at end of string".to_string(),
        ));
    }
    if need_simple_token {
        return Err(InvalidDependString::plain(
            "Missing file name at end of string".to_string(),
        ));
    }

    Ok(stack.pop().expect("base level present"))
}

fn last_any_of_operator_level(stack: &[Vec<Dep>], level: usize) -> bool {
    // Returns true when `last_any_of_operator_level(level-1) != -1` in Portage.
    if level == 0 {
        return false;
    }
    let mut k = level as isize - 1;
    while k >= 0 {
        if let Some(Dep::Token(token)) = stack[k as usize].last() {
            if token == "||" {
                return true;
            }
            if !token.ends_with('?') {
                return false;
            }
        }
        k -= 1;
    }
    false
}

fn ur_special_append(
    target: &mut Vec<Dep>,
    l: Vec<Dep>,
    is_single: bool,
    ends_below: bool,
    last_op_below: bool,
) {
    if is_single {
        if l[0].is_or() && ends_below {
            // stack[level].extend(l[1])
            if let Some(Dep::Group(inner)) = l.into_iter().nth(1) {
                target.extend(inner);
            }
        } else if l.len() == 1 && matches!(l[0], Dep::Group(_)) {
            match single_inner_group(l) {
                Ok(inner) if last_op_below => target.push(Dep::Group(inner)),
                Ok(inner) => target.extend(inner),
                Err(l) => target.extend(l),
            }
        } else {
            target.extend(l);
        }
    } else {
        target.push(Dep::Group(l));
    }
}

fn select_subset(
    ctx: &UseReduceCtx<'_>,
    dep_struct: &[Dep],
    disjunction: bool,
    selected: bool,
) -> Result<Vec<Dep>, DepError> {
    let subset = ctx.subset.as_ref().expect("subset present when selecting");
    let mut result = Vec::new();
    let mut stack: Vec<&Dep> = dep_struct.iter().rev().collect();

    while let Some(token) = stack.pop() {
        match token {
            Dep::Group(inner) => {
                if disjunction {
                    let children = select_subset(ctx, inner, false, selected)?;
                    if !children.is_empty() {
                        result.push(Dep::Group(children));
                    }
                } else {
                    result.extend(select_subset(ctx, inner, false, selected)?);
                }
            }
            Dep::Token(t) if t.ends_with('?') => {
                let children = stack.pop().ok_or_else(|| malformed(t))?;
                if ctx.is_active(t)? {
                    let inner = group_children(children);
                    let flag = t.strip_suffix('?').unwrap_or(t);
                    let sel = selected || subset.contains(flag);
                    if disjunction {
                        let reduced = select_subset(ctx, &inner, false, sel)?;
                        if !reduced.is_empty() {
                            result.push(Dep::Group(reduced));
                        }
                    } else {
                        result.extend(select_subset(ctx, &inner, false, sel)?);
                    }
                }
            }
            Dep::Token(t) if t == "||" => {
                let next = stack.pop().ok_or_else(|| malformed(t))?;
                let inner = group_children(next);
                let children = select_subset(ctx, &inner, true, selected)?;
                if !children.is_empty() {
                    if disjunction {
                        result.extend(children);
                    } else {
                        result.push(Dep::token("||"));
                        result.push(Dep::Group(children));
                    }
                }
            }
            Dep::Token(t) => {
                if selected {
                    result.push(Dep::token(t));
                }
            }
        }
    }

    Ok(result)
}

fn group_children(node: &Dep) -> Vec<Dep> {
    match node {
        Dep::Group(inner) => inner.clone(),
        other => vec![other.clone()],
    }
}

// ----------------------------------------------------------------------------
// Canonical dependency forms and remaining standalone helpers
// ----------------------------------------------------------------------------

const MAX_DEP_INPUT_BYTES: usize = 1024 * 1024;
const MAX_DEP_TOKENS: usize = 65_536;
const MAX_DEP_DEPTH: usize = 256;
const MAX_DEP_NODES: usize = 65_536;
const MAX_DNF_ALTERNATIVES: usize = 4096;
const MAX_DNF_OUTPUT_NODES: usize = MAX_DEP_NODES;

fn validate_dep_input(input: &str) -> Result<(), DepError> {
    if input.len() > MAX_DEP_INPUT_BYTES {
        return Err(DepError(format!(
            "dependency string exceeds {MAX_DEP_INPUT_BYTES} bytes"
        )));
    }
    if input.split_whitespace().take(MAX_DEP_TOKENS + 1).count() > MAX_DEP_TOKENS {
        return Err(DepError(format!(
            "dependency string exceeds {MAX_DEP_TOKENS} tokens"
        )));
    }
    Ok(())
}

fn opconvert_sequence(nodes: &[Dep], depth: usize) -> Result<Vec<Dep>, DepError> {
    if depth > MAX_DEP_DEPTH {
        return Err(DepError(format!(
            "dependency nesting exceeds {MAX_DEP_DEPTH} levels"
        )));
    }
    let mut result = Vec::with_capacity(nodes.len());
    let mut index = 0;
    while index < nodes.len() {
        match &nodes[index] {
            Dep::Token(operator) if operator == "||" => {
                let Some(Dep::Group(children)) = nodes.get(index + 1) else {
                    return Err(DepError(
                        "disjunction operator is missing its group".to_string(),
                    ));
                };
                let mut disjunction = vec![Dep::token("||")];
                disjunction.extend(opconvert_sequence(children, depth + 1)?);
                result.push(Dep::Group(disjunction));
                index += 2;
            }
            Dep::Group(children) => {
                result.push(Dep::Group(opconvert_sequence(children, depth + 1)?));
                index += 1;
            }
            node => {
                result.push(node.clone());
                index += 1;
            }
        }
    }
    Ok(result)
}

fn is_disjunction(nodes: &[Dep]) -> bool {
    matches!(nodes.first(), Some(Dep::Token(operator)) if operator == "||")
}

fn dep_node_count(nodes: &[Dep], depth: usize) -> Result<usize, DepError> {
    if depth > MAX_DEP_DEPTH {
        return Err(DepError(format!(
            "dependency nesting exceeds {MAX_DEP_DEPTH} levels"
        )));
    }
    let mut count = 0usize;
    for node in nodes {
        count = count
            .checked_add(1)
            .ok_or_else(|| DepError("dependency node count overflow".to_string()))?;
        if let Dep::Group(children) = node {
            count = count
                .checked_add(dep_node_count(children, depth + 1)?)
                .ok_or_else(|| DepError("dependency node count overflow".to_string()))?;
        }
        if count > MAX_DEP_NODES {
            return Err(DepError(format!(
                "dependency structure exceeds {MAX_DEP_NODES} nodes"
            )));
        }
    }
    Ok(count)
}

fn normalized_disjunction(nodes: &[Dep], depth: usize) -> Result<Dep, DepError> {
    if !is_disjunction(nodes) {
        return Err(DepError(
            "nested conjunction found where a disjunction was required".to_string(),
        ));
    }
    let mut normalized = vec![Dep::token("||")];
    for element in &nodes[1..] {
        match element {
            Dep::Group(children) => {
                if children.is_empty() || is_disjunction(children) {
                    return Err(DepError(
                        "invalid nested dependency group in disjunction".to_string(),
                    ));
                }
                let converted = dnf_convert_inner(children, depth + 1)?;
                if let [Dep::Group(disjunction)] = converted.as_slice()
                    && is_disjunction(disjunction)
                {
                    normalized.extend(disjunction[1..].iter().cloned());
                } else {
                    normalized.push(Dep::Group(converted));
                }
            }
            node => normalized.push(node.clone()),
        }
    }
    Ok(Dep::Group(normalized))
}

fn dnf_convert_inner(dep_struct: &[Dep], depth: usize) -> Result<Vec<Dep>, DepError> {
    if depth > MAX_DEP_DEPTH {
        return Err(DepError(format!(
            "dependency nesting exceeds {MAX_DEP_DEPTH} levels"
        )));
    }
    let normalized_top = if is_disjunction(dep_struct) {
        vec![Dep::Group(dep_struct.to_vec())]
    } else {
        dep_struct.to_vec()
    };
    let mut conjunction = Vec::new();
    let mut disjunctions = Vec::new();

    for node in normalized_top {
        match node {
            Dep::Group(children) => {
                disjunctions.push(normalized_disjunction(&children, depth + 1)?);
            }
            Dep::Token(operator) if operator == "||" => {
                return Err(DepError(
                    "disjunction operator is missing its canonical group".to_string(),
                ));
            }
            node => conjunction.push(node),
        }
    }

    if !disjunctions.is_empty() && (!conjunction.is_empty() || disjunctions.len() > 1) {
        let mut rows = vec![conjunction];
        for disjunction in disjunctions {
            let Dep::Group(nodes) = disjunction else {
                unreachable!("disjunctions are canonical groups")
            };
            let choices = &nodes[1..];
            let alternative_count = rows
                .len()
                .checked_mul(choices.len())
                .ok_or_else(|| DepError("DNF alternative count overflow".to_string()))?;
            if alternative_count > MAX_DNF_ALTERNATIVES {
                return Err(DepError(format!(
                    "DNF expansion exceeds {MAX_DNF_ALTERNATIVES} alternatives"
                )));
            }

            let mut expanded = Vec::with_capacity(alternative_count);
            let mut output_nodes = 0usize;
            let choice_nodes = choices
                .iter()
                .map(|choice| match choice {
                    Dep::Group(children) if !is_disjunction(children) => {
                        dep_node_count(children, 0)
                    }
                    node => dep_node_count(std::slice::from_ref(node), 0),
                })
                .collect::<Result<Vec<_>, _>>()?;
            for row in &rows {
                let row_nodes = dep_node_count(row, 0)?;
                for (choice, added) in choices.iter().zip(&choice_nodes) {
                    output_nodes = output_nodes
                        .checked_add(row_nodes + added)
                        .ok_or_else(|| DepError("DNF output size overflow".to_string()))?;
                    if output_nodes > MAX_DNF_OUTPUT_NODES {
                        return Err(DepError(format!(
                            "DNF output exceeds {MAX_DNF_OUTPUT_NODES} nodes"
                        )));
                    }

                    let mut next = row.clone();
                    match choice {
                        Dep::Group(children) if !is_disjunction(children) => {
                            next.extend(children.iter().cloned());
                        }
                        node => next.push(node.clone()),
                    }
                    expanded.push(next);
                }
            }
            rows = expanded;
        }

        let mut disjunction = vec![Dep::token("||")];
        disjunction.extend(rows.into_iter().map(Dep::Group));
        Ok(vec![Dep::Group(disjunction)])
    } else {
        conjunction.extend(disjunctions);
        Ok(conjunction)
    }
}

/// Converts a canonical dependency structure to disjunctive normal form.
/// Expansion is capped to avoid attacker-controlled combinatorial growth.
pub fn dnf_convert(dep_struct: &[Dep]) -> Result<Vec<Dep>, DepError> {
    dep_node_count(dep_struct, 0)?;
    let result = dnf_convert_inner(dep_struct, 0)?;
    dep_node_count(&result, 0)?;
    Ok(result)
}

fn collect_atom_cps(nodes: &[Dep], cps: &mut BTreeSet<String>) {
    for node in nodes {
        match node {
            Dep::Token(token) if token != "||" => {
                if let Ok(atom) = Atom::parse_with_options(token, DEPENDENCY_ATOM_OPTIONS)
                    && atom.blocker.is_none()
                {
                    cps.insert(atom.cp());
                }
            }
            Dep::Group(children) => collect_atom_cps(children, cps),
            Dep::Token(_) => {}
        }
    }
}

/// Combines only connected, overlapping disjunction groups through DNF and
/// eliminates duplicate groups. Unrelated groups are left unexpanded.
pub fn overlap_dnf(dep_struct: &[Dep]) -> Result<Vec<Dep>, DepError> {
    dep_node_count(dep_struct, 0)?;

    let mut passthrough = Vec::new();
    let mut disjunctions: Vec<(usize, Dep, BTreeSet<String>)> = Vec::new();
    for (position, node) in dep_struct.iter().enumerate() {
        match node {
            Dep::Group(children) if is_disjunction(children) => {
                let mut cps = BTreeSet::new();
                collect_atom_cps(children, &mut cps);
                if cps.is_empty() {
                    passthrough.push(node.clone());
                } else {
                    disjunctions.push((position, node.clone(), cps));
                }
            }
            Dep::Group(_) => {
                return Err(DepError(
                    "nested conjunction found at dependency top level".to_string(),
                ));
            }
            node => passthrough.push(node.clone()),
        }
    }
    if disjunctions.len() < 2 {
        return Ok(dep_struct.to_vec());
    }

    let mut cp_groups: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (index, (_, _, cps)) in disjunctions.iter().enumerate() {
        for cp in cps {
            cp_groups.entry(cp).or_default().push(index);
        }
    }

    let mut visited = vec![false; disjunctions.len()];
    let mut converted = Vec::new();
    let mut had_overlap = false;
    for start in 0..disjunctions.len() {
        if visited[start] {
            continue;
        }
        visited[start] = true;
        let mut queue = VecDeque::from([start]);
        let mut component = Vec::new();
        while let Some(index) = queue.pop_front() {
            component.push(index);
            for cp in &disjunctions[index].2 {
                for &neighbor in &cp_groups[cp.as_str()] {
                    if !visited[neighbor] {
                        visited[neighbor] = true;
                        queue.push_back(neighbor);
                    }
                }
            }
        }
        component.sort_by_key(|index| disjunctions[*index].0);
        if component.len() > 1 {
            had_overlap = true;
        }

        let mut unique = Vec::new();
        let mut seen = HashSet::new();
        for index in component {
            let node = disjunctions[index].1.clone();
            if seen.insert(node.clone()) {
                unique.push(node);
            }
        }
        if unique.len() > 1 {
            converted.extend(dnf_convert(&unique)?);
        } else {
            converted.extend(unique);
        }
    }

    if !had_overlap {
        Ok(dep_struct.to_vec())
    } else {
        passthrough.extend(converted);
        Ok(passthrough)
    }
}

struct AffectingUseParser<'a> {
    tokens: Vec<&'a str>,
    position: usize,
    target: &'a str,
    active_flags: Vec<String>,
    affecting: BTreeSet<String>,
    /// The flags in the order Portage's `affecting_use.add` meets them: a
    /// conditional's flag when its group closes holding the target, inner
    /// groups first (dep/__init__.py:3663-3690).
    added: Vec<String>,
    /// How many target atoms the parser has met.
    found: usize,
}

impl AffectingUseParser<'_> {
    fn parse_sequence(&mut self, nested: bool, depth: usize) -> Result<(), DepError> {
        if depth > MAX_DEP_DEPTH {
            return Err(DepError(format!(
                "dependency nesting exceeds {MAX_DEP_DEPTH} levels"
            )));
        }
        while let Some(&token) = self.tokens.get(self.position) {
            match token {
                ")" if nested => {
                    self.position += 1;
                    return Ok(());
                }
                ")" => return Err(malformed(&self.tokens.join(" "))),
                "(" => {
                    self.position += 1;
                    self.parse_sequence(true, depth + 1)?;
                }
                "||" => {
                    self.position += 1;
                    self.parse_required_group(depth + 1)?;
                }
                conditional if conditional.ends_with('?') => {
                    let flag = conditional
                        .strip_prefix('!')
                        .unwrap_or(conditional)
                        .strip_suffix('?')
                        .unwrap_or(conditional);
                    if !valid_use_flag(flag) {
                        return Err(DepError(format!(
                            "invalid use flag '{flag}' in conditional '{conditional}'"
                        )));
                    }
                    self.position += 1;
                    self.active_flags.push(flag.to_string());
                    let found = self.found;
                    let result = self.parse_required_group(depth + 1);
                    self.active_flags.pop();
                    result?;
                    if self.found > found && !self.added.iter().any(|added| added == flag) {
                        self.added.push(flag.to_string());
                    }
                }
                atom => {
                    if atom == self.target {
                        self.affecting.extend(self.active_flags.iter().cloned());
                        self.found += 1;
                    }
                    self.position += 1;
                }
            }
        }
        if nested {
            Err(malformed(&self.tokens.join(" ")))
        } else {
            Ok(())
        }
    }

    fn parse_required_group(&mut self, depth: usize) -> Result<(), DepError> {
        if self.tokens.get(self.position) != Some(&"(") {
            return Err(malformed(&self.tokens.join(" ")));
        }
        self.position += 1;
        self.parse_sequence(true, depth)
    }
}

/// Returns the USE flags whose conditionals govern occurrences of `target`.
pub fn extract_affecting_use(
    depstr: &str,
    target: &str,
    _eapi: Option<&str>,
) -> Result<BTreeSet<String>, DepError> {
    Ok(affecting_use_parser(depstr, target)?.affecting)
}

/// [`extract_affecting_use`]'s flags in the order Portage adds them to its
/// `affecting_use` set, which decides the set's iteration order where two
/// flags collide.
pub fn extract_affecting_use_ordered(depstr: &str, target: &str) -> Result<Vec<String>, DepError> {
    Ok(affecting_use_parser(depstr, target)?.added)
}

fn affecting_use_parser<'a>(
    depstr: &'a str,
    target: &'a str,
) -> Result<AffectingUseParser<'a>, DepError> {
    validate_dep_input(depstr)?;
    let mut parser = AffectingUseParser {
        tokens: depstr.split_whitespace().collect(),
        position: 0,
        target,
        active_flags: Vec::new(),
        affecting: BTreeSet::new(),
        added: Vec::new(),
        found: 0,
    };
    parser.parse_sequence(false, 0)?;
    Ok(parser)
}

/// Returns whether an atom has the same package key as a known libc provider.
pub fn is_libc_atom(atom: &Atom, libc_deps: &[Atom]) -> bool {
    libc_deps.iter().any(|libc| atom.cp() == libc.cp())
}

/// Removes dependencies on known libc providers, intentionally matching by
/// package key rather than version, slot, or USE constraints.
pub fn strip_libc_deps(dep_struct: &mut Vec<Atom>, libc_deps: &[Atom]) {
    dep_struct.retain(|atom| !is_libc_atom(atom, libc_deps));
}

fn split_valid_cpv(input: &str) -> Result<(String, String), DepError> {
    let (cp, version) = split_cpv(input);
    let version = version.ok_or_else(|| DepError(format!("invalid CPV: {input}")))?;
    let validation_atom = if cp.contains('/') {
        cp.clone()
    } else {
        format!("__standalone__/{cp}")
    };
    Atom::parse(&validation_atom).map_err(|_| DepError(format!("invalid CPV: {input}")))?;
    Ok((cp, version))
}

/// Compares two category/package-version strings and rejects non-CPV input.
pub fn cpvequal(left: &str, right: &str) -> Result<bool, DepError> {
    let (left_cp, left_version) = split_valid_cpv(left)?;
    let (right_cp, right_version) = split_valid_cpv(right)?;
    Ok(left_cp == right_cp && vercmp(&left_version, &right_version) == Ordering::Equal)
}

// ----------------------------------------------------------------------------
// check_required_use (portage.dep.check_required_use) — boolean satisfaction
// ----------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct RequiredUseEapi {
    at_most_one_of: bool,
    empty_groups_always_true: bool,
}

/// Maps an EAPI string to the REQUIRED_USE feature gates this port needs.
fn required_use_eapi(eapi: Option<&str>) -> RequiredUseEapi {
    match eapi {
        // Permissive default matching Portage's `_get_eapi_attrs(None)`:
        // at-most-one-of is allowed, but empty groups are NOT always true.
        None => RequiredUseEapi {
            at_most_one_of: true,
            empty_groups_always_true: false,
        },
        Some("0" | "1" | "2" | "3" | "4") => RequiredUseEapi {
            at_most_one_of: false,
            empty_groups_always_true: true,
        },
        Some("5" | "6") => RequiredUseEapi {
            at_most_one_of: true,
            empty_groups_always_true: true,
        },
        _ => RequiredUseEapi {
            at_most_one_of: true,
            empty_groups_always_true: false,
        },
    }
}

#[derive(Clone)]
enum StackItem {
    Bool(bool),
    Op(String),
}

/// Port of `portage.dep.check_required_use` (boolean result): checks whether
/// `use_` satisfies `required_use`. `iuse_match` reports whether a flag is a
/// known IUSE flag. Returns an error for malformed strings or unknown flags,
/// matching Portage's `InvalidDependString` behavior.
pub fn check_required_use(
    required_use: &str,
    use_: &[&str],
    iuse_match: impl Fn(&str) -> bool,
    eapi: Option<&str>,
) -> Result<bool, DepError> {
    required_use_tree(required_use, use_, iuse_match, eapi).map(|tree| tree.satisfied())
}

/// One node of the tree `check_required_use` returns: a flag
/// (`_RequiredUseLeaf`) or a group (`_RequiredUseBranch`).
#[derive(Debug)]
enum RequiredUseNode {
    Leaf {
        token: String,
        satisfied: bool,
    },
    Branch {
        operator: Option<String>,
        parent: Option<usize>,
        children: Vec<usize>,
        satisfied: bool,
    },
}

/// The tree `portage.dep.check_required_use` returns: its truth is whether
/// REQUIRED_USE holds, and `tounicode()` the constraints that do not.
#[derive(Debug)]
pub struct RequiredUseTree {
    nodes: Vec<RequiredUseNode>,
}

impl RequiredUseTree {
    const ROOT: usize = 0;

    /// Whether the USE flags satisfy every constraint (`bool(tree)`).
    pub fn satisfied(&self) -> bool {
        self.node_satisfied(Self::ROOT)
    }

    /// `tree.tounicode()`: the unsatisfied constraints, the whole group
    /// kept under a `||`, `^^` or `??`.
    pub fn unsatisfied(&self) -> String {
        self.tounicode(Self::ROOT)
    }

    fn node_satisfied(&self, index: usize) -> bool {
        match &self.nodes[index] {
            RequiredUseNode::Leaf { satisfied, .. } | RequiredUseNode::Branch { satisfied, .. } => {
                *satisfied
            }
        }
    }

    fn operator(&self, index: usize) -> Option<&str> {
        match &self.nodes[index] {
            RequiredUseNode::Branch { operator, .. } => operator.as_deref(),
            RequiredUseNode::Leaf { .. } => None,
        }
    }

    fn parent(&self, index: usize) -> Option<usize> {
        match &self.nodes[index] {
            RequiredUseNode::Branch { parent, .. } => *parent,
            RequiredUseNode::Leaf { .. } => None,
        }
    }

    fn children(&self, index: usize) -> &[usize] {
        match &self.nodes[index] {
            RequiredUseNode::Branch { children, .. } => children,
            RequiredUseNode::Leaf { .. } => &[],
        }
    }

    fn children_mut(&mut self, index: usize) -> &mut Vec<usize> {
        match &mut self.nodes[index] {
            RequiredUseNode::Branch { children, .. } => children,
            RequiredUseNode::Leaf { .. } => unreachable!("a leaf has no children"),
        }
    }

    fn set_satisfied(&mut self, index: usize, value: bool) {
        if let RequiredUseNode::Branch { satisfied, .. } = &mut self.nodes[index] {
            *satisfied = value;
        }
    }

    fn set_parent(&mut self, index: usize, value: usize) {
        if let RequiredUseNode::Branch { parent, .. } = &mut self.nodes[index] {
            *parent = Some(value);
        }
    }

    fn add_branch(&mut self, parent: usize, operator: Option<String>) -> usize {
        let index = self.nodes.len();
        self.nodes.push(RequiredUseNode::Branch {
            operator,
            parent: Some(parent),
            children: Vec::new(),
            satisfied: false,
        });
        self.children_mut(parent).push(index);
        index
    }

    /// Moves `node`'s children up to its parent, in its place (it is the
    /// parent's last child).
    fn splice_into_parent(&mut self, node: usize, parent: usize) {
        self.children_mut(parent).pop();
        let children = self.children(node).to_vec();
        for child in children {
            self.children_mut(parent).push(child);
            self.set_parent(child, parent);
        }
    }

    fn tounicode(&self, index: usize) -> String {
        let RequiredUseNode::Branch {
            operator,
            parent,
            children,
            ..
        } = &self.nodes[index]
        else {
            let RequiredUseNode::Leaf { token, .. } = &self.nodes[index] else {
                unreachable!()
            };
            return token.clone();
        };
        let include_parens = parent.is_some();
        let mut tokens: Vec<String> = Vec::new();
        if let Some(operator) = operator {
            tokens.push(operator.clone());
        }
        if include_parens {
            tokens.push("(".to_string());
        }
        let mut complex_nesting = false;
        let mut node = Some(index);
        while let Some(current) = node {
            if matches!(self.operator(current), Some("||" | "^^" | "??")) {
                complex_nesting = true;
                break;
            }
            node = self.parent(current);
        }
        for child in children {
            if complex_nesting || !self.node_satisfied(*child) {
                tokens.push(self.tounicode(*child));
            }
        }
        if include_parens {
            tokens.push(")".to_string());
        }
        tokens.join(" ")
    }
}

/// `portage.dep.check_required_use`, returning its tree (see
/// [`RequiredUseTree`]).
pub fn required_use_tree(
    required_use: &str,
    use_: &[&str],
    iuse_match: impl Fn(&str) -> bool,
    eapi: Option<&str>,
) -> Result<RequiredUseTree, DepError> {
    let attrs = required_use_eapi(eapi);
    let valid_operators: &[&str] = if attrs.at_most_one_of {
        &["||", "^^", "??"]
    } else {
        &["||", "^^"]
    };
    let use_set: HashSet<&str> = use_.iter().copied().collect();

    let is_active = |token: &str| -> Result<bool, DepError> {
        let (flag, is_negated) = match token.strip_prefix('!') {
            Some(rest) => (rest, true),
            None => (token, false),
        };
        if flag.is_empty() || !iuse_match(flag) {
            if !attrs.at_most_one_of && flag == "?" {
                return Err(DepError(format!(
                    "Operator '??' is not supported with EAPI '{}'",
                    eapi.unwrap_or("")
                )));
            }
            return Err(DepError(format!("USE flag '{flag}' is not in IUSE")));
        }
        Ok((use_set.contains(flag) && !is_negated) || (!use_set.contains(flag) && is_negated))
    };

    let is_satisfied = |operator: &str, argument: &[bool]| -> bool {
        if argument.is_empty() && attrs.empty_groups_always_true {
            return true;
        }
        match operator {
            "||" => argument.contains(&true),
            "^^" => argument.iter().filter(|&&v| v).count() == 1,
            "??" => argument.iter().filter(|&&v| v).count() <= 1,
            _ => !argument.contains(&false), // trailing '?'
        }
    };

    let mut tree = RequiredUseTree {
        nodes: vec![RequiredUseNode::Branch {
            operator: None,
            parent: None,
            children: Vec::new(),
            satisfied: false,
        }],
    };
    let mut node = RequiredUseTree::ROOT;
    let mut level = 0usize;
    let mut stack: Vec<Vec<StackItem>> = vec![Vec::new()];
    let mut need_bracket = false;

    for token in required_use.split_whitespace() {
        if token == "(" {
            if !need_bracket {
                node = tree.add_branch(node, None);
            }
            need_bracket = false;
            stack.push(Vec::new());
            level += 1;
        } else if token == ")" {
            if need_bracket || level == 0 {
                return Err(malformed(required_use));
            }
            level -= 1;
            let l = stack.pop().expect("child level present");
            let l_bools: Vec<bool> = l
                .iter()
                .map(|item| match item {
                    StackItem::Bool(b) => *b,
                    StackItem::Op(_) => false,
                })
                .collect();
            let parent = tree.parent(node).ok_or_else(|| malformed(required_use))?;

            let mut op: Option<String> = None;
            if let Some(StackItem::Op(token)) = stack[level].last().cloned() {
                if valid_operators.contains(&token.as_str()) {
                    stack[level].pop();
                    let satisfied = is_satisfied(&token, &l_bools);
                    stack[level].push(StackItem::Bool(satisfied));
                    tree.set_satisfied(node, satisfied);
                    op = Some(token);
                } else if token.ends_with('?') {
                    stack[level].pop();
                    if is_active(&token[..token.len() - 1])? {
                        let satisfied = is_satisfied(&token, &l_bools);
                        stack[level].push(StackItem::Bool(satisfied));
                        tree.set_satisfied(node, satisfied);
                        op = Some(token);
                    } else {
                        // An inactive conditional contributes nothing.
                        tree.set_satisfied(node, true);
                        tree.children_mut(parent).pop();
                        node = parent;
                        continue;
                    }
                }
            }

            match op {
                None => {
                    let satisfied = !l_bools.contains(&false);
                    tree.set_satisfied(node, satisfied);
                    if !l.is_empty() {
                        stack[level].push(StackItem::Bool(satisfied));
                    }
                    let parent_operator = tree.operator(parent).unwrap_or_default();
                    if tree.children(node).len() <= 1 || !valid_operators.contains(&parent_operator)
                    {
                        tree.splice_into_parent(node, parent);
                    }
                }
                Some(_) if tree.children(node).is_empty() => {
                    tree.children_mut(parent).pop();
                }
                Some(op)
                    if tree.children(node).len() == 1 && valid_operators.contains(&op.as_str()) =>
                {
                    tree.children_mut(parent).pop();
                    let only = tree.children(node)[0];
                    tree.children_mut(parent).push(only);
                    if matches!(tree.nodes[only], RequiredUseNode::Branch { .. }) {
                        tree.set_parent(only, parent);
                        node = only;
                        let node_parent_operator = tree.operator(parent).unwrap_or_default();
                        if tree.operator(node).is_none()
                            && !valid_operators.contains(&node_parent_operator)
                        {
                            tree.splice_into_parent(node, parent);
                        }
                    }
                }
                Some(_) => {}
            }
            node = tree.parent(node).ok_or_else(|| malformed(required_use))?;
        } else if valid_operators.contains(&token) || token.ends_with('?') {
            if need_bracket {
                return Err(malformed(required_use));
            }
            need_bracket = true;
            stack[level].push(StackItem::Op(token.to_string()));
            node = tree.add_branch(node, Some(token.to_string()));
        } else {
            if need_bracket {
                return Err(malformed(required_use));
            }
            let satisfied = is_active(token)?;
            stack[level].push(StackItem::Bool(satisfied));
            let index = tree.nodes.len();
            tree.nodes.push(RequiredUseNode::Leaf {
                token: token.to_string(),
                satisfied,
            });
            tree.children_mut(node).push(index);
        }
    }

    if level != 0 || need_bracket {
        return Err(malformed(required_use));
    }

    let top = stack.pop().expect("base level present");
    let satisfied = !top
        .iter()
        .any(|item| matches!(item, StackItem::Bool(false)));
    tree.set_satisfied(RequiredUseTree::ROOT, satisfied);
    Ok(tree)
}
