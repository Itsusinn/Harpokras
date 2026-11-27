use super::*;
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Write},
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
                assert!(request.contains("&page=1&"));
                writeln!(
                    conn,
                    "Link: <http://{addr}{}?page=2>; rel=\"next\"\r",
                    page.path
                )
                .unwrap();
            } else if page.path == "/users/alice/repos" {
                assert!(request.contains("&page=2&"));
            }
            conn.write_all(b"\r\n").unwrap();
            conn.write_all(&body).unwrap();
        }
    });
    (format!("http://{addr}/"), server)
}
fn record(id: u64, owner: &str, name: &str, url: &str) -> Value {
    json!({"id":id,"owner":{"login":owner},"name":name,"full_name":format!("{owner}/{name}"),
        "clone_url":url,"archived":true,"fork":true})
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
    let targets = discover(&addr, "alice", false, Some("test-token")).unwrap();
    server.join().unwrap();
    assert_eq!(
        targets.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
        ["Broken", "Private", "Public"]
    );
    let jsonl = temp.path().join("commits.jsonl");
    let csv = temp.path().join("identities.csv");
    let failed = crate::seek_targets(targets, Some(jsonl.clone()), Some(csv.clone())).unwrap();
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
    let targets = discover(&addr, "demo", true, None).unwrap();
    assert_eq!(targets[0].name, "Fork");
    server.join().unwrap();
}
