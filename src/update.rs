//! Self-update checks against GitHub's `main` branch, plus helpers to pull `main`,
//! run `./install.sh`, and restart into the freshly installed binary.
//!
//! `build.rs` records the commit SHA the running binary was built from (`BUBO_GIT_SHA`), and Cargo
//! records the source checkout (`CARGO_MANIFEST_DIR`). Periodic background checks compare GitHub's
//! `main` against that commit without ever prompting for SSH passphrases or credentials; local
//! unpushed commits ahead of `origin/main` are recognized as already up to date.

use anyhow::{Context as _, bail};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// Delay after startup before the first background update check.
pub const FIRST_CHECK: Duration = Duration::from_secs(5);
/// How often Bubo checks GitHub for new commits on `main`.
pub const CHECK_EVERY: Duration = Duration::from_secs(30 * 60);

const HOST: &str = "github.com";
const BRANCH: &str = "main";
const DEFAULT_REMOTE: &str = "origin";

pub const UPDATE_SCRIPT: &str = r#"set -euo pipefail
cd "$1"
remote="$2"
echo "Updating Bubo in $PWD"
branch=$(git symbolic-ref --short HEAD 2>/dev/null || true)
if [ "$branch" != "main" ]; then
  echo "+ git switch main"
  git switch main
fi
echo "+ git pull --ff-only $remote main"
git pull --ff-only "$remote" main
echo "+ ./install.sh"
./install.sh
"#;

/// Binary path queued for `exec` once `adw::Application` finishes shutting down.
static PENDING_RESTART: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Queue a restart into `binary` once the GTK main loop exits and releases the D-Bus app ID.
pub fn request_restart(binary: PathBuf) {
    *PENDING_RESTART.lock().unwrap() = Some(binary);
}

/// Take the queued restart binary, if any.
pub fn take_restart() -> Option<PathBuf> {
    PENDING_RESTART.lock().unwrap().take()
}

/// The full git commit SHA this binary was built from, if built inside a git checkout.
pub fn built_sha() -> Option<&'static str> {
    option_env!("BUBO_GIT_SHA").filter(|s| !s.is_empty())
}

/// Short (7-character) commit SHA for display and logs.
pub fn short_sha() -> Option<&'static str> {
    let sha = built_sha()?;
    Some(&sha[..sha.len().min(7)])
}

/// Where Bubo's source checkout lives and which commit this binary was built from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub repo: PathBuf,
    pub built_sha: String,
}

impl Target {
    /// Detect the local Bubo checkout this binary was built from. Returns `None` if the checkout
    /// directory no longer exists or lacks `.git` / `install.sh`.
    pub fn detect() -> Option<Self> {
        let built_sha = built_sha()?.to_string();
        let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        if repo.join(".git").exists() && repo.join("install.sh").is_file() {
            Some(Self { repo, built_sha })
        } else {
            None
        }
    }
}

/// An available update on GitHub's `main` branch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Update {
    /// The git remote to pull from (`origin`, or whichever remote points at GitHub).
    pub remote_name: String,
    /// The commit SHA at the tip of GitHub's `main`.
    pub remote_sha: String,
    /// How many commits ahead of the running binary `main` is, when known.
    pub ahead_by: Option<usize>,
    /// First line of the newest commit's message, when known.
    pub latest_subject: Option<String>,
}

impl Update {
    pub fn tooltip(&self) -> String {
        let detail = match (self.ahead_by, self.latest_subject.as_deref()) {
            (Some(1), Some(subject)) => format!("1 new commit on main: {}", truncate(subject, 56)),
            (Some(n), _) if n > 1 => format!("{n} new commits on main"),
            (Some(1), None) => "1 new commit on main".into(),
            (_, Some(subject)) => truncate(subject, 64),
            _ => "New commits on main".into(),
        };
        format!("Update Bubo ({detail}) · Click to pull main and install")
    }
}

fn truncate(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((cut, _)) => format!("{}…", text[..cut].trim_end()),
        None => text.to_string(),
    }
}

