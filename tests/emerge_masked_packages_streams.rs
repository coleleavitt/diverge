//! `emerge --pretend` when every package that could satisfy an atom is
//! masked.
//!
//! Portage `_emerge/depgraph.py` `_show_unsatisfied_dep`: when no unmasked
//! package fails only on USE, the `masked_packages` branch prints "All
//! ebuilds that could satisfy ... have been masked", `show_masked_packages`
//! (one `- cpv::repo (masked by: ...)` line per ebuild matching the atom
//! without its USE deps, newest first, with the package.mask comment from
//! `portage.getmaskingreason`), the dependency chain and `show_mask_docs`.

use std::fs;
use std::path::Path;

use diverge::cli::EmergeRequest;
use diverge::session::Session;

fn write(path: &Path, c: &str) {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p).unwrap();
    }
    fs::write(path, c).unwrap();
}

fn base(root: &Path) {
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\n",
    );
    write(
        &root.join("var/db/repos/gentoo/profiles/repo_name"),
        "gentoo\n",
    );
    write(
        &root.join("etc/portage/repos.conf"),
        &format!(
            "[gentoo]\nlocation = {}\n",
            root.join("var/db/repos/gentoo").display()
        ),
    );
}

fn add_ebuild(root: &Path, cat_pkg_ver: &str, keywords: &str, iuse: &str, rdepend: &str) {
    let (cp, ver) = cat_pkg_ver.rsplit_once('-').unwrap();
    let pkg = cp.rsplit_once('/').unwrap().1;
    write(
        &root
            .join("var/db/repos/gentoo")
            .join(cp)
            .join(format!("{pkg}-{ver}.ebuild")),
        &format!(
            "EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"{keywords}\"\nIUSE=\"{iuse}\"\nRDEPEND=\"{rdepend}\"\n"
        ),
    );
}

fn stderr(root: &Path, args: &[&str]) -> String {
    let session = Session::load(root, root).unwrap();
    session
        .pretend_streams(&EmergeRequest::parse(args.iter().copied()).unwrap())
        .1
}

const MASK_DOCS: &str = "For more information, see the MASKED PACKAGES section in the emerge\n\
                         man page or refer to the Gentoo Handbook.\n\n";

#[test]
fn a_masked_argument_lists_every_version_with_its_reasons() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "dev-libs/B-1", "", "", "");
    add_ebuild(dir.path(), "dev-libs/B-2", "~amd64", "", "");
    add_ebuild(dir.path(), "dev-libs/B-3", "-amd64", "", "");

    assert_eq!(
        stderr(dir.path(), &["-p", "dev-libs/B"]),
        format!(
            "\n!!! All ebuilds that could satisfy \"dev-libs/B\" have been masked.\n\
             !!! One of the following masked packages is required to complete your request:\n\
             - dev-libs/B-3::gentoo (masked by: missing keyword)\n\
             - dev-libs/B-2::gentoo (masked by: ~amd64 keyword)\n\
             - dev-libs/B-1::gentoo (masked by: missing keyword)\n\
             \n{MASK_DOCS}"
        )
    );
}

/// `_show_unsatisfied_dep` writes the "\n!!! " lead of the "All ebuilds ...
/// have been masked" line at writemsg's default noiselevel 0, and run_action
/// sets portage.util.noiselimit = -1 under --quiet, so only that lead is
/// dropped; the rest of the report is written at noiselevel=-1 and stays.
#[test]
fn quiet_drops_only_the_lead_of_the_masked_line() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "sys-apps/top-1", "amd64", "", "sys-apps/low");
    add_ebuild(dir.path(), "sys-apps/low-1", "~amd64", "", "");

    let report = "All ebuilds that could satisfy \"sys-apps/low\" have been masked.\n\
                  !!! One of the following masked packages is required to complete your request:\n\
                  - sys-apps/low-1::gentoo (masked by: ~amd64 keyword)\n\
                  \n\
                  (dependency required by \"sys-apps/top-1::gentoo\" [ebuild])\n\
                  (dependency required by \"sys-apps/top\" [argument])\n";
    assert_eq!(
        stderr(dir.path(), &["-pq", "sys-apps/top"]),
        format!("{report}{MASK_DOCS}")
    );
    assert_eq!(
        stderr(dir.path(), &["-p", "--quiet=n", "sys-apps/top"]),
        format!("\n!!! {report}{MASK_DOCS}")
    );
}

