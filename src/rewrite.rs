use crate::{
    cli::Field,
    git::{self, Objects, git, string},
    object::{Identity, Object},
    rules::Rule,
    source::{Snapshot, Target},
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
};

#[derive(Default)]
pub struct Report {
    pub matched: usize,
    pub descendants: usize,
    pub commit_signatures: usize,
    pub tag_signatures: usize,
    pub changed: BTreeMap<String, (String, String)>,
    pub head_changed: bool,
}

fn hash_object(path: &Path, kind: &str, bytes: &[u8], dry_run: bool) -> Result<String> {
    let mut cmd = git::command(path);
    cmd.arg("hash-object");
    if !dry_run {
        cmd.arg("-w");
    }
    cmd.args(["-t", kind, "--stdin"]);
    string(git::run(cmd, Some(bytes))?)
}

fn signed_message(message: &[u8]) -> (&[u8], usize) {
    let mut remaining = message;
    let mut count = 0;
    loop {
        let trimmed = remaining.trim_ascii_end();
        let end = trimmed.rsplit(|&b| b == b'\n').next().unwrap_or_default();
        let begin: &[u8] = match end {
            b"-----END PGP SIGNATURE-----" => b"-----BEGIN PGP SIGNATURE-----",
            b"-----END PGP MESSAGE-----" => b"-----BEGIN PGP MESSAGE-----",
            b"-----END SSH SIGNATURE-----" => b"-----BEGIN SSH SIGNATURE-----",
            b"-----END SIGNED MESSAGE-----" => b"-----BEGIN SIGNED MESSAGE-----",
            _ => break,
        };
        let mut offset = trimmed.len();
        let start = trimmed.rsplit(|&b| b == b'\n').find_map(|line| {
            offset -= line.len();
            let start = offset;
            offset = offset.saturating_sub(1);
            (line.strip_suffix(b"\r").unwrap_or(line) == begin).then_some(start)
        });
        let Some(start) = start else {
            break;
        };
        remaining = &remaining[..start];
        count += 1;
    }
    (remaining, count)
}

fn redirected_tag(tag: &Object<'_>, new_target: &str, report: &mut Report) -> Vec<u8> {
    let mut out = Vec::new();
    for h in &tag.headers {
        if h.starts_with(b"object ") {
            out.extend_from_slice(b"object ");
            out.extend_from_slice(new_target.as_bytes());
        } else {
            out.extend_from_slice(h);
        }
        out.push(b'\n');
    }
    out.push(b'\n');
    let (msg, removed) = signed_message(tag.message);
    report.tag_signatures += removed;
    out.extend_from_slice(msg);
    out
}

fn rewrite_mergetag(
    header: &[u8],
    mapping: &HashMap<String, String>,
    report: &mut Report,
) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    for (i, line) in header.split(|b| *b == b'\n').enumerate() {
        if i != 0 {
            bytes.push(b'\n');
        }
        bytes.extend_from_slice(if i == 0 {
            line
        } else {
            line.strip_prefix(b" ").context("invalid mergetag")?
        });
    }
    let tag = Object::parse(&bytes)?;
    let original = std::str::from_utf8(tag.header(b"object ")?)?;
    let Some(new) = mapping.get(original) else {
        return Ok(header.to_vec());
    };
    let new_tag = redirected_tag(&tag, new, report);
    let mut result = Vec::new();
    // Git folds every embedded tag line into the enclosing commit header.
    let content = new_tag.strip_suffix(b"\n").unwrap_or(&new_tag);
    for (i, line) in content.split(|b| *b == b'\n').enumerate() {
        if i != 0 {
            result.extend_from_slice(b"\n ");
        }
        result.extend_from_slice(line);
    }
    Ok(result)
}

fn identity(raw: &[u8], author: bool, rules: &[Rule]) -> Result<(Vec<u8>, bool)> {
    let id = Identity::parse(raw)?;
    let (name_field, email_field) = if author {
        (Field::AuthorName, Field::AuthorEmail)
    } else {
        (Field::CommitterName, Field::CommitterEmail)
    };
    let (name, n) = Rule::apply(rules, name_field, id.name)?;
    let (email, e) = Rule::apply(rules, email_field, id.email)?;
    let mut new = name.into_owned();
    new.extend_from_slice(b" <");
    new.extend_from_slice(&email);
    new.push(b'>');
    new.extend_from_slice(id.date);
    Ok((new, n || e))
}

fn rewrite_commit(
    raw: &[u8],
    mapping: &HashMap<String, String>,
    rules: &[Rule],
    report: &mut Report,
) -> Result<Option<Vec<u8>>> {
    let commit = Object::parse(raw)?;
    let (message, mut matched) = Rule::apply(rules, Field::Message, commit.message)?;
    let mut own_change = message.as_ref() != commit.message;
    let mut parent_change = false;
    let mut headers = Vec::new();
    let mut sigs = 0;
    for &h in &commit.headers {
        if h.starts_with(b"gpgsig ") || h.starts_with(b"gpgsig-sha256 ") {
            sigs += 1;
            continue;
        }
        if let Some(raw_parent) = h.strip_prefix(b"parent ") {
            if let Some(new) = mapping.get(std::str::from_utf8(raw_parent)?) {
                headers.extend_from_slice(b"parent ");
                headers.extend_from_slice(new.as_bytes());
                parent_change = true;
            } else {
                headers.extend_from_slice(h);
            }
        } else if h.starts_with(b"author ") || h.starts_with(b"committer ") {
            let author = h.starts_with(b"author ");
            let pos = if author { 7 } else { 10 };
            let (new, hit) = identity(&h[pos..], author, rules)?;
            matched |= hit;
            own_change |= new != h[pos..];
            headers.extend_from_slice(&h[..pos]);
            headers.extend_from_slice(&new);
        } else if let Some(tag) = h.strip_prefix(b"mergetag ") {
            headers.extend_from_slice(b"mergetag ");
            headers.extend_from_slice(&rewrite_mergetag(tag, mapping, report)?);
        } else {
            headers.extend_from_slice(h);
        }
        headers.push(b'\n');
    }
    report.matched += usize::from(matched);
    if !own_change && !parent_change {
        return Ok(None);
    }
    report.descendants += usize::from(parent_change && !own_change);
    report.commit_signatures += sigs;
    headers.push(b'\n');
    headers.extend_from_slice(&message);
    Ok(Some(headers))
}

