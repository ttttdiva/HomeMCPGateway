//! Git CLI の引数・NUL 区切りの出力を MCP の Git 契約に変換する。
use std::{
    path::{Path, PathBuf},
    process::{Output, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use tokio::{fs, io::AsyncWriteExt, process::Command, time::timeout};

const TIMEOUT: Duration = Duration::from_secs(60);

pub async fn call(name: &str, a: &Value) -> Option<Result<Value>> {
    if !matches!(
        name,
        "git_find"
            | "git_resolve"
            | "git_status"
            | "git_fetch"
            | "git_remote_head"
            | "git_worktree_create"
            | "git_worktree_list"
            | "git_worktree_status"
            | "git_worktree_diff"
            | "git_apply_patch"
            | "git_changed_files"
            | "git_worktree_cleanup"
    ) {
        return None;
    }
    Some(dispatch(name, a).await)
}

fn field<'a>(a: &'a Value, key: &str) -> Result<&'a str> {
    a[key]
        .as_str()
        .with_context(|| format!("ValueError: {key} must be a string"))
}

fn expanded(input: &str) -> Result<PathBuf> {
    let path = Path::new(if input.is_empty() { "." } else { input });
    let expanded = match (path.strip_prefix("~"), std::env::home_dir()) {
        (Ok(rest), Some(home)) => home.join(rest),
        _ => path.to_owned(),
    };
    Ok(std::path::absolute(expanded)?)
}

async fn canonical(path: &Path) -> Result<PathBuf> {
    let full = fs::canonicalize(path).await?;
    Ok(dunce::simplified(&full).to_owned())
}

async fn dispatch(name: &str, a: &Value) -> Result<Value> {
    if name == "git_find" {
        let depth = a["max_depth"].as_i64().unwrap_or(4);
        let root = expanded(field(a, "search_path")?)?;
        ensure!(
            depth >= 0 && fs::metadata(&root).await.is_ok_and(|m| m.is_dir()),
            "ValueError: search_path must be a directory and max_depth must be nonnegative"
        );
        return find(canonical(&root).await?, depth).await;
    }
    let key = match name {
        "git_worktree_status" | "git_worktree_diff" | "git_apply_patch" | "git_changed_files" => {
            "workspace_path"
        }
        _ => "repository_path",
    };
    let mut path = canonical(&expanded(field(a, key)?)?).await?;
    if matches!(name, "git_resolve" | "git_status" | "git_worktree_status")
        && fs::metadata(&path).await?.is_file()
    {
        path.pop();
    }
    match name {
        "git_resolve" => resolve(&path).await,
        "git_status" | "git_worktree_status" => status(&path).await,
        "git_fetch" | "git_remote_head" => remote(&path, a, name == "git_fetch").await,
        "git_worktree_create" => {
            create(
                &path,
                field(a, "commit_sha")?,
                &expanded(field(a, "workspace_path")?)?,
            )
            .await
        }
        "git_worktree_list" => {
            let raw = git(&path, &["worktree", "list", "--porcelain", "-z"]).await?;
            let mut entries = Vec::new();
            for record in raw.split("\0\0").filter(|r| !r.is_empty()) {
                let mut entry = json!({});
                for field in record.split_terminator('\0') {
                    match field.split_once(' ') {
                        Some((key, value)) => entry[key] = json!(value),
                        None => entry[field] = json!(true),
                    }
                }
                entries.push(entry);
            }
            Ok(json!({"worktrees":entries}))
        }
        "git_worktree_diff" | "git_changed_files" => {
            diff(&path, a, name == "git_changed_files").await
        }
        "git_apply_patch" => {
            let mut args = vec!["apply", "--whitespace=nowarn"];
            let check = a["check_only"] == true;
            if check {
                args.push("--check");
            }
            if a["index"] == true {
                args.push("--index");
            }
            args.push("-");
            run(
                &path,
                &args,
                Some(field(a, "patch")?.as_bytes()),
                TIMEOUT,
                true,
            )
            .await?;
            Ok(json!({"applied":!check,"checked":true,"repository":status(&path).await?}))
        }
        "git_worktree_cleanup" => {
            // Git は削除済みでも登録が残る作業ツリーを解決できる。
            let target = expanded(field(a, "workspace_path")?)?;
            let dst = match canonical(&target).await {
                Ok(path) => path,
                Err(err)
                    if err
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
                {
                    target
                }
                Err(err) => return Err(err),
            };
            let mut args = vec!["worktree", "remove"];
            if a["force"] == true {
                args.push("--force");
            }
            let dest = dst.to_string_lossy();
            args.extend(["--", &*dest]);
            git(&path, &args).await?;
            Ok(json!({"workspace_path":dst,"removed":true}))
        }
        _ => bail!("Unknown Git tool"),
    }
}

