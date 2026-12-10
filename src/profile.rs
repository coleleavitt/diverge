//! Profile parent-chain resolution and stacked profile settings.
//!
//! A Portage profile is a directory that may contain a `parent` file listing
//! other profile directories (relative or absolute), plus settings files such
//! as `make.defaults`, `packages`, `package.use`, `package.mask`,
//! `package.keywords`/`package.accept_keywords`, `use.force`, and `use.mask`.
//!
//! This module resolves the parent chain depth-first (parents before children,
//! matching upstream `LocationsManager._addProfile`) and stacks each settings
//! file across the chain with the [`crate::util`] primitives. Filesystem
//! ownership is explicit: every entry point takes the profile directory path.
//!
//! Reference:
//! - `research/portage/lib/portage/package/ebuild/_config/LocationsManager.py`
//! - `research/portage/lib/portage/package/ebuild/config.py`

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};

use crate::atom::{Atom, AtomParseOptions};
use crate::config::{ParseError, getconfig};
use crate::util::{grabdict, grabfile, normalize_path, stack_dicts, stack_lists};

const PACKAGE_ATOM_OPTIONS: AtomParseOptions = AtomParseOptions {
    allow_wildcard: true,
    allow_repo: true,
};

/// Error raised while loading a profile tree.
#[derive(Debug)]
pub enum ProfileError {
    /// A `parent` file referenced a profile directory that does not exist.
    ParentNotFound {
        parent: String,
        referenced_by: PathBuf,
    },
    /// A `parent` file existed but contained no usable entries.
    EmptyParent(PathBuf),
    /// A profile directory does not exist.
    MissingProfile(PathBuf),
    /// A settings file failed to parse.
    Config(ParseError),
    /// A package policy file contained an invalid atom.
    InvalidPackageAtom {
        path: PathBuf,
        atom: String,
        reason: String,
    },
    /// An I/O error reading a profile file.
    Io(String),
}

impl fmt::Display for ProfileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ParentNotFound {
                parent,
                referenced_by,
            } => write!(
                f,
                "parent '{parent}' not found: '{}'",
                referenced_by.display()
            ),
            Self::EmptyParent(path) => write!(f, "empty parent file: '{}'", path.display()),
            Self::MissingProfile(path) => write!(f, "profile not found: '{}'", path.display()),
            Self::Config(err) => write!(f, "{err}"),
            Self::InvalidPackageAtom { path, atom, reason } => {
                write!(
                    f,
                    "{}: invalid package atom {atom:?}: {reason}",
                    path.display()
                )
            }
            Self::Io(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for ProfileError {}

impl From<ParseError> for ProfileError {
    fn from(err: ParseError) -> Self {
        Self::Config(err)
    }
}

/// Error raised while loading and resolving repository profile policy.
#[derive(Debug)]
pub enum RepositoryPolicyError {
    Repository(crate::repository::RepositoryError),
    Profile(ProfileError),
    DuplicateRepository(String),
    UnknownMaster { repository: String, master: String },
    MasterCycle(Vec<String>),
    UnknownRepository(String),
}

impl fmt::Display for RepositoryPolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Repository(error) => write!(f, "{error}"),
            Self::Profile(error) => write!(f, "{error}"),
            Self::DuplicateRepository(name) => write!(f, "duplicate repository {name:?}"),
            Self::UnknownMaster { repository, master } => {
                write!(f, "repository {repository:?} has unknown master {master:?}")
            }
            Self::MasterCycle(path) => {
                write!(f, "repository master cycle: {}", path.join(" -> "))
            }
            Self::UnknownRepository(name) => write!(f, "unknown repository {name:?}"),
        }
    }
}

impl std::error::Error for RepositoryPolicyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Repository(error) => Some(error),
            Self::Profile(error) => Some(error),
            _ => None,
        }
    }
}

impl From<crate::repository::RepositoryError> for RepositoryPolicyError {
    fn from(error: crate::repository::RepositoryError) -> Self {
        Self::Repository(error)
    }
}

impl From<ProfileError> for RepositoryPolicyError {
    fn from(error: ProfileError) -> Self {
        Self::Profile(error)
    }
}

/// Reads a profile file's text, returning `Ok(None)` when the file is absent.
fn read_optional(path: &Path) -> Result<Option<String>, ProfileError> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(ProfileError::Io(format!("{}: {err}", path.display()))),
    }
}

/// Reads a user config file or directory tree in lexical path order.
fn read_optional_recursive(path: &Path) -> Result<Option<String>, ProfileError> {
    read_optional_recursive_inner(path, &mut BTreeSet::new())
}

fn read_optional_recursive_inner(
    path: &Path,
    visited: &mut BTreeSet<PathBuf>,
) -> Result<Option<String>, ProfileError> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(ProfileError::Io(format!("{}: {err}", path.display()))),
    };
    if metadata.is_file() {
        return read_optional(path);
    }
    if !metadata.is_dir() {
        return Ok(None);
    }
    let canonical = path
        .canonicalize()
        .map_err(|err| ProfileError::Io(format!("{}: {err}", path.display())))?;
    if !visited.insert(canonical) {
        return Ok(None);
    }

    let mut entries = std::fs::read_dir(path)
        .map_err(|err| ProfileError::Io(format!("{}: {err}", path.display())))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| ProfileError::Io(format!("{}: {err}", path.display())))?;
    entries.sort_by_key(|entry| entry.file_name());
    let mut combined = String::new();
    for entry in entries {
        // _recursive_file_list (util/__init__.py:648-665): a directory named
        // in VCS_DIRS, and any dot file or `~` backup, is skipped.
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !crate::util::recursive_basename_filter(&name)
            || (crate::util::VCS_DIRS.contains(&name.as_ref()) && entry.path().is_dir())
        {
            continue;
        }
        if let Some(text) = read_optional_recursive_inner(&entry.path(), visited)? {
            combined.push_str(&text);
            if !text.ends_with('\n') {
                combined.push('\n');
            }
        }
    }
    Ok((!combined.is_empty()).then_some(combined))
}

