//! `depgraph._display_autounmask`'s second half (`_emerge/depgraph.py`
//! :10992-11258): where --autounmask-write puts the keyword, mask, USE and
//! license changes (`find_config_file`), the display of the four sections,
//! the --ask question, CONFIG_PROTECT (`ConfigProtect`,
//! `new_protect_filename`), the atomic writes, and the messages after them.
//!
//! The four message lists are built by the caller from the depgraph's
//! recorded changes (:10839-10990); each holds the text Portage's list joins
//! to, dep chain comments included. The same text is displayed and written.

use std::path::{Path, PathBuf};

use crate::cli::YesNo;
use crate::executor::ConfigProtect;

/// `USER_CONFIG_PATH` (const.py): the user config directory under
/// PORTAGE_CONFIGROOT.
const USER_CONFIG_PATH: &str = "etc/portage";

/// The joined message lists of one root (`unstable_keyword_msg[root]`,
/// `p_mask_change_msg[root]`, `use_changes_msg[root]`, `license_msg[root]`);
/// an empty string is a root with no list of that kind.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AutounmaskMessages {
    pub(crate) keywords: String,
    pub(crate) p_mask: String,
    pub(crate) use_changes: String,
    pub(crate) license: String,
    /// `masked_by_missing_keywords` (:10839, :10858-10859): a `**` keyword.
    pub(crate) masked_by_missing_keywords: bool,
}

impl AutounmaskMessages {
    /// `roots` is empty: no package of the graph needs a change.
    fn is_empty(&self) -> bool {
        self.keywords.is_empty()
            && self.p_mask.is_empty()
            && self.use_changes.is_empty()
            && self.license.is_empty()
    }
}

/// What `_display_autounmask` reads from the options and the root's
/// settings.
#[derive(Debug, Clone)]
pub(crate) struct AutounmaskWriteSettings {
    /// `autounmask_write = autounmask_continue or
    /// myopts.get("--autounmask-write", ask) is True` (:10793-10796).
    pub(crate) autounmask_write: bool,
    /// The `autounmask_continue=True` call _resolve makes (:5809-5818).
    pub(crate) autounmask_continue: bool,
    pub(crate) pretend: bool,
    pub(crate) quiet: bool,
    pub(crate) ask: bool,
    /// PORTAGE_CONFIGROOT, whose `etc/portage` is written.
    pub(crate) config_root: PathBuf,
    /// EROOT, which `chk_updated_cfg_files(root, ["/etc/portage"])` checks.
    pub(crate) eroot: PathBuf,
    pub(crate) config_protect: Vec<String>,
    pub(crate) config_protect_mask: Vec<String>,
    /// FEATURES=case-insensitive-fs (:11142).
    pub(crate) case_insensitive: bool,
    /// The port refuses to write the running system's config (ROOT=/
    /// without DIVERGE_ALLOW_ROOT); Portage has no such check. The refusal
    /// is reported as one of the write problems.
    pub(crate) writes_allowed: bool,
}

/// `_display_autounmask`'s output and its result.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DisplayedAutounmask {
    /// What `chk_updated_cfg_files` prints (stdout).
    pub(crate) stdout: String,
    /// Everything `writemsg` writes.
    pub(crate) stderr: String,
    /// The changes were written (`return True` under --autounmask-continue,
    /// :11234-11237).
    pub(crate) written: bool,
}

/// `autounmask_write = autounmask_continue or
/// myopts.get("--autounmask-write", ask) is True` (depgraph.py:10793-10796):
/// --autounmask-write=y, or --ask when the option is not given (main.py:
/// 854-855 turns only y/True into True).
pub(crate) fn autounmask_write(option: YesNo, ask: bool, autounmask_continue: bool) -> bool {
    autounmask_continue
        || match option {
            YesNo::Yes => true,
            YesNo::No => false,
            YesNo::Unset => ask,
        }
}

/// One of the four kinds, in the order `_display_autounmask` handles them.
struct Kind<'a> {
    /// `file_to_write_to`'s key (`package.keywords` for keyword changes).
    key: &'static str,
    /// The `_writemsg` reason and man page file (:11118-11132).
    reason: &'static str,
    man_file: &'static str,
    lines: &'a str,
}

