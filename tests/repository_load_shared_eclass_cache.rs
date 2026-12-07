//! A repository load shares one eclass lookup and hashes each eclass once
//! (Portage's `eclass_cache.cache` per repository), while every md5-cache
//! entry is still validated on its own and packages keep their listing order.
//!
//! References:
//! - `research/portage/lib/portage/eclass_cache.py`
//! - `research/portage/lib/portage/cache/template.py` (`validate_entry`)
//! - `research/portage/lib/portage/dbapi/porttree.py` (`_pull_valid_cache`)

use std::fs;
use std::path::Path;

use diverge::repository::{Repository, regen_md5_cache};

fn write(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
    fs::write(path, body).expect("write fixture");
}

fn replace_line(path: &Path, key: &str, value: &str) {
    let text = fs::read_to_string(path).expect("read cache");
    let body = text
        .lines()
        .map(|line| {
            if line.starts_with(&format!("{key}=")) {
                format!("{key}={value}")
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(path, body + "\n").expect("write cache");
}

#[test]
fn shared_eclass_digest_still_validates_each_cache_entry() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    write(&root.join("profiles/repo_name"), "shared_repo\n");
    write(
        &root.join("eclass/common.eclass"),
        "DEPEND=\"sys-apps/common\"\n",
    );
    let count = 120;
    for index in 0..count {
        write(
            &root.join(format!("cat-{}/pkg{index}/pkg{index}-1.ebuild", index % 7)),
            "EAPI=8\ninherit common\nSLOT=0\nKEYWORDS=amd64\n",
        );
    }
    assert_eq!(regen_md5_cache(root).expect("regen"), count);

    // A current entry is trusted as written; one whose eclass digest is stale
    // is evaluated again from the ebuild, even after the shared digest of the
    // same eclass was computed for its siblings.
    for index in 0..count {
        let entry = root.join(format!("metadata/md5-cache/cat-{}/pkg{index}-1", index % 7));
        replace_line(&entry, "DEPEND", &format!("sys-apps/cached-{index}"));
        if index == 61 {
            replace_line(
                &entry,
                "_eclasses_",
                "common\t00000000000000000000000000000000",
            );
        }
    }

    let repository = Repository::load(root).expect("load");
    let expected = {
        let mut cpvs = (0..count)
            .map(|index| format!("cat-{}/pkg{index}-1", index % 7))
            .collect::<Vec<_>>();
        cpvs.sort();
        cpvs
    };
    assert_eq!(repository.db.cpv_all(), expected);
    for index in 0..count {
        let cpv = format!("cat-{}/pkg{index}-1", index % 7);
        let depend = repository.db.aux_get(&cpv, "DEPEND");
        if index == 61 {
            assert_eq!(depend.as_deref(), Some("sys-apps/common"), "{cpv}");
        } else {
            assert_eq!(depend, Some(format!("sys-apps/cached-{index}")), "{cpv}");
        }
    }
}
