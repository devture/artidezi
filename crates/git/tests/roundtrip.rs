// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! End-to-end Git flow without any forge: source repo → bare cache → snapshot bundle → agent
//! checkout → commits → series collection → series bundle → cache → inspection → re-creation →
//! push to a bare "forge" repository.

use std::fs;
use std::path::Path;

use artidezi_git::cache::BareCache;
use artidezi_git::publish::{ContentRules, inspect, recreate, recreate_rebased};
use artidezi_git::series::{CollectLimits, collect};
use artidezi_git::workspace::{InputRefSpec, prepare_checkout};
use artidezi_git::{Identity, bundle};
use git2::{Oid, Repository, Signature};

fn commit_file(repo: &Repository, path: &str, content: &str, message: &str) -> Oid {
    let workdir = repo.workdir().unwrap();
    let full = workdir.join(path);
    fs::create_dir_all(full.parent().unwrap()).unwrap();
    fs::write(&full, content).unwrap();
    let mut index = repo.index().unwrap();
    index.add_path(Path::new(path)).unwrap();
    index.write().unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    let sig = Signature::now("Agent", "agent@invalid").unwrap();
    let parents: Vec<git2::Commit> = repo
        .head()
        .ok()
        .and_then(|h| h.peel_to_commit().ok())
        .into_iter()
        .collect();
    let parent_refs: Vec<&git2::Commit> = parents.iter().collect();
    repo.commit(Some("HEAD"), &sig, &sig, message, &tree, &parent_refs)
        .unwrap()
}

fn limits() -> CollectLimits {
    CollectLimits {
        max_commits: 10,
        max_commit_message_bytes: 1024,
    }
}

#[test]
fn rebased_recreation_applies_a_clean_series_to_a_new_base() {
    let dir = tempfile::tempdir().unwrap();
    let source = Repository::init_opts(
        dir.path().join("source"),
        git2::RepositoryInitOptions::new()
            .initial_head("main")
            .unwrap(),
    )
    .unwrap();
    let base = commit_file(&source, "README.md", "base", "Base");
    let patch = commit_file(&source, "README.md", "adapted", "Adapt");
    source
        .reference("refs/heads/target", base, true, "target")
        .unwrap();
    source.set_head("refs/heads/target").unwrap();
    source.checkout_head(None).unwrap();
    let target = commit_file(&source, "unrelated.txt", "unrelated", "Unrelated");

    let cache = BareCache::open_or_init(&dir.path().join("cache")).unwrap();
    cache
        .fetch(
            source.path().to_str().unwrap(),
            &["+refs/heads/*:refs/heads/*"],
            None,
        )
        .unwrap();
    let bot = Identity {
        name: "ArtiDezi".into(),
        email: "bot@invalid".into(),
    };
    let recreated = recreate_rebased(cache.repo(), target, &[patch], &bot).unwrap();
    let commit = cache.repo().find_commit(recreated[0]).unwrap();
    assert_eq!(commit.parent_id(0).unwrap(), target);
    let tree = commit.tree().unwrap();
    let readme = cache
        .repo()
        .find_blob(tree.get_name("README.md").unwrap().id())
        .unwrap();
    assert_eq!(readme.content(), b"adapted");
    assert!(tree.get_name("unrelated.txt").is_some());
}

#[test]
fn rebased_recreation_refuses_to_follow_a_rename_to_another_file() {
    let dir = tempfile::tempdir().unwrap();
    let repo = Repository::init(dir.path()).unwrap();
    let base = commit_file(&repo, "README.md", "one\ntwo\nthree\n", "Base");
    let patch = commit_file(&repo, "README.md", "one\ntwo\nthree\nfour\n", "Adapt");
    repo.reference("refs/heads/target", base, true, "target")
        .unwrap();
    repo.set_head("refs/heads/target").unwrap();
    repo.reset(
        repo.find_commit(base).unwrap().as_object(),
        git2::ResetType::Hard,
        None,
    )
    .unwrap();
    let mut index = repo.index().unwrap();
    index.remove_path(Path::new("README.md")).unwrap();
    index.write().unwrap();
    let target = commit_file(&repo, "protected.md", "one\ntwo\nthree\n", "Rename");
    let bot = Identity {
        name: "ArtiDezi".into(),
        email: "bot@invalid".into(),
    };
    let error = recreate_rebased(&repo, target, &[patch], &bot).unwrap_err();
    assert!(error.to_string().contains("renamed"), "{error}");
}

