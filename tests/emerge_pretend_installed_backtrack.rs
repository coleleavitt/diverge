//! Backtracking through installed packages, as `emerge --pretend` reports it.
//!
//! Portage's `_backtrack_depgraph` (`_emerge/depgraph.py`) masks Package
//! *instances*: an unsatisfied dependency of an installed (nomerge) package
//! records "missing dependency" backtrack info for that installed instance
//! (`_add_dep`), the next run selects the ebuild of the same version, and a
//! failure there masks the ebuild in a further step
//! (`Backtracker._feedback_missing_dep`). When every run fails,
//! `get_best_run` reruns the root, so its failure is shown, naming the
//! installed parent `[installed]` (`_show_unsatisfied_dep`). The installed
//! packages the depgraph sees are `FakeVartree._sync`'s: one per slot, the
//! highest COUNTER. Each case was checked against emerge.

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
        &root.join("var/db/repos/gentoo/profiles/categories"),
        "dev-libs\nmedia-libs\nsys-apps\n",
    );
    write(
        &root.join("etc/portage/repos.conf"),
        &format!(
            "[gentoo]\nlocation = {}\n",
            root.join("var/db/repos/gentoo").display()
        ),
    );
}

/// An ebuild with the given metadata lines (`KEY="value"`).
fn ebuild(root: &Path, cpv: &str, lines: &[(&str, &str)]) {
    let (cp, ver) = cpv.rsplit_once('-').unwrap();
    let (cp, ver) = if ver.starts_with('r') {
        let (cp2, v2) = cp.rsplit_once('-').unwrap();
        (cp2, format!("{v2}-{ver}"))
    } else {
        (cp, ver.to_string())
    };
    let pkg = cp.rsplit_once('/').unwrap().1;
    // EAPI is set first, as in any ebuild (the lines start with it).
    let mut text = String::new();
    for (key, value) in lines {
        text.push_str(&format!("{key}=\"{value}\"\n"));
    }
    if !lines.iter().any(|(key, _)| *key == "SLOT") {
        text.push_str("SLOT=\"0\"\n");
    }
    text.push_str("KEYWORDS=\"amd64\"\n");
    write(
        &root
            .join("var/db/repos/gentoo")
            .join(cp)
            .join(format!("{pkg}-{ver}.ebuild")),
        &text,
    );
}

/// An installed package: its vdb entry, with the given files.
fn installed(root: &Path, cpv: &str, files: &[(&str, &str)]) {
    let dir = root.join("var/db/pkg").join(cpv);
    let has = |name: &str| files.iter().any(|(key, _)| *key == name);
    for (key, value) in files {
        write(&dir.join(key), &format!("{value}\n"));
    }
    if !has("SLOT") {
        write(&dir.join("SLOT"), "0\n");
    }
    if !has("repository") {
        write(&dir.join("repository"), "gentoo\n");
    }
    if !has("KEYWORDS") {
        write(&dir.join("KEYWORDS"), "amd64\n");
    }
    write(&dir.join("CONTENTS"), "");
    write(&dir.join("BUILD_TIME"), "0\n");
    let pf = cpv.rsplit_once('/').unwrap().1;
    let ebuild: String = files
        .iter()
        .map(|(key, value)| format!("{key}=\"{value}\"\n"))
        .collect();
    write(&dir.join(format!("{pf}.ebuild")), &ebuild);
}

fn normalize_timing(stdout: &str) -> String {
    let Some(start) = stdout.find("took ") else {
        return stdout.to_string();
    };
    let rest = &stdout[start + 5..];
    let end = rest.find(" s ").unwrap();
    format!("{}took ?{}", &stdout[..start], &rest[end..])
}

fn streams(root: &Path, args: &[&str]) -> (String, String) {
    let session = Session::load(root, root).unwrap();
    let (stdout, stderr) =
        session.pretend_streams(&EmergeRequest::parse(args.iter().copied()).unwrap());
    (normalize_timing(&stdout), stderr)
}

fn backtracks(stdout: &str) -> &str {
    let start = stdout.find("(backtrack: ").expect(stdout) + "(backtrack: ".len();
    let end = stdout[start..].find('/').unwrap();
    &stdout[start..start + end]
}

