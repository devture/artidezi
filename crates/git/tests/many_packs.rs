// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! A cache that every fetch gave another pack runs libgit2 out of file descriptors: it keeps each
//! pack it reads from open and reports objects in packs it could not open as missing. This lowers
//! the process's descriptor limit, so it lives in a test binary of its own.

use std::path::Path;

use artidezi_git::cache::{self, BareCache};
use git2::{Oid, Repository, Signature};
use nix::sys::resource::{Resource, getrlimit, setrlimit};

const PACKS: usize = cache::MAX_PACKS + 30;

fn commit(repo: &Repository, n: usize) -> Oid {
    let blob = repo.blob(format!("revision {n}\n").as_bytes()).unwrap();
    let mut tree = repo.treebuilder(None).unwrap();
    tree.insert(format!("file-{n}"), blob, 0o100644).unwrap();
    let tree = repo.find_tree(tree.write().unwrap()).unwrap();
    let sig = Signature::now("Upstream", "upstream@invalid").unwrap();
    let parent = repo.head().ok().map(|h| h.peel_to_commit().unwrap());
    let parents: Vec<&git2::Commit> = parent.iter().collect();
    repo.commit(Some("HEAD"), &sig, &sig, "change", &tree, &parents)
        .unwrap()
}

/// Reads every commit of `main` through a fresh handle, as a publication walks history.
fn read_history(path: &Path) -> Result<usize, git2::Error> {
    let repo = Repository::open_bare(path)?;
    let mut walk = repo.revwalk()?;
    walk.push_ref("refs/heads/main")?;
    let mut count = 0;
    for oid in walk {
        repo.find_commit(oid?)?.tree()?;
        count += 1;
    }
    Ok(count)
}

fn open_descriptors() -> u64 {
    std::fs::read_dir("/proc/self/fd").unwrap().count() as u64
}

/// Restores the descriptor limit, also when an assertion fails.
struct Limit(u64, u64);

impl Drop for Limit {
    fn drop(&mut self) {
        setrlimit(Resource::RLIMIT_NOFILE, self.0, self.1).unwrap();
    }
}

/// Runs `f` with room for only a few descriptors more than are open now.
fn with_few_descriptors<T>(f: impl FnOnce() -> T) -> T {
    let (soft, hard) = getrlimit(Resource::RLIMIT_NOFILE).unwrap();
    let _restore = Limit(soft, hard);
    setrlimit(Resource::RLIMIT_NOFILE, open_descriptors() + 20, hard).unwrap();
    f()
}

#[test]
fn compaction_keeps_a_cache_with_many_fetches_readable() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = Repository::init_bare(dir.path().join("upstream.git")).unwrap();
    upstream.set_head("refs/heads/main").unwrap();
    let cache_path = dir.path().join("cache.git");
    let cache = BareCache::open_or_init(&cache_path).unwrap();
    let url = upstream.path().to_str().unwrap().to_owned();
    for n in 0..PACKS {
        commit(&upstream, n);
        cache
            .fetch(&url, &["+refs/heads/main:refs/heads/main"], None)
            .unwrap();
    }
    // An unreachable commit, as publication leaves when it re-creates a series without a ref.
    let unreachable = commit(&upstream, PACKS);
    cache
        .fetch(&url, &["+refs/heads/main:refs/artidezi/attempts/a/r"], None)
        .unwrap();
    cache.delete_ref("refs/artidezi/attempts/a/r").unwrap();
    drop(cache);
    assert!(cache::pack_count(&cache_path).unwrap() > cache::MAX_PACKS);

    let error = with_few_descriptors(|| read_history(&cache_path)).unwrap_err();
    assert_eq!(error.code(), git2::ErrorCode::NotFound, "{error}");

    assert!(cache::compact(&cache_path, None).unwrap());
    assert_eq!(cache::pack_count(&cache_path).unwrap(), 1);
    assert!(!cache::compact(&cache_path, None).unwrap());
    assert_eq!(
        with_few_descriptors(|| read_history(&cache_path)).unwrap(),
        PACKS
    );
    let cache = BareCache::open_or_init(&cache_path).unwrap();
    assert!(cache.has_commit(unreachable));
}