#[test]
fn a_package_mask_comment_is_printed_under_the_package() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "dev-libs/B-1", "~amd64", "", "");
    // The user package.mask applies on top of a profile.
    write(
        &dir.path().join("etc/portage/make.profile/make.defaults"),
        "ARCH=\"amd64\"\n",
    );
    write(
        &dir.path().join("etc/portage/package.mask"),
        "# masked for testing\n# second line\ndev-libs/B\n",
    );

    assert_eq!(
        stderr(dir.path(), &["-p", "dev-libs/B"]),
        format!(
            "\n!!! All ebuilds that could satisfy \"dev-libs/B\" have been masked.\n\
             !!! One of the following masked packages is required to complete your request:\n\
             - dev-libs/B-1::gentoo (masked by: package.mask, ~amd64 keyword)\n\
             {}:\n# masked for testing\n# second line\n\n\
             \n{MASK_DOCS}",
            dir.path().join("etc/portage/package.mask").display()
        )
    );
}

#[test]
fn a_masked_use_dependency_shows_the_masked_report_and_its_chain() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "dev-libs/A-1", "amd64", "", "dev-libs/B[foo]");
    // B-1 is visible but lacks the flag (a missing_use package); only the
    // masked B-2 has it, so the masked branch wins.
    add_ebuild(dir.path(), "dev-libs/B-1", "amd64", "", "");
    add_ebuild(dir.path(), "dev-libs/B-2", "~amd64", "foo", "");

    assert_eq!(
        stderr(dir.path(), &["-p", "dev-libs/A"]),
        format!(
            "\n!!! All ebuilds that could satisfy \"dev-libs/B[foo]\" have been masked.\n\
             !!! One of the following masked packages is required to complete your request:\n\
             - dev-libs/B-2::gentoo (masked by: ~amd64 keyword)\n\
             \n\
             (dependency required by \"dev-libs/A-1::gentoo\" [ebuild])\n\
             (dependency required by \"dev-libs/A\" [argument])\n\
             {MASK_DOCS}"
        )
    );
}

fn add_installed(root: &Path, cat_pkg_ver: &str) {
    let pkg = root.join("var/db/pkg").join(cat_pkg_ver);
    write(&pkg.join("SLOT"), "0\n");
    write(&pkg.join("EAPI"), "7\n");
    write(&pkg.join("KEYWORDS"), "amd64\n");
}

/// Portage `dep_zapdeps` under --emptytree: when no choice of an any-of
/// group has a selectable package, it still prefers the choice that is
/// installed, so the report names that choice's masked ebuild, not the
/// first choice's missing one.
#[test]
fn an_emptytree_any_of_reports_the_installed_masked_choice() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(
        dir.path(),
        "dev-libs/A-1",
        "amd64",
        "",
        "|| ( dev-libs/X dev-libs/C )",
    );
    add_ebuild(dir.path(), "dev-libs/C-1", "~amd64", "", "");
    add_installed(dir.path(), "dev-libs/C-1");

    assert_eq!(
        stderr(dir.path(), &["-pe", "dev-libs/A"]),
        format!(
            "\n!!! All ebuilds that could satisfy \"dev-libs/C\" have been masked.\n\
             !!! One of the following masked packages is required to complete your request:\n\
             - dev-libs/C-1::gentoo (masked by: ~amd64 keyword)\n\
             \n\
             (dependency required by \"dev-libs/A-1::gentoo\" [ebuild])\n\
             (dependency required by \"dev-libs/A\" [argument])\n\
             {MASK_DOCS}"
        )
    );
}

fn add_raw_ebuild(root: &Path, cat_pkg_ver: &str, body: &str) {
    let (cp, ver) = cat_pkg_ver.rsplit_once('-').unwrap();
    let pkg = cp.rsplit_once('/').unwrap().1;
    write(
        &root
            .join("var/db/repos/gentoo")
            .join(cp)
            .join(format!("{pkg}-{ver}.ebuild")),
        &format!("EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\n{body}"),
    );
}

