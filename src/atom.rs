use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtomParseOptions {
    pub allow_wildcard: bool,
    pub allow_repo: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Blocker {
    Weak,
    Strong,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Operator {
    Equal,
    EqualGlob,
    Greater,
    GreaterEqual,
    Less,
    LessEqual,
    Tilde,
}

impl Operator {
    pub fn as_portage_str(self) -> &'static str {
        match self {
            Self::Equal => "=",
            Self::EqualGlob => "=*",
            Self::Greater => ">",
            Self::GreaterEqual => ">=",
            Self::Less => "<",
            Self::LessEqual => "<=",
            Self::Tilde => "~",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SlotDependency {
    pub slot: Option<String>,
    pub sub_slot: Option<String>,
    pub operator: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Atom {
    pub blocker: Option<Blocker>,
    pub operator: Option<Operator>,
    pub category: String,
    pub package: String,
    pub version: Option<String>,
    pub slot: Option<SlotDependency>,
    pub use_deps: Option<String>,
    pub repo: Option<String>,
    /// The build id of an `=cat/pkg-1-2` style atom: Portage's `_cp`
    /// regex takes an optional `-<version>` after the package name, and
    /// `Atom.__init__` (allow_build_id) moves the last `-N` into
    /// `build_id`, leaving cpv `cat/pkg-1` and cp `cat/pkg`.
    pub build_id: Option<String>,
}

/// A map whose package keys may contain `*` in the category or package name.
/// Exact values are merged first, followed by matching wildcard values in
/// insertion order, matching Portage's `ExtendedAtomDict(dict)` behavior.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtendedAtomMap<K, V> {
    normal: BTreeMap<String, BTreeMap<K, V>>,
    extended: Vec<(String, BTreeMap<K, V>)>,
}

impl<K: Ord, V> ExtendedAtomMap<K, V> {
    pub fn new() -> Self {
        Self {
            normal: BTreeMap::new(),
            extended: Vec::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.normal.len() + self.extended.len()
    }

    pub fn is_empty(&self) -> bool {
        self.normal.is_empty() && self.extended.is_empty()
    }

    pub fn insert(
        &mut self,
        cp: impl Into<String>,
        value: BTreeMap<K, V>,
    ) -> Option<BTreeMap<K, V>> {
        let cp = cp.into();
        if cp.contains('*') {
            if let Some((_, current)) = self.extended.iter_mut().find(|(key, _)| key == &cp) {
                return Some(std::mem::replace(current, value));
            }
            self.extended.push((cp, value));
            None
        } else {
            self.normal.insert(cp, value)
        }
    }

    pub fn entry_or_default(&mut self, cp: impl Into<String>) -> &mut BTreeMap<K, V> {
        let cp = cp.into();
        if cp.contains('*') {
            if let Some(index) = self.extended.iter().position(|(key, _)| key == &cp) {
                return &mut self.extended[index].1;
            }
            self.extended.push((cp, BTreeMap::new()));
            &mut self.extended.last_mut().expect("entry was inserted").1
        } else {
            self.normal.entry(cp).or_default()
        }
    }
}

impl<K: Ord + Clone, V: Clone> ExtendedAtomMap<K, V> {
    pub fn get(&self, cp: &str) -> Option<BTreeMap<K, V>> {
        if cp.contains('*') {
            return self
                .extended
                .iter()
                .find(|(key, _)| key == cp)
                .map(|(_, value)| value.clone());
        }

        let mut result = BTreeMap::new();
        let mut matched = false;
        if let Some(value) = self.normal.get(cp) {
            result.extend(value.clone());
            matched = true;
        }
        for (pattern, value) in &self.extended {
            if extended_cp_match(pattern, cp) {
                result.extend(value.clone());
                matched = true;
            }
        }
        matched.then_some(result)
    }
}

impl<K: Ord, V> Default for ExtendedAtomMap<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

fn extended_cp_match(pattern: &str, cp: &str) -> bool {
    let (Some((pattern_category, pattern_package)), Some((category, package))) =
        (pattern.split_once('/'), cp.split_once('/'))
    else {
        return false;
    };
    !pattern_package.contains('/')
        && !package.contains('/')
        && wildcard_component_match(pattern_category, category)
        && wildcard_component_match(pattern_package, package)
}

fn wildcard_component_match(pattern: &str, value: &str) -> bool {
    let pattern = pattern.as_bytes();
    let value = value.as_bytes();
    let (mut pattern_index, mut value_index) = (0, 0);
    let (mut star, mut star_value_index) = (None, 0);

    while value_index < value.len() {
        if pattern.get(pattern_index) == value.get(value_index) {
            pattern_index += 1;
            value_index += 1;
        } else if pattern.get(pattern_index) == Some(&b'*') {
            star = Some(pattern_index);
            pattern_index += 1;
            star_value_index = value_index;
        } else if let Some(star_index) = star {
            pattern_index = star_index + 1;
            star_value_index += 1;
            value_index = star_value_index;
        } else {
            return false;
        }
    }
    pattern[pattern_index..].iter().all(|byte| *byte == b'*')
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AtomError {
    Empty,
    NonAscii,
    InvalidBlocker,
    InvalidRepository,
    RepositoryNotAllowed,
    InvalidUseDependency,
    InvalidSlot,
    InvalidCategoryPackage,
    WildcardNotAllowed,
    InvalidVersion,
    VersionWithoutOperator,
    OperatorRequiresVersion,
}

impl fmt::Display for AtomError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::Empty => "empty atom",
            Self::NonAscii => "atom contains non-ASCII characters",
            Self::InvalidBlocker => "invalid blocker prefix",
            Self::InvalidRepository => "invalid repository qualifier",
            Self::RepositoryNotAllowed => "repository qualifier is not allowed",
            Self::InvalidUseDependency => "invalid USE dependency",
            Self::InvalidSlot => "invalid slot dependency",
            Self::InvalidCategoryPackage => "invalid category/package name",
            Self::WildcardNotAllowed => "wildcard atom is not allowed",
            Self::InvalidVersion => "invalid version component",
            Self::VersionWithoutOperator => "versioned package atom requires an operator",
            Self::OperatorRequiresVersion => "operator atom requires a version",
        };
        f.write_str(message)
    }
}

impl std::error::Error for AtomError {}

pub const DEPENDENCY_ATOM_OPTIONS: AtomParseOptions = AtomParseOptions {
    allow_wildcard: false,
    allow_repo: true,
};

/// portage.dep `is_valid_package_atom`'s category test: whether the part
/// before any `:` holds a `/` (`"/" in x.split(":")[0]`).
pub fn names_category(atom: &str) -> bool {
    atom.split(':').next().unwrap_or_default().contains('/')
}

/// portage.dep `insert_category_into_atom`: `category/` inserted before the
/// first `[*\w]` character, `None` when there is none.
pub fn insert_category_into_atom(atom: &str, category: &str) -> Option<String> {
    let start = atom.find(|c: char| c == '*' || c == '_' || c.is_alphanumeric())?;
    Some(format!("{}{category}/{}", &atom[..start], &atom[start..]))
}

/// dep_expand.py:22-46 (`dep_expand(mydep, ...)`) for a string argument that
/// names no category: a leading `*` is dropped (:24-26), `null/` goes before
/// the first `\w` (:27-35), and the result is parsed as `Atom(mydep,
/// allow_repo=True)`, or, when only that parses, as `Atom("=" + mydep, ...)`
/// with `=` also put before `orig_dep` (:36-43). Returns that `orig_dep` and
/// the `null/` atom, whose `package` is the name cpv_expand looks up
/// (:44-46). `None` when the argument names a category (`has_cat`, :27) or
/// neither form parses (dep_expand raises InvalidAtom).
pub fn dep_expand_null_atom(mydep: &str) -> Option<(String, Atom)> {
    let orig_dep = mydep.strip_prefix('*').unwrap_or(mydep);
    if names_category(orig_dep) {
        return None;
    }
    let null_dep = match orig_dep.find(|c: char| c == '_' || c.is_alphanumeric()) {
        Some(start) => format!("{}null/{}", &orig_dep[..start], &orig_dep[start..]),
        None => orig_dep.to_string(),
    };
    let options = AtomParseOptions {
        allow_wildcard: false,
        allow_repo: true,
    };
    match Atom::parse_with_options(&null_dep, options) {
        Ok(atom) => Some((orig_dep.to_string(), atom)),
        Err(_) => Atom::parse_with_options(&format!("={null_dep}"), options)
            .ok()
            .map(|atom| (format!("={orig_dep}"), atom)),
    }
}

/// portage.dep `is_valid_package_atom(x, allow_repo)`: an argument that
/// names no category gets the dummy one from `insert_category_into_atom(x,
/// "cat")`, then `isvalidatom(x, allow_blockers=False, allow_repo)` (no
/// wildcards).
pub fn is_valid_package_atom(atom: &str, allow_repo: bool) -> bool {
    parse_package_atom(atom, allow_repo).is_some()
}

/// The atom `is_valid_package_atom` accepts, parsed with `cat/` inserted when
/// it names no category; `None` when it is not a valid package atom.
pub fn parse_package_atom(atom: &str, allow_repo: bool) -> Option<Atom> {
    let candidate = if names_category(atom) {
        atom.to_string()
    } else {
        insert_category_into_atom(atom, "cat").unwrap_or_else(|| atom.to_string())
    };
    Atom::parse_with_options(
        &candidate,
        AtomParseOptions {
            allow_wildcard: false,
            allow_repo,
        },
    )
    .ok()
    .filter(|parsed| parsed.blocker.is_none())
}

impl Atom {
    pub fn parse(input: &str) -> Result<Self, AtomError> {
        Self::parse_with_options(input, AtomParseOptions::default())
    }

    pub fn parse_with_options(input: &str, options: AtomParseOptions) -> Result<Self, AtomError> {
        let atom = Self::parse_syntax(input, options)?;
        if atom.conflicting_use_default().is_some() {
            return Err(AtomError::InvalidUseDependency);
        }
        Ok(atom)
    }

    /// The USE dependency item Portage's `_use_dep.__init__`
    /// (portage/dep/__init__.py) refuses once the atom regex has matched,
    /// raising `InvalidAtom(_("Invalid use dep: '%s'") % (x,))`: an item
    /// whose missing-flag default conflicts with an earlier item for the same
    /// flag. It tracks missing_enabled (`(+)`), missing_disabled (`(-)`) and
    /// no_default (no default): `(+)` conflicts with missing_disabled or
    /// no_default, `(-)` with missing_enabled or no_default, and no default
    /// with missing_enabled or missing_disabled. Checked against emerge:
    /// `[x(+),x]`, `[x,x(+)]` and `[x(-),x]` are invalid, while a flag
    /// repeated with the same default (`[x?,!x=]`, `[x,-x]`) is accepted.
    pub fn conflicting_use_default(&self) -> Option<&str> {
        let body = self.use_deps.as_deref()?;
        let body = body.strip_prefix('[')?.strip_suffix(']')?;
        let mut missing_enabled: Vec<String> = Vec::new();
        let mut missing_disabled: Vec<String> = Vec::new();
        let mut no_default: Vec<String> = Vec::new();
        body.split(',').find(|item| {
            let Some(UseDepItem { flag, default, .. }) = UseDepItem::parse(item) else {
                return false;
            };
            let (own, others): (&mut Vec<String>, [&Vec<String>; 2]) = match default {
                Some("(+)") => (&mut missing_enabled, [&missing_disabled, &no_default]),
                Some(_) => (&mut missing_disabled, [&missing_enabled, &no_default]),
                None => (&mut no_default, [&missing_enabled, &missing_disabled]),
            };
            if others.iter().any(|set| set.contains(&flag)) {
                return true;
            }
            own.push(flag);
            false
        })
    }

    /// Parses the atom's syntax (Portage's atom regex and its component
    /// checks) without `_use_dep`'s conflicting-default rule.
    pub fn parse_syntax(input: &str, options: AtomParseOptions) -> Result<Self, AtomError> {
        if input.is_empty() {
            return Err(AtomError::Empty);
        }
        if !input.is_ascii() || input.bytes().any(|b| b.is_ascii_control()) {
            return Err(AtomError::NonAscii);
        }

        let (blocker, rest) = strip_blocker(input)?;
        let (mut operator, rest) = strip_operator(rest);
        let (rest, use_deps) = strip_use_deps(rest)?;
        let (rest, repo) = strip_repo(rest, options.allow_repo)?;
        let (rest, slot) = strip_slot(rest)?;
        let (category, package_version) = split_category_package(rest)?;

        if category.contains('*') {
            if !options.allow_wildcard {
                return Err(AtomError::WildcardNotAllowed);
            }
            validate_wildcard_name(category)?;
        } else {
            validate_name(category)?;
        }

        let glob_version =
            matches!(operator, Some(Operator::Equal)) && package_version.ends_with('*');
        if glob_version {
            operator = Some(Operator::EqualGlob);
        } else if operator.is_some() && package_version.ends_with('*') && !options.allow_wildcard {
            // Portage's atom regex only allows the trailing `*` in its
            // `(?P<star>=cpv\*)` branch; `~`, `<`, `>` and friends take a
            // plain cpv.
            return Err(AtomError::InvalidVersion);
        }

        let (package, version, build_id) = if operator.is_some() {
            split_package_version(package_version, glob_version, options.allow_wildcard)?
        } else if looks_versioned(package_version, false) {
            // Without an operator, Atom's extended (wildcard) syntax matches
            // the package part with `[\w+*][\w+*-]*?` and has no version
            // part, so only a strict `_vr` tail marks a version: a "-*" tail
            // is part of the name.
            return Err(AtomError::VersionWithoutOperator);
        } else {
            (package_version.to_string(), None, None)
        };

        if package.contains('*') {
            if !options.allow_wildcard {
                return Err(AtomError::WildcardNotAllowed);
            }
            validate_wildcard_name(&package)?;
        } else {
            validate_name(&package)?;
            // Portage parses atoms without an EAPI, so `_get_atom_re` uses
            // `_pkg['dots_disallowed_in_PN']` (`[\w+][\w+-]*?`): a package
            // name never contains a dot, while a category may.
            if package.contains('.') {
                return Err(AtomError::InvalidCategoryPackage);
            }
        }

        if operator.is_some() && version.is_none() {
            return Err(AtomError::OperatorRequiresVersion);
        }

        // A `*` in the category, package or version fails the strict atom
        // regex, so Atom.__init__ matches it with _get_atom_wildcard_re
        // (portage/dep/__init__.py:2031-2054), which has no USE-dep group
        // (:339-373): `use_str = None`, and `cat/*[foo]` raises InvalidAtom.
        let extended = category.contains('*')
            || package.contains('*')
            || version
                .as_deref()
                .is_some_and(|version| version.contains('*'));
        if extended && use_deps.is_some() {
            return Err(AtomError::InvalidUseDependency);
        }

        Ok(Self {
            blocker,
            operator,
            category: category.to_string(),
            package,
            version,
            slot,
            use_deps,
            repo,
            build_id,
        })
    }

    pub fn cp(&self) -> String {
        format!("{}/{}", self.category, self.package)
    }

    pub fn cpv(&self) -> String {
        match &self.version {
            Some(version) => format!("{}-{version}", self.cp()),
            None => self.cp(),
        }
    }

    /// Portage's `Atom.version`: what follows `cp-` in the cpv
    /// (portage/dep/__init__.py Atom.__init__, `cpv[len(cp) + 1 :]` since
    /// 3.0.83), even when the package name itself ends in `-<version>`
    /// (`=cat/pkg-1-2-3`: cp `cat/pkg-1`, version `2`).
    pub fn portage_version(&self) -> Option<&str> {
        self.version.as_deref()
    }

    pub fn slot(&self) -> Option<&str> {
        self.slot.as_ref().and_then(|slot| slot.slot.as_deref())
    }

    pub fn sub_slot(&self) -> Option<&str> {
        self.slot.as_ref().and_then(|slot| slot.sub_slot.as_deref())
    }

    pub fn slot_operator(&self) -> Option<&str> {
        self.slot.as_ref().and_then(|slot| slot.operator.as_deref())
    }

    /// Parses this atom's `[...]` USE-dependency group (if any) into typed
    /// tokens for [`crate::matching`]. Returns `None` when the atom has no USE
    /// deps. The stored text is already validated by [`Atom::parse_with_options`].
    pub fn parsed_use_deps(&self) -> Option<crate::matching::ParsedUseDeps> {
        let tokens = self
            .use_dep()?
            .tokens
            .into_iter()
            .map(|item| crate::matching::UseDepToken {
                negated: matches!(
                    item.operator,
                    UseDepOperator::Disabled
                        | UseDepOperator::IfDisabled
                        | UseDepOperator::NotEqual
                ),
                default: match item.default {
                    Some("(+)") => Some(crate::matching::UseDefault::Enabled),
                    Some(_) => Some(crate::matching::UseDefault::Disabled),
                    None => None,
                },
                name: item.flag,
            })
            .collect();
        Some(crate::matching::ParsedUseDeps { tokens })
    }

    /// Portage's `atom.use.conditional`: whether any USE dependency item is
    /// a conditional (`flag?`, `!flag?`, `flag=`, `!flag=`).
    pub fn has_use_conditional(&self) -> bool {
        self.use_dep()
            .is_some_and(|use_dep| use_dep.conditional.is_some())
    }

    pub fn intersects(&self, other: &Self) -> bool {
        if self.cp() != other.cp() {
            return false;
        }
        if let (Some(left), Some(right)) = (&self.version, &other.version)
            && left != right
        {
            return false;
        }
        match (self.slot(), other.slot()) {
            (Some(left), Some(right)) => left == right,
            _ => true,
        }
    }
}

impl fmt::Display for Atom {
    /// Renders the atom back to its canonical string form, mirroring Portage's
    /// `Atom.__str__` ordering: blocker, operator, cpv, slot, repo, use deps.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.blocker {
            Some(Blocker::Strong) => f.write_str("!!")?,
            Some(Blocker::Weak) => f.write_str("!")?,
            None => {}
        }
        if let Some(op) = self.operator {
            // EqualGlob renders as a leading `=` with a trailing `*` on the cpv.
            f.write_str(if op == Operator::EqualGlob {
                "="
            } else {
                op.as_portage_str()
            })?;
        }
        write!(f, "{}", self.cpv())?;
        if let Some(build_id) = &self.build_id {
            write!(f, "-{build_id}")?;
        }
        if matches!(self.operator, Some(Operator::EqualGlob)) {
            f.write_str("*")?;
        }
        if let Some(slot) = &self.slot {
            f.write_str(":")?;
            if let Some(name) = &slot.slot {
                f.write_str(name)?;
                if let Some(sub) = &slot.sub_slot {
                    write!(f, "/{sub}")?;
                }
            }
            if let Some(op) = &slot.operator {
                f.write_str(op)?;
            }
        }
        if let Some(repo) = &self.repo {
            write!(f, "::{repo}")?;
        }
        if let Some(use_deps) = &self.use_deps {
            f.write_str(use_deps)?;
        }
        Ok(())
    }
}

pub fn is_valid_atom(input: &str, options: AtomParseOptions) -> bool {
    Atom::parse_with_options(input, options).is_ok()
}

fn strip_blocker(input: &str) -> Result<(Option<Blocker>, &str), AtomError> {
    if let Some(rest) = input.strip_prefix("!!") {
        if rest.starts_with('!') {
            return Err(AtomError::InvalidBlocker);
        }
        Ok((Some(Blocker::Strong), rest))
    } else if let Some(rest) = input.strip_prefix('!') {
        if rest.starts_with('!') {
            return Err(AtomError::InvalidBlocker);
        }
        Ok((Some(Blocker::Weak), rest))
    } else {
        Ok((None, input))
    }
}

fn strip_operator(input: &str) -> (Option<Operator>, &str) {
    for (prefix, op) in [
        (">=", Operator::GreaterEqual),
        ("<=", Operator::LessEqual),
        ("=", Operator::Equal),
        (">", Operator::Greater),
        ("<", Operator::Less),
        ("~", Operator::Tilde),
    ] {
        if let Some(rest) = input.strip_prefix(prefix) {
            return (Some(op), rest);
        }
    }
    (None, input)
}

fn strip_use_deps(input: &str) -> Result<(&str, Option<String>), AtomError> {
    match (input.find('['), input.rfind(']')) {
        (None, None) => Ok((input, None)),
        (Some(open), Some(close)) if close == input.len() - 1 && open < close => {
            if input[..open].contains(']') || input[open + 1..close].contains('[') {
                return Err(AtomError::InvalidUseDependency);
            }
            let body = &input[open + 1..close];
            validate_use_deps(body)?;
            Ok((&input[..open], Some(format!("[{body}]"))))
        }
        _ => Err(AtomError::InvalidUseDependency),
    }
}

fn validate_use_deps(body: &str) -> Result<(), AtomError> {
    if body.is_empty() || body.starts_with(',') || body.ends_with(',') {
        return Err(AtomError::InvalidUseDependency);
    }
    if body
        .split(',')
        .any(|item| UseDepItem::parse(item).is_none())
    {
        return Err(AtomError::InvalidUseDependency);
    }
    Ok(())
}

/// The first item of an atom's `[...]` USE dependency that fails
/// `_get_usedep_re`, which Portage's `_use_dep.__init__` rejects with
/// `Invalid use dep: '<item>'` once the rest of the atom matched the atom
/// regex; `None` when the atom without its USE dependency does not parse
/// (a bare InvalidAtom) or every item matches.
pub(crate) fn invalid_use_dep_item(atom: &str, options: AtomParseOptions) -> Option<&str> {
    let open = atom.find('[')?;
    let body = atom[open + 1..].strip_suffix(']')?;
    if body.is_empty() || Atom::parse_syntax(&atom[..open], options).is_err() {
        return None;
    }
    body.split(',')
        .find(|item| UseDepItem::parse(item).is_none())
}

fn strip_repo(input: &str, allow_repo: bool) -> Result<(&str, Option<String>), AtomError> {
    let Some(index) = input.find("::") else {
        return Ok((input, None));
    };
    if !allow_repo {
        return Err(AtomError::RepositoryNotAllowed);
    }
    let (left, repo) = input.split_at(index);
    let repo = &repo[2..];
    if repo.is_empty() || repo.contains(':') || !is_valid_repo(repo) {
        return Err(AtomError::InvalidRepository);
    }
    Ok((left, Some(repo.to_string())))
}

fn strip_slot(input: &str) -> Result<(&str, Option<SlotDependency>), AtomError> {
    let Some(index) = input.find(':') else {
        return Ok((input, None));
    };
    let (left, slot_text) = input.split_at(index);
    let slot_text = &slot_text[1..];
    if slot_text.is_empty() || slot_text.contains(':') {
        return Err(AtomError::InvalidSlot);
    }
    Ok((left, Some(parse_slot(slot_text)?)))
}

fn parse_slot(input: &str) -> Result<SlotDependency, AtomError> {
    if input == "=" || input == "*" {
        return Ok(SlotDependency {
            slot: None,
            sub_slot: None,
            operator: Some(input.to_string()),
        });
    }

    let (input, operator) = if let Some(slot) = input.strip_suffix('=') {
        (slot, Some("=".to_string()))
    } else if let Some(slot) = input.strip_suffix('*') {
        (slot, Some("*".to_string()))
    } else {
        (input, None)
    };

    // Portage's slot dep regex (`_get_slot_dep_re` with slot operators):
    // `_slot?(\*|=|/_slot=?)?` — the `*` operator stands alone, never after
    // a slot name.
    if input.is_empty() || input.ends_with('/') || operator.as_deref() == Some("*") {
        return Err(AtomError::InvalidSlot);
    }

    let mut parts = input.split('/');
    let slot = parts.next().ok_or(AtomError::InvalidSlot)?;
    let sub_slot = parts.next();
    if parts.next().is_some() || slot.is_empty() || !is_valid_slot_part(slot) {
        return Err(AtomError::InvalidSlot);
    }
    if let Some(sub_slot) = sub_slot {
        if sub_slot.is_empty() || !is_valid_slot_part(sub_slot) || operator.as_deref() == Some("*")
        {
            return Err(AtomError::InvalidSlot);
        }
        return Ok(SlotDependency {
            slot: Some(slot.to_string()),
            sub_slot: Some(sub_slot.to_string()),
            operator,
        });
    }

    Ok(SlotDependency {
        slot: Some(slot.to_string()),
        sub_slot: None,
        operator,
    })
}

fn split_category_package(input: &str) -> Result<(&str, &str), AtomError> {
    let mut parts = input.split('/');
    let category = parts.next().ok_or(AtomError::InvalidCategoryPackage)?;
    let package = parts.next().ok_or(AtomError::InvalidCategoryPackage)?;
    if parts.next().is_some() || category.is_empty() || package.is_empty() {
        return Err(AtomError::InvalidCategoryPackage);
    }
    Ok((category, package))
}

/// Splits the `pkg-version` part of an atom with an operator into
/// (package, version, build id), in the order Portage's atom regex
/// (portage/dep/__init__.py `_get_atom_re`) finds its match: the cpv is
/// `_cp + '-' + _vr` with `_cp = cat/_pkg(-_vr)?`, and `_pkg` is the
/// lazy `[\w+][\w+-]*?`. So the shortest package name wins, and at each
/// length the optional `-_vr` inside `_cp` is tried before it is left
/// out. When that optional group matched, `Atom.__init__` treats the
/// last `-N` as a build id (`=cat/pkg-1-2`: cpv `cat/pkg-1`, cp
/// `cat/pkg`), and for the `=cpv*` branch it raises InvalidAtom
/// (`if m.group(base + 3) is not None`).
fn split_package_version(
    input: &str,
    glob: bool,
    allow_wildcard: bool,
) -> Result<(String, Option<String>, Option<String>), AtomError> {
    let candidate = if glob {
        input.strip_suffix('*').ok_or(AtomError::InvalidVersion)?
    } else {
        input
    };
    if allow_wildcard {
        // Extended atoms keep the rightmost split (no build ids).
        for index in candidate.match_indices('-').map(|(index, _)| index).rev() {
            let package = &candidate[..index];
            let version = &candidate[index + 1..];
            if !package.is_empty() && is_version(version, allow_wildcard) {
                return Ok((package.to_string(), Some(version.to_string()), None));
            }
        }
        return Err(AtomError::OperatorRequiresVersion);
    }
    let dashes: Vec<usize> = candidate
        .match_indices('-')
        .map(|(index, _)| index)
        .collect();
    for (position, &index) in dashes.iter().enumerate() {
        let package = &candidate[..index];
        if package.is_empty() {
            continue;
        }
        // `_pkg` never contains a dot, so the lazy name can't grow past one.
        if package.contains('.') {
            break;
        }
        for &next in &dashes[position + 1..] {
            let version = &candidate[index + 1..next];
            let build_id = &candidate[next + 1..];
            if is_version(version, false) && is_version(build_id, false) {
                // Atom.__init__ reads the build id with int() after
                // rejecting a leading zero; anything but plain digits
                // makes the atom invalid rather than retrying the match.
                if !is_build_id(build_id) {
                    return Err(AtomError::InvalidVersion);
                }
                if glob {
                    return Err(AtomError::InvalidVersion);
                }
                return Ok((
                    package.to_string(),
                    Some(version.to_string()),
                    Some(build_id.to_string()),
                ));
            }
        }
        let version = &candidate[index + 1..];
        if is_version(version, false) {
            return Ok((package.to_string(), Some(version.to_string()), None));
        }
    }
    Err(AtomError::OperatorRequiresVersion)
}

/// Portage's build id: decimal digits without a leading zero (`0` itself is
/// accepted).
fn is_build_id(input: &str) -> bool {
    !input.is_empty()
        && input.bytes().all(|b| b.is_ascii_digit())
        && !(input.len() > 1 && input.starts_with('0'))
}

fn looks_versioned(input: &str, allow_wildcard: bool) -> bool {
    input
        .match_indices('-')
        .map(|(index, _)| &input[index + 1..])
        .any(|version| is_version(version, allow_wildcard))
}

/// Portage's `_vr` (portage/versions.py), the version part of the atom
/// regex's cpv: `(\d+)((\.\d+)*)([a-z]?)((_(pre|p|beta|alpha|rc)\d*)*)(-r\d+)?`.
/// A glob atom's trailing `*` is stripped before this check. Extended
/// (wildcard) atoms, which Portage parses with `_extended_cpv`-style
/// patterns, keep the looser shape that admits `*` inside the version.
fn is_version(input: &str, allow_wildcard: bool) -> bool {
    if allow_wildcard && input.contains('*') {
        return is_wildcard_version(input);
    }
    !input.is_empty() && crate::version::is_version(input)
}

fn is_wildcard_version(input: &str) -> bool {
    let without_revision = match input.rsplit_once("-r") {
        Some((base, rev)) if !base.is_empty() && rev.chars().all(|c| c.is_ascii_digit()) => base,
        _ => input,
    };
    without_revision
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_digit() || c == '*')
        && without_revision
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '*'))
}

