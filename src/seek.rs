use crate::{
    git::Objects,
    object::{Identity, Object},
    source::Snapshot,
};
use anyhow::Result;
use base64::{Engine, engine::general_purpose::STANDARD};
use regex::bytes::Regex;
use serde::Serialize;
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    io::Write,
    path::Path,
    sync::LazyLock,
};

static EMAIL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"(?i-u)[a-z0-9_!#$%&'*+/=?^`{|}~-]+(?:\.[a-z0-9_!#$%&'*+/=?^`{|}~-]+)*@(?:[a-z0-9](?:[a-z0-9-]*[a-z0-9])?\.)+[a-z0-9](?:[a-z0-9-]*[a-z0-9])?"
).unwrap()
});

#[derive(Serialize)]
struct Contact<'a> {
    name: Cow<'a, str>,
    email: Cow<'a, str>,
    date: Cow<'a, str>,
}

impl<'a> From<&Identity<'a>> for Contact<'a> {
    fn from(id: &Identity<'a>) -> Self {
        Self {
            name: String::from_utf8_lossy(id.name),
            email: String::from_utf8_lossy(id.email),
            date: String::from_utf8_lossy(id.date.strip_prefix(b" ").unwrap_or(id.date)),
        }
    }
}

#[derive(Serialize)]
struct Occurrence<'a> {
    email: Cow<'a, str>,
    field: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    line: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    column: Option<usize>,
}

#[derive(Serialize)]
struct Record<'a> {
    repository: &'a str,
    commit: &'a str,
    author: Contact<'a>,
    committer: Contact<'a>,
    message: Cow<'a, str>,
    emails: Vec<Occurrence<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    raw_commit_base64: Option<String>,
}

pub type Totals = BTreeMap<String, (usize, usize)>;
pub type IdentityPairs = BTreeSet<(String, String)>;

static SIGNER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i-u)^(?:[a-z][a-z0-9-]*-by|cc|from):[ \t]*([^<>\r\n]+?)[ \t]*<([^<>\s@]+@[^<>\s@]+)>[ \t]*\r?$").unwrap()
});

fn add_identity(pairs: &mut IdentityPairs, name: &[u8], email: &[u8]) {
    if !name.is_empty() && !email.is_empty() {
        pairs.insert((
            String::from_utf8_lossy(name).into_owned(),
            String::from_utf8_lossy(email).into_owned(),
        ));
    }
}

pub type IdentityRepositories = BTreeMap<(String, String), BTreeSet<String>>;

pub fn write_csv(path: &Path, pairs: &IdentityRepositories, with_repos: bool) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    {
        let mut csv = csv::WriterBuilder::new()
            .terminator(csv::Terminator::CRLF)
            .from_writer(&mut temp);
        if with_repos {
            csv.write_record(["name", "email", "repos"])?;
        } else {
            csv.write_record(["name", "email"])?;
        }
        for ((name, email), repos) in pairs {
            if with_repos {
                csv.write_record([name, email, &serde_json::to_string(repos)?])?;
            } else {
                csv.write_record([name, email])?;
            }
        }
        csv.flush()?;
    }
    temp.persist_noclobber(path)?;
    Ok(())
}

fn fields<'a>(
    commit: &Object<'a>,
    mut identities: Option<&mut IdentityPairs>,
) -> Result<(Identity<'a>, Identity<'a>, Vec<Occurrence<'a>>)> {
    let author = Identity::parse(commit.header(b"author ")?)?;
    let committer = Identity::parse(commit.header(b"committer ")?)?;
    let mut emails = Vec::new();
    for (field, id) in [("author.email", &author), ("committer.email", &committer)] {
        if let Some(pairs) = identities.as_deref_mut() {
            add_identity(pairs, id.name, id.email);
        }
        if !id.email.is_empty() {
            emails.push(Occurrence {
                email: String::from_utf8_lossy(id.email),
                field,
                line: None,
                column: None,
            });
        }
    }
    for (line_idx, line) in commit.message.split(|&b| b == b'\n').enumerate() {
        if let Some(pairs) = identities.as_deref_mut()
            && let Some(captures) = SIGNER.captures(line)
        {
            add_identity(pairs, captures[1].trim_ascii(), &captures[2]);
        }
        for m in EMAIL.find_iter(line) {
            emails.push(Occurrence {
                email: String::from_utf8_lossy(m.as_bytes()),
                field: "message",
                line: Some(line_idx + 1),
                column: Some(m.start() + 1),
            });
        }
    }
    Ok((author, committer, emails))
}

fn unique_emails<'a>(emails: &'a [Occurrence<'_>]) -> BTreeSet<&'a str> {
    emails.iter().map(|e| e.email.as_ref()).collect()
}

pub fn commit_facts(
    commit: &Object<'_>,
    collect_pairs: bool,
) -> Result<(Vec<String>, IdentityPairs)> {
    let mut pairs = IdentityPairs::new();
    let (_, _, emails) = fields(commit, collect_pairs.then_some(&mut pairs))?;
    Ok((
        unique_emails(&emails)
            .into_iter()
            .map(str::to_owned)
            .collect(),
        pairs,
    ))
}

pub fn scan(
    dir: &Path,
    snapshot: &Snapshot,
    repo: &str,
    mut jsonl: Option<&mut dyn Write>,
    mut identities: Option<&mut IdentityPairs>,
) -> Result<BTreeMap<String, usize>> {
    let mut counts = BTreeMap::new();
    let mut objects = Objects::new(dir)?;
    for oid in snapshot.commits(dir)? {
        let raw = objects.read(&oid)?;
        let commit = Object::parse(&raw)?;
        let (author, committer, emails) = fields(&commit, identities.as_deref_mut())?;
        let unique = unique_emails(&emails);
        for email in unique {
            *counts.entry(email.to_owned()).or_default() += 1;
        }
        if let Some(out) = jsonl.as_deref_mut() {
            let record = Record {
                repository: repo,
                commit: &oid,
                author: (&author).into(),
                committer: (&committer).into(),
                message: String::from_utf8_lossy(commit.message),
                emails,
                raw_commit_base64: std::str::from_utf8(&raw)
                    .is_err()
                    .then(|| STANDARD.encode(&raw)),
            };
            serde_json::to_writer(&mut *out, &record)?;
            out.write_all(b"\n")?;
        }
    }
    Ok(counts)
}