/// The ordered profile directory stack: parents first, the selected profile
/// last. Higher index wins for stacked settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileStack {
    pub profiles: Vec<PathBuf>,
}

impl ProfileStack {
    /// Resolves the parent chain rooted at `profile_dir` depth-first. Each
    /// `parent` entry is resolved relative to the directory containing it,
    /// matching upstream's `os.path.join(currentPath, parentPath)`.
    pub fn resolve(profile_dir: impl AsRef<Path>) -> Result<Self, ProfileError> {
        let mut profiles = Vec::new();
        let mut visited = Vec::new();
        add_profile(profile_dir.as_ref(), &mut profiles, &mut visited)?;
        Ok(Self { profiles })
    }
}

fn add_profile(
    current: &Path,
    profiles: &mut Vec<PathBuf>,
    visited: &mut Vec<PathBuf>,
) -> Result<(), ProfileError> {
    if !current.is_dir() {
        return Err(ProfileError::MissingProfile(current.to_path_buf()));
    }
    // Resolve the real directory: `make.profile` is typically a symlink, and
    // its `parent` entries are relative to the link's target, not the link.
    let canonical = current
        .canonicalize()
        .map_err(|err| ProfileError::Io(format!("{}: {err}", current.display())))?;
    if visited.contains(&canonical) {
        // Already in the stack via another path; avoid cycles/duplicates.
        return Ok(());
    }
    visited.push(canonical.clone());

    let parents_file = canonical.join("parent");
    if let Some(text) = read_optional(&parents_file)? {
        let parents = grabfile(&text);
        if parents.is_empty() {
            return Err(ProfileError::EmptyParent(parents_file));
        }
        for parent in parents {
            let resolved = resolve_parent(&canonical, &parent);
            if !resolved.is_dir() {
                return Err(ProfileError::ParentNotFound {
                    parent,
                    referenced_by: parents_file.clone(),
                });
            }
            add_profile(&resolved, profiles, visited)?;
        }
    }

    profiles.push(canonical);
    Ok(())
}

fn resolve_parent(current: &Path, parent: &str) -> PathBuf {
    if parent.starts_with('/') {
        PathBuf::from(normalize_path(parent))
    } else {
        let joined = current.join(parent);
        PathBuf::from(normalize_path(&joined.to_string_lossy()))
    }
}

/// One already-parsed package-specific policy entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageRule {
    pub atom: Atom,
    pub values: Vec<String>,
}

impl PackageRule {
    /// A stable ordering key from broad to specific, matching Portage's
    /// `ordered_by_atom_specificity` behavior for the atom features modeled here.
    pub(crate) fn specificity(&self) -> i8 {
        let atom = &self.atom;
        let extended = atom.category.contains('*') || atom.package.contains('*');
        if extended {
            return if matches!(atom.operator, Some(crate::atom::Operator::EqualGlob)) {
                0
            } else if atom.slot.is_some() {
                -1
            } else {
                -2
            };
        }
        let operator = match atom.operator {
            Some(crate::atom::Operator::Equal) => 6,
            Some(crate::atom::Operator::Tilde) => 5,
            Some(crate::atom::Operator::EqualGlob) => 4,
            Some(
                crate::atom::Operator::Greater
                | crate::atom::Operator::GreaterEqual
                | crate::atom::Operator::Less
                | crate::atom::Operator::LessEqual,
            ) => 2,
            None => 1,
        };
        operator.max(if atom.slot.is_some() { 3 } else { i8::MIN })
    }
}

/// Flattened USE_EXPAND state consumed by the resolver.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UseExpandConfig {
    /// Enabled USE flags derived from configured expand variables.
    pub enabled: BTreeSet<String>,
    /// Flags in the profile's implicit IUSE domain.
    pub implicit: BTreeSet<String>,
    /// Enabled flags hidden from normal emerge USE output.
    pub hidden: BTreeSet<String>,
}

/// One source layer of USE defaults, forcing, and masking. Layers are applied
/// in repository-master/profile-parent order, while atoms inside a layer are
/// applied from least to most specific.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsePolicyLayer {
    pub use_stable: Vec<String>,
    pub package_use: Vec<PackageRule>,
    pub package_use_stable: Vec<PackageRule>,
    pub use_force: Vec<String>,
    pub use_stable_force: Vec<String>,
    pub package_use_force: Vec<PackageRule>,
    pub package_use_stable_force: Vec<PackageRule>,
    pub use_mask: Vec<String>,
    pub use_stable_mask: Vec<String>,
    pub package_use_mask: Vec<PackageRule>,
    pub package_use_stable_mask: Vec<PackageRule>,
    /// Whether this is /etc/portage/package.use, USE_ORDER's "pkg" layer
    /// above make.conf, rather than a profile's "defaults" one.
    pub user_config: bool,
}

impl UsePolicyLayer {
    fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

/// Effective mask and unmask atoms for one repository after all source layers
/// have been stacked.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackageMaskPolicy {
    pub package_mask: Vec<String>,
    pub package_unmask: Vec<String>,
}

/// Repository-scoped policy after its complete master chain has been applied.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepositoryPolicy {
    pub masters: Vec<String>,
    pub package_mask: Vec<String>,
    pub package_unmask: Vec<String>,
    pub use_policy: Vec<UsePolicyLayer>,
}

/// Policies keyed by repository name. This is the typed seam Session can load
/// from configured repository locations and pass to the resolver.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepositoryPolicySet {
    policies: BTreeMap<String, RepositoryPolicy>,
}

/// Invalid license-group graph or reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LicenseGroupError {
    Cycle { path: Vec<String> },
    NegativeMember { group: String, member: String },
}

impl fmt::Display for LicenseGroupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cycle { path } => write!(
                f,
                "circular license group {}",
                path.iter()
                    .map(|name| format!("@{name}"))
                    .collect::<Vec<_>>()
                    .join(" -> ")
            ),
            Self::NegativeMember { group, member } => {
                write!(
                    f,
                    "invalid negative member {member} in license group @{group}"
                )
            }
        }
    }
}

impl std::error::Error for LicenseGroupError {}