fn decode(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

// シェルを経由しない。パッチ書き込みと両出力の読み取りを同時に進める。
async fn run(
    path: &Path,
    args: &[&str],
    input: Option<&[u8]>,
    limit: Duration,
    check: bool,
) -> Result<Output> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(path)
        .args(args)
        .env_clear()
        .envs(crate::environment())
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    let mut child = command.spawn().context("Git の起動に失敗しました")?;
    let stdin = child.stdin.take();
    let write = async move {
        if let (Some(mut pipe), Some(bytes)) = (stdin, input) {
            pipe.write_all(bytes).await?;
        }
        std::io::Result::Ok(())
    };
    let (result, written) = timeout(limit, async {
        tokio::join!(child.wait_with_output(), write)
    })
    .await
    .context("TimeoutExpired: Git command timed out")?;
    let output = result?;
    if check && !output.status.success() {
        let message = decode(&output.stderr);
        let reason = message.trim();
        bail!(
            "ValueError: {}",
            if reason.is_empty() {
                "Git command failed"
            } else {
                reason
            }
        );
    }
    written?;
    Ok(output)
}

async fn git(path: &Path, args: &[&str]) -> Result<String> {
    Ok(decode(&run(path, args, None, TIMEOUT, true).await?.stdout))
}

async fn optional_ref(path: &Path, args: &[&str]) -> Result<Option<String>> {
    let text = decode(&run(path, args, None, TIMEOUT, false).await?.stdout);
    Ok((!text.trim().is_empty()).then(|| text.trim().to_owned()))
}

async fn resolve(path: &Path) -> Result<Value> {
    let meta = git(
        path,
        &[
            "rev-parse",
            "--is-bare-repository",
            "--absolute-git-dir",
            "--git-common-dir",
        ],
    )
    .await?;
    let mut lines = meta.lines();
    let bare = lines.next().context("Git: bare")? == "true";
    let git_dir = lines.next().context("Git: git_dir")?;
    let common = canonical(&path.join(lines.next().context("Git: common_dir")?)).await?;
    let root = if bare {
        git_dir.to_owned()
    } else {
        git(path, &["rev-parse", "--show-toplevel"])
            .await?
            .trim()
            .to_owned()
    };
    Ok(json!({"repository_root":root,"git_dir":git_dir,"common_dir":common,"bare":bare}))
}

async fn find(root: PathBuf, depth: i64) -> Result<Value> {
    let mut stack = vec![(root, depth)];
    let mut repositories = Vec::new();
    let mut errors = Vec::new();
    while let Some((dir, left)) = stack.pop() {
        let mut entries = match fs::read_dir(&dir).await {
            Ok(entries) => entries,
            Err(err) => {
                errors.push(json!(format!("{}: {err}", dir.display())));
                continue;
            }
        };
        let (mut marker, mut head, mut objects) = (false, false, false);
        let mut children = Vec::new();
        loop {
            let item = match entries.next_entry().await {
                Ok(Some(item)) => item,
                Ok(None) => break,
                Err(err) => {
                    errors.push(json!(format!("{}: {err}", dir.display())));
                    break;
                }
            };
            let key = item.file_name();
            if key == ".git" {
                marker = true;
                continue;
            }
            let kind = match item.file_type().await {
                Ok(kind) => kind,
                Err(err) => {
                    errors.push(json!(format!("{}: {err}", item.path().display())));
                    continue;
                }
            };
            head |= key == "HEAD" && kind.is_file();
            objects |= key == "objects" && kind.is_dir();
            if left > 0 && kind.is_dir() && !kind.is_symlink() {
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt;
                    // ジャンクションの循環や探索範囲外への再帰を避ける。
                    if !item
                        .metadata()
                        .await
                        .is_ok_and(|m| m.file_attributes() & 0x400 == 0)
                    {
                        continue;
                    }
                }
                children.push((item.path(), left - 1));
            }
        }
        if marker || (head && objects) {
            match resolve(&dir).await {
                Ok(repo) => repositories.push(repo),
                Err(err) => errors.push(
                    json!({"path":dir,"error":err.to_string().trim_start_matches("ValueError: ")}),
                ),
            }
        }
        stack.extend(children.into_iter().rev());
    }
    Ok(json!({"repositories":repositories,"errors":errors}))
}

