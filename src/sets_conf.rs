//! The package set names `SetConfig.getSets()` yields (lib/portage/_sets/
//! __init__.py): `load_default_config` reads the sets.conf files, `_parse`
//! builds each section with its class's `singleBuilder` or `multiBuilder`,
//! and a section whose class cannot be loaded or whose builder raises
//! SetConfigError yields no set. Only the names are modelled here; the
//! sets' atoms come from `crate::sets`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::config::IniConfig;

/// What `SetConfig` reads besides the files: the settings its parser gets as
/// defaults, the repositories (`trees["porttree"].dbapi.repositories` and
/// `treemap`), `settings.categories` and the installed packages.
pub(crate) struct SetConfigInputs<'a> {
    pub(crate) config_root: &'a Path,
    pub(crate) eprefix: &'a str,
    pub(crate) eroot: &'a Path,
    pub(crate) repositories: Vec<(String, PathBuf)>,
    pub(crate) installed: &'a crate::dbapi::PackageDb,
}

/// const.py VCS_DIRS.
const VCS_DIRS: &[&str] = &["CVS", "RCS", "SCCS", ".bzr", ".git", ".hg", ".svn"];

/// The keys of the `trees[root]` dict emerge builds: create_trees' vartree,
/// porttree and bintree, and the root_config load_emerge_config adds.
const TREES: &[&str] = &["vartree", "porttree", "bintree", "root_config"];

/// How a set class builds sets: which of `singleBuilder` and
/// `multiBuilder` it has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SetClass {
    StaticFileSet,
    ConfigFileSet,
    CategorySet,
    OwnerSet,
    VariableSet,
    UnavailableSet,
    AgeSet,
    DateSet,
    LibraryFileConsumerSet,
    CommandOutputSet,
    /// A class whose singleBuilder never raises.
    Single,
    /// A class without builders (PackageSet, EditablePackageSet, ...).
    NoBuilder,
}

/// `load_mod(classname)`, then `load_mod("portage._sets." + classname)`:
/// the classes of the portage._sets modules.
fn load_class(classname: &str) -> Option<SetClass> {
    let name = classname
        .strip_prefix("portage._sets.")
        .unwrap_or(classname);
    Some(match name {
        "files.StaticFileSet" => SetClass::StaticFileSet,
        "files.ConfigFileSet" => SetClass::ConfigFileSet,
        "dbapi.CategorySet" => SetClass::CategorySet,
        "dbapi.OwnerSet" => SetClass::OwnerSet,
        "dbapi.VariableSet" => SetClass::VariableSet,
        "dbapi.UnavailableSet" => SetClass::UnavailableSet,
        "dbapi.AgeSet" => SetClass::AgeSet,
        "dbapi.DateSet" => SetClass::DateSet,
        "libs.LibraryFileConsumerSet" => SetClass::LibraryFileConsumerSet,
        "shell.CommandOutputSet" => SetClass::CommandOutputSet,
        "base.DummyPackageSet"
        | "dbapi.EverythingSet"
        | "dbapi.SubslotChangedSet"
        | "dbapi.DowngradeSet"
        | "dbapi.RebuiltBinaries"
        | "dbapi.ChangedDepsSet"
        | "files.WorldSelectedSet"
        | "files.WorldSelectedPackagesSet"
        | "files.WorldSelectedSetsSet"
        | "libs.PreservedLibraryConsumerSet"
        | "profiles.PackagesSystemSet"
        | "ProfilePackageSet.ProfilePackageSet"
        | "security.SecuritySet"
        | "security.NewGlsaSet"
        | "security.AffectedSet"
        | "security.NewAffectedSet" => SetClass::Single,
        "base.PackageSet"
        | "base.EditablePackageSet"
        | "base.InternalPackageSet"
        | "base.WildcardPackageSet"
        | "dbapi.LibraryConsumerSet"
        | "libs.LibraryConsumerSet" => SetClass::NoBuilder,
        _ => return None,
    })
}

/// `get_boolean(options, name, default)`; `None` for an invalid value
/// (SetConfigError).
fn get_boolean(options: &BTreeMap<String, String>, name: &str, default: bool) -> Option<bool> {
    let Some(value) = options.get(name) else {
        return Some(default);
    };
    match value.to_ascii_lowercase().as_str() {
        "1" | "yes" | "on" | "true" => Some(true),
        "0" | "no" | "off" | "false" => Some(false),
        _ => None,
    }
}

