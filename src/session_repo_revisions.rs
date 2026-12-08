//! `PORTAGE_REPO_REVISIONS` for a repository ebuild's phases: the port of
//! `_setup_repo_revisions` (`_emerge/EbuildPhase.py:74-110`), which every
//! `EbuildPhase._async_start` awaits before its phase runs.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::config::PortageConfig;
use crate::sync::{RetrievedHead, retrieve_head};

/// One configured repository as `_setup_repo_revisions` reads it.
#[derive(Debug, Clone)]
struct RevisionRepository {
    name: String,
    location: PathBuf,
    sync_type: Option<String>,
    /// `RepoConfig.eclass_locations` as repository names: masters, itself,
    /// then eclass-overrides.
    eclass_order: Vec<String>,
}

/// The repositories and each ebuild's INHERITED, with the value computed for
/// each package (config.configdict["pkg"] keeps it across the package's
/// phases).
#[derive(Debug, Clone, Default)]
pub(crate) struct RepoRevisions {
    repositories: Vec<RevisionRepository>,
    inherited: BTreeMap<String, String>,
    computed: Arc<Mutex<BTreeMap<String, String>>>,
}

impl RepoRevisions {
    pub(crate) fn new(config: &PortageConfig, inherited: BTreeMap<String, String>) -> Self {
        Self {
            repositories: config
                .repositories
                .iter()
                .map(|repository| RevisionRepository {
                    name: repository.name.clone(),
                    location: repository.location.clone(),
                    sync_type: repository.sync.sync_type.clone(),
                    eclass_order: repository.eclass_order.clone(),
                })
                .collect(),
            inherited,
            computed: Arc::default(),
        }
    }

    /// Sets `PORTAGE_REPO_REVISIONS` in a phase environment when the package
    /// is an ebuild of a configured repository (`isinstance(db, portdbapi)
    /// and repo_name`) and it is not set yet.
    pub(crate) fn apply(&self, environment: &mut BTreeMap<String, String>) {
        if environment.contains_key("PORTAGE_REPO_REVISIONS") {
            return;
        }
        let (Some(category), Some(pf), Some(repo_name), Some(ebuild)) = (
            environment.get("CATEGORY"),
            environment.get("PF"),
            environment.get("PORTAGE_REPO_NAME"),
            environment.get("EBUILD"),
        ) else {
            return;
        };
        let Some(repo) = self
            .repositories
            .iter()
            .find(|repo| &repo.name == repo_name)
        else {
            return;
        };
        // settings.mycpv._db is the portdbapi only for the repository's own
        // ebuild; installed and binary packages run from their own copies.
        if !Path::new(ebuild).starts_with(&repo.location) {
            return;
        }
        let cpv = format!("{category}/{pf}");
        let mut computed = self
            .computed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let value = computed
            .entry(cpv.clone())
            .or_insert_with(|| self.revisions(repo, self.inherited.get(&cpv)))
            .clone();
        environment.insert("PORTAGE_REPO_REVISIONS".to_string(), value);
    }