#[test]
fn push_lease_refuses_a_stale_head_and_an_unexpected_existing_branch() {
    let dir = tempfile::tempdir().unwrap();
    let source = Repository::init_opts(
        dir.path().join("source"),
        git2::RepositoryInitOptions::new()
            .initial_head("main")
            .unwrap(),
    )
    .unwrap();
    let first = commit_file(&source, "README.md", "first", "First");
    let second = commit_file(&source, "README.md", "second", "Second");
    let cache = BareCache::open_or_init(&dir.path().join("cache")).unwrap();
    cache
        .fetch(
            source.path().to_str().unwrap(),
            &["refs/heads/main:refs/heads/main"],
            None,
        )
        .unwrap();
    let remote = Repository::init_bare(dir.path().join("remote.git")).unwrap();
    let url = remote.path().to_str().unwrap();
    cache
        .push_with_lease(url, "refs/heads/main:refs/heads/main", None, Oid::ZERO_SHA1)
        .unwrap();

    // A branch discovered after preflight must not be overwritten, even by a fast-forward.
    assert!(
        cache
            .push_with_lease(url, "refs/heads/main:refs/heads/main", None, Oid::ZERO_SHA1)
            .is_err()
    );
    cache.set_ref("refs/heads/main", first, "revision").unwrap();
    assert!(
        cache
            .push_with_lease(url, "+refs/heads/main:refs/heads/main", None, first)
            .is_err()
    );
    assert_eq!(remote.refname_to_id("refs/heads/main").unwrap(), second);
    assert!(
        cache
            .push(url, "+refs/heads/main:refs/heads/main", None)
            .is_err()
    );
    cache
        .push_with_lease(url, "+refs/heads/main:refs/heads/main", None, second)
        .unwrap();
    assert_eq!(remote.refname_to_id("refs/heads/main").unwrap(), first);
}

#[test]
fn leased_delete_requires_the_recorded_head_and_accepts_an_absent_ref() {
    let dir = tempfile::tempdir().unwrap();
    let source = Repository::init(dir.path().join("source")).unwrap();
    let first = commit_file(&source, "a", "first", "First");
    let second = commit_file(&source, "a", "second", "Second");
    let remote = Repository::init_bare(dir.path().join("remote.git")).unwrap();
    let cache = BareCache::open_or_init(&dir.path().join("cache")).unwrap();
    cache
        .fetch(
            source.path().to_str().unwrap(),
            &["+refs/heads/*:refs/heads/*"],
            None,
        )
        .unwrap();
    let url = remote.path().to_str().unwrap();
    let branch = "refs/heads/artidezi/task";
    cache
        .set_ref("refs/heads/candidate", second, "candidate")
        .unwrap();
    cache
        .push_with_lease(
            url,
            &format!("refs/heads/candidate:{branch}"),
            None,
            Oid::ZERO_SHA1,
        )
        .unwrap();
    let deletion = format!(":{branch}");
    assert!(cache.push(url, &deletion, None).is_err());
    let error = cache
        .push_with_lease(url, &deletion, None, first)
        .unwrap_err();
    assert!(error.to_string().contains("push lease failed"), "{error}");
    assert_eq!(remote.refname_to_id(branch).unwrap(), second);
    cache.push_with_lease(url, &deletion, None, second).unwrap();
    assert!(remote.find_reference(branch).is_err());
    cache.push_with_lease(url, &deletion, None, second).unwrap();
    assert!(remote.find_reference(branch).is_err());
    // Retrying never adopts an OID observed from a recreated branch.
    remote.reference(branch, first, false, "recreated").unwrap();
    assert!(cache.push_with_lease(url, &deletion, None, second).is_err());
    assert_eq!(remote.refname_to_id(branch).unwrap(), first);
}

