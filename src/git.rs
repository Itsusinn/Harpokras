use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::{
    ffi::OsStr,
    io::{BufRead, BufReader, Read, Write},
    path::Path,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};

pub fn command(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir).arg("--no-replace-objects");
    // A surrounding hook or Git command may export its own repository context.
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_NAMESPACE",
        "GIT_SHALLOW_FILE",
    ] {
        cmd.env_remove(key);
    }
    cmd
}

pub fn network(dir: &Path, github: bool) -> Command {
    let mut cmd = command(dir);
    if github
        && let Ok(token) = std::env::var("GITHUB_TOKEN")
        && !token.is_empty()
    {
        let basic = STANDARD.encode(format!("x-access-token:{token}"));
        cmd.env(
            "HARPOKRAS_HTTP_AUTH",
            format!("Authorization: Basic {basic}"),
        )
        .arg("--config-env=http.https://github.com/.extraHeader=HARPOKRAS_HTTP_AUTH");
    }
    cmd
}

pub fn run(mut cmd: Command, input: Option<&[u8]>) -> Result<Vec<u8>> {
    let op = cmd
        .get_args()
        .find(|a| !a.to_string_lossy().starts_with('-'))
        .unwrap_or(OsStr::new("command"))
        .to_string_lossy()
        .into_owned();
    cmd.stdin(if input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let mut child = cmd.spawn().with_context(|| format!("starting git {op}"))?;
    // Git can write output before consuming all its input.
    let (output, written) = std::thread::scope(|scope| {
        let writer = input.map(|bytes| {
            let mut pipe = child.stdin.take().unwrap();
            scope.spawn(move || pipe.write_all(bytes))
        });
        (child.wait_with_output(), writer.map(|t| t.join().unwrap()))
    });
    let output = output?;
    ensure!(
        output.status.success(),
        "git {op} ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    if let Some(written) = written {
        written?;
    }
    Ok(output.stdout)
}

pub fn git(dir: &Path, args: &[&str], input: Option<&[u8]>) -> Result<Vec<u8>> {
    let mut cmd = command(dir);
    cmd.args(args);
    run(cmd, input)
}

pub fn string(bytes: Vec<u8>) -> Result<String> {
    Ok(String::from_utf8(bytes)?
        .trim_end_matches(['\r', '\n'])
        .to_owned())
}

pub struct Objects {
    child: Child,
    input: ChildStdin,
    out: BufReader<ChildStdout>,
}

impl Objects {
    pub fn new(dir: &Path) -> Result<Self> {
        let mut child = command(dir)
            .args(["cat-file", "--batch-command"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        Ok(Self {
            input: child.stdin.take().unwrap(),
            out: BufReader::new(child.stdout.take().unwrap()),
            child,
        })
    }

    fn request(&mut self, op: &str, oid: &str) -> Result<(String, usize)> {
        writeln!(self.input, "{op} {oid}")?;
        self.input.flush()?;
        let mut line = String::new();
        self.out.read_line(&mut line)?;
        let mut words = line.split_whitespace();
        let (Some(id), Some(kind), Some(len)) = (words.next(), words.next(), words.next()) else {
            bail!("git cat-file could not read {oid}: {line}");
        };
        ensure!(id == oid, "git cat-file returned unexpected object {id}");
        Ok((kind.to_owned(), len.parse()?))
    }

    pub fn kind(&mut self, oid: &str) -> Result<String> {
        Ok(self.request("info", oid)?.0)
    }
    pub fn read(&mut self, oid: &str) -> Result<Vec<u8>> {
        let (_, size) = self.request("contents", oid)?;
        let mut data = vec![0; size];
        self.out.read_exact(&mut data)?;
        let mut lf = [0];
        self.out.read_exact(&mut lf)?;
        ensure!(lf[0] == b'\n', "invalid cat-file response");
        Ok(data)
    }
}

impl Drop for Objects {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