/// `_display_autounmask` from the `find_config_file` step on
/// (depgraph.py:11049-11247). `query` is `self.query(prompt, enter_invalid)`
/// for --ask: it gets the prompt and the stderr written so far (to show it
/// before asking) and says whether the answer was Yes.
pub(crate) fn display_autounmask(
    settings: &AutounmaskWriteSettings,
    messages: &AutounmaskMessages,
    query: &mut dyn FnMut(&str, &mut String) -> bool,
) -> DisplayedAutounmask {
    let mut out = DisplayedAutounmask::default();
    if messages.is_empty() {
        return out;
    }
    let kinds = [
        Kind {
            key: "package.keywords",
            reason: "keyword changes",
            man_file: "package.accept_keywords",
            lines: &messages.keywords,
        },
        Kind {
            key: "package.unmask",
            reason: "mask changes",
            man_file: "package.unmask",
            lines: &messages.p_mask,
        },
        Kind {
            key: "package.use",
            reason: "USE changes",
            man_file: "package.use",
            lines: &messages.use_changes,
        },
        Kind {
            key: "package.license",
            reason: "license changes",
            man_file: "package.license",
            lines: &messages.license,
        },
    ];
    let abs_user_config = settings.config_root.join(USER_CONFIG_PATH);

    // :11049-11092: make sure there is a file to write to before writing.
    let mut write_to_file = settings.autounmask_write && !settings.pretend;
    let mut file_to_write_to: Vec<(&Kind<'_>, Option<PathBuf>)> = Vec::new();
    let mut problems: Vec<String> = Vec::new();
    if write_to_file {
        if !settings.writes_allowed {
            problems.push(format!(
                "!!! diverge refuses to write '{}' for ROOT=/ (set DIVERGE_ALLOW_ROOT to override)\n",
                abs_user_config.display()
            ));
        } else {
            for kind in kinds.iter().filter(|kind| !kind.lines.is_empty()) {
                // :11060-11066: package.keywords only when it exists.
                let filename = if kind.key == "package.keywords"
                    && !abs_user_config.join("package.keywords").exists()
                {
                    "package.accept_keywords"
                } else {
                    kind.key
                };
                match find_config_file(&abs_user_config, filename) {
                    Ok(path) => file_to_write_to.push((kind, path)),
                    Err(problem) => problems.push(problem),
                }
            }
            for (kind, path) in &file_to_write_to {
                if path.is_none() {
                    problems.push(format!(
                        "!!! No file to write for '{}'\n",
                        abs_user_config.join(kind.key).display()
                    ));
                }
            }
        }
        write_to_file = problems.is_empty();
    }

    // :11102-11132, for the one root (no "For <config>:" line, :11108).
    for kind in kinds.iter().filter(|kind| !kind.lines.is_empty()) {
        out.stderr.push_str(&format!(
            "\nThe following {} are necessary to proceed:\n (see \"{}\" in the portage(5) man page for more details)\n",
            kind.reason, kind.man_file
        ));
        out.stderr.push_str(&format_msg(kind.lines));
    }

    // :11134-11143.
    let protect = (write_to_file && !settings.autounmask_continue).then(|| {
        ConfigProtect::in_root(
            &settings.config_root,
            &settings.config_protect,
            &settings.config_protect_mask,
            settings.case_insensitive,
        )
    });

    // :11176-11185.
    if !settings.quiet && (!messages.p_mask.is_empty() || messages.masked_by_missing_keywords) {
        out.stderr.push_str(
            "\nNOTE: The --autounmask-keep-masks option will prevent emerge\n      \
             from creating package.unmask or ** keyword changes.\n",
        );
    }

    // :11187-11190.
    if settings.ask
        && write_to_file
        && !file_to_write_to.is_empty()
        && !query(
            "\nWould you like to add these changes to your config files?",
            &mut out.stderr,
        )
    {
        write_to_file = false;
    }

    // :11192-11226.
    if write_to_file && !file_to_write_to.is_empty() {
        if let Err(error) = std::fs::create_dir_all(&abs_user_config) {
            problems.push(format!(
                "!!! Failed to write '{}': {}\n",
                abs_user_config.display(),
                python_os_error(&error, &abs_user_config)
            ));
        } else {
            for (kind, path) in &file_to_write_to {
                if let Some(path) = path {
                    write_changes(kind.lines, path, protect.as_ref(), &mut problems);
                }
            }
        }
    }

    // :11228-11247.
    if !problems.is_empty() {
        out.stderr
            .push_str("\nThe following problems occurred while writing autounmask changes:\n");
        out.stderr.push_str(&problems.concat());
    } else if write_to_file {
        out.stderr
            .push_str("\nAutounmask changes successfully written.\n");
        out.written = true;
        if !settings.autounmask_continue {
            // :11238-11239; chk_updated_cfg_files writes with
            // writemsg_level(level=INFO) and print(), both to stdout.
            out.stdout
                .push_str(&crate::executor::config_protect::updated_config_notice(
                    &settings.eroot,
                    &["/etc/portage".to_string()],
                ));
        }
    } else if !settings.pretend && !settings.autounmask_write {
        out.stderr.push_str(
            "\nUse --autounmask-write to write changes to config files (honoring\n\
             CONFIG_PROTECT). Carefully examine the list of proposed changes,\n\
             paying special attention to mask or keyword changes that may expose\n\
             experimental or unstable packages.\n",
        );
    }
    out
}

/// `format_msg` (:11094-11100): every line not starting with `#` loses its
/// trailing whitespace. A list item that spans lines is a dep chain
/// comment, all `#` lines, so the text can be handled line by line.
fn format_msg(lines: &str) -> String {
    lines
        .split_inclusive('\n')
        .map(|line| {
            if line.starts_with('#') {
                line.to_string()
            } else {
                format!("{}\n", line.trim_end())
            }
        })
        .collect()
}

/// `find_config_file` (depgraph.py:10992-11047): the file under
/// `abs_user_config` to append `file_name`'s changes to. A missing path is
/// created as a file; a regular file is itself; a directory is walked like
/// `grablines(recursive=True)` (sorted, a stack, VCS directories, dot files
/// and `~` backups skipped) and its last regular file is used; a directory
/// with none gets `zz-autounmask`, seeded with `# <file_name>` (no newline)
/// before anything is asked or written. `Ok(None)` is `return None` (lstat
/// failed for another reason than ENOENT). `Err` carries the problem line
/// where Portage's `open(..., "a+")` would raise.
fn find_config_file(abs_user_config: &Path, file_name: &str) -> Result<Option<PathBuf>, String> {
    let file_path = abs_user_config.join(file_name);
    match std::fs::symlink_metadata(&file_path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Some(file_path)),
        Err(_) => return Ok(None),
    }
    let mut last_file_path = None;
    let mut stack = vec![file_path.clone()];
    while let Some(p) = stack.pop() {
        let Ok(metadata) = std::fs::metadata(&p) else {
            continue;
        };
        if metadata.is_file() {
            last_file_path = Some(p);
        } else if metadata.is_dir() {
            let base = p
                .file_name()
                .map(|name| name.to_string_lossy().into_owned());
            if base.is_some_and(|base| crate::util::VCS_DIRS.contains(&base.as_str())) {
                continue;
            }
            let Ok(entries) = std::fs::read_dir(&p) else {
                continue;
            };
            // os.listdir order does not matter: the names are sorted.
            let mut contents: Vec<std::ffi::OsString> = entries
                .filter_map(Result::ok)
                .map(|entry| entry.file_name())
                .collect();
            contents.sort_by(|a, b| b.cmp(a));
            for child in contents {
                if !crate::util::recursive_basename_filter(&child.to_string_lossy()) {
                    continue;
                }
                stack.push(p.join(child));
            }
        }
    }
    if let Some(path) = last_file_path {
        return Ok(Some(path));
    }
    // :11040-11045.
    let path = file_path.join("zz-autounmask");
    let seeded = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(&path)
        .and_then(|mut file| {
            std::io::Write::write_all(&mut file, format!("# {file_name}").as_bytes())
        });
    match seeded {
        Ok(()) => Ok(Some(path)),
        Err(error) => Err(format!(
            "!!! Failed to create '{}': {}\n",
            path.display(),
            python_os_error(&error, &path)
        )),
    }
}

