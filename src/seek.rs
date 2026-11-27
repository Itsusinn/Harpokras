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

pub fn scan(
    dir: &Path,
    snapshot: &Snapshot,
    repo: &str,
    mut jsonl: Option<&mut dyn Write>,
) -> Result<BTreeMap<String, usize>> {
    let mut counts = BTreeMap::new();
    let mut objects = Objects::new(dir)?;
    for oid in snapshot.commits(dir)? {
        let raw = objects.read(&oid)?;
        let commit = Object::parse(&raw)?;
        let author = Identity::parse(commit.header(b"author ")?)?;
        let committer = Identity::parse(commit.header(b"committer ")?)?;
        let mut emails = Vec::new();
        for (field, id) in [("author.email", &author), ("committer.email", &committer)] {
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
            for m in EMAIL.find_iter(line) {
                emails.push(Occurrence {
                    email: String::from_utf8_lossy(m.as_bytes()),
                    field: "message",
                    line: Some(line_idx + 1),
                    column: Some(m.start() + 1),
                });
            }
        }
        let unique: BTreeSet<_> = emails.iter().map(|m| m.email.as_ref()).collect();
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
