use clap::{ArgGroup, Args, Parser, Subcommand, ValueEnum};
use serde::Deserialize;
use std::path::PathBuf;

#[derive(Parser)]
#[command(version, about)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Mode,
}

#[derive(Subcommand)]
pub enum Mode {
    /// Collect original identities and emails in commit messages.
    Seek {
        #[command(flatten)]
        source: Source,
        /// Write one record per repository and commit.
        #[arg(long)]
        jsonl: Option<PathBuf>,
        /// Export unique name,email pairs across scanned repositories.
        #[arg(long)]
        csv: Option<PathBuf>,
        /// Include merged PR targets and unmerged PR sources for --github-user (requires GITHUB_TOKEN).
        #[arg(long, conflicts_with_all = ["repo", "github_org"])]
        include_pr_repos: bool,
        /// Include accessible downstream forks recursively.
        #[arg(long, conflicts_with = "repo")]
        include_forks: bool,
        /// Add a repos column containing a JSON list of repositories for each identity.
        #[arg(long, requires = "csv")]
        csv_repos: bool,
    },
    /// Replace matching identity fields and message text.
    Replace(Rewrite),
    /// Anonymize matching identity fields and erase matching message text.
    Remove(Rewrite),
}

#[derive(Args)]
#[command(group(ArgGroup::new("source").required(true).args(["repo","github_user","github_org"])))]
pub struct Source {
    /// Local repository path or Git URL.
    #[arg(long)]
    pub repo: Option<String>,
    /// Repositories owned by this GitHub user.
    #[arg(long)]
    pub github_user: Option<String>,
    /// Repositories owned by this GitHub organization.
    #[arg(long)]
    pub github_org: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Field {
    AuthorName,
    AuthorEmail,
    CommitterName,
    CommitterEmail,
    Message,
}

#[derive(Args)]
#[command(group(ArgGroup::new("pattern").required(true).args(["literal","regex","rules"])))]
pub struct Rewrite {
    #[command(flatten)]
    pub source: Source,
    /// Match this literal value.
    #[arg(long = "match", value_name = "TEXT")]
    pub literal: Option<String>,
    /// Match a regular expression (anchored in identity fields).
    #[arg(long)]
    pub regex: Option<String>,
    /// Replacement for replace; regex captures use $1 or ${name}.
    #[arg(long, conflicts_with = "rules")]
    pub to: Option<String>,
    /// Limit a command-line rule to one or more fields.
    #[arg(long, value_enum, conflicts_with = "rules")]
    pub field: Vec<Field>,
    /// Read ordered [[rule]] entries from a TOML file.
    #[arg(long)]
    pub rules: Option<PathBuf>,
    /// Parent directory for the resulting bare repositories.
    #[arg(long, required_unless_present = "dry_run")]
    pub output: Option<PathBuf>,
    /// Preview affected commits, refs and signatures.
    #[arg(long, conflicts_with = "push")]
    pub dry_run: bool,
    /// Atomically push changed branches and tags with explicit leases.
    #[arg(long)]
    pub push: bool,
    /// Select a fully qualified branch or tag to push (repeatable).
    #[arg(long = "ref", requires = "push")]
    pub refs: Vec<String>,
}
