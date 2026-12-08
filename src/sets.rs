//! Package sets, ported from Portage's `portage._sets`.
//!
//! A package set is a named collection of atoms emerge expands when it sees an
//! `@name` target. The built-in sets are `@selected` (the world file),
//! `@system` (the profile's system packages), `@world` (selected + system +
//! nested sets), and static/config-file sets. This module models set storage
//! and expansion with nested-set support and cycle protection.
//!
//! Reference:
//! - `research/portage/lib/portage/_sets/__init__.py`
//! - `research/portage/lib/portage/_sets/base.py` (PackageSet)
//! - `research/portage/lib/portage/tests/sets/**`

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::{fmt, io};

use quick_xml::escape::resolve_predefined_entity;
use quick_xml::events::{BytesRef, BytesStart, Event};
use quick_xml::reader::Reader;
use quick_xml::{Decoder, XmlVersion};

use crate::atom::{Atom, AtomError, AtomParseOptions};
use crate::dbapi::{PackageDb, PackageMetadata};
use crate::dep::{Dep, DepError, UseReduceOptions, use_reduce};
use crate::matching::{Candidate, match_from_list};
use crate::version::{cpv_cmp, is_version, split_cpv, vercmp};

/// Failure while constructing or refreshing a package set.
#[derive(Debug)]
pub enum SetError {
    Atom(AtomError),
    Dependency(DepError),
    Io(io::Error),
    InvalidConfig(&'static str),
    CommandFailed(Option<i32>),
}

impl fmt::Display for SetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Atom(error) => write!(f, "invalid package atom: {error}"),
            Self::Dependency(error) => write!(f, "invalid dependency string: {error}"),
            Self::Io(error) => error.fmt(f),
            Self::InvalidConfig(message) => f.write_str(message),
            Self::CommandFailed(Some(code)) => {
                write!(f, "package-set command exited with status {code}")
            }
            Self::CommandFailed(None) => f.write_str("package-set command terminated by signal"),
        }
    }
}

impl std::error::Error for SetError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Atom(error) => Some(error),
            Self::Dependency(error) => Some(error),
            Self::Io(error) => Some(error),
            Self::InvalidConfig(_) | Self::CommandFailed(_) => None,
        }
    }
}

impl From<AtomError> for SetError {
    fn from(error: AtomError) -> Self {
        Self::Atom(error)
    }
}

impl From<DepError> for SetError {
    fn from(error: DepError) -> Self {
        Self::Dependency(error)
    }
}

impl From<io::Error> for SetError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// One member of a package set: either a literal atom or a reference to another
/// set (`@name`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetMember {
    Atom(String),
    SetRef(String),
}

impl SetMember {
    /// Parses a set-file token: `@name` is a set reference, anything else is an
    /// atom literal.
    pub fn parse(token: &str) -> Self {
        match token.strip_prefix('@') {
            Some(name) => Self::SetRef(name.to_string()),
            None => Self::Atom(token.to_string()),
        }
    }
}

/// A registry of named package sets that can expand `@name` references,
/// resolving nested sets with cycle protection.
#[derive(Debug, Clone, Default)]
pub struct SetRegistry {
    sets: BTreeMap<String, Vec<SetMember>>,
}

impl SetRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Defines a set from its raw members (atoms and/or `@refs`).
    pub fn define(&mut self, name: impl Into<String>, members: Vec<SetMember>) {
        self.sets.insert(name.into(), members);
    }

    /// Defines a set from whitespace/newline-separated text (a set file body).
    pub fn define_from_text(&mut self, name: impl Into<String>, text: &str) {
        let members = text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(SetMember::parse)
            .collect();
        self.define(name, members);
    }

    /// Registers the standard `@world` set as `@selected` + `@system` + nested.
    /// Mirrors upstream's WorldSet composition.
    pub fn define_world(&mut self) {
        self.define(
            "world",
            vec![
                SetMember::SetRef("selected".to_string()),
                SetMember::SetRef("system".to_string()),
            ],
        );
    }

    /// True when a set with this name is defined.
    pub fn contains(&self, name: &str) -> bool {
        self.sets.contains_key(name)
    }

    /// Expands a set name into its full atom list, resolving nested set
    /// references depth-first. Duplicate atoms are removed (first-seen order is
    /// preserved). An undefined set reference is skipped. Cycles are broken.
    pub fn expand(&self, name: &str) -> Vec<String> {
        let mut seen_sets = BTreeSet::new();
        let mut atoms = Vec::new();
        let mut atom_set = BTreeSet::new();
        self.expand_into(name, &mut seen_sets, &mut atoms, &mut atom_set);
        atoms
    }

    /// The atoms of set `name` in the order `depgraph._resolve` selects
    /// them: `_expand_set_args` yields the set, then pops its nested sets
    /// off a stack they were pushed on in sorted order (so the last one in
    /// sorted order comes first), and `_resolve` takes each yielded set's own
    /// atoms sorted by their string. An atom listed by several sets keeps
    /// its first place.
    pub fn resolve_order(&self, name: &str) -> Vec<String> {
        let mut traversed = BTreeSet::new();
        let mut seen_atoms = BTreeSet::new();
        let mut atoms = Vec::new();
        let mut stack = vec![name];
        while let Some(set) = stack.pop() {
            if !traversed.insert(set) {
                continue;
            }
            let Some(members) = self.sets.get(set) else {
                continue;
            };
            let mut own: Vec<&String> = Vec::new();
            let mut nested: Vec<&String> = Vec::new();
            for member in members {
                match member {
                    SetMember::Atom(atom) => own.push(atom),
                    SetMember::SetRef(set_name) => nested.push(set_name),
                }
            }
            own.sort();
            for atom in own {
                if seen_atoms.insert(atom) {
                    atoms.push(atom.clone());
                }
            }
            nested.sort();
            stack.extend(nested.into_iter().map(String::as_str));
        }
        atoms
    }

    /// The nested sets leading from `name` to the set that lists `atom`
    /// (outermost first, in `expand`'s depth-first order), e.g. `world`,
    /// `selected`; `None` when the expansion does not list it.
    pub fn path_to(&self, name: &str, atom: &str) -> Option<Vec<String>> {
        let mut seen_sets = BTreeSet::new();
        let mut path = Vec::new();
        self.path_into(name, atom, &mut seen_sets, &mut path)
            .then_some(path)
    }

    fn path_into(
        &self,
        name: &str,
        atom: &str,
        seen_sets: &mut BTreeSet<String>,
        path: &mut Vec<String>,
    ) -> bool {
        if !seen_sets.insert(name.to_string()) {
            return false;
        }
        let Some(members) = self.sets.get(name) else {
            return false;
        };
        path.push(name.to_string());
        for member in members {
            match member {
                SetMember::Atom(member) if member == atom => return true,
                SetMember::Atom(_) => {}
                SetMember::SetRef(set_name) => {
                    if self.path_into(set_name, atom, seen_sets, path) {
                        return true;
                    }
                }
            }
        }
        path.pop();
        false
    }

    fn expand_into(
        &self,
        name: &str,
        seen_sets: &mut BTreeSet<String>,
        atoms: &mut Vec<String>,
        atom_set: &mut BTreeSet<String>,
    ) {
        if !seen_sets.insert(name.to_string()) {
            return; // Cycle or already-expanded set.
        }
        let Some(members) = self.sets.get(name) else {
            return;
        };
        for member in members {
            match member {
                SetMember::Atom(atom) => {
                    if atom_set.insert(atom.clone()) {
                        atoms.push(atom.clone());
                    }
                }
                SetMember::SetRef(set_name) => {
                    self.expand_into(set_name, seen_sets, atoms, atom_set);
                }
            }
        }
    }
}