#[test]
fn installed_parent_and_its_ebuild_are_masked_in_separate_steps() {
    // _add_dep: the installed libpng-1's `<glib-2` is missing, so the
    // installed instance is masked; the ebuild of libpng-1 fails the same
    // way and is masked next: two backtracks, then get_best_run shows the
    // root run's failure with the installed parent.
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(
        dir.path(),
        "media-libs/libpng-1",
        &[
            ("EAPI", "7"),
            ("IUSE", "doc"),
            ("RDEPEND", "<media-libs/glib-2"),
        ],
    );
    ebuild(dir.path(), "media-libs/glib-2-r1", &[("EAPI", "7")]);
    installed(
        dir.path(),
        "media-libs/libpng-1",
        &[
            ("EAPI", "7"),
            ("IUSE", "doc"),
            ("USE", "doc"),
            ("RDEPEND", "<media-libs/glib-2"),
            ("COUNTER", "1"),
        ],
    );
    installed(
        dir.path(),
        "media-libs/glib-2-r1",
        &[("EAPI", "7"), ("COUNTER", "2")],
    );

    let (stdout, stderr) = streams(
        dir.path(),
        &["-p", "--deep", "--update", "media-libs/libpng"],
    );
    assert_eq!(backtracks(&stdout), "2", "{stdout}");
    assert!(
        stderr.contains(
            "emerge: there are no ebuilds to satisfy \"<media-libs/glib-2\".\n\
             (dependency required by \"media-libs/libpng-1::gentoo\" [installed])\n\
             (dependency required by \"media-libs/libpng\" [argument])\n"
        ),
        "{stderr}"
    );
}

#[test]
fn changed_use_compares_the_installed_package_of_the_same_slot() {
    // _select_pkg_highest_available_imp compares the ebuild with the
    // installed package of its slot: the installed libpng-1 (slot 0, USE
    // doc) does not make libpng-2-r1 (slot 1) a --changed-use reinstall, so
    // the installed libpng-2-r1 is selected first and its dynamic PDEPEND
    // fails: three backtracks (installed 2-r1, ebuild 2-r1, installed 1).
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(
        dir.path(),
        "media-libs/libpng-2-r1",
        &[
            ("EAPI", "8"),
            ("SLOT", "1/2"),
            ("PDEPEND", "=media-libs/glib-1"),
        ],
    );
    installed(
        dir.path(),
        "media-libs/libpng-1",
        &[
            ("EAPI", "7"),
            ("IUSE", "doc"),
            ("USE", "doc"),
            (
                "RDEPEND",
                "<media-libs/glib-2 doc? ( <media-libs/glib-1.5 )",
            ),
            ("COUNTER", "1"),
        ],
    );
    installed(
        dir.path(),
        "media-libs/libpng-2-r1",
        &[("EAPI", "8"), ("SLOT", "1/2"), ("COUNTER", "2")],
    );

    let (stdout, stderr) = streams(
        dir.path(),
        &["-p", "--deep", "--changed-use", "media-libs/libpng"],
    );
    assert_eq!(backtracks(&stdout), "3", "{stdout}");
    assert!(
        stderr.contains(
            "emerge: there are no ebuilds to satisfy \"=media-libs/glib-1\".\n\
             (dependency required by \"media-libs/libpng-2-r1::gentoo\" [installed])\n"
        ),
        "{stderr}"
    );
}

#[test]
fn selective_deep_traverses_the_installed_argument() {
    // With --selective the installed foo-1 is kept, but --deep still adds
    // its (dynamic) dependencies: the ebuild's RDEPEND is missing.
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(
        dir.path(),
        "sys-apps/foo-1",
        &[
            ("EAPI", "8"),
            ("SLOT", "2/1"),
            ("RDEPEND", "dev-libs/core:0"),
        ],
    );
    installed(
        dir.path(),
        "sys-apps/foo-1",
        &[("EAPI", "8"), ("SLOT", "2/1"), ("COUNTER", "1")],
    );

    let (stdout, stderr) = streams(dir.path(), &["-p", "--deep", "--selective", "sys-apps/foo"]);
    assert_eq!(backtracks(&stdout), "2", "{stdout}");
    assert!(
        stderr.contains("(dependency required by \"sys-apps/foo-1::gentoo\" [installed])"),
        "{stderr}"
    );
    // Without --deep the installed argument's dependencies are not added.
    let (stdout, stderr) = streams(dir.path(), &["-p", "--selective", "sys-apps/foo"]);
    assert_eq!(backtracks(&stdout), "0", "{stdout}");
    assert!(!stderr.contains("no ebuilds to satisfy"), "{stderr}");
}

