use serde_json::Value;
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};
use tempfile::TempDir;

fn exec(dir: &Path, program: &str, args: &[&str], stdin: &[u8]) -> Output {
    let mut child = Command::new(program)
        .current_dir(dir)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        )
        .env("GIT_AUTHOR_NAME", "Alice")
        .env("GIT_COMMITTER_NAME", "Builder")
        .env("GIT_AUTHOR_EMAIL", "old@example.com")
        .env("GIT_COMMITTER_EMAIL", "old@example.com")
        .env("GIT_AUTHOR_DATE", "1700000000 +0830")
        .env("GIT_COMMITTER_DATE", "1700000100 -0400")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    child.wait_with_output().unwrap()
}
fn ok(out: Output) -> String {
    assert!(
        out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim_end().to_owned()
}
fn git(p: &Path, args: &[&str]) -> String {
    ok(exec(p, "git", args, b""))
}
fn app(p: &Path, args: &[&str]) -> Output {
    exec(p, env!("CARGO_BIN_EXE_harpokras"), args, b"")
}
fn st(p: &Path) -> &str {
    p.to_str().unwrap()
}
fn object(p: &Path, kind: &str, body: &[u8]) -> String {
    ok(exec(
        p,
        "git",
        &["hash-object", "-w", "--stdin", "-t", kind],
        body,
    ))
}
fn commit(p: &Path, tree: &str, parents: &[&str], email: &str, msg: &[u8], signed: bool) -> String {
    let mut raw = format!("tree {tree}\n");
    for parent in parents {
        raw.push_str(&format!("parent {parent}\n"));
    }
    raw.push_str(&format!(
        "author Alice <{email}> 1700000000 +0830\ncommitter Builder <{email}> 1700000100 -0400\n"
    ));
    if signed {
        raw.push_str(
            "gpgsig -----BEGIN SSH SIGNATURE-----\n ZmFrZQ==\n -----END SSH SIGNATURE-----\n",
        );
    }
    let mut raw = raw.into_bytes();
    raw.push(b'\n');
    raw.extend_from_slice(msg);
    object(p, "commit", &raw)
}

struct History {
    temp: TempDir,
    repo: PathBuf,
    tree: String,
    base: String,
    old: String,
    side: String,
    head: String,
}

impl History {
    fn new() -> Self {
        let temp = TempDir::new().unwrap();
        let repo = temp.path().join("source");
        git(
            temp.path(),
            &["init", "--initial-branch=main", "--template=", st(&repo)],
        );
        let blob = object(&repo, "blob", b"preserve this file\n");
        let tree = ok(exec(
            &repo,
            "git",
            &["mktree"],
            format!("100644 blob {blob}\tfile.txt\n").as_bytes(),
        ));
        let base = commit(&repo, &tree, &[], "base@example.net", b"base\n", true);
        let old = commit(
            &repo,
            &tree,
            &[&base],
            "old@example.com",
            b"old@example.com and old@example.com\n\nCo-authored-by: Eve <old@example.com>\n",
            true,
        );
        let side = commit(&repo, &tree, &[&base], "side@example.net", b"side\n", false);
        let head = commit(
            &repo,
            &tree,
            &[&old, &side],
            "merge@example.net",
            b"merge\n",
            true,
        );
        for (r, id) in [
            ("refs/heads/main", &head),
            ("refs/heads/side", &side),
            ("refs/tags/light", &old),
            ("refs/tags/base", &base),
            ("refs/tags/blob", &blob),
        ] {
            git(&repo, &["update-ref", r, id]);
        }
        let tag = object(&repo,"tag",format!("object {old}\ntype commit\ntag signed\ntagger Tag <tag@example.net> 1700000000 +0000\n\nnotes\n-----BEGIN SSH SIGNATURE-----\nZmFrZQ==\n-----END SSH SIGNATURE-----\n").as_bytes());
        git(&repo, &["update-ref", "refs/tags/signed", &tag]);
        let nested = object(&repo,"tag",format!("object {tag}\ntype tag\ntag nested\ntagger Tag <tag@example.net> 1700000000 +0000\n\nouter\n").as_bytes());
        git(&repo, &["update-ref", "refs/tags/nested", &nested]);
        Self {
            temp,
            repo,
            tree,
            base,
            old,
            side,
            head,
        }
    }
    fn path(&self, name: &str) -> PathBuf {
        self.temp.path().join(name)
    }
    fn remote(&self) -> PathBuf {
        let remote = self.path("remote.git");
        git(
            self.temp.path(),
            &["clone", "--bare", "--no-local", st(&self.repo), st(&remote)],
        );
        git(&self.repo, &["remote", "add", "origin", st(&remote)]);
        remote
    }
}

#[test]
fn seek_csv_pairs_names_with_their_own_email() {
    let h = History::new();
    let raw = format!(
        "tree {}\nauthor 李, \"Q\" <personal@example.org> 1700000000 +0830\ncommitter 李, \"Q\" <work@example.org> 1700000000 +0830\n\nContact help@example.org\n\nCo-authored-by: 李, \"Q\" <personal@example.org>\nReviewed-by: Kay <work@example.org>\nSigned-off-by: Eve <old@example.com>\nCc: <unnamed@example.org>\n",
        h.tree
    );
    let tip = object(&h.repo, "commit", raw.as_bytes());
    git(&h.repo, &["update-ref", "refs/heads/csv", &tip]);
    let csv = h.path("pairs.csv");
    let args = ["seek", "--repo", ".", "--csv", st(&csv)];
    ok(app(&h.repo, &args));

    let mut reader = csv::Reader::from_path(&csv).unwrap();
    assert_eq!(
        reader.headers().unwrap().iter().collect::<Vec<_>>(),
        ["name", "email"]
    );
    let rows: Vec<(String, String)> = reader.deserialize().map(Result::unwrap).collect();
    assert!(rows.windows(2).all(|w| w[0] < w[1]));
    for (name, email) in [
        ("Alice", "old@example.com"),
        ("Builder", "old@example.com"),
        ("Eve", "old@example.com"),
        ("Kay", "work@example.org"),
        ("李, \"Q\"", "personal@example.org"),
        ("李, \"Q\"", "work@example.org"),
    ] {
        assert!(rows.contains(&(name.into(), email.into())));
    }
    assert!(
        !rows
            .iter()
            .any(|(_, e)| e == "help@example.org" || e == "unnamed@example.org")
    );
    let original = fs::read(&csv).unwrap();
    assert!(!app(&h.repo, &args).status.success());
    assert_eq!(original, fs::read(csv).unwrap());
}

#[test]
fn seek_and_rewrite_graph() {
    let h = History::new();
    let tracking = commit(
        &h.repo,
        &h.tree,
        &[],
        "tracking@example.net",
        b"remote only\n",
        false,
    );
    git(
        &h.repo,
        &["update-ref", "refs/remotes/origin/extra", &tracking],
    );
    git(
        &h.repo,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/extra",
        ],
    );
    let mut raw_message = b"detached ".to_vec();
    raw_message.extend([0xff, b'\n']);
    let detached = commit(
        &h.repo,
        &h.tree,
        &[],
        "detached@example.net",
        &raw_message,
        false,
    );
    git(&h.repo, &["update-ref", "--no-deref", "HEAD", &detached]);
    let jsonl = h.path("seek.jsonl");
    let summary = ok(app(
        &h.repo,
        &["seek", "--repo", ".", "--jsonl", st(&jsonl)],
    ));
    assert!(summary.contains("old@example.com\t1\t1"));
    let rows: Vec<Value> = fs::read_to_string(jsonl)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(rows.len(), 6);
    let row = rows.iter().find(|row| row["commit"] == h.old).unwrap();
    assert_eq!(row["emails"].as_array().unwrap().len(), 5);
    assert_eq!(row["emails"][4]["line"], 3);
    assert_eq!(row["emails"][4]["column"], 22);
    assert_eq!(row["author"]["date"], "1700000000 +0830");
    assert_eq!(row["committer"]["date"], "1700000100 -0400");
    assert!(
        rows.iter()
            .any(|row| row["commit"] == detached && row["raw_commit_base64"].is_string())
    );
    let args = [
        "replace",
        "--repo",
        ".",
        "--regex",
        r"(old)@example\.com",
        "--to",
        "${1}@new.test",
    ];
    let preview = ok(app(&h.repo, &[&args[..], &["--dry-run"]].concat()));
    assert!(preview.contains("matched=1 descendants=1"));
    assert!(preview.contains("removed_commit_signatures=2 removed_tag_signatures=1"));
    let dest = h.path("out/source.git");
    assert!(!dest.exists());
    ok(app(
        &h.repo,
        &[&args[..], &["--output", st(&h.path("out"))]].concat(),
    ));
    git(&dest, &["fsck", "--full"]);
    assert_eq!(git(&dest, &["rev-parse", "HEAD"]), detached);
    assert_eq!(git(&dest, &["rev-parse", "main^{tree}"]), h.tree);
    assert_eq!(
        git(&dest, &["rev-parse", "refs/remotes/origin/HEAD"]),
        tracking
    );
    assert_eq!(
        git(&dest, &["symbolic-ref", "refs/remotes/origin/HEAD"]),
        "refs/remotes/origin/extra"
    );
    assert_eq!(git(&dest, &["rev-parse", "base"]), h.base);
    assert_eq!(git(&dest, &["rev-parse", "side"]), h.side);
    assert_eq!(git(&dest, &["rev-parse", "main^2"]), h.side);
    let changed = git(&dest, &["rev-parse", "main^1"]);
    assert_ne!(changed, h.old);
    for name in ["light", "signed^{}", "nested^{}"] {
        assert_eq!(git(&dest, &["rev-parse", name]), changed);
    }
    assert!(!git(&dest, &["cat-file", "tag", "signed"]).contains("SIGNATURE"));
    assert!(!git(&dest, &["cat-file", "commit", "main"]).contains("gpgsig "));
    assert!(git(&dest, &["cat-file", "commit", "base"]).contains("gpgsig "));
    assert!(
        !exec(&dest, "git", &["cat-file", "-e", &h.old], b"")
            .status
            .success()
    );
    let after = ok(app(&dest, &["seek", "--repo", "."]));
    assert!(!after.contains("old@example.com"));
    assert!(after.contains("old@new.test\t1\t1"));
    assert_eq!(git(&h.repo, &["rev-parse", "main"]), h.head);
    assert!(
        !app(
            &h.repo,
            &[&args[..], &["--output", st(&h.path("out"))]].concat()
        )
        .status
        .success()
    );
}