/// `write_changes` (:11145-11174): the file's lines (read as UTF-8 with
/// replacement, universal newlines), then `changes`, written atomically to
/// the file, or to a new `._cfg<NNNN>_<name>` next to it when CONFIG_PROTECT
/// covers it (`new_protect_filename(..., force=True)`, also for a file that
/// does not exist yet).
fn write_changes(
    changes: &str,
    file: &Path,
    protect: Option<&ConfigProtect>,
    problems: &mut Vec<String>,
) {
    let mut contents = match std::fs::read(file) {
        Ok(bytes) => String::from_utf8_lossy(&bytes)
            .replace("\r\n", "\n")
            .replace('\r', "\n"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => {
            problems.push(format!(
                "!!! Failed to read '{}': {}\n",
                file.display(),
                python_os_error(&error, file)
            ));
            return;
        }
    };
    contents.push_str(changes);
    let mut target = file.to_path_buf();
    if let Some(protect) = protect
        && protect.is_protected(&file.to_string_lossy())
    {
        target = new_protect_filename(file);
    }
    if crate::util::write_atomic(&target, contents.as_bytes()).is_err() {
        problems.push(format!("!!! Failed to write '{}'\n", target.display()));
    }
}

/// `new_protect_filename(mydest, force=True)` (util/__init__.py:1818-1857):
/// the next `._cfg<NNNN>_<name>` in the destination's directory.
fn new_protect_filename(dest: &Path) -> PathBuf {
    let name = dest
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let dir = dest.parent().unwrap_or_else(|| Path::new("/"));
    let siblings: Vec<String> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    dir.join(ConfigProtect::protect_filename(&name, &siblings, true))
}

/// `str(OSError)`: `[Errno N] <strerror>: '<path>'`.
fn python_os_error(error: &std::io::Error, path: &Path) -> String {
    let message = error.to_string();
    match error.raw_os_error() {
        Some(errno) => {
            let text = message
                .strip_suffix(&format!(" (os error {errno})"))
                .unwrap_or(&message);
            format!("[Errno {errno}] {text}: '{}'", path.display())
        }
        None => message,
    }
}

#[cfg(test)]
mod tests {
    //! Ports of `depgraph._display_autounmask`'s write path
    //! (research/portage/lib/_emerge/depgraph.py:10992-11247).
    use std::fs;

    use super::*;

    fn settings(config_root: &Path) -> AutounmaskWriteSettings {
        AutounmaskWriteSettings {
            autounmask_write: true,
            autounmask_continue: false,
            pretend: false,
            quiet: false,
            ask: false,
            config_root: config_root.to_path_buf(),
            eroot: config_root.to_path_buf(),
            config_protect: vec!["/etc".to_string()],
            config_protect_mask: Vec::new(),
            case_insensitive: false,
            writes_allowed: true,
        }
    }

    fn keywords() -> AutounmaskMessages {
        AutounmaskMessages {
            keywords: "# required by dev-libs/A (argument)\n=dev-libs/A-1 ~x86\n".to_string(),
            ..AutounmaskMessages::default()
        }
    }

    fn never_asked(_: &str, _: &mut String) -> bool {
        panic!("not an --ask run")
    }

    fn user_config(root: &Path) -> PathBuf {
        let dir = root.join("etc/portage");
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn read(path: &Path) -> String {
        fs::read_to_string(path).unwrap()
    }

    /// find_config_file (:11005-11011): a missing path is the file to
    /// create; nothing is created while looking.
    #[test]
    fn find_config_file_missing_path_is_the_file() {
        let root = tempfile::tempdir().unwrap();
        let dir = user_config(root.path());
        let found = find_config_file(&dir, "package.use").unwrap();
        assert_eq!(found, Some(dir.join("package.use")));
        assert!(!dir.join("package.use").exists());
    }

    /// find_config_file (:11016-11039): the last regular file of a
    /// depth-first walk in sorted order, skipping dot files, `~` backups
    /// and VCS directories; a file named like a VCS directory is kept
    /// (the VCS check is only for directories, :11027-11029).
    #[test]
    fn find_config_file_takes_the_last_file_of_the_sorted_walk() {
        let root = tempfile::tempdir().unwrap();
        let dir = user_config(root.path());
        let base = dir.join("package.use");
        fs::create_dir_all(base.join("b")).unwrap();
        fs::create_dir_all(base.join("z/CVS")).unwrap();
        fs::write(base.join("a"), "").unwrap();
        fs::write(base.join("b/z"), "").unwrap();
        fs::write(base.join("c"), "").unwrap();
        fs::write(base.join("d~"), "").unwrap();
        fs::write(base.join(".hidden"), "").unwrap();
        fs::write(base.join("z/CVS/Entries"), "").unwrap();
        assert_eq!(
            find_config_file(&dir, "package.use").unwrap(),
            Some(base.join("c"))
        );
        fs::write(base.join("z/RCS"), "").unwrap();
        assert_eq!(
            find_config_file(&dir, "package.use").unwrap(),
            Some(base.join("z/RCS"))
        );
    }

    /// find_config_file (:11040-11045): a directory with no usable file
    /// gets `zz-autounmask`, seeded with `# <file_name>` and no newline.
    #[test]
    fn find_config_file_seeds_an_empty_directory() {
        let root = tempfile::tempdir().unwrap();
        let dir = user_config(root.path());
        fs::create_dir_all(dir.join("package.unmask")).unwrap();
        fs::write(dir.join("package.unmask/.keep"), "").unwrap();
        let found = find_config_file(&dir, "package.unmask").unwrap();
        assert_eq!(found, Some(dir.join("package.unmask/zz-autounmask")));
        assert_eq!(
            read(&dir.join("package.unmask/zz-autounmask")),
            "# package.unmask"
        );
    }

    /// The seed has no newline, so the first change continues its line
    /// (write_changes reads the file and extends it, :11153-11160).
    #[test]
    fn changes_follow_the_seed_on_its_line() {
        let root = tempfile::tempdir().unwrap();
        let dir = user_config(root.path());
        fs::create_dir_all(dir.join("package.accept_keywords")).unwrap();
        let mut settings = settings(root.path());
        settings.config_protect.clear();
        let shown = display_autounmask(&settings, &keywords(), &mut never_asked);
        assert!(shown.written);
        assert_eq!(
            read(&dir.join("package.accept_keywords/zz-autounmask")),
            "# package.accept_keywords# required by dev-libs/A (argument)\n=dev-libs/A-1 ~x86\n"
        );
    }

    /// write_changes (:11161-11172): a protected file is left as it is; its
    /// lines plus the changes go to the next `._cfg<NNNN>_` name, numbered
    /// past the ones there (new_protect_filename, util/__init__.py:
    /// 1839-1857); the file's missing final newline is kept.
    #[test]
    fn protected_file_gets_the_next_cfg_file() {
        let root = tempfile::tempdir().unwrap();
        let dir = user_config(root.path());
        fs::write(dir.join("package.accept_keywords"), "dev-libs/X ~x86").unwrap();
        fs::write(dir.join("._cfg0003_package.accept_keywords"), "").unwrap();
        fs::write(dir.join("._cfg0001_package.accept_keywords"), "").unwrap();
        let shown = display_autounmask(&settings(root.path()), &keywords(), &mut never_asked);
        assert!(shown.written);
        assert_eq!(
            read(&dir.join("package.accept_keywords")),
            "dev-libs/X ~x86"
        );
        assert_eq!(
            read(&dir.join("._cfg0004_package.accept_keywords")),
            "dev-libs/X ~x86# required by dev-libs/A (argument)\n=dev-libs/A-1 ~x86\n"
        );
        // chk_updated_cfg_files(root, ["/etc/portage"]) (:11238-11239).
        assert!(shown.stdout.contains("need updating."), "{}", shown.stdout);
    }

    /// `new_protect_filename(..., force=True)` (:11165-11170): a protected
    /// file that does not exist yet is still written as `._cfg0000_`.
    #[test]
    fn protected_missing_file_is_written_as_cfg0000() {
        let root = tempfile::tempdir().unwrap();
        let dir = user_config(root.path());
        display_autounmask(&settings(root.path()), &keywords(), &mut never_asked);
        assert!(!dir.join("package.accept_keywords").exists());
        assert_eq!(
            read(&dir.join("._cfg0000_package.accept_keywords")),
            "# required by dev-libs/A (argument)\n=dev-libs/A-1 ~x86\n"
        );
    }

    /// CONFIG_PROTECT_MASK over etc/portage, and --autounmask-continue
    /// (`not autounmask_continue and ...isprotected`, :11161), write the
    /// file itself; continue prints no chk_updated_cfg_files notice
    /// (`if autounmask_continue: return True`, :11236-11237).
    #[test]
    fn masked_or_continue_writes_the_file_itself() {
        for continue_mode in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let dir = user_config(root.path());
            fs::write(dir.join("package.accept_keywords"), "a\r\nb\r\n").unwrap();
            let mut settings = settings(root.path());
            if continue_mode {
                settings.autounmask_continue = true;
            } else {
                settings.config_protect_mask = vec!["/etc/portage".to_string()];
            }
            let shown = display_autounmask(&settings, &keywords(), &mut never_asked);
            assert!(shown.written);
            assert!(shown.stdout.is_empty());
            // Universal newlines: the file is read with "\r\n" as "\n".
            assert_eq!(
                read(&dir.join("package.accept_keywords")),
                "a\nb\n# required by dev-libs/A (argument)\n=dev-libs/A-1 ~x86\n"
            );
            assert!(
                shown
                    .stderr
                    .ends_with("\nAutounmask changes successfully written.\n")
            );
        }
    }

    /// :11060-11066: keyword changes go to package.keywords when it exists.
    #[test]
    fn keywords_go_to_package_keywords_when_it_exists() {
        let root = tempfile::tempdir().unwrap();
        let dir = user_config(root.path());
        fs::write(dir.join("package.keywords"), "").unwrap();
        let mut settings = settings(root.path());
        settings.config_protect.clear();
        display_autounmask(&settings, &keywords(), &mut never_asked);
        assert!(read(&dir.join("package.keywords")).contains("=dev-libs/A-1 ~x86"));
        assert!(!dir.join("package.accept_keywords").exists());
    }

    /// :11086-11092, :11228-11233: lstat failing with anything but ENOENT
    /// leaves no file; the problem names the `package.keywords` key, and
    /// nothing is written.
    #[test]
    fn no_file_to_write_is_a_problem() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("etc")).unwrap();
        fs::write(root.path().join("etc/portage"), "").unwrap();
        let shown = display_autounmask(&settings(root.path()), &keywords(), &mut never_asked);
        assert!(!shown.written);
        assert!(shown.stderr.ends_with(&format!(
            "\nThe following problems occurred while writing autounmask changes:\n!!! No file to write for '{}'\n",
            root.path().join("etc/portage/package.keywords").display()
        )));
    }

    /// --ask (:11187-11190): No leaves the files alone and prints neither
    /// the success line nor the --autounmask-write hint; the seed
    /// find_config_file wrote before the question stays.
    #[test]
    fn ask_no_writes_nothing_but_the_seed() {
        let root = tempfile::tempdir().unwrap();
        let dir = user_config(root.path());
        fs::create_dir_all(dir.join("package.accept_keywords")).unwrap();
        let mut settings = settings(root.path());
        settings.ask = true;
        let mut asked = Vec::new();
        let shown = display_autounmask(&settings, &keywords(), &mut |prompt, shown| {
            asked.push((prompt.to_string(), shown.clone()));
            false
        });
        assert_eq!(asked.len(), 1);
        assert_eq!(
            asked[0].0,
            "\nWould you like to add these changes to your config files?"
        );
        assert!(
            asked[0]
                .1
                .contains("The following keyword changes are necessary")
        );
        assert!(!shown.written);
        assert!(!shown.stderr.contains("successfully"));
        assert!(!shown.stderr.contains("Use --autounmask-write"));
        assert_eq!(
            read(&dir.join("package.accept_keywords/zz-autounmask")),
            "# package.accept_keywords"
        );
        assert_eq!(
            fs::read_dir(dir.join("package.accept_keywords"))
                .unwrap()
                .count(),
            1
        );
    }

    /// `write_to_file = autounmask_write and not pretend` (:11049): under
    /// --pretend nothing is looked up or written and no hint is printed;
    /// without --autounmask-write the hint is printed (:11240-11247).
    #[test]
    fn pretend_and_no_write() {
        let root = tempfile::tempdir().unwrap();
        let dir = user_config(root.path());
        fs::create_dir_all(dir.join("package.accept_keywords")).unwrap();
        let mut pretend = settings(root.path());
        pretend.pretend = true;
        let shown = display_autounmask(&pretend, &keywords(), &mut never_asked);
        assert!(!shown.stderr.contains("Use --autounmask-write"));
        assert_eq!(
            fs::read_dir(dir.join("package.accept_keywords"))
                .unwrap()
                .count(),
            0
        );
        let mut no_write = settings(root.path());
        no_write.autounmask_write = false;
        let shown = display_autounmask(&no_write, &keywords(), &mut never_asked);
        assert!(
            shown
                .stderr
                .ends_with("experimental or unstable packages.\n")
        );
        assert_eq!(
            fs::read_dir(dir.join("package.accept_keywords"))
                .unwrap()
                .count(),
            0
        );
    }

    /// The sections in order with their headers (:11118-11132), format_msg
    /// stripping the atom lines (:11094-11100), and the
    /// --autounmask-keep-masks note unless --quiet (:11176-11185).
    #[test]
    fn sections_and_keep_masks_note() {
        let root = tempfile::tempdir().unwrap();
        let mut settings = settings(root.path());
        settings.autounmask_write = false;
        let messages = AutounmaskMessages {
            keywords: "# k\n=a/b-1 **  \n".to_string(),
            p_mask: "# m\n=a/c-1\n".to_string(),
            use_changes: "# u\n>=a/d-1 foo\n".to_string(),
            license: "# l\n>=a/e-1 TEST\n".to_string(),
            masked_by_missing_keywords: true,
        };
        let shown = display_autounmask(&settings, &messages, &mut never_asked);
        let order: Vec<usize> = [
            "keyword changes",
            "mask changes",
            "USE changes",
            "license changes",
            "NOTE:",
        ]
        .iter()
        .map(|needle| shown.stderr.find(needle).unwrap())
        .collect();
        assert!(
            order.windows(2).all(|pair| pair[0] < pair[1]),
            "{}",
            shown.stderr
        );
        assert!(shown.stderr.contains("=a/b-1 **\n"));
        settings.quiet = true;
        let quiet = display_autounmask(&settings, &messages, &mut never_asked);
        assert!(!quiet.stderr.contains("NOTE:"));
        // Without a mask change or `**` keyword there is no note.
        settings.quiet = false;
        let plain = display_autounmask(&settings, &keywords(), &mut never_asked);
        assert!(!plain.stderr.contains("NOTE:"));
    }

    /// The port refuses to write the running system's config; it is a
    /// write problem, so nothing is created.
    #[test]
    fn refused_root_is_a_problem() {
        let root = tempfile::tempdir().unwrap();
        let dir = user_config(root.path());
        let mut settings = settings(root.path());
        settings.writes_allowed = false;
        let shown = display_autounmask(&settings, &keywords(), &mut never_asked);
        assert!(!shown.written);
        assert!(shown.stderr.contains("The following problems occurred"));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
    }

    /// `myopts.get("--autounmask-write", ask) is True` (:10795).
    #[test]
    fn autounmask_write_defaults_to_ask() {
        assert!(autounmask_write(YesNo::Unset, true, false));
        assert!(!autounmask_write(YesNo::Unset, false, false));
        assert!(!autounmask_write(YesNo::No, true, false));
        assert!(autounmask_write(YesNo::Yes, false, false));
        assert!(autounmask_write(YesNo::No, false, true));
    }
}
