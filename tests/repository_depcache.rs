//! Portage's dependency cache (`PORTAGE_DEPCACHEDIR`).
//!
//! Portage keeps metadata regenerated for an ebuild that no current md5-cache
//! entry describes in `<depcachedir>/<repository location>/<cat>/<pf>`, in
//! `portage.cache.flat_hash.mtime_md5_database`'s format, and reads it back
//! before any evaluation when `template.database.validate_entry` accepts it
//! (`portdbapi._pull_valid_cache`, `research/portage/lib/portage/dbapi/porttree.py`).
//! diverge reads those entries and keeps its own, in the same format, under
//! `<depcachedir>/diverge/`.

use std::fs;
use std::path::{Path, PathBuf};

use diverge::dbapi::RootRole;
use diverge::manifest::checksum_str;
use diverge::repository::{DEFAULT_PORTAGE_TMPDIR, Repository};

const ECLASS: &str = "IUSE=\"+baz\"\nbar_src_compile() { :; }\nEXPORT_FUNCTIONS src_compile\n";
const EBUILD: &str = "EAPI=8\ninherit bar\nDESCRIPTION=\"A  test\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\nRDEPEND=\"dev-libs/x\n\tdev-libs/y\"\n";

fn write(path: &Path, contents: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn md5(contents: &str) -> String {
    checksum_str(contents.as_bytes(), "MD5").unwrap()
}

/// A repository without metadata/md5-cache and an existing cache directory;
/// returns (canonical repository root, depcachedir).
fn fixture(dir: &Path) -> (PathBuf, PathBuf) {
    let repo = dir.join("repo");
    write(&repo.join("profiles/repo_name"), "main\n");
    write(
        &repo.join("metadata/layout.conf"),
        "masters =\nthin-manifests = true\n",
    );
    write(&repo.join("eclass/bar.eclass"), ECLASS);
    write(&repo.join("app-misc/foo/foo-1.2.ebuild"), EBUILD);
    let depcache = dir.join("dep");
    fs::create_dir_all(&depcache).unwrap();
    (repo.canonicalize().unwrap(), depcache)
}

/// The entry Portage reads and writes.
fn entry_path(repo: &Path, depcache: &Path) -> PathBuf {
    depcache
        .join(repo.strip_prefix("/").unwrap())
        .join("app-misc/foo-1.2")
}

/// The entry diverge writes.
fn own_entry_path(repo: &Path, depcache: &Path) -> PathBuf {
    entry_path(repo, &depcache.join("diverge"))
}

/// The body Portage writes for [`EBUILD`]: sorted non-empty auxdbkeys without
/// INHERITED, `_eclasses_` as name/eclass dir/md5 triples, and `_md5_`.
fn portage_body(repo: &Path, description: &str) -> String {
    format!(
        "DEFINED_PHASES=compile\nDESCRIPTION={description}\nEAPI=8\nINHERIT=bar\nIUSE=+baz\n\
         KEYWORDS=amd64\nRDEPEND=dev-libs/x dev-libs/y\nSLOT=0\n\
         _eclasses_=bar\t{}\t{}\n_md5_={}\n",
        repo.join("eclass").display(),
        md5(ECLASS),
        md5(EBUILD),
    )
}

fn description(repo: &Path, depcache: &Path) -> String {
    let loaded = Repository::load_best_effort(
        repo,
        RootRole::Running,
        0,
        Path::new(DEFAULT_PORTAGE_TMPDIR),
        Some(depcache),
    )
    .unwrap();
    loaded
        .db
        .metadata("app-misc/foo-1.2")
        .and_then(|metadata| metadata.raw("DESCRIPTION"))
        .unwrap()
        .to_string()
}

#[test]
fn regenerated_metadata_is_written_in_portages_format() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, depcache) = fixture(dir.path());
    assert_eq!(description(&repo, &depcache), "A test");
    assert!(!entry_path(&repo, &depcache).exists());
    let entry = own_entry_path(&repo, &depcache);
    assert_eq!(
        fs::read_to_string(&entry).unwrap(),
        portage_body(&repo, "A test")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&entry).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o664);
    }
    // No temporary file is left next to the entry.
    let names = fs::read_dir(entry.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect::<Vec<_>>();
    assert_eq!(names, ["foo-1.2"]);
}

#[test]
fn a_valid_entry_replaces_evaluation() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, depcache) = fixture(dir.path());
    write(
        &own_entry_path(&repo, &depcache),
        &portage_body(&repo, "diverge's"),
    );
    assert_eq!(description(&repo, &depcache), "diverge's");
    // Portage's entry comes first, as the writable auxdb follows the
    // pregenerated cache in _pull_valid_cache.
    write(
        &entry_path(&repo, &depcache),
        &portage_body(&repo, "Portage's"),
    );
    assert_eq!(description(&repo, &depcache), "Portage's");
}

#[test]
fn a_changed_ebuild_invalidates_the_entry() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, depcache) = fixture(dir.path());
    for path in [
        entry_path(&repo, &depcache),
        own_entry_path(&repo, &depcache),
    ] {
        write(&path, &portage_body(&repo, "from the cache"));
    }
    let changed = EBUILD.replace("A  test", "changed");
    write(&repo.join("app-misc/foo/foo-1.2.ebuild"), &changed);
    assert_eq!(description(&repo, &depcache), "changed");
    // diverge's stale entry is replaced by the regenerated one.
    let body = fs::read_to_string(own_entry_path(&repo, &depcache)).unwrap();
    assert!(body.contains("DESCRIPTION=changed\n"), "{body}");
    assert!(
        body.ends_with(&format!("_md5_={}\n", md5(&changed))),
        "{body}"
    );
}