#[derive(Debug)]
struct RawRepositoryPolicy {
    masters: Vec<String>,
    package_mask: Vec<String>,
    package_unmask: Vec<String>,
    use_policy: UsePolicyLayer,
}

impl RepositoryPolicySet {
    /// Loads repository policy roots and resolves every `masters` chain.
    pub fn load<I, P>(locations: I) -> Result<Self, RepositoryPolicyError>
    where
        I: IntoIterator<Item = P>,
        P: AsRef<Path>,
    {
        let mut raw = BTreeMap::new();
        for location in locations {
            let location = location.as_ref();
            let name = crate::repository::repository_name(location)?;
            let profiles = location.join("profiles");
            let policy = RawRepositoryPolicy {
                masters: crate::repository::repository_masters(location)?,
                package_mask: read_optional_recursive(&profiles.join("package.mask"))?
                    .map_or(Ok(Vec::new()), |text| {
                        parse_mask_operations(&profiles.join("package.mask"), &text)
                    })?,
                package_unmask: read_optional_recursive(&profiles.join("package.unmask"))?
                    .map_or(Ok(Vec::new()), |text| {
                        parse_mask_operations(&profiles.join("package.unmask"), &text)
                    })?,
                use_policy: load_use_policy_layer(&profiles, true)?,
            };
            if raw.insert(name.clone(), policy).is_some() {
                return Err(RepositoryPolicyError::DuplicateRepository(name));
            }
        }

        let mut policies = BTreeMap::new();
        for name in raw.keys() {
            let mut chain = Vec::new();
            repository_chain(
                name,
                &raw,
                &mut Vec::new(),
                &mut BTreeSet::new(),
                &mut chain,
            )?;
            let package_mask = stack_lists(
                &chain
                    .iter()
                    .map(|name| raw[*name].package_mask.clone())
                    .collect::<Vec<_>>(),
                true,
            );
            let package_unmask = stack_lists(
                &chain
                    .iter()
                    .map(|name| raw[*name].package_unmask.clone())
                    .collect::<Vec<_>>(),
                true,
            );
            let use_policy = chain
                .iter()
                .filter_map(|name| {
                    let layer = &raw[*name].use_policy;
                    (!layer.is_empty()).then(|| layer.clone())
                })
                .collect();
            policies.insert(
                name.clone(),
                RepositoryPolicy {
                    masters: chain[..chain.len().saturating_sub(1)]
                        .iter()
                        .map(|name| (*name).clone())
                        .collect(),
                    package_mask,
                    package_unmask,
                    use_policy,
                },
            );
        }
        Ok(Self { policies })
    }

    /// Returns the resolved policy for one repository.
    pub fn get(&self, repository: &str) -> Option<&RepositoryPolicy> {
        self.policies.get(repository)
    }

    /// Returns the master-to-child USE policy layers for one repository.
    pub fn use_policy(&self, repository: &str) -> Result<&[UsePolicyLayer], RepositoryPolicyError> {
        self.get(repository)
            .map(|policy| policy.use_policy.as_slice())
            .ok_or_else(|| RepositoryPolicyError::UnknownRepository(repository.to_string()))
    }

    /// Composes repository, active-profile, and user mask policy in Portage's
    /// source order. User removals can cancel repository masks; removals in an
    /// active profile only affect its own parent profile chain.
    pub fn effective_masks(
        &self,
        repository: &str,
        profile: &ProfilePolicy,
    ) -> Result<PackageMaskPolicy, RepositoryPolicyError> {
        let repository = self
            .get(repository)
            .ok_or_else(|| RepositoryPolicyError::UnknownRepository(repository.to_string()))?;
        let profile_mask = tracked_profile_values(
            &profile.profile_package_mask,
            &profile.user_package_mask,
            &profile.package_mask,
        );
        let profile_unmask = tracked_profile_values(
            &profile.profile_package_unmask,
            &profile.user_package_unmask,
            &profile.package_unmask,
        );
        Ok(PackageMaskPolicy {
            package_mask: stack_lists(
                &[
                    repository.package_mask.clone(),
                    profile_mask,
                    profile.user_package_mask.clone(),
                ],
                true,
            ),
            package_unmask: stack_lists(
                &[
                    repository.package_unmask.clone(),
                    profile_unmask,
                    profile.user_package_unmask.clone(),
                ],
                true,
            ),
        })
    }
}

fn tracked_profile_values(base: &[String], user: &[String], fallback: &[String]) -> Vec<String> {
    if base.is_empty() && user.is_empty() {
        fallback.to_vec()
    } else {
        base.to_vec()
    }
}

fn repository_chain<'a>(
    name: &'a String,
    raw: &'a BTreeMap<String, RawRepositoryPolicy>,
    visiting: &mut Vec<&'a String>,
    seen: &mut BTreeSet<String>,
    chain: &mut Vec<&'a String>,
) -> Result<(), RepositoryPolicyError> {
    if seen.contains(name) {
        return Ok(());
    }
    if let Some(index) = visiting.iter().position(|item| *item == name) {
        let mut cycle: Vec<String> = visiting[index..]
            .iter()
            .map(|item| (*item).to_string())
            .collect();
        cycle.push(name.clone());
        return Err(RepositoryPolicyError::MasterCycle(cycle));
    }
    let policy = raw
        .get(name)
        .ok_or_else(|| RepositoryPolicyError::UnknownRepository(name.clone()))?;
    visiting.push(name);
    for master in &policy.masters {
        if !raw.contains_key(master) {
            return Err(RepositoryPolicyError::UnknownMaster {
                repository: name.clone(),
                master: master.clone(),
            });
        }
        repository_chain(master, raw, visiting, seen, chain)?;
    }
    visiting.pop();
    seen.insert(name.clone());
    chain.push(name);
    Ok(())
}