#[test]
fn rules_and_field_anonymization() {
    let h = History::new();
    let rules = h.path("rules.toml");
    fs::write(&rules,"[[rule]]\nmatch = 'old@example.com'\nto = 'stage@test.net'\n[[rule]]\nregex = '(stage)@test\\.net'\nto = '${1}@final.net'\nfield = ['message']\n").unwrap();
    ok(app(
        &h.repo,
        &[
            "replace",
            "--repo",
            ".",
            "--rules",
            st(&rules),
            "--output",
            st(&h.path("out")),
        ],
    ));
    let dest = h.path("out/source.git");
    let raw = git(&dest, &["cat-file", "commit", "light"]);
    assert!(raw.contains("Alice <stage@test.net>"));
    assert_eq!(raw.matches("stage@final.net").count(), 3);
    ok(app(
        &h.repo,
        &[
            "remove",
            "--repo",
            ".",
            "--match",
            "old@example.com",
            "--field",
            "author-email",
            "--field",
            "message",
            "--output",
            st(&h.path("anon")),
        ],
    ));
    let raw = git(&h.path("anon/source.git"), &["cat-file", "commit", "light"]);
    assert!(raw.contains("author Alice <redacted@example.invalid> 1700000000 +0830"));
    assert!(raw.contains("committer Builder <old@example.com>"));
    assert_eq!(raw.matches("old@example.com").count(), 1);
    let noop = ok(app(
        &h.repo,
        &[
            "remove",
            "--repo",
            ".",
            "--match",
            "absent",
            "--output",
            st(&h.path("noop")),
        ],
    ));
    assert!(noop.contains("matched=0 descendants=0 changed_refs=0"));
    assert_eq!(
        git(&h.path("noop/source.git"), &["show-ref"]),
        git(&h.repo, &["show-ref"])
    );
    assert!(
        !app(
            &h.repo,
            &[
                "remove",
                "--repo",
                ".",
                "--match",
                "x",
                "--to",
                "y",
                "--dry-run"
            ]
        )
        .status
        .success()
    );
}

