//! Focused parity and safety tests for `portage.news` behavior.
//!
//! Reference:
//! - `research/portage/lib/portage/news.py`
//! - `research/portage/lib/portage/tests/news/test_NewsItem.py`

use std::fs;
use std::path::{Path, PathBuf};

use diverge::news::{
    MAX_NEWS_ITEM_BYTES,
    NewsCounts,
    NewsEnvironment,
    NewsError,
    NewsItem,
    NewsItemId,
    NewsManager,
    normalize_profile_path,
    render_check_news,
    render_news_notifications,
};

fn write(path: &Path, contents: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn item_text(restrictions: &str, body: &str) -> String {
    format!(
        "Title: Test item\n\
         Author: Dev <dev@example.com>\n\
         Content-Type: text/plain\n\
         Posted: 2026-07-10\n\
         Revision: 1\n\
         News-Item-Format: 2.0\n\
         {restrictions}\n\
         \n\
         {body}"
    )
}

fn write_item(repo: &Path, name: &str, restrictions: &str) -> PathBuf {
    let path = repo
        .join("metadata/news")
        .join(name)
        .join(format!("{name}.en.txt"));
    write(&path, &item_text(restrictions, "Body text.\n"));
    path
}

fn fixture() -> (tempfile::TempDir, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("var/db/repos/gentoo");
    fs::create_dir_all(repo.join("metadata/news")).unwrap();
    (root, repo)
}

#[test]
fn strict_parser_bounds_headers_and_keeps_body_out_of_restrictions() {
    let text = item_text(
        "Display-If-Installed: >=sys-apps/portage-3\n\
         Display-If-Profile: default/linux/*\n\
         Display-If-Keyword: amd64",
        "Display-If-Keyword: x86\nActual body.\n",
    );
    let item = NewsItem::parse_strict(&text).unwrap();
    assert_eq!(item.title, "Test item");
    assert_eq!(item.revision, 1);
    assert_eq!(item.body, "Display-If-Keyword: x86\nActual body.\n");
    assert_eq!(item.display_if_keyword, ["amd64"]);

    let environment = NewsEnvironment {
        installed: vec!["sys-apps/portage-3.1".to_string()],
        keyword: "amd64".to_string(),
        profile: Some("default/linux/amd64/23.0".to_string()),
    };
    assert!(item.is_relevant(&environment));

    assert!(NewsItem::parse_strict("News-Item-Format: 2.0\nbody").is_err());
    assert!(NewsItem::parse_strict(&item_text("Display-If-Installed: a", "body")).is_err());
    assert!(NewsItem::parse_strict(&item_text("News-Item-Format: 2.0", "body")).is_err());
    assert!(NewsItem::parse_bytes(&vec![b'x'; MAX_NEWS_ITEM_BYTES as usize + 1]).is_err());

    let format_one_slot = item_text("Display-If-Installed: sys-apps/portage:0", "body")
        .replace("News-Item-Format: 2.0", "News-Item-Format: 1.0");
    assert!(NewsItem::parse_strict(&format_one_slot).is_err());
    assert!(
        NewsItem::parse_strict(&item_text(
            "Display-If-Installed: sys-apps/portage:0",
            "body"
        ))
        .is_ok()
    );
}

#[test]
fn restriction_types_are_anded_and_values_of_one_type_are_ored() {
    let item = NewsItem::parse_strict(&item_text(
        "Display-If-Installed: dev-util/pkgdev\n\
         Display-If-Installed: sys-apps/portage\n\
         Display-If-Keyword: amd64\n\
         Display-If-Profile: default/linux/*",
        "body",
    ))
    .unwrap();
    let matching = NewsEnvironment {
        installed: vec!["sys-apps/portage-3.0".to_string()],
        keyword: "amd64".to_string(),
        profile: Some("default/linux/amd64".to_string()),
    };
    assert!(item.is_relevant(&matching));
    assert!(!item.is_relevant(&NewsEnvironment {
        keyword: "x86".to_string(),
        ..matching
    }));
}

#[test]
fn update_mark_read_and_stale_cleanup_use_portage_state_files() {
    let (root, repo) = fixture();
    write_item(&repo, "2026-03-z", "");
    write_item(&repo, "2026-01-a", "");
    write_item(&repo, "2026-02-b", "Display-If-Keyword: x86");
    let manager = NewsManager::new(root.path(), "gentoo", &repo).unwrap();

    let first = manager
        .update(
            &NewsEnvironment {
                keyword: "amd64".to_string(),
                ..NewsEnvironment::default()
            },
            false,
        )
        .unwrap();
    assert_eq!(
        first.unread,
        [
            NewsItemId::new("gentoo", "2026-01-a").unwrap(),
            NewsItemId::new("gentoo", "2026-03-z").unwrap(),
        ]
    );
    assert!(first.issues.is_empty());
    assert_eq!(
        fs::read_to_string(manager.unread_path()).unwrap(),
        "2026-01-a\n2026-03-z\n"
    );
    assert_eq!(
        fs::read_to_string(manager.skip_path()).unwrap(),
        "2026-01-a\n2026-03-z\n"
    );

    fs::remove_file(manager.skip_path()).unwrap();
    assert_eq!(manager.mark_read(&first.unread, false).unwrap(), 2);
    assert_eq!(
        fs::read_to_string(manager.skip_path()).unwrap(),
        "2026-01-a\n2026-03-z\n"
    );
    assert!(manager.unread_items().unwrap().is_empty());
    assert_eq!(
        manager
            .update(&NewsEnvironment::default(), false)
            .unwrap()
            .unread_count(),
        0
    );

    let second = manager
        .update(
            &NewsEnvironment {
                keyword: "x86".to_string(),
                ..NewsEnvironment::default()
            },
            false,
        )
        .unwrap();
    assert_eq!(second.unread[0].name, "2026-02-b");

    fs::remove_dir_all(repo.join("metadata/news/2026-02-b")).unwrap();
    assert!(
        manager
            .update(&NewsEnvironment::default(), false)
            .unwrap()
            .unread
            .is_empty()
    );
    assert_eq!(
        fs::read_to_string(manager.skip_path()).unwrap(),
        "2026-01-a\n2026-03-z\n"
    );

    fs::remove_dir_all(repo.join("metadata/news/2026-01-a")).unwrap();
    fs::remove_dir_all(repo.join("metadata/news/2026-03-z")).unwrap();
    manager.update(&NewsEnvironment::default(), false).unwrap();
    assert_eq!(fs::read_to_string(manager.skip_path()).unwrap(), "");
}

#[test]
fn repository_identity_and_messages_match_portage_plain_text() {
    let counts: NewsCounts = vec![
        ("overlay".to_string(), 0),
        ("gentoo".to_string(), 1),
        ("local".to_string(), 2),
    ];
    assert_eq!(
        render_news_notifications(&counts),
        concat!(
            "\n",
            " * IMPORTANT: 1 news items need reading for repository 'gentoo'.\n",
            " * IMPORTANT: 2 news items need reading for repository 'local'.\n",
            " * Use eselect news read to view new items.\n\n",
        )
    );
    assert_eq!(
        render_check_news(&[], false),
        " * No news items were found.\n"
    );
    assert_eq!(render_check_news(&[], true), "");
    assert_ne!(
        NewsItemId::new("gentoo", "same-name").unwrap(),
        NewsItemId::new("overlay", "same-name").unwrap()
    );
}

#[test]
fn discovery_rejects_oversized_items_and_unsafe_paths() {
    let (root, repo) = fixture();
    let oversized = repo.join("metadata/news/too-big/too-big.en.txt");
    fs::create_dir_all(oversized.parent().unwrap()).unwrap();
    let file = fs::File::create(&oversized).unwrap();
    file.set_len(MAX_NEWS_ITEM_BYTES + 1).unwrap();

    let manager = NewsManager::new(root.path(), "gentoo", &repo).unwrap();
    let discovery = manager.discover().unwrap();
    assert!(discovery.items.is_empty());
    assert_eq!(discovery.issues.len(), 1);
    assert!(discovery.issues[0].message.contains("exceeds"));
    assert!(NewsManager::new(root.path(), "../gentoo", &repo).is_err());

    // Without the opt-in, ROOT=/ news state is never written: update takes
    // updateItems' unwritable-directory return (news.py:119-133) and only
    // counts the unread file, so it succeeds instead of failing the action.
    let host_manager = NewsManager::new("/", "gentoo", &repo).unwrap();
    assert!(
        host_manager
            .update(&NewsEnvironment::default(), false)
            .is_ok()
    );
}

/// NewsManager.updateItems returns before scanning when the unread directory
/// is not writable (`if not os.access(self.unread_path, os.W_OK): return`,
/// news.py:132-133), and getUnreadItems then counts the unread file as it is
/// (news.py:221-236): a new relevant item is neither added nor counted, and
/// the state files are left alone.
#[cfg(unix)]
#[test]
fn unwritable_state_directory_counts_existing_unread_without_scanning() {
    use std::os::unix::fs::PermissionsExt;

    if runs_as_root() {
        // access(2) grants root W_OK on a 0555 directory.
        return;
    }
    let (root, repo) = fixture();
    write(
        &repo.join("metadata/news/2026-05-new/2026-05-new.en.txt"),
        &item_text("", "body"),
    );
    let state = root.path().join("var/lib/gentoo/news");
    fs::create_dir_all(&state).unwrap();
    fs::write(state.join("news-gentoo.unread"), "2026-01-old\n").unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o555)).unwrap();
    let manager = NewsManager::new(root.path(), "gentoo", &repo).unwrap();
    let update = manager.update(&NewsEnvironment::default(), false);
    fs::set_permissions(&state, fs::Permissions::from_mode(0o755)).unwrap();
    let names: Vec<_> = update
        .unwrap()
        .unread
        .into_iter()
        .map(|item| item.name)
        .collect();
    assert_eq!(names, ["2026-01-old"]);
    assert!(!state.join("news-gentoo.skip").exists());
}