/// Portage `Package._validate_deps` masks an ebuild whose conditional USE
/// dependency names a flag outside IUSE (Atom.__init__ with is_valid_flag);
/// `_show_unsatisfied_dep` then lists it with its `invalid:` reason, as for
/// any other masked package, instead of failing the resolution outright.
#[test]
fn an_argument_with_invalid_metadata_is_reported_as_masked() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_raw_ebuild(
        dir.path(),
        "net-misc/qq-1",
        "RDEPEND=\"net-misc/rr[zz?]\"\n",
    );
    add_raw_ebuild(dir.path(), "net-misc/rr-1", "IUSE=\"zz\"\n");

    assert_eq!(
        stderr(dir.path(), &["-p", "net-misc/qq"]),
        format!(
            "\n!!! All ebuilds that could satisfy \"net-misc/qq\" have been masked.\n\
             !!! One of the following masked packages is required to complete your request:\n\
             - net-misc/qq-1::gentoo (masked by: invalid: RDEPEND: USE flag 'zz' referenced in \
             conditional 'zz?' in atom 'net-misc/rr[zz?]' is not in IUSE)\n\
             \n{MASK_DOCS}"
        )
    );
}

/// Before EAPI 5, `Package._iuse.is_valid_flag` accepts IUSE plus
/// `config._get_implicit_iuse` (portage/package/ebuild/config.py:2356-2387):
/// ARCH, PORTAGE_ARCHLIST, USE_EXPAND_HIDDEN flags, masked and forced flags,
/// build and bootstrap. `test` is not among them (FEATURES=test only adds it
/// to USE, config.py:2080-2084), so a `test? ( )` group without IUSE test
/// masks the ebuild in every EAPI, before EAPI 5 as well as after.
#[test]
fn a_test_conditional_without_iuse_test_is_invalid_before_eapi_5() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    for (version, eapi) in [("1", "4"), ("2", "5")] {
        write(
            &dir.path()
                .join(format!("var/db/repos/gentoo/dev-libs/a/a-{version}.ebuild")),
            &format!(
                "EAPI=\"{eapi}\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\nDEPEND=\"test? ( dev-libs/b )\"\n"
            ),
        );
    }
    add_raw_ebuild(dir.path(), "dev-libs/b-1", "");

    let reason = "masked by: invalid: DEPEND: USE flag 'test' referenced in conditional \
                  'test?' is not in IUSE";
    assert_eq!(
        stderr(dir.path(), &["-p", "dev-libs/a"]),
        format!(
            "\n!!! All ebuilds that could satisfy \"dev-libs/a\" have been masked.\n\
             !!! One of the following masked packages is required to complete your request:\n\
             - dev-libs/a-2::gentoo ({reason})\n\
             - dev-libs/a-1::gentoo ({reason})\n\
             \n{MASK_DOCS}"
        )
    );
}

/// `_validate_deps` reduces each dependency key on its own and records one
/// `invalid:` reason per key (BDEPEND, DEPEND, IDEPEND, PDEPEND, RDEPEND).
/// Within a key, use_reduce checks a `flag? ( ... )` group's flag
/// (is_active) at its closing paren, after the atoms inside the group, and
/// the atom's conditional is worded by _use_dep.conditional_strings.
#[test]
fn every_invalid_dependency_key_is_listed_in_validation_order() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_raw_ebuild(dir.path(), "net-misc/top-1", "RDEPEND=\"<net-misc/qq-2\"\n");
    add_raw_ebuild(
        dir.path(),
        "net-misc/qq-1",
        "RDEPEND=\"yy? ( net-misc/rr[!zz=] )\"\nDEPEND=\"yy? ( net-misc/rr ) net-misc/rr[zz(-)?]\"\n",
    );
    add_raw_ebuild(dir.path(), "net-misc/rr-1", "IUSE=\"zz yy\"\n");

    assert_eq!(
        stderr(dir.path(), &["-p", "net-misc/top"]),
        format!(
            "\n!!! All ebuilds that could satisfy \"<net-misc/qq-2\" have been masked.\n\
             !!! One of the following masked packages is required to complete your request:\n\
             - net-misc/qq-1::gentoo (masked by: invalid: DEPEND: USE flag 'yy' referenced in \
             conditional 'yy?' is not in IUSE, invalid: RDEPEND: USE flag 'zz' referenced in \
             conditional '!zz=' in atom 'net-misc/rr[!zz=]' is not in IUSE)\n\
             \n\
             (dependency required by \"net-misc/top-1::gentoo\" [ebuild])\n\
             (dependency required by \"net-misc/top\" [argument])\n\
             {MASK_DOCS}"
        )
    );
}

