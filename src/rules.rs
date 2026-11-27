use crate::cli::{Field, Rewrite};
use anyhow::{Context, Result, bail, ensure};
use regex::bytes::Regex;
use serde::Deserialize;
use std::borrow::Cow;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileRules {
    rule: Vec<Spec>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Spec {
    #[serde(rename = "match")]
    literal: Option<String>,
    regex: Option<String>,
    to: Option<String>,
    #[serde(default)]
    field: Vec<Field>,
}

pub struct Rule {
    full: Regex,
    text: Regex,
    fields: Vec<Field>,
    to: Option<Vec<u8>>,
    expand: bool,
}

impl Rule {
    fn compile(spec: Spec, remove: bool) -> Result<Self> {
        ensure!(
            remove == spec.to.is_none(),
            "replace requires 'to' and remove forbids it"
        );
        let (pattern, expand) = match (spec.literal, spec.regex) {
            (Some(value), None) if !value.is_empty() => (regex::escape(&value), false),
            (None, Some(pattern)) if !pattern.is_empty() => (pattern, true),
            _ => bail!("supply exactly one nonempty match or regex"),
        };
        Ok(Self {
            full: Regex::new(&format!(r"\A(?:{pattern})\z"))?,
            text: Regex::new(&pattern)?,
            fields: spec.field,
            to: spec.to.map(String::into_bytes),
            expand,
        })
    }

    pub fn load(args: &Rewrite, remove: bool) -> Result<Vec<Self>> {
        let specs = if let Some(path) = &args.rules {
            let data = std::fs::read_to_string(path).with_context(|| path.display().to_string())?;
            toml::from_str::<FileRules>(&data)?.rule
        } else {
            vec![Spec {
                literal: args.literal.clone(),
                regex: args.regex.clone(),
                to: args.to.clone(),
                field: args.field.clone(),
            }]
        };
        ensure!(!specs.is_empty(), "the rules file is empty");
        specs
            .into_iter()
            .enumerate()
            .map(|(i, s)| Self::compile(s, remove).with_context(|| format!("rule {}", i + 1)))
            .collect()
    }

    pub fn apply<'a>(rules: &[Self], field: Field, raw: &'a [u8]) -> Result<(Cow<'a, [u8]>, bool)> {
        let mut value = Cow::Borrowed(raw);
        let mut matched = false;
        for rule in rules {
            if !rule.fields.is_empty() && !rule.fields.contains(&field) {
                continue;
            }
            let re = if field == Field::Message {
                &rule.text
            } else {
                &rule.full
            };
            let replacement = rule.to.as_deref().unwrap_or(match field {
                Field::Message => b"",
                Field::AuthorEmail | Field::CommitterEmail => b"redacted@example.invalid",
                _ => b"Redacted",
            });
            let next = if rule.expand && rule.to.is_some() {
                re.replace_all(&value, replacement)
            } else {
                re.replace_all(&value, regex::bytes::NoExpand(replacement))
            };
            if let Cow::Owned(next) = next {
                matched = true;
                if field != Field::Message {
                    ensure!(
                        !next.iter().any(|b| b"\r\n\0<>".contains(b)),
                        "replacement contains an invalid identity character"
                    );
                }
                value = Cow::Owned(next);
            }
        }
        Ok((value, matched))
    }
}