fn validate_name(input: &str) -> Result<(), AtomError> {
    if input.is_empty()
        || matches!(input.as_bytes()[0], b'.' | b'+' | b'-')
        || input
            .bytes()
            .any(|b| !(b.is_ascii_alphanumeric() || matches!(b, b'_' | b'+' | b'-' | b'.')))
    {
        return Err(AtomError::InvalidCategoryPackage);
    }
    Ok(())
}

fn validate_wildcard_name(input: &str) -> Result<(), AtomError> {
    if input.is_empty()
        || input.contains("**")
        || input
            .bytes()
            .any(|b| !(b.is_ascii_alphanumeric() || matches!(b, b'_' | b'+' | b'-' | b'.' | b'*')))
    {
        return Err(AtomError::InvalidCategoryPackage);
    }
    Ok(())
}

/// Portage's `_repo_name` regex: `[\w][\w-]*` (no dots, no leading hyphen).
fn is_valid_repo(input: &str) -> bool {
    let bytes = input.as_bytes();
    bytes
        .first()
        .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// The flag part of Portage's `_get_usedep_re`:
/// `[A-Za-z0-9][A-Za-z0-9+_@-]*` (a flag starts with a letter or digit).
fn is_valid_flag(input: &str) -> bool {
    let bytes = input.as_bytes();
    bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'+' | b'-' | b'@'))
}