#[test]
fn a_changed_eclass_invalidates_the_entry() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, depcache) = fixture(dir.path());
    write(
        &entry_path(&repo, &depcache),
        &portage_body(&repo, "from the cache"),
    );
    write(
        &repo.join("eclass/bar.eclass"),
        &format!("{ECLASS}# edited\n"),
    );
    assert_eq!(description(&repo, &depcache), "A test");
}

#[test]
fn entries_portage_rejects_are_regenerated() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, depcache) = fixture(dir.path());
    let valid = portage_body(&repo, "from the cache");
    write(&entry_path(&repo, &depcache), &valid);
    assert_eq!(description(&repo, &depcache), "from the cache");
    for corrupt in [
        // flat_hash._parse_data: a line without '='.
        format!("garbage\n{valid}"),
        // reconstruct_eclasses: not a name/dir/md5 triple.
        valid.replace("_eclasses_=bar\t", "_eclasses_=bar\tonly-two\t"),
        // _pull_valid_cache skips entries for unsupported EAPIs.
        valid.replace("EAPI=8", "EAPI=unknown-eapi"),
        // __getitem__: an _mtime_ that int() cannot read.
        format!("{valid}_mtime_=yesterday\n"),
        // No md5 validation data.
        valid.replace(&format!("_md5_={}\n", md5(EBUILD)), ""),
    ] {
        write(&entry_path(&repo, &depcache), &corrupt);
        let _ = fs::remove_dir_all(depcache.join("diverge"));
        assert_eq!(description(&repo, &depcache), "A test", "{corrupt}");
    }
}

#[test]
fn an_unwritable_cache_keeps_metadata_in_memory() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let (repo, depcache) = fixture(dir.path());
    fs::set_permissions(&depcache, fs::Permissions::from_mode(0o555)).unwrap();
    // Root ignores the mode; there is nothing to check then.
    if fs::create_dir(depcache.join("probe")).is_ok() {
        return;
    }
    assert_eq!(description(&repo, &depcache), "A test");
    assert_eq!(fs::read_dir(&depcache).unwrap().count(), 0);
    fs::set_permissions(&depcache, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn a_symlink_in_the_cache_does_not_lead_writes_outside_it() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, depcache) = fixture(dir.path());
    let outside = dir.path().join("outside");
    fs::create_dir(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, depcache.join("diverge")).unwrap();
    assert_eq!(description(&repo, &depcache), "A test");
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
}

#[test]
fn no_cache_is_written_without_a_cache_directory() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, depcache) = fixture(dir.path());
    fs::remove_dir(&depcache).unwrap();
    assert_eq!(description(&repo, &depcache), "A test");
    assert!(!depcache.exists());
}

/// Runs upstream Portage's `aux_get` for `app-misc/foo-1.2`, which writes its
/// depcache entry. `None` when Portage cannot run here.
fn portage_writes_entry(dir: &Path, repo: &Path, depcache: &Path) -> Option<()> {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let lib = manifest.join("research/portage/lib");
    if !lib.is_dir() {
        eprintln!("depcache: research/portage reference checkout absent; skipping");
        return None;
    }
    let prefix = dir.join("prefix");
    fs::create_dir_all(&prefix).unwrap();
    let user = std::env::var("USER").unwrap_or_else(|_| "portage".to_string());
    let output = std::process::Command::new("python3")
        .arg("-c")
        .arg(
            "import portage\n\
             db = portage.db[portage.root]['porttree'].dbapi\n\
             db.aux_get('app-misc/foo-1.2', ['SLOT'], myrepo='main')\n",
        )
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", dir)
        .env("PYTHONPATH", lib)
        .env("PORTAGE_OVERRIDE_EPREFIX", &prefix)
        .env(
            "PORTAGE_REPOSITORIES",
            format!(
                "[DEFAULT]\nmain-repo = main\n[main]\nlocation = {}\n",
                repo.display()
            ),
        )
        .env("PORTAGE_DEPCACHEDIR", depcache)
        .env("PORTAGE_USERNAME", &user)
        .env("PORTAGE_GRPNAME", &user)
        .output()
        .ok()?;
    if !output.status.success() {
        eprintln!(
            "depcache: Portage unavailable, skipping\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return None;
    }
    Some(())
}

#[test]
fn entries_portage_writes_are_read_and_matched_byte_for_byte() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, depcache) = fixture(dir.path());
    if portage_writes_entry(dir.path(), &repo, &depcache).is_none() {
        return;
    }
    let entry = entry_path(&repo, &depcache);
    let written_by_portage = fs::read_to_string(&entry).unwrap();
    assert_eq!(written_by_portage, portage_body(&repo, "A test"));

    // diverge reads Portage's entry instead of regenerating (a regenerated
    // entry would be renamed over it, giving the path a new inode).
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let inode = fs::metadata(&entry).unwrap().ino();
        assert_eq!(description(&repo, &depcache), "A test");
        assert_eq!(fs::metadata(&entry).unwrap().ino(), inode);
    }

    // And regenerating writes exactly what Portage wrote.
    fs::remove_file(&entry).unwrap();
    assert_eq!(description(&repo, &depcache), "A test");
    assert_eq!(
        fs::read_to_string(own_entry_path(&repo, &depcache)).unwrap(),
        written_by_portage
    );
}
