use std::collections::BTreeMap;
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
        let mut missing_enabled: Vec<&str> = Vec::new();
        let mut missing_disabled: Vec<&str> = Vec::new();
        let mut no_default: Vec<&str> = Vec::new();
        body.split(',').find(|item| {
            let Some(UseDepItem { flag, default, .. }) = parse_use_dep_item(item) else {
                return false;
            };
            let (own, others): (&mut Vec<&str>, [&Vec<&str>; 2]) = match default {
                Some(crate::matching::UseDefault::Enabled) => {
                    (&mut missing_enabled, [&missing_disabled, &no_default])
                }
                Some(crate::matching::UseDefault::Disabled) => {
                    (&mut missing_disabled, [&missing_enabled, &no_default])
                }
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
            .use_dep_items()?
            .map(|item| crate::matching::UseDepToken {
                name: item.flag.to_string(),
                negated: item.prefix.is_some(),
                default: item.default,
            })
            .collect();
        Some(crate::matching::ParsedUseDeps { tokens })
    }

    /// The items of this atom's `[...]` USE dependency, split by
    /// `_get_usedep_re`; `None` when the atom has none. The stored text was
    /// validated by [`Atom::parse_with_options`], so every item matches.
    pub(crate) fn use_dep_items(&self) -> Option<impl Iterator<Item = UseDepItem<'_>>> {
        let body = self.use_deps.as_deref()?;
        let body = body.strip_prefix('[')?.strip_suffix(']')?;
        Some(body.split(',').filter_map(parse_use_dep_item))
    }

    /// The USE flags of this atom's USE deps that `other_use` violates, as
    /// Portage's `Atom.violated_conditionals(other_use, is_valid_flag)`
    /// (portage/dep/__init__.py:1342-1401) keeps them for an atom whose
    /// conditionals were already evaluated: the flags it needs enabled, then
    /// the flags it needs disabled. A flag that is neither valid nor given a
    /// `(+)`/`(-)` default is always kept; `(+)`/`(-)` stand in for a flag
    /// `is_valid_flag` rejects. Conditional items (`flag?`, `flag=`, ...)
    /// need the parent's USE and are not reported.
    pub fn violated_use_flags(
        &self,
        other_use: &std::collections::BTreeSet<String>,
        is_valid_flag: impl Fn(&str) -> bool,
    ) -> (Vec<&str>, Vec<&str>) {
        use crate::matching::UseDefault;
        let (mut enabled, mut disabled) = (Vec::new(), Vec::new());
        for item in self.use_dep_items().into_iter().flatten() {
            if item.is_conditional() {
                continue;
            }
            let wants_disabled = item.prefix == Some('-');
            let valid = is_valid_flag(item.flag);
            let kept = if !valid && item.default.is_none() {
                true
            } else if !wants_disabled {
                !other_use.contains(item.flag)
                    && (valid || item.default == Some(UseDefault::Disabled))
            } else if !other_use.contains(item.flag) {
                !valid && item.default == Some(UseDefault::Enabled)
            } else {
                true
            };
            if kept {
                if wants_disabled {
                    disabled.push(item.flag);
                } else {
                    enabled.push(item.flag);
                }
            }
        }
        (enabled, disabled)
    }

    /// Portage's `atom.use.conditional`: whether any USE dependency item is
    /// a conditional (`flag?`, `!flag?`, `flag=`, `!flag=`).
    pub fn has_use_conditional(&self) -> bool {
        self.use_dep_items()
            .is_some_and(|mut items| items.any(|item| item.is_conditional()))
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
        .any(|item| parse_use_dep_item(item).is_none())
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
        .find(|item| parse_use_dep_item(item).is_none())
}

/// One USE dependency item split the way Portage's `_get_usedep_re`
/// (portage/dep/__init__.py) groups it: the `!` or `-` prefix, the flag, an
/// optional `(+)`/`(-)` default, then the optional `?` or `=` suffix, in that
/// order (`!` needs the suffix, `-` forbids it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct UseDepItem<'a> {
    pub flag: &'a str,
    pub prefix: Option<char>,
    pub default: Option<crate::matching::UseDefault>,
    pub suffix: Option<char>,
}

impl UseDepItem<'_> {
    /// `_use_dep.conditional`: the item is a `flag?`, `!flag?`, `flag=` or
    /// `!flag=` conditional.
    pub fn is_conditional(&self) -> bool {
        self.suffix.is_some()
    }
}

/// Matches one USE dependency item against `_get_usedep_re`; `None` when it
/// does not match.
pub(crate) fn parse_use_dep_item(token: &str) -> Option<UseDepItem<'_>> {
    let (prefix, mut flag) = match token.as_bytes().first() {
        Some(b'!') => (Some('!'), &token[1..]),
        Some(b'-') => (Some('-'), &token[1..]),
        _ => (None, token),
    };
    let suffix = match flag.as_bytes().last() {
        Some(b'?') => Some('?'),
        Some(b'=') => Some('='),
        _ => None,
    };
    if suffix.is_some() {
        flag = &flag[..flag.len() - 1];
    }
    let default = if let Some(rest) = flag.strip_suffix("(+)") {
        flag = rest;
        Some(crate::matching::UseDefault::Enabled)
    } else if let Some(rest) = flag.strip_suffix("(-)") {
        flag = rest;
        Some(crate::matching::UseDefault::Disabled)
    } else {
        None
    };
    let prefix_fits = match prefix {
        Some('!') => suffix.is_some() && !flag.starts_with('-'),
        Some(_) => suffix.is_none(),
        None => true,
    };
    (prefix_fits && !flag.is_empty() && is_valid_flag(flag)).then_some(UseDepItem {
        flag,
        prefix,
        default,
        suffix,
    })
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
