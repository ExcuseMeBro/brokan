//! Read-only, explicitly configured local Git overview. Never runs Git write commands.
use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::Serialize;

const MAX_REPOS: usize = 80;
const MAX_BRANCHES: usize = 200;
const MAX_DIFF: u64 = 512 * 1024;

#[derive(Serialize)]
pub struct Overview {
    pub root: Option<String>,
    pub repos: Vec<Repo>,
    pub warnings: Vec<String>,
}

#[derive(Serialize)]
pub struct Repo {
    pub name: String,
    pub branches: Vec<Branch>,
    pub stash_count: usize,
    pub base: Option<String>,
    pub warning: Option<String>,
    pub worktrees: Vec<String>,
    pub remotes: Vec<Remote>,
}

/// Where a remote is hosted, read from local Git config only (no network).
/// Credentials, ports and schemes are never exposed.
#[derive(Serialize, Debug, PartialEq)]
pub struct Remote {
    pub name: String,
    pub forge: String,
    pub host: Option<String>,
    pub path: Option<String>,
}

#[derive(Serialize)]
pub struct Branch {
    pub name: String,
    pub upstream: Option<String>,
    pub worktree: Option<String>,
    pub dirty: bool,
    pub unpushed: bool,
    pub unmerged: bool,
    pub upstream_unknown: bool,
    pub status_error: Option<String>,
    pub commits: Vec<String>,
    pub todos: Vec<Todo>,
}

#[derive(Serialize)]
pub struct Todo {
    pub file: String,
    pub line: usize,
    pub text: String,
}

#[derive(Serialize)]
pub struct BranchDetails {
    pub commits: Vec<String>,
    pub todos: Vec<Todo>,
}