/// The set classes the sets.conf Portage ships (cnf/sets/portage.conf)
/// names, one variant per `class = portage.sets.<module>.<Class>` entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SetClass {
    DummyPackageSet,
    ProfilePackageSet,
    WorldSelectedSet,
    WorldSelectedPackagesSet,
    WorldSelectedSetsSet,
    PackagesSystemSet,
    NewAffectedSet,
    EverythingSet,
    PreservedLibraryConsumerSet,
    VariableSet,
    OwnerSet,
    RebuiltBinaries,
    SubslotChangedSet,
    DowngradeSet,
    UnavailableSet,
    ChangedDepsSet,
}

impl SetClass {
    /// `PackageSet.supportsOperation("unmerge")` (_sets/base.py:45-46,
    /// `return op in self._operations`), from each class's `_operations`:
    /// `["merge"]` for PackageSet (base.py:16) and the classes that inherit
    /// it unchanged (DummyPackageSet, EditablePackageSet's WorldSelected*
    /// sets), PackagesSystemSet (profiles.py:16), ProfilePackageSet
    /// (ProfilePackageSet.py:12), SecuritySet (security.py:13), EverythingSet
    /// (dbapi.py:29) and RebuiltBinaries (dbapi.py:577); every other class
    /// lists "unmerge".
    pub(crate) fn supports_unmerge(self) -> bool {
        !matches!(
            self,
            Self::DummyPackageSet
                | Self::ProfilePackageSet
                | Self::WorldSelectedSet
                | Self::WorldSelectedPackagesSet
                | Self::WorldSelectedSetsSet
                | Self::PackagesSystemSet
                | Self::NewAffectedSet
                | Self::EverythingSet
                | Self::RebuiltBinaries
        )
    }

    /// `getMetadata("DESCRIPTION")` of a set of this class; `None` for the
    /// profile sets, whose description names the profile
    /// (`PackagesSystemSet` / `ProfilePackageSet`).
    pub(crate) fn description(self) -> Option<&'static str> {
        const VARIABLE_SET: &str = "Package set which contains all packages that match specified values of a specified variable.";
        match self {
            Self::ProfilePackageSet | Self::PackagesSystemSet => None,
            Self::DummyPackageSet | Self::PreservedLibraryConsumerSet => {
                Some("generic package set")
            }
            Self::WorldSelectedSet => {
                Some("Set of packages and subsets that were directly installed by the user")
            }
            Self::WorldSelectedPackagesSet => {
                Some("Set of packages that were directly installed by the user")
            }
            Self::WorldSelectedSetsSet => {
                Some("Set of sets that were directly installed by the user")
            }
            Self::NewAffectedSet => {
                Some("Package set that includes all packages affected by an unapplied GLSA")
            }
            Self::EverythingSet | Self::RebuiltBinaries => {
                Some("Package set which contains SLOT atoms to match all installed packages")
            }
            Self::VariableSet => Some(VARIABLE_SET),
            Self::OwnerSet => {
                Some("Package set which contains all packages that own one or more files.")
            }
            Self::SubslotChangedSet => Some(
                "Package set which contains all packages for which the subslot of the highest visible ebuild is different than the currently installed version.",
            ),
            Self::DowngradeSet => Some(
                "Package set which contains all packages for which the highest visible ebuild version is lower than the currently installed version.",
            ),
            Self::UnavailableSet => Some(
                "Package set which contains all installed packages for which there are no visible ebuilds corresponding to the same $CATEGORY/$PN:$SLOT.",
            ),
            Self::ChangedDepsSet => Some(
                "Package set which contains all installed packages for which the vdb *DEPEND entries are outdated compared to corresponding portdb entries.",
            ),
        }
    }
}

/// The sets `setconfig.getSets()` yields with the sets.conf Portage ships
/// (cnf/sets/portage.conf), in its section order, with each set's class.
/// The `usersets` multiset (StaticFileSet over etc/portage/sets) is not
/// listed: its sets are named by the files it finds.
pub(crate) const DEFAULT_SETS: &[(&str, SetClass)] = &[
    ("world", SetClass::DummyPackageSet),
    ("profile", SetClass::ProfilePackageSet),
    ("selected", SetClass::WorldSelectedSet),
    ("selected-packages", SetClass::WorldSelectedPackagesSet),
    ("selected-sets", SetClass::WorldSelectedSetsSet),
    ("system", SetClass::PackagesSystemSet),
    ("security", SetClass::NewAffectedSet),
    ("installed", SetClass::EverythingSet),
    ("preserved-rebuild", SetClass::PreservedLibraryConsumerSet),
    ("live-rebuild", SetClass::VariableSet),
    ("deprecated-live-rebuild", SetClass::VariableSet),
    ("module-rebuild", SetClass::OwnerSet),
    ("x11-module-rebuild", SetClass::OwnerSet),
    ("rebuilt-binaries", SetClass::RebuiltBinaries),
    ("changed-subslot", SetClass::SubslotChangedSet),
    ("downgrade", SetClass::DowngradeSet),
    ("unavailable", SetClass::UnavailableSet),
    ("changed-deps", SetClass::ChangedDepsSet),
    ("golang-rebuild", SetClass::VariableSet),
    ("rust-rebuild", SetClass::VariableSet),
];

/// The class of a set named in [`DEFAULT_SETS`].
pub(crate) fn default_set_class(name: &str) -> Option<SetClass> {
    DEFAULT_SETS
        .iter()
        .find(|(set, _)| *set == name)
        .map(|(_, class)| *class)
}

/// A set that accepts explicit wildcard atoms and implicitly expands bare
/// package names such as `portage` to `*/portage`.
///
/// Ported from `portage._sets.base.WildcardPackageSet`.
#[derive(Debug, Clone, Default)]
pub struct WildcardPackageSet {
    atoms: Vec<Atom>,
}

