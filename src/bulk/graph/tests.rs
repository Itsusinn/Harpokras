use super::*;
use crate::git;
use std::{fmt::Write, time::Instant};
use tempfile::TempDir;

// All forks share one chain. Each adds its own signature, and the merge has
// two parents whose common ancestor must count only once.
struct Forks {
    store: TempDir,
    base: String,
    branches: Vec<Snapshot>,
    merged: Snapshot,
}

fn snapshot(tips: &[&str]) -> Snapshot {
    Snapshot {
        refs: tips
            .iter()
            .enumerate()
            .map(|(i, &oid)| (format!("refs/heads/b{i}"), oid.into()))
            .collect(),
        format: "sha1".into(),
        ..Default::default()
    }
}

impl Forks {
    fn create(shared: usize, forks: usize) -> Result<Self> {
        let store = TempDir::new()?;
        git::git(store.path(), &["init", "--bare", "--template="], None)?;
        let mut input = String::new();
        let mut commit = |branch: &str,
                          mark: usize,
                          name: &str,
                          from: Option<usize>,
                          merge: Option<usize>| {
            writeln!(input, "commit refs/heads/{branch}\nmark :{mark}\ncommitter {name} <{name}@example.com> 1700000000 +0000\ndata 4\nwork").unwrap();
            if let Some(parent) = from {
                writeln!(input, "from :{parent}").unwrap();
            }
            if let Some(parent) = merge {
                writeln!(input, "merge :{parent}").unwrap();
            }
            input.push('\n');
        };
        for mark in 1..=shared {
            commit(
                "base",
                mark,
                "Shared",
                mark.checked_sub(1).filter(|p| *p > 0),
                None,
            );
        }
        for i in 1..=forks {
            commit(
                &format!("fork{i}"),
                shared + i,
                &format!("Fork{i}"),
                Some(shared),
                None,
            );
        }
        let merge = shared + forks + 1;
        commit("merged", merge, "Merge", Some(shared + 1), Some(shared + 2));
        git::git(
            store.path(),
            &["fast-import", "--quiet", "--export-marks=marks"],
            Some(input.as_bytes()),
        )?;
        let marks = std::fs::read_to_string(store.path().join("marks"))?;
        let oids: HashMap<usize, &str> = marks
            .lines()
            .map(|l| {
                let (m, oid) = l.split_once(' ').unwrap();
                (m[1..].parse().unwrap(), oid)
            })
            .collect();
        Ok(Self {
            store,
            base: oids[&shared].into(),
            branches: (1..=forks)
                .map(|i| snapshot(&[oids[&(shared + i)], oids[&shared]]))
                .collect(),
            merged: snapshot(&[oids[&merge], oids[&(shared + 1)]]),
        })
    }
}

#[test]
fn divergent_forks_share_decoding_but_keep_their_own_counts() -> Result<()> {
    let (shared, forks) = (256, 24);
    let fixture = Forks::create(shared, forks)?;
    let dir = fixture.store.path();
    let snapshots: Vec<_> = fixture.branches.iter().chain([&fixture.merged]).collect();
    let start = Instant::now();
    let mut expected = Vec::new();
    for snap in &snapshots {
        let mut pairs = IdentityPairs::new();
        let counts = seek::scan(dir, snap, "fixture", None, Some(&mut pairs))?;
        expected.push((counts, pairs));
    }
    let independent = start.elapsed();
    let cache = CommitGraph::new(true);
    let start = Instant::now();
    for (snap, row) in snapshots.iter().zip(&expected) {
        assert_eq!(cache.scan(dir, snap, |_| Ok(()))?, *row);
    }
    let cached = start.elapsed();
    let visits = (shared + 1) * forks + shared + 3;
    assert_eq!(cache.stats(), (shared + forks + 1, visits, 0));
    eprintln!(
        "{} fork snapshots: independent {independent:?}, shared graph {cached:?}; {} reachable visits, {} distinct commits",
        snapshots.len(),
        visits,
        shared + forks + 1
    );
    let unopened = TempDir::new()?;
    let (counts, pairs) = cache.scan(unopened.path(), &snapshot(&[&fixture.base]), |_| {
        panic!("cached ancestor fetched")
    })?;
    assert_eq!(counts["Shared@example.com"], shared);
    assert_eq!(pairs.len(), 1);
    assert_eq!(cache.stats().2, 1);
    Ok(())
}

#[test]
fn concurrent_forks_retry_failed_fetch_and_reuse_peeled_tags() -> Result<()> {
    let fixture = Forks::create(8, 4)?;
    let dir = fixture.store.path();
    let cache = CommitGraph::new(false);
    let start = &fixture.branches[0];
    assert!(
        cache
            .scan(dir, start, |_| anyhow::bail!("unavailable"))
            .is_err()
    );
    let results = std::thread::scope(|s| {
        fixture
            .branches
            .iter()
            .map(|snap| s.spawn(|| cache.scan(dir, snap, |_| Ok(()))))
            .collect::<Vec<_>>()
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect::<Vec<_>>()
    });
    for result in results {
        let (counts, pairs) = result?;
        assert_eq!(counts.len(), 2);
        assert!(pairs.is_empty());
    }
    assert_eq!(cache.stats().0, 12);

    let tag = |kind: &str, oid: &str| -> Result<String> {
        let raw = format!(
            "object {oid}\ntype {kind}\ntag nested\ntagger T <t@example.org> 1700000000 +0000\n\nannotated\n"
        );
        git::string(git::git(dir, &["mktag"], Some(raw.as_bytes()))?)
    };
    let blob = git::string(git::git(
        dir,
        &["hash-object", "-w", "--stdin"],
        Some(b"file"),
    )?)?;
    let tips = snapshot(&[
        &tag("tag", &tag("commit", &fixture.base)?)?,
        &tag("blob", &blob)?,
    ]);
    let (counts, _) = cache.scan(dir, &tips, |_| Ok(()))?;
    assert_eq!(counts.len(), 1);
    let unopened = TempDir::new()?;
    assert_eq!(
        cache
            .scan(unopened.path(), &tips, |_| panic!("cached tags fetched"))?
            .0,
        counts
    );
    Ok(())
}
