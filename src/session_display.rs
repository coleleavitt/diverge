//! The merge list display: a port of `_emerge/resolver/output.py`
//! (`Display`, `PackageCounters` and their helpers) and of
//! `_emerge/UseFlagDisplay.py`'s USE string.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use crate::dbapi::PackageDb;
use crate::depgraph::ResolveParams;
use crate::session::*;

/// `resolver/output.py` `PackageCounters`, printed after the merge list at
/// verbosity 3.
#[derive(Debug, Default)]
pub(crate) struct PackageCounters {
    pub(crate) upgrades: usize,
    pub(crate) downgrades: usize,
    pub(crate) new: usize,
    pub(crate) newslot: usize,
    pub(crate) reinst: usize,
    pub(crate) uninst: usize,
    pub(crate) interactive: usize,
    pub(crate) blocks: usize,
    pub(crate) blocks_satisfied: usize,
    pub(crate) restrict_fetch: usize,
    pub(crate) restrict_fetch_satisfied: usize,
    pub(crate) totalsize: u64,
}

impl std::fmt::Display for PackageCounters {
    /// `PackageCounters.__str__`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let counted = |count: usize, word: &str| {
            if count > 1 {
                format!("{count} {word}s")
            } else {
                format!("{count} {word}")
            }
        };
        let total = self.upgrades + self.downgrades + self.newslot + self.new + self.reinst;
        let mut out = format!("Total: {total} package");
        if total != 1 {
            out.push('s');
        }
        if total != 0 {
            out.push_str(" (");
        }
        let mut details = Vec::new();
        if self.upgrades > 0 {
            details.push(counted(self.upgrades, "upgrade"));
        }
        if self.downgrades > 0 {
            details.push(counted(self.downgrades, "downgrade"));
        }
        if self.new > 0 {
            details.push(format!("{} new", self.new));
        }
        if self.newslot > 0 {
            details.push(counted(self.newslot, "in new slot"));
        }
        if self.reinst > 0 {
            details.push(counted(self.reinst, "reinstall"));
        }
        if self.uninst > 0 {
            details.push(counted(self.uninst, "uninstall"));
        }
        if self.interactive > 0 {
            details.push(format!("{} interactive", self.interactive));
        }
        out.push_str(&details.join(", "));
        if total != 0 {
            out.push(')');
        }
        out.push_str(&format!(
            ", Size of downloads: {}",
            crate::search::localized_size(self.totalsize)
        ));
        if self.restrict_fetch > 0 {
            out.push_str(&format!(
                "\nFetch Restriction: {}",
                counted(self.restrict_fetch, "package")
            ));
            if self.restrict_fetch_satisfied < self.restrict_fetch {
                out.push_str(&format!(
                    " ({} unsatisfied)",
                    self.restrict_fetch - self.restrict_fetch_satisfied
                ));
            }
        }
        if self.blocks > 0 {
            out.push_str(&format!("\nConflict: {}", counted(self.blocks, "block")));
            if self.blocks_satisfied < self.blocks {
                out.push_str(&format!(
                    " ({} unsatisfied)",
                    self.blocks - self.blocks_satisfied
                ));
            } else {
                out.push_str(" (all satisfied)");
            }
        }
        f.write_str(&out)
    }
}

/// A package's (SLOT, sub-slot) as `Package` reads them: SLOT defaults to
/// 0 and the sub-slot to the SLOT.
pub(crate) fn display_slot(metadata: Option<&crate::dbapi::PackageMetadata>) -> (String, String) {
    let raw = metadata
        .and_then(|metadata| metadata.slot.as_deref())
        .unwrap_or("0");
    let (slot, embedded_sub) = match raw.split_once('/') {
        Some((slot, sub)) => (slot.to_string(), Some(sub.to_string())),
        None => (raw.to_string(), None),
    };
    let sub_slot = metadata
        .and_then(|metadata| metadata.sub_slot.clone())
        .or(embedded_sub)
        .unwrap_or_else(|| slot.clone());
    (slot, sub_slot)
}

/// `resolver/output.py` `Display`: renders merge-list entries one by one
/// and keeps its `PackageCounters` and fetch list (`self.myfetchlist`).
pub(crate) struct MergeListDisplay {
    /// `_DisplayConfig.verbosity`: 1 with --quiet, 3 with --verbose, else 2.
    pub(crate) verbosity: u8,
    pub(crate) counters: PackageCounters,
    pub(crate) myfetchlist: HashSet<String>,
}