impl WildcardPackageSet {
    /// Parses string atoms with wildcard syntax enabled. Inputs without a
    /// category are retried with Portage's implicit `*/` prefix.
    pub fn from_strings<I, S>(initial_atoms: I) -> Result<Self, SetError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let options = AtomParseOptions {
            allow_wildcard: true,
            allow_repo: false,
        };
        let mut atoms = Vec::new();
        for value in initial_atoms {
            let value = value.into();
            let atom = Atom::parse_with_options(&value, options)
                .or_else(|_| Atom::parse_with_options(&format!("*/{value}"), options))?;
            push_unique(&mut atoms, atom);
        }
        Ok(Self { atoms })
    }

    /// Builds a wildcard set from atoms that have already been parsed.
    pub fn from_atoms<I>(initial_atoms: I) -> Result<Self, SetError>
    where
        I: IntoIterator<Item = Atom>,
    {
        let mut atoms = Vec::new();
        for atom in initial_atoms {
            if atom.repo.is_some() {
                return Err(AtomError::RepositoryNotAllowed.into());
            }
            push_unique(&mut atoms, atom);
        }
        Ok(Self { atoms })
    }

    pub fn atoms(&self) -> &[Atom] {
        &self.atoms
    }
}

#[derive(Debug, Clone)]
enum VariableFilter {
    Dependencies {
        includes: Vec<Atom>,
        excludes: Vec<Atom>,
        excludes_output: Vec<Atom>,
    },
    Values {
        includes: BTreeSet<String>,
        excludes: BTreeSet<String>,
    },
}

/// A set of installed package slots selected by one metadata variable.
///
/// Ported from `portage._sets.dbapi.VariableSet`. Calling [`Self::refresh`]
/// recomputes the set against the current installed and metadata databases.
#[derive(Debug, Clone)]
pub struct VariableSet {
    variable: String,
    filter: VariableFilter,
    atoms: Vec<Atom>,
}

impl VariableSet {
    /// Builds a filter for `DEPEND`-family metadata. Include/exclude criteria
    /// are package atoms; `excludes_output` filters the reverse-dependent
    /// packages themselves.
    pub fn dependencies(
        variable: impl Into<String>,
        includes: Vec<Atom>,
        excludes: Vec<Atom>,
        excludes_output: Vec<Atom>,
    ) -> Result<Self, SetError> {
        let variable = variable.into();
        if !variable.contains("DEPEND") {
            return Err(SetError::InvalidConfig(
                "dependency filtering requires a *DEPEND variable",
            ));
        }
        if includes.is_empty() && excludes.is_empty() {
            return Err(SetError::InvalidConfig("no includes or excludes given"));
        }
        validate_plain_atoms(includes.iter().chain(&excludes).chain(&excludes_output))?;
        Ok(Self {
            variable,
            filter: VariableFilter::Dependencies {
                includes,
                excludes,
                excludes_output,
            },
            atoms: Vec::new(),
        })
    }

    /// Builds an exact-token filter for non-dependency metadata such as
    /// `PROPERTIES` or `INHERITED`.
    pub fn values(
        variable: impl Into<String>,
        includes: Vec<String>,
        excludes: Vec<String>,
    ) -> Result<Self, SetError> {
        let variable = variable.into();
        if variable.contains("DEPEND") {
            return Err(SetError::InvalidConfig(
                "*DEPEND variables require dependency atom filtering",
            ));
        }
        if includes.is_empty() && excludes.is_empty() {
            return Err(SetError::InvalidConfig("no includes or excludes given"));
        }
        Ok(Self {
            variable,
            filter: VariableFilter::Values {
                includes: includes.into_iter().collect(),
                excludes: excludes.into_iter().collect(),
            },
            atoms: Vec::new(),
        })
    }

    /// Replaces the current atoms with all installed package slots whose best
    /// matching metadata entry satisfies this set's filter.
    pub fn refresh(&mut self, installed: &PackageDb, metadata: &PackageDb) -> Result<(), SetError> {
        let mut atoms = Vec::new();
        for (cpv, installed_metadata) in installed.iter() {
            let cp = split_cpv(cpv).0;
            let slot = installed_metadata.slot.as_deref().unwrap_or("0");
            let output_atom = Atom::parse(&format!("{cp}:{slot}"))?;

            if let VariableFilter::Dependencies {
                excludes_output, ..
            } = &self.filter
                && excludes_output
                    .iter()
                    .any(|pattern| atom_matches_atom(pattern, &output_atom))
            {
                continue;
            }

            let Some(metadata_cpv) = metadata.match_atom(&output_atom).pop() else {
                continue;
            };
            let value = metadata
                .aux_get(&metadata_cpv, &self.variable)
                .unwrap_or_default();
            let selected = match &self.filter {
                VariableFilter::Dependencies {
                    includes, excludes, ..
                } => dependency_value_matches(&value, includes, excludes)?,
                VariableFilter::Values { includes, excludes } => {
                    let values: BTreeSet<&str> = value.split_whitespace().collect();
                    (includes.is_empty()
                        || includes.iter().any(|item| values.contains(item.as_str())))
                        && !excludes.iter().any(|item| values.contains(item.as_str()))
                }
            };
            if selected {
                push_unique(&mut atoms, output_atom);
            }
        }
        self.atoms = atoms;
        Ok(())
    }

    pub fn atoms(&self) -> &[Atom] {
        &self.atoms
    }
}

/// A package set loaded from the first atom token of each configuration-file
/// line, matching package.use/package.mask-style files.
#[derive(Debug, Clone)]
pub struct ConfigFileSet {
    filename: PathBuf,
    atoms: Vec<Atom>,
}

impl ConfigFileSet {
    pub fn new(filename: impl Into<PathBuf>) -> Self {
        Self {
            filename: filename.into(),
            atoms: Vec::new(),
        }
    }

    /// Re-reads the file and replaces the set. A missing file is an empty set,
    /// as it is for Portage's `KeyListFileLoader`.
    pub fn refresh(&mut self) -> Result<(), SetError> {
        let content = read_optional(&self.filename)?;
        self.atoms = content
            .lines()
            .filter_map(|line| {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    return None;
                }
                line.split_whitespace().next().and_then(parse_plain_atom)
            })
            .fold(Vec::new(), |mut atoms, atom| {
                push_unique(&mut atoms, atom);
                atoms
            });
        Ok(())
    }

    pub fn atoms(&self) -> &[Atom] {
        &self.atoms
    }
}

/// A package set generated from one command's standard output.
///
/// The command is stored as a program plus argv. Callers that need shell
/// syntax can explicitly use `sh -c` without this module concatenating input.
#[derive(Debug, Clone)]
pub struct CommandOutputSet {
    program: OsString,
    args: Vec<OsString>,
    atoms: Vec<Atom>,
}

impl CommandOutputSet {
    pub fn new<P, I, S>(program: P, args: I) -> Self
    where
        P: Into<OsString>,
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        Self {
            program: program.into(),
            args: args.into_iter().map(Into::into).collect(),
            atoms: Vec::new(),
        }
    }

    /// Runs the command and replaces the set only after a successful exit.
    pub fn refresh(&mut self) -> Result<(), SetError> {
        let mut command = Command::new(&self.program);
        command.args(&self.args);
        let output = crate::runtime::block_on(crate::executor::spawn::output(command))?;
        if !output.status.success() {
            return Err(SetError::CommandFailed(output.status.code()));
        }
        let content = String::from_utf8_lossy(&output.stdout);
        self.atoms = content
            .lines()
            .filter_map(|line| parse_plain_atom(line.trim()))
            .fold(Vec::new(), |mut atoms, atom| {
                push_unique(&mut atoms, atom);
                atoms
            });
        Ok(())
    }

    pub fn atoms(&self) -> &[Atom] {
        &self.atoms
    }
}