async fn status(path: &Path) -> Result<Value> {
    let mut repo = resolve(path).await?;
    let root = Path::new(repo["repository_root"].as_str().context("Git: root")?);
    let (head, branch, upstream, remotes, status) = tokio::try_join!(
        optional_ref(root, &["rev-parse", "--verify", "HEAD"]),
        optional_ref(root, &["symbolic-ref", "--short", "-q", "HEAD"]),
        optional_ref(
            root,
            &[
                "rev-parse",
                "--abbrev-ref",
                "--symbolic-full-name",
                "@{upstream}"
            ]
        ),
        git(root, &["remote", "-v"]),
        async {
            if repo["bare"] == true {
                Ok(String::new())
            } else {
                git(root, &["status", "--porcelain=v1", "--untracked-files=all"]).await
            }
        }
    )?;
    repo["head"] = json!(head);
    repo["branch"] = json!(branch);
    repo["upstream"] = json!(upstream);
    repo["remotes"] = json!(remotes.trim());
    repo["dirty"] = json!(!status.is_empty());
    repo["status"] = json!(status);
    Ok(repo)
}

async fn remote(path: &Path, a: &Value, fetch: bool) -> Result<Value> {
    let remote = a["remote"].as_str().unwrap_or("origin");
    let seconds = a["timeout_sec"]
        .as_f64()
        .unwrap_or(if fetch { 120.0 } else { 60.0 });
    let limit = Duration::try_from_secs_f64(seconds)?;
    if fetch {
        let mut args = vec!["fetch", "--", remote];
        if let Some(spec) = a["refspec"].as_str().filter(|s| !s.is_empty()) {
            args.push(spec);
        }
        let output = run(path, &args, None, limit, true).await?;
        return Ok(
            json!({"stdout":decode(&output.stdout),"stderr":decode(&output.stderr),"repository":status(path).await?}),
        );
    }
    let output = run(
        path,
        &["ls-remote", "--symref", "--", remote, "HEAD"],
        None,
        limit,
        true,
    )
    .await?;
    let raw = decode(&output.stdout);
    let (mut branch, mut sha) = (None, None);
    for line in raw.lines() {
        if let Some(value) = line.strip_suffix("\tHEAD") {
            if let Some(name) = value.strip_prefix("ref: ") {
                branch = Some(name);
            } else {
                sha = Some(value);
            }
        }
    }
    Ok(json!({"remote":remote,"head":sha,"ref":branch}))
}

async fn create(path: &Path, sha: &str, workspace: &Path) -> Result<Value> {
    ensure!(
        matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| b.is_ascii_hexdigit()),
        "ValueError: commit_sha must be a full commit SHA (fetch it first if absent)"
    );
    let text = git(
        path,
        &["rev-parse", "--verify", &format!("{sha}^{{commit}}")],
    )
    .await?;
    let resolved = text.trim();
    ensure!(
        resolved.eq_ignore_ascii_case(sha),
        "ValueError: SHA must identify a commit, not a tag object"
    );
    let parent = workspace.parent().context("ValueError: workspace parent")?;
    fs::create_dir_all(parent).await?;
    let dst = canonical(parent).await?.join(
        workspace
            .file_name()
            .context("ValueError: workspace name")?,
    );
    git(
        path,
        &[
            "worktree",
            "add",
            "--detach",
            "--",
            &dst.to_string_lossy(),
            resolved,
        ],
    )
    .await?;
    Ok(
        json!({"workspace_path":dst,"requested_commit_sha":sha,"base_commit_sha":resolved,"repository":status(&dst).await?}),
    )
}

