use super::*;
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    thread,
};
use tempfile::TempDir;

struct Page {
    path: &'static str,
    next: bool,
    repos: Vec<Value>,
}
fn serve(pages: Vec<Page>, authenticated: bool) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        for page in pages {
            let (mut conn, _) = listener.accept().unwrap();
            let mut lines = BufReader::new(&conn).lines();
            let request = lines.next().unwrap().unwrap();
            assert!(
                request.starts_with(&format!("GET {}?", page.path)),
                "{request}"
            );
            let headers: Vec<_> = lines
                .map(Result::unwrap)
                .take_while(|l| !l.is_empty())
                .map(|s| s.to_lowercase())
                .collect();
            assert_eq!(
                headers
                    .iter()
                    .any(|s| s == "authorization: bearer test-token"),
                authenticated
            );
            let body = serde_json::to_vec(&page.repos).unwrap();
            writeln!(conn,"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r",body.len()).unwrap();
            if page.next {
                assert!(request.contains("&page=1 "));
                writeln!(
                    conn,
                    "Link: <http://{addr}{}?page=2>; rel=\"next\"\r",
                    page.path
                )
                .unwrap();
            } else if page.path == "/users/alice/repos" {
                assert!(request.contains("&page=2 "));
            }
            conn.write_all(b"\r\n").unwrap();
            conn.write_all(&body).unwrap();
        }
    });
    (format!("http://{addr}/"), server)
}
fn record(id: u64, owner: &str, name: &str, url: &str) -> Value {
    json!({"node_id":format!("repo-{id}"),"owner":{"login":owner},"name":name,"full_name":format!("{owner}/{name}"),
        "clone_url":url,"archived":true,"fork":true,"forks_count":0})
}

#[test]
fn paginated_public_and_private_discovery_continues_after_repo_failure() {
    let temp = TempDir::new().unwrap();
    let healthy = temp.path().join("ok.git");
    git(
        temp.path(),
        &["init", "--bare", "--template=", healthy.to_str().unwrap()],
        None,
    )
    .unwrap();
    let tree = string(git(&healthy, &["mktree"], Some(b"")).unwrap()).unwrap();
    let raw = format!(
        "tree {tree}\nauthor A <same@example.test> 1700000000 +0000\ncommitter B <same@example.test> 1700000000 +0000\n\nshared commit\n"
    );
    let oid = string(
        git(
            &healthy,
            &["hash-object", "-t", "commit", "-w", "--stdin"],
            Some(raw.as_bytes()),
        )
        .unwrap(),
    )
    .unwrap();
    git(&healthy, &["update-ref", "refs/heads/main", &oid], None).unwrap();
    let url = Url::from_file_path(&healthy).unwrap();
    let public = record(1, "Alice", "Public", url.as_str());
    let private = record(3, "Alice", "Private", url.as_str());
    let bad_url = Url::from_file_path(temp.path().join("missing.git")).unwrap();
    let bad = record(2, "Alice", "Broken", bad_url.as_str());
    let (addr, server) = serve(
        vec![
            Page {
                path: "/users/alice/repos",
                next: true,
                repos: vec![public.clone()],
            },
            Page {
                path: "/users/alice/repos",
                next: false,
                repos: vec![bad],
            },
            Page {
                path: "/user/repos",
                next: false,
                repos: vec![
                    public,
                    private,
                    record(4, "Other", "FilterMe", url.as_str()),
                ],
            },
        ],
        true,
    );
    let targets = discover(&addr, "alice", false, Some("test-token"), false, false).unwrap();
    server.join().unwrap();
    assert_eq!(
        targets.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
        ["Broken", "Private", "Public"]
    );
    let jsonl = temp.path().join("commits.jsonl");
    let csv = temp.path().join("identities.csv");
    let failed = crate::seek_targets(
        targets,
        Some(jsonl.clone()),
        Some(csv.clone()),
        false,
        false,
    )
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(csv).unwrap(),
        "name,email\r\nA,same@example.test\r\nB,same@example.test\r\n"
    );
    assert_eq!(failed, ["Alice/Broken"]);
    let records = std::fs::read_to_string(jsonl).unwrap();
    let rows: Vec<Value> = records
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["repository"], "Alice/Private");
    assert_eq!(rows[1]["repository"], "Alice/Public");
    assert!(rows.iter().all(|row| row["commit"] == oid));
}

