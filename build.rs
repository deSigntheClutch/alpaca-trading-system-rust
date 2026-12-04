//! Stamps every backtest result with the commit it ran from (`RunConfig.git_sha`), so
//! two results can be attributed to whatever changed between them. Falls back to
//! "unknown" outside a git checkout (a tarball, a container without git).

use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn main() {
    let sha = git(&["rev-parse", "--short=12", "HEAD"]).unwrap_or_else(|| "unknown".into());
    println!("cargo:rustc-env=GIT_SHA={sha}");
    // Re-run when HEAD moves. On a branch the HEAD file only names the branch; a commit
    // rewrites the branch's own ref (or `packed-refs`) and appends to the reflog, and
    // leaves HEAD untouched. Watching HEAD alone therefore stamped every later commit's
    // runs with the sha of the last checkout. `--git-path` resolves each of these inside
    // a worktree, where `.git` is a file pointing elsewhere. A path that does not exist
    // is skipped: cargo treats a missing watched file as "always changed".
    let mut watch = vec![
        "HEAD".to_string(),
        "logs/HEAD".to_string(),
        "packed-refs".to_string(),
    ];
    if let Some(branch_ref) = git(&["symbolic-ref", "-q", "HEAD"]) {
        watch.push(branch_ref);
    }
    for name in watch {
        if let Some(path) = git(&["rev-parse", "--git-path", &name]) {
            if std::path::Path::new(&path).exists() {
                println!("cargo:rerun-if-changed={path}");
            }
        }
    }
}