    /// `referenced_repos` is the package's repository, then the repository
    /// of each inherited eclass's location in eclass_db order; each one with
    /// a sync-type contributes its `retrieve_head` when that succeeds.
    /// `json.dumps(repo_revisions, ensure_ascii=False, sort_keys=True)`.
    fn revisions(&self, repo: &RevisionRepository, inherited: Option<&String>) -> String {
        let mut referenced = vec![repo];
        for eclass in inherited
            .into_iter()
            .flat_map(|names| names.split_whitespace())
        {
            // eclass_cache: a later location overrides an earlier one.
            let owner = repo.eclass_order.iter().rev().find_map(|name| {
                self.repositories.iter().find(|candidate| {
                    &candidate.name == name
                        && candidate
                            .location
                            .join("eclass")
                            .join(format!("{eclass}.eclass"))
                            .is_file()
                })
            });
            if let Some(owner) = owner
                && !referenced.iter().any(|seen| seen.name == owner.name)
            {
                referenced.push(owner);
            }
        }
        let mut revisions = BTreeMap::new();
        for repository in referenced {
            let Some(sync_type) = repository.sync_type.as_deref() else {
                continue;
            };
            if let RetrievedHead::Revision(revision) =
                retrieve_head(sync_type, &repository.location)
            {
                revisions.insert(repository.name.as_str(), revision.trim().to_string());
            }
        }
        format!(
            "{{{}}}",
            revisions
                .iter()
                .map(|(name, revision)| format!(
                    "{}: {}",
                    serde_json::Value::from(*name),
                    serde_json::Value::from(revision.as_str())
                ))
                .collect::<Vec<_>>()
                .join(", ")
        )
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    fn repository(
        name: &str,
        location: &Path,
        sync_type: &str,
        order: &[&str],
    ) -> RevisionRepository {
        RevisionRepository {
            name: name.to_string(),
            location: location.to_path_buf(),
            sync_type: Some(sync_type.to_string()),
            eclass_order: order.iter().map(|name| name.to_string()).collect(),
        }
    }

    fn git(location: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(args)
            .current_dir(location)
            .env("GIT_CONFIG_SYSTEM", location.join("system.gitconfig"))
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.org")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.org")
            .output()
            .expect("git");
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    /// _setup_repo_revisions (_emerge/EbuildPhase.py:74-110): the package's
    /// repository and the repository of each inherited eclass, each with its
    /// sync module's retrieve_head (git: rev-list HEAD; rsync:
    /// metadata/timestamp.commit), as sorted JSON; repositories without a
    /// head are left out, and only a repository ebuild gets the variable.
    #[test]
    fn repo_revisions_name_the_package_and_eclass_repositories() {
        if Command::new("git").arg("--version").output().is_err() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let main = temp.path().join("main");
        let overlay = temp.path().join("overlay");
        let unused = temp.path().join("unused");
        std::fs::create_dir_all(main.join("eclass")).unwrap();
        std::fs::create_dir_all(main.join("metadata")).unwrap();
        std::fs::create_dir_all(overlay.join("app-misc/demo")).unwrap();
        std::fs::create_dir_all(&unused).unwrap();
        std::fs::write(main.join("eclass/lib.eclass"), "").unwrap();
        std::fs::write(
            main.join("metadata/timestamp.commit"),
            "# comment\nabc123 Mon Dec  8 00:00:00 UTC 2026\n",
        )
        .unwrap();
        std::fs::write(overlay.join("app-misc/demo/demo-1.ebuild"), "").unwrap();
        // "unused" is neither the package's repository nor an eclass's.
        git(&overlay, &["init", "-q"]);
        git(&overlay, &["add", "."]);
        git(&overlay, &["commit", "-q", "-m", "init"]);
        let head = git(&overlay, &["rev-parse", "HEAD"]);
        let revisions = RepoRevisions {
            repositories: vec![
                repository("main", &main, "rsync", &["main"]),
                repository("overlay", &overlay, "git", &["main", "overlay"]),
                repository("unused", &unused, "git", &["unused"]),
            ],
            inherited: BTreeMap::from([("app-misc/demo-1".to_string(), "lib".to_string())]),
            computed: Arc::default(),
        };
        let environment = |ebuild: &Path| {
            BTreeMap::from([
                ("CATEGORY".to_string(), "app-misc".to_string()),
                ("PF".to_string(), "demo-1".to_string()),
                ("PORTAGE_REPO_NAME".to_string(), "overlay".to_string()),
                ("EBUILD".to_string(), ebuild.display().to_string()),
            ])
        };

        let mut ebuild = environment(&overlay.join("app-misc/demo/demo-1.ebuild"));
        // SAFETY: test-local variable read by the git children this spawns.
        unsafe { std::env::set_var("GIT_CONFIG_SYSTEM", temp.path().join("system.gitconfig")) };
        revisions.apply(&mut ebuild);
        assert_eq!(
            ebuild.get("PORTAGE_REPO_REVISIONS").map(String::as_str),
            Some(format!("{{\"main\": \"abc123\", \"overlay\": \"{head}\"}}").as_str())
        );

        let mut installed = environment(&temp.path().join("vdb/app-misc/demo-1/demo-1.ebuild"));
        revisions.apply(&mut installed);
        assert!(!installed.contains_key("PORTAGE_REPO_REVISIONS"));
    }
}