/// Typed profile policy passed into dependency resolution without reparsing
/// package atoms or profile variables.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProfilePolicy {
    pub package_mask: Vec<String>,
    pub package_unmask: Vec<String>,
    pub package_accept_keywords: Vec<PackageRule>,
    pub package_license: Vec<PackageRule>,
    pub package_properties: Vec<PackageRule>,
    pub package_accept_restrict: Vec<PackageRule>,
    pub license_groups: BTreeMap<String, BTreeSet<String>>,
    pub use_force: Vec<String>,
    pub use_mask: Vec<String>,
    pub use_stable_force: Vec<String>,
    pub use_stable_mask: Vec<String>,
    pub package_use_stable_force: Vec<PackageRule>,
    pub package_use_stable_mask: Vec<PackageRule>,
    pub use_expand: UseExpandConfig,
    /// Per-profile and user USE layers in precedence order.
    pub use_policy: Vec<UsePolicyLayer>,
    /// Final active-profile masks before `/etc/portage` is applied.
    pub profile_package_mask: Vec<String>,
    /// Raw `/etc/portage/package.mask` operations, including removals.
    pub user_package_mask: Vec<String>,
    /// Final active-profile unmask atoms before `/etc/portage` is applied.
    pub profile_package_unmask: Vec<String>,
    /// Raw `/etc/portage/package.unmask` operations, including removals.
    pub user_package_unmask: Vec<String>,
}

impl ProfilePolicy {
    /// Expands `@group` and `-@group` license tokens recursively. Invalid
    /// graphs are returned as typed errors so callers never silently weaken
    /// license acceptance.
    pub fn expand_license_tokens<I, S>(&self, tokens: I) -> Result<Vec<String>, LicenseGroupError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut expanded = Vec::new();
        for token in tokens {
            expand_license_token(
                token.as_ref(),
                &self.license_groups,
                &mut Vec::new(),
                &mut expanded,
            )?;
        }
        Ok(expanded)
    }
}

fn expand_license_token(
    token: &str,
    groups: &BTreeMap<String, BTreeSet<String>>,
    traversed: &mut Vec<String>,
    expanded: &mut Vec<String>,
) -> Result<(), LicenseGroupError> {
    let (negated, name) = token
        .strip_prefix('-')
        .map_or((false, token), |name| (true, name));
    let Some(group) = name.strip_prefix('@') else {
        expanded.push(token.to_string());
        return Ok(());
    };
    if let Some(index) = traversed.iter().position(|seen| seen == group) {
        let mut path = traversed[index..].to_vec();
        path.push(group.to_string());
        return Err(LicenseGroupError::Cycle { path });
    }
    // _expandLicenseToken (LicenseManager.py:110-116): an undefined or empty
    // group stays the literal `@group` token, which names no license, so it
    // accepts or refuses nothing (the default ACCEPT_LICENSE's `-@EULA` on a
    // profile without @EULA). Portage also warns "Undefined license group"
    // once when other groups exist; that warning is not ported.
    let Some(members) = groups.get(group).filter(|members| !members.is_empty()) else {
        expanded.push(token.to_string());
        return Ok(());
    };
    traversed.push(group.to_string());
    let start = expanded.len();
    for member in members {
        if member.starts_with('-') {
            return Err(LicenseGroupError::NegativeMember {
                group: group.to_string(),
                member: member.clone(),
            });
        }
        expand_license_token(member, groups, traversed, expanded)?;
    }
    traversed.pop();
    if negated {
        for item in &mut expanded[start..] {
            item.insert(0, '-');
        }
    }
    Ok(())
}

/// The settings produced by stacking a profile chain.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StackedProfile {
    /// Variables from chained `make.defaults` (later profiles override; the
    /// incremental variables are space-accumulated).
    pub variables: BTreeMap<String, String>,
    /// The stacked system set from `packages` lines that begin with `*`
    /// (with the `*` stripped), supporting `-atom` removal.
    pub system_set: Vec<String>,
    /// Packages contributed by profiles when `profile-formats = profile-set`.
    pub profile_set: Vec<String>,
    /// Effective profile EAPI for each stacked profile directory.
    pub profile_eapis: Vec<String>,
    /// Active `soname.provided` rows after parent-profile stacking.
    pub soname_provided: Vec<String>,
    /// Active exact CPVs from `package.provided` after profile stacking.
    pub package_provided: Vec<String>,
    /// Stacked `package.use` entries: `cp/atom -> [flags]`.
    pub package_use: BTreeMap<String, Vec<String>>,
    /// Stacked `package.mask` atoms (with `-atom` unmasking).
    pub package_mask: Vec<String>,
    /// Stacked `package.unmask` atoms.
    pub package_unmask: Vec<String>,
    /// Parsed package-specific keyword acceptance entries.
    pub package_accept_keywords: Vec<PackageRule>,
    /// Parsed package-specific license acceptance entries.
    pub package_license: Vec<PackageRule>,
    /// Parsed package-specific properties acceptance entries.
    pub package_properties: Vec<PackageRule>,
    /// Parsed package-specific RESTRICT acceptance entries.
    pub package_accept_restrict: Vec<PackageRule>,
    /// License groups accumulated from profile and user config.
    pub license_groups: BTreeMap<String, BTreeSet<String>>,
    /// Stacked `use.force` flags.
    pub use_force: Vec<String>,
    /// Stacked `use.mask` flags.
    pub use_mask: Vec<String>,
    /// Stable-package-only forced USE flags.
    pub use_stable_force: Vec<String>,
    /// Stable-package-only masked USE flags.
    pub use_stable_mask: Vec<String>,
    /// Stable-package-only per-package forced USE flags.
    pub package_use_stable_force: Vec<PackageRule>,
    /// Stable-package-only per-package masked USE flags.
    pub package_use_stable_mask: Vec<PackageRule>,
    /// Ordered USE policy layers from profile parents through user config.
    pub use_policy: Vec<UsePolicyLayer>,
    /// Active-profile mask state before user config operations.
    pub profile_package_mask: Vec<String>,
    /// Raw user mask operations retained for repository-aware stacking.
    pub user_package_mask: Vec<String>,
    /// Active-profile unmask state before user config operations.
    pub profile_package_unmask: Vec<String>,
    /// Raw user unmask operations retained for repository-aware stacking.
    pub user_package_unmask: Vec<String>,
    /// The USE tokens of `/etc/portage/package.use`'s `*/*` entries, in file
    /// order. Portage's `UseManager.extract_global_USE_changes` pops the
    /// `*/*` key and appends its tokens to make.conf's USE, so they stack in
    /// the conf layer instead of applying per package.
    pub user_global_use: Vec<String>,
    /// The make.conf variables on their own (Portage's "conf" configdict),
    /// when the session loaded them apart from the merged variables.
    pub conf_layer: Option<BTreeMap<String, String>>,
}