fn runs_as_root() -> bool {
    fs::metadata("/proc/self")
        .map(|metadata| std::os::unix::fs::MetadataExt::uid(&metadata) == 0)
        .unwrap_or(false)
}

#[cfg(unix)]
#[test]
fn symlinked_items_and_state_directories_are_not_followed() {
    use std::os::unix::fs::symlink;

    let (root, repo) = fixture();
    let outside = tempfile::tempdir().unwrap();
    write(
        &outside.path().join("linked.en.txt"),
        &item_text("", "body"),
    );
    symlink(outside.path(), repo.join("metadata/news/linked")).unwrap();

    let manager = NewsManager::new(root.path(), "gentoo", &repo).unwrap();
    let discovery = manager.discover().unwrap();
    assert!(discovery.items.is_empty());
    assert_eq!(discovery.issues.len(), 1);
    assert!(discovery.issues[0].message.contains("symlink"));

    let unsafe_root = tempfile::tempdir().unwrap();
    let unsafe_repo = unsafe_root.path().join("repo");
    fs::create_dir_all(unsafe_repo.join("metadata/news")).unwrap();
    fs::create_dir_all(unsafe_root.path().join("var/lib/gentoo")).unwrap();
    let escaped_state = tempfile::tempdir().unwrap();
    symlink(
        escaped_state.path(),
        unsafe_root.path().join("var/lib/gentoo/news"),
    )
    .unwrap();
    let manager = NewsManager::new(unsafe_root.path(), "gentoo", &unsafe_repo).unwrap();
    assert!(matches!(
        manager.update(&NewsEnvironment::default(), false),
        Err(NewsError::UnsafePath { .. })
    ));
    assert_eq!(fs::read_dir(escaped_state.path()).unwrap().count(), 0);
}

#[test]
fn profile_paths_are_relative_to_the_main_repository() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    let profile = repo.join("profiles/default/linux/amd64");
    fs::create_dir_all(&profile).unwrap();
    assert_eq!(
        normalize_profile_path(&repo, &profile).unwrap(),
        "default/linux/amd64"
    );
}