/// Portage's `_slot` regex (portage/dep/__init__.py): `[\w][\w+.-]*` —
/// a slot or sub-slot starts with a word character, never `+`, `.` or `-`
/// (checked against emerge: `:+1`, `:-1` and `:.1` are invalid).
fn is_valid_slot_part(input: &str) -> bool {
    let bytes = input.as_bytes();
    bytes
        .first()
        .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'+' | b'-' | b'.'))
}

/// The operator of one USE dependency item: `_get_usedep_re`'s prefix and
/// suffix (`portage/dep/__init__.py` `_use_dep.__init__`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UseDepOperator {
    /// `flag`
    Enabled,
    /// `-flag`
    Disabled,
    /// `flag?`
    IfEnabled,
    /// `!flag?`
    IfDisabled,
    /// `flag=`
    Equal,
    /// `!flag=`
    NotEqual,
}

/// One item of a USE dependency, e.g. `!foo(+)?`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UseDepItem {
    pub text: String,
    pub operator: UseDepOperator,
    pub flag: String,
    /// `(+)` or `(-)`, when given.
    pub default: Option<&'static str>,
}

impl UseDepItem {
    /// `_get_usedep_re`: `^(?P<prefix>[!-]?)(?P<flag>...)(?P<default>(\(\+\)|\(\-\))?)(?P<suffix>[?=]?)$`.
    fn parse(text: &str) -> Option<Self> {
        let (prefix, rest) = match text.as_bytes().first() {
            Some(b'!') => ("!", &text[1..]),
            Some(b'-') => ("-", &text[1..]),
            _ => ("", text),
        };
        let (rest, suffix) = match rest.as_bytes().last() {
            Some(b'?') => (&rest[..rest.len() - 1], "?"),
            Some(b'=') => (&rest[..rest.len() - 1], "="),
            _ => (rest, ""),
        };
        let (flag, default) = if let Some(flag) = rest.strip_suffix("(+)") {
            (flag, Some("(+)"))
        } else if let Some(flag) = rest.strip_suffix("(-)") {
            (flag, Some("(-)"))
        } else {
            (rest, None)
        };
        if !is_valid_flag(flag) {
            return None;
        }
        let operator = match (prefix, suffix) {
            ("", "") => UseDepOperator::Enabled,
            ("-", "") => UseDepOperator::Disabled,
            ("", "?") => UseDepOperator::IfEnabled,
            ("", "=") => UseDepOperator::Equal,
            ("!", "=") => UseDepOperator::NotEqual,
            ("!", "?") => UseDepOperator::IfDisabled,
            _ => return None,
        };
        Some(Self {
            text: text.to_string(),
            operator,
            flag: flag.to_string(),
            default,
        })
    }