#[test]
fn full_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();

    // Upstream repository, standing in for the forge.
    let upstream_dir = root.join("upstream");
    let upstream = Repository::init_opts(
        &upstream_dir,
        git2::RepositoryInitOptions::new()
            .initial_head("main")
            .unwrap(),
    )
    .unwrap();
    commit_file(&upstream, "README.md", "hello\n", "Initial");
    let base = commit_file(
        &upstream,
        "defaults/main.yml",
        "version: 1.0.0\n",
        "Add defaults",
    );
    let forge_dir = root.join("forge.git");
    Repository::init_bare(&forge_dir).unwrap();
    let forge_url = forge_dir.to_str().unwrap();

    // Orchestrator cache fetches from the upstream working repository (local path, no creds).
    let cache = BareCache::open_or_init(&root.join("cache")).unwrap();
    cache
        .fetch(
            upstream_dir.to_str().unwrap(),
            &["+refs/heads/main:refs/heads/main"],
            None,
        )
        .unwrap();
    assert_eq!(cache.resolve("refs/heads/main").unwrap(), base);

    // A Renovate-style input ref: one more commit on top of base, supplied read-only.
    let renovate_head = commit_file(
        &upstream,
        "defaults/main.yml",
        "version: 1.1.0\n",
        "Update to 1.1.0",
    );
    cache
        .fetch(
            upstream_dir.to_str().unwrap(),
            &["+refs/heads/main:refs/artidezi/inputs/renovate"],
            None,
        )
        .unwrap();
    cache
        .set_ref("refs/heads/main", base, "pin to task base")
        .unwrap();

    // Snapshot bundle at base and input bundle for the extra commit.
    let snapshot = root.join("snapshot.bundle");
    bundle::create(cache.path(), &snapshot, &["refs/heads/main"]).unwrap();
    let input_bundle = root.join("input.bundle");
    bundle::create(
        cache.path(),
        &input_bundle,
        &[&format!("{base}..refs/artidezi/inputs/renovate")],
    )
    .unwrap();

    // Worker prepares the agent's checkout.
    let checkout_dir = root.join("workspace/repos/role");
    let checkout = prepare_checkout(
        &snapshot,
        &checkout_dir,
        "main",
        base,
        &[InputRefSpec {
            name: "renovate",
            commit: renovate_head,
            bundle_path: &input_bundle,
        }],
        false,
    )
    .unwrap();
    assert_eq!(checkout.head().unwrap().target().unwrap(), base);
    assert_eq!(
        checkout
            .refname_to_id("refs/artidezi/inputs/renovate")
            .unwrap(),
        renovate_head
    );
    assert!(checkout.remotes().unwrap().is_empty());
    assert!(checkout_dir.join("defaults/main.yml").is_file());

    // The agent makes two commits and leaves an untracked scratch file.
    let c1 = commit_file(
        &checkout,
        "defaults/main.yml",
        "version: 1.1.0\n",
        "Update to 1.1.0",
    );
    let c2 = commit_file(&checkout, "docs/notes.md", "adapted\n", "Adapt docs");
    fs::write(checkout_dir.join("scratch.log"), "junk").unwrap();

    let collected = collect(&checkout_dir, "main", base, limits()).unwrap();
    assert!(collected.is_valid(), "{:?}", collected.problems);
    assert_eq!(collected.head, c2);
    assert_eq!(
        collected.commits.iter().map(|c| c.oid).collect::<Vec<_>>(),
        vec![c1, c2]
    );
    assert_eq!(collected.commits[0].parent, base);
    assert_eq!(collected.commits[1].message, "Adapt docs");
    assert_eq!(collected.untracked_files_count, 1);
    assert!(collected.dirty_tracked_files.is_empty());

    // Series bundle goes back to the orchestrator cache under an attempt ref.
    let series_bundle = root.join("series.bundle");
    bundle::create(
        &checkout_dir,
        &series_bundle,
        &[&format!("{base}..refs/heads/main")],
    )
    .unwrap();
    bundle::verify(cache.path(), &series_bundle, None).unwrap();
    bundle::fetch(
        cache.path(),
        &series_bundle,
        &["+refs/heads/main:refs/artidezi/attempts/att_1/role"],
        None,
    )
    .unwrap();
    assert_eq!(
        cache.resolve("refs/artidezi/attempts/att_1/role").unwrap(),
        c2
    );

    // Inspection with path restrictions.
    let rules = ContentRules {
        allowed_paths: None,
        max_file_bytes: 1024,
    };
    assert!(
        inspect(cache.repo(), base, &[c1, c2], &rules)
            .unwrap()
            .is_empty()
    );
    let strict = ContentRules {
        allowed_paths: Some(vec!["defaults/**".into()]),
        max_file_bytes: 1024,
    };
    let problems = inspect(cache.repo(), base, &[c1, c2], &strict).unwrap();
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].contains("docs/notes.md"));
    let wrong_order = inspect(cache.repo(), base, &[c2, c1], &rules).unwrap();
    assert!(wrong_order[0].contains("does not follow"));

    // Re-creation with the bot identity, then push to the forge.
    let bot = Identity {
        name: "ArtiDezi".into(),
        email: "bot@invalid".into(),
    };
    let recreated = recreate(cache.repo(), base, &[c1, c2], &bot).unwrap();
    assert_eq!(recreated.len(), 2);
    assert_ne!(recreated, vec![c1, c2]);
    let last = cache.repo().find_commit(recreated[1]).unwrap();
    assert_eq!(last.author().name().unwrap(), "ArtiDezi");
    assert_eq!(last.message().unwrap(), "Adapt docs");
    assert_eq!(
        last.tree_id(),
        cache.repo().find_commit(c2).unwrap().tree_id()
    );
    assert_eq!(last.parent_id(0).unwrap(), recreated[0]);

    cache
        .set_ref("refs/artidezi/publish/att_1", recreated[1], "publish")
        .unwrap();
    cache
        .push(
            forge_url,
            "refs/artidezi/publish/att_1:refs/heads/artidezi/tsk_1",
            None,
        )
        .unwrap();
    let forge = Repository::open_bare(&forge_dir).unwrap();
    assert_eq!(
        forge.refname_to_id("refs/heads/artidezi/tsk_1").unwrap(),
        recreated[1]
    );

    // A non-fast-forward push is refused rather than forced.
    cache
        .set_ref("refs/artidezi/publish/att_2", recreated[0], "publish older")
        .unwrap();
    assert!(
        cache
            .push(
                forge_url,
                "refs/artidezi/publish/att_2:refs/heads/artidezi/tsk_1",
                None
            )
            .is_err()
    );
}