#[test]
fn atomic_push_and_lease() {
    let h = History::new();
    let remote = h.remote();
    let args = [
        "remove",
        "--repo",
        ".",
        "--match",
        "old@example.com",
        "--push",
        "--output",
    ];
    let changed = commit(
        &remote,
        &h.tree,
        &[&h.head],
        "remote@example.net",
        b"concurrent update\n",
        false,
    );
    git(&remote, &["update-ref", "refs/heads/main", &changed]);
    let fail = app(&h.repo, &[&args[..], &[st(&h.path("fail"))]].concat());
    assert!(!fail.status.success());
    assert!(h.path("fail/source.git/HEAD").is_file());
    assert_eq!(git(&remote, &["rev-parse", "main"]), changed);
    assert_eq!(git(&remote, &["rev-parse", "light"]), h.old);
    let restricted = ok(app(
        &h.repo,
        &[&args[..], &[st(&h.path("one")), "--ref", "refs/tags/light"]].concat(),
    ));
    assert!(restricted.contains("pushed 1 refs"));
    assert_eq!(git(&remote, &["rev-parse", "main"]), changed);
    assert_ne!(git(&remote, &["rev-parse", "light"]), h.old);
    git(&remote, &["update-ref", "refs/heads/main", &h.head]);
    git(&remote, &["update-ref", "refs/tags/light", &h.old]);
    ok(app(&h.repo, &[&args[..], &[st(&h.path("all"))]].concat()));
    assert_eq!(
        git(&remote, &["show-ref"]),
        git(&h.path("all/source.git"), &["show-ref"])
    );
}