    fn with_operator(&self, disabled: bool) -> Self {
        let default = self.default.unwrap_or("");
        let text = if disabled {
            format!("-{}{default}", self.flag)
        } else {
            format!("{}{default}", self.flag)
        };
        Self {
            text,
            operator: if disabled {
                UseDepOperator::Disabled
            } else {
                UseDepOperator::Enabled
            },
            flag: self.flag.clone(),
            default: self.default,
        }
    }
}

/// `_use_dep._conditionals_class`: the flags of each conditional operator.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UseConditionals {
    pub enabled: BTreeSet<String>,
    pub disabled: BTreeSet<String>,
    pub equal: BTreeSet<String>,
    pub not_equal: BTreeSet<String>,
}

impl UseConditionals {
    fn add(&mut self, operator: UseDepOperator, flag: &str) {
        let set = match operator {
            UseDepOperator::IfEnabled => &mut self.enabled,
            UseDepOperator::IfDisabled => &mut self.disabled,
            UseDepOperator::Equal => &mut self.equal,
            UseDepOperator::NotEqual => &mut self.not_equal,
            UseDepOperator::Enabled | UseDepOperator::Disabled => return,
        };
        set.insert(flag.to_string());
    }

    fn is_empty(&self) -> bool {
        self.enabled.is_empty()
            && self.disabled.is_empty()
            && self.equal.is_empty()
            && self.not_equal.is_empty()
    }
}