/// The binary to launch when restarting after an update: prefers `~/.local/bin/bubo` (where
/// `install.sh` puts the new binary), falling back to the current executable path.
pub fn restart_binary() -> Option<PathBuf> {
    restart_binary_in(&gtk4::glib::home_dir())
}

fn restart_binary_in(home: &Path) -> Option<PathBuf> {
    let installed = home.join(".local/bin/bubo");
    if installed.is_file() {
        return Some(installed);
    }
    let exe = std::env::current_exe().ok()?;
    let raw = exe.to_string_lossy();
    let cleaned = PathBuf::from(raw.strip_suffix(" (deleted)").unwrap_or(&raw));
    cleaned.is_file().then_some(cleaned)
}

/// Build the async command that switches to `main`, fast-forward pulls from `remote`, and runs
/// `./install.sh`.
pub fn update_command(repo: &Path, remote: &str) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new("bash");
    cmd.args(["-lc", UPDATE_SCRIPT, "bubo-update"])
        .arg(repo)
        .arg(remote)
        .current_dir(repo)
        .env("CARGO_TERM_COLOR", "never")
        .env("NO_COLOR", "1")
        .env("GIT_PAGER", "cat")
        .env("ASKPASS_REASON", "Authenticate to pull the Bubo update from GitHub")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    cmd
}

