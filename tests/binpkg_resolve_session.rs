//! Binary package selection and display during dependency resolution.
//!
//! Portage `_emerge/depgraph.py` `_wrapped_select_pkg_highest_available_imp`
//! (:7827-8395) walks the bintree's instances of each match after the
//! porttree's ebuild under --usepkg: an instance whose USE differs from the
//! ebuild's configuration (`_reinstall_for_flags`, :8302-8331, with
//! binpkg_respect_use "auto" from create_depgraph_params.py:47-55) or whose
//! dependencies changed (`_changed_deps`, :3195-3260, with
//! binpkg_changed_deps "auto", create_depgraph_params.py:196-203) is passed
//! over and recorded in `ignored_binaries`, which `_show_ignored_binaries`
//! (:1341-1488) reports. Instances of one version are walked newest
//! BUILD_TIME first (dbapi._cmp_cpv, dbapi/__init__.py:58-80).
//! `resolver/output.py` writes a selected binary package as `[binary ...]`
//! with its build id (:430-440) and counts it (:615-618).
//! The expected texts were taken from emerge on the same fixtures; these
//! roots are not "/", so the reports name the root (`# for <root>`,
//! ` for <root>`, :1423-1424, :1463-1464).

use std::fs;
use std::path::Path;

use diverge::cli::EmergeRequest;
use diverge::session::Session;

fn write(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

/// A root with `ebuilds` (cpv, extra ebuild lines), `binaries` (Packages
/// index entries, CPV first) and `installed` (cpv, BUILD_TIME).
fn root(
    ebuilds: &[(&str, &str)],
    binaries: &[&str],
    installed: &[(&str, &str)],
    make_conf: &str,
) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    write(
        &root.join("etc/portage/make.conf"),
        &format!("ARCH=\"x86\"\nACCEPT_KEYWORDS=\"x86\"\n{make_conf}"),
    );
    write(
        &root.join("var/db/repos/test_repo/profiles/repo_name"),
        "test_repo\n",
    );
    write(
        &root.join("etc/portage/repos.conf"),
        &format!(
            "[test_repo]\nlocation = {}\n",
            root.join("var/db/repos/test_repo").display()
        ),
    );
    write(
        &root.join("etc/portage/make.profile/make.defaults"),
        "ARCH=\"x86\"\n",
    );
    for (cpv, lines) in ebuilds {
        let (cp, version) = cpv.rsplit_once('-').unwrap();
        let name = cp.rsplit_once('/').unwrap().1;
        write(
            &root
                .join("var/db/repos/test_repo")
                .join(cp)
                .join(format!("{name}-{version}.ebuild")),
            &format!("EAPI=\"8\"\nSLOT=\"0\"\nKEYWORDS=\"x86\"\n{lines}"),
        );
    }
    let mut index = format!("PACKAGES: {}\nVERSION: 0\n\n", binaries.len());
    for entry in binaries {
        index.push_str(entry);
        index.push('\n');
        for default in ["EAPI: 8", "KEYWORDS: x86", "SLOT: 0", "REPO: test_repo"] {
            let key = default.split_once(':').unwrap().0;
            if !entry
                .lines()
                .any(|line| line.starts_with(&format!("{key}:")))
            {
                index.push_str(default);
                index.push('\n');
            }
        }
        index.push('\n');
    }
    write(&root.join("var/cache/binpkgs/Packages"), &index);
    for (counter, (cpv, build_time)) in installed.iter().enumerate() {
        let pkg = root.join("var/db/pkg").join(cpv);
        let slot = if cpv.starts_with("dev-libs/icu-") {
            "0/50"
        } else {
            "0"
        };
        write(&pkg.join("SLOT"), &format!("{slot}\n"));
        write(&pkg.join("EAPI"), "8\n");
        write(&pkg.join("KEYWORDS"), "x86\n");
        write(&pkg.join("repository"), "test_repo\n");
        write(&pkg.join("BUILD_TIME"), &format!("{build_time}\n"));
        write(&pkg.join("COUNTER"), &format!("{}\n", counter + 1));
    }
    tmp
}