/// Portage's `_use_dep` (`portage/dep/__init__.py`): an atom's USE
/// dependency items and the flag sets derived from them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UseDep {
    pub tokens: Vec<UseDepItem>,
    /// The flags without a `(+)`/`(-)` default (`required`).
    pub required: BTreeSet<String>,
    pub enabled: BTreeSet<String>,
    pub disabled: BTreeSet<String>,
    pub missing_enabled: BTreeSet<String>,
    pub missing_disabled: BTreeSet<String>,
    pub conditional: Option<UseConditionals>,
}

impl UseDep {
    /// `_use_dep.__init__` over the items of `[a,b,...]`.
    pub fn parse(items: &str) -> Option<Self> {
        let body = items.strip_prefix('[')?.strip_suffix(']')?;
        let mut dep = Self {
            tokens: Vec::new(),
            required: BTreeSet::new(),
            enabled: BTreeSet::new(),
            disabled: BTreeSet::new(),
            missing_enabled: BTreeSet::new(),
            missing_disabled: BTreeSet::new(),
            conditional: None,
        };
        let mut conditional = UseConditionals::default();
        for text in body.split(',') {
            let item = UseDepItem::parse(text)?;
            match item.operator {
                UseDepOperator::Enabled => {
                    dep.enabled.insert(item.flag.clone());
                }
                UseDepOperator::Disabled => {
                    dep.disabled.insert(item.flag.clone());
                }
                operator => conditional.add(operator, &item.flag),
            }
            match item.default {
                Some("(+)") => {
                    dep.missing_enabled.insert(item.flag.clone());
                }
                Some(_) => {
                    dep.missing_disabled.insert(item.flag.clone());
                }
                None => {
                    dep.required.insert(item.flag.clone());
                }
            }
            dep.tokens.push(item);
        }
        if !conditional.is_empty() {
            dep.conditional = Some(conditional);
        }
        Some(dep)
    }

