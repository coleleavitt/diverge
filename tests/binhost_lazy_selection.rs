//! Binary packages under `--usepkg` are looked at per package, as the
//! depgraph asks for them, and the bintree is read once per run.
//!
//! Portage's depgraph asks the bintree's dbapi for the instances of the
//! atom it selects (`_iter_match_pkgs`, `_emerge/depgraph.py`:7375-7457)
//! and checks each one there (`_wrapped_select_pkg_highest_available_imp`,
//! :8263-8349), recording the ones it passes over in `ignored_binaries`; a
//! package the resolution never visits is never looked at. `run_action`
//! populates the bintree once (`_emerge/actions.py`:4023-4029) and the
//! bindbapi does not populate a populated tree again
//! (`portage/dbapi/bintree.py`:164-186).

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{fs, thread};

use diverge::dbapi::{
    DbKind,
    LazyCandidate,
    PackageCandidate,
    PackageDb,
    PackageIdentity,
    PackageMetadata,
    RootRole,
};
use diverge::depgraph::{
    BinaryPackageCandidate,
    BinarySelectionMode,
    BinarySelectionPolicy,
    IgnoredBinaryReason,
    ResolveParams,
    Resolver,
};

fn ebuild(iuse: &[&str]) -> PackageMetadata {
    PackageMetadata {
        slot: Some("0".to_string()),
        eapi: Some("8".to_string()),
        iuse: iuse.iter().map(|flag| (*flag).to_string()).collect(),
        keywords: vec!["x86".to_string()],
        ..PackageMetadata::default()
    }
}

fn built(iuse: &[&str], use_enabled: &[&str]) -> PackageMetadata {
    let mut metadata = ebuild(iuse);
    metadata.use_enabled = use_enabled.iter().map(|flag| (*flag).to_string()).collect();
    metadata
}

/// Every package has a binary built with USE the configuration does not
/// enable, so the selection passes each one over ("respect_use"). Only the
/// packages the resolution visits are reported.
#[test]
fn only_the_visited_packages_have_their_binaries_checked() {
    let mut available = PackageDb::new();
    available.insert("app-misc/A-1", ebuild(&["foo"]));
    available.insert("app-misc/unrelated-1", ebuild(&["foo"]));
    let binaries = vec![
        BinaryPackageCandidate::new("app-misc/A-1", built(&["foo"], &["foo"])),
        BinaryPackageCandidate::new("app-misc/unrelated-1", built(&["foo"], &["foo"])),
    ];
    let params = ResolveParams::default()
        .with_arch("x86")
        .with_accept_keywords(["x86"])
        .with_binary_policy(BinarySelectionPolicy::new(
            BinarySelectionMode::Prefer,
            binaries,
        ));
    let installed = PackageDb::new();
    let outcome = Resolver::new(&available, &installed, params).resolve_plan(&["app-misc/A"]);

    assert!(outcome.outcome.is_success(), "{:?}", outcome.outcome.error);
    let ignored: Vec<(&str, &IgnoredBinaryReason)> = outcome
        .ignored_binaries
        .iter()
        .map(|ignored| (ignored.cpv.as_str(), &ignored.reason))
        .collect();
    assert_eq!(
        ignored,
        [(
            "app-misc/A-1",
            &IgnoredBinaryReason::RespectUse(["foo".to_string()].into())
        )]
    );
}

fn binary_identity(cpv: &str) -> PackageIdentity {
    PackageIdentity::new(cpv, "test", RootRole::Running, DbKind::Binary)
}

fn optional(cpv: &str, exists: bool, loads: &Arc<AtomicUsize>) -> LazyCandidate {
    let identity = binary_identity(cpv);
    let loaded = identity.clone();
    let loads = Arc::clone(loads);
    LazyCandidate::optional(identity, 0, move || {
        loads.fetch_add(1, Ordering::SeqCst);
        let mut metadata = built(&[], &[]);
        metadata.slot = Some("1".to_string());
        exists.then(|| Arc::new(PackageCandidate::new(loaded.clone(), metadata, 0)))
    })
}