fn pretend(root: &Path, args: &[&str]) -> (String, String) {
    let session = Session::load(root, root).unwrap();
    session.pretend_streams(&EmergeRequest::parse(args.iter().copied()).unwrap())
}

fn merge_lines(stdout: &str) -> Vec<&str> {
    stdout
        .lines()
        .filter(|line| line.starts_with('[') || line.starts_with("Total:"))
        .collect()
}

const IGNORED_USE_NOTE: &str = "\nNOTE: The --binpkg-respect-use=n option will prevent emerge\n      from ignoring these binary packages if possible.\n      Using --binpkg-respect-use=y will silence this warning.\n";
const IGNORED_DEPS_NOTE: &str = "\nNOTE: The --binpkg-changed-deps=n option will prevent emerge\n      from ignoring these binary packages if possible.\n      Using --binpkg-changed-deps=y will silence this warning.\n";

/// The binary package of the ebuild's cpv replaces it in the merge list,
/// shown `[binary ...]` and counted in the totals.
#[test]
fn usepkg_shows_the_binary_package_and_counts_it() {
    let tmp = root(
        &[("dev-libs/A-1", "IUSE=\"foo\"\n")],
        &["CPV: dev-libs/A-1\nIUSE: foo"],
        &[],
        "",
    );
    let (stdout, stderr) = pretend(tmp.path(), &["-pv", "--usepkg", "dev-libs/A"]);
    assert_eq!(
        merge_lines(&stdout),
        [
            "[binary  N     ] dev-libs/A-1::test_repo  USE=\"-foo\" 0 KiB",
            "Total: 1 package (1 new, 1 binary), Size of downloads: 0 KiB",
        ]
    );
    assert_eq!(stderr, "");
}

/// Of two instances of one version, the newer BUILD_TIME is selected (not
/// the higher build id), and its build id follows the version.
#[test]
fn newest_build_time_instance_is_selected_and_shows_its_build_id() {
    let tmp = root(
        &[("dev-libs/A-1", "")],
        &[
            "CPV: dev-libs/A-1\nBUILD_ID: 1\nBUILD_TIME: 2",
            "CPV: dev-libs/A-1\nBUILD_ID: 2\nBUILD_TIME: 1",
        ],
        &[],
        "FEATURES=\"binpkg-multi-instance\"\n",
    );
    let (stdout, _) = pretend(tmp.path(), &["-pv", "--usepkg", "dev-libs/A"]);
    assert_eq!(
        merge_lines(&stdout),
        [
            "[binary  N     ] dev-libs/A-1-1::test_repo  0 KiB",
            "Total: 1 package (1 new, 1 binary), Size of downloads: 0 KiB",
        ]
    );
}

/// binpkg_respect_use "auto": a binary package built without the flag the
/// ebuild's configuration enables is passed over and reported; with
/// --binpkg-respect-use=n it is selected and nothing is reported.
#[test]
fn binary_package_with_other_use_is_ignored_and_reported() {
    let tmp = root(
        &[("dev-libs/A-1", "IUSE=\"+foo\"\n")],
        &["CPV: dev-libs/A-1\nIUSE: +foo"],
        &[],
        "",
    );
    let (stdout, stderr) = pretend(tmp.path(), &["-pv", "--usepkg", "dev-libs/A"]);
    assert_eq!(
        merge_lines(&stdout),
        [
            "[ebuild  N     ] dev-libs/A-1::test_repo  USE=\"foo\" 0 KiB",
            "Total: 1 package (1 new), Size of downloads: 0 KiB",
        ]
    );
    assert_eq!(
        stderr,
        format!(
            "\n!!! The following binary packages have been ignored due to non matching USE:\n\n    =dev-libs/A-1 -foo # for {}/\n{IGNORED_USE_NOTE}",
            tmp.path().display()
        )
    );

    let (stdout, stderr) = pretend(
        tmp.path(),
        &["-pv", "--usepkg", "--binpkg-respect-use=n", "dev-libs/A"],
    );
    assert_eq!(
        merge_lines(&stdout),
        [
            "[binary  N     ] dev-libs/A-1::test_repo  USE=\"-foo\" 0 KiB",
            "Total: 1 package (1 new, 1 binary), Size of downloads: 0 KiB",
        ]
    );
    assert_eq!(stderr, "");
}