    /// A derived instance (`_use_dep(tokens, ..., enabled_flags=...)`):
    /// `required` and the missing sets stay those of `self`.
    fn derived(
        &self,
        tokens: Vec<UseDepItem>,
        enabled: BTreeSet<String>,
        disabled: BTreeSet<String>,
        conditional: Option<UseConditionals>,
    ) -> Self {
        Self {
            tokens,
            required: self.required.clone(),
            enabled,
            disabled,
            missing_enabled: self.missing_enabled.clone(),
            missing_disabled: self.missing_disabled.clone(),
            conditional: conditional.filter(|conditional| !conditional.is_empty()),
        }
    }

    /// `_use_dep.evaluate_conditionals(use)`.
    pub fn evaluate_conditionals(&self, use_enabled: &BTreeSet<String>) -> Self {
        let mut enabled = self.enabled.clone();
        let mut disabled = self.disabled.clone();
        let mut tokens = Vec::new();
        for item in &self.tokens {
            let on = use_enabled.contains(&item.flag);
            match item.operator {
                UseDepOperator::IfEnabled => {
                    if on {
                        enabled.insert(item.flag.clone());
                        tokens.push(item.with_operator(false));
                    }
                }
                UseDepOperator::Equal | UseDepOperator::NotEqual => {
                    let set = on == (item.operator == UseDepOperator::Equal);
                    if set {
                        enabled.insert(item.flag.clone());
                    } else {
                        disabled.insert(item.flag.clone());
                    }
                    tokens.push(item.with_operator(!set));
                }
                UseDepOperator::IfDisabled => {
                    if !on {
                        disabled.insert(item.flag.clone());
                        tokens.push(item.with_operator(true));
                    }
                }
                UseDepOperator::Enabled | UseDepOperator::Disabled => tokens.push(item.clone()),
            }
        }
        self.derived(tokens, enabled, disabled, None)
    }