#[test]
fn pr_discovery_merges_base_repos_across_pages() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/graphql", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let owned = record(1, "Alice", "Public", "https://github.com/Alice/Public");
        let external = record(2, "Team", "Public", "https://github.com/Team/Public");
        for (after, next, repos) in [
            (None, true, vec![owned, external.clone()]),
            (Some("page-two"), false, vec![external]),
        ] {
            let (mut conn, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&conn);
            let mut header = String::new();
            reader.read_line(&mut header).unwrap();
            assert_eq!(header.trim_end(), "POST /graphql HTTP/1.1");
            let mut length = 0;
            let mut auth = false;
            loop {
                header.clear();
                reader.read_line(&mut header).unwrap();
                if header.trim_end().is_empty() {
                    break;
                }
                let (key, val) = header.split_once(':').unwrap();
                if key.eq_ignore_ascii_case("Content-Length") {
                    length = val.trim().parse().unwrap();
                }
                if key.eq_ignore_ascii_case("Authorization") {
                    auth = val.trim() == "Bearer test-token";
                }
            }
            assert!(auth);
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let req: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(req["variables"], json!({"login":"Alice","after":after}));
            let nodes: Vec<_> = repos
                .into_iter()
                .map(|repo| json!({"repository":repo,"state":"MERGED","number":27,"headRefOid":"abc","headRepository":null}))
                .collect();
            let data = json!({"data":{"user":{"pullRequests":{"nodes":nodes,"pageInfo":{
                "hasNextPage":next,"endCursor":if next {"page-two"} else {"finished"}
            }}}}});
            let body = serde_json::to_vec(&data).unwrap();
            write!(conn, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n", body.len()).unwrap();
            conn.write_all(&body).unwrap();
        }
    });
    let mut repos = BTreeMap::new();
    insert_repo(
        &mut repos,
        serde_json::from_value(record(
            1,
            "Alice",
            "Public",
            "https://github.com/Alice/Public.git",
        ))
        .unwrap(),
        true,
    )
    .unwrap();
    let count =
        github::collect(&Client::new(), &endpoint, "Alice", "test-token", &mut repos).unwrap();
    server.join().unwrap();
    assert_eq!(count, 3);
    assert_eq!(repos.len(), 2);
    assert_eq!(repos["repo-1"].url, "https://github.com/Alice/Public.git");
    assert_eq!(repos["repo-2"].label, "Team/Public");
}

#[test]
fn pr_discovery_requires_a_user_and_authentication() {
    use crate::cli::Cli;
    use clap::Parser;
    assert!(
        Cli::try_parse_from(["harpokras", "seek", "--repo", ".", "--include-pr-repos"]).is_err()
    );
    assert!(
        Cli::try_parse_from([
            "harpokras",
            "seek",
            "--github-org",
            "Team",
            "--include-pr-repos"
        ])
        .is_err()
    );
    let err = discover("http://127.0.0.1:1/", "Alice", false, None, true, false)
        .err()
        .unwrap();
    assert!(err.to_string().contains("GITHUB_TOKEN"));
}