fn validate_plain_atoms<'a>(atoms: impl IntoIterator<Item = &'a Atom>) -> Result<(), SetError> {
    for atom in atoms {
        if atom.cp().contains('*') {
            return Err(AtomError::WildcardNotAllowed.into());
        }
        if atom.repo.is_some() {
            return Err(AtomError::RepositoryNotAllowed.into());
        }
    }
    Ok(())
}

fn dependency_value_matches(
    value: &str,
    includes: &[Atom],
    excludes: &[Atom],
) -> Result<bool, SetError> {
    let reduced = use_reduce(value, &UseReduceOptions::default())?;
    let mut dependencies = Vec::new();
    collect_dependency_atoms(&reduced, &mut dependencies)?;
    for dependency in dependencies {
        if excludes
            .iter()
            .any(|pattern| atom_matches_atom(pattern, &dependency))
        {
            return Ok(false);
        }
        if includes
            .iter()
            .any(|pattern| atom_matches_atom(pattern, &dependency))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn collect_dependency_atoms(nodes: &[Dep], atoms: &mut Vec<Atom>) -> Result<(), SetError> {
    for node in nodes {
        match node {
            Dep::Token(token) if token == "||" => {}
            Dep::Token(token) => atoms.push(Atom::parse(token)?),
            Dep::Group(children) => collect_dependency_atoms(children, atoms)?,
        }
    }
    Ok(())
}

fn atom_matches_atom(pattern: &Atom, atom: &Atom) -> bool {
    let candidate = Candidate {
        cpv: atom.cpv(),
        slot: atom.slot().map(str::to_string),
        sub_slot: atom.sub_slot().map(str::to_string),
        repo: atom.repo.clone(),
        use_enabled: BTreeSet::new(),
        iuse: BTreeSet::new(),
    };
    !match_from_list(pattern, &[candidate]).is_empty()
}

fn parse_plain_atom(value: &str) -> Option<Atom> {
    Atom::parse(value).ok()
}

fn push_unique(atoms: &mut Vec<Atom>, atom: Atom) {
    if !atoms.contains(&atom) {
        atoms.push(atom);
    }
}

fn read_optional(path: &Path) -> io::Result<String> {
    match std::fs::read(path) {
        Ok(content) => Ok(String::from_utf8_lossy(&content).into_owned()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(error),
    }
}

pub const MAX_GLSA_XML_BYTES: usize = 1024 * 1024;
const MAX_GLSA_DIRECTORY_BYTES: u64 = 256 * 1024 * 1024;
const MAX_GLSA_FILES: usize = 10_000;
const MAX_GLSA_XML_EVENTS: usize = 100_000;
const MAX_GLSA_XML_DEPTH: usize = 64;
const MAX_GLSA_PACKAGES: usize = 4_096;
const MAX_GLSA_RANGES: usize = 16_384;
const MAX_GLSA_VERSION_BYTES: usize = 256;

/// Failure while loading or evaluating Gentoo GLSA metadata.
#[derive(Debug)]
pub enum GlsaError {
    Io(io::Error),
    Xml(String),
    Format(String),
    Limit(&'static str),
}

impl fmt::Display for GlsaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => error.fmt(f),
            Self::Xml(message) => write!(f, "invalid GLSA XML: {message}"),
            Self::Format(message) => write!(f, "invalid GLSA format: {message}"),
            Self::Limit(message) => write!(f, "GLSA input limit exceeded: {message}"),
        }
    }
}

impl std::error::Error for GlsaError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Xml(_) | Self::Format(_) | Self::Limit(_) => None,
        }
    }
}

impl From<io::Error> for GlsaError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// A GLSA version range, including Portage's revision-only range operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlsaRangeKind {
    LessOrEqual,
    LessThan,
    Equal,
    GreaterThan,
    GreaterOrEqual,
    RevisionGreaterOrEqual,
    RevisionLessOrEqual,
    RevisionGreaterThan,
    RevisionLessThan,
}

impl GlsaRangeKind {
    fn parse(value: &str) -> Result<Self, GlsaError> {
        match value {
            "le" => Ok(Self::LessOrEqual),
            "lt" => Ok(Self::LessThan),
            "eq" => Ok(Self::Equal),
            "gt" => Ok(Self::GreaterThan),
            "ge" => Ok(Self::GreaterOrEqual),
            "rge" => Ok(Self::RevisionGreaterOrEqual),
            "rle" => Ok(Self::RevisionLessOrEqual),
            "rgt" => Ok(Self::RevisionGreaterThan),
            "rlt" => Ok(Self::RevisionLessThan),
            _ => Err(GlsaError::Format(format!(
                "invalid version range '{value}'"
            ))),
        }
    }

