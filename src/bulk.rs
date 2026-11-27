mod graph;
mod refs;

use crate::{
    git, seek,
    source::{Snapshot, Target},
};
use anyhow::{Context, Result, ensure};
use rayon::prelude::*;
use std::{
    collections::BTreeMap,
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};
use tempfile::TempDir;

type Counts = BTreeMap<String, usize>;
struct Group<'a> {
    snapshot: Snapshot,
    targets: Vec<&'a Target>,
}

// Each worker uses its own temporary Git object database. Related forks often
// advertise old commits already present in a parent's pack.
fn fetch_missing(dir: &Path, group: &Group<'_>, tips: &[&str]) -> Result<()> {
    let input = tips.join("\n") + "\n";
    let mut check = git::command(dir);
    check
        .env("GIT_NO_LAZY_FETCH", "1")
        .args(["cat-file", "--batch-check=%(objectname)"]);
    let output = git::string(git::run(check, Some(input.as_bytes()))?)?;
    let mut wants = String::new();
    for oid in output
        .lines()
        .filter_map(|line| line.strip_suffix(" missing"))
    {
        wants.push_str(&format!("{oid}:refs/harpokras/{oid}\n"));
    }
    if wants.is_empty() {
        return Ok(());
    }
    let mut error = None;
    for target in &group.targets {
        let mut fetch = git::network(dir, target.github_id.is_some());
        fetch.env("GIT_NO_LAZY_FETCH", "1").args([
            "fetch",
            "--stdin",
            "--no-tags",
            "--no-auto-maintenance",
            "--no-write-fetch-head",
            "--no-recurse-submodules",
            "--filter=tree:0",
            "--",
            &target.url,
        ]);
        match git::run(fetch, Some(wants.as_bytes())) {
            Ok(_) => return Ok(()),
            Err(e) => error = Some(e),
        }
    }
    Err(error.context("missing fetch target")?)
}

pub fn scan(
    targets: &[Target],
    collect_pairs: bool,
    mut record: impl FnMut(&[String], Counts, seek::IdentityPairs),
) -> Result<Vec<String>> {
    let workers = 8;
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .build()?;
    let client = reqwest::blocking::Client::builder()
        .user_agent("harpokras")
        .timeout(Duration::from_secs(60))
        .build()?;
    let token = std::env::var("GITHUB_TOKEN").unwrap_or_default();
    let mut groups: BTreeMap<Vec<String>, Group<'_>> = BTreeMap::new();
    let mut failed = Vec::new();
    let chunks = pool.install(|| {
        targets
            .par_chunks(25)
            .map(|chunk| {
                let mut snapshots = if token.is_empty() {
                    Default::default()
                } else {
                    refs::read(&client, &token, chunk).unwrap_or_default()
                };
                chunk
                    .iter()
                    .map(|target| {
                        let result = target
                            .github_id
                            .as_ref()
                            .filter(|_| target.pr_head.is_none())
                            .and_then(|id| snapshots.remove(id))
                            .map(Ok)
                            .unwrap_or_else(|| Snapshot::read(target));
                        (target, result)
                    })
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>()
    });
    for (target, result) in chunks.into_iter().flatten() {
        match result {
            Ok(snapshot) => {
                let key = snapshot.tips().into_iter().map(str::to_owned).collect();
                groups
                    .entry(key)
                    .or_insert_with(|| Group {
                        snapshot,
                        targets: Vec::new(),
                    })
                    .targets
                    .push(target);
            }
            Err(e) => {
                eprintln!("{}: {e:#}", target.label);
                failed.push(target.label.clone());
            }
        }
    }
    eprintln!(
        "Read repository refs: {} distinct sets of branch and tag tips, {} unavailable",
        groups.len(),
        failed.len()
    );
    let mut buckets: Vec<Vec<Group<'_>>> = (0..workers).map(|_| Vec::new()).collect();
    let mut groups: Vec<_> = groups.into_values().collect();
    groups.sort_by_key(|g| std::cmp::Reverse(g.targets.len()));
    for (i, g) in groups.into_iter().enumerate() {
        buckets[i % workers].push(g);
    }
    let done = AtomicUsize::new(0);
    let cache = graph::CommitGraph::new(collect_pairs);
    let results = pool.install(|| {
        buckets
            .into_par_iter()
            .map(|bucket| -> Result<Vec<_>> {
                let store = TempDir::new()?;
                git::git(
                    store.path(),
                    &["init", "--bare", "--template=", "--object-format=sha1"],
                    None,
                )?;
                let mut rows = Vec::new();
                for group in bucket {
                    let labels: Vec<_> = group.targets.iter().map(|t| t.label.clone()).collect();
                    let result = cache
                        .scan(store.path(), &group.snapshot, |tips| {
                            ensure!(
                                group.snapshot.format == "sha1",
                                "use an independent store for {}",
                                group.snapshot.format
                            );
                            fetch_missing(store.path(), &group, tips)
                        })
                        .or_else(|_| {
                            // A complete independent fetch also handles unusual tags and servers without filters.
                            let temp = TempDir::new()?;
                            group.snapshot.prepare(temp.path(), group.targets[0])?;
                            let mut pairs = seek::IdentityPairs::new();
                            let counts = seek::scan(
                                temp.path(),
                                &group.snapshot,
                                &labels[0],
                                None,
                                collect_pairs.then_some(&mut pairs),
                            )?;
                            Ok::<_, anyhow::Error>((counts, pairs))
                        });
                    let before = done.fetch_add(labels.len(), Ordering::Relaxed);
                    if before / 100 != (before + labels.len()) / 100 {
                        eprintln!("Processed {} repository snapshots", before + labels.len());
                    }
                    rows.push((labels, result));
                }
                Ok(rows)
            })
            .collect::<Vec<_>>()
    });
    let (decoded, visits, complete_hits) = cache.stats();
    eprintln!(
        "Commit graph: {decoded} distinct commits decoded, {visits} reachable commit visits, {complete_hits} complete snapshots served from memory"
    );
    for bucket in results {
        for (labels, result) in bucket? {
            match result {
                Ok((counts, pairs)) => {
                    record(&labels, counts, pairs);
                    for label in labels {
                        eprintln!("{label}: scanned");
                    }
                }
                Err(e) => {
                    for label in labels {
                        eprintln!("{label}: {e:#}");
                        failed.push(label);
                    }
                }
            }
        }
    }
    Ok(failed)
}
