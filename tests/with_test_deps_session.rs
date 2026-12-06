use std::fs;
use std::path::Path;

fn write(path: &Path, c: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, c).unwrap();
}

fn repo_with_test_dependencies(root: &Path) {
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    write(
        &repo.join("app-misc/leaf/leaf-1.ebuild"),
        "EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\nIUSE=\"test\"\nRDEPEND=\"app-misc/runtime test? ( app-misc/testdep )\"\n",
    );
    write(
        &repo.join("app-misc/runtime/runtime-1.ebuild"),
        "EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\nIUSE=\"test\"\nRDEPEND=\"test? ( app-misc/transitive-test )\"\n",
    );
    write(
        &repo.join("app-misc/testdep/testdep-1.ebuild"),
        "EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\n",
    );
    write(
        &repo.join("app-misc/transitive-test/transitive-test-1.ebuild"),
        "EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\n",
    );
    write(
        &repo.join("metadata/md5-cache/app-misc/leaf-1"),
        "EAPI=7\nSLOT=0\nKEYWORDS=amd64\nIUSE=test\nRDEPEND=app-misc/runtime test? ( app-misc/testdep )\n",
    );
    write(
        &repo.join("metadata/md5-cache/app-misc/runtime-1"),
        "EAPI=7\nSLOT=0\nKEYWORDS=amd64\nIUSE=test\nRDEPEND=test? ( app-misc/transitive-test )\n",
    );
    write(
        &repo.join("metadata/md5-cache/app-misc/testdep-1"),
        "EAPI=7\nSLOT=0\nKEYWORDS=amd64\n",
    );
    write(
        &repo.join("metadata/md5-cache/app-misc/transitive-test-1"),
        "EAPI=7\nSLOT=0\nKEYWORDS=amd64\n",
    );
    write(
        &root.join("etc/portage/repos.conf"),
        &format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\n",
    );
}

#[test]
fn with_test_deps_fetchonly_includes_argument_package_test_dependencies() {
    let dir = tempfile::tempdir().unwrap();
    repo_with_test_dependencies(dir.path());
    let session = diverge::session::Session::load(dir.path(), dir.path()).unwrap();
    let request = diverge::parse(["--fetchonly", "--with-test-deps=y", "app-misc/leaf"]).unwrap();

    let report = session.dispatch(&request);

    assert!(!report.contains("not yet wired"), "report: {report}");
    assert!(
        report.contains(">>> Fetched app-misc/runtime-1."),
        "report: {report}"
    );
    assert!(
        report.contains(">>> Fetched app-misc/testdep-1."),
        "report: {report}"
    );
    assert!(
        report.contains(">>> Fetched app-misc/leaf-1."),
        "report: {report}"
    );
    assert!(
        !report.contains("app-misc/transitive-test-1"),
        "report: {report}"
    );
}

#[test]
fn default_fetchonly_does_not_include_disabled_test_dependencies() {
    let dir = tempfile::tempdir().unwrap();
    repo_with_test_dependencies(dir.path());
    let session = diverge::session::Session::load(dir.path(), dir.path()).unwrap();
    let request = diverge::parse(["--fetchonly", "app-misc/leaf"]).unwrap();

    let outcome = session.resolve(&request);

    assert_eq!(
        outcome.mergelist,
        vec!["app-misc/runtime-1", "app-misc/leaf-1"]
    );
}