/// binpkg_changed_deps "auto": a binary package whose RDEPEND differs from
/// the ebuild's is passed over and reported; --binpkg-changed-deps=n
/// selects it and pulls in its own dependencies.
#[test]
fn binary_package_with_changed_deps_is_ignored_and_reported() {
    let tmp = root(
        &[
            ("dev-libs/A-1", "RDEPEND=\"dev-libs/B\"\n"),
            ("dev-libs/B-1", ""),
            ("dev-libs/C-1", ""),
        ],
        &["CPV: dev-libs/A-1\nRDEPEND: dev-libs/C"],
        &[],
        "",
    );
    let (stdout, stderr) = pretend(tmp.path(), &["-pv", "--usepkg", "dev-libs/A"]);
    assert_eq!(
        merge_lines(&stdout),
        [
            "[ebuild  N     ] dev-libs/B-1::test_repo  0 KiB",
            "[ebuild  N     ] dev-libs/A-1::test_repo  0 KiB",
            "Total: 2 packages (2 new), Size of downloads: 0 KiB",
        ]
    );
    assert_eq!(
        stderr,
        format!(
            "\n!!! The following binary packages have been ignored due to changed dependencies:\n\n     dev-libs/A-1::test_repo for {}/\n{IGNORED_DEPS_NOTE}",
            tmp.path().display()
        )
    );

    let (stdout, stderr) = pretend(
        tmp.path(),
        &["-pv", "--usepkg", "--binpkg-changed-deps=n", "dev-libs/A"],
    );
    assert_eq!(
        merge_lines(&stdout),
        [
            "[ebuild  N     ] dev-libs/C-1::test_repo  0 KiB",
            "[binary  N     ] dev-libs/A-1::test_repo  0 KiB",
            "Total: 2 packages (2 new, 1 binary), Size of downloads: 0 KiB",
        ]
    );
    assert_eq!(stderr, "");
}

/// `_changed_deps` (depgraph.py:3195-3260) reduces both dependency sets
/// with `use_reduce(..., uselist=pkg.use.enabled, token_class=Atom)`, which
/// evaluates each atom's conditional USE deps (dep/__init__.py:984-985,
/// Atom.evaluate_conditionals :2304-2331). So the ebuild's `C[x?,!y=]`
/// under the binary's USE=x equals its built `C[x,y]` and the binary is
/// selected, while a built `C` differs from the evaluated `C[x,y]` and the
/// binary is passed over for its changed deps.
#[test]
fn changed_deps_evaluates_conditional_use_deps_with_the_built_use() {
    let ebuilds = [
        (
            "dev-libs/A-1",
            "IUSE=\"+x y\"\nRDEPEND=\"dev-libs/C[x?,!y=]\"\n",
        ),
        ("dev-libs/C-1", "IUSE=\"+x +y\"\n"),
    ];
    let tmp = root(
        &ebuilds,
        &["CPV: dev-libs/A-1\nIUSE: +x y\nUSE: x\nRDEPEND: dev-libs/C[x,y]"],
        &[],
        "",
    );
    let (stdout, stderr) = pretend(tmp.path(), &["-p", "--usepkg", "dev-libs/A"]);
    assert_eq!(
        merge_lines(&stdout),
        [
            "[ebuild  N     ] dev-libs/C-1  USE=\"x y\" ",
            "[binary  N     ] dev-libs/A-1  USE=\"x -y\" ",
        ]
    );
    assert_eq!(stderr, "");

    let tmp = root(
        &ebuilds,
        &["CPV: dev-libs/A-1\nIUSE: +x y\nUSE: x\nRDEPEND: dev-libs/C"],
        &[],
        "",
    );
    let (stdout, _) = pretend(tmp.path(), &["-p", "--usepkg", "dev-libs/A"]);
    assert_eq!(
        merge_lines(&stdout),
        [
            "[ebuild  N     ] dev-libs/C-1  USE=\"x y\" ",
            "[ebuild  N     ] dev-libs/A-1  USE=\"x -y\" ",
        ]
    );
}

