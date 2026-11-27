use crate::source::{Snapshot, Target};
use anyhow::{Context, Result, ensure};
use reqwest::blocking::Client;
use serde::Deserialize;
use std::collections::HashMap;

// For larger ref lists and API errors the caller reads the full Git advertisement.
const QUERY: &str = r#"query($ids:[ID!]!){nodes(ids:$ids){... on Repository{
  id defaultBranchRef {target{oid}}
  heads:refs(refPrefix:"refs/heads/",first:100){nodes{name target{oid}} pageInfo{hasNextPage}}
  tags:refs(refPrefix:"refs/tags/",first:100){nodes{name target{oid}} pageInfo{hasNextPage}}
}}}"#;
#[derive(Deserialize)]
struct Response {
    data: Option<Data>,
    #[serde(default)]
    errors: Vec<serde_json::Value>,
}
#[derive(Deserialize)]
struct Data {
    nodes: Vec<Option<Repository>>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Repository {
    id: String,
    heads: Connection,
    tags: Connection,
    default_branch_ref: Option<Head>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Connection {
    nodes: Vec<NamedRef>,
    page_info: PageInfo,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    has_next_page: bool,
}
#[derive(Deserialize)]
struct NamedRef {
    name: String,
    target: Object,
}
#[derive(Deserialize)]
struct Head {
    target: Object,
}
#[derive(Deserialize)]
struct Object {
    oid: String,
}

pub(super) fn read(
    client: &Client,
    token: &str,
    targets: &[Target],
) -> Result<HashMap<String, Snapshot>> {
    let ids: Vec<_> = targets
        .iter()
        .filter(|t| t.pr_head.is_none())
        .filter_map(|t| t.github_id.as_deref())
        .collect();
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let response: Response = client
        .post("https://api.github.com/graphql")
        .bearer_auth(token)
        .json(&serde_json::json!({"query":QUERY,"variables":{"ids":ids}}))
        .send()?
        .error_for_status()?
        .json()?;
    // Never accept partial ref data for a repository with a field-level error.
    let nodes = response.data.context("missing repository refs")?.nodes;
    ensure!(nodes.len() == ids.len(), "incomplete GitHub node list");
    let mut snapshots = HashMap::new();
    for (index, repo) in nodes.into_iter().enumerate() {
        let Some(repo) = repo else {
            continue;
        };
        if response.errors.iter().any(|e| {
            e.pointer("/path/1")
                .and_then(|i| i.as_u64())
                .is_none_or(|i| i == index as u64)
        }) || repo.heads.page_info.has_next_page
            || repo.tags.page_info.has_next_page
        {
            continue;
        }
        let mut snapshot = Snapshot {
            head: repo.default_branch_ref.map(|r| r.target.oid),
            format: "sha1".into(),
            ..Default::default()
        };
        for (prefix, conn) in [("refs/heads/", repo.heads), ("refs/tags/", repo.tags)] {
            for r in conn.nodes {
                snapshot
                    .refs
                    .insert(format!("{prefix}{}", r.name), r.target.oid);
            }
        }
        if snapshot.tips().iter().any(|s| s.len() != 40) {
            continue;
        }
        snapshots.insert(repo.id, snapshot);
    }
    Ok(snapshots)
}