async fn diff(path: &Path, a: &Value, changed: bool) -> Result<Value> {
    let base = a["base_commit"].as_str().unwrap_or("HEAD");
    let text = git(
        path,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{base}^{{commit}}"),
        ],
    )
    .await?;
    let base = text.trim();
    let mut args = if changed {
        vec!["diff", "--no-renames", "--name-status", "-z", base, "--"]
    } else {
        vec!["diff", "--binary", "--no-ext-diff", base, "--"]
    };
    let mut others = vec!["ls-files", "--others", "--exclude-standard", "-z", "--"];
    if !a["files"].is_null() {
        for item in a["files"]
            .as_array()
            .context("ValueError: files must be an array")?
        {
            let spec = item
                .as_str()
                .context("ValueError: files must contain strings")?;
            args.push(spec);
            others.push(spec);
        }
    }
    let (raw, extra) = tokio::try_join!(git(path, &args), git(path, &others))?;
    let untracked: Vec<_> = extra.split_terminator('\0').collect();
    if changed {
        let mut files = Vec::new();
        let mut fields = raw.split_terminator('\0');
        while let Some(code) = fields.next() {
            files.push(json!({"status":code,"path":fields.next().context("Git: missing path")?}));
        }
        files.extend(untracked.iter().map(|p| json!({"status":"?","path":p})));
        return Ok(json!({"base_commit_sha":base,"files":files}));
    }
    let head = git(path, &["rev-parse", "HEAD"]).await?;
    Ok(
        json!({"workspace_path":path,"base_commit_sha":base,"head":head.trim(),"diff":raw,"untracked_files":untracked}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    async fn tool(name: &str, args: Value) -> Result<Value> {
        call(name, &args).await.context("Git ツールが未登録")?
    }

    // テストごとに空のリポジトリを作り、既存の履歴・リモートには触れない。
    async fn fixture() -> Result<(TempDir, PathBuf, String)> {
        for key in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_COMMON_DIR",
            "GIT_INDEX_FILE",
            "GIT_OBJECT_DIRECTORY",
        ] {
            ensure!(
                !crate::environment().contains_key(key),
                "{key} はテストで利用できません"
            );
        }
        let checkout = Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .find(|p| p.join("apps/server/src/git.rs").is_file())
            .context("リポジトリのルートを特定できません")?;
        let base = checkout.join(".local/tmp");
        fs::create_dir_all(&base).await?;
        let base = canonical(&base).await?;
        ensure!(
            base.starts_with(canonical(checkout).await?),
            "一時領域がリポジトリ外です"
        );
        let scratch = canonical(&std::env::temp_dir()).await?;
        let target = if scratch.starts_with(&base) {
            scratch
        } else {
            base
        };
        let root = tempfile::Builder::new()
            .prefix("gateway-git-")
            .tempdir_in(target)?;
        let repo = root.path().join("テスト repo");
        fs::create_dir(&repo).await?;
        git(&repo, &["init", "-b", "main"]).await?;
        for (key, value) in [
            ("user.name", "QA"),
            ("user.email", "qa@example.test"),
            ("commit.gpgsign", "false"),
            ("core.autocrlf", "false"),
            ("core.hooksPath", "disabled-hooks"),
        ] {
            git(&repo, &["config", "--local", key, value]).await?;
        }
        let unborn = tool("git_status", json!({"repository_path":repo})).await?;
        assert!(unborn["head"].is_null());
        assert_eq!(unborn["branch"], "main");
        fs::write(repo.join("hello.txt"), "hello\n").await?;
        git(&repo, &["add", "hello.txt"]).await?;
        git(&repo, &["commit", "-m", "初期状態"]).await?;
        let rev = git(&repo, &["rev-parse", "HEAD"]).await?;
        Ok((root, repo, rev.trim().to_owned()))
    }

    #[tokio::test]
    async fn isolation_and_patch() -> Result<()> {
        let (root, repo, head) = fixture().await?;
        let workspace = root.path().join("nested/作業 tree");
        fs::write(repo.join("hello.txt"), "preserve this\n").await?;
        let mut create =
            json!({"repository_path":repo,"workspace_path":workspace,"commit_sha":"HEAD"});
        assert!(tool("git_worktree_create", create.clone()).await.is_err());
        assert!(!workspace.exists());
        create["commit_sha"] = json!(head);
        let worktree = tool("git_worktree_create", create).await?;
        assert_eq!(worktree["repository"]["head"], head);
        assert!(worktree["repository"]["branch"].is_null());
        let list = tool("git_worktree_list", json!({"repository_path":repo})).await?;
        assert_eq!(list["worktrees"].as_array().map(Vec::len), Some(2));
        assert_eq!(list["worktrees"][1]["detached"], true);
        let w = json!({"workspace_path":workspace});
        let mut patch = json!({
            "workspace_path":workspace,
            "patch":"diff --git a/hello.txt b/hello.txt\n--- a/hello.txt\n+++ b/hello.txt\n@@ -1 +1 @@\n-hello\n+patched\n",
            "check_only":true,"index":true
        });
        assert_eq!(
            tool("git_apply_patch", patch.clone()).await?["applied"],
            false
        );
        assert_eq!(fs::read(workspace.join("hello.txt")).await?, b"hello\n");
        patch["check_only"] = json!(false);
        assert_eq!(tool("git_apply_patch", patch).await?["applied"], true);
        fs::write(workspace.join("新規 file.txt"), "extra").await?;
        let diff = tool("git_worktree_diff", w.clone()).await?;
        assert!(field(&diff, "diff")?.contains("+patched"));
        assert_eq!(diff["untracked_files"], json!(["新規 file.txt"]));
        assert_eq!(
            tool("git_changed_files", w.clone()).await?["files"],
            json!([{"status":"M","path":"hello.txt"},{"status":"?","path":"新規 file.txt"}])
        );
        let select = json!({"workspace_path":workspace,"files":["hello.txt"]});
        assert_eq!(
            tool("git_changed_files", select).await?["files"],
            json!([{"status":"M","path":"hello.txt"}])
        );
        assert_eq!(tool("git_worktree_status", w).await?["dirty"], true);
        let mut cleanup = json!({"repository_path":repo,"workspace_path":workspace});
        assert!(tool("git_worktree_cleanup", cleanup.clone()).await.is_err());
        cleanup["force"] = json!(true);
        assert_eq!(
            tool("git_worktree_cleanup", cleanup).await?["removed"],
            true
        );
        assert!(!workspace.exists());
        assert_eq!(fs::read(repo.join("hello.txt")).await?, b"preserve this\n");
        Ok(())
    }

    #[tokio::test]
    async fn discovery_and_local_remote() -> Result<()> {
        let (root, repo, sha) = fixture().await?;
        let remote = root.path().join("remote.git");
        git(
            root.path(),
            &[
                "clone",
                "--bare",
                &repo.to_string_lossy(),
                &remote.to_string_lossy(),
            ],
        )
        .await?;
        git(
            &repo,
            &["remote", "add", "origin", &remote.to_string_lossy()],
        )
        .await?;
        let args = json!({"repository_path":repo});
        let resolved = tool(
            "git_resolve",
            json!({"repository_path":repo.join("hello.txt")}),
        )
        .await?;
        assert_eq!(Path::new(field(&resolved, "repository_root")?), repo);
        let bare = tool("git_status", json!({"repository_path":remote})).await?;
        assert_eq!(bare["bare"], true);
        assert_eq!(bare["status"], "");
        for (depth, count) in [(0, 0), (1, 2)] {
            let found = tool(
                "git_find",
                json!({"search_path":root.path(),"max_depth":depth}),
            )
            .await?;
            assert_eq!(found["repositories"].as_array().map(Vec::len), Some(count));
            assert_eq!(found["errors"], json!([]));
        }
        assert_eq!(
            tool("git_remote_head", args.clone()).await?,
            json!({"remote":"origin","head":sha,"ref":"refs/heads/main"})
        );
        assert_eq!(
            tool("git_fetch", args.clone()).await?["repository"]["head"],
            sha
        );
        git(&repo, &["branch", "--set-upstream-to", "origin/main"]).await?;
        assert_eq!(tool("git_status", args).await?["upstream"], "origin/main");
        assert!(call("git_unknown", &json!({})).await.is_none());
        Ok(())
    }
}