/// Under --usepkgonly the unsatisfied-dependency reports name binary
/// packages (depgraph.py:7016-7025, 7052-7061), the masked report lists a
/// binary package passed over for its changed deps as "changed deps"
/// (:6678-6685), and the similar-name search covers the bintree.
#[test]
fn usepkgonly_reports_name_binary_packages() {
    let tmp = root(
        &[
            ("dev-libs/A-1", "RDEPEND=\"dev-libs/B\"\n"),
            ("dev-libs/B-1", ""),
        ],
        &["CPV: dev-libs/A-1\nRDEPEND: dev-libs/C"],
        &[],
        "",
    );
    let (_, stderr) = pretend(tmp.path(), &["-p", "--usepkgonly", "dev-libs/B"]);
    assert_eq!(
        stderr,
        "\nemerge: there are no binary packages to satisfy \"dev-libs/B\".\n\nemerge: searching for similar names...\nemerge: Maybe you meant dev-libs/A?\n"
    );

    let (_, stderr) = pretend(
        tmp.path(),
        &[
            "-p",
            "--usepkgonly",
            "--binpkg-changed-deps=y",
            "dev-libs/A",
        ],
    );
    assert_eq!(
        stderr,
        "\n!!! All binary packages that could satisfy \"dev-libs/A\" have been masked.\n!!! One of the following masked packages is required to complete your request:\n- dev-libs/A-1::test_repo (masked by: changed deps)\n\nFor more information, see the MASKED PACKAGES section in the emerge\nman page or refer to the Gentoo Handbook.\n\n"
    );
}

/// --rebuilt-binaries does not make the depgraph selective
/// (create_depgraph_params.py:145-155), so an argument is reinstalled from
/// its binary package even when its BUILD_TIME matches the installed one
/// (the depgraph.py:8449-8487 shortcut does not apply).
#[test]
fn rebuilt_binaries_alone_reinstalls_an_argument() {
    let tmp = root(
        &[("dev-libs/A-1", "")],
        &["CPV: dev-libs/A-1\nBUILD_TIME: 1"],
        &[("dev-libs/A-1", "1")],
        "",
    );
    let (stdout, _) = pretend(
        tmp.path(),
        &["-p", "--usepkg", "--rebuilt-binaries", "dev-libs/A"],
    );
    assert_eq!(merge_lines(&stdout), ["[binary   R    ] dev-libs/A-1 "]);
}

/// A binary package whose `:=` dependency names a sub-slot nothing provides
/// is masked ("slot_operator_mask_built", `_slot_operator_unsatisfied_backtrack`,
/// depgraph.py:2896-2931 and backtracking.py:237-240) and the restart takes
/// the ebuild, counting one backtrack.
#[test]
fn binary_with_unsatisfied_built_slot_operator_dep_is_masked() {
    let tmp = root(
        &[
            ("dev-libs/icu-50", "SLOT=\"0/50\"\n"),
            ("net-libs/webkit-1", "RDEPEND=\"dev-libs/icu:=\"\n"),
        ],
        &["CPV: net-libs/webkit-1\nRDEPEND: dev-libs/icu:0/49="],
        &[("dev-libs/icu-50", "1")],
        "",
    );
    let (stdout, _) = pretend(tmp.path(), &["-p", "--usepkg", "net-libs/webkit"]);
    assert!(stdout.contains("(backtrack: 1/20)"), "{stdout}");
    assert_eq!(
        merge_lines(&stdout),
        ["[ebuild  N     ] net-libs/webkit-1 "]
    );
}