/// `load_default_config`'s `_getfiles`: the global sets directory, each
/// repository's sets.conf and the user's sets.conf, each a file or a
/// directory walked in sorted order without VCS, dot and backup entries.
fn set_config_files(inputs: &SetConfigInputs<'_>) -> Vec<PathBuf> {
    let mut paths = vec![inputs.config_root.join("usr/share/portage/config/sets")];
    paths.extend(
        inputs
            .repositories
            .iter()
            .map(|(_, location)| location.join("sets.conf")),
    );
    paths.push(inputs.config_root.join("etc/portage/sets.conf"));
    let mut files = Vec::new();
    for path in paths {
        if path.is_dir() {
            walk(
                &path,
                &mut files,
                &|name| !VCS_DIRS.contains(&name) && !name.starts_with('.') && !name.ends_with('~'),
                &|name| !name.starts_with('.') && !name.ends_with('~'),
            );
        } else if path.is_file() {
            files.push(path);
        }
    }
    files
}

/// `os.walk` top-down with sorted entries, keeping the directories and files
/// the predicates accept.
fn walk(
    directory: &Path,
    files: &mut Vec<PathBuf>,
    keep_dir: &dyn Fn(&str) -> bool,
    keep_file: &dyn Fn(&str) -> bool,
) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    let mut entries: Vec<(String, PathBuf, bool)> = entries
        .flatten()
        .map(|entry| {
            let path = entry.path();
            let is_dir = path.is_dir();
            (
                entry.file_name().to_string_lossy().into_owned(),
                path,
                is_dir,
            )
        })
        .collect();
    entries.sort();
    for (name, path, is_dir) in &entries {
        if !is_dir && keep_file(name) {
            files.push(path.clone());
        }
    }
    for (name, path, is_dir) in &entries {
        if *is_dir && keep_dir(name) {
            walk(path, files, keep_dir, keep_file);
        }
    }
}

/// `settings.categories` (config.py:948-960): the profiles/categories of the
/// repositories and the user's categories file, stacked incrementally and
/// filtered by dbapi._category_re.
fn categories(inputs: &SetConfigInputs<'_>) -> BTreeSet<String> {
    let mut stacked: Vec<String> = Vec::new();
    let files = inputs
        .repositories
        .iter()
        .map(|(_, location)| location.join("profiles/categories"))
        .chain(std::iter::once(
            inputs.config_root.join("etc/portage/categories"),
        ));
    for file in files {
        let text = std::fs::read_to_string(file).unwrap_or_default();
        for token in text
            .lines()
            .map(|line| line.split('#').next().unwrap_or_default().trim())
            .filter(|line| !line.is_empty())
        {
            if token == "-*" {
                stacked.clear();
            } else if let Some(removed) = token.strip_prefix('-') {
                stacked.retain(|category| category != removed);
            } else if !stacked.iter().any(|category| category == token) {
                stacked.push(token.to_string());
            }
        }
    }
    stacked
        .into_iter()
        .filter(|category| {
            let mut chars = category.chars();
            chars
                .next()
                .is_some_and(|first| first.is_ascii_alphanumeric() || first == '_')
                && chars.all(|c| c.is_ascii_alphanumeric() || "_-.+".contains(c))
        })
        .collect()
}

/// The names `SetConfig.getSets()` returns.
pub(crate) fn set_names(inputs: &SetConfigInputs<'_>) -> BTreeSet<String> {
    let mut ini = IniConfig::default();
    for file in set_config_files(inputs) {
        // read_configs: open(..., errors="replace"); a file that cannot be
        // opened is skipped.
        let Ok(bytes) = std::fs::read(&file) else {
            continue;
        };
        // ConfigParser raises on a malformed file; emerge stops there, which
        // the session reports through its own config loading.
        if ini
            .parse_file(&file, &String::from_utf8_lossy(&bytes))
            .is_err()
        {
            return BTreeSet::new();
        }
    }
    let with_slash = |path: &Path| format!("{}/", path.to_string_lossy().trim_end_matches('/'));
    let builtins = BTreeMap::from([
        ("eprefix".to_string(), inputs.eprefix.to_string()),
        ("eroot".to_string(), with_slash(inputs.eroot)),
        (
            "portage_configroot".to_string(),
            with_slash(inputs.config_root),
        ),
        ("root".to_string(), "/".to_string()),
    ]);
    let categories = categories(inputs);
    let mut names = BTreeSet::new();
    for (section, values) in ini.sections() {
        let mut scope = ini.defaults().clone();
        scope.extend(values.clone());
        let Ok(options) = crate::config::materialize_ini_values(&scope, &scope, &builtins) else {
            continue;
        };
        names.extend(section_sets(section, &options, inputs, &categories));
    }
    names
}