impl MergeListDisplay {
    pub(crate) fn new(options: &crate::cli::EmergeOptions) -> Self {
        let verbosity = if options.quiet.is_yes() {
            1
        } else if options.verbose {
            3
        } else {
            2
        };
        Self {
            verbosity,
            counters: PackageCounters::default(),
            myfetchlist: HashSet::new(),
        }
    }

    /// `empty_space_in_brackets`: the mask column, dropped under --quiet.
    pub(crate) fn mask_space(options: &crate::cli::EmergeOptions) -> &'static str {
        if options.quiet.is_yes() { "" } else { " " }
    }

    /// An uninstall task: `"[" + "uninstall".ljust(13) + mask + "] " +
    /// pkg_str + " " + oldbest`, then at verbosity 3 the USE string compared
    /// against the installed package itself (`_get_installed_best` finds
    /// it installed, so nothing is old). `Display.__call__` skips it under
    /// --columns.
    pub(crate) fn uninstall_line(
        &mut self,
        out: &mut String,
        cpv: &str,
        session: &Session,
        options: &crate::cli::EmergeOptions,
    ) {
        if options.columns {
            return;
        }
        self.counters.uninst += 1;
        let metadata = session.installed.metadata(cpv);
        let mut pkg_str = cpv.to_string();
        let mut verboseadd = String::new();
        if self.verbosity == 3 {
            let pkg_slot = display_slot(metadata);
            pkg_str.push_str(&slot_suffix(false, &pkg_slot, &[]));
            pkg_str.push_str("::");
            pkg_str.push_str(metadata.and_then(|m| m.repo.as_deref()).unwrap_or_default());
            if let Some(metadata) = metadata {
                let iuse: BTreeSet<String> = metadata.iuse.iter().cloned().collect();
                let used: BTreeSet<String> = metadata.use_enabled.iter().cloned().collect();
                verboseadd = display_use(
                    UseStringConfig {
                        all_flags: true,
                        alphabetical: options.alphabetical,
                    },
                    &UseExpandConfig::for_session(session),
                    &iuse,
                    &BTreeSet::new(),
                    &used,
                    Some((iuse.clone(), used.clone())),
                    None,
                );
            }
        }
        // `pkg_info.operation.ljust(13)`.
        let mut line = format!("[uninstall    {}] {pkg_str} ", Self::mask_space(options));
        if !verboseadd.is_empty() {
            line.push(' ');
            line.push_str(&verboseadd);
        }
        out.push_str(&line);
        out.push('\n');
    }

    /// `Display._blockers` for a satisfied blocker (one an uninstall
    /// solves): `[blocks b     <mask>] atom ("atom" is soft blocking
    /// parent)`, skipped under --columns. `str(blocker.atom)` keeps the `!`,
    /// so it never equals the dep_expanded atom and the quoted form is used.
    pub(crate) fn satisfied_blocker_line(
        &mut self,
        out: &mut String,
        blocker: &str,
        parent: &str,
        options: &crate::cli::EmergeOptions,
    ) {
        self.counters.blocks += 1;
        self.counters.blocks_satisfied += 1;
        if options.columns {
            return;
        }
        let resolved = blocker.trim_start_matches('!');
        let desc = if blocker.starts_with("!!") {
            "hard blocking"
        } else {
            "soft blocking"
        };
        out.push_str(&format!(
            "[blocks b     {}] {resolved} (\"{resolved}\" is {desc} {parent})\n",
            Self::mask_space(options)
        ));
    }

    /// One merge entry of `Display.__call__`: `[ebuild <attrs>] pkg_str
    /// [old versions]`, then the `verboseadd` (the `_create_use_string`
    /// USE flags and, at verbosity 3, `verbose_size`).
    pub(crate) fn merge_line(
        &mut self,
        out: &mut String,
        cpv: &str,
        session: &Session,
        available: &PackageDb,
        params: &ResolveParams,
        options: &crate::cli::EmergeOptions,
    ) {
        let verbosity = self.verbosity;
        let quiet = options.quiet.is_yes();
        let metadata = available.metadata(cpv);
        let (cp, version) = crate::version::split_cpv(cpv);
        let version = version.unwrap_or_default();
        let mut installed = session.installed.match_str(&cp).unwrap_or_default();
        installed.sort_by(|a, b| {
            crate::version::vercmp(
                &crate::version::split_cpv(a).1.unwrap_or_default(),
                &crate::version::split_cpv(b).1.unwrap_or_default(),
            )
        });
        let pkg_slot = display_slot(metadata);
        let pkg_repo = metadata
            .and_then(|metadata| metadata.repo.as_deref())
            .unwrap_or_default();
        let installed_slot = |other: &str| display_slot(session.installed.metadata(other));
        let installed_repo = |other: &str| {
            session
                .installed
                .metadata(other)
                .and_then(|metadata| metadata.repo.clone())
                .unwrap_or_default()
        };
        let in_slot: Vec<&String> = installed
            .iter()
            .filter(|other| installed_slot(other).0 == pkg_slot.0)
            .collect();

        // `_get_installed_best`; every entry is `ordered` outside --tree.
        let replace = installed.iter().any(|other| other == cpv);
        let (mut new, mut new_slot, mut new_version, mut downgrade) = (false, false, false, false);
        let mut old_best: Vec<&String> = Vec::new();
        if replace {
            // The reinstalled version is listed only when its slot,
            // sub-slot or repository differ.
            if installed_slot(cpv) != pkg_slot || installed_repo(cpv) != pkg_repo {
                old_best = installed.iter().filter(|other| *other == cpv).collect();
            }
            self.counters.reinst += 1;
        } else if installed.is_empty() {
            new = true;
            self.counters.new += 1;
        } else if let Some(best) = in_slot.last() {
            new_version = true;
            let best_version = crate::version::split_cpv(best).1.unwrap_or_default();
            downgrade = crate::version::vercmp(&version, &best_version).is_lt();
            if downgrade {
                self.counters.downgrades += 1;
            } else {
                self.counters.upgrades += 1;
            }
            old_best = in_slot.clone();
        } else {
            new = true;
            new_slot = true;
            self.counters.newslot += 1;
            old_best = installed.iter().collect();
        }
        let old_slots: Vec<(String, String)> =
            old_best.iter().map(|other| installed_slot(other)).collect();

        let fetch = crate::session_fetch::display_fetch_info(session, params, cpv);
        if fetch.interactive {
            self.counters.interactive += 1;
        }
        // 'f' when nothing is left to fetch (getfetchsizes is empty), 'F'
        // otherwise.
        let fetch_symbol = if fetch.fetch_restrict {
            self.counters.restrict_fetch += 1;
            if fetch.sizes.is_empty() {
                self.counters.restrict_fetch_satisfied += 1;
                'f'
            } else {
                'F'
            }
        } else {
            ' '
        };
        // `AttributeDisplay.__str__`.
        let flag = |set: bool, symbol: char| if set { symbol } else { ' ' };
        let mut attrs = String::new();
        attrs.push(flag(fetch.interactive, 'I'));
        attrs.push(flag(new, 'N'));
        attrs.push(if replace { 'R' } else { flag(new_slot, 'S') });
        attrs.push(fetch_symbol);
        attrs.push(flag(new_version, 'U'));
        attrs.push(flag(downgrade, 'D'));
        if !quiet {
            attrs.push(
                metadata
                    .and_then(|metadata| params.keyword_mask_display(metadata))
                    .unwrap_or(' '),
            );
        }
        // `convert_myoldbest`: at verbosity 3 each old version carries its
        // slot (as `_append_slot` decides) and repository.
        let old_versions: Vec<String> = old_best
            .iter()
            .zip(&old_slots)
            .map(|(other, old_slot)| {
                let version = crate::version::split_cpv(other).1.unwrap_or_default();
                let mut key = version.strip_suffix("-r0").unwrap_or(&version).to_string();
                if verbosity == 3 {
                    key.push_str(&old_slot_suffix(new_slot, old_slot, &pkg_slot, &old_slots));
                    key.push_str("::");
                    key.push_str(&installed_repo(other));
                }
                key
            })
            .collect();
        let old_best = if old_versions.is_empty() {
            String::new()
        } else {
            format!("[{}]", old_versions.join(", "))
        };
        // `_append_slot` and `_append_repository` at verbosity 3.
        let verbose_suffix = if verbosity == 3 {
            format!(
                "{}::{pkg_repo}",
                slot_suffix(new_slot, &pkg_slot, &old_slots)
            )
        } else {
            String::new()
        };
        let mut line;
        if options.columns {
            // `Display._set_root_columns`: `get_ver_str` (the version without
            // `-r0`) in its own column, and the old versions in the next.
            let ver_str = format!(
                "{}{verbose_suffix}",
                version.strip_suffix("-r0").unwrap_or(&version)
            );
            if quiet {
                // Quiet columns: `attr_display + " " + cp + " " + ver_str +
                // " " + oldbest`, and `self.verboseadd = None` drops the USE
                // string.
                out.push_str(&format!("{attrs} {cp} {ver_str} {old_best}\n"));
                return;
            }
            // The cp column is padded without a separator of its own, so a
            // cp wider than the column is followed by the single space of
            // " [".
            line = format!("[ebuild {attrs}] {cp}");
            pad_to_column(&mut line, DISPLAY_NEW_COLUMN);
            line.push_str(&format!(" [{ver_str}] "));
            pad_to_column(&mut line, DISPLAY_OLD_COLUMN);
            line.push_str(&old_best);
        } else {
            line = format!("[ebuild {attrs}] {cpv}{verbose_suffix} {old_best}");
        }

        let mut verboseadd = String::new();
        // `print_use_string`: not at verbosity 1 unless --verbose;
        // `_DisplayConfig.all_flags` is verbosity 3 or --quiet.
        if let Some(metadata) = metadata
            && (!quiet || options.verbose)
        {
            let previous = in_slot
                .last()
                .copied()
                .or_else(|| installed.last())
                .and_then(|other| session.installed.metadata(other));
            let forced = params.forced_flags_for(cpv, metadata);
            let cur_use = params.effective_use_for(cpv, metadata);
            // `self.conf.reinstall_nodes.get(pkg)`: `_select_pkg_highest_available_imp`
            // stores `_reinstall_for_flags` for an ebuild whose cpv is
            // installed when `reinstall_use` ("--newuse" or "--reinstall" in
            // myopts) holds and --newrepo did not already decide the
            // reinstall (depgraph.py:8354-8373, 8383-8384).
            let reinstall_for_flags = (replace
                && (options.newuse || reinstall_changed_use(options))
                && !(options.newrepo
                    && session
                        .installed
                        .metadata(cpv)
                        .and_then(|inst| inst.repo.as_deref())
                        != metadata.repo.as_deref()))
            .then(|| session.installed.metadata(cpv))
            .flatten()
            .map(|inst| {
                crate::depgraph::reinstall_flags(
                    &inst.iuse,
                    &inst.use_enabled,
                    &metadata.iuse,
                    &cur_use,
                    &forced,
                    !options.newuse,
                )
            });
            verboseadd.push_str(&display_use(
                UseStringConfig {
                    all_flags: quiet || verbosity == 3,
                    alphabetical: options.alphabetical,
                },
                &UseExpandConfig::for_session(session),
                &metadata.iuse.iter().cloned().collect(),
                &forced,
                &cur_use,
                previous.map(|previous| {
                    (
                        previous.iuse.iter().cloned().collect::<BTreeSet<String>>(),
                        previous
                            .use_enabled
                            .iter()
                            .cloned()
                            .collect::<BTreeSet<String>>(),
                    )
                }),
                reinstall_for_flags.as_ref(),
            ));
        }
        // `verbose_size`: the distfiles no earlier entry listed.
        if verbosity == 3 {
            let mut size = 0;
            for (file, bytes) in &fetch.sizes {
                if self.myfetchlist.insert(file.clone()) {
                    size += bytes;
                }
            }
            self.counters.totalsize += size;
            verboseadd.push_str(&crate::search::localized_size(size));
        }
        if !verboseadd.is_empty() {
            line.push(' ');
            line.push_str(&verboseadd);
        }
        out.push_str(&line);
        out.push('\n');
    }
}

