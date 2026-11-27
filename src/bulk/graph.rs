use super::Counts;
use crate::{
    git::Objects,
    object::Object,
    seek::{self, IdentityPairs},
    source::Snapshot,
};
use anyhow::{Context, Result};
use once_cell::sync::OnceCell;
use std::{
    collections::HashMap,
    path::Path,
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

#[cfg(test)]
mod tests;

struct Facts {
    parents: Vec<usize>,
    emails: Vec<String>,
    identities: IdentityPairs,
}

struct Node {
    index: usize,
    oid: String,
    facts: OnceCell<Facts>,
    // A worker may skip fetching this OID only once every ancestor is available.
    complete: AtomicBool,
}

#[derive(Default)]
struct Index {
    by_oid: HashMap<String, usize>,
    nodes: Vec<Arc<Node>>,
    // Annotated tags can form chains and can ultimately name a tree or blob.
    peeled: HashMap<String, Option<usize>>,
}

impl Index {
    fn resolved(&self, oid: &str) -> Option<Option<usize>> {
        if let Some(&i) = self.by_oid.get(oid)
            && self.nodes[i].complete.load(Ordering::Acquire)
        {
            return Some(Some(i));
        }
        self.peeled.get(oid).copied()
    }
}

pub(super) struct CommitGraph {
    index: RwLock<Index>,
    collect_pairs: bool,
    decoded: AtomicUsize,
    visits: AtomicUsize,
    complete_hits: AtomicUsize,
}

impl CommitGraph {
    pub fn new(collect_pairs: bool) -> Self {
        Self {
            index: Default::default(),
            collect_pairs,
            decoded: 0.into(),
            visits: 0.into(),
            complete_hits: 0.into(),
        }
    }
    pub fn stats(&self) -> (usize, usize, usize) {
        (
            self.decoded.load(Ordering::Relaxed),
            self.visits.load(Ordering::Relaxed),
            self.complete_hits.load(Ordering::Relaxed),
        )
    }

    fn node(&self, oid: &str) -> Arc<Node> {
        {
            let index = self.index.read().unwrap();
            if let Some(&i) = index.by_oid.get(oid) {
                return index.nodes[i].clone();
            }
        }
        let mut index = self.index.write().unwrap();
        if let Some(&i) = index.by_oid.get(oid) {
            return index.nodes[i].clone();
        }
        let node = Arc::new(Node {
            index: index.nodes.len(),
            oid: oid.to_owned(),
            facts: OnceCell::new(),
            complete: false.into(),
        });
        index.by_oid.insert(oid.to_owned(), node.index);
        index.nodes.push(node.clone());
        node
    }

    fn decode(&self, reader: &mut Objects, oid: &str) -> Result<Facts> {
        let raw = reader.read(oid)?;
        let commit = Object::parse(&raw)?;
        let (emails, identities) = seek::commit_facts(&commit, self.collect_pairs)?;
        let mut parents = Vec::new();
        for p in commit
            .headers
            .iter()
            .filter_map(|h| h.strip_prefix(b"parent "))
        {
            parents.push(self.node(std::str::from_utf8(p)?).index);
        }
        self.decoded.fetch_add(1, Ordering::Relaxed);
        Ok(Facts {
            parents,
            emails,
            identities,
        })
    }

    fn load_ancestry(&self, reader: &mut Objects, root: Arc<Node>) -> Result<usize> {
        let result = root.index;
        let mut stack = vec![(root, false)];
        while let Some((node, parents_scheduled)) = stack.pop() {
            if node.complete.load(Ordering::Acquire) {
                continue;
            }
            if parents_scheduled {
                node.complete.store(true, Ordering::Release);
                continue;
            }
            // The cell protects only this object's read. No child waits on a parent
            // while holding its initialization lock, even with concurrent merges.
            let facts = node
                .facts
                .get_or_try_init(|| self.decode(reader, &node.oid))
                .with_context(|| format!("reading commit {}", node.oid))?;
            stack.push((node.clone(), true));
            let index = self.index.read().unwrap();
            for &p in &facts.parents {
                let parent = &index.nodes[p];
                if !parent.complete.load(Ordering::Acquire) {
                    stack.push((parent.clone(), false));
                }
            }
        }
        Ok(result)
    }

    fn resolve(&self, reader: &mut Objects, tip: &str) -> Result<Option<usize>> {
        let mut oid = tip.to_owned();
        let mut tags = Vec::new();
        let root = loop {
            if let Some(known) = self.index.read().unwrap().resolved(&oid) {
                break known;
            }
            match reader.kind(&oid)?.as_str() {
                "commit" => break Some(self.load_ancestry(reader, self.node(&oid))?),
                "tag" => {
                    let raw = reader.read(&oid)?;
                    let tag = Object::parse(&raw)?;
                    tags.push(oid);
                    oid = std::str::from_utf8(tag.header(b"object ")?)?.to_owned();
                }
                _ => {
                    tags.push(oid);
                    break None;
                }
            }
        };
        if !tags.is_empty() {
            let mut index = self.index.write().unwrap();
            for tag in tags {
                index.peeled.insert(tag, root);
            }
        }
        Ok(root)
    }

    pub fn scan(
        &self,
        dir: &Path,
        snapshot: &Snapshot,
        fetch: impl FnOnce(&[&str]) -> Result<()>,
    ) -> Result<(Counts, IdentityPairs)> {
        let mut roots = Vec::new();
        let mut missing = Vec::new();
        {
            let index = self.index.read().unwrap();
            for tip in snapshot.tips() {
                match index.resolved(tip) {
                    Some(Some(i)) => roots.push(i),
                    Some(None) => {}
                    None => missing.push(tip),
                }
            }
        }
        if missing.is_empty() {
            self.complete_hits.fetch_add(1, Ordering::Relaxed);
        } else {
            fetch(&missing)?;
            let mut reader = Objects::new(dir)?;
            for tip in missing {
                if let Some(i) = self.resolve(&mut reader, tip)? {
                    roots.push(i);
                }
            }
        }

        // Reachability is repository-specific; merging branches must not count a
        // shared ancestor twice or attach a sibling fork's private commits.
        let index = self.index.read().unwrap();
        let mut visited = vec![false; index.nodes.len()];
        let mut counts = Counts::new();
        let mut pairs = IdentityPairs::new();
        let mut visits = 0;
        while let Some(i) = roots.pop() {
            if std::mem::replace(&mut visited[i], true) {
                continue;
            }
            visits += 1;
            let facts = index.nodes[i]
                .facts
                .get()
                .context("missing reachable commit metadata")?;
            for email in &facts.emails {
                *counts.entry(email.clone()).or_default() += 1;
            }
            pairs.extend(facts.identities.iter().cloned());
            roots.extend_from_slice(&facts.parents);
        }
        self.visits.fetch_add(visits, Ordering::Relaxed);
        Ok((counts, pairs))
    }
}