#[test]
fn remote_url_empty_and_shallow() {
    let h = History::new();
    let remote = h.remote();
    git(&remote, &["config", "uploadpack.allowFilter", "true"]);
    let url = reqwest::Url::from_file_path(&remote).unwrap();
    assert!(ok(app(&h.repo, &["seek", "--repo", url.as_str()])).contains("old@example.com\t1\t1"));
    let shallow = h.path("shallow");
    git(&h.repo, &["clone", "--depth=1", url.as_str(), st(&shallow)]);
    let scan = app(&shallow, &["seek", "--repo", "."]);
    assert!(String::from_utf8_lossy(&scan.stderr).contains("incomplete history"));
    assert!(!ok(scan).contains("old@example.com"));
    assert!(
        !app(
            &shallow,
            &["remove", "--repo", ".", "--match", "test", "--dry-run"]
        )
        .status
        .success()
    );
    let shallow_url = reqwest::Url::from_file_path(&shallow).unwrap();
    let remote_scan = app(&h.repo, &["seek", "--repo", shallow_url.as_str()]);
    assert!(
        String::from_utf8_lossy(&remote_scan.stderr).contains("incomplete history"),
        "{}",
        String::from_utf8_lossy(&remote_scan.stderr)
    );
    assert!(!ok(remote_scan).contains("old@example.com"));
    let empty = h.path("empty.git");
    git(
        &h.repo,
        &["init", "--bare", "--initial-branch=trunk", st(&empty)],
    );
    ok(app(
        &empty,
        &[
            "remove",
            "--repo",
            ".",
            "--match",
            "test",
            "--output",
            st(&h.path("empty-out")),
        ],
    ));
    assert_eq!(
        git(&h.path("empty-out/empty.git"), &["symbolic-ref", "HEAD"]),
        "refs/heads/trunk"
    );
}

#[test]
fn ssh_signed_merge_and_embedded_tag() {
    // Git supports SSH signatures when the optional OpenSSH tools are present.
    let temp = TempDir::new().unwrap();
    let key = temp.path().join("signer");
    let keygen = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f", st(&key)])
        .output();
    if keygen
        .as_ref()
        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    {
        return;
    }
    ok(keygen.unwrap());
    let repo = temp.path().join("signed");
    git(
        temp.path(),
        &["init", "--initial-branch=main", "--template=", st(&repo)],
    );
    let allowed = temp.path().join("allowed-signers");
    fs::write(
        &allowed,
        format!(
            "tester {}",
            fs::read_to_string(key.with_extension("pub")).unwrap()
        ),
    )
    .unwrap();
    git(&repo, &["config", "gpg.format", "ssh"]);
    git(&repo, &["config", "user.signingkey", st(&key)]);
    git(
        &repo,
        &["config", "gpg.ssh.allowedSignersFile", st(&allowed)],
    );
    git(&repo, &["commit", "--allow-empty", "-S", "-m", "base"]);
    git(&repo, &["tag", "-s", "stable", "-m", "stable"]);
    git(&repo, &["switch", "-c", "topic"]);
    git(
        &repo,
        &["commit", "--allow-empty", "-S", "-m", "change@example.com"],
    );
    git(&repo, &["tag", "-s", "release", "-m", "release notes"]);
    git(&repo, &["switch", "main"]);
    git(&repo, &["commit", "--allow-empty", "-m", "main"]);
    git(
        &repo,
        &["merge", "--no-ff", "-S", "-m", "merge topic", "release"],
    );
    git(&repo, &["verify-commit", "HEAD"]);
    git(&repo, &["verify-tag", "release"]);
    assert!(git(&repo, &["cat-file", "commit", "HEAD"]).contains("mergetag object "));
    let out = temp.path().join("out");
    let stats = ok(app(
        &repo,
        &[
            "remove",
            "--repo",
            ".",
            "--match",
            "change@example.com",
            "--field",
            "message",
            "--output",
            st(&out),
        ],
    ));
    assert!(
        stats.contains("removed_commit_signatures=2 removed_tag_signatures=2"),
        "{stats}"
    );
    let dest = out.join("signed.git");
    let verify_config = format!("gpg.ssh.allowedSignersFile={}", st(&allowed));
    git(&dest, &["-c", &verify_config, "verify-tag", "stable"]);
    git(&dest, &["-c", &verify_config, "verify-commit", "stable^{}"]);
    let new_parent = git(&dest, &["rev-parse", "main^2"]);
    let merge = git(&dest, &["cat-file", "commit", "HEAD"]);
    assert!(merge.contains(&format!("mergetag object {new_parent}")));
    assert!(!merge.contains("SSH SIGNATURE"));
    assert_eq!(git(&dest, &["rev-parse", "release^{}"]), new_parent);
    git(&dest, &["fsck", "--full"]);
}
