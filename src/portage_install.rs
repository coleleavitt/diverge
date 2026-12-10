//! Where the installed Portage lives, for the values Portage's own
//! installation decides in emerge's output.

use std::path::{Path, PathBuf};

use crate::executor::merge::ContentEntry;

/// `portage.const.PORTAGE_PYM_PATH` (const.py:102,
/// `os.path.realpath(os.path.join(__file__, "../.."))`: the directory
/// holding the `portage` package of the running Portage) of the Portage `emerge` runs
/// in the root `eprefix` (the running EROOT): the installed sys-apps/portage, run through python-exec
/// with the first preferred Python implementation (python-exec reads the
/// per-script `emerge.conf`, then `python-exec.conf`, in
/// `<eprefix>/etc/python-exec`; one implementation per line, most preferred
/// first, `-name` only disables a fallback) that has both an `emerge`
/// wrapper in `/usr/lib/python-exec/<impl>/` and a
/// `<impl>/site-packages/portage/` package in the package's CONTENTS. None
/// when there is no such installation (e.g. a test tree) or no preferred
/// implementation has one: python-exec's own fallback order is not known
/// here, so nothing is named.
pub(crate) fn portage_pym_path(eprefix: &Path) -> Option<PathBuf> {
    let vdb = crate::vardb::vdb_path(eprefix);
    let eprefix_text = eprefix.to_str()?.trim_end_matches('/');
    let category = std::fs::read_dir(vdb.join("sys-apps")).ok()?;
    let mut installed: Vec<String> = category
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .map(|name| format!("sys-apps/{name}"))
        .filter(|cpv| crate::version::split_cpv_str(cpv).0 == "sys-apps/portage")
        .collect();
    installed.sort();
    let cpv = installed.pop()?;
    let files: Vec<String> = crate::vardb::read_contents_with_prefix(&vdb, eprefix_text, &cpv)
        .into_iter()
        .filter_map(|entry| match entry {
            ContentEntry::RecordedFile { path, .. } => Some(path),
            _ => None,
        })
        .collect();
    let config_dir = eprefix.join("etc/python-exec");
    ["emerge.conf", "python-exec.conf"]
        .iter()
        .filter_map(|name| std::fs::read_to_string(config_dir.join(name)).ok())
        .flat_map(|text| python_exec_impls(&text))
        .find_map(|implementation| {
            let wrapper = format!("usr/lib/python-exec/{implementation}/emerge");
            let package = format!("/{implementation}/site-packages/portage/__init__.py");
            if !files.contains(&wrapper) {
                return None;
            }
            let init = files.iter().find(|path| path.ends_with(&package))?;
            let pym = init.strip_suffix("/portage/__init__.py")?;
            eprefix.join(pym).canonicalize().ok()
        })
}

/// The Python implementations a python-exec configuration file prefers, in
/// its order: one per line, without `#` comments, blank lines and the
/// `-name` lines that disable a fallback.
fn python_exec_impls(text: &str) -> Vec<String> {
    text.lines()
        .map(|line| line.split('#').next().unwrap_or_default().trim())
        .filter(|line| !line.is_empty() && !line.starts_with('-'))
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn install(root: &Path, contents: &str, conf: &[(&str, &str)]) {
        let pkg = root.join("var/db/pkg/sys-apps/portage-3.0.83");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(pkg.join("CONTENTS"), contents).unwrap();
        std::fs::create_dir_all(root.join("var/db/pkg/sys-apps/portage-utils-0.97")).unwrap();
        let etc = root.join("etc/python-exec");
        std::fs::create_dir_all(&etc).unwrap();
        for (name, text) in conf {
            std::fs::write(etc.join(name), text).unwrap();
        }
        for implementation in ["python3.12", "python3.13"] {
            std::fs::create_dir_all(
                root.join(format!("usr/lib/{implementation}/site-packages/portage")),
            )
            .unwrap();
        }
    }

    fn site_packages(root: &Path, implementation: &str) -> Option<PathBuf> {
        Some(
            root.join(format!("usr/lib/{implementation}/site-packages"))
                .canonicalize()
                .unwrap(),
        )
    }

    const CONTENTS: &str = "\
obj /usr/lib/python-exec/python3.13/emerge 0 1
obj /usr/lib/python-exec/python3.12/emerge 0 1
obj /usr/lib/python3.13/site-packages/portage/__init__.py 0 1
obj /usr/lib/python3.12/site-packages/portage/__init__.py 0 1
";

    #[test]
    fn takes_the_first_configured_implementation_with_emerge() {
        let root = tempfile::tempdir().unwrap();
        install(
            root.path(),
            CONTENTS,
            &[(
                "python-exec.conf",
                "# preference\npython3.14\n-pypy3.11\npython3.13\npython3.12\n",
            )],
        );
        // python3.14 is listed but has no emerge wrapper.
        assert_eq!(
            portage_pym_path(root.path()),
            site_packages(root.path(), "python3.13")
        );
    }

    #[test]
    fn emerge_conf_comes_before_python_exec_conf() {
        let root = tempfile::tempdir().unwrap();
        install(
            root.path(),
            CONTENTS,
            &[
                ("python-exec.conf", "python3.13\n"),
                ("emerge.conf", "python3.12\n"),
            ],
        );
        assert_eq!(
            portage_pym_path(root.path()),
            site_packages(root.path(), "python3.12")
        );
    }

    #[test]
    fn no_portage_installed_names_nothing() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(portage_pym_path(root.path()), None);
    }
}
