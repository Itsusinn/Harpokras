use crate::{
    cli::Source,
    git::{self, git, string},
};
use anyhow::{Context, Result, ensure};
use reqwest::{Url, blocking::Client, header::LINK};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    path::{Path, PathBuf},
    time::Duration,
};

pub struct Target {
    pub label: String,
    pub name: String,
    pub url: String,
    pub local: Option<PathBuf>,
    pub github_id: Option<String>,
    expand_forks: bool,
    pub pr_head: Option<String>,
}

impl Target {
    fn repo(input: &str) -> Result<Self> {
        let local = Path::new(input)
            .exists()
            .then(|| std::fs::canonicalize(input))
            .transpose()?;
        let url = if let Some(path) = &local {
            string(git(path, &["rev-parse", "--absolute-git-dir"], None)?)?
        } else {
            input.to_owned()
        };
        let label = match &local {
            Some(path)
                if string(git(path, &["rev-parse", "--is-inside-work-tree"], None)?)? == "true" =>
            {
                string(git(path, &["rev-parse", "--show-toplevel"], None)?)?
            }
            Some(_) => url.clone(),
            None => match Url::parse(input) {
                Ok(mut url) if url.has_host() => {
                    // JSONL and progress logs need a stable label without URL credentials.
                    let _ = url.set_password(None);
                    let _ = url.set_username("");
                    url.set_query(None);
                    url.set_fragment(None);
                    url.to_string()
                }
                _ => input.to_owned(),
            },
        };
        let base = label
            .trim_end_matches('/')
            .rsplit(['/', ':'])
            .next()
            .unwrap_or_default();
        let name = base.strip_suffix(".git").unwrap_or(base);
        let name = if name.is_empty() || name == "." || name == ".." {
            "repository"
        } else {
            name
        };
        ensure!(
            Path::new(name).file_name().and_then(|n| n.to_str()) == Some(name),
            "invalid output repository name"
        );
        Ok(Self {
            name: name.to_owned(),
            label,
            url,
            local,
            github_id: None,
            expand_forks: false,
            pr_head: None,
        })
    }
    pub fn push_url(&self) -> Result<String> {
        if let Some(path) = &self.local {
            let url = string(git(path, &["remote", "get-url", "--push", "origin"], None)?)?;
            if !url.contains(':') && !Path::new(&url).is_absolute() {
                let bare = string(git(path, &["rev-parse", "--is-bare-repository"], None)?)?;
                let root = if bare == "true" {
                    PathBuf::from(&self.url)
                } else {
                    PathBuf::from(string(git(path, &["rev-parse", "--show-toplevel"], None)?)?)
                };
                return Ok(root.join(url).to_string_lossy().into_owned());
            }
            Ok(url)
        } else {
            Ok(self.url.clone())
        }
    }
}

#[derive(Deserialize)]
struct Owner {
    login: String,
}
#[derive(Deserialize)]
struct Repo {
    node_id: String,
    name: String,
    full_name: String,
    clone_url: String,
    owner: Owner,
    forks_count: usize,
}

fn insert_repo(repos: &mut BTreeMap<String, Target>, repo: Repo, descendants: bool) -> Result<()> {
    ensure!(
        !repo.name.is_empty()
            && repo.name != "."
            && repo.name != ".."
            && repo
                .name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)),
        "invalid repository name"
    );
    let expand = descendants && repo.forks_count > 0;
    repos
        .entry(repo.node_id.clone())
        .and_modify(|t| t.expand_forks |= expand)
        .or_insert(Target {
            label: repo.full_name,
            name: repo.name,
            url: repo.clone_url,
            local: None,
            github_id: Some(repo.node_id),
            expand_forks: expand,
            pr_head: None,
        });
    Ok(())
}

pub fn targets(args: &Source, include_pr_repos: bool, include_forks: bool) -> Result<Vec<Target>> {
    if let Some(input) = &args.repo {
        return Ok(vec![Target::repo(input)?]);
    }
    let org = args.github_org.is_some();
    let owner = args
        .github_org
        .as_ref()
        .or(args.github_user.as_ref())
        .context("missing owner")?;
    let token = env::var("GITHUB_TOKEN").ok().filter(|s| !s.is_empty());
    discover(
        "https://api.github.com/",
        owner,
        org,
        token.as_deref(),
        include_pr_repos,
        include_forks,
    )
}