    /// `_use_dep.violated_conditionals(other_use, is_valid_flag,
    /// parent_use)`: the items `other_use` does not satisfy.
    pub fn violated_conditionals(
        &self,
        other_use: &BTreeSet<String>,
        is_valid_flag: impl Fn(&str) -> bool,
        parent_use: Option<&BTreeSet<String>>,
    ) -> Self {
        let empty = BTreeSet::new();
        let parent_use = parent_use.unwrap_or(&empty);
        let mut enabled = BTreeSet::new();
        let mut disabled = BTreeSet::new();
        let mut conditional = UseConditionals::default();
        let mut tokens = Vec::new();
        let missing_enabled = &self.missing_enabled;
        let missing_disabled = &self.missing_disabled;
        for item in &self.tokens {
            let flag = item.flag.as_str();
            let mut keep = |item: &UseDepItem| {
                tokens.push(item.clone());
                match item.operator {
                    UseDepOperator::Enabled => {
                        enabled.insert(flag.to_string());
                    }
                    UseDepOperator::Disabled => {
                        disabled.insert(flag.to_string());
                    }
                    operator => conditional.add(operator, flag),
                }
            };
            let valid = is_valid_flag(flag);
            if !(valid || missing_enabled.contains(flag) || missing_disabled.contains(flag)) {
                keep(item);
                continue;
            }
            let other = other_use.contains(flag);
            let parent = parent_use.contains(flag);
            let kept = match item.operator {
                UseDepOperator::Enabled => !other && (valid || missing_disabled.contains(flag)),
                UseDepOperator::Disabled => {
                    if other {
                        true
                    } else {
                        !valid && missing_enabled.contains(flag)
                    }
                }
                UseDepOperator::IfEnabled => {
                    parent && !other && (valid || missing_disabled.contains(flag))
                }
                UseDepOperator::Equal => {
                    if parent && !other {
                        valid || missing_disabled.contains(flag)
                    } else if !parent {
                        other || (!valid && missing_enabled.contains(flag))
                    } else {
                        false
                    }
                }
                UseDepOperator::NotEqual => {
                    if !parent && !other {
                        valid || missing_disabled.contains(flag)
                    } else if parent {
                        other || (!valid && missing_enabled.contains(flag))
                    } else {
                        false
                    }
                }
                UseDepOperator::IfDisabled => {
                    !parent && (other || (!valid && missing_enabled.contains(flag)))
                }
            };
            if kept {
                keep(item);
            }
        }
        self.derived(tokens, enabled, disabled, Some(conditional))
    }