/// `Package._metadata_exception` files a categorized error (use_reduce's
/// is_active and Atom.__init__ raise `category="IUSE.missing"`) under its
/// category and an uncategorized one under `dependency.syntax`;
/// `Package.invalid` keeps one list per category in first-insertion order,
/// and `_get_masking_status` walks `pkg.invalid.items()`. So a syntax error in
/// PDEPEND is listed after both IUSE.missing errors, though RDEPEND follows
/// PDEPEND in `_dep_keys`.
#[test]
fn invalid_reasons_are_grouped_by_category_in_first_insertion_order() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_raw_ebuild(
        dir.path(),
        "net-misc/qq-1",
        "DEPEND=\"zz? ( net-misc/rr )\"\nPDEPEND=\"( net-misc/rr\"\nRDEPEND=\"net-misc/rr[yy?]\"\n",
    );
    add_raw_ebuild(dir.path(), "net-misc/rr-1", "IUSE=\"zz yy\"\n");

    assert_eq!(
        stderr(dir.path(), &["-p", "net-misc/qq"]),
        format!(
            "\n!!! All ebuilds that could satisfy \"net-misc/qq\" have been masked.\n\
             !!! One of the following masked packages is required to complete your request:\n\
             - net-misc/qq-1::gentoo (masked by: invalid: DEPEND: USE flag 'zz' referenced in \
             conditional 'zz?' is not in IUSE, invalid: RDEPEND: USE flag 'yy' referenced in \
             conditional 'yy?' in atom 'net-misc/rr[yy?]' is not in IUSE, invalid: PDEPEND: \
             Missing ')' at end of string)\n\
             \n{MASK_DOCS}"
        )
    );
}

/// use_reduce re-raises a token_class InvalidAtom as "Invalid atom (%s), token
/// %s"; when the InvalidAtom has no category (a repository dep, a slot
/// operator before EAPI 5) that wrapped message is the reason, while an
/// `EAPI.incompatible` one (USE deps before EAPI 2) keeps Atom.__init__'s own.
#[test]
fn uncategorized_atom_errors_keep_use_reduce_wording() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_raw_ebuild(dir.path(), "net-misc/rr-1", "IUSE=\"zz\"\n");
    let qq = dir
        .path()
        .join("var/db/repos/gentoo/net-misc/qq/qq-1.ebuild");
    write(
        &qq,
        "EAPI=\"1\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\n\
         DEPEND=\"net-misc/rr[zz]\"\nRDEPEND=\"net-misc/rr net-misc/rr:0/1\"\n",
    );

    assert_eq!(
        stderr(dir.path(), &["-p", "net-misc/qq"]),
        format!(
            "\n!!! All ebuilds that could satisfy \"net-misc/qq\" have been masked.\n\
             !!! One of the following masked packages is required to complete your request:\n\
             - net-misc/qq-1::gentoo (masked by: invalid: DEPEND: Use deps are not allowed in \
             EAPI 1: 'net-misc/rr[zz]', invalid: RDEPEND: Invalid atom (net-misc/rr:0/1), token 2)\n\
             \n{MASK_DOCS}"
        )
    );
}

/// use_reduce wraps the bare `InvalidAtom(self)` Atom.__init__ raises for a
/// token its regex rejects as "Invalid atom (%s), token %s"; with no category,
/// `_metadata_exception` files it under `dependency.syntax`.
#[test]
fn a_malformed_atom_masks_its_ebuild() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_raw_ebuild(dir.path(), "net-misc/qq-1", "RDEPEND=\"net-misc/rr[\"\n");
    add_raw_ebuild(dir.path(), "net-misc/rr-1", "");

    assert_eq!(
        stderr(dir.path(), &["-p", "net-misc/qq"]),
        format!(
            "\n!!! All ebuilds that could satisfy \"net-misc/qq\" have been masked.\n\
             !!! One of the following masked packages is required to complete your request:\n\
             - net-misc/qq-1::gentoo (masked by: invalid: RDEPEND: Invalid atom (net-misc/rr[), \
             token 1)\n\
             \n{MASK_DOCS}"
        )
    );
}