/// `Display._append_slot`: the package's `:slot[/sub-slot]` at verbosity 3,
/// shown in a new slot, or when it or an old version is not in slot 0/0.
pub(crate) fn slot_suffix(
    new_slot: bool,
    pkg: &(String, String),
    old: &[(String, String)],
) -> String {
    let (slot, sub_slot) = pkg;
    let shown = new_slot
        || std::iter::once(pkg)
            .chain(old)
            .any(|(slot, sub_slot)| slot != "0" || sub_slot != "0");
    if !shown {
        return String::new();
    }
    let with_sub = slot != sub_slot
        || (!new_slot
            && old
                .iter()
                .any(|(old_slot, old_sub)| old_slot == slot && old_sub != sub_slot));
    if with_sub {
        format!(":{slot}/{sub_slot}")
    } else {
        format!(":{slot}")
    }
}

/// `convert_myoldbest`'s slot part for one old version at verbosity 3.
pub(crate) fn old_slot_suffix(
    new_slot: bool,
    old: &(String, String),
    pkg: &(String, String),
    all_old: &[(String, String)],
) -> String {
    let (slot, sub_slot) = old;
    let shown = new_slot
        || std::iter::once(pkg)
            .chain(all_old)
            .any(|(slot, sub_slot)| slot != "0" || sub_slot != "0");
    if !shown {
        return String::new();
    }
    let with_sub = slot != sub_slot || (!new_slot && slot == &pkg.0 && sub_slot != &pkg.1);
    if with_sub {
        format!(":{slot}/{sub_slot}")
    } else {
        format!(":{slot}")
    }
}