#[test]
fn fork_discovery_recurses_and_deduplicates_by_id() {
    let mut parent = record(1, "Demo", "root", "https://github.com/Demo/root.git");
    parent["forks_count"] = json!(1);
    let mut child = record(
        2,
        "Contributor",
        "root",
        "https://github.com/Contributor/root.git",
    );
    child["forks_count"] = json!(1);
    let grandchild = record(
        3,
        "Other",
        "renamed",
        "https://github.com/Other/renamed.git",
    );
    let (api, server) = serve(
        vec![
            Page {
                path: "/orgs/demo/repos",
                next: false,
                repos: vec![parent.clone()],
            },
            Page {
                path: "/repos/Demo/root/forks",
                next: false,
                repos: vec![child.clone()],
            },
            Page {
                path: "/repos/Contributor/root/forks",
                next: false,
                repos: vec![grandchild, parent],
            },
        ],
        false,
    );
    let targets = discover(&api, "demo", true, None, false, true).unwrap();
    server.join().unwrap();
    let names: Vec<_> = targets.iter().map(|t| t.label.as_str()).collect();
    assert_eq!(names, ["Contributor/root", "Demo/root", "Other/renamed"]);
}

#[test]
fn bulk_csv_attributes_shared_and_fork_only_history() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("root.git");
    git(
        temp.path(),
        &[
            "init",
            "--bare",
            "--template=",
            "--initial-branch=main",
            root.to_str().unwrap(),
        ],
        None,
    )
    .unwrap();
    let tree = string(git(&root, &["mktree"], Some(b"")).unwrap()).unwrap();
    let add = |dir: &Path, parent: &str, name: &str| {
        let raw = format!(
            "tree {tree}\n{parent}author {name} <user@example.org> 1700000000 +0000\ncommitter {name} <user@example.org> 1700000000 +0000\n\nsubject\n"
        );
        let id = string(
            git(
                dir,
                &["hash-object", "-t", "commit", "-w", "--stdin"],
                Some(raw.as_bytes()),
            )
            .unwrap(),
        )
        .unwrap();
        git(dir, &["update-ref", "refs/heads/main", &id], None).unwrap();
        id
    };
    let first = add(&root, "", "Shared");
    let same = temp.path().join("same.git");
    let fork = temp.path().join("fork.git");
    for dest in [&same, &fork] {
        git(
            temp.path(),
            &[
                "clone",
                "--bare",
                root.to_str().unwrap(),
                dest.to_str().unwrap(),
            ],
            None,
        )
        .unwrap();
    }
    add(&fork, &format!("parent {first}\n"), "Fork Only");
    let targets = [("Owner/root", root), ("A/fork", same), ("B/fork", fork)]
        .into_iter()
        .map(|(label, path)| {
            let mut target = Target::repo(path.to_str().unwrap()).unwrap();
            target.label = label.to_owned();
            target
        })
        .collect();
    let path = temp.path().join("attribution.csv");
    assert!(
        crate::seek_targets(targets, None, Some(path.clone()), true, true)
            .unwrap()
            .is_empty()
    );
    let mut csv = csv::Reader::from_path(path).unwrap();
    assert_eq!(
        csv.headers().unwrap().iter().collect::<Vec<_>>(),
        ["name", "email", "repos"]
    );
    let pairs: Vec<(String, String, String)> = csv.deserialize().map(Result::unwrap).collect();
    assert_eq!(pairs.len(), 2);
    assert_eq!(pairs[0].0, "Fork Only");
    assert_eq!(
        serde_json::from_str::<Vec<String>>(&pairs[0].2).unwrap(),
        ["B/fork"]
    );
    assert_eq!(pairs[1].0, "Shared");
    assert_eq!(
        serde_json::from_str::<Vec<String>>(&pairs[1].2).unwrap(),
        ["A/fork", "B/fork", "Owner/root"]
    );
}

#[test]
fn org_discovery_includes_archived_forks() {
    let (addr, server) = serve(
        vec![Page {
            path: "/orgs/demo/repos",
            next: false,
            repos: vec![record(
                1,
                "Demo",
                "Fork",
                "https://github.com/Demo/Fork.git",
            )],
        }],
        false,
    );
    let targets = discover(&addr, "demo", true, None, false, false).unwrap();
    assert_eq!(targets[0].name, "Fork");
    server.join().unwrap();
}