/// Incremental make.conf/make.defaults variables that accumulate rather than
/// overwrite across the profile chain. Mirrors Portage's `INCREMENTALS`.
pub use crate::config::INCREMENTAL_VARIABLES as INCREMENTALS;

impl StackedProfile {
    /// Loads and stacks the standard settings files across the resolved chain.
    pub fn load(stack: &ProfileStack) -> Result<Self, ProfileError> {
        let mut make_defaults: Vec<Option<BTreeMap<String, String>>> = Vec::new();
        let mut packages_lists: Vec<Vec<String>> = Vec::new();
        let mut profile_set_lists: Vec<Vec<String>> = Vec::new();
        let mut profile_eapis = Vec::new();
        let mut soname_provided_dicts: Vec<BTreeMap<String, Vec<String>>> = Vec::new();
        let mut package_provided_lists: Vec<Vec<String>> = Vec::new();
        let mut package_use_dicts: Vec<BTreeMap<String, Vec<String>>> = Vec::new();
        let mut mask_lists: Vec<Vec<String>> = Vec::new();
        let mut unmask_lists: Vec<Vec<String>> = Vec::new();
        let mut package_accept_keywords = Vec::new();
        let mut package_license = Vec::new();
        let mut license_groups = BTreeMap::<String, BTreeSet<String>>::new();
        let mut use_force_lists: Vec<Vec<String>> = Vec::new();
        let mut use_mask_lists: Vec<Vec<String>> = Vec::new();
        let mut use_stable_force_lists: Vec<Vec<String>> = Vec::new();
        let mut use_stable_mask_lists: Vec<Vec<String>> = Vec::new();
        let mut package_use_stable_force = Vec::new();
        let mut package_use_stable_mask = Vec::new();
        let mut use_policy = Vec::new();

        for dir in &stack.profiles {
            let eapi = profile_effective_eapi(dir);
            profile_eapis.push(eapi.clone());
            if let Some(text) = read_optional(&dir.join("make.defaults"))? {
                // Seed expansion with the variables stacked so far so a later
                // profile's make.defaults can reference earlier assignments.
                let initial: HashMap<String, String> = make_defaults
                    .iter()
                    .flatten()
                    .flat_map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())))
                    .collect();
                let parsed = getconfig(&text, true, &initial)?;
                make_defaults.push(Some(parsed.into_iter().collect()));
            }
            if let Some(text) = read_optional(&dir.join("packages"))? {
                let lines = grabfile(&text);
                packages_lists.push(system_atoms(&lines));
                if profile_set_format_enabled(dir) {
                    profile_set_lists.push(profile_set_atoms(&lines));
                }
            }
            if let Some(text) = read_optional_recursive(&dir.join("soname.provided"))? {
                soname_provided_dicts.push(grabdict(&text, true, false));
            }
            let package_provided_path = dir.join("package.provided");
            if profile_allows_package_provided(&eapi)
                && let Some(text) = read_optional_recursive(&package_provided_path)?
            {
                package_provided_lists.push(parse_package_provided(&package_provided_path, &text)?);
            }
            if let Some(text) = read_optional_recursive(&dir.join("package.use"))? {
                package_use_dicts.push(grabdict(&text, true, false));
            }
            if let Some(text) = read_optional_recursive(&dir.join("package.mask"))? {
                mask_lists.push(parse_mask_operations(&dir.join("package.mask"), &text)?);
            }
            if let Some(text) = read_optional_recursive(&dir.join("package.unmask"))? {
                unmask_lists.push(parse_mask_operations(&dir.join("package.unmask"), &text)?);
            }
            for name in ["package.keywords", "package.accept_keywords"] {
                let path = dir.join(name);
                if let Some(text) = read_optional_recursive(&path)? {
                    package_accept_keywords.extend(parse_package_rules(&path, &text, true)?);
                }
            }
            let path = dir.join("package.license");
            if let Some(text) = read_optional_recursive(&path)? {
                package_license.extend(parse_package_rules(&path, &text, false)?);
            }
            if let Some(text) = read_optional_recursive(&dir.join("license_groups"))? {
                merge_license_groups(&mut license_groups, &text);
            }
            if let Some(text) = read_optional_recursive(&dir.join("use.force"))? {
                use_force_lists.push(grabfile(&text));
            }
            if let Some(text) = read_optional_recursive(&dir.join("use.mask"))? {
                use_mask_lists.push(grabfile(&text));
            }
            if let Some(text) = read_optional_recursive(&dir.join("use.stable.force"))? {
                use_stable_force_lists.push(grabfile(&text));
            }
            if let Some(text) = read_optional_recursive(&dir.join("use.stable.mask"))? {
                use_stable_mask_lists.push(grabfile(&text));
            }
            let path = dir.join("package.use.stable.force");
            if let Some(text) = read_optional_recursive(&path)? {
                package_use_stable_force.extend(parse_package_rules(&path, &text, false)?);
            }
            let path = dir.join("package.use.stable.mask");
            if let Some(text) = read_optional_recursive(&path)? {
                package_use_stable_mask.extend(parse_package_rules(&path, &text, false)?);
            }
            let layer = load_use_policy_layer(dir, true)?;
            if !layer.is_empty() {
                use_policy.push(layer);
            }
        }

        let mut use_expand = Vec::new();
        for key in ["USE_EXPAND", "USE_EXPAND_UNPREFIXED"] {
            let lists: Vec<Vec<String>> = make_defaults
                .iter()
                .flatten()
                .filter_map(|values| values.get(key))
                .map(|value| value.split_whitespace().map(str::to_string).collect())
                .collect();
            for name in stack_lists(&lists, true) {
                if !use_expand.contains(&name) {
                    use_expand.push(name);
                }
            }
        }
        let mut incrementals = INCREMENTALS.to_vec();
        incrementals.extend(use_expand.iter().map(String::as_str));
        let variables = stack_dicts(&make_defaults, false, &incrementals, true).unwrap_or_default();
        let soname_provided = stack_package_dict(&soname_provided_dicts)
            .into_iter()
            .filter_map(|(category, sonames)| {
                (!sonames.is_empty()).then(|| format!("{category} {}", sonames.join(" ")))
            })
            .collect();

        let package_mask = stack_lists(&mask_lists, true);
        let package_unmask = stack_lists(&unmask_lists, true);
        Ok(Self {
            variables,
            system_set: stack_lists(&packages_lists, true),
            profile_set: stack_lists(&profile_set_lists, true),
            profile_eapis,
            soname_provided,
            package_provided: stack_lists(&package_provided_lists, true),
            package_use: stack_package_dict(&package_use_dicts),
            package_mask: package_mask.clone(),
            package_unmask: package_unmask.clone(),
            package_accept_keywords,
            package_license,
            package_properties: Vec::new(),
            package_accept_restrict: Vec::new(),
            license_groups,
            use_force: stack_lists(&use_force_lists, true),
            use_mask: stack_lists(&use_mask_lists, true),
            use_stable_force: stack_lists(&use_stable_force_lists, true),
            use_stable_mask: stack_lists(&use_stable_mask_lists, true),
            package_use_stable_force,
            package_use_stable_mask,
            use_policy,
            profile_package_mask: package_mask,
            user_package_mask: Vec::new(),
            profile_package_unmask: package_unmask,
            user_package_unmask: Vec::new(),
            user_global_use: Vec::new(),
            conf_layer: None,
        })
    }

    /// Convenience: resolve `profile_dir`'s chain and load its settings.
    pub fn from_dir(profile_dir: impl AsRef<Path>) -> Result<Self, ProfileError> {
        Self::load(&ProfileStack::resolve(profile_dir)?)
    }

    /// Adds top-level `profiles/license_groups` files from configured repositories.
    pub fn with_repository_license_groups<I, P>(
        mut self,
        profile_roots: I,
    ) -> Result<Self, ProfileError>
    where
        I: IntoIterator<Item = P>,
        P: AsRef<Path>,
    {
        for root in profile_roots {
            if let Some(text) = read_optional(&root.as_ref().join("license_groups"))? {
                merge_license_groups(&mut self.license_groups, &text);
            }
        }
        Ok(self)
    }

    /// Returns final active rows ready for `ResolveParams::with_soname_provided`.
    pub fn soname_provided(&self) -> &[String] {
        &self.soname_provided
    }

    /// Returns the exact CPVs that satisfy package dependencies externally.
    pub fn package_provided(&self) -> &[String] {
        &self.package_provided
    }

    /// Applies `/etc/portage` package policy after the profile stack. User
    /// `package.mask` removals therefore cancel profile masks before new user
    /// masks are added, as in Portage's `MaskManager`.
    pub fn with_user_config(mut self, config_dir: impl AsRef<Path>) -> Result<Self, ProfileError> {
        let config_dir = config_dir.as_ref();
        if let Some(text) = read_optional_recursive(&config_dir.join("package.mask"))? {
            let operations = parse_mask_operations(&config_dir.join("package.mask"), &text)?;
            self.package_mask = stack_lists(&[self.package_mask, operations.clone()], true);
            self.user_package_mask.extend(operations);
        }
        if let Some(text) = read_optional_recursive(&config_dir.join("package.unmask"))? {
            let operations = parse_mask_operations(&config_dir.join("package.unmask"), &text)?;
            self.package_unmask = stack_lists(&[self.package_unmask, operations.clone()], true);
            self.user_package_unmask.extend(operations);
        }
        let package_use_path = config_dir.join("package.use");
        if let Some(text) = read_optional_recursive(&package_use_path)? {
            let (text, global_use) = expand_user_package_use(&text);
            self.user_global_use.extend(global_use);
            let values = grabdict(&text, true, false);
            self.package_use = stack_package_dict(&[self.package_use, values]);
            self.use_policy.push(UsePolicyLayer {
                package_use: parse_package_rules(&package_use_path, &text, false)?,
                user_config: true,
                ..UsePolicyLayer::default()
            });
        }
        for (name, allow_empty) in [
            ("package.accept_keywords", true),
            ("package.license", false),
            ("package.properties", false),
            ("package.accept_restrict", false),
        ] {
            let path = config_dir.join(name);
            let Some(text) = read_optional_recursive(&path)? else {
                continue;
            };
            let rules = parse_package_rules(&path, &text, allow_empty)?;
            match name {
                "package.accept_keywords" => self.package_accept_keywords.extend(rules),
                "package.license" => self.package_license.extend(rules),
                "package.properties" => self.package_properties.extend(rules),
                "package.accept_restrict" => self.package_accept_restrict.extend(rules),
                _ => unreachable!(),
            }
        }
        if let Some(text) = read_optional_recursive(&config_dir.join("license_groups"))? {
            merge_license_groups(&mut self.license_groups, &text);
        }
        Ok(self)
    }

    /// Resolves an incremental variable (e.g. `USE`, `FEATURES`) into its final
    /// token set. The stacked variable string still contains literal `-token`
    /// removals and `-*` clears; this applies them in order via
    /// [`crate::util::stack_lists`], matching how Portage resolves incrementals.
    pub fn incremental_tokens(&self, name: &str) -> Vec<String> {
        let Some(value) = self.variables.get(name) else {
            return Vec::new();
        };
        let tokens: Vec<String> = value.split_whitespace().map(str::to_string).collect();
        stack_lists(&[tokens], true)
    }

    /// Expands configured `USE_EXPAND` values to their lowercase USE names.
    pub fn use_expand_flags(&self) -> Vec<String> {
        let mut flags = Vec::new();
        for (kind, unprefixed) in [("USE_EXPAND", false), ("USE_EXPAND_UNPREFIXED", true)] {
            for name in self.incremental_tokens(kind) {
                for value in self.incremental_tokens(&name) {
                    let flag = use_expand_flag(&name, &value, unprefixed);
                    if !flags.contains(&flag) {
                        flags.push(flag);
                    }
                }
            }
        }
        flags
    }

    /// Resolves prefixed, unprefixed, implicit, and hidden USE_EXPAND domains.
    pub fn use_expand_config(&self) -> UseExpandConfig {
        use_expand_config(|name| self.incremental_tokens(name))
    }

    /// Returns the typed policy snapshot consumed by [`crate::depgraph`].
    pub fn policy(&self) -> ProfilePolicy {
        ProfilePolicy {
            package_mask: self.package_mask.clone(),
            package_unmask: self.package_unmask.clone(),
            package_accept_keywords: self.package_accept_keywords.clone(),
            package_license: self.package_license.clone(),
            package_properties: self.package_properties.clone(),
            package_accept_restrict: self.package_accept_restrict.clone(),
            license_groups: self.license_groups.clone(),
            use_force: self.use_force.clone(),
            use_mask: self.use_mask.clone(),
            use_stable_force: self.use_stable_force.clone(),
            use_stable_mask: self.use_stable_mask.clone(),
            package_use_stable_force: self.package_use_stable_force.clone(),
            package_use_stable_mask: self.package_use_stable_mask.clone(),
            use_expand: self.use_expand_config(),
            use_policy: self.use_policy.clone(),
            profile_package_mask: self.profile_package_mask.clone(),
            user_package_mask: self.user_package_mask.clone(),
            profile_package_unmask: self.profile_package_unmask.clone(),
            user_package_unmask: self.user_package_unmask.clone(),
        }
    }
}