#[test]
fn collection_reports_problems() {
    let dir = tempfile::tempdir().unwrap();
    let repo = Repository::init_opts(
        dir.path(),
        git2::RepositoryInitOptions::new()
            .initial_head("main")
            .unwrap(),
    )
    .unwrap();
    let base = commit_file(&repo, "a", "1", "base");
    commit_file(&repo, "a", "2", "change");
    fs::write(dir.path().join("a"), "3").unwrap();
    let collected = collect(dir.path(), "main", base, limits()).unwrap();
    assert_eq!(collected.dirty_tracked_files, vec!["a".to_string()]);
    assert!(!collected.is_valid());

    fs::write(dir.path().join("a"), "2").unwrap();
    // Make the tracked file's cached stat information stale without changing its content.
    fs::File::open(dir.path().join("a"))
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH)
        .unwrap();
    let index_path = repo.path().join("index");
    let index_before = fs::read(&index_path).unwrap();
    let collected = collect(dir.path(), "other", base, limits()).unwrap();
    assert!(collected.dirty_tracked_files.is_empty());
    assert_eq!(fs::read(index_path).unwrap(), index_before);
    assert!(collected.problems[0].contains("instead of refs/heads/other"));

    // Too many commits.
    for i in 0..3 {
        commit_file(&repo, "a", &format!("{i}"), "more");
    }
    let collected = collect(
        dir.path(),
        "main",
        base,
        CollectLimits {
            max_commits: 2,
            max_commit_message_bytes: 1024,
        },
    )
    .unwrap();
    assert!(
        collected
            .problems
            .iter()
            .any(|p| p.contains("exceeds 2 commits"))
    );

    // Base rewritten away: walk never reaches it.
    let unrelated = Oid::from_str(&"9".repeat(40)).unwrap();
    let collected = collect(dir.path(), "main", unrelated, limits()).unwrap();
    assert!(!collected.is_valid());
}