/// Portage's _use_dep.__init__ accepts a flag named twice (only conflicting
/// `(+)`/`(-)` defaults raise "Invalid use dep"), so `[zz?,!zz=]` with zz in
/// IUSE leaves the ebuild valid.
#[test]
fn a_flag_named_twice_in_use_deps_is_valid() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_raw_ebuild(
        dir.path(),
        "net-misc/qq-1",
        "IUSE=\"zz\"\nRDEPEND=\"net-misc/rr[zz?,!zz=]\"\n",
    );
    add_raw_ebuild(dir.path(), "net-misc/rr-1", "IUSE=\"zz\"\n");

    let problems = stderr(dir.path(), &["-p", "net-misc/qq"]);
    assert!(!problems.contains("have been masked"), "{problems}");
    assert!(!problems.contains("invalid:"), "{problems}");
}

/// _use_dep.__init__: a `(-)` default on a flag an earlier item gave `(+)`
/// raises InvalidAtom("Invalid use dep: '%s'"), which use_reduce wraps.
#[test]
fn conflicting_use_dep_defaults_mask_the_ebuild() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_raw_ebuild(
        dir.path(),
        "net-misc/qq-1",
        "RDEPEND=\"net-misc/rr[zz(+),zz(-)]\"\n",
    );
    add_raw_ebuild(dir.path(), "net-misc/rr-1", "");

    assert_eq!(
        stderr(dir.path(), &["-p", "net-misc/qq"]),
        format!(
            "\n!!! All ebuilds that could satisfy \"net-misc/qq\" have been masked.\n\
             !!! One of the following masked packages is required to complete your request:\n\
             - net-misc/qq-1::gentoo (masked by: invalid: RDEPEND: Invalid atom (Invalid use \
             dep: 'zz(-)'), token 1)\n\
             \n{MASK_DOCS}"
        )
    );
}

fn add_ebuild_text(root: &Path, cat_pkg_ver: &str, body: &str) {
    let (cp, ver) = cat_pkg_ver.rsplit_once('-').unwrap();
    let pkg = cp.rsplit_once('/').unwrap().1;
    write(
        &root
            .join("var/db/repos/gentoo")
            .join(cp)
            .join(format!("{pkg}-{ver}.ebuild")),
        body,
    );
}

/// Portage `EbuildMetadataPhase._start` keeps an ebuild whose head EAPI is
/// unsupported with metadata `{"EAPI": eapi}`; `get_mask_info` gives it the
/// single reason `EAPI <eapi>` (no package.mask or keyword reason), and
/// `_show_unsatisfied_dep` prints the wrapped upgrade note after
/// `show_masked_packages` reports an EAPI mask.
#[test]
fn an_unsupported_eapi_ebuild_is_reported_as_eapi_masked() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(
        dir.path(),
        "sys-apps/top-1",
        "amd64",
        "",
        ">=sys-apps/low-2",
    );
    add_ebuild(dir.path(), "sys-apps/low-1", "amd64", "", "");
    add_ebuild_text(
        dir.path(),
        "sys-apps/low-2",
        "EAPI=42\nSLOT=0\nKEYWORDS=\"~amd64\"\n",
    );
    add_ebuild_text(dir.path(), "sys-apps/low-3", "# header\nEAPI=\"x-y\"\n");
    write(
        &dir.path().join("etc/portage/package.mask"),
        "=sys-apps/low-2\n",
    );

    assert_eq!(
        stderr(dir.path(), &["-p", "sys-apps/top"]),
        format!(
            "\n!!! All ebuilds that could satisfy \">=sys-apps/low-2\" have been masked.\n\
             !!! One of the following masked packages is required to complete your request:\n\
             - sys-apps/low-3::gentoo (masked by: EAPI x-y)\n\
             - sys-apps/low-2::gentoo (masked by: EAPI 42)\n\
             \n\
             The current version of portage supports EAPI '9'. You must upgrade to a\n\
             newer version of portage before EAPI masked packages can be installed.\n\
             (dependency required by \"sys-apps/top-1::gentoo\" [ebuild])\n\
             (dependency required by \"sys-apps/top\" [argument])\n\
             {MASK_DOCS}"
        )
    );
    // The supported older version still resolves.
    let session = Session::load(dir.path(), dir.path()).unwrap();
    let streams = session.pretend_streams(&EmergeRequest::parse(["-p", "sys-apps/low"]).unwrap());
    assert!(streams.0.contains("sys-apps/low-1"), "{}", streams.0);
}
