//! The USE layers Portage stacks for one package, as `emerge --pretend`
//! shows them.
//!
//! `config.setcpv` puts every profile's package.use into the "defaults"
//! layer after that profile's make.defaults USE
//! (`lib/portage/package/ebuild/config.py:1963-1990`), /etc/portage/package.use
//! into "pkg" (`:2005`), and `config.regenerate` walks USE_ORDER's
//! layers lowest first, "defaults" then "conf" (make.conf) then "pkg"
//! (`:2875`). A non-incremental USE_EXPAND variable a layer sets drops
//! every flag with its prefix first (`is_not_incremental`, `:2942-2950`).
//! Checked against emerge 3.0.83 on this fixture.

use std::fs;
use std::path::Path;

use diverge::cli::EmergeRequest;
use diverge::session::Session;

fn write(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

#[test]
fn make_conf_overrides_profile_package_use_and_user_package_use_overrides_both() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = root.join("var/db/repos/test");
    write(&repo.join("profiles/repo_name"), "test\n");
    write(&repo.join("profiles/categories"), "app-misc\n");
    write(
        &repo.join("app-misc/a/a-1.ebuild"),
        "EAPI=\"8\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\nIUSE=\"foo bar exp_pc exp_efi\"\n",
    );
    write(
        &root.join("etc/portage/repos.conf"),
        &format!(
            "[DEFAULT]\nmain-repo = test\n[test]\nlocation = {}\n",
            repo.display()
        ),
    );
    write(
        &root.join("etc/portage/make.profile/make.defaults"),
        "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\nUSE_EXPAND=\"EXP\"\nEXP=\"\"\n",
    );
    // Like gentoo's targets/desktop (`media-libs/libwebp -tiff`) and
    // arch/amd64 (`sys-boot/grub:2 grub_platforms_efi-64 grub_platforms_pc`).
    write(
        &root.join("etc/portage/make.profile/package.use"),
        "app-misc/a -foo exp_pc -bar\n",
    );
    write(
        &root.join("etc/portage/make.conf"),
        "USE=\"foo\"\nEXP=\"efi\"\n",
    );
    write(&root.join("etc/portage/package.use"), "app-misc/a bar\n");

    let session = Session::load(root, root).unwrap();
    let (stdout, _) =
        session.pretend_streams(&EmergeRequest::parse(["-pv", "app-misc/a"]).unwrap());
    assert!(
        stdout.contains(r#"app-misc/a-1::test  USE="bar foo" EXP="efi -pc" "#),
        "{stdout}"
    );
}