    fn atom_operator(self) -> Option<&'static str> {
        match self {
            Self::LessOrEqual => Some("<="),
            Self::LessThan => Some("<"),
            Self::Equal => Some("="),
            Self::GreaterThan => Some(">"),
            Self::GreaterOrEqual => Some(">="),
            Self::RevisionGreaterOrEqual
            | Self::RevisionLessOrEqual
            | Self::RevisionGreaterThan
            | Self::RevisionLessThan => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlsaRange {
    pub kind: GlsaRangeKind,
    pub version: String,
    pub slot: Option<String>,
}

impl GlsaRange {
    pub fn matches_version(&self, candidate: &str) -> bool {
        if !is_version(candidate) {
            return false;
        }
        match self.kind {
            GlsaRangeKind::LessOrEqual => vercmp(candidate, &self.version).is_le(),
            GlsaRangeKind::LessThan => vercmp(candidate, &self.version).is_lt(),
            GlsaRangeKind::Equal => vercmp(candidate, &self.version).is_eq(),
            GlsaRangeKind::GreaterThan => vercmp(candidate, &self.version).is_gt(),
            GlsaRangeKind::GreaterOrEqual => vercmp(candidate, &self.version).is_ge(),
            GlsaRangeKind::RevisionGreaterOrEqual
            | GlsaRangeKind::RevisionLessOrEqual
            | GlsaRangeKind::RevisionGreaterThan
            | GlsaRangeKind::RevisionLessThan => self.matches_revision(candidate),
        }
    }

    fn matches_revision(&self, candidate: &str) -> bool {
        let (candidate_base, candidate_revision) = split_glsa_revision(candidate);
        let (wanted_base, wanted_revision) = split_glsa_revision(&self.version);
        if !vercmp(candidate_base, wanted_base).is_eq() {
            return false;
        }
        match self.kind {
            GlsaRangeKind::RevisionGreaterOrEqual => candidate_revision >= wanted_revision,
            GlsaRangeKind::RevisionLessOrEqual => candidate_revision <= wanted_revision,
            GlsaRangeKind::RevisionGreaterThan => candidate_revision > wanted_revision,
            GlsaRangeKind::RevisionLessThan => candidate_revision < wanted_revision,
            _ => false,
        }
    }

    fn atom(&self, package: &str) -> Result<Option<Atom>, GlsaError> {
        let slot = self
            .slot
            .as_deref()
            .map(|slot| format!(":{slot}"))
            .unwrap_or_default();
        let Some(operator) = self.kind.atom_operator() else {
            Atom::parse(&format!("{package}{slot}"))
                .map_err(|error| GlsaError::Format(format!("invalid package range: {error}")))?;
            return Ok(None);
        };
        Atom::parse(&format!("{operator}{package}-{}{slot}", self.version))
            .map(Some)
            .map_err(|error| GlsaError::Format(format!("invalid package range: {error}")))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlsaPackage {
    pub name: String,
    pub architectures: Vec<String>,
    pub vulnerable: Vec<GlsaRange>,
    pub unaffected: Vec<GlsaRange>,
}

impl GlsaPackage {
    fn applies_to_arch(&self, arch: &str) -> bool {
        self.architectures
            .iter()
            .any(|value| value == "*" || value == arch)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlsaAdvisory {
    pub id: String,
    pub product_type: String,
    pub packages: Vec<GlsaPackage>,
}

#[derive(Debug)]
struct GlsaPackageBuilder {
    name: String,
    architectures: Vec<String>,
    vulnerable: Vec<GlsaRange>,
    unaffected: Vec<GlsaRange>,
}

#[derive(Debug)]
struct GlsaRangeBuilder {
    kind: GlsaRangeKind,
    slot: Option<String>,
    text: String,
    vulnerable: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GlsaElement {
    Glsa,
    Product,
    Affected,
    Package,
    Vulnerable,
    Unaffected,
    Other,
}

impl GlsaAdvisory {
    /// Parses one bounded UTF-8 GLSA document without resolving external DTDs.
    pub fn parse(xml: &str) -> Result<Self, GlsaError> {
        if xml.len() > MAX_GLSA_XML_BYTES {
            return Err(GlsaError::Limit("document exceeds 1 MiB"));
        }

        let mut reader = Reader::from_str(xml);
        reader.config_mut().expand_empty_elements = true;
        reader.config_mut().enable_all_checks(true);
        let mut stack = Vec::new();
        let mut events = 0usize;
        let mut doctype_seen = false;
        let mut root_seen = false;
        let mut root_closed = false;
        let mut affected_seen = false;
        let mut id = None;
        let mut product_type = None;
        let mut packages = Vec::new();
        let mut range_count = 0usize;
        let mut package = None;
        let mut range = None;

        loop {
            events = events
                .checked_add(1)
                .ok_or(GlsaError::Limit("event counter overflow"))?;
            if events > MAX_GLSA_XML_EVENTS {
                return Err(GlsaError::Limit("too many XML events"));
            }
            let event = reader
                .read_event()
                .map_err(|error| GlsaError::Xml(error.to_string()))?;
            match event {
                Event::Start(start) => {
                    if range.is_some() {
                        return Err(GlsaError::Format(
                            "version ranges cannot contain nested elements".to_string(),
                        ));
                    }
                    let parent = stack.last().copied();
                    let element = classify_glsa_element(start.name().as_ref(), parent)?;
                    if stack.is_empty() {
                        if root_seen {
                            return Err(GlsaError::Format(
                                "multiple document elements".to_string(),
                            ));
                        }
                        root_seen = true;
                        id = Some(required_xml_attribute(&start, b"id", reader.decoder())?);
                    }
                    if stack.len() + 1 > MAX_GLSA_XML_DEPTH {
                        return Err(GlsaError::Limit("XML nesting exceeds 64 elements"));
                    }

                    match element {
                        GlsaElement::Product => {
                            product_type =
                                Some(required_xml_attribute(&start, b"type", reader.decoder())?);
                        }
                        GlsaElement::Affected => affected_seen = true,
                        GlsaElement::Package => {
                            if package.is_some() {
                                return Err(GlsaError::Format(
                                    "nested GLSA package elements are not allowed".to_string(),
                                ));
                            }
                            let name = required_xml_attribute(&start, b"name", reader.decoder())?;
                            validate_glsa_package_name(&name)?;
                            let arch = required_xml_attribute(&start, b"arch", reader.decoder())?;
                            package = Some(GlsaPackageBuilder {
                                name,
                                architectures: parse_glsa_architectures(&arch)?,
                                vulnerable: Vec::new(),
                                unaffected: Vec::new(),
                            });
                        }
                        GlsaElement::Vulnerable | GlsaElement::Unaffected => {
                            if package.is_none() {
                                return Err(GlsaError::Format(
                                    "version range outside a package".to_string(),
                                ));
                            }
                            range_count += 1;
                            if range_count > MAX_GLSA_RANGES {
                                return Err(GlsaError::Limit("too many GLSA version ranges"));
                            }
                            let kind = GlsaRangeKind::parse(&required_xml_attribute(
                                &start,
                                b"range",
                                reader.decoder(),
                            )?)?;
                            let slot = optional_xml_attribute(&start, b"slot", reader.decoder())?
                                .filter(|value| !value.is_empty() && value != "*");
                            range = Some(GlsaRangeBuilder {
                                kind,
                                slot,
                                text: String::new(),
                                vulnerable: element == GlsaElement::Vulnerable,
                            });
                        }
                        GlsaElement::Glsa | GlsaElement::Other => {}
                    }
                    stack.push(element);
                }
                Event::End(_) => {
                    let element = stack.pop().ok_or_else(|| {
                        GlsaError::Format("closing element without an opener".to_string())
                    })?;
                    match element {
                        GlsaElement::Vulnerable | GlsaElement::Unaffected => {
                            let builder = range.take().ok_or_else(|| {
                                GlsaError::Format("missing version range state".to_string())
                            })?;
                            let value = builder.text.trim();
                            if !is_version(value) {
                                return Err(GlsaError::Format(format!(
                                    "invalid GLSA version '{value}'"
                                )));
                            }
                            let parsed = GlsaRange {
                                kind: builder.kind,
                                version: value.to_string(),
                                slot: builder.slot,
                            };
                            let package = package.as_mut().ok_or_else(|| {
                                GlsaError::Format("range closed outside a package".to_string())
                            })?;
                            parsed.atom(&package.name)?;
                            if builder.vulnerable {
                                package.vulnerable.push(parsed);
                            } else {
                                package.unaffected.push(parsed);
                            }
                        }
                        GlsaElement::Package => {
                            let package = package.take().ok_or_else(|| {
                                GlsaError::Format("missing package state".to_string())
                            })?;
                            packages.push(GlsaPackage {
                                name: package.name,
                                architectures: package.architectures,
                                vulnerable: package.vulnerable,
                                unaffected: package.unaffected,
                            });
                            if packages.len() > MAX_GLSA_PACKAGES {
                                return Err(GlsaError::Limit("too many GLSA packages"));
                            }
                        }
                        GlsaElement::Glsa => root_closed = true,
                        GlsaElement::Product | GlsaElement::Affected | GlsaElement::Other => {}
                    }
                }
                Event::Text(text) => {
                    if let Some(range) = range.as_mut() {
                        let text = text
                            .xml_content(XmlVersion::Implicit1_0)
                            .map_err(|error| GlsaError::Xml(error.to_string()))?;
                        append_glsa_range_text(&mut range.text, &text)?;
                    }
                }
                Event::CData(text) => {
                    if let Some(range) = range.as_mut() {
                        let text = text
                            .xml_content(XmlVersion::Implicit1_0)
                            .map_err(|error| GlsaError::Xml(error.to_string()))?;
                        append_glsa_range_text(&mut range.text, &text)?;
                    }
                }
                Event::GeneralRef(reference) => {
                    let value = decode_xml_reference(&reference)?;
                    if let Some(range) = range.as_mut() {
                        append_glsa_range_text(&mut range.text, &value)?;
                    }
                }
                Event::DocType(doctype) => {
                    if doctype_seen {
                        return Err(GlsaError::Format(
                            "multiple GLSA document types".to_string(),
                        ));
                    }
                    let doctype = doctype
                        .decode()
                        .map_err(|error| GlsaError::Xml(error.to_string()))?;
                    validate_glsa_doctype(&doctype)?;
                    doctype_seen = true;
                }
                Event::Eof => break,
                Event::Decl(_) | Event::PI(_) | Event::Comment(_) | Event::Empty(_) => {}
            }
        }

        if !doctype_seen {
            return Err(GlsaError::Format("missing GLSA document type".to_string()));
        }
        if !root_seen || !root_closed || !stack.is_empty() {
            return Err(GlsaError::Format("incomplete GLSA document".to_string()));
        }
        if !affected_seen {
            return Err(GlsaError::Format("missing affected element".to_string()));
        }
        let id = id
            .filter(|id| !id.is_empty())
            .ok_or_else(|| GlsaError::Format("missing or empty GLSA id".to_string()))?;
        let product_type = product_type
            .filter(|value| !value.is_empty())
            .ok_or_else(|| GlsaError::Format("missing or empty GLSA product type".to_string()))?;
        Ok(Self {
            id,
            product_type,
            packages,
        })
    }
}

fn classify_glsa_element(
    name: &[u8],
    parent: Option<GlsaElement>,
) -> Result<GlsaElement, GlsaError> {
    match (parent, name) {
        (None, b"glsa") => Ok(GlsaElement::Glsa),
        (None, _) => Err(GlsaError::Format(
            "document element must be glsa".to_string(),
        )),
        (Some(GlsaElement::Glsa), b"product") => Ok(GlsaElement::Product),
        (Some(GlsaElement::Glsa), b"affected") => Ok(GlsaElement::Affected),
        (Some(GlsaElement::Affected), b"package") => Ok(GlsaElement::Package),
        (Some(GlsaElement::Package), b"vulnerable") => Ok(GlsaElement::Vulnerable),
        (Some(GlsaElement::Package), b"unaffected") => Ok(GlsaElement::Unaffected),
        _ => Ok(GlsaElement::Other),
    }
}

fn optional_xml_attribute(
    element: &BytesStart<'_>,
    name: &[u8],
    decoder: Decoder,
) -> Result<Option<String>, GlsaError> {
    for attribute in element.attributes() {
        let attribute = attribute.map_err(|error| GlsaError::Xml(error.to_string()))?;
        if attribute.key.as_ref() == name {
            return attribute
                .decoded_and_normalized_value(XmlVersion::Implicit1_0, decoder)
                .map(|value| Some(value.into_owned()))
                .map_err(|error| GlsaError::Xml(error.to_string()));
        }
    }
    Ok(None)
}

fn required_xml_attribute(
    element: &BytesStart<'_>,
    name: &[u8],
    decoder: Decoder,
) -> Result<String, GlsaError> {
    optional_xml_attribute(element, name, decoder)?.ok_or_else(|| {
        GlsaError::Format(format!(
            "missing '{}' attribute",
            String::from_utf8_lossy(name)
        ))
    })
}

fn validate_glsa_doctype(doctype: &str) -> Result<(), GlsaError> {
    if doctype.contains('[') {
        return Err(GlsaError::Format(
            "GLSA entity declarations are not supported".to_string(),
        ));
    }
    let supported = [
        "http://www.gentoo.org/dtd/glsa.dtd",
        "http://www.gentoo.org/dtd/glsa-2.dtd",
    ];
    if !doctype.trim_start().starts_with("glsa SYSTEM")
        || !supported.iter().any(|url| {
            doctype.contains(&format!("\"{url}\"")) || doctype.contains(&format!("'{url}'"))
        })
    {
        return Err(GlsaError::Format(format!(
            "unsupported GLSA document type '{doctype}'"
        )));
    }
    Ok(())
}

fn validate_glsa_package_name(name: &str) -> Result<(), GlsaError> {
    let atom = Atom::parse(name)
        .map_err(|error| GlsaError::Format(format!("invalid package name '{name}': {error}")))?;
    if atom.blocker.is_some()
        || atom.operator.is_some()
        || atom.version.is_some()
        || atom.slot.is_some()
        || atom.use_deps.is_some()
        || atom.repo.is_some()
        || atom.cp() != name
    {
        return Err(GlsaError::Format(format!("invalid package name '{name}'")));
    }
    Ok(())
}

fn parse_glsa_architectures(value: &str) -> Result<Vec<String>, GlsaError> {
    if value == "*" {
        return Ok(vec![value.to_string()]);
    }
    if value.is_empty()
        || !value.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"-_ ".contains(&byte)
        })
    {
        return Err(GlsaError::Format(format!(
            "unrecognized GLSA architecture list '{value}'"
        )));
    }
    let architectures: Vec<String> = value.split_whitespace().map(str::to_string).collect();
    if architectures.is_empty() {
        return Err(GlsaError::Format(
            "empty GLSA architecture list".to_string(),
        ));
    }
    Ok(architectures)
}

fn append_glsa_range_text(output: &mut String, value: &str) -> Result<(), GlsaError> {
    if output.len().saturating_add(value.len()) > MAX_GLSA_VERSION_BYTES {
        return Err(GlsaError::Limit("GLSA version exceeds 256 bytes"));
    }
    output.push_str(value);
    Ok(())
}

fn decode_xml_reference(reference: &BytesRef<'_>) -> Result<String, GlsaError> {
    if let Some(value) = reference
        .resolve_char_ref()
        .map_err(|error| GlsaError::Xml(error.to_string()))?
    {
        return Ok(value.to_string());
    }
    let name = reference
        .decode()
        .map_err(|error| GlsaError::Xml(error.to_string()))?;
    resolve_predefined_entity(&name)
        .map(str::to_string)
        .ok_or_else(|| GlsaError::Format(format!("unknown XML entity '&{name};'")))
}

fn split_glsa_revision(version: &str) -> (&str, u64) {
    if let Some((base, revision)) = version.rsplit_once("-r")
        && !base.is_empty()
        && revision.chars().all(|value| value.is_ascii_digit())
    {
        return (base, revision.parse().unwrap_or(u64::MAX));
    }
    (version, 0)
}

/// A collection of GLSA advisories that selects concrete security upgrades.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SecuritySet {
    advisories: Vec<GlsaAdvisory>,
}

impl SecuritySet {
    pub fn new(advisories: Vec<GlsaAdvisory>) -> Self {
        Self { advisories }
    }

    /// Loads all `glsa-*.xml` files from one repository metadata directory.
    pub fn from_directory(directory: impl AsRef<Path>) -> Result<Self, GlsaError> {
        let directory = directory.as_ref();
        let metadata = match std::fs::symlink_metadata(directory) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error.into()),
        };
        if !metadata.file_type().is_dir() {
            return Err(GlsaError::Format(format!(
                "GLSA path is not a directory: {}",
                directory.display()
            )));
        }

        let mut files = Vec::new();
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let Some(id) = name
                .strip_prefix("glsa-")
                .and_then(|name| name.strip_suffix(".xml"))
            else {
                continue;
            };
            if id.is_empty() {
                continue;
            }
            files.push((entry.path(), id.to_string()));
            if files.len() > MAX_GLSA_FILES {
                return Err(GlsaError::Limit("more than 10000 GLSA files"));
            }
        }
        files.sort_by(|left, right| left.0.cmp(&right.0));

        let mut advisories = Vec::with_capacity(files.len());
        let mut ids = BTreeSet::new();
        let mut total_bytes = 0u64;
        for (path, expected_id) in files {
            if !valid_glsa_id(&expected_id) {
                return Err(GlsaError::Format(format!(
                    "invalid GLSA filename '{}'",
                    path.display()
                )));
            }
            let metadata = std::fs::symlink_metadata(&path)?;
            if !metadata.file_type().is_file() {
                return Err(GlsaError::Format(format!(
                    "GLSA is not a regular file: {}",
                    path.display()
                )));
            }
            if metadata.len() > MAX_GLSA_XML_BYTES as u64 {
                return Err(GlsaError::Limit("document exceeds 1 MiB"));
            }
            let mut bytes = Vec::with_capacity(metadata.len() as usize);
            std::fs::File::open(&path)?
                .take(MAX_GLSA_XML_BYTES as u64 + 1)
                .read_to_end(&mut bytes)?;
            if bytes.len() > MAX_GLSA_XML_BYTES {
                return Err(GlsaError::Limit("document exceeds 1 MiB"));
            }
            total_bytes = total_bytes
                .checked_add(bytes.len() as u64)
                .ok_or(GlsaError::Limit("directory size overflow"))?;
            if total_bytes > MAX_GLSA_DIRECTORY_BYTES {
                return Err(GlsaError::Limit("GLSA directory exceeds 256 MiB"));
            }
            let xml = std::str::from_utf8(&bytes).map_err(|error| {
                GlsaError::Format(format!("{} is not UTF-8: {error}", path.display()))
            })?;
            let advisory = GlsaAdvisory::parse(xml)?;
            if advisory.id != expected_id {
                return Err(GlsaError::Format(format!(
                    "filename and internal id do not match: {expected_id} != {}",
                    advisory.id
                )));
            }
            if !ids.insert(advisory.id.clone()) {
                return Err(GlsaError::Format(format!(
                    "duplicate GLSA id '{}'",
                    advisory.id
                )));
            }
            advisories.push(advisory);
        }
        Ok(Self { advisories })
    }

    pub fn advisories(&self) -> &[GlsaAdvisory] {
        &self.advisories
    }

    /// Selects the lowest visible unaffected upgrade for each vulnerable slot.
    pub fn select_updates(
        &self,
        arch: &str,
        available: &PackageDb,
        installed: &PackageDb,
    ) -> Result<Vec<Atom>, GlsaError> {
        self.select_updates_with_mode(arch, available, installed, true)
    }

    /// Selects security upgrades, choosing the lowest candidate when
    /// `least_change` is true and the highest candidate otherwise.
    pub fn select_updates_with_mode(
        &self,
        arch: &str,
        available: &PackageDb,
        installed: &PackageDb,
        least_change: bool,
    ) -> Result<Vec<Atom>, GlsaError> {
        let mut selected: BTreeMap<(String, String), String> = BTreeMap::new();
        for advisory in &self.advisories {
            if advisory.product_type != "ebuild" {
                continue;
            }
            for package in &advisory.packages {
                if !package.applies_to_arch(arch) {
                    continue;
                }
                let vulnerable = matching_glsa_ranges(installed, package, &package.vulnerable)?;
                let unaffected_installed =
                    matching_glsa_ranges(installed, package, &package.unaffected)?;
                let vulnerable: Vec<String> = vulnerable
                    .difference(&unaffected_installed)
                    .cloned()
                    .collect();
                if vulnerable.is_empty() {
                    continue;
                }

                let mut updates = matching_glsa_ranges(available, package, &package.unaffected)?;
                updates.retain(|cpv| !unaffected_installed.contains(cpv));
                for installed_cpv in vulnerable {
                    let Some(installed_version) = split_cpv(&installed_cpv).1 else {
                        continue;
                    };
                    let installed_slot = package_slot(installed, &installed_cpv);
                    let candidate = updates
                        .iter()
                        .filter(|cpv| package_slot(available, cpv) == installed_slot)
                        .filter(|cpv| {
                            split_cpv(cpv)
                                .1
                                .is_some_and(|version| vercmp(&version, &installed_version).is_gt())
                        })
                        .min_by(|left, right| {
                            let ordering = cpv_cmp(left, right);
                            if least_change {
                                ordering
                            } else {
                                ordering.reverse()
                            }
                        })
                        .cloned();
                    let Some(candidate) = candidate else {
                        continue;
                    };
                    let key = (split_cpv(&candidate).0, package_slot(available, &candidate));
                    match selected.get_mut(&key) {
                        Some(existing) if cpv_cmp(&candidate, existing).is_gt() => {
                            *existing = candidate;
                        }
                        Some(_) => {}
                        None => {
                            selected.insert(key, candidate);
                        }
                    }
                }
            }
        }

        selected
            .into_values()
            .map(|cpv| {
                Atom::parse(&format!("={cpv}")).map_err(|error| {
                    GlsaError::Format(format!("invalid selected GLSA package '{cpv}': {error}"))
                })
            })
            .collect()
    }
}

fn valid_glsa_id(value: &str) -> bool {
    value.len() == 9
        && value.as_bytes().get(6) == Some(&b'-')
        && value[..6].bytes().all(|byte| byte.is_ascii_digit())
        && value[7..].bytes().all(|byte| byte.is_ascii_digit())
}

fn matching_glsa_ranges(
    db: &PackageDb,
    package: &GlsaPackage,
    ranges: &[GlsaRange],
) -> Result<BTreeSet<String>, GlsaError> {
    let mut matched = BTreeSet::new();
    for range in ranges {
        if let Some(atom) = range.atom(&package.name)? {
            matched.extend(db.match_atom(&atom));
            continue;
        }
        matched.extend(db.iter().filter_map(|(cpv, metadata)| {
            let (cp, version) = split_cpv(cpv);
            (cp == package.name
                && version
                    .as_deref()
                    .is_some_and(|version| range.matches_version(version))
                && range
                    .slot
                    .as_deref()
                    .is_none_or(|slot| metadata.slot.as_deref().unwrap_or("0") == slot))
            .then(|| cpv.to_string())
        }));
    }
    Ok(matched)
}

fn package_slot(db: &PackageDb, cpv: &str) -> String {
    db.metadata(cpv)
        .and_then(|metadata| metadata.slot.clone())
        .unwrap_or_else(|| "0".to_string())
}

/// One invalid world-file entry found by [`WorldFile::diagnose`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorldIssue {
    Masked { atom: String, reasons: Vec<String> },
    Missing(String),
    Invalid(String),
    NotInstalled(String),
}