/// Walk arbitrary chains of annotated tags; tags may also name trees or blobs.
fn redirect_tip(
    dir: &Path,
    objects: &mut Objects,
    oid: &str,
    mapping: &mut HashMap<String, String>,
    report: &mut Report,
    dry_run: bool,
) -> Result<String> {
    let mut cur = oid.to_owned();
    let mut tags = Vec::new();
    while !mapping.contains_key(&cur) && objects.kind(&cur)? == "tag" {
        let bytes = objects.read(&cur)?;
        let tag = Object::parse(&bytes)?;
        let target = std::str::from_utf8(tag.header(b"object ")?)?.to_owned();
        tags.push((cur, bytes));
        cur = target;
    }
    let mut new = mapping.get(&cur).cloned().unwrap_or_else(|| cur.clone());
    for (id, bytes) in tags.into_iter().rev() {
        if cur == new {
            new = id.clone();
        } else {
            new = hash_object(
                dir,
                "tag",
                &redirected_tag(&Object::parse(&bytes)?, &new, report),
                dry_run,
            )?;
            mapping.insert(id.clone(), new.clone());
        }
        cur = id;
    }
    Ok(new)
}

pub fn rewrite(dir: &Path, snapshot: &Snapshot, rules: &[Rule], dry_run: bool) -> Result<Report> {
    let mut objects = Objects::new(dir)?;
    let mut mapping = HashMap::new();
    let mut report = Report::default();
    for oid in snapshot.commits(dir)? {
        let raw = objects.read(&oid)?;
        if let Some(new) = rewrite_commit(&raw, &mapping, rules, &mut report)
            .with_context(|| format!("commit {oid}"))?
        {
            mapping.insert(oid, hash_object(dir, "commit", &new, dry_run)?);
        }
    }
    let mut refs = String::new();
    for (name, old) in &snapshot.refs {
        let new = redirect_tip(dir, &mut objects, old, &mut mapping, &mut report, dry_run)?;
        if new != *old {
            report
                .changed
                .insert(name.clone(), (old.clone(), new.clone()));
        }
        if !snapshot.symbolic.contains_key(name) {
            refs.push_str(&format!("create {name} {new}\n"));
        }
    }
    report.head_changed = snapshot
        .head
        .as_ref()
        .is_some_and(|oid| mapping.contains_key(oid));
    if dry_run {
        return Ok(report);
    }
    git(dir, &["update-ref", "--stdin"], Some(refs.as_bytes()))?;
    for (name, dest) in &snapshot.symbolic {
        git(dir, &["symbolic-ref", name, dest], None)?;
    }
    if let Some(branch) = &snapshot.head_ref {
        git(dir, &["symbolic-ref", "HEAD", branch], None)?;
    } else if let Some(old) = &snapshot.head {
        let new = mapping.get(old).unwrap_or(old);
        git(dir, &["update-ref", "--no-deref", "HEAD", new], None)?;
    }
    Ok(report)
}

pub fn verify(dir: &Path) -> Result<()> {
    // The output must not expose the original identities via unreachable objects.
    // This directory is private to this operation, with no concurrent writers.
    git(
        dir,
        &[
            "reflog",
            "expire",
            "--expire=now",
            "--expire-unreachable=now",
            "--all",
        ],
        None,
    )?;
    git(dir, &["repack", "-Ad"], None)?;
    git(dir, &["prune", "--expire=now"], None)?;
    git(dir, &["fsck", "--full", "--no-reflogs"], None)?;
    Ok(())
}

pub fn push(
    dir: &Path,
    target: &Target,
    report: &Report,
    selected: &[String],
    snapshot: &Snapshot,
) -> Result<usize> {
    for name in selected {
        ensure!(snapshot.refs.contains_key(name), "unknown push ref {name}");
    }
    let updates: Vec<_> = report
        .changed
        .iter()
        .filter(|(n, _)| n.starts_with("refs/heads/") || n.starts_with("refs/tags/"))
        .filter(|(n, _)| selected.is_empty() || selected.contains(n))
        .collect();
    if updates.is_empty() {
        return Ok(0);
    }
    let mut cmd = git::network(dir, target.github_id.is_some());
    cmd.args(["push", "--atomic", "--no-follow-tags"]);
    for (name, (old, _)) in &updates {
        cmd.arg(format!("--force-with-lease={name}:{old}"));
    }
    cmd.arg("--").arg(target.push_url()?);
    for (name, (_, new)) in &updates {
        cmd.arg(format!("{new}:{name}"));
    }
    git::run(cmd, None)?;
    Ok(updates.len())
}