#[test]
fn two_installed_versions_in_one_slot_keep_the_highest_counter() {
    // FakeVartree._sync keeps one installed package per slot atom, the one
    // with the highest COUNTER: here libpng-1, whose dependencies are met,
    // so the installed libpng-2-r1 (and its missing PDEPEND) is not seen.
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(
        dir.path(),
        "media-libs/libpng-2-r1",
        &[("EAPI", "8"), ("PDEPEND", "=media-libs/glib-1")],
    );
    installed(
        dir.path(),
        "media-libs/libpng-1",
        &[
            ("EAPI", "7"),
            ("IUSE", "doc"),
            ("USE", "doc"),
            ("COUNTER", "2"),
        ],
    );
    installed(
        dir.path(),
        "media-libs/libpng-2-r1",
        &[("EAPI", "8"), ("COUNTER", "1")],
    );

    let (stdout, stderr) = streams(
        dir.path(),
        &["-p", "--deep", "--changed-use", "media-libs/libpng"],
    );
    // Portage: the ebuild libpng-2-r1 fails on its PDEPEND and is masked
    // (one backtrack), then the installed libpng-1 is kept and the
    // resolution succeeds. The installed libpng-2-r1 is never seen.
    assert_eq!(backtracks(&stdout), "1", "{stdout}");
    assert!(!stderr.contains("[installed]"), "{stderr}");
    assert!(!stdout.contains("[ebuild"), "{stdout}");
}

#[test]
fn an_update_masked_for_a_missing_dependency_is_reported_as_skipped() {
    // depgraph._show_missed_update_unsatisfied_dep: --update selects foo-3,
    // whose DEPEND is missing; the backtracker masks it, the next run keeps
    // the installed foo-2 and succeeds, and display_problems reports the
    // skipped update. Output checked against emerge.
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(dir.path(), "dev-libs/foo-2", &[("EAPI", "8")]);
    ebuild(
        dir.path(),
        "dev-libs/foo-3",
        &[("EAPI", "8"), ("DEPEND", "dev-libs/missing")],
    );
    installed(
        dir.path(),
        "dev-libs/foo-2",
        &[("EAPI", "8"), ("COUNTER", "1")],
    );

    let skipped = |kind: &str| {
        format!(
            "\n!!! The following update has been skipped due to unsatisfied dependencies:\n\n\
             dev-libs/foo:0\n\n\
             \x20 selected: (dev-libs/foo-2:0/0::gentoo, installed)\n\
             \x20 skipped: (dev-libs/foo-3:0/0::gentoo, {kind}) (see unsatisfied dependency below)\n\n\
             emerge: there are no ebuilds to satisfy \"dev-libs/missing\".\n\
             (dependency required by \"dev-libs/foo-3::gentoo\" [ebuild])\n\n"
        )
    };
    let (stdout, stderr) = streams(dir.path(), &["-p", "--update", "dev-libs/foo"]);
    assert_eq!(backtracks(&stdout), "1", "{stdout}");
    assert_eq!(stderr, skipped("ebuild scheduled for merge"));

    // An --onlydeps argument is a nomerge node: Package.__str__ shows only
    // its type.
    let (_, stderr) = streams(
        dir.path(),
        &["-p", "--update", "--onlydeps", "dev-libs/foo"],
    );
    assert_eq!(stderr, skipped("ebuild"));

    // _show_missed_update drops it under --quiet.
    let (_, stderr) = streams(dir.path(), &["-p", "--quiet", "--update", "dev-libs/foo"]);
    assert_eq!(stderr, "");
}

#[test]
fn a_missing_argument_fails_before_any_dependency() {
    // depgraph._resolve selects every argument before _create_graph adds a
    // dependency: the missing app-misc/gone is reported, without a
    // backtrack for app-misc/a's missing dependency.
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    write(
        &dir.path().join("var/db/repos/gentoo/profiles/categories"),
        "app-misc\n",
    );
    ebuild(
        dir.path(),
        "app-misc/a-1",
        &[("EAPI", "8"), ("RDEPEND", "app-misc/missing")],
    );

    let (stdout, stderr) = streams(dir.path(), &["-p", "app-misc/a", "app-misc/gone"]);
    assert_eq!(backtracks(&stdout), "0", "{stdout}");
    assert!(
        stderr.starts_with("\nemerge: there are no ebuilds to satisfy \"app-misc/gone\".\n"),
        "{stderr}"
    );
}