impl WorldIssue {
    pub fn message(&self) -> String {
        match self {
            Self::Masked { atom, reasons } if reasons.is_empty() => {
                format!("'{atom}' has no visible ebuilds")
            }
            Self::Masked { atom, reasons } => {
                format!("'{atom}' has no visible ebuilds [{}]", reasons.join(", "))
            }
            Self::Missing(atom) => format!("'{atom}' has no available ebuilds"),
            Self::Invalid(atom) => format!("'{atom}' is not a valid atom"),
            Self::NotInstalled(atom) => format!("'{atom}' is not installed"),
        }
    }

    fn sort_key(&self) -> (u8, &str) {
        match self {
            Self::Masked { atom, .. } => (0, atom),
            Self::Missing(atom) => (1, atom),
            Self::Invalid(atom) => (2, atom),
            Self::NotInstalled(atom) => (3, atom),
        }
    }
}

/// Read-only diagnosis of a world file and the entries safe to retain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorldMaintenanceReport {
    issues: Vec<WorldIssue>,
    okay: Vec<String>,
}

impl WorldMaintenanceReport {
    pub fn is_clean(&self) -> bool {
        self.issues.is_empty()
    }

    pub fn issues(&self) -> &[WorldIssue] {
        &self.issues
    }

    pub fn messages(&self) -> Vec<String> {
        self.issues.iter().map(WorldIssue::message).collect()
    }