/// An optional entry is decided when its package is first queried: one
/// that exists is shown ahead of the ebuild, one that does not leaves the
/// ebuild shown, and another package's entry is not decided at all.
#[test]
fn optional_entries_are_decided_per_package_on_first_query() {
    let loads = Arc::new(AtomicUsize::new(0));
    let mut db = PackageDb::new();
    db.insert("app-misc/A-1", ebuild(&[]));
    db.insert("app-misc/B-1", ebuild(&[]));
    db.insert_lazy(optional("app-misc/A-1", true, &loads));
    db.insert_lazy(optional("app-misc/B-1", false, &loads));
    db.insert_lazy(optional("app-misc/C-1", false, &loads));
    for cpv in ["app-misc/A-1", "app-misc/B-1", "app-misc/C-1"] {
        db.prefer_first_present(vec![binary_identity(cpv)]);
    }

    let atom = diverge::atom::Atom::parse("app-misc/A").unwrap();
    assert_eq!(db.match_atom(&atom), ["app-misc/A-1"]);
    assert_eq!(loads.load(Ordering::SeqCst), 1);
    assert_eq!(
        db.metadata("app-misc/A-1")
            .and_then(|metadata| metadata.slot.as_deref()),
        Some("1")
    );

    assert_eq!(
        db.metadata("app-misc/B-1")
            .and_then(|metadata| metadata.slot.as_deref()),
        Some("0")
    );
    assert_eq!(db.candidates_for_cpv("app-misc/B-1").len(), 1);
    assert_eq!(loads.load(Ordering::SeqCst), 2);

    assert_eq!(db.cpv_all(), ["app-misc/A-1", "app-misc/B-1"]);
    assert_eq!(loads.load(Ordering::SeqCst), 3);
}

/// One `emerge -p --getbinpkg` run asks the binhost for its index once,
/// however many times the resolution and the display read the bintree.
#[test]
fn one_run_reads_the_binhost_index_once() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let repo = root.join("var/db/repos/test");
    write(&repo.join("profiles/repo_name"), "test\n");
    write(
        &repo.join("app-misc/hello/hello-1.ebuild"),
        "EAPI=\"8\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\n",
    );
    write(
        &root.join("etc/portage/repos.conf"),
        &format!("[test]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.join("etc/portage/make.profile/make.defaults"),
        "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\n",
    );
    write(&root.join("etc/portage/make.conf"), "");
    let requests = Arc::new(AtomicUsize::new(0));
    let index = gzip(
        b"VERSION: 0\nTIMESTAMP: 1710000000\nPACKAGES: 1\n\n\
          CPV: app-misc/hello-1\nEAPI: 8\nSLOT: 0\nKEYWORDS: amd64\nrepository: test\n\
          PATH: app-misc/hello-1.gpkg.tar\nSIZE: 1\n\n",
    );
    let uri = serve(index, Arc::clone(&requests));
    write(
        &root.join("etc/portage/binrepos.conf"),
        &format!("[binhost]\nsync-uri = {uri}\n"),
    );

    let out = Command::new(env!("CARGO_BIN_EXE_diverge"))
        .args(["-p", "--getbinpkg", "app-misc/hello"])
        .env("PORTAGE_CONFIGROOT", root)
        .env("ROOT", root)
        .env("NOCOLOR", "true")
        .output()
        .expect("spawn diverge");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stdout.contains("[binary  N g   ] app-misc/hello-1 "),
        "{stdout}\n{stderr}"
    );
    assert_eq!(requests.load(Ordering::SeqCst), 1);
}

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn gzip(input: &[u8]) -> Vec<u8> {
    let mut child = Command::new("gzip")
        .args(["-n", "-c"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    output.stdout
}

/// Serves `index` as Packages.gz to every request, counting them.
fn serve(index: Vec<u8>, requests: Arc<AtomicUsize>) -> String {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = listener.local_addr().unwrap();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut request = Vec::new();
            let mut byte = [0];
            while !request.ends_with(b"\r\n\r\n") {
                if stream.read_exact(&mut byte).is_err() {
                    break;
                }
                request.push(byte[0]);
            }
            let request = String::from_utf8_lossy(&request);
            let path = request.split_whitespace().nth(1).unwrap_or_default();
            if path.ends_with("/Packages.gz") {
                requests.fetch_add(1, Ordering::SeqCst);
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    index.len()
                );
                let _ = stream.write_all(&index);
            } else {
                let _ = write!(
                    stream,
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
            }
        }
    });
    format!("http://{address}/binhost")
}