#[test]
fn inspection_reports_a_non_canonical_file_mode_instead_of_panicking() {
    let dir = tempfile::tempdir().unwrap();
    let repo = Repository::init(dir.path()).unwrap();
    let base = commit_file(&repo, "a.txt", "a\n", "base");
    let blob = repo.blob(b"target").unwrap();
    let mut entry = b"120777 link\0".to_vec();
    entry.extend_from_slice(blob.as_bytes());
    let tree = repo
        .odb()
        .unwrap()
        .write(git2::ObjectType::Tree, &entry)
        .unwrap();
    let tree = repo.find_tree(tree).unwrap();
    let sig = Signature::now("Agent", "agent@invalid").unwrap();
    let parent = repo.find_commit(base).unwrap();
    let commit = repo
        .commit(None, &sig, &sig, "odd mode", &tree, &[&parent])
        .unwrap();

    let problems = inspect(
        &repo,
        base,
        &[commit],
        &ContentRules {
            allowed_paths: None,
            max_file_bytes: 1024,
        },
    )
    .unwrap();

    assert!(problems.iter().any(|p| p.contains("invalid file mode")));
}

#[test]
fn bundle_operations_stop_at_their_timeout() {
    let dir = tempfile::tempdir().unwrap();
    Repository::init(dir.path()).unwrap();
    // Opening a FIFO without a writer blocks, so Git outlives any timeout instead of racing it.
    let path = dir.path().join("series.bundle");
    nix::unistd::mkfifo(&path, nix::sys::stat::Mode::S_IRWXU).unwrap();

    let started = std::time::Instant::now();
    let error = bundle::verify(
        dir.path(),
        &path,
        Some(std::time::Duration::from_millis(100)),
    )
    .unwrap_err();

    assert!(error.to_string().contains("timed out"), "{error}");
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
}

#[test]
fn bundle_fetch_leaves_no_automatic_maintenance_behind() {
    let dir = tempfile::tempdir().unwrap();
    let source = Repository::init(dir.path().join("source")).unwrap();
    commit_file(&source, "README.md", "base", "Base");
    let bundle_path = dir.path().join("snapshot.bundle");
    bundle::create(source.workdir().unwrap(), &bundle_path, &["--all"]).unwrap();

    // Force synchronous commit-graph maintenance on every automatic run, so that a fetch which
    // still triggers it writes the graph before returning instead of racing in the background.
    let dest = Repository::init(dir.path().join("dest")).unwrap();
    let mut config = dest.config().unwrap();
    config.set_bool("maintenance.autoDetach", false).unwrap();
    config
        .set_bool("maintenance.commit-graph.enabled", true)
        .unwrap();
    config.set_i32("maintenance.commit-graph.auto", -1).unwrap();

    bundle::fetch(
        dest.workdir().unwrap(),
        &bundle_path,
        &["refs/heads/*:refs/fetched/*"],
        None,
    )
    .unwrap();
    let info = dest.path().join("objects/info");
    assert!(!info.join("commit-graph").exists());
    assert!(!info.join("commit-graphs").exists());
}