    /// Returns the repaired world data without writing to the filesystem.
    pub fn fixed_world(&self) -> WorldFile {
        WorldFile {
            atoms: self.okay.clone(),
        }
    }
}

/// The world file (`@selected`): the user-requested package atoms, one per
/// line. Ported from `WorldSelectedPackagesSet`.
#[derive(Debug, Clone, Default)]
pub struct WorldFile {
    atoms: Vec<String>,
}

impl WorldFile {
    /// Parses a world file's contents (one atom per line, `#` comments).
    pub fn parse(content: &str) -> Self {
        let atoms = content
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(str::to_string)
            .collect();
        Self { atoms }
    }

    /// The atoms currently in the world file.
    pub fn atoms(&self) -> &[String] {
        &self.atoms
    }

    /// Diagnoses entries when every available package is visible.
    pub fn diagnose(&self, available: &PackageDb, installed: &PackageDb) -> WorldMaintenanceReport {
        self.diagnose_with_visibility(available, installed, |_, _| None)
    }

    /// Diagnoses entries using Portage's world-maintenance precedence.
    ///
    /// `masking_status` returns `None` for a visible CPV or the reasons that a
    /// CPV is masked. Reasons from live ebuilds are intentionally omitted.
    pub fn diagnose_with_visibility<F>(
        &self,
        available: &PackageDb,
        installed: &PackageDb,
        mut masking_status: F,
    ) -> WorldMaintenanceReport
    where
        F: FnMut(&str, &PackageMetadata) -> Option<Vec<String>>,
    {
        let mut issues = Vec::new();
        let mut okay = Vec::new();
        for value in self.atoms.iter().cloned().collect::<BTreeSet<_>>() {
            let atom = match Atom::parse(&value) {
                Ok(atom) => atom,
                Err(_) => {
                    issues.push(WorldIssue::Invalid(value));
                    continue;
                }
            };
            let existing = available.match_atom(&atom);
            if existing.is_empty() {
                issues.push(WorldIssue::Missing(value));
                continue;
            }
            if installed.match_atom(&atom).is_empty() {
                issues.push(WorldIssue::NotInstalled(value));
                continue;
            }

            let mut reasons = BTreeSet::new();
            let mut visible = false;
            for cpv in existing {
                let Some(metadata) = available.metadata(&cpv) else {
                    continue;
                };
                match masking_status(&cpv, metadata) {
                    None => {
                        visible = true;
                        break;
                    }
                    Some(cpv_reasons) if !package_is_live(metadata) => {
                        reasons.extend(cpv_reasons);
                    }
                    Some(_) => {}
                }
            }
            if visible {
                okay.push(value);
            } else {
                issues.push(WorldIssue::Masked {
                    atom: value,
                    reasons: reasons.into_iter().collect(),
                });
            }
        }
        issues.sort_by(|left, right| left.sort_key().cmp(&right.sort_key()));
        WorldMaintenanceReport { issues, okay }
    }

    /// Adds an atom if not already present (mirrors `world` update on install).
    /// Returns true if it was newly added.
    pub fn add(&mut self, atom: impl Into<String>) -> bool {
        let atom = atom.into();
        if self.atoms.contains(&atom) {
            false
        } else {
            self.atoms.push(atom);
            true
        }
    }

    /// Removes an atom (mirrors world update on unmerge). Returns true if it
    /// was present.
    pub fn remove(&mut self, atom: &str) -> bool {
        let before = self.atoms.len();
        self.atoms.retain(|a| a != atom);
        self.atoms.len() != before
    }

    /// Renders the world file back to text (sorted, one atom per line), the
    /// canonical on-disk form emerge writes.
    pub fn render(&self) -> String {
        let mut sorted = self.atoms.clone();
        sorted.sort();
        let mut out = sorted.join("\n");
        if !out.is_empty() {
            out.push('\n');
        }
        out
    }
}

fn package_is_live(metadata: &PackageMetadata) -> bool {
    metadata
        .raw("PROPERTIES")
        .is_some_and(|properties| properties.split_whitespace().any(|value| value == "live"))
}