fn git(repo: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .args(["--no-optional-locks", "-c", "core.fsmonitor=false", "-c", "diff.external=", "-C"])
        .arg(repo)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .map_err(|e| format!("Git unavailable: {e}"))?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

// Bounded output for diffs of large branches; never retain entire repository content.
fn diff(repo: &Path, base: &str, branch: &str) -> Result<Option<String>, String> {
    let mut child = Command::new("git")
        .args(["--no-optional-locks", "-c", "core.fsmonitor=false", "-c", "diff.external=", "-C"])
        .arg(repo)
        .args([
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--unified=0",
            "--no-color",
            &format!("{base}...{branch}"),
            "--",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut bytes = Vec::new();
    child.stdout.take().unwrap().take(MAX_DIFF + 1).read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_DIFF {
        let _ = child.kill();
        let _ = child.wait();
        return Ok(None);
    }
    if !child.wait().map_err(|e| e.to_string())?.success() {
        return Ok(None);
    }
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

fn added_todos(text: &str) -> Vec<Todo> {
    let mut file = String::new();
    let mut line = 0usize;
    let mut todos = Vec::new();
    for row in text.lines() {
        if let Some(path) = row.strip_prefix("+++ b/") {
            file = path.to_string();
        } else if let Some(hunk) = row.strip_prefix("@@ ") {
            if let Some(start) = hunk.split_whitespace().find(|part| part.starts_with('+')) {
                line = start.trim_start_matches('+').split(',').next().unwrap_or("0").parse().unwrap_or(0);
            }
        } else if row.starts_with('+') && !row.starts_with("+++") {
            let content = &row[1..];
            if ["TODO", "FIXME", "HACK"].iter().any(|word| content.contains(word)) && todos.len() < 12 {
                todos.push(Todo { file: file.clone(), line, text: content.chars().take(160).collect() });
            }
            line += 1;
        } else if row.starts_with(' ') {
            line += 1;
        }
    }
    todos
}

fn worktrees(repo: &Path, root: &Path) -> Vec<(Option<String>, String)> {
    let Ok(output) = git(repo, &["worktree", "list", "--porcelain"]) else { return Vec::new() };
    let mut found = Vec::new();
    for entry in output.split("\n\n") {
        let path = entry.lines().find_map(|line| line.strip_prefix("worktree "));
        let branch = entry.lines().find_map(|line| line.strip_prefix("branch refs/heads/"));
        if let Some(path) = path {
            // Do not expose or inspect worktrees outside the explicitly configured root.
            if Path::new(path).canonicalize().is_ok_and(|p| p.starts_with(root)) {
                found.push((branch.map(str::to_string), path.to_string()));
            }
        }
    }
    found
}

fn forge_of(host: &str) -> &'static str {
    let host = host.to_ascii_lowercase();
    let labels: Vec<&str> = host.split(['.', '-']).collect();
    if host == "github.com" || host.ends_with(".github.com") || host.ends_with(".ghe.com") {
        "GitHub"
    } else if labels.contains(&"gitlab") {
        "GitLab"
    } else if host == "codeberg.org" || labels.iter().any(|l| ["forgejo", "gitea", "codeberg"].contains(l)) {
        "Forgejo"
    } else {
        "Other"
    }
}

fn parse_remote(name: &str, url: &str) -> Remote {
    let url = url.trim();
    let local = |name: &str| Remote { name: name.into(), forge: "Local".into(), host: None, path: None };
    let (authority, rest) = if let Some((scheme, after)) = url.split_once("://") {
        if scheme.eq_ignore_ascii_case("file") {
            return local(name);
        }
        after.split_once('/').unwrap_or((after, ""))
    } else if let Some((before, after)) = url.split_once(':').filter(|(before, _)| !before.contains('/')) {
        // scp-like syntax: [user@]host:owner/repo
        (before, after)
    } else {
        return local(name);
    };
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let host = if host.starts_with('[') {
        host.split_once(']').map_or(host, |(h, _)| h.trim_start_matches('['))
    } else {
        host.split(':').next().unwrap_or(host)
    }
    .to_ascii_lowercase();
    if host.is_empty() {
        return local(name);
    }
    let path = rest.trim_matches('/').trim_end_matches(".git").trim_matches('/');
    Remote {
        name: name.into(),
        forge: forge_of(&host).into(),
        host: Some(host),
        path: (!path.is_empty()).then(|| path.to_string()),
    }
}

fn remotes(repo: &Path) -> Vec<Remote> {
    // Exit status 1 means no remotes are configured.
    let Ok(output) = git(repo, &["config", "--get-regexp", r"^remote\..*\.url$"]) else { return Vec::new() };
    output
        .lines()
        .filter_map(|line| {
            let (key, url) = line.split_once(' ')?;
            let name = key.strip_prefix("remote.")?.strip_suffix(".url")?;
            Some(parse_remote(name, url))
        })
        .collect()
}

fn scan_repo(path: &Path, root: &Path) -> Result<Repo, String> {
    let name = path.file_name().unwrap().to_string_lossy().into_owned();
    let local = git(
        path,
        &["for-each-ref", "--format=%(refname:short)%09%(upstream:short)%09%(upstream:track,nobracket)", "refs/heads"],
    )?;
    let warning = (local.lines().count() > MAX_BRANCHES).then(|| format!("Showing first {MAX_BRANCHES} branches"));
    let base = ["dev", "main", "master"]
        .into_iter()
        .find(|candidate| local.lines().any(|line| line.split('\t').next() == Some(candidate)))
        .map(str::to_string);
    let entries: Vec<_> = local
        .lines()
        .take(MAX_BRANCHES)
        .filter_map(|s| {
            let mut fields = s.splitn(3, '\t');
            Some((fields.next()?, fields.next()?, fields.next()?))
        })
        .collect();
    // Git computes upstream ahead/behind in for-each-ref and base divergence in
    // one pass, instead of starting 2-3 Git processes for every local branch.
    let not_merged = base.as_ref().map(|base| {
        git(
            path,
            &["for-each-ref", &format!("--no-merged=refs/heads/{base}"), "--format=%(refname:short)", "refs/heads"],
        )
        .map(|output| output.lines().map(str::to_string).collect::<HashSet<_>>())
    });
    let wt = worktrees(path, root);
    let stash_count = git(path, &["stash", "list", "--format=%gd"]).unwrap_or_default().lines().count();
    let mut branches = Vec::new();
    for (name, upstream, track) in entries {
        let worktree = wt.iter().find(|(branch, _)| branch.as_deref() == Some(name)).map(|(_, p)| p.clone());
        let status =
            worktree.as_ref().map(|p| git(Path::new(p), &["status", "--porcelain", "--untracked-files=normal"]));
        let dirty = matches!(&status, Some(Ok(s)) if !s.is_empty());
        let mut errors = Vec::new();
        if let Some(Err(error)) = status {
            errors.push(format!("status: {error}"));
        }
        let upstream_unknown = upstream.is_empty() || track == "gone";
        let unpushed = !upstream_unknown
            && track.split(',').any(|part| {
                part.trim().strip_prefix("ahead ").is_some_and(|count| count.parse::<usize>().is_ok_and(|n| n > 0))
            });
        let unmerged = if base.as_deref() == Some(name) {
            false
        } else {
            match &not_merged {
                Some(Ok(branches)) => branches.contains(name),
                Some(Err(error)) => {
                    errors.push(format!("base: {error}"));
                    false
                }
                None => false,
            }
        };
        branches.push(Branch {
            name: name.into(),
            upstream: (!upstream.is_empty()).then(|| upstream.into()),
            worktree,
            dirty,
            unpushed,
            unmerged,
            upstream_unknown,
            status_error: (!errors.is_empty()).then(|| errors.join("; ")),
            commits: Vec::new(),
            todos: Vec::new(),
        });
    }
    let worktrees = wt
        .into_iter()
        .map(|(branch, path)| format!("{} — {}", branch.unwrap_or_else(|| "detached HEAD".into()), path))
        .collect();
    Ok(Repo { name, branches, stash_count, base, warning, worktrees, remotes: remotes(path) })
}

pub fn scan(configured: Option<&Path>) -> Result<Overview, String> {
    let Some(configured) = configured else { return Ok(Overview { root: None, repos: vec![], warnings: vec![] }) };
    if !configured.is_absolute() {
        return Err("Git root must be an absolute path".into());
    }
    let root = configured.canonicalize().map_err(|e| {
        format!(
            "Git root {} unavailable: {e}. Fix git_root in ~/.config/brokan/git-overview.toml, then restart Brokan.",
            configured.display()
        )
    })?;
    if !root.is_dir() {
        return Err("Git root must be a directory".into());
    }
    let mut repos = Vec::new();
    let mut warnings = Vec::new();
    let mut dirs: Vec<PathBuf> = fs::read_dir(&root)
        .map_err(|e| e.to_string())?
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect();
    dirs.sort();
    let mut candidates: Vec<_> = dirs.into_iter().filter(|p| p.join(".git").exists()).collect();
    // A linked worktree has a .git file; prefer the main checkout and show its
    // worktrees under one repository instead of treating each as another repo.
    candidates.sort_by_key(|p| (!p.join(".git").is_dir(), p.clone()));
    let mut seen = HashSet::new();
    for path in candidates {
        let common = match git(&path, &["rev-parse", "--path-format=absolute", "--git-common-dir"]) {
            Ok(value) => PathBuf::from(value.trim()).canonicalize(),
            Err(e) => {
                warnings.push(format!("{}: {e}", path.display()));
                continue;
            }
        };
        let Ok(common) = common else {
            warnings.push(format!("{}: Git directory unavailable", path.display()));
            continue;
        };
        if !seen.insert(common) {
            continue;
        }
        if repos.len() == MAX_REPOS {
            warnings.push(format!("Showing first {MAX_REPOS} repositories"));
            break;
        }
        match scan_repo(&path, &root) {
            Ok(repo) => repos.push(repo),
            Err(e) => warnings.push(format!("{}: {e}", path.display())),
        }
    }
    Ok(Overview { root: Some(root.display().to_string()), repos, warnings })
}

/// Expensive commit and diff details are read only when a branch is expanded.
/// Resolve the repository and branch against the configured root and local refs;
/// neither query parameter may become a filesystem path or a Git option.
pub fn details(configured: Option<&Path>, repo: &str, branch: &str) -> Result<BranchDetails, String> {
    let root = configured.ok_or("Git root is not configured")?.canonicalize().map_err(|e| e.to_string())?;
    if repo.is_empty() || repo == "." || repo == ".." || repo.contains('/') {
        return Err("Invalid repository name".into());
    }
    let path = root.join(repo);
    if !path.symlink_metadata().is_ok_and(|metadata| metadata.file_type().is_dir())
        || !path.join(".git").exists()
        || !path.canonicalize().is_ok_and(|canonical| canonical.parent() == Some(root.as_path()))
    {
        return Err("Repository not found in configured folder".into());
    }
    let local = git(&path, &["for-each-ref", "--format=%(refname:short)", "refs/heads"])?;
    if !local.lines().any(|name| name == branch) {
        return Err("Local branch not found".into());
    }
    let reference = format!("refs/heads/{branch}");
    let commits = git(&path, &["log", "-3", "--format=%s", &reference])?.lines().map(str::to_string).collect();
    let base = ["dev", "main", "master"].into_iter().find(|name| local.lines().any(|line| line == *name));
    let todos = if let Some(base) = base.filter(|base| *base != branch) {
        diff(&path, base, &reference)?.map(|text| added_todos(&text)).unwrap_or_default()
    } else {
        Vec::new()
    };
    Ok(BranchDetails { commits, todos })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_new_todos_with_correct_lines() {
        let parsed = added_todos(
            "diff --git a/src/a b/src/a\n+++ b/src/a\n@@ -3,1 +3,3 @@\n+TODO first\n+ordinary\n+FIXME second\n",
        );
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].line, 3);
        assert_eq!(parsed[1].line, 5);
    }
    #[test]
    fn root_requires_explicit_configuration() {
        assert!(scan(None).unwrap().root.is_none());
        assert_eq!(scan(Some(Path::new("relative"))).err().unwrap(), "Git root must be an absolute path");
        // A stale path (e.g. after a username change) names itself and the fix.
        let error = scan(Some(Path::new("/nonexistent-brokan-root/PROJECTS"))).err().unwrap();
        assert!(error.contains("/nonexistent-brokan-root/PROJECTS"), "{error}");
        assert!(error.contains("git-overview.toml"), "{error}");
    }

    #[test]
    fn remotes_name_the_forge_without_credentials() {
        let cases = [
            ("https://user:secret@github.com/Owner/app.git", "GitHub", Some("github.com"), Some("Owner/app")),
            ("git@gitlab.com:group/sub/app.git", "GitLab", Some("gitlab.com"), Some("group/sub/app")),
            ("ssh://git@gitlab.example.org:2222/team/app.git", "GitLab", Some("gitlab.example.org"), Some("team/app")),
            ("https://codeberg.org/me/app", "Forgejo", Some("codeberg.org"), Some("me/app")),
            ("https://forgejo.example.net/me/app.git/", "Forgejo", Some("forgejo.example.net"), Some("me/app")),
            ("https://git.example.net/me/app.git", "Other", Some("git.example.net"), Some("me/app")),
            ("https://mygitlabmirror.example/me/app", "Other", Some("mygitlabmirror.example"), Some("me/app")),
            ("/Users/me/src/app", "Local", None, None),
            ("../app", "Local", None, None),
            ("file:///srv/app.git", "Local", None, None),
        ];
        for (url, forge, host, path) in cases {
            let remote = parse_remote("origin", url);
            assert_eq!(
                (remote.forge.as_str(), remote.host.as_deref(), remote.path.as_deref()),
                (forge, host, path),
                "{url}"
            );
            assert!(!format!("{remote:?}").contains("secret"));
        }
    }

    #[test]
    fn scans_local_branches_without_changing_the_repo() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("project");
        fs::create_dir(&repo).unwrap();
        let run = |args: &[&str]| {
            let output = Command::new("git").arg("-C").arg(&repo).args(args).output().unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        };
        run(&["init", "-q", "-b", "dev"]);
        run(&["config", "user.name", "Test"]);
        run(&["config", "user.email", "test@example.invalid"]);
        fs::write(repo.join("readme"), "start\n").unwrap();
        run(&["add", "readme"]);
        run(&["commit", "-qm", "Initial"]);
        run(&["checkout", "-qb", "feature"]);
        fs::write(repo.join("readme"), "start\nTODO later\n").unwrap();
        run(&["commit", "-qam", "Add feature"]);
        fs::write(repo.join("untracked"), "draft").unwrap();
        let detached = temp.path().join("detached");
        run(&["worktree", "add", "-q", "--detach", detached.to_str().unwrap(), "dev"]);
        let before = git(&repo, &["status", "--porcelain"]).unwrap();
        let overview = scan(Some(temp.path())).unwrap();
        assert_eq!(overview.repos.len(), 1); // A linked checkout is not another repository.
        let project = &overview.repos[0];
        let feature = project.branches.iter().find(|branch| branch.name == "feature").unwrap();
        assert!(feature.dirty);
        assert!(feature.unmerged);
        assert!(feature.upstream_unknown);
        assert!(!feature.unpushed); // Without an upstream, do not claim it is pushed or unpushed.
        assert!(feature.commits.is_empty() && feature.todos.is_empty()); // Lazy until expanded.
        let expanded = details(Some(temp.path()), "project", "feature").unwrap();
        assert_eq!(expanded.todos.len(), 1);
        assert_eq!(expanded.todos[0].line, 2);
        assert_eq!(expanded.commits[0], "Add feature");
        assert!(details(Some(temp.path()), "../project", "feature").is_err());
        assert!(details(Some(temp.path()), "project", "--help").is_err());
        assert!(project.worktrees.iter().any(|w| w.contains("feature")));
        assert!(project.worktrees.iter().any(|w| w.contains("detached HEAD")));
        assert_eq!(git(&repo, &["status", "--porcelain"]).unwrap(), before);

        // One bulk for-each-ref query must still distinguish ahead from no upstream.
        let bare = temp.path().join("remote.git");
        let init = Command::new("git").args(["init", "--bare", "-q"]).arg(&bare).output().unwrap();
        assert!(init.status.success());
        run(&["remote", "add", "origin", bare.to_str().unwrap()]);
        run(&["push", "-qu", "origin", "feature"]);
        run(&["remote", "add", "lab", "git@gitlab.com:team/project.git"]);
        fs::write(repo.join("readme"), "start\nTODO later\nMore work\n").unwrap();
        run(&["commit", "-qam", "More work"]);
        let scanned = scan(Some(temp.path())).unwrap();
        let forges: Vec<_> = scanned.repos[0].remotes.iter().map(|r| (r.name.as_str(), r.forge.as_str())).collect();
        assert_eq!(forges, [("origin", "Local"), ("lab", "GitLab")]);
        let feature = scanned.repos[0].branches.iter().find(|branch| branch.name == "feature").unwrap();
        assert!(!feature.upstream_unknown);
        assert!(feature.unpushed);
        assert!(feature.unmerged);

        run(&["update-ref", "-d", "refs/remotes/origin/feature"]);
        let missing = scan(Some(temp.path())).unwrap();
        let feature = missing.repos[0].branches.iter().find(|branch| branch.name == "feature").unwrap();
        assert!(feature.upstream_unknown);
        assert!(!feature.unpushed); // A missing tracking ref is not evidence of ahead/behind.
    }
}