/// Strip ANSI CSI/OSC escape sequences so streamed tool output stays readable in a `TextView`.
pub fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match chars.peek().copied() {
            Some('[') => {
                chars.next();
                for ch in chars.by_ref() {
                    if ('@'..='~').contains(&ch) {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                while let Some(ch) = chars.next() {
                    if ch == '\x07' {
                        break;
                    }
                    if ch == '\x1b' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            Some(_) => {
                chars.next();
            }
            None => {}
        }
    }
    out
}

// ---------- GitHub remote detection & checking ----------

#[derive(Clone, Debug, PartialEq, Eq)]
struct Remote {
    name: String,
    host: String,
    owner: String,
    repo: String,
}

impl Remote {
    fn slug(&self) -> String {
        format!("{}/{}", self.owner, self.repo)
    }
}

/// Check whether `target`'s remote `main` branch has commits not included in `target.built_sha`.
pub async fn check(target: &Target) -> anyhow::Result<Option<Update>> {
    let repo = target.repo.clone();
    let gh_remote = tokio::task::spawn_blocking(move || github_remote(&repo)).await??;
    let (remote_name, remote_sha, latest_subject, gh_token) = match &gh_remote {
        Some(remote) => fetch_github_main(&target.repo, remote).await?,
        None => {
            let repo = target.repo.clone();
            let sha = tokio::task::spawn_blocking(move || ls_remote_main(&repo, DEFAULT_REMOTE)).await??;
            (DEFAULT_REMOTE.to_string(), sha, None, None)
        }
    };

    if remote_sha == target.built_sha {
        return Ok(None);
    }
    let repo = target.repo.clone();
    let rsha = remote_sha.clone();
    let bsha = target.built_sha.clone();
    if tokio::task::spawn_blocking(move || is_ancestor(&repo, &rsha, &bsha)).await? {
        return Ok(None);
    }

    let repo = target.repo.clone();
    let bsha = target.built_sha.clone();
    let rsha = remote_sha.clone();
    let local_ahead = tokio::task::spawn_blocking(move || local_ahead_count(&repo, &bsha, &rsha)).await?;
    let ahead_by = match local_ahead {
        Some(n) => Some(n),
        None => match &gh_remote {
            Some(remote) => github_ahead_count(gh_token.as_deref(), remote, &target.built_sha, &remote_sha).await,
            None => None,
        },
    };

    Ok(Some(Update { remote_name, remote_sha, ahead_by, latest_subject }))
}

/// Fetch `main`'s tip SHA (and subject, when using the API) from GitHub without ever prompting
/// interactively: tries `gh`, then unauthenticated GitHub REST API via `reqwest`, then
/// non-interactive `git ls-remote`.
async fn fetch_github_main(
    repo: &Path,
    remote: &Remote,
) -> anyhow::Result<(String, String, Option<String>, Option<String>)> {
    let remote_for_gh = remote.clone();
    if let Ok(Some((sha, subject, token))) = tokio::task::spawn_blocking(move || gh_fetch_main(&remote_for_gh)).await {
        return Ok((remote.name.clone(), sha, subject, Some(token)));
    }

    if let Ok((sha, subject)) = http_github_main(remote).await {
        return Ok((remote.name.clone(), sha, subject, None));
    }

    let repo = repo.to_path_buf();
    let remote_name = remote.name.clone();
    let sha = tokio::task::spawn_blocking(move || ls_remote_main(&repo, &remote_name)).await??;
    Ok((remote.name.clone(), sha, None, None))
}

fn gh_binary() -> PathBuf {
    static FOUND: OnceLock<PathBuf> = OnceLock::new();
    FOUND
        .get_or_init(|| {
            let mut dirs: Vec<PathBuf> =
                std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
            dirs.push(gtk4::glib::home_dir().join(".local/bin"));
            dirs.into_iter().map(|d| d.join("gh")).find(|p| p.is_file()).unwrap_or_else(|| PathBuf::from("gh"))
        })
        .clone()
}

fn gh_installed() -> bool {
    Command::new(gh_binary()).arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok()
}

fn run_gh(token: Option<&str>, args: &[&str]) -> anyhow::Result<String> {
    let mut cmd = Command::new(gh_binary());
    cmd.args(args)
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .env("GH_SPINNER_DISABLED", "1")
        .env("NO_COLOR", "1")
        .env("GH_PAGER", "cat")
        .env_remove("GITHUB_TOKEN")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    match token {
        Some(token) => cmd.env("GH_TOKEN", token),
        None => cmd.env_remove("GH_TOKEN"),
    };
    let out = cmd.output().context("could not run gh")?;
    if !out.status.success() {
        bail!("gh failed");
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn gh_accounts() -> anyhow::Result<Vec<String>> {
    let out = run_gh(None, &["auth", "status", "--hostname", HOST, "--json", "hosts"])?;
    let value: Value = serde_json::from_str(&out)?;
    let mut entries: Vec<(bool, String)> = value["hosts"][HOST]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|a| a["state"].as_str().is_none_or(|s| s == "success"))
        .filter_map(|a| Some((a["active"].as_bool().unwrap_or(false), a["login"].as_str()?.to_string())))
        .collect();
    entries.sort_by_key(|(active, _)| !active);
    Ok(entries.into_iter().map(|(_, login)| login).collect())
}

fn gh_token(login: &str) -> anyhow::Result<String> {
    let out = run_gh(None, &["auth", "token", "--hostname", HOST, "--user", login])?;
    let token = out.trim().to_string();
    if token.is_empty() {
        bail!("gh has no token for {login}");
    }
    Ok(token)
}

fn gh_api_get(token: &str, path: &str) -> anyhow::Result<Value> {
    let out = run_gh(Some(token), &["api", "-X", "GET", path, "-H", "Accept: application/vnd.github+json"])?;
    Ok(serde_json::from_str(&out)?)
}

fn guess_account(accounts: &[String], remote: &Remote) -> Option<String> {
    let owner = remote.owner.to_lowercase();
    let alias = remote.host.to_lowercase();
    accounts
        .iter()
        .find(|a| a.to_lowercase() == owner)
        .or_else(|| accounts.iter().find(|a| alias != HOST && alias.contains(&a.to_lowercase())))
        .cloned()
}

fn gh_fetch_main(remote: &Remote) -> Option<(String, Option<String>, String)> {
    if !gh_installed() {
        return None;
    }
    let accounts = gh_accounts().ok()?;
    let guess = guess_account(&accounts, remote);
    let mut order: Vec<&String> = guess.iter().collect();
    order.extend(accounts.iter().filter(|a| Some(*a) != guess.as_ref()));
    for login in order {
        let Ok(token) = gh_token(login) else { continue };
        if let Ok(value) = gh_api_get(&token, &format!("repos/{}/commits/{BRANCH}", remote.slug()))
            && let Some((sha, subject)) = parse_commit_head(&value)
        {
            return Some((sha, subject, token));
        }
    }
    None
}

fn http_client() -> anyhow::Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .user_agent(concat!("bubo/", env!("CARGO_PKG_VERSION")))
        .build()?)
}

async fn http_github_main(remote: &Remote) -> anyhow::Result<(String, Option<String>)> {
    let url = format!("https://api.github.com/repos/{}/commits/{BRANCH}", remote.slug());
    let resp = http_client()?
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await?
        .error_for_status()?;
    let value: Value = resp.json().await?;
    parse_commit_head(&value).context("unexpected GitHub commits response")
}

async fn github_ahead_count(token: Option<&str>, remote: &Remote, base: &str, head: &str) -> Option<usize> {
    let path = format!("repos/{}/compare/{base}...{head}", remote.slug());
    if let Some(token) = token {
        let token = token.to_string();
        if let Ok(Ok(value)) = tokio::task::spawn_blocking(move || gh_api_get(&token, &path)).await {
            return parse_ahead_by(&value);
        }
    }
    let url = format!("https://api.github.com/repos/{}/compare/{base}...{head}", remote.slug());
    let resp = http_client().ok()?.get(&url).header("Accept", "application/vnd.github+json").send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let value: Value = resp.json().await.ok()?;
    parse_ahead_by(&value)
}

/// Read `host`, `owner` and `repo` from a remote URL: `git@host:owner/repo.git`,
/// `host:owner/repo`, `ssh://git@host[:port]/owner/repo.git` or `https://host/owner/repo`.
fn parse_remote_url(url: &str) -> Option<(String, String, String)> {
    let url = url.trim();
    let (host, path) = if let Some(rest) = url.split_once("://").map(|(_, rest)| rest) {
        let (authority, path) = rest.split_once('/')?;
        let host = authority.rsplit('@').next()?;
        let host = host.split(':').next()?;
        (host.to_string(), path.to_string())
    } else {
        // scp-like: [user@]host:path
        let (authority, path) = url.split_once(':')?;
        if authority.contains('/') {
            return None;
        }
        (authority.rsplit('@').next()?.to_string(), path.to_string())
    };
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let mut parts = path.split('/');
    let (owner, repo) = (parts.next()?, parts.next()?);
    if owner.is_empty() || repo.is_empty() || parts.next().is_some() || host.is_empty() {
        return None;
    }
    Some((host, owner.to_string(), repo.to_string()))
}

/// Whether a host from a remote URL is GitHub: github.com itself, or an SSH alias that ssh
/// resolves to it.
fn is_github_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case(HOST) || host.eq_ignore_ascii_case("ssh.github.com") {
        return true;
    }
    Command::new("ssh")
        .args(["-G", host])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            String::from_utf8_lossy(&o.stdout).lines().any(|l| {
                l.strip_prefix("hostname ").is_some_and(|h| {
                    let h = h.trim();
                    h.eq_ignore_ascii_case(HOST) || h.eq_ignore_ascii_case("ssh.github.com")
                })
            })
        })
        .unwrap_or(false)
}