/// `Display.__call__`'s column widths for --columns: `self.oldlp =
/// self.conf.columnwidth - 30` and `self.newlp = self.oldlp - 30`, with
/// `_DisplayConfig.columnwidth` fixed at 130 (measured against emerge:
/// the version column starts at 71 and the old versions at 100).
pub(crate) const DISPLAY_NEW_COLUMN: usize = 70;
pub(crate) const DISPLAY_OLD_COLUMN: usize = 100;

/// `_set_root_columns`' `if (lp - nc_len(myprint)) > 0: myprint += " " *
/// (lp - nc_len(myprint))`; the line holds no color codes (NOCOLOR).
pub(crate) fn pad_to_column(line: &mut String, column: usize) {
    let len = line.chars().count();
    if column > len {
        line.push_str(&" ".repeat(column - len));
    }
}

/// The `_DisplayConfig` fields `_create_use_string` reads
/// (resolver/output_helpers.py:194-196): `alphabetical` is
/// `"--alphabetical" in myopts`, `all_flags` is `verbosity == 3 or quiet`.
#[derive(Clone, Copy)]
pub(crate) struct UseStringConfig {
    pub(crate) all_flags: bool,
    pub(crate) alphabetical: bool,
}

/// The package's USE_EXPAND variables as `Package._use._init_force_mask`
/// reads them (Package.py:677-682): `pkgsettings["USE_EXPAND"].lower()`
/// and `pkgsettings["USE_EXPAND_HIDDEN"].lower()`, each a frozenset.
pub(crate) struct UseExpandConfig {
    /// `pkg.use.expand` in frozenset iteration order (src/pyset.rs).
    pub(crate) expand: Vec<String>,
    pub(crate) hidden: BTreeSet<String>,
}