    /// `str(_use_dep)`: `[a,b]`, or empty without items.
    pub fn to_brackets(&self) -> String {
        if self.tokens.is_empty() {
            return String::new();
        }
        let items: Vec<&str> = self.tokens.iter().map(|item| item.text.as_str()).collect();
        format!("[{}]", items.join(","))
    }
}

impl Atom {
    /// `Atom.use`: the typed USE dependency, None without one.
    pub fn use_dep(&self) -> Option<UseDep> {
        UseDep::parse(self.use_deps.as_deref()?)
    }

    /// `Atom.without_use`.
    pub fn without_use(&self) -> Self {
        let mut atom = self.clone();
        atom.use_deps = None;
        atom
    }

    /// `Atom.without_slot` (keeps the slot operator out too).
    pub fn without_slot(&self) -> Self {
        let mut atom = self.clone();
        atom.slot = None;
        atom
    }

    /// The atom with `use_dep` in place of its USE dependency, as
    /// `Atom.evaluate_conditionals` / `violated_conditionals` rebuild it
    /// (an empty dependency drops the brackets).
    pub fn with_use_dep(&self, use_dep: &UseDep) -> Self {
        let mut atom = self.clone();
        let brackets = use_dep.to_brackets();
        atom.use_deps = (!brackets.is_empty()).then_some(brackets);
        atom
    }
}
