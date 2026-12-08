//! `emerge --list-sets` (_emerge/actions.py:4111-4115) prints the sorted
//! names of `root_config.sets`, i.e. `SetConfig.getSets()`
//! (lib/portage/_sets/__init__.py): the sections of the global sets
//! directory, each repository's sets.conf and the user's sets.conf, built by
//! their classes' singleBuilder or multiBuilder (lib/portage/_sets/files.py,
//! dbapi.py).

use std::fs;
use std::path::Path;

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn list_sets(root: &Path) -> String {
    write(
        &root.join("var/db/repos/gentoo/profiles/repo_name"),
        "gentoo\n",
    );
    write(
        &root.join("var/db/repos/gentoo/profiles/categories"),
        "app-misc\ndev-libs\n",
    );
    write(
        &root.join("etc/portage/repos.conf"),
        &format!(
            "[gentoo]\nlocation = {}\n",
            root.join("var/db/repos/gentoo").display()
        ),
    );
    let session = diverge::session::Session::load(root, root).unwrap();
    session.list_sets()
}

#[test]
fn list_sets_names_every_set_the_configuration_builds() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        &root.join("usr/share/portage/config/sets/portage.conf"),
        "[world]\nclass = portage.sets.base.DummyPackageSet\npackages = @selected\n\n\
         [selected]\nclass = portage.sets.files.WorldSelectedSet\n\n\
         # StaticFileSet.multiBuilder: one set per file, named by its path\n\
         # below the directory; dot, backup and .metadata files are skipped.\n\
         [usersets]\nclass = portage.sets.files.StaticFileSet\nmultiset = true\n\
         directory = %(PORTAGE_CONFIGROOT)setc/portage/sets\n\n\
         # VariableSet.singleBuilder raises without includes or excludes.\n\
         [broken]\nclass = portage.sets.dbapi.VariableSet\nvariable = PROPERTIES\n\n\
         # An unknown class cannot be imported.\n\
         [missing]\nclass = portage.sets.nowhere.Nothing\n",
    );
    write(&root.join("etc/portage/sets/mine"), "app-misc/a\n");
    write(&root.join("etc/portage/sets/group/inner"), "app-misc/b\n");
    write(&root.join("etc/portage/sets/.hidden"), "app-misc/c\n");
    write(&root.join("etc/portage/sets/old~"), "app-misc/c\n");
    write(&root.join("etc/portage/sets/mine.metadata"), "");
    // The user's sets.conf: CategorySet.multiBuilder names "$category/*"
    // after settings.categories; a section without a class is a
    // StaticFileSet, which needs a filename.
    write(
        &root.join("etc/portage/sets.conf"),
        "[categories]\nclass = portage.sets.dbapi.CategorySet\nmultiset = true\n\n\
         [nofile]\n\n\
         [named]\nclass = portage.sets.files.StaticFileSet\nfilename = /dev/null\nname = renamed\n",
    );

    assert_eq!(
        list_sets(root),
        "app-misc/*\ndev-libs/*\ngroup/inner\nmine\nrenamed\nselected\nworld\n"
    );
}

#[test]
fn list_sets_is_empty_without_a_set_configuration() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(list_sets(dir.path()), "");
}