/// The sets one section builds (`SetConfig._parse`).
fn section_sets(
    section: &str,
    options: &BTreeMap<String, String>,
    inputs: &SetConfigInputs<'_>,
    categories: &BTreeSet<String>,
) -> Vec<String> {
    // "find classname for current section, default to file based sets"
    let mut classname = options
        .get("class")
        .cloned()
        .unwrap_or_else(|| "portage._sets.files.StaticFileSet".to_string());
    if classname.starts_with("portage.sets.") {
        classname = classname.replacen("sets", "_sets", 1);
    }
    let Some(class) = load_class(&classname) else {
        return Vec::new();
    };
    let Some(multiset) = get_boolean(options, "multiset", false) else {
        return Vec::new();
    };
    if multiset {
        return multi_builder(class, options, inputs, categories).unwrap_or_default();
    }
    let name = options
        .get("name")
        .cloned()
        .unwrap_or_else(|| section.to_string());
    if single_builder(class, options, inputs, categories) {
        vec![name]
    } else {
        Vec::new()
    }
}

/// Whether the class's `singleBuilder` builds a set (no SetConfigError).
fn single_builder(
    class: SetClass,
    options: &BTreeMap<String, String>,
    inputs: &SetConfigInputs<'_>,
    categories: &BTreeSet<String>,
) -> bool {
    let has = |name: &str| options.contains_key(name);
    let tree = |name: &str, default: &str| {
        TREES.contains(&options.get(name).map_or(default, String::as_str))
    };
    match class {
        // files.py:111-129: a ${repository:name} path needs that repository.
        SetClass::StaticFileSet => {
            has("filename")
                && get_boolean(options, "greedy", false).is_some()
                && repository_path(&options["filename"], inputs).is_some()
        }
        SetClass::ConfigFileSet => has("filename"),
        // dbapi.py:395-409
        SetClass::CategorySet => {
            options
                .get("category")
                .is_some_and(|category| categories.contains(category))
                && tree("repository", "porttree")
                && get_boolean(options, "only_visible", true).is_some()
        }
        SetClass::OwnerSet => has("files"),
        // dbapi.py:221-246
        SetClass::VariableSet => {
            let Some(variable) = options.get("variable") else {
                return false;
            };
            let field = |name: &str| options.get(name).map_or("", String::as_str);
            !(field("includes").is_empty() && field("excludes").is_empty())
                && (field("excludes_output").is_empty() || variable.contains("DEPEND"))
                && tree("metadata-source", "vartree")
        }
        SetClass::UnavailableSet => tree("metadata-source", "porttree"),
        // dbapi.py:467-478
        SetClass::AgeSet => {
            matches!(
                options
                    .get("mode")
                    .map_or("older", String::as_str)
                    .to_ascii_lowercase()
                    .as_str(),
                "newer" | "older"
            ) && python_int(options.get("age").map_or("7", String::as_str)).is_some()
        }
        SetClass::DateSet => date_set_builds(options, inputs),
        SetClass::LibraryFileConsumerSet => {
            options
                .get("files")
                .and_then(|files| shell_words::split(files).ok())
                .is_some_and(|files| !files.is_empty())
                && get_boolean(options, "debug", false).is_some()
        }
        SetClass::CommandOutputSet => has("command"),
        SetClass::Single => true,
        SetClass::NoBuilder => false,
    }
}

/// DateSet.singleBuilder (dbapi.py:505-573).
fn date_set_builds(options: &BTreeMap<String, String>, inputs: &SetConfigInputs<'_>) -> bool {
    let mode = options.get("mode").map_or("older", String::as_str);
    if !matches!(mode.to_ascii_lowercase().as_str(), "newer" | "older") {
        return false;
    }
    let formats: Vec<&str> = ["package", "filestamp", "seconds", "date"]
        .into_iter()
        .filter(|name| options.contains_key(*name))
        .collect();
    let [format] = formats.as_slice() else {
        return false;
    };
    let value = &options[*format];
    match *format {
        "package" => crate::atom::Atom::parse(value).ok().is_some_and(|atom| {
            inputs
                .installed
                .match_atom(&atom)
                .first()
                .and_then(|cpv| inputs.installed.metadata(cpv))
                .and_then(|metadata| metadata.raw("BUILD_TIME"))
                .is_some_and(|time| python_int(time).is_some())
        }),
        "filestamp" => std::fs::metadata(value).is_ok(),
        "seconds" => python_int(value).is_some(),
        // time.strptime against dateformat (default "%x %X") is not ported;
        // a "date" section is taken to build.
        _ => true,
    }
}