impl UseExpandConfig {
    pub(crate) fn for_session(session: &Session) -> Self {
        let lower = |name: &str| -> Vec<String> {
            session
                .configured_tokens(name)
                .iter()
                .map(|token| token.to_lowercase())
                .collect()
        };
        Self {
            expand: crate::pyset::str_set_order(&lower("USE_EXPAND")),
            hidden: lower("USE_EXPAND_HIDDEN").into_iter().collect(),
        }
    }

    /// `Display.map_to_use_expand` (resolver/output.py:156-183): each flag
    /// goes to the first variable (in `self.use_expand` order) whose
    /// `exp.lower() + "_"` prefixes it, with the prefix cut off
    /// (`val[len(exp) + 1:]`); the rest stay under "USE". Forced flags
    /// (`val in self.forced_flags`) are collected per variable the same way.
    /// `remove_hidden` popping the USE_EXPAND_HIDDEN keys is left to the
    /// caller: `_display_use` skips those keys anyway (:248-250).
    pub(crate) fn map(
        &self,
        flags: impl IntoIterator<Item = String>,
        forced_flags: &BTreeSet<String>,
    ) -> (
        BTreeMap<String, Vec<String>>,
        BTreeMap<String, BTreeSet<String>>,
    ) {
        let mut ret: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut forced: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut rest: Vec<String> = flags.into_iter().collect();
        for exp in &self.expand {
            let values = ret.entry(exp.clone()).or_default();
            let forced_values = forced.entry(exp.clone()).or_default();
            let prefix = format!("{exp}_");
            rest.retain(|val| {
                let Some(stripped) = val.strip_prefix(&prefix) else {
                    return true;
                };
                if forced_flags.contains(val) {
                    forced_values.insert(stripped.to_string());
                }
                values.push(stripped.to_string());
                false
            });
        }
        forced.insert(
            "USE".to_string(),
            rest.iter()
                .filter(|val| forced_flags.contains(*val))
                .cloned()
                .collect(),
        );
        ret.insert("USE".to_string(), rest);
        (ret, forced)
    }
}

