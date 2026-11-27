mod bulk;
mod cli;
mod git;
mod object;
mod rewrite;
mod rules;
mod seek;
mod source;

use anyhow::{Context, Result, bail, ensure};
use clap::Parser;
use cli::{Cli, Mode, Rewrite};
use rules::Rule;
use source::{Snapshot, Target};
use std::{
    fs,
    io::{BufWriter, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};
use tempfile::TempDir;

fn batch(
    targets: Vec<Target>,
    mut visit: impl FnMut(&Target) -> Result<()>,
) -> Result<Vec<String>> {
    let mut failed = Vec::new();
    for target in targets {
        if let Err(err) = visit(&target) {
            eprintln!("{}: {err:#}", target.label);
            failed.push(target.label);
        }
    }
    Ok(failed)
}

fn warn_shallow(dir: &Path, snapshot: &Snapshot) -> Result<bool> {
    Ok(snapshot.shallow
        || git::string(git::git(
            dir,
            &["rev-parse", "--is-shallow-repository"],
            None,
        )?)? == "true")
}

fn seek_targets(
    targets: Vec<Target>,
    jsonl: Option<PathBuf>,
    csv: Option<PathBuf>,
    csv_repos: bool,
    include_forks: bool,
) -> Result<Vec<String>> {
    if let Some(path) = &csv {
        ensure!(
            !path.try_exists()?,
            "CSV already exists: {}",
            path.display()
        );
        ensure!(
            jsonl.as_ref() != Some(path),
            "CSV and JSONL require different output paths"
        );
    }
    let mut identities = seek::IdentityRepositories::new();
    let mut output = jsonl
        .map(|p| {
            fs::File::create_new(&p)
                .map(BufWriter::new)
                .with_context(|| format!("creating JSONL {}", p.display()))
        })
        .transpose()?;
    let mut totals = seek::Totals::new();
    let mut record = |labels: &[String],
                      counts: std::collections::BTreeMap<String, usize>,
                      pairs: seek::IdentityPairs| {
        for pair in pairs {
            let repos = identities.entry(pair).or_default();
            if csv_repos {
                repos.extend(labels.iter().cloned());
            }
        }
        for (email, count) in counts {
            let (repos, commits) = totals.entry(email).or_default();
            *repos += labels.len();
            *commits += count * labels.len();
        }
    };
    let failed = if include_forks && output.is_none() {
        bulk::scan(&targets, csv.is_some(), &mut record)?
    } else {
        batch(targets, |target| {
            let snapshot = Snapshot::read(target)?;
            let temp;
            let dir = if let Some(local) = &target.local {
                local.as_path()
            } else {
                temp = TempDir::new()?;
                snapshot.prepare(temp.path(), target)?;
                temp.path()
            };
            if warn_shallow(dir, &snapshot)? {
                eprintln!(
                    "{}: shallow repository; scanning incomplete history",
                    target.label
                );
            }
            let start = output.as_mut().map(Seek::stream_position).transpose()?;
            let mut repo_pairs = seek::IdentityPairs::new();
            let result = seek::scan(
                dir,
                &snapshot,
                &target.label,
                output.as_mut().map(|w| w as &mut dyn Write),
                csv.as_ref().map(|_| &mut repo_pairs),
            );
            if result.is_err()
                && let (Some(out), Some(start)) = (&mut output, start)
            {
                out.seek(SeekFrom::Start(start))?;
                out.get_mut().set_len(start)?;
            }
            record(std::slice::from_ref(&target.label), result?, repo_pairs);
            eprintln!("{}: scanned", target.label);
            Ok(())
        })?
    };
    if let Some(out) = output.as_mut() {
        out.flush()?;
    }
    if let Some(path) = csv {
        seek::write_csv(&path, &identities, csv_repos)
            .with_context(|| format!("writing CSV {}", path.display()))?;
    }
    let stdout = std::io::stdout();
    let mut out = BufWriter::new(stdout.lock());
    writeln!(out, "EMAIL\tREPOSITORIES\tCOMMITS")?;
    for (email, (repos, commits)) in totals {
        writeln!(out, "{email}\t{repos}\t{commits}")?;
    }
    out.flush()?;
    Ok(failed)
}

fn rewrite_one(target: &Target, args: &Rewrite, rules: &[Rule]) -> Result<()> {
    let snapshot = Snapshot::read(target)?;
    ensure!(
        !snapshot.shallow,
        "shallow repository has incomplete history; fetch complete history before rewriting"
    );
    let destination = args
        .output
        .as_ref()
        .map(|root| root.join(format!("{}.git", target.name)));
    let temp;
    let dir = if args.dry_run
        && let Some(local) = &target.local
    {
        local.clone()
    } else {
        temp = if args.dry_run {
            TempDir::new()?
        } else {
            let root = args.output.as_deref().context("missing output directory")?;
            fs::create_dir_all(root)?;
            let dest = destination.as_deref().context("missing destination")?;
            ensure!(
                !dest.try_exists()?,
                "destination already exists: {}",
                dest.display()
            );
            TempDir::new_in(root)?
        };
        let dir = temp.path().join("repo.git");
        fs::create_dir(&dir)?;
        snapshot.prepare(&dir, target)?;
        ensure!(
            !warn_shallow(&dir, &snapshot)?,
            "shallow repository has incomplete history; fetch complete history before rewriting"
        );
        dir
    };
    let report = rewrite::rewrite(&dir, &snapshot, rules, args.dry_run)?;
    println!(
        "{}: matched={} descendants={} changed_refs={} head_changed={} removed_commit_signatures={} removed_tag_signatures={}",
        target.label,
        report.matched,
        report.descendants,
        report.changed.len(),
        report.head_changed,
        report.commit_signatures,
        report.tag_signatures
    );
    for (name, (old, new)) in &report.changed {
        println!("  {name} {old} -> {new}");
    }
    if !args.dry_run {
        rewrite::verify(&dir)?;
        let dest = destination.unwrap();
        fs::rename(&dir, &dest).with_context(|| format!("publishing {}", dest.display()))?;
        println!("  output {}", dest.display());
        if args.push {
            println!(
                "  pushed {} refs",
                rewrite::push(&dest, target, &report, &args.refs, &snapshot)?
            );
        }
    }
    Ok(())
}

fn rewrite_mode(args: &Rewrite, remove: bool) -> Result<Vec<String>> {
    let rules = Rule::load(args, remove)?;
    for name in &args.refs {
        ensure!(
            name.starts_with("refs/heads/") || name.starts_with("refs/tags/"),
            "--ref expects refs/heads/... or refs/tags/..."
        );
    }
    batch(source::targets(&args.source, false, false)?, |target| {
        rewrite_one(target, args, &rules)
    })
}

fn main() -> Result<()> {
    let failed = match Cli::parse().command {
        Mode::Seek {
            source,
            jsonl,
            csv,
            include_pr_repos,
            include_forks,
            csv_repos,
        } => seek_targets(
            source::targets(&source, include_pr_repos, include_forks)?,
            jsonl,
            csv,
            csv_repos,
            include_forks,
        )?,
        Mode::Replace(args) => rewrite_mode(&args, false)?,
        Mode::Remove(args) => rewrite_mode(&args, true)?,
    };
    if !failed.is_empty() {
        bail!(
            "{} repositories failed: {}",
            failed.len(),
            failed.join(", ")
        );
    }
    Ok(())
}