/// The project's GitHub remote: `origin` if it's on GitHub, else the first that is.
fn github_remote(root: &Path) -> anyhow::Result<Option<Remote>> {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .args(["remote", "-v"])
        .output()
        .context("could not run git")?;
    if !out.status.success() {
        return Ok(None);
    }
    let mut remotes: Vec<(String, String)> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.ends_with("(fetch)"))
        .filter_map(|l| {
            let mut parts = l.split_whitespace();
            Some((parts.next()?.to_string(), parts.next()?.to_string()))
        })
        .collect();
    remotes.sort_by_key(|(name, _)| name != DEFAULT_REMOTE);
    for (name, url) in remotes {
        if let Some((host, owner, repo)) = parse_remote_url(&url)
            && is_github_host(&host)
        {
            return Ok(Some(Remote { name, host, owner, repo }));
        }
    }
    Ok(None)
}

/// Non-interactive `git ls-remote <remote> refs/heads/main`. Disables terminal prompts and
/// `SSH_ASKPASS` so a background check can never pop up an auth dialog.
fn ls_remote_main(repo: &Path, remote: &str) -> anyhow::Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["-c", "core.sshCommand=ssh -o BatchMode=yes -o ConnectTimeout=10"])
        .args(["ls-remote", "--exit-code", remote, &format!("refs/heads/{BRANCH}")])
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("SSH_ASKPASS_REQUIRE", "never")
        .env_remove("SSH_ASKPASS")
        .stdin(Stdio::null())
        .output()
        .context("could not run git ls-remote")?;
    if !out.status.success() {
        bail!("git ls-remote failed");
    }
    parse_ls_remote(&String::from_utf8_lossy(&out.stdout)).context("no main ref in ls-remote output")
}