/// The masked-packages report walks the bintree after the porttree
/// (depgraph.py:6535-6556): under --usepkgonly only the binary package, with
/// its own KEYWORDS.
#[test]
fn usepkgonly_masked_report_lists_the_binary_package() {
    let tmp = root(
        &[("dev-libs/A-1", "")],
        &["CPV: dev-libs/A-1\nKEYWORDS: ~x86"],
        &[],
        "",
    );
    let (_, stderr) = pretend(tmp.path(), &["-p", "--usepkgonly", "dev-libs/A"]);
    assert_eq!(
        stderr,
        "\n!!! All binary packages that could satisfy \"dev-libs/A\" have been masked.\n!!! One of the following masked packages is required to complete your request:\n- dev-libs/A-1::test_repo (masked by: ~x86 keyword)\n\nFor more information, see the MASKED PACKAGES section in the emerge\nman page or refer to the Gentoo Handbook.\n\n"
    );
}

/// `missing_use` holds every package of every db the walk met
/// (depgraph.py:6623-6638): the ebuild, then the binary package of the same
/// cpv, each listed.
#[test]
fn missing_use_report_lists_the_ebuild_and_the_binary_package() {
    let tmp = root(
        &[
            ("dev-libs/A-1", "RDEPEND=\"dev-libs/B[foo]\"\n"),
            ("dev-libs/B-1", ""),
        ],
        &["CPV: dev-libs/B-1"],
        &[],
        "",
    );
    let (_, stderr) = pretend(tmp.path(), &["-p", "--usepkg", "dev-libs/A"]);
    assert_eq!(
        stderr,
        "\nemerge: there are no ebuilds built with USE flags to satisfy \"dev-libs/B[foo]\".\n!!! One of the following packages is required to complete your request:\n- dev-libs/B-1::test_repo (Missing IUSE: foo)\n- dev-libs/B-1::test_repo (Missing IUSE: foo)\n(dependency required by \"dev-libs/A-1::test_repo\" [ebuild])\n(dependency required by \"dev-libs/A\" [argument])\n"
    );
}

/// A binary package's build-time dependencies are pulled in only when the
/// bdeps param is "y" or "auto" (depgraph.py:4209-4221); --usepkg leaves it
/// unset (create_depgraph_params.py:97-103).
#[test]
fn binary_build_deps_follow_with_bdeps() {
    let tmp = root(
        &[
            ("dev-libs/A-1", "BDEPEND=\"dev-libs/B\"\n"),
            ("dev-libs/B-1", ""),
        ],
        &["CPV: dev-libs/A-1\nBDEPEND: dev-libs/B"],
        &[],
        "",
    );
    let (stdout, _) = pretend(tmp.path(), &["-p", "--usepkg", "dev-libs/A"]);
    assert_eq!(merge_lines(&stdout), ["[binary  N     ] dev-libs/A-1 "]);
    let (stdout, _) = pretend(
        tmp.path(),
        &["-p", "--usepkg", "--with-bdeps=y", "dev-libs/A"],
    );
    assert_eq!(
        merge_lines(&stdout),
        [
            "[ebuild  N     ] dev-libs/B-1 ",
            "[binary  N     ] dev-libs/A-1 "
        ]
    );
}

