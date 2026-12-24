//! Background work: the UI runs this very binary as a child process (`aws-setup ...`,
//! `skill ...`, `keygen`, `doctor`), so credentials travel in the child's environment, never in
//! argv, and the output can be shown line by line.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

const MAX_LINES: usize = 2000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobState {
    Running,
    Succeeded,
    Failed,
}

#[derive(Debug)]
pub struct Job {
    pub id: u64,
    pub title: String,
    pub lines: Vec<String>,
    pub state: JobState,
    /// Link target (relative to the UI root) of the "continue" button
    pub next: String,
}

/// What to do after a stage succeeded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Post {
    LoginDone,
    RemoveFiles(Vec<PathBuf>),
}

#[derive(Debug, Clone)]
pub struct Stage {
    pub title: String,
    /// Arguments of this binary; user values use the `--flag=value` form
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    /// Stop the job when this stage fails
    pub stop_on_fail: bool,
    pub post: Option<Post>,
}

impl Stage {
    pub fn new(title: &str, args: Vec<String>) -> Self {
        Stage {
            title: title.into(),
            args,
            env: vec![],
            stop_on_fail: true,
            post: None,
        }
    }
}

pub type SharedJob = Arc<Mutex<Job>>;

pub fn new_job(id: u64, title: &str, next: &str) -> SharedJob {
    Arc::new(Mutex::new(Job {
        id,
        title: title.into(),
        lines: Vec::new(),
        state: JobState::Running,
        next: next.into(),
    }))
}

/// Removes terminal color codes (`ESC [ ... letter`).
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\u{1b}' && it.peek() == Some(&'[') {
            for n in it.by_ref() {
                if n.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Replaces every known secret value in a line (and drops color codes).
pub fn scrub(line: &str, secrets: &[String]) -> String {
    let mut out = strip_ansi(line);
    for s in secrets.iter().filter(|s| s.len() >= 4) {
        out = out.replace(s.as_str(), "***");
    }
    out
}

fn push(job: &SharedJob, line: String) {
    let mut j = job.lock().unwrap();
    if j.lines.len() == MAX_LINES {
        j.lines.push("... (output truncated)".into());
    }
    if j.lines.len() <= MAX_LINES {
        j.lines.push(line);
    }
}

pub fn apply_post(post: &Post, conf: &Path) -> std::io::Result<()> {
    match post {
        Post::LoginDone => super::store::Progress::update(conf, |p| p.login_done = true)
            .map_err(|e| std::io::Error::other(e.to_string())),
        Post::RemoveFiles(files) => {
            for f in files {
                match std::fs::remove_file(f) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        }
    }
}

/// Runs the stages one after another and finishes the job.
pub async fn run_stages(
    job: SharedJob,
    exe: PathBuf,
    conf: PathBuf,
    stages: Vec<Stage>,
    secrets: Vec<String>,
) {
    let mut failed = false;
    for st in stages {
        push(&job, format!("== {}", st.title));
        match run_stage(&job, &exe, &st, &secrets).await {
            Ok(true) => {
                if let Some(p) = &st.post
                    && let Err(e) = apply_post(p, &conf)
                {
                    push(&job, format!("error after the step: {e}"));
                    failed = true;
                    break;
                }
            }
            Ok(false) => {
                failed = true;
                if st.stop_on_fail {
                    break;
                }
            }
            Err(e) => {
                push(&job, format!("could not start: {e}"));
                failed = true;
                if st.stop_on_fail {
                    break;
                }
            }
        }
    }
    let mut j = job.lock().unwrap();
    j.state = if failed {
        JobState::Failed
    } else {
        JobState::Succeeded
    };
}

async fn run_stage(
    job: &SharedJob,
    exe: &Path,
    st: &Stage,
    secrets: &[String],
) -> std::io::Result<bool> {
    let mut cmd = Command::new(exe);
    cmd.args(&st.args)
        .env_clear()
        .envs(st.env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd.spawn()?;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    if let Some(o) = child.stdout.take() {
        forward(o, tx.clone());
    }
    if let Some(e) = child.stderr.take() {
        forward(e, tx.clone());
    }
    drop(tx);
    while let Some(l) = rx.recv().await {
        push(job, scrub(&l, secrets));
    }
    let status = child.wait().await?;
    if !status.success() {
        push(job, format!("exit status: {status}"));
    }
    Ok(status.success())
}

fn forward<R: tokio::io::AsyncRead + Unpin + Send + 'static>(
    r: R,
    tx: tokio::sync::mpsc::UnboundedSender<String>,
) {
    tokio::spawn(async move {
        let mut lines = BufReader::new(r).lines();
        while let Ok(Some(l)) = lines.next_line().await {
            if tx.send(l).is_err() {
                break;
            }
        }
    });
}
