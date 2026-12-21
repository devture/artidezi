// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! Forge contract suite against a real Forgejo. Runs only when `ARTIDEZI_FORGEJO_URL`,
//! `ARTIDEZI_FORGEJO_TOKEN` and `ARTIDEZI_FORGEJO_USER` are set; `scripts/forgejo-test.sh` starts a
//! throwaway container and sets them. Every run creates its own private repository.

use std::fs;
use std::path::Path;

use artidezi_forge::forgejo::ForgejoForge;
use artidezi_forge::*;
use artidezi_git::cache::BareCache;
use git2::{Oid, Repository, Signature};

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn commit_file(repo: &Repository, path: &str, content: &str, message: &str) -> Oid {
    let workdir = repo.workdir().unwrap();
    let full = workdir.join(path);
    fs::create_dir_all(full.parent().unwrap()).unwrap();
    fs::write(&full, content).unwrap();
    let mut index = repo.index().unwrap();
    index.add_path(Path::new(path)).unwrap();
    index.write().unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    let sig = Signature::now("Test", "test@invalid").unwrap();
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

/// A raw API call as another Forgejo user, for effects ArtiDezi itself never performs.
fn api_as(url: &str, token: &str, method: &str, path: &str, body: serde_json::Value) -> String {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .into();
    let uri = format!("{url}/api/v1{path}");
    let auth = format!("token {token}");
    let mut response = match method {
        "POST" => agent
            .post(&uri)
            .header("Authorization", &auth)
            .send_json(body),
        "PUT" => agent
            .put(&uri)
            .header("Authorization", &auth)
            .send_json(body),
        "PATCH" => agent
            .patch(&uri)
            .header("Authorization", &auth)
            .send_json(body),
        "DELETE" => agent.delete(&uri).header("Authorization", &auth).call(),
        "GET" => agent.get(&uri).header("Authorization", &auth).call(),
        _ => unreachable!(),
    }
    .unwrap();
    let status = response.status().as_u16();
    let text = response.body_mut().read_to_string().unwrap();
    assert!(
        (200..300).contains(&status),
        "{method} {path}: {status} {text}"
    );
    text
}

fn other_user(prefix: &str) -> (String, String) {
    (
        env(&format!("ARTIDEZI_FORGEJO_{prefix}_USER"))
            .expect("run through scripts/forgejo-test.sh"),
        env(&format!("ARTIDEZI_FORGEJO_{prefix}_TOKEN"))
            .expect("run through scripts/forgejo-test.sh"),
    )
}

#[test]
fn forgejo_contract() {
    let (Some(url), Some(token), Some(user)) = (
        env("ARTIDEZI_FORGEJO_URL"),
        env("ARTIDEZI_FORGEJO_TOKEN"),
        env("ARTIDEZI_FORGEJO_USER"),
    ) else {
        eprintln!("skipping: ARTIDEZI_FORGEJO_* not set");
        return;
    };
    let forge = ForgejoForge::new(&url, &token, &user);
    let name = format!("artidezi-test-{}", std::process::id());
    let remote = forge.create_repository(&name, "main").unwrap();
    assert_eq!(remote, format!("{user}/{name}"));

    // Push a base and a feature branch through the orchestrator's cache, as publication does.
    let dir = tempfile::tempdir().unwrap();
    let work = Repository::init_opts(
        dir.path().join("work"),
        git2::RepositoryInitOptions::new()
            .initial_head("main")
            .unwrap(),
    )
    .unwrap();
    let base = commit_file(&work, "README.md", "hello\n", "Initial");
    let feature = commit_file(
        &work,
        "defaults/main.yml",
        "version: 1.1.0\n",
        "Update to 1.1.0",
    );
    let cache = BareCache::open_or_init(&dir.path().join("cache")).unwrap();
    cache
        .fetch(
            work.path().to_str().unwrap(),
            &["+refs/heads/main:refs/heads/main"],
            None,
        )
        .unwrap();
    cache.set_ref("refs/artidezi/base", base, "").unwrap();
    let creds = forge.git_credentials(&remote).unwrap();
    // auto_init created an initial commit on main; our base replaces it (force) to keep the test
    // self-contained. Real publication never forces target branches.
    cache
        .push_with_lease(
            &forge.clone_url(&remote),
            "+refs/artidezi/base:refs/heads/main",
            creds.as_ref(),
            Oid::from_str(forge.branch_head(&remote, "main").unwrap().as_str()).unwrap(),
        )
        .unwrap();
    cache
        .push(
            &forge.clone_url(&remote),
            "refs/heads/main:refs/heads/artidezi/test",
            creds.as_ref(),
        )
        .unwrap();

    assert_eq!(
        forge.branch_head(&remote, "main").unwrap().as_str(),
        base.to_string()
    );
    assert_eq!(
        forge
            .branch_head(&remote, "artidezi/test")
            .unwrap()
            .as_str(),
        feature.to_string()
    );
    assert!(matches!(
        forge.branch_head(&remote, "nope"),
        Err(ForgeError::NotFound { .. })
    ));

    let mr = forge
        .create_merge_request(
            &remote,
            &NewMergeRequest {
                title: "Update to 1.1.0".into(),
                body: "body v1".into(),
                source_branch: "artidezi/test".into(),
                target_branch: "main".into(),
                draft: false,
            },
        )
        .unwrap();
    assert_eq!(mr.author_login, user);
    assert_eq!(mr.head_commit.as_str(), feature.to_string());
    assert_eq!(mr.state, MergeRequestState::Open);
    assert_eq!(mr.checks, ChecksState::Absent);
    assert!(mr.url.starts_with(&url), "{}", mr.url);
    let review = forge
        .create_comment_review(
            &remote,
            mr.number,
            &mr.head_commit,
            "Informational assessment only.",
        )
        .unwrap();
    assert_eq!(review.author_login, user);
    assert_eq!(
        forge.list_reviews(&remote, mr.number).unwrap(),
        vec![review.clone()]
    );
    // Another reviewer's decisions are visible to the merge gate, including a later dismissal.
    let (maintainer, maintainer_token) = other_user("MAINTAINER");
    forge.add_collaborator(&remote, &maintainer).unwrap();
    ForgejoForge::new(&url, &maintainer_token, &maintainer)
        .submit_review_for_test(
            &remote,
            mr.number,
            &mr.head_commit,
            "REQUEST_CHANGES",
            "Needs a fix.",
        )
        .unwrap();
    let reviews = forge.list_reviews(&remote, mr.number).unwrap();
    assert_eq!(reviews.len(), 2, "{reviews:?}");
    assert_eq!(reviews[0], review);
    assert_eq!(reviews[1].author_login, maintainer);
    assert_eq!(reviews[1].state, ReviewState::ChangesRequested);
    api_as(
        &url,
        &token,
        "POST",
        &format!(
            "/repos/{remote}/pulls/{}/reviews/{}/dismissals",
            mr.number, reviews[1].id
        ),
        serde_json::json!({"message": "Addressed."}),
    );
    assert_eq!(
        forge.list_reviews(&remote, mr.number).unwrap()[1].state,
        ReviewState::Dismissed
    );
    assert_eq!(
        forge
            .proposals_for_branch(&remote, "artidezi/test")
            .unwrap()
            .len(),
        1
    );
    // Source snapshots fetch the provider's PR ref from the configured target repository.
    let pr_ref = forge.merge_request_ref(&remote, mr.number).unwrap();
    cache
        .fetch(
            &forge.clone_url(&remote),
            &[&format!("+{pr_ref}:refs/artidezi/source")],
            forge.git_credentials(&remote).unwrap().as_ref(),
        )
        .unwrap();
    assert_eq!(
        Repository::open_bare(cache.path())
            .unwrap()
            .refname_to_id("refs/artidezi/source")
            .unwrap(),
        feature
    );

    forge
        .update_merge_request(&remote, mr.number, "Update to 1.1.0 (revised)", "body v2")
        .unwrap();
    let fetched = forge.get_merge_request(&remote, mr.number).unwrap();
    assert_eq!(fetched.title, "Update to 1.1.0 (revised)");
    assert_eq!(fetched.body, "body v2");

    cache
        .push(
            &forge.clone_url(&remote),
            "refs/heads/main:refs/heads/artidezi/superseded",
            creds.as_ref(),
        )
        .unwrap();
    let superseded = forge
        .create_merge_request(
            &remote,
            &NewMergeRequest {
                title: "Superseded adaptation".into(),
                body: "body".into(),
                source_branch: "artidezi/superseded".into(),
                target_branch: "main".into(),
                draft: false,
            },
        )
        .unwrap();
    let expected = ExpectedProposal {
        number: superseded.number,
        source_branch: "artidezi/superseded",
        target_branch: "main",
        head: &superseded.head_commit,
    };
    let older = artidezi_contract::common::CommitSha(base.to_string());
    for wrong in [
        ExpectedProposal {
            head: &older,
            ..expected
        },
        ExpectedProposal {
            source_branch: "artidezi/test",
            ..expected
        },
        ExpectedProposal {
            target_branch: "artidezi/test",
            ..expected
        },
    ] {
        assert!(
            forge
                .close_merge_request(&remote, &wrong, "Superseded.")
                .is_err()
        );
    }
    assert_eq!(
        forge
            .get_merge_request(&remote, superseded.number)
            .unwrap()
            .state,
        MergeRequestState::Open
    );
    forge
        .close_merge_request(&remote, &expected, "Superseded by a newer source.")
        .unwrap();
    assert_eq!(
        forge
            .get_merge_request(&remote, superseded.number)
            .unwrap()
            .state,
        MergeRequestState::Closed
    );
    assert!(
        forge
            .close_merge_request(&remote, &expected, "Again.")
            .is_err()
    );

    let open = forge
        .list_open_merge_requests(&remote, Some(&user))
        .unwrap();
    assert_eq!(open.len(), 1);
    assert!(
        forge
            .list_open_merge_requests(&remote, Some("someone-else"))
            .unwrap()
            .is_empty()
    );

    // ArtiDezi's own proposal merges only with green checks: none, pending or failed are refused.
    assert_eq!(
        forge.get_merge_request(&remote, mr.number).unwrap().checks,
        ChecksState::Absent
    );
    for state in [None, Some("pending"), Some("failure")] {
        if let Some(state) = state {
            forge
                .set_commit_status(&remote, &feature.to_string(), state, "ci/test")
                .unwrap();
        }
        assert!(matches!(
            forge.merge(&remote, mr.number, &mr.head_commit, MergeMethod::Rebase),
            Err(ForgeError::Other(_))
        ));
    }
    forge
        .set_commit_status(&remote, &feature.to_string(), "success", "ci/test")
        .unwrap();
    assert_eq!(
        forge.get_merge_request(&remote, mr.number).unwrap().checks,
        ChecksState::Success
    );

    let stale = artidezi_contract::common::CommitSha(base.to_string());
    assert!(matches!(
        forge.merge(&remote, mr.number, &stale, MergeMethod::Rebase),
        Err(ForgeError::HeadMoved { .. })
    ));
    // Review/status changes queue Forgejo's asynchronous mergeability recalculation.
    let mut merged = None;
    for _ in 0..30 {
        match forge.merge(&remote, mr.number, &mr.head_commit, MergeMethod::Rebase) {
            Ok(head) => {
                merged = Some(head);
                break;
            }
            Err(ForgeError::NotMergeable(_, reason))
                if reason.contains("Please try again later") =>
            {
                std::thread::sleep(std::time::Duration::from_millis(100))
            }
            other => panic!("unexpected fixture merge result: {other:?}"),
        }
    }
    let merged = merged.expect("Forgejo mergeability should settle within three seconds");
    assert_eq!(
        merged.as_str(),
        feature.to_string(),
        "rebase of a fast-forwardable branch keeps the commit"
    );
    assert_eq!(
        forge.get_merge_request(&remote, mr.number).unwrap().state,
        MergeRequestState::Merged
    );
    assert!(
        forge
            .list_open_merge_requests(&remote, None)
            .unwrap()
            .is_empty()
    );

    forge.create_tag(&remote, "v1.1.0-0", &merged).unwrap();
    assert!(forge.create_tag(&remote, "v1.1.0-0", &merged).is_err());
    let push_credentials = forge.git_push_credentials(&remote).unwrap();
    cache
        .push_with_lease(
            &forge.clone_url(&remote),
            ":refs/heads/artidezi/test",
            push_credentials.as_ref(),
            feature,
        )
        .unwrap();
    // A lost deletion response can be retried with the original lease.
    cache
        .push_with_lease(
            &forge.clone_url(&remote),
            ":refs/heads/artidezi/test",
            push_credentials.as_ref(),
            feature,
        )
        .unwrap();
    assert!(matches!(
        forge.branch_head(&remote, "artidezi/test"),
        Err(ForgeError::NotFound { .. })
    ));
}

#[test]
fn forgejo_source_approval_and_merge_contract() {
    let (Some(url), Some(token), Some(user)) = (
        env("ARTIDEZI_FORGEJO_URL"),
        env("ARTIDEZI_FORGEJO_TOKEN"),
        env("ARTIDEZI_FORGEJO_USER"),
    ) else {
        eprintln!("skipping: ARTIDEZI_FORGEJO_* not set");
        return;
    };
    let (renovate_user, renovate_token) = other_user("RENOVATE");
    let plain = ForgejoForge::new(&url, &token, &user);
    let remote = plain
        .create_repository(&format!("artidezi-actions-{}", std::process::id()), "main")
        .unwrap();
    plain.add_collaborator(&remote, &renovate_user).unwrap();
    let forge = ForgejoForge::new(&url, &token, &user).with_source_actions(
        [remote.to_uppercase()],
        [(remote.clone(), renovate_user.to_uppercase())]
            .into_iter()
            .collect(),
    );
    // Merge authority names authors, not repositories: another author is refused even when green.
    let mut other_authors = SourceMergeAuthors::default();
    other_authors.allow(&remote, MergeAuthor::Login("someone-else".into()));
    other_authors.allow(
        &remote,
        MergeAuthor::Pattern(regex::Regex::new("^(?i:someone-.*)$").unwrap()),
    );
    let other_author =
        ForgejoForge::new(&url, &token, &user).with_source_actions([remote.clone()], other_authors);
    let renovate = ForgejoForge::new(&url, &renovate_token, &renovate_user);

    // The bot pushes a branch; the Renovate-style user opens the pull request from it.
    let dir = tempfile::tempdir().unwrap();
    let cache = BareCache::open_or_init(&dir.path().join("cache")).unwrap();
    let creds = plain.git_credentials(&remote).unwrap();
    cache
        .fetch(
            &plain.clone_url(&remote),
            &["+refs/heads/main:refs/heads/main"],
            creds.as_ref(),
        )
        .unwrap();
    let repo = Repository::open_bare(cache.path()).unwrap();
    let parent = repo
        .find_reference("refs/heads/main")
        .unwrap()
        .peel_to_commit()
        .unwrap();
    let mut tree = repo.treebuilder(Some(&parent.tree().unwrap())).unwrap();
    tree.insert("lib.txt", repo.blob(b"2.0\n").unwrap(), 0o100644)
        .unwrap();
    let tree = repo.find_tree(tree.write().unwrap()).unwrap();
    let sig = Signature::now("Renovate", "renovate@invalid").unwrap();
    let update = repo
        .commit(None, &sig, &sig, "Update lib", &tree, &[&parent])
        .unwrap();
    cache
        .set_ref("refs/heads/renovate/lib", update, "")
        .unwrap();
    cache
        .push(
            &plain.clone_url(&remote),
            "refs/heads/renovate/lib:refs/heads/renovate/lib",
            creds.as_ref(),
        )
        .unwrap();
    let pull = renovate
        .create_merge_request(
            &remote,
            &NewMergeRequest {
                title: "Update lib".into(),
                body: "Automated update.".into(),
                source_branch: "renovate/lib".into(),
                target_branch: "main".into(),
                draft: false,
            },
        )
        .unwrap();
    assert_eq!(pull.author_login, renovate_user);
    let head = pull.head_commit.clone();
    let stale = artidezi_contract::common::CommitSha(parent.id().to_string());

    // Without configured authority, or without green checks, nothing is approved or merged.
    assert!(
        plain
            .create_approval_review(&remote, pull.number, &head, "Approve.")
            .is_err()
    );
    assert!(
        plain
            .merge(&remote, pull.number, &head, MergeMethod::Merge)
            .is_err()
    );
    assert!(
        forge
            .create_approval_review(&remote, pull.number, &head, "Approve.")
            .is_err()
    );
    assert!(
        forge
            .merge(&remote, pull.number, &head, MergeMethod::Merge)
            .is_err()
    );
    plain
        .set_commit_status(&remote, head.as_str(), "pending", "ci/slow")
        .unwrap();
    plain
        .set_commit_status(&remote, head.as_str(), "success", "ci/test")
        .unwrap();
    assert_eq!(
        forge
            .get_merge_request(&remote, pull.number)
            .unwrap()
            .checks,
        ChecksState::Pending
    );
    assert!(
        forge
            .create_approval_review(&remote, pull.number, &head, "Approve.")
            .is_err()
    );
    plain
        .set_commit_status(&remote, head.as_str(), "success", "ci/slow")
        .unwrap();
    assert!(forge.list_reviews(&remote, pull.number).unwrap().is_empty());
    // Only the latest status of each context is reported.
    let mut results: Vec<_> = forge
        .get_merge_request(&remote, pull.number)
        .unwrap()
        .check_results
        .unwrap()
        .into_iter()
        .map(|r| (r.kind, r.name, r.status, r.conclusion))
        .collect();
    results.sort_by(|a, b| a.1.cmp(&b.1));
    assert_eq!(
        results,
        ["ci/slow", "ci/test"].map(|name| (
            CheckResultKind::CommitStatus,
            name.to_owned(),
            "success".to_owned(),
            None
        ))
    );

    // An approval names the exact head, and a stale expected head refuses the merge.
    assert!(
        forge
            .create_approval_review(&remote, pull.number, &stale, "Approve.")
            .is_err()
    );
    let approval = forge
        .create_approval_review(&remote, pull.number, &head, "Approve.")
        .unwrap();
    assert_eq!(approval.state, ReviewState::Approved);
    assert_eq!(approval.head_commit, head);
    assert_eq!(approval.author_login, user);
    assert_eq!(
        forge.list_reviews(&remote, pull.number).unwrap(),
        vec![approval]
    );
    assert!(matches!(
        forge.merge(&remote, pull.number, &stale, MergeMethod::Merge),
        Err(ForgeError::HeadMoved { .. })
    ));
    assert!(
        other_author
            .merge(&remote, pull.number, &head, MergeMethod::Merge)
            .is_err()
    );
    let merged = forge
        .merge(&remote, pull.number, &head, MergeMethod::Merge)
        .unwrap();
    assert_eq!(forge.branch_head(&remote, "main").unwrap(), merged);
    assert_ne!(merged, head, "a merge commit, not a fast-forward");
    let info = forge.get_merge_request(&remote, pull.number).unwrap();
    assert_eq!(info.state, MergeRequestState::Merged);
    assert_eq!(info.merge_commit, Some(merged.clone()));
    assert!(matches!(
        forge.merge(&remote, pull.number, &head, MergeMethod::Merge),
        Err(ForgeError::NotMergeable(..))
    ));

    // Renovate reuses the branch: the new pull request's head is already in main, so Forgejo has
    // nothing to merge. Only that exact, contained pull request of a permitted author is closed.
    let reused = renovate
        .create_merge_request(
            &remote,
            &NewMergeRequest {
                title: "Update lib".into(),
                body: "Automated update.".into(),
                source_branch: "renovate/lib".into(),
                target_branch: "main".into(),
                draft: false,
            },
        )
        .unwrap();
    assert_eq!(reused.head_commit, head);
    // The refusal reads like a passing condition, which is why the controller checks first.
    assert!(matches!(
        forge.merge(&remote, reused.number, &head, MergeMethod::Merge),
        Err(ForgeError::Temporary(reason)) if reason.contains("Please try again later")
    ));
    let expected = ExpectedSource {
        number: reused.number,
        author: &renovate_user,
        source_branch: "renovate/lib",
        target_branch: "main",
        head: &head,
        target: &merged,
    };
    // A newer head of the same pull request is reported as such; a moved target is refused.
    assert!(matches!(
        forge.close_contained_merge_request(
            &remote,
            &ExpectedSource {
                head: &stale,
                ..expected
            },
            "Already merged."
        ),
        Err(ForgeError::HeadMoved { .. })
    ));
    for (adapter, expected) in [
        (
            &forge,
            ExpectedSource {
                target: &stale,
                ..expected
            },
        ),
        (&plain, expected),
        (&other_author, expected),
        (
            &forge,
            ExpectedSource {
                head: &stale,
                ..expected
            },
        ),
        (
            &forge,
            ExpectedSource {
                target_branch: "other",
                ..expected
            },
        ),
    ] {
        assert!(
            adapter
                .close_contained_merge_request(&remote, &expected, "Already merged.")
                .is_err()
        );
    }
    // A pull request with changes of its own is never closed this way.
    let mut tree = repo.treebuilder(Some(&parent.tree().unwrap())).unwrap();
    tree.insert("other.txt", repo.blob(b"1.0\n").unwrap(), 0o100644)
        .unwrap();
    let tree = repo.find_tree(tree.write().unwrap()).unwrap();
    let other = repo
        .commit(None, &sig, &sig, "Update other", &tree, &[&parent])
        .unwrap();
    cache
        .set_ref("refs/heads/renovate/other", other, "")
        .unwrap();
    cache
        .push(
            &plain.clone_url(&remote),
            "refs/heads/renovate/other:refs/heads/renovate/other",
            creds.as_ref(),
        )
        .unwrap();
    let changed = renovate
        .create_merge_request(
            &remote,
            &NewMergeRequest {
                title: "Update other".into(),
                body: "Automated update.".into(),
                source_branch: "renovate/other".into(),
                target_branch: "main".into(),
                draft: false,
            },
        )
        .unwrap();
    let error = forge
        .close_contained_merge_request(
            &remote,
            &ExpectedSource {
                number: changed.number,
                source_branch: "renovate/other",
                head: &changed.head_commit,
                ..expected
            },
            "Already merged.",
        )
        .unwrap_err();
    assert!(error.to_string().contains("does not contain"), "{error}");
    assert_eq!(
        forge
            .get_merge_request(&remote, changed.number)
            .unwrap()
            .state,
        MergeRequestState::Open
    );
    forge
        .close_contained_merge_request(&remote, &expected, "Already merged.")
        .unwrap();
    let closed = forge.get_merge_request(&remote, reused.number).unwrap();
    assert_eq!(closed.state, MergeRequestState::Closed);
    assert_eq!(closed.merge_commit, None);
    let comments: Vec<serde_json::Value> = serde_json::from_str(&api_as(
        &url,
        &token,
        "GET",
        &format!("/repos/{remote}/issues/{}/comments", reused.number),
        serde_json::Value::Null,
    ))
    .unwrap();
    assert_eq!(comments.len(), 1, "{comments:?}");
    assert_eq!(comments[0]["body"], "Already merged.");
}

#[test]
fn forgejo_source_actions_without_checks_contract() {
    let (Some(url), Some(token), Some(user)) = (
        env("ARTIDEZI_FORGEJO_URL"),
        env("ARTIDEZI_FORGEJO_TOKEN"),
        env("ARTIDEZI_FORGEJO_USER"),
    ) else {
        eprintln!("skipping: ARTIDEZI_FORGEJO_* not set");
        return;
    };
    let (renovate_user, renovate_token) = other_user("RENOVATE");
    let plain = ForgejoForge::new(&url, &token, &user);
    let remote = plain
        .create_repository(
            &format!("artidezi-checkless-{}", std::process::id()),
            "main",
        )
        .unwrap();
    plain.add_collaborator(&remote, &renovate_user).unwrap();
    let renovate_authors = || -> SourceMergeAuthors {
        [(remote.clone(), renovate_user.clone())]
            .into_iter()
            .collect()
    };
    let with = |without_checks: SourceActionsWithoutChecks| {
        ForgejoForge::new(&url, &token, &user)
            .with_source_actions([remote.clone()], renovate_authors())
            .with_source_actions_without_checks(without_checks)
    };
    let renovate = ForgejoForge::new(&url, &renovate_token, &renovate_user);

    let dir = tempfile::tempdir().unwrap();
    let cache = BareCache::open_or_init(&dir.path().join("cache")).unwrap();
    let creds = plain.git_credentials(&remote).unwrap();
    cache
        .fetch(
            &plain.clone_url(&remote),
            &["+refs/heads/main:refs/heads/main"],
            creds.as_ref(),
        )
        .unwrap();
    let repo = Repository::open_bare(cache.path()).unwrap();
    let parent = repo
        .find_reference("refs/heads/main")
        .unwrap()
        .peel_to_commit()
        .unwrap();
    let mut tree = repo.treebuilder(Some(&parent.tree().unwrap())).unwrap();
    tree.insert("lib.txt", repo.blob(b"2.0\n").unwrap(), 0o100644)
        .unwrap();
    let tree = repo.find_tree(tree.write().unwrap()).unwrap();
    let sig = Signature::now("Renovate", "renovate@invalid").unwrap();
    let update = repo
        .commit(None, &sig, &sig, "Update lib", &tree, &[&parent])
        .unwrap();
    cache
        .set_ref("refs/heads/renovate/lib", update, "")
        .unwrap();
    cache
        .push(
            &plain.clone_url(&remote),
            "refs/heads/renovate/lib:refs/heads/renovate/lib",
            creds.as_ref(),
        )
        .unwrap();
    let pull = renovate
        .create_merge_request(
            &remote,
            &NewMergeRequest {
                title: "Update lib".into(),
                body: "Automated update.".into(),
                source_branch: "renovate/lib".into(),
                target_branch: "main".into(),
                draft: false,
            },
        )
        .unwrap();
    let head = pull.head_commit.clone();
    assert_eq!(pull.checks, ChecksState::Absent);

    // Ordinary source authority, or a grant naming another author, still needs green checks.
    let ordinary = with(SourceActionsWithoutChecks::default());
    let mut someone_else = SourceMergeAuthors::default();
    someone_else.allow(&remote, MergeAuthor::Login("someone-else".into()));
    let other = with(SourceActionsWithoutChecks {
        approvals: someone_else.clone(),
        merges: someone_else,
    });
    for forge in [&ordinary, &other] {
        assert!(
            forge
                .create_approval_review(&remote, pull.number, &head, "Approve.")
                .is_err()
        );
        assert!(
            forge
                .merge(&remote, pull.number, &head, MergeMethod::Merge)
                .is_err()
        );
    }
    assert!(plain.list_reviews(&remote, pull.number).unwrap().is_empty());

    // An approval grant approves the check-less head but does not extend to merging it.
    let approve_only = with(SourceActionsWithoutChecks {
        approvals: renovate_authors(),
        merges: Default::default(),
    });
    let approval = approve_only
        .create_approval_review(&remote, pull.number, &head, "Approve.")
        .unwrap();
    assert_eq!(approval.state, ReviewState::Approved);
    assert_eq!(approval.head_commit, head);
    assert!(
        approve_only
            .merge(&remote, pull.number, &head, MergeMethod::Merge)
            .is_err()
    );
    let merged = with(SourceActionsWithoutChecks {
        approvals: renovate_authors(),
        merges: renovate_authors(),
    })
    .merge(&remote, pull.number, &head, MergeMethod::Merge)
    .unwrap();
    assert_eq!(plain.branch_head(&remote, "main").unwrap(), merged);
    assert_eq!(
        plain.get_merge_request(&remote, pull.number).unwrap().state,
        MergeRequestState::Merged
    );
}

/// Observation reads: issue and pull request listings, incremental by update time, comments and
/// how authors appear. Forgejo marks no bots, so updater accounts must be configured.
#[test]
fn forgejo_observation_contract() {
    let (Some(url), Some(token), Some(user)) = (
        env("ARTIDEZI_FORGEJO_URL"),
        env("ARTIDEZI_FORGEJO_TOKEN"),
        env("ARTIDEZI_FORGEJO_USER"),
    ) else {
        eprintln!("skipping: ARTIDEZI_FORGEJO_* not set");
        return;
    };
    let forge = ForgejoForge::new(&url, &token, &user);
    assert!(forge.observation_support().threads);
    let name = format!("artidezi-observe-{}", std::process::id());
    let remote = forge.create_repository(&name, "main").unwrap();
    let (maintainer, maintainer_token) = other_user("MAINTAINER");
    let (renovate, renovate_token) = other_user("RENOVATE");
    forge.add_collaborator(&remote, &maintainer).unwrap();
    forge.add_collaborator(&remote, &renovate).unwrap();
    let before = artidezi_contract::time::Timestamp::now()
        - artidezi_contract::time::SignedDuration::from_secs(5);

    let issue: serde_json::Value = serde_json::from_str(&api_as(
        &url,
        &maintainer_token,
        "POST",
        &format!("/repos/{remote}/issues"),
        serde_json::json!({"title": "Crash on start", "body": "Steps…"}),
    ))
    .unwrap();
    let number = issue["number"].as_u64().unwrap();
    api_as(
        &url,
        &renovate_token,
        "POST",
        &format!("/repos/{remote}/issues"),
        serde_json::json!({"title": "Dependency Dashboard", "body": "## Repository Problems\n"}),
    );
    api_as(
        &url,
        &token,
        "POST",
        &format!("/repos/{remote}/issues/{number}/comments"),
        serde_json::json!({"body": "Thanks, looking."}),
    );

    let open = forge.list_threads(&remote, None).unwrap();
    assert_eq!(open.len(), 2, "{open:?}");
    let crash = open.iter().find(|t| t.number == number).unwrap();
    assert_eq!(crash.author.login, maintainer);
    assert!(!crash.pull_request && crash.open && crash.comments == 1);
    let dashboard = open.iter().find(|t| t.number != number).unwrap();
    assert_eq!(dashboard.body, "## Repository Problems\n");
    // An ordinary account acting as an updater is not marked: configure it as automation.
    assert!(!dashboard.author.bot);

    let comments = forge.list_comments_since(&remote, before).unwrap();
    assert_eq!(comments.len(), 1);
    assert_eq!(
        (comments[0].number, comments[0].author.login.as_str()),
        (number, user.as_str())
    );
    assert_eq!(
        forge.list_thread_comments(&remote, number).unwrap(),
        comments
    );

    // No listing reports a deleted comment, and its thread's update time stays: the count that
    // the complete listing reports drops.
    api_as(
        &url,
        &token,
        "DELETE",
        &format!("/repos/{remote}/issues/comments/{}", comments[0].id),
        serde_json::Value::Null,
    );
    let listed = forge.list_threads(&remote, None).unwrap();
    let deleted = listed.iter().find(|t| t.number == number).unwrap();
    assert_eq!(deleted.comments, 0);
    assert!(
        forge
            .list_thread_comments(&remote, number)
            .unwrap()
            .is_empty()
    );

    // Closing moves the update time, so an incremental listing reports it.
    let since = forge
        .list_threads(&remote, Some(before))
        .unwrap()
        .iter()
        .map(|t| t.updated_at)
        .max()
        .unwrap();
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .into();
    std::thread::sleep(std::time::Duration::from_secs(1));
    let status = agent
        .patch(format!("{url}/api/v1/repos/{remote}/issues/{number}"))
        .header("Authorization", &format!("token {token}"))
        .send_json(serde_json::json!({"state": "closed"}))
        .unwrap()
        .status()
        .as_u16();
    assert_eq!(status, 201);
    let changed = forge.list_threads(&remote, Some(since)).unwrap();
    let closed = changed.iter().find(|t| t.number == number).unwrap();
    assert!(!closed.open && closed.closed_at.is_some());
    assert_eq!(forge.list_threads(&remote, None).unwrap().len(), 1);

    // A pull request's target branch, read on its own, follows a retarget.
    api_as(
        &url,
        &token,
        "POST",
        &format!("/repos/{remote}/contents/lib.txt"),
        serde_json::json!({"content": "Mi4wCg==", "message": "Update lib",
            "branch": "main", "new_branch": "renovate/lib"}),
    );
    api_as(
        &url,
        &token,
        "POST",
        &format!("/repos/{remote}/branches"),
        serde_json::json!({"new_branch_name": "release-1", "old_branch_name": "main"}),
    );
    let pull: serde_json::Value = serde_json::from_str(&api_as(
        &url,
        &renovate_token,
        "POST",
        &format!("/repos/{remote}/pulls"),
        serde_json::json!({"title": "Update lib", "head": "renovate/lib", "base": "main"}),
    ))
    .unwrap();
    let pull = pull["number"].as_u64().unwrap();
    assert_eq!(forge.pull_request_target(&remote, pull).unwrap(), "main");
    api_as(
        &url,
        &renovate_token,
        "PATCH",
        &format!("/repos/{remote}/pulls/{pull}"),
        serde_json::json!({"base": "release-1"}),
    );
    assert_eq!(
        forge.pull_request_target(&remote, pull).unwrap(),
        "release-1"
    );
    assert!(forge.pull_request_target(&remote, number).is_err());
}

/// Improvement issues: the label created on first use, complete paged listings without pull
/// requests, reads of every state, recovery by marker, and writes only where granted and only to
/// ArtiDezi's own issues.
#[test]
fn forgejo_improvement_issue_contract() {
    let (Some(url), Some(token), Some(user)) = (
        env("ARTIDEZI_FORGEJO_URL"),
        env("ARTIDEZI_FORGEJO_TOKEN"),
        env("ARTIDEZI_FORGEJO_USER"),
    ) else {
        eprintln!("skipping: ARTIDEZI_FORGEJO_* not set");
        return;
    };
    use artidezi_contract::time::{SignedDuration, Timestamp};
    let plain = ForgejoForge::new(&url, &token, &user);
    let name = format!("artidezi-issues-{}", std::process::id());
    let remote = plain.create_repository(&name, "main").unwrap();
    let label = "artidezi-improvement";
    let new_issue = |n: usize| NewIssue {
        title: format!("Replace deprecated setting {n}"),
        body: format!("Details {n}\n\n<!-- artidezi:improvement:attempt:{n} -->"),
        label: label.into(),
    };
    let labels = || -> Vec<serde_json::Value> {
        let agent: ureq::Agent = ureq::Agent::config_builder().build().into();
        agent
            .get(format!("{url}/api/v1/repos/{remote}/labels"))
            .header("Authorization", &format!("token {token}"))
            .call()
            .unwrap()
            .body_mut()
            .read_json()
            .unwrap()
    };

    // Without a grant nothing is written, not even the label.
    assert!(!plain.issue_writes_allowed_for(&remote));
    assert!(plain.create_issue(&remote, &new_issue(0)).is_err());
    assert!(labels().is_empty());
    assert!(
        plain
            .list_open_issues_with_label(&remote, label)
            .unwrap()
            .is_empty()
    );

    let forge = ForgejoForge::new(&url, &token, &user)
        .with_issue_writes([remote.clone()].into_iter().collect());
    assert!(forge.issue_writes_allowed_for(&remote));
    let planned = Timestamp::now() - SignedDuration::from_secs(2);
    let first = forge.create_issue(&remote, &new_issue(1)).unwrap();
    assert_eq!(first.author.login, user);
    assert_eq!(first.state, IssueState::Open);
    assert!(first.has_label(label) && first.url.starts_with(&url));
    assert_eq!(labels().len(), 1, "the label is created once");

    // Enough issues for a second page; the label is reused.
    let mut opened = vec![first.number];
    for n in 2..=52 {
        opened.push(forge.create_issue(&remote, &new_issue(n)).unwrap().number);
    }
    assert_eq!(labels().len(), 1);
    let label_id = labels()[0]["id"].as_u64().unwrap();

    // Not listed: a pull request and an issue without the label. Listed: a person's issue.
    let (maintainer, maintainer_token) = other_user("MAINTAINER");
    forge.add_collaborator(&remote, &maintainer).unwrap();
    api_as(
        &url,
        &maintainer_token,
        "POST",
        &format!("/repos/{remote}/contents/fix.md"),
        serde_json::json!({"content": "eA==", "message": "Fix", "new_branch": "fix", "branch": "main"}),
    );
    api_as(
        &url,
        &maintainer_token,
        "POST",
        &format!("/repos/{remote}/pulls"),
        serde_json::json!({"head": "fix", "base": "main", "title": "Fix", "labels": [label_id]}),
    );
    api_as(
        &url,
        &maintainer_token,
        "POST",
        &format!("/repos/{remote}/issues"),
        serde_json::json!({"title": "Unrelated", "body": "x"}),
    );
    let theirs: serde_json::Value = serde_json::from_str(&api_as(
        &url,
        &maintainer_token,
        "POST",
        &format!("/repos/{remote}/issues"),
        serde_json::json!({"title": "A person's debt", "body": "x", "labels": [label_id]}),
    ))
    .unwrap();
    let theirs = theirs["number"].as_u64().unwrap();
    let listed = forge.list_open_issues_with_label(&remote, label).unwrap();
    let mut numbers: Vec<u64> = listed.iter().map(|issue| issue.number).collect();
    numbers.sort_unstable();
    let mut expected = opened.clone();
    expected.push(theirs);
    expected.sort_unstable();
    assert_eq!(numbers, expected);
    let person = listed.iter().find(|issue| issue.number == theirs).unwrap();
    assert_eq!(person.author.login, maintainer);

    // ArtiDezi writes only to its own issues.
    assert!(forge.comment_on_issue(&remote, theirs, "Hi").is_err());
    assert!(forge.close_issue(&remote, theirs).is_err());

    let comment = forge
        .comment_on_issue(&remote, first.number, "New evidence <!-- marker -->")
        .unwrap();
    assert_eq!(comment.author.login, user);
    let comments = forge
        .list_issue_comments(&remote, first.number, None)
        .unwrap();
    assert_eq!(comments.len(), 1);
    assert_eq!(comments[0].body, "New evidence <!-- marker -->");
    assert_eq!(comments[0].id, comment.id);
    // Forgejo does not page an issue's comments: the latest are the tail of the full listing.
    let second = forge
        .comment_on_issue(&remote, first.number, "More evidence")
        .unwrap();
    let latest = forge
        .latest_issue_comments(&remote, first.number, 1)
        .unwrap();
    assert_eq!(latest.total, 2);
    assert_eq!(latest.comments, vec![second]);

    // Reads tell open, closed, unlabelled and gone apart.
    let closed = forge.close_issue(&remote, first.number).unwrap();
    assert!(matches!(closed.state, IssueState::Closed { .. }));
    assert_eq!(forge.close_issue(&remote, first.number).unwrap(), closed);
    let IssueLookup::Found(read) = forge.get_issue(&remote, first.number).unwrap() else {
        panic!("closed issue unreadable");
    };
    assert!(matches!(read.state, IssueState::Closed { .. }) && read.has_label(label));
    // The closed listing has it while it closed since the given time, and only then.
    let closed_at = closed.closed_at().unwrap();
    let recently_closed = forge
        .list_closed_issues_with_label(&remote, label, planned)
        .unwrap();
    assert_eq!(
        recently_closed
            .iter()
            .map(|issue| issue.number)
            .collect::<Vec<_>>(),
        vec![first.number]
    );
    assert!(
        forge
            .list_closed_issues_with_label(&remote, label, closed_at + SignedDuration::from_secs(5))
            .unwrap()
            .is_empty()
    );
    assert!(
        forge
            .list_closed_issues_with_label(&remote, "missing-label", planned)
            .unwrap()
            .is_empty()
    );
    api_as(
        &url,
        &token,
        "DELETE",
        &format!("/repos/{remote}/issues/{}/labels/{label_id}", opened[1]),
        serde_json::Value::Null,
    );
    let IssueLookup::Found(unlabelled) = forge.get_issue(&remote, opened[1]).unwrap() else {
        panic!("unlabelled issue unreadable");
    };
    assert!(unlabelled.state == IssueState::Open && !unlabelled.has_label(label));
    api_as(
        &url,
        &token,
        "DELETE",
        &format!("/repos/{remote}/issues/{}", opened[2]),
        serde_json::Value::Null,
    );
    assert_eq!(
        forge.get_issue(&remote, opened[2]).unwrap(),
        IssueLookup::Gone
    );
    // With the issues unit disabled, the repository stays readable but Forgejo answers 404 for
    // existing issues too: neither an existing nor a deleted issue may then read as gone.
    let set_issues = |enabled: bool| {
        api_as(
            &url,
            &token,
            "PATCH",
            &format!("/repos/{remote}"),
            serde_json::json!({"has_issues": enabled}),
        )
    };
    set_issues(false);
    for number in [opened[3], opened[2]] {
        assert!(
            matches!(
                forge.get_issue(&remote, number).unwrap(),
                IssueLookup::Inaccessible(_)
            ),
            "#{number}"
        );
    }
    set_issues(true);
    assert!(matches!(
        forge.get_issue(&remote, opened[3]).unwrap(),
        IssueLookup::Found(_)
    ));
    let listed = forge.list_open_issues_with_label(&remote, label).unwrap();
    assert_eq!(listed.len(), opened.len() - 3 + 1);

    // Recovery after a lost response finds the issue by its marker in any state.
    let found = forge
        .find_own_issues_with_marker(&remote, "<!-- artidezi:improvement:attempt:1 -->", planned)
        .unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(
        (found[0].number, found[0].title.as_str()),
        (first.number, "Replace deprecated setting 1")
    );
    assert!(
        forge
            .find_own_issues_with_marker(
                &remote,
                "<!-- artidezi:improvement:attempt:99 -->",
                planned
            )
            .unwrap()
            .is_empty()
    );
    let later = Timestamp::now() + SignedDuration::from_secs(120);
    assert!(
        forge
            .find_own_issues_with_marker(&remote, "<!-- artidezi:improvement:attempt:1 -->", later)
            .unwrap()
            .is_empty()
    );
}