/// Port of the flag loop in `UseManager._parse_user_files_to_extatomdict`
/// for `/etc/portage/package.use`: a token ending in `:` (`VIDEO_CARDS:`)
/// names a USE_EXPAND variable whose lowercased prefix (`video_cards_`) goes
/// in front of the following tokens until the end of the line
/// (grabdict_package's `newlines=1` marker resets it), a `-` staying in
/// front: `*/* VIDEO_CARDS: -* radeon` gives `-video_cards_* video_cards_radeon`.
/// The `*/*` entries are split off as the global tokens
/// (`extract_global_USE_changes`); every other line comes back with its
/// flags expanded, for the per-package rules.
fn expand_user_package_use(text: &str) -> (String, Vec<String>) {
    let mut lines = String::new();
    let mut global = Vec::new();
    for raw in text.lines() {
        if raw.trim_start().starts_with('#') {
            continue;
        }
        let tokens = crate::util::strip_comment_tokens(raw);
        let Some((atom, flags)) = tokens.split_first() else {
            continue;
        };
        let mut prefix = String::new();
        let mut expanded = Vec::new();
        for flag in flags {
            if let Some(name) = flag.strip_suffix(':') {
                prefix = format!("{}_", name.to_ascii_lowercase());
            } else if let Some(flag) = flag.strip_prefix('-') {
                expanded.push(format!("-{prefix}{flag}"));
            } else {
                expanded.push(format!("{prefix}{flag}"));
            }
        }
        if atom == "*/*" {
            global.extend(expanded);
        } else if !expanded.is_empty() {
            lines.push_str(atom);
            for flag in &expanded {
                lines.push(' ');
                lines.push_str(flag);
            }
            lines.push('\n');
        }
    }
    (lines, global)
}

