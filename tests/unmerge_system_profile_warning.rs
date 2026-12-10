//! `_unmerge_display`'s "is part of your system profile" warning
//! (research/portage/lib/_emerge/unmerge.py:75-101 build `syslist` and
//! `sys_virt_map` from `sets["system"]` through `expand_new_virt`;
//! :501-521 write the warning on stderr, level WARNING, noiselevel -1, for
//! an entry with nothing protected or omitted whose cp is in `syslist`).
//! Expected text measured against legacy Portage with local_check.

use std::path::Path;

use diverge::cli::EmergeRequest;
use diverge::dbapi::PackageMetadata;
use diverge::session::Session;

fn write(path: &Path, contents: &str) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
    std::fs::write(path, contents).expect("write fixture");
}

fn record(root: &Path, cpv: &str, slot: &str, rdepend: &str) {
    diverge::vardb::record_install(
        &diverge::vardb::vdb_path(root),
        cpv,
        &PackageMetadata {
            slot: Some(slot.into()),
            eapi: Some("8".into()),
            ..Default::default()
        },
        &[],
    )
    .expect("record install");
    if !rdepend.is_empty() {
        write(
            &diverge::vardb::vdb_path(root).join(cpv).join("RDEPEND"),
            &format!("{rdepend}\n"),
        );
    }
}

fn fixture(packages: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    write(&root.join("etc/portage/make.conf"), "ARCH=\"x86\"\n");
    write(&root.join("etc/portage/make.profile/packages"), packages);
    write(&root.join("etc/portage/make.profile/eapi"), "5\n");
    record(root, "app-misc/foo-1", "0", "");
    record(root, "virtual/bar-1", "0", "app-misc/foo");
    record(root, "dev-libs/z-1", "0", "");
    record(root, "dev-libs/z-2", "2", "");
    dir
}

fn stderr_of(packages: &str, args: &[&str]) -> String {
    let dir = fixture(packages);
    let session = Session::load(dir.path(), dir.path()).expect("session");
    let request = EmergeRequest::parse(args.iter().copied()).expect("request");
    session.dispatch_streams_status(&request).1
}

const WARNED: &str = "\n\n!!! 'app-misc/foo' is part of your system profile.\n\
                      !!! Unmerging it may be damaging to your system.\n\n";

/// unmerge.py:501-510: a plain @system atom's cp, nothing protected or
/// omitted.
#[test]
fn a_system_package_with_nothing_kept_is_warned_about() {
    let stderr = stderr_of(
        "*app-misc/foo\n",
        &["--pretend", "--unmerge", "app-misc/foo"],
    );
    assert!(stderr.ends_with(WARNED), "{stderr}");
}

/// unmerge.py:81-82, :502-506: a new-style virtual of @system expanded by
/// expand_new_virt names the virtual after the cp.
#[test]
fn a_cp_reached_through_a_system_virtual_names_the_virtual() {
    let stderr = stderr_of(
        "*virtual/bar\n",
        &["--pretend", "--unmerge", "=app-misc/foo-1"],
    );
    assert!(
        stderr.ends_with(
            "\n\n!!! 'app-misc/foo' (virtual/bar) is part of your system profile.\n\
             !!! Unmerging it may be damaging to your system.\n\n"
        ),
        "{stderr}"
    );
}

/// unmerge.py:501: an omitted version of the cp (another installed slot)
/// suppresses the warning; noiselevel -1 keeps it under --quiet.
#[test]
fn an_omitted_version_suppresses_it_and_quiet_keeps_it() {
    let omitted = stderr_of(
        "*app-misc/foo\n*dev-libs/z\n",
        &["--pretend", "--unmerge", "--quiet", "dev-libs/z:2"],
    );
    assert!(!omitted.contains("system profile"), "{omitted}");
    let quiet = stderr_of(
        "*app-misc/foo\n",
        &["--pretend", "--unmerge", "--quiet", "app-misc/foo"],
    );
    assert_eq!(quiet, WARNED);
}

/// A package outside @system gets no warning.
#[test]
fn a_package_outside_the_system_set_is_not_warned_about() {
    let stderr = stderr_of("*dev-libs/z\n", &["--pretend", "--unmerge", "app-misc/foo"]);
    assert!(!stderr.contains("system profile"), "{stderr}");
}
