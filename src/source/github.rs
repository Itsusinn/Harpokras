use super::{Repo, Target, insert_repo};
use anyhow::{Context, Result, ensure};
use reqwest::blocking::Client;
use serde::{Deserialize, de::DeserializeOwned};
use std::collections::{BTreeMap, HashSet};

const REPO_FIELDS: &str = r#"fragment RepositoryFields on Repository {
  node_id:id name full_name:nameWithOwner clone_url:url forks_count:forkCount owner{login}
}"#;
const PULL_REQUESTS: &str = r#"query($login:String!,$after:String) {
  user(login:$login){pullRequests(first:100,after:$after,orderBy:{field:CREATED_AT,direction:ASC}){
    nodes{number state headRefOid repository{...RepositoryFields} headRepository{...RepositoryFields}}
    pageInfo{hasNextPage endCursor}
  }}
}"#;
const FORKS: &str = r#"query($id:ID!,$after:String) {
  node(id:$id){... on Repository{forks(first:100,after:$after,orderBy:{field:CREATED_AT,direction:ASC}){
    nodes{...RepositoryFields} pageInfo{hasNextPage endCursor}
  }}}
}"#;

#[derive(Deserialize)]
struct Response<D> {
    data: Option<D>,
    #[serde(default)]
    errors: Vec<ApiError>,
}
#[derive(Deserialize)]
struct ApiError {
    message: String,
}
#[derive(Deserialize)]
struct PrData {
    user: Option<User>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct User {
    pull_requests: Page<PullRequest>,
}
#[derive(Deserialize)]
struct ForkData {
    node: Option<Parent>,
}
#[derive(Deserialize)]
struct Parent {
    forks: Page<Repo>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page<T> {
    nodes: Vec<T>,
    page_info: PageInfo,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    has_next_page: bool,
    end_cursor: Option<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum State {
    Open,
    Closed,
    Merged,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullRequest {
    number: u64,
    state: State,
    head_ref_oid: String,
    repository: Repo,
    head_repository: Option<Repo>,
}

fn query<D: DeserializeOwned>(
    client: &Client,
    endpoint: &str,
    token: &str,
    query: &str,
    variables: serde_json::Value,
) -> Result<D> {
    let result: Response<D> = client
        .post(endpoint)
        .bearer_auth(token)
        .json(&serde_json::json!({"query":format!("{query}\n{REPO_FIELDS}"),"variables":variables}))
        .send()?
        .error_for_status()?
        .json()?;
    if let Some(error) = result.errors.first() {
        anyhow::bail!("GitHub GraphQL: {}", error.message);
    }
    result.data.context("GitHub returned no data")
}

fn pages<T>(
    mut read: impl FnMut(Option<&str>) -> Result<Page<T>>,
    mut visit: impl FnMut(T) -> Result<()>,
) -> Result<usize> {
    let mut after: Option<String> = None;
    let mut seen = HashSet::new();
    let mut total = 0;
    loop {
        let page = read(after.as_deref())?;
        total += page.nodes.len();
        for node in page.nodes {
            visit(node)?;
        }
        if !page.page_info.has_next_page {
            return Ok(total);
        }
        let next = page
            .page_info
            .end_cursor
            .context("missing GitHub pagination cursor")?;
        ensure!(
            seen.insert(next.clone()),
            "repeated GitHub pagination cursor"
        );
        after = Some(next);
    }
}

impl PullRequest {
    fn add_to(self, repos: &mut BTreeMap<String, Target>) -> Result<()> {
        if matches!(self.state, State::Merged) {
            return insert_repo(repos, self.repository, true);
        }
        if let Some(head) = self.head_repository {
            return insert_repo(repos, head, false);
        }
        // GitHub retains the PR head even when the head repository disappears.
        let oid = self.head_ref_oid;
        ensure!(
            matches!(oid.len(), 40 | 64) && oid.bytes().all(|c| c.is_ascii_hexdigit()),
            "invalid head OID on {}#{}",
            self.repository.full_name,
            self.number
        );
        let base = self.repository;
        let pr_ref = format!("refs/pull/{}/head", self.number);
        let key = format!("{}@{pr_ref}", base.node_id);
        repos.entry(key).or_insert(Target {
            label: format!("{}@{pr_ref}", base.full_name),
            name: base.name,
            url: base.clone_url,
            local: None,
            github_id: Some(base.node_id),
            expand_forks: false,
            pr_head: Some(oid),
        });
        Ok(())
    }
}

pub(super) fn collect(
    client: &Client,
    endpoint: &str,
    owner: &str,
    token: &str,
    repos: &mut BTreeMap<String, Target>,
) -> Result<usize> {
    pages(
        |after| {
            let data: PrData = query(
                client,
                endpoint,
                token,
                PULL_REQUESTS,
                serde_json::json!({"login":owner,"after":after}),
            )?;
            Ok(data
                .user
                .with_context(|| format!("GitHub returned no user for {owner}"))?
                .pull_requests)
        },
        |pr| pr.add_to(repos),
    )
}

pub(super) fn forks(
    client: &Client,
    endpoint: &str,
    parent: &str,
    token: &str,
) -> Result<Vec<Repo>> {
    let mut repos = Vec::new();
    pages(
        |after| {
            let data: ForkData = query(
                client,
                endpoint,
                token,
                FORKS,
                serde_json::json!({"id":parent,"after":after}),
            )?;
            Ok(data.node.context("GitHub returned no fork parent")?.forks)
        },
        |repo| {
            repos.push(repo);
            Ok(())
        },
    )?;
    Ok(repos)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    fn repo(id: &str) -> Value {
        json!({"node_id":id,"name":"project","full_name":format!("{id}/project"),"owner":{"login":id},"clone_url":format!("https://github.com/{id}/project.git"),"forks_count":5})
    }
    fn pr(state: &str, head: Value) -> PullRequest {
        serde_json::from_value(json!({"state":state,"number":7,"headRefOid":"a".repeat(40),"repository":repo("base"),"headRepository":head})).unwrap()
    }
    #[test]
    fn unmerged_selects_only_head_and_merged_or_ownership_enables_forks() {
        let mut repos = BTreeMap::new();
        pr("OPEN", repo("contributor")).add_to(&mut repos).unwrap();
        assert_eq!(repos.len(), 1);
        assert!(!repos["contributor"].expand_forks);
        pr("CLOSED", repo("base")).add_to(&mut repos).unwrap();
        assert!(!repos["base"].expand_forks);
        pr("MERGED", Value::Null).add_to(&mut repos).unwrap();
        assert!(repos["base"].expand_forks);
        insert_repo(
            &mut repos,
            serde_json::from_value(repo("contributor")).unwrap(),
            true,
        )
        .unwrap();
        assert!(repos["contributor"].expand_forks);
    }
    #[test]
    fn missing_source_is_exactly_the_pr_head_even_if_base_is_also_selected() {
        let mut repos = BTreeMap::new();
        pr("CLOSED", Value::Null).add_to(&mut repos).unwrap();
        pr("MERGED", Value::Null).add_to(&mut repos).unwrap();
        assert_eq!(repos.len(), 2);
        let target = &repos["base@refs/pull/7/head"];
        assert_eq!(target.label, "base/project@refs/pull/7/head");
        assert!(!target.expand_forks);
        let snapshot = crate::source::Snapshot::read(target).unwrap();
        assert_eq!(
            snapshot.tips().into_iter().collect::<Vec<_>>(),
            ["a".repeat(40)]
        );
    }
}