/// [`StackedProfile::use_expand_config`] over any resolution of the
/// incremental variables (`tokens`), such as one that also stacks make.conf.
pub fn use_expand_config(tokens: impl Fn(&str) -> Vec<String>) -> UseExpandConfig {
    let prefixed: BTreeSet<String> = tokens("USE_EXPAND").into_iter().collect();
    let unprefixed: BTreeSet<String> = tokens("USE_EXPAND_UNPREFIXED").into_iter().collect();
    let implicit_vars: BTreeSet<String> = tokens("USE_EXPAND_IMPLICIT").into_iter().collect();
    let hidden_vars: BTreeSet<String> = tokens("USE_EXPAND_HIDDEN").into_iter().collect();
    let mut config = UseExpandConfig {
        implicit: tokens("IUSE_IMPLICIT").into_iter().collect(),
        ..UseExpandConfig::default()
    };

    for name in prefixed.iter().chain(&unprefixed) {
        let is_unprefixed = unprefixed.contains(name);
        let active = tokens(name);
        for value in &active {
            let flag = use_expand_flag(name, value, is_unprefixed);
            config.enabled.insert(flag.clone());
            if hidden_vars.contains(name) {
                config.hidden.insert(flag);
            }
        }
        if implicit_vars.contains(name) {
            for value in tokens(&format!("USE_EXPAND_VALUES_{name}")) {
                config
                    .implicit
                    .insert(use_expand_flag(name, &value, is_unprefixed));
            }
        }
    }
    config
}
fn use_expand_flag(name: &str, value: &str, unprefixed: bool) -> String {
    if unprefixed {
        value.to_string()
    } else {
        format!("{}_{value}", name.to_ascii_lowercase())
    }
}

fn load_use_policy_layer(base: &Path, recursive: bool) -> Result<UsePolicyLayer, ProfileError> {
    let read = |name: &str| {
        let path = base.join(name);
        if recursive {
            read_optional_recursive(&path)
        } else {
            read_optional(&path)
        }
    };
    let values = |name: &str| -> Result<Vec<String>, ProfileError> {
        Ok(read(name)?.map_or_else(Vec::new, |text| grabfile(&text)))
    };
    let rules = |name: &str| -> Result<Vec<PackageRule>, ProfileError> {
        let path = base.join(name);
        Ok(match read(name)? {
            Some(text) => parse_package_rules(&path, &text, false)?,
            None => Vec::new(),
        })
    };
    Ok(UsePolicyLayer {
        use_stable: values("use.stable")?,
        package_use: rules("package.use")?,
        package_use_stable: rules("package.use.stable")?,
        use_force: values("use.force")?,
        use_stable_force: values("use.stable.force")?,
        package_use_force: rules("package.use.force")?,
        package_use_stable_force: rules("package.use.stable.force")?,
        use_mask: values("use.mask")?,
        use_stable_mask: values("use.stable.mask")?,
        package_use_mask: rules("package.use.mask")?,
        package_use_stable_mask: rules("package.use.stable.mask")?,
        user_config: false,
    })
}