/// Python's `int(text)` for a decimal string.
fn python_int(text: &str) -> Option<i64> {
    text.trim().replace('_', "").parse().ok()
}

/// StaticFileSet's `${repository:<name>}` prefix substituted from the
/// repositories' locations; `None` when the repository is unknown.
fn repository_path(path: &str, inputs: &SetConfigInputs<'_>) -> Option<String> {
    // _repopath_match = re.compile(r".*\$\{repository:(?P<reponame>.+)\}.*")
    let Some(start) = path.find("${repository:") else {
        return Some(path.to_string());
    };
    let rest = &path[start + "${repository:".len()..];
    let end = rest.rfind('}')?;
    let name = &rest[..end];
    let location = inputs
        .repositories
        .iter()
        .find(|(repository, _)| repository == name)?
        .1
        .to_string_lossy()
        .into_owned();
    Some(format!("{}{location}{}", &path[..start], &rest[end + 1..]))
}

/// The class's `multiBuilder`; `None` when it has none or raises.
fn multi_builder(
    class: SetClass,
    options: &BTreeMap<String, String>,
    inputs: &SetConfigInputs<'_>,
    categories: &BTreeSet<String>,
) -> Option<Vec<String>> {
    match class {
        // files.py:132-198
        SetClass::StaticFileSet => {
            let default = inputs.config_root.join("etc/portage/sets");
            let directory = options
                .get("directory")
                .cloned()
                .unwrap_or_else(|| default.to_string_lossy().into_owned());
            let pattern = options
                .get("name_pattern")
                .map_or("${name}", String::as_str);
            if !pattern.contains("$name") && !pattern.contains("${name}") {
                return None;
            }
            get_boolean(options, "greedy", false)?;
            let directory = PathBuf::from(repository_path(&directory, inputs)?);
            let mut files = Vec::new();
            if directory.is_dir() {
                walk(
                    &directory,
                    &mut files,
                    &|name| {
                        !VCS_DIRS.contains(&name) && !name.starts_with('.') && !name.ends_with('~')
                    },
                    &|name| {
                        !name.starts_with('.')
                            && !name.ends_with('~')
                            && !name.ends_with(".metadata")
                    },
                );
            }
            Some(
                files
                    .iter()
                    .filter_map(|file| file.strip_prefix(&directory).ok())
                    .map(|relative| {
                        let relative = relative.to_string_lossy();
                        pattern
                            .replace("$name", &relative)
                            .replace("${name}", &relative)
                    })
                    .collect(),
            )
        }
        // files.py:219-231
        SetClass::ConfigFileSet => {
            let pattern = options
                .get("name_pattern")
                .map_or("sets/package_$suffix", String::as_str);
            if !pattern.contains("$suffix") && !pattern.contains("${suffix}") {
                return None;
            }
            Some(
                ["keywords", "use", "mask", "unmask"]
                    .into_iter()
                    .map(|suffix| {
                        pattern
                            .replace("$suffix", suffix)
                            .replace("${suffix}", suffix)
                    })
                    .collect(),
            )
        }
        // dbapi.py:412-440
        SetClass::CategorySet => {
            let chosen: Vec<String> = match options.get("categories") {
                Some(listed) => {
                    let listed: Vec<String> =
                        listed.split_whitespace().map(str::to_string).collect();
                    if listed.iter().any(|category| !categories.contains(category)) {
                        return None;
                    }
                    listed
                }
                None => categories.iter().cloned().collect(),
            };
            if !TREES.contains(&options.get("repository").map_or("porttree", String::as_str)) {
                return None;
            }
            get_boolean(options, "only_visible", true)?;
            let pattern = options
                .get("name_pattern")
                .map_or("$category/*", String::as_str);
            if !pattern.contains("$category") && !pattern.contains("${category}") {
                return None;
            }
            Some(
                chosen
                    .iter()
                    .map(|category| {
                        pattern
                            .replace("$category", category)
                            .replace("${category}", category)
                    })
                    .collect(),
            )
        }
        // "Section '%(section)s' is configured as multiset, but '%(class)s'
        // doesn't support that configuration"
        _ => None,
    }
}