fn parse_ls_remote(output: &str) -> Option<String> {
    let sha = output.lines().next()?.split_whitespace().next()?;
    is_hex_sha(sha).then(|| sha.to_string())
}

fn parse_commit_head(value: &Value) -> Option<(String, Option<String>)> {
    let sha = value["sha"].as_str()?;
    if !is_hex_sha(sha) {
        return None;
    }
    let subject = value["commit"]["message"]
        .as_str()
        .and_then(|msg| msg.lines().next())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Some((sha.to_string(), subject))
}

fn is_hex_sha(s: &str) -> bool {
    s.len() >= 7 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether `ancestor` is already reachable from `descendant` in `repo`'s local git object store.
fn is_ancestor(repo: &Path, ancestor: &str, descendant: &str) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["merge-base", "--is-ancestor", ancestor, descendant])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn local_ahead_count(repo: &Path, base: &str, head: &str) -> Option<usize> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-list", "--count", &format!("{base}..{head}")])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout).trim().parse::<usize>().ok().filter(|&n| n > 0)
}

fn parse_ahead_by(value: &Value) -> Option<usize> {
    value["ahead_by"].as_u64().and_then(|n| usize::try_from(n).ok()).filter(|&n| n > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?} failed:\n{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn repo_pair() -> (tempfile::TempDir, PathBuf, PathBuf, String) {
        let root = tempfile::tempdir().unwrap();
        let bare = root.path().join("remote.git");
        let work = root.path().join("local");
        std::fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "--bare", "-b", "main"]);
        git(root.path(), &["clone", bare.to_str().unwrap(), work.to_str().unwrap()]);
        std::fs::write(work.join("README.md"), "v1\n").unwrap();
        git(&work, &["add", "README.md"]);
        git(&work, &["commit", "-m", "initial"]);
        git(&work, &["push", "-u", "origin", "main"]);
        let sha = git(&work, &["rev-parse", "HEAD"]);
        (root, bare, work, sha)
    }

    fn push_remote_commit(root: &Path, bare: &Path, file: &str, contents: &str, msg: &str) -> String {
        let other = root.join(format!("other-{file}"));
        git(root, &["clone", bare.to_str().unwrap(), other.to_str().unwrap()]);
        std::fs::write(other.join(file), contents).unwrap();
        git(&other, &["add", file]);
        git(&other, &["commit", "-m", msg]);
        git(&other, &["push", "origin", "main"]);
        git(&other, &["rev-parse", "HEAD"])
    }

    #[tokio::test]
    async fn up_to_date_returns_none() {
        let (_root, _bare, work, sha) = repo_pair();
        let target = Target { repo: work, built_sha: sha };
        assert_eq!(check(&target).await.unwrap(), None);
    }

    #[tokio::test]
    async fn local_unpushed_commit_ahead_of_origin_is_not_an_update() {
        let (_root, _bare, work, _initial) = repo_pair();
        std::fs::write(work.join("local.txt"), "wip\n").unwrap();
        git(&work, &["add", "local.txt"]);
        git(&work, &["commit", "-m", "local work"]);
        let local_sha = git(&work, &["rev-parse", "HEAD"]);
        let target = Target { repo: work, built_sha: local_sha };
        assert_eq!(check(&target).await.unwrap(), None);
    }

    #[tokio::test]
    async fn unfetched_remote_commit_is_reported_as_update() {
        let (root, bare, work, initial) = repo_pair();
        let remote_sha = push_remote_commit(root.path(), &bare, "next.txt", "v2\n", "new feature");
        let target = Target { repo: work, built_sha: initial };
        let update = check(&target).await.unwrap().expect("expected an update");
        assert_eq!(update.remote_sha, remote_sha);
        assert_eq!(update.remote_name, "origin");
        assert_eq!(update.ahead_by, None);
    }

    #[tokio::test]
    async fn fetched_remote_commits_count_ahead_by() {
        let (root, bare, work, initial) = repo_pair();
        push_remote_commit(root.path(), &bare, "a.txt", "a\n", "first");
        let remote_sha = push_remote_commit(root.path(), &bare, "b.txt", "b\n", "second");
        git(&work, &["fetch", "origin"]);
        let target = Target { repo: work, built_sha: initial };
        let update = check(&target).await.unwrap().expect("expected an update");
        assert_eq!(update.remote_sha, remote_sha);
        assert_eq!(update.ahead_by, Some(2));
    }

    #[tokio::test]
    async fn diverged_branch_still_reports_remote_update() {
        let (root, bare, work, _initial) = repo_pair();
        std::fs::write(work.join("local.txt"), "local\n").unwrap();
        git(&work, &["add", "local.txt"]);
        git(&work, &["commit", "-m", "local"]);
        let local_sha = git(&work, &["rev-parse", "HEAD"]);
        let remote_sha = push_remote_commit(root.path(), &bare, "remote.txt", "remote\n", "remote");
        let target = Target { repo: work, built_sha: local_sha };
        let update = check(&target).await.unwrap().expect("expected an update");
        assert_eq!(update.remote_sha, remote_sha);
    }

    #[test]
    fn parses_remote_urls() {
        assert_eq!(
            parse_remote_url("git@github_personal:turbineBMW/Bubo.git"),
            Some(("github_personal".into(), "turbineBMW".into(), "Bubo".into()))
        );
        assert_eq!(
            parse_remote_url("https://github.com/turbineBMW/Bubo.git"),
            Some(("github.com".into(), "turbineBMW".into(), "Bubo".into()))
        );
        assert_eq!(
            parse_remote_url("ssh://git@github.com:22/turbineBMW/Bubo"),
            Some(("github.com".into(), "turbineBMW".into(), "Bubo".into()))
        );
        assert_eq!(parse_remote_url("/tmp/bare.git"), None);
    }

    #[test]
    fn parses_github_commit_and_compare_payloads() {
        let commit = serde_json::json!({
            "sha": "0123456789abcdef0123456789abcdef01234567",
            "commit": { "message": "Add update button\n\nLonger body." }
        });
        assert_eq!(
            parse_commit_head(&commit),
            Some(("0123456789abcdef0123456789abcdef01234567".into(), Some("Add update button".into())))
        );
        assert_eq!(parse_ahead_by(&serde_json::json!({ "ahead_by": 4 })), Some(4));
        assert_eq!(parse_ahead_by(&serde_json::json!({ "ahead_by": 0 })), None);
    }

    #[test]
    fn tooltip_formats_count_and_subject() {
        let one = Update {
            remote_name: "origin".into(),
            remote_sha: "abcdef1".into(),
            ahead_by: Some(1),
            latest_subject: Some("Fix layout".into()),
        };
        assert_eq!(one.tooltip(), "Update Bubo (1 new commit on main: Fix layout) · Click to pull main and install");

        let many = Update {
            remote_name: "origin".into(),
            remote_sha: "abcdef1".into(),
            ahead_by: Some(5),
            latest_subject: Some("Fix layout".into()),
        };
        assert_eq!(many.tooltip(), "Update Bubo (5 new commits on main) · Click to pull main and install");

        let subject_only = Update {
            remote_name: "origin".into(),
            remote_sha: "abcdef1".into(),
            ahead_by: None,
            latest_subject: Some("Polish header".into()),
        };
        assert_eq!(subject_only.tooltip(), "Update Bubo (Polish header) · Click to pull main and install");
    }

    #[test]
    fn strips_ansi_escape_sequences() {
        assert_eq!(strip_ansi("\x1b[1;32m   Compiling\x1b[0m bubo v0.1.0\n"), "   Compiling bubo v0.1.0\n");
        assert_eq!(strip_ansi("\x1b]0;title\x07hello"), "hello");
    }
}