fn parse_package_provided(path: &Path, text: &str) -> Result<Vec<String>, ProfileError> {
    let operations = grabfile(text);
    for operation in &operations {
        if operation == "-*" {
            continue;
        }
        let cpv = operation.strip_prefix('-').unwrap_or(operation);
        let atom = Atom::parse_with_options(
            &format!("={cpv}"),
            AtomParseOptions {
                allow_wildcard: false,
                allow_repo: false,
            },
        )
        .map_err(|error| ProfileError::InvalidPackageAtom {
            path: path.to_path_buf(),
            atom: operation.clone(),
            reason: error.to_string(),
        })?;
        if atom.category == "null"
            || atom.slot.is_some()
            || atom.use_deps.is_some()
            || !matches!(atom.operator, Some(crate::atom::Operator::Equal))
        {
            return Err(ProfileError::InvalidPackageAtom {
                path: path.to_path_buf(),
                atom: operation.clone(),
                reason: "expected an unqualified category/package-version".to_string(),
            });
        }
    }
    Ok(operations)
}

fn parse_mask_operations(path: &Path, text: &str) -> Result<Vec<String>, ProfileError> {
    let operations = grabfile(text);
    for operation in &operations {
        if operation == "-*" {
            continue;
        }
        let atom = operation.strip_prefix('-').unwrap_or(operation);
        Atom::parse_with_options(atom, PACKAGE_ATOM_OPTIONS).map_err(|error| {
            ProfileError::InvalidPackageAtom {
                path: path.to_path_buf(),
                atom: operation.clone(),
                reason: error.to_string(),
            }
        })?;
    }
    Ok(operations)
}

fn parse_package_rules(
    path: &Path,
    text: &str,
    allow_empty: bool,
) -> Result<Vec<PackageRule>, ProfileError> {
    grabdict(text, true, allow_empty)
        .into_iter()
        .map(|(raw, values)| {
            Atom::parse_with_options(&raw, PACKAGE_ATOM_OPTIONS)
                .map(|atom| PackageRule { atom, values })
                .map_err(|error| ProfileError::InvalidPackageAtom {
                    path: path.to_path_buf(),
                    atom: raw,
                    reason: error.to_string(),
                })
        })
        .collect()
}

fn merge_license_groups(groups: &mut BTreeMap<String, BTreeSet<String>>, text: &str) {
    for (name, values) in grabdict(text, true, false) {
        groups.entry(name).or_default().extend(values);
    }
}

/// Extracts the system-set atoms from `packages` lines: entries that begin
/// with `*` contribute the atom (minus the `*`); `-*atom` removal is preserved.
fn system_atoms(lines: &[String]) -> Vec<String> {
    let mut atoms = Vec::new();
    for line in lines {
        if let Some(rest) = line.strip_prefix('*') {
            atoms.push(rest.to_string());
        } else if let Some(rest) = line.strip_prefix("-*") {
            atoms.push(format!("-{rest}"));
        }
    }
    atoms
}

fn profile_set_atoms(lines: &[String]) -> Vec<String> {
    lines
        .iter()
        .map(|line| {
            if let Some(atom) = line.strip_prefix("-*") {
                format!("-{atom}")
            } else {
                line.strip_prefix('*').unwrap_or(line).to_string()
            }
        })
        .collect()
}

fn profile_set_format_enabled(profile: &Path) -> bool {
    repository_profiles_root(profile)
        .and_then(|profiles| profiles.parent())
        .and_then(|repository| {
            read_optional(&repository.join("metadata/layout.conf"))
                .ok()
                .flatten()
        })
        .and_then(|contents| layout_value(&contents, "profile-formats"))
        .is_some_and(|formats| {
            formats
                .split_whitespace()
                .any(|format| format == "profile-set")
        })
}

fn profile_effective_eapi(profile: &Path) -> String {
    let profiles_root = repository_profiles_root(profile);
    let mut current = Some(profile);
    while let Some(directory) = current {
        if let Ok(Some(contents)) = read_optional(&directory.join("eapi")) {
            let eapi = contents.lines().next().unwrap_or_default().trim();
            if !eapi.is_empty() {
                return eapi.to_string();
            }
        }
        if Some(directory) == profiles_root {
            break;
        }
        current = directory.parent();
    }
    profiles_root
        .and_then(Path::parent)
        .and_then(|repository| {
            read_optional(&repository.join("metadata/layout.conf"))
                .ok()
                .flatten()
        })
        .and_then(|contents| layout_value(&contents, "profile_eapi_when_unspecified"))
        .map_or_else(|| "0".to_string(), |eapi| eapi.trim().to_string())
}

fn profile_allows_package_provided(eapi: &str) -> bool {
    eapi.split(|character: char| !character.is_ascii_digit())
        .next()
        .and_then(|value| value.parse::<u8>().ok())
        .is_none_or(|value| value <= 6)
}

fn repository_profiles_root(profile: &Path) -> Option<&Path> {
    profile
        .ancestors()
        .find(|ancestor| ancestor.file_name().is_some_and(|name| name == "profiles"))
}

fn layout_value(contents: &str, key: &str) -> Option<String> {
    contents.lines().find_map(|line| {
        let line = line.split('#').next().unwrap_or_default().trim();
        let (name, value) = line.split_once('=')?;
        (name.trim() == key).then(|| value.trim().to_string())
    })
}

/// Stacks per-package value lists (`package.use`-style) across profiles,
/// applying `-flag` removals within each package's accumulated list.
fn stack_package_dict(dicts: &[BTreeMap<String, Vec<String>>]) -> BTreeMap<String, Vec<String>> {
    let mut by_key: BTreeMap<String, Vec<Vec<String>>> = BTreeMap::new();
    for dict in dicts {
        for (key, values) in dict {
            by_key.entry(key.clone()).or_default().push(values.clone());
        }
    }
    by_key
        .into_iter()
        .map(|(key, lists)| (key, stack_lists(&lists, true)))
        .collect()
}