#[test]
fn tags_reach_a_checkout_only_when_asked_for_and_follow_the_upstream() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let upstream_dir = root.join("upstream");
    let upstream = Repository::init_opts(
        &upstream_dir,
        git2::RepositoryInitOptions::new()
            .initial_head("main")
            .unwrap(),
    )
    .unwrap();
    let first = commit_file(&upstream, "app.txt", "1\n", "First");
    let tag = |name: &str, oid: Oid, annotated: bool| {
        let object = upstream.find_object(oid, None).unwrap();
        if annotated {
            let signature = git2::Signature::now("Upstream", "up@invalid").unwrap();
            upstream
                .tag(name, &object, &signature, "release", true)
                .unwrap();
        } else {
            upstream.tag_lightweight(name, &object, true).unwrap();
        }
    };
    tag("v1", first, true);
    tag("gone", first, false);
    // A release off the branch, as of a maintenance branch that no longer exists.
    let hotfix = commit_file(&upstream, "app.txt", "1.1\n", "Hotfix");
    tag("v1.1", hotfix, false);
    let first_commit = upstream.find_object(first, None).unwrap();
    upstream
        .reset(&first_commit, git2::ResetType::Hard, None)
        .unwrap();
    let head = commit_file(&upstream, "app.txt", "2\n", "Second");
    tag("moved", first, false);

    let cache = BareCache::open_or_init(&root.join("cache")).unwrap();
    let refspecs = [
        "+refs/heads/main:refs/heads/main",
        "+refs/tags/*:refs/tags/*",
    ];
    let url = upstream_dir.to_str().unwrap();
    cache.fetch_pruning(url, &refspecs, None).unwrap();
    assert!(cache.resolve("refs/tags/gone").is_ok());
    upstream.tag_delete("gone").unwrap();
    tag("moved", head, false);
    cache.fetch_pruning(url, &refspecs, None).unwrap();

    let snapshot = root.join("snapshot.bundle");
    bundle::create(cache.path(), &snapshot, &["refs/heads/main", "--tags"]).unwrap();
    let with = prepare_checkout(&snapshot, &root.join("with"), "main", head, &[], true).unwrap();
    let names = with.tag_names(None).unwrap();
    let names = names.iter().collect::<Result<Vec<_>, _>>().unwrap();
    assert_eq!(names, ["moved", "v1", "v1.1"]);
    for (name, oid) in [("moved", head), ("v1", first), ("v1.1", hotfix)] {
        let reference = with.find_reference(&format!("refs/tags/{name}")).unwrap();
        assert_eq!(reference.peel_to_commit().unwrap().id(), oid);
    }
    assert_eq!(with.head().unwrap().target().unwrap(), head);
    assert!(with.remotes().unwrap().is_empty());
    let without =
        prepare_checkout(&snapshot, &root.join("without"), "main", head, &[], false).unwrap();
    assert_eq!(without.tag_names(None).unwrap().len(), 0);

    // A branch that is gone upstream is not taken from the cache.
    upstream
        .reference("refs/heads/other", head, true, "test")
        .unwrap();
    upstream.set_head("refs/heads/other").unwrap();
    upstream
        .find_reference("refs/heads/main")
        .unwrap()
        .delete()
        .unwrap();
    let _ = cache.fetch_pruning(url, &refspecs, None);
    assert!(cache.resolve("refs/heads/main").is_err());
}