/// `Display._display_use` (resolver/output.py:185-261): the `_create_use_string`
/// of "USE" and then of each USE_EXPAND variable in `sorted(self.use_expand)`
/// order, skipping USE_EXPAND_HIDDEN ones. `forced_flags` is
/// `pkg.use.force | pkg.use.mask`, `cur_use` `_pkg_use_enabled(pkg)`,
/// `previous` the previous package's (IUSE, USE) and `reinstall_for_flags`
/// `self.conf.reinstall_nodes.get(pkg)`.
pub(crate) fn display_use(
    conf: UseStringConfig,
    expand: &UseExpandConfig,
    cur_iuse: &BTreeSet<String>,
    forced_flags: &BTreeSet<String>,
    cur_use: &BTreeSet<String>,
    previous: Option<(BTreeSet<String>, BTreeSet<String>)>,
    reinstall_for_flags: Option<&BTreeSet<String>>,
) -> String {
    // :198-200 `cur_use = [flag for flag in pkg_use_enabled(pkg) if flag in
    // pkg.iuse.all]`.
    let cur_use: Vec<String> = cur_use
        .iter()
        .filter(|flag| cur_iuse.contains(*flag))
        .cloned()
        .collect();
    let is_new = previous.is_none();
    let (old_iuse, old_use) = previous.unwrap_or_default();
    // :213 `old_use = [flag for flag in old_use if flag in old_iuse]`.
    let old_use: Vec<String> = old_use
        .into_iter()
        .filter(|flag| old_iuse.contains(flag))
        .collect();

    // :218-238 "Prevent USE_EXPAND_HIDDEN flags from being hidden if they
    // are the only thing that triggered reinstallation."
    let mut hidden = expand.hidden.clone();
    let mut reinst_flags_map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if let Some(flags) = reinstall_for_flags.filter(|flags| !flags.is_empty()) {
        reinst_flags_map = expand.map(flags.iter().cloned(), &BTreeSet::new()).0;
        reinst_flags_map.retain(|_, values| !values.is_empty());
        if !reinst_flags_map.contains_key("USE") {
            let reinst_expand: Vec<&String> = reinst_flags_map.keys().collect();
            if !reinst_expand.is_empty() && reinst_expand.iter().all(|key| hidden.contains(*key)) {
                for key in reinst_expand {
                    hidden.remove(key);
                }
            }
        }
    }

    let (cur_iuse_map, iuse_forced) = expand.map(cur_iuse.iter().cloned(), forced_flags);
    let (cur_use_map, _) = expand.map(cur_use, forced_flags);
    let (old_iuse_map, _) = expand.map(old_iuse.iter().cloned(), forced_flags);
    let (old_use_map, _) = expand.map(old_use, forced_flags);

    let mut keys: Vec<&String> = expand.expand.iter().collect();
    keys.sort();
    let use_key = "USE".to_string();
    let mut out = String::new();
    for key in std::iter::once(&use_key).chain(keys) {
        if hidden.contains(key) {
            continue;
        }
        let empty = Vec::new();
        let get = |map: &BTreeMap<String, Vec<String>>| -> BTreeSet<String> {
            map.get(key).unwrap_or(&empty).iter().cloned().collect()
        };
        out.push_str(&create_use_string(
            conf,
            &key.to_uppercase(),
            &get(&cur_iuse_map),
            iuse_forced.get(key).unwrap_or(&BTreeSet::new()),
            &get(&cur_use_map),
            &get(&old_iuse_map),
            &get(&old_use_map),
            is_new,
            reinst_flags_map
                .get(key)
                .map(|values| values.iter().cloned().collect::<BTreeSet<String>>())
                .as_ref(),
        ));
    }
    out
}