fn discover(
    api: &str,
    owner: &str,
    org: bool,
    token: Option<&str>,
    include_pr_repos: bool,
    include_forks: bool,
) -> Result<Vec<Target>> {
    let pr_token = if include_pr_repos {
        Some(token.context("--include-pr-repos requires GITHUB_TOKEN for GitHub GraphQL")?)
    } else {
        None
    };
    ensure!(
        !owner.is_empty()
            && owner
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)),
        "invalid GitHub account name"
    );
    let client = Client::builder()
        .user_agent(concat!("Harpokras/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(60))
        .build()?;
    let mut endpoints = vec![format!(
        "{}{}/{owner}/repos",
        api,
        if org { "orgs" } else { "users" }
    )];
    if !org && token.is_some() {
        endpoints.push(format!("{api}user/repos"));
    }
    let mut repos = BTreeMap::new();
    for endpoint in endpoints {
        let mut url = Url::parse(&endpoint)?;
        if endpoint.ends_with("/user/repos") {
            url.query_pairs_mut().append_pair("visibility", "all");
        } else {
            url.query_pairs_mut()
                .append_pair("type", if org { "all" } else { "owner" });
        }
        for repo in repo_pages(&client, url, token)? {
            if repo.owner.login.eq_ignore_ascii_case(owner) {
                insert_repo(&mut repos, repo, true)?;
            }
        }
    }
    if let Some(token) = pr_token {
        let owned = repos.len();
        let count = github::collect(&client, &format!("{api}graphql"), owner, token, &mut repos)?;
        eprintln!(
            "{owner}: {owned} owned repositories, {count} authored PRs, {} distinct scan targets",
            repos.len()
        );
    }
    if include_forks {
        let mut expanded = BTreeSet::new();
        loop {
            let parents: Vec<_> = repos
                .iter()
                .filter(|(id, t)| t.expand_forks && !expanded.contains(*id))
                .map(|(id, t)| (id.clone(), t.label.clone()))
                .collect();
            if parents.is_empty() {
                break;
            }
            for (id, label) in parents {
                let children = if let Some(token) = token {
                    github::forks(&client, &format!("{api}graphql"), &id, token)
                } else {
                    repo_pages(
                        &client,
                        Url::parse(&format!("{api}repos/{label}/forks"))?,
                        None,
                    )
                }
                .with_context(|| format!("listing forks of {label}"))?;
                for child in children {
                    insert_repo(&mut repos, child, true)?;
                }
                expanded.insert(id);
            }
        }
        eprintln!(
            "Including downstream forks: {} distinct scan targets",
            repos.len()
        );
    }
    let mut targets: Vec<_> = repos.into_values().collect();
    targets.sort_by(|a, b| a.label.cmp(&b.label));
    Ok(targets)
}

fn repo_pages(client: &Client, endpoint: Url, token: Option<&str>) -> Result<Vec<Repo>> {
    let mut repos = Vec::new();
    for page in 1.. {
        let mut url = endpoint.clone();
        url.query_pairs_mut()
            .append_pair("per_page", "100")
            .append_pair("page", &page.to_string());
        let mut req = client
            .get(url)
            .header("Accept", "application/vnd.github+json");
        if let Some(token) = token {
            req = req.bearer_auth(token);
        }
        let response = req.send()?.error_for_status()?;
        let more = response.headers().get_all(LINK).iter().any(|v| {
            v.to_str()
                .unwrap_or("")
                .split(',')
                .any(|p| p.contains("rel=\"next\""))
        });
        repos.extend(response.json::<Vec<Repo>>()?);
        if !more {
            break;
        }
    }
    Ok(repos)
}

#[derive(Default)]
pub struct Snapshot {
    pub refs: BTreeMap<String, String>,
    pub symbolic: BTreeMap<String, String>,
    pub head: Option<String>,
    pub head_ref: Option<String>,
    pub format: String,
    pub shallow: bool,
}

impl Snapshot {
    pub fn read(target: &Target) -> Result<Self> {
        if let Some(oid) = &target.pr_head {
            return Ok(Self {
                head: Some(oid.clone()),
                format: if oid.len() == 64 { "sha256" } else { "sha1" }.into(),
                ..Self::default()
            });
        }
        let mut s = Self::default();
        if let Some(path) = &target.local {
            let list = string(git(
                path,
                &[
                    "for-each-ref",
                    "--format=%(refname)%09%(objectname)%09%(symref)",
                    "refs/heads",
                    "refs/tags",
                    "refs/remotes",
                ],
                None,
            )?)?;
            for line in list.lines() {
                let parts: Vec<_> = line.split('\t').collect();
                ensure!(parts.len() == 3, "unexpected ref record: {line}");
                s.refs.insert(parts[0].into(), parts[1].into());
                if !parts[2].is_empty() {
                    s.symbolic.insert(parts[0].into(), parts[2].into());
                }
            }
            s.head_ref = optional_ref(path, &["symbolic-ref", "-q", "HEAD"])?;
            s.head = optional_ref(path, &["rev-parse", "--verify", "--quiet", "HEAD"])?;
            s.format = string(git(path, &["rev-parse", "--show-object-format"], None)?)?;
            s.shallow =
                string(git(path, &["rev-parse", "--is-shallow-repository"], None)?)? == "true";
        } else {
            let mut cmd = git::network(Path::new("."), target.github_id.is_some());
            cmd.args([
                "ls-remote",
                "--symref",
                "--",
                &target.url,
                "HEAD",
                "refs/heads/*",
                "refs/tags/*",
            ]);
            for line in string(git::run(cmd, None)?)?.lines() {
                let (value, name) = line
                    .split_once('\t')
                    .context("invalid ls-remote response")?;
                if name == "HEAD" {
                    if let Some(branch) = value.strip_prefix("ref: ") {
                        s.head_ref = Some(branch.into());
                    } else {
                        s.head = Some(value.into());
                    }
                } else if !name.ends_with("^{}") {
                    s.refs.insert(name.into(), value.into());
                }
            }
            s.format = if s.tips().iter().next().is_some_and(|s| s.len() == 64) {
                "sha256"
            } else {
                "sha1"
            }
            .into();
        }
        if let Some(head_ref) = &s.head_ref
            && let Some(branch_oid) = s.refs.get(head_ref)
        {
            ensure!(
                s.head.as_ref() == Some(branch_oid),
                "HEAD changed during discovery; retry this repository"
            );
        }
        // Keep out-of-scope symbolic targets reachable as direct refs in the result.
        s.symbolic.retain(|_, dest| s.refs.contains_key(dest));
        if s.head.is_some() && s.head_ref.as_ref().is_some_and(|r| !s.refs.contains_key(r)) {
            s.head_ref = None;
        }
        Ok(s)
    }

    pub fn tips(&self) -> BTreeSet<&str> {
        self.refs
            .values()
            .chain(self.head.iter())
            .map(String::as_str)
            .collect()
    }

    pub fn prepare(&self, dir: &Path, target: &Target) -> Result<()> {
        git(
            dir,
            &[
                "init",
                "--bare",
                "--template=",
                "--initial-branch=main",
                &format!("--object-format={}", self.format),
            ],
            None,
        )?;
        let tips = self.tips();
        if !tips.is_empty() {
            let input = tips.into_iter().collect::<Vec<_>>().join("\n") + "\n";
            let mut cmd = git::network(dir, target.github_id.is_some());
            cmd.args([
                "fetch",
                "--stdin",
                "--no-tags",
                "--no-write-fetch-head",
                "--no-auto-maintenance",
                "--update-shallow",
                "--",
                &target.url,
            ]);
            git::run(cmd, Some(input.as_bytes()))?;
        }
        Ok(())
    }

    pub fn commits(&self, dir: &Path) -> Result<Vec<String>> {
        let input = self.tips().into_iter().collect::<Vec<_>>().join("\n");
        let list = string(git(
            dir,
            &["rev-list", "--topo-order", "--reverse", "--stdin"],
            Some(input.as_bytes()),
        )?)?;
        Ok(list.lines().map(str::to_owned).collect())
    }
}

fn optional_ref(path: &Path, args: &[&str]) -> Result<Option<String>> {
    let out = git::command(path).args(args).output()?;
    if out.status.code() == Some(1) {
        return Ok(None);
    }
    ensure!(
        out.status.success(),
        "git {}: {}",
        args[0],
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(Some(string(out.stdout)?))
}

mod github;

#[cfg(test)]
mod tests;