/// Under --usepkgonly there is no `myeb`: --newuse compares the installed
/// package with `config.setcpv(pkg)` of itself (depgraph.py:8302-8319), so it
/// is kept and, without --update, returned (`avoid_update`, :8503-8508)
/// rather than the binary package of another slot.
#[test]
fn usepkgonly_newuse_keeps_the_installed_argument() {
    let tmp = root(
        &[
            ("dev-libs/A-1", "IUSE=\"+foo\"\n"),
            ("dev-libs/A-2", "SLOT=\"1\"\nIUSE=\"bar\"\n"),
        ],
        &["CPV: dev-libs/A-2\nSLOT: 1\nIUSE: bar"],
        &[("dev-libs/A-1", "1")],
        "",
    );
    let pkg = tmp.path().join("var/db/pkg/dev-libs/A-1");
    write(&pkg.join("IUSE"), "+foo\n");
    write(&pkg.join("USE"), "foo\n");
    let (stdout, stderr) = pretend(
        tmp.path(),
        &["-p", "--usepkgonly", "--newuse", "dev-libs/A"],
    );
    assert_eq!(merge_lines(&stdout), Vec::<&str>::new());
    assert_eq!(stderr, "");
}

/// Bug 619626 (tests/resolver/test_autounmask_binpkg_use.py): autounmask
/// records `+foo` for the ebuild dev-libs/B-1, but the graph merges the
/// binary B-1 built with foo. `_have_autounmask_changes`
/// (depgraph.py:11887-11904) counts a `_needed_use_config_changes` entry only
/// `in digraph_nodes` (by Package identity; `_pkg_use_enabled` records only
/// unbuilt packages, :7707-7708), so `_resolve` (:5806-5819) succeeds and
/// still reports the change. When the binary lacks foo, the ebuild is merged
/// with the change and the resolution fails.
#[test]
fn use_change_of_an_ebuild_replaced_by_its_binary_does_not_fail() {
    let ebuilds = [
        (
            "dev-libs/A-1",
            "DEPEND=\"dev-libs/B[foo]\"\nRDEPEND=\"dev-libs/B[foo]\"\n",
        ),
        ("dev-libs/B-1", "IUSE=\"foo\"\n"),
    ];
    let a_binary = "CPV: dev-libs/A-1\nDEPEND: dev-libs/B[foo]\nRDEPEND: dev-libs/B[foo]";
    let resolve = |b_binary: &str| {
        let tmp = root(&ebuilds, &[a_binary, b_binary], &[], "");
        let session = Session::load(tmp.path(), tmp.path()).unwrap();
        let request = EmergeRequest::parse(["--usepkg", "dev-libs/A"]).unwrap();
        let state = session.resolve_with_autounmask_state(&request);
        let changes: Vec<String> = state
            .use_changes
            .iter()
            .map(|(cpv, flags)| format!("{cpv} {flags:?}"))
            .collect();
        (
            state.outcome.error.is_none(),
            state.outcome.mergelist,
            changes,
        )
    };

    let (success, mergelist, changes) = resolve("CPV: dev-libs/B-1\nIUSE: foo\nUSE: foo");
    assert!(success);
    assert_eq!(mergelist, ["dev-libs/B-1", "dev-libs/A-1"]);
    assert_eq!(changes, ["dev-libs/B-1 {\"foo\": true}"]);

    let (success, _, changes) = resolve("CPV: dev-libs/B-1\nIUSE: foo");
    assert!(!success);
    assert_eq!(changes, ["dev-libs/B-1 {\"foo\": true}"]);
}

/// A @world member with an installed package and no binary package is not
/// listed as missing under --usepkgonly (`and not usepkgonly`,
/// depgraph.py:5561-5575); its unsatisfied dependency is reported.
#[test]
fn usepkgonly_world_member_is_not_a_missing_argument() {
    let tmp = root(&[("dev-libs/A-1", "")], &[], &[("dev-libs/A-1", "1")], "");
    write(&tmp.path().join("var/lib/portage/world"), "dev-libs/A\n");
    let (_, stderr) = pretend(tmp.path(), &["-p", "--usepkgonly", "@world"]);
    assert_eq!(
        stderr,
        "\nemerge: there are no binary packages to satisfy \"dev-libs/A\".\n(dependency required by \"@selected\" [set])\n(dependency required by \"@world\" [argument])\n"
    );
}