/// One element of output_helpers.py:249-259 `_alnum_sort_key`: the
/// `re.split(r"(\d+)")` pieces, the odd ones converted with `int()`.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum AlnumPiece<'a> {
    Text(&'a str),
    /// `int(digits)`: compared by value (leading zeros dropped, then length,
    /// then digits).
    Number(usize, &'a str),
}

pub(crate) fn alnum_sort_key(flag: &str) -> Vec<AlnumPiece<'_>> {
    let mut pieces = Vec::new();
    let mut rest = flag;
    loop {
        let start = rest
            .find(|c: char| c.is_ascii_digit())
            .unwrap_or(rest.len());
        pieces.push(AlnumPiece::Text(&rest[..start]));
        if start == rest.len() {
            break;
        }
        let digits = &rest[start..];
        let end = digits
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(digits.len());
        let value = digits[..end].trim_start_matches('0');
        pieces.push(AlnumPiece::Number(value.len(), value));
        rest = &digits[end..];
    }
    pieces
}

/// resolver/output_helpers.py:262-338 `_create_use_string` for one variable
/// (`name` is "USE" or the upper-cased USE_EXPAND name): the enabled
/// flags, then the disabled, then the removed ones (all in one list under
/// --alphabetical), in `_alnum_sort_key` order, each marked against the
/// previous installed version (`*` changed, `%` new or removed from IUSE,
/// parentheses for forced flags). A flag in `reinst_flags` is shown as if
/// `all_flags` were set.
#[allow(clippy::too_many_arguments)]
pub(crate) fn create_use_string(
    conf: UseStringConfig,
    name: &str,
    cur_iuse: &BTreeSet<String>,
    iuse_forced: &BTreeSet<String>,
    cur_use: &BTreeSet<String>,
    old_iuse: &BTreeSet<String>,
    old_use: &BTreeSet<String>,
    is_new: bool,
    reinst_flags: Option<&BTreeSet<String>>,
) -> String {
    let mut enabled = Vec::new();
    let mut disabled = Vec::new();
    let mut removed = Vec::new();
    let mut any_iuse: Vec<&String> = cur_iuse.union(old_iuse).collect();
    any_iuse.sort_by(|a, b| alnum_sort_key(a).cmp(&alnum_sort_key(b)));
    for (position, flag) in any_iuse.into_iter().enumerate() {
        let mut flag_str = None;
        let reinst_flag = reinst_flags.is_some_and(|flags| flags.contains(flag));
        let shown_unchanged = conf.all_flags || reinst_flag;
        let is_enabled = cur_iuse.contains(flag) && cur_use.contains(flag);
        if is_enabled {
            if is_new || (old_use.contains(flag) && shown_unchanged) {
                flag_str = Some(flag.clone());
            } else if !old_iuse.contains(flag) {
                flag_str = Some(format!("{flag}%*"));
            } else if !old_use.contains(flag) {
                flag_str = Some(format!("{flag}*"));
            }
        } else if !cur_iuse.contains(flag) {
            if shown_unchanged {
                let mut text = format!("-{flag}%");
                if old_use.contains(flag) {
                    text.push('*');
                }
                removed.push((position, format!("({text})")));
            }
            continue;
        } else if is_new || (old_iuse.contains(flag) && !old_use.contains(flag) && shown_unchanged)
        {
            flag_str = Some(format!("-{flag}"));
        } else if !old_iuse.contains(flag) {
            let mut text = format!("-{flag}");
            if !iuse_forced.contains(flag) {
                text.push('%');
            }
            flag_str = Some(text);
        } else if old_use.contains(flag) {
            flag_str = Some(format!("-{flag}*"));
        }
        if let Some(mut text) = flag_str {
            if iuse_forced.contains(flag) {
                text = format!("({text})");
            }
            if is_enabled {
                enabled.push((position, text));
            } else {
                disabled.push((position, text));
            }
        }
    }
    // :332-335 `" ".join(enabled + disabled + removed)`; under
    // --alphabetical (:277-279) `disabled` and `removed` are `enabled`
    // itself, so the flags stay in `any_iuse` order: each entry carries its
    // position there.
    let mut flags: Vec<(usize, String)> =
        enabled.into_iter().chain(disabled).chain(removed).collect();
    if conf.alphabetical {
        flags.sort_by_key(|(position, _)| *position);
    }
    let flags: Vec<String> = flags.into_iter().map(|(_, text)| text).collect();
    if flags.is_empty() {
        String::new()
    } else {
        format!("{name}=\"{}\" ", flags.join(" "))
    }
}
