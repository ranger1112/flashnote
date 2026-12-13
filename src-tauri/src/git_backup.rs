//! 保存后自动提交：给笔记目录留下可回溯的 Git 历史。
//!
//! 只做一件事——把 Markdown 变更提交到笔记目录自己的仓库。不 clone、不 push、
//! 不碰远端凭据：远端由用户自己配置，推送也由用户决定，保存路径里不该藏网络行为。
//!
//! 提交失败只记日志，绝不影响保存本身：笔记落盘永远优先于版本历史。

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use serde::Serialize;
use tauri::{AppHandle, Manager};

use crate::AppState;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

/// CREATE_NO_WINDOW：后台调 git 时不要弹出黑色控制台窗口。
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 同一时刻只允许一个 git 进程：并发写 `.git/index.lock` 会直接失败。
static GIT_LOCK: Mutex<()> = Mutex::new(());
/// 私有索引的临时文件名后缀，避免同一进程内多次调用互相覆盖。
static INDEX_SEQ: AtomicU64 = AtomicU64::new(0);

/// 最近一次自动提交的结果。内存保存即可：设置页需要的是本次运行的情况。
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GitCommitState {
    pub last_success: Option<String>,
    pub last_error: Option<String>,
}

/// 设置面板里展示的 Git 状态。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GitStatus {
    /// 系统里能找到 `git` 命令。
    pub available: bool,
    /// 笔记目录本身是一个仓库（存在真实的 `.git` 目录）。
    pub repo: bool,
    pub last_success: Option<String>,
    pub last_error: Option<String>,
}

pub(crate) fn status(dir: &Path, last: &GitCommitState) -> GitStatus {
    GitStatus {
        available: available(),
        repo: is_repo(dir),
        last_success: last.last_success.clone(),
        last_error: last.last_error.clone(),
    }
}

/// 笔记目录本身是一个普通仓库：`.git` 必须是真实目录，且不能是 linked worktree
/// 的 gitdir（带 `commondir`）。
///
/// `.git` 是 gitfile（内容 `gitdir: …`）或带 `commondir` 的目录时，提交会被引到
/// 另一个仓库；共享/网络笔记目录里被放入这样的结构，自动提交就成了对目录外仓库
/// 的写入。worktree/submodule 因此不被支持——笔记目录应当是一个独立仓库。
pub(crate) fn is_repo(dir: &Path) -> bool {
    let git = dir.join(".git");
    fs::symlink_metadata(&git)
        .map(|meta| {
            meta.is_dir()
                && !crate::files::is_reparse_point(&git)
                && !git.join("commondir").exists()
        })
        .unwrap_or(false)
}

/// 用 git 自己解析仓库根目录，确认就是笔记目录。
///
/// `is_repo` 只挡住了 gitfile/commondir；`.git/config` 里的 `core.worktree`
/// 仍可能把工作区指到别处。提交前做一次正向校验。
fn repo_root_matches(dir: &Path) -> bool {
    let Ok(out) = run(Some(dir), &["rev-parse", "--show-toplevel"]) else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let root = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let (Ok(root), Ok(dir)) = (fs::canonicalize(root), fs::canonicalize(dir)) else {
        return false;
    };
    root == dir
}

/// 系统里有没有 git。找不到时设置项直接禁用，而不是等保存后才报错。
pub(crate) fn available() -> bool {
    run(None, &["--version"])
        .map(|out| out.status.success())
        .unwrap_or(false)
}

/// 初始化仓库；已经是仓库时直接返回成功。
pub(crate) fn init(dir: &Path) -> Result<(), String> {
    if !dir.exists() {
        return Err("笔记目录不存在".to_string());
    }
    if is_repo(dir) {
        return Ok(());
    }
    // `.git` 是文件或链接时（worktree 或恶意的 gitdir 重定向）不要初始化：
    // `git init` 可能顺着它去改另一个仓库。
    if fs::symlink_metadata(dir.join(".git")).is_ok() {
        return Err("笔记目录里的 .git 不是普通目录，已拒绝初始化".to_string());
    }
    let out = run(Some(dir), &["init", "-q"])?;
    if !out.status.success() {
        return Err(format!("git init 失败：{}", stderr(&out)));
    }
    Ok(())
}

/// 提交当前改动；返回是否真的产生了提交。
///
/// 只提交 `*.md`：`.bak-*`、`.tmp-*` 这类备份和改写到一半的临时文件不该进历史。
/// 没有变化时不产生空提交。
pub(crate) fn commit(dir: &Path) -> Result<bool, String> {
    if !is_repo(dir) {
        return Err("笔记目录还不是 Git 仓库".to_string());
    }
    if !repo_root_matches(dir) {
        return Err("笔记目录不是该 Git 仓库的工作区，已跳过自动提交".to_string());
    }
    let _guard = GIT_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    // 使用 Git 约定的锁，复制索引到发布新索引之间，其他 git add 不会被覆盖。
    let git = dir.join(".git");
    let lock = git.join("index.lock");
    fs::File::create_new(&lock)
        .map_err(|error| format!("无法锁定 Git 暂存区，已跳过自动提交：{error}"))?;
    let index = new_private_index(&git);
    let result = commit_with_index(dir, &git.join("index"), &index);
    let _ = fs::remove_file(&index);
    let _ = fs::remove_file(&lock);
    result
}

fn commit_with_index(dir: &Path, real: &Path, index: &Path) -> Result<bool, String> {
    let mut envs: Vec<(&str, String)> = vec![
        ("GIT_INDEX_FILE", index.to_string_lossy().into_owned()),
        // 仓库配置里的 core.worktree 可以把操作引到别的目录；强制用笔记目录。
        ("GIT_WORK_TREE", dir.to_string_lossy().into_owned()),
    ];

    // 从真实索引开始，git commit --only 只提交 Markdown，保留其它暂存内容。
    match fs::copy(real, index) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("复制 Git 暂存区失败：{error}")),
    }
    let unmerged = run_with_env(Some(dir), &["ls-files", "-u"], &envs)?;
    if !unmerged.status.success() || !unmerged.stdout.is_empty() {
        return Err("笔记仓库有未解决的合并冲突或索引不可读，已跳过自动提交".to_string());
    }
    let diff = ["diff", "--no-ext-diff", "--cached", "--quiet", "--", "*.md"];
    let user_staged = run_with_env(Some(dir), &diff, &envs)?;
    if !user_staged.status.success() {
        return Err("Markdown 文件已手动暂存或索引不可读，已暂停自动提交".to_string());
    }

    // 仓库里的 .gitattributes / 配置可以给 Markdown 指定外部 clean filter，
    // `git add` 会执行它。发现任何 filter 属性就跳过本轮，绝不在用户仓库里执行命令。
    let names = markdown_names(dir)?;
    if has_external_filter(dir, &names)? {
        return Err("笔记仓库为 Markdown 配置了 Git filter，已跳过自动提交".to_string());
    }

    let added = run_with_env(Some(dir), &["add", "-A", "--", "*.md"], &envs)?;
    if !added.status.success() {
        // 目录里一个 .md 都没有时 git 会报 pathspec 不匹配；这不是错误
        let message = stderr(&added);
        if message.contains("did not match any files") {
            return Ok(false);
        }
        return Err(format!("git add 失败：{message}"));
    }

    // 暂存区与 HEAD 一致：这次保存没有产生新内容（例如重复确认了同一条删除）
    let staged = run_with_env(Some(dir), &diff, &envs)?;
    match staged.status.code() {
        Some(0) => return Ok(false),
        Some(1) => {}
        _ => return Err(format!("检查 Git 暂存区失败：{}", stderr(&staged))),
    }

    let changed = run_with_env(
        Some(dir),
        &[
            "diff",
            "--no-ext-diff",
            "--cached",
            "--name-only",
            "--",
            "*.md",
        ],
        &envs,
    )?;
    let count = String::from_utf8_lossy(&changed.stdout)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .count();
    let message = format!(
        "笔记 {}（{count} 个文件）",
        chrono::Local::now().format("%Y-%m-%d %H:%M")
    );

    // 没配过 user.name / user.email 的机器直接 commit 会失败；用一次性身份兜底，
    // 不改用户全局配置。
    if !has_identity(dir) {
        envs.extend([
            ("GIT_AUTHOR_NAME", "FlashNote".to_string()),
            ("GIT_AUTHOR_EMAIL", "flashnote@localhost".to_string()),
            ("GIT_COMMITTER_NAME", "FlashNote".to_string()),
            ("GIT_COMMITTER_EMAIL", "flashnote@localhost".to_string()),
        ]);
    }

    let out = run_with_env(
        Some(dir),
        &[
            "commit",
            "-q",
            "--only",
            "--no-verify",
            "-m",
            message.as_str(),
            "--",
            "*.md",
        ],
        &envs,
    )?;
    if !out.status.success() {
        return Err(format!("git commit 失败：{}", stderr(&out)));
    }

    fs::rename(index, real).map_err(|error| format!("Git 已提交，更新暂存区失败：{error}"))?;
    Ok(true)
}

fn new_private_index(git: &Path) -> PathBuf {
    let seq = INDEX_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    git.join(format!(
        "flashnote-git-index-{}-{nanos}-{seq}",
        std::process::id()
    ))
}

fn disabled_hooks_path() -> PathBuf {
    std::env::temp_dir().join("flashnote-disabled-git-hooks")
}

/// 列出工作区里的 Markdown 路径（相对仓库根），用于检查 filter 属性。
/// 跳过符号链接/重解析点，避免顺着链接读到笔记目录外。
fn markdown_names(dir: &Path) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(current) = pending.pop() {
        let entries =
            fs::read_dir(&current).map_err(|error| format!("无法读取笔记目录：{error}"))?;
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_dir() {
                // 不进入仓库内部目录：没有笔记，还会拖慢每次保存。
                if path.file_name().and_then(|name| name.to_str()) != Some(".git")
                    && !crate::files::is_reparse_point(&path)
                {
                    pending.push(path);
                }
                continue;
            }
            if !meta.file_type().is_file() {
                continue;
            }
            if path.extension().and_then(|value| value.to_str()) != Some("md") {
                continue;
            }
            let relative = path
                .strip_prefix(dir)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            names.push(relative);
        }
    }
    names.sort();
    Ok(names)
}

fn has_external_filter(dir: &Path, names: &[String]) -> Result<bool, String> {
    if names.is_empty() {
        return Ok(false);
    }
    // 路径走标准输入：笔记多了也不会超过 Windows 32K 命令行上限
    // （约 2,200 个日期文件就会撞上）。
    let mut input = Vec::with_capacity(names.iter().map(|name| name.len() + 1).sum());
    for name in names {
        input.extend_from_slice(name.as_bytes());
        input.push(0);
    }
    let out = run_with_stdin(
        Some(dir),
        &["check-attr", "-z", "--stdin", "filter"],
        &input,
    )?;
    if !out.status.success() {
        return Err(format!("检查 Git filter 失败：{}", stderr(&out)));
    }
    let parts: Vec<&[u8]> = out.stdout.split(|byte| *byte == 0).collect();
    for chunk in parts.chunks(3) {
        if chunk.len() == 3 && String::from_utf8_lossy(chunk[2]) != "unspecified" {
            return Ok(true);
        }
    }
    Ok(false)
}

/// 保存成功后调度一次提交；未开启或目录不是仓库时静默跳过。
pub(crate) fn schedule(app: &AppHandle) {
    let Some(dir) = enabled_notes_dir(app) else {
        return;
    };
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let result = commit(&dir);
        let now = chrono::Local::now().format("%Y-%m-%d %H:%M").to_string();
        let state = app.state::<AppState>();
        let mut last = state
            .git
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        record_commit(&mut last, &result, &now);
        if let Err(error) = &result {
            // 版本历史失败不该打扰正在记笔记的人，只留日志；设置页会读取状态。
            log::warn!("自动提交失败：{error}");
        }
    });
}

fn record_commit(last: &mut GitCommitState, result: &Result<bool, String>, now: &str) {
    match result {
        Ok(changed) => {
            // 这次 git 操作成功了，之前偶发的错误不再展示。
            last.last_error = None;
            if *changed {
                last.last_success = Some(now.to_string());
            }
        }
        Err(error) => last.last_error = Some(error.clone()),
    }
}

fn enabled_notes_dir(app: &AppHandle) -> Option<PathBuf> {
    let state = app.state::<AppState>();
    let settings = state
        .settings
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    (settings.git_backup && !settings.notes_dir.trim().is_empty())
        .then(|| PathBuf::from(settings.notes_dir))
}

fn has_identity(dir: &Path) -> bool {
    // 有些安装器会把 user.name 设成空字符串：exit 0 且输出只有一个换行，
    // 只判 is_empty 会误以为身份可用，之后每次提交都报 empty ident name。
    let read = |key: &str| {
        run(Some(dir), &["config", key])
            .map(|out| {
                out.status.success() && !String::from_utf8_lossy(&out.stdout).trim().is_empty()
            })
            .unwrap_or(false)
    };
    read("user.name") && read("user.email")
}

fn run(dir: Option<&Path>, args: &[&str]) -> Result<Output, String> {
    run_with_env(dir, args, &[])
}

fn git_command(dir: Option<&Path>, envs: &[(&str, String)]) -> Command {
    let mut command = Command::new("git");
    if dir.is_some() {
        // 笔记目录可能是共享盘/NAS：仓库里的 hooks、fsmonitor 和签名配置
        // 都以用户权限执行，自动提交一律不信任它们。
        let hooks = format!("core.hooksPath={}", disabled_hooks_path().to_string_lossy());
        command.args([
            "-c",
            hooks.as_str(),
            "-c",
            "core.fsmonitor=false",
            "-c",
            "commit.gpgsign=false",
        ]);
    }
    for (key, value) in envs {
        command.env(key, value);
    }
    if let Some(dir) = dir {
        command.current_dir(dir);
    }
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);
    command
}

fn run_with_env(
    dir: Option<&Path>,
    args: &[&str],
    envs: &[(&str, String)],
) -> Result<Output, String> {
    git_command(dir, envs)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| format!("无法运行 git：{error}"))
}

/// 从标准输入喂路径，避开命令行长度上限。
///
/// 必须在写 stdin 的同时读 stdout：`check-attr` 会边读边输出，输出管道填满后
/// git 停止读 stdin，而调用方还在写，双方互相等待，大笔记库会直接死锁。
fn run_with_stdin(dir: Option<&Path>, args: &[&str], input: &[u8]) -> Result<Output, String> {
    let mut child = git_command(dir, &[])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("无法运行 git：{error}"))?;
    let mut stdin = child.stdin.take();
    let (write_result, output) = std::thread::scope(|scope| {
        let writer = scope.spawn(move || -> Result<(), String> {
            if let Some(stdin) = stdin.as_mut() {
                stdin
                    .write_all(input)
                    .map_err(|error| format!("向 git 写入路径失败：{error}"))?;
            }
            Ok(())
        });
        let output = child
            .wait_with_output()
            .map_err(|error| format!("等待 git 失败：{error}"));
        let write_result = writer
            .join()
            .unwrap_or_else(|_| Err("向 git 写入路径的线程异常退出".to_string()));
        (write_result, output)
    });
    if let Err(err) = write_result {
        // git 提前失败时 stdin 会断开，真正的错误在 stderr 里，交给调用方；
        // 但如果 git 报成功、路径却没写完，这个成功不能信。
        if output.as_ref().is_ok_and(|out| out.status.success()) {
            return Err(err);
        }
    }
    output
}

/// git 的报错主要在 stderr；有些版本也会写 stdout。
fn stderr(out: &Output) -> String {
    let text = String::from_utf8_lossy(&out.stderr);
    let text = text.trim();
    if text.is_empty() {
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    } else {
        text.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("flashnote-git-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn gitfile_is_not_treated_as_a_repository() {
        let dir = temp_dir("gitfile");
        fs::write(dir.join(".git"), "gitdir: C:/elsewhere/.git\n").unwrap();
        assert!(!is_repo(&dir));
        assert!(init(&dir).is_err());
    }

    #[test]
    fn commondir_git_directory_is_not_treated_as_a_repository() {
        let dir = temp_dir("commondir");
        fs::create_dir_all(dir.join(".git")).unwrap();
        fs::write(dir.join(".git").join("commondir"), "../elsewhere").unwrap();
        assert!(!is_repo(&dir));
        assert!(init(&dir).is_err());
    }

    #[test]
    fn init_creates_a_repo_only_once() {
        if !available() {
            return; // 没装 git 的环境跳过
        }
        let dir = temp_dir("init");
        assert!(!is_repo(&dir));
        init(&dir).unwrap();
        assert!(is_repo(&dir));
        // 重复初始化是幂等的
        init(&dir).unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn commits_markdown_and_skips_backups_and_empty_runs() {
        if !available() {
            return;
        }
        let dir = temp_dir("commit");
        init(&dir).unwrap();
        fs::write(dir.join("2026-10-31.md"), "- 10:00 记一笔 #工作\n").unwrap();
        fs::write(dir.join("2026-10-31.md.bak-20261031100000"), "backup").unwrap();

        assert!(commit(&dir).unwrap(), "首次提交应产生记录");
        assert!(!commit(&dir).unwrap(), "没有变化时不应产生空提交");

        let tree = run(Some(&dir), &["ls-tree", "-r", "--name-only", "HEAD"]).unwrap();
        let files = String::from_utf8_lossy(&tree.stdout);
        assert!(files.contains("2026-10-31.md"));
        assert!(!files.contains(".bak-"), "备份文件不该进历史");

        fs::write(dir.join("2026-10-31.md"), "- 11:00 又记一笔\n").unwrap();
        assert!(commit(&dir).unwrap(), "内容变化后应再次提交");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_commit_handles_deleting_the_last_markdown_file() {
        if !available() {
            return;
        }
        let dir = temp_dir("last-delete");
        init(&dir).unwrap();
        let note = dir.join("2026-10-01.md");
        fs::write(&note, "v1\n").unwrap();
        assert!(commit(&dir).unwrap());
        fs::remove_file(&note).unwrap();
        assert!(commit(&dir).unwrap());
        let status = run(Some(&dir), &["status", "--porcelain"]).unwrap();
        assert!(status.stdout.is_empty());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn automatic_commit_does_not_stage_a_revert_of_the_note() {
        if !available() {
            return;
        }
        let dir = temp_dir("staged-other");
        init(&dir).unwrap();
        let note = dir.join("2026-10-01.md");
        fs::write(&note, "v1\n").unwrap();
        assert!(commit(&dir).unwrap());
        fs::write(dir.join("todo.txt"), "manual\n").unwrap();
        assert!(run(Some(&dir), &["add", "--", "todo.txt"])
            .unwrap()
            .status
            .success());
        fs::write(&note, "v2\n").unwrap();
        assert!(commit(&dir).unwrap());
        let staged = run(Some(&dir), &["diff", "--cached", "--name-only"]).unwrap();
        assert_eq!(String::from_utf8_lossy(&staged.stdout).trim(), "todo.txt");
        let version = run(Some(&dir), &["show", "HEAD:2026-10-01.md"]).unwrap();
        assert_eq!(version.stdout, b"v2\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn commit_does_not_sweep_user_staged_files() {
        if !available() {
            return;
        }
        let dir = temp_dir("stage");
        init(&dir).unwrap();
        fs::write(dir.join("2026-10-31.md"), "note").unwrap();
        fs::write(dir.join("secret.txt"), "do not commit me").unwrap();

        // 用户自己把非 Markdown 文件放进暂存区
        run(Some(&dir), &["add", "--", "secret.txt"]).unwrap();

        assert!(commit(&dir).unwrap());
        let tree = run(Some(&dir), &["ls-tree", "-r", "--name-only", "HEAD"]).unwrap();
        let files = String::from_utf8_lossy(&tree.stdout);
        assert!(files.contains("2026-10-31.md"));
        assert!(
            !files.contains("secret.txt"),
            "不该把用户暂存的文件卷进笔记提交"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn commit_leaves_a_dirty_user_index_alone() {
        if !available() {
            return;
        }
        let dir = temp_dir("private-index");
        init(&dir).unwrap();
        fs::write(dir.join("2026-11-01.md"), "note\n").unwrap();
        // 模拟用户自己把文件放进暂存区
        run(Some(&dir), &["add", "--", "2026-11-01.md"]).unwrap();
        let before = run(Some(&dir), &["ls-files", "-s"]).unwrap().stdout;

        fs::write(dir.join("2026-11-01.md"), "new working copy\n").unwrap();
        assert!(commit(&dir).unwrap_err().contains("手动暂存"));
        assert!(!dir.join(".git/index.lock").exists());
        assert!(!run(Some(&dir), &["rev-parse", "--verify", "HEAD"])
            .unwrap()
            .status
            .success());

        let after = run(Some(&dir), &["ls-files", "-s"]).unwrap().stdout;
        assert_eq!(before, after, "自动提交不应改写用户索引");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn commit_keeps_status_clean_when_index_was_clean() {
        if !available() {
            return;
        }
        let dir = temp_dir("clean-index");
        init(&dir).unwrap();
        fs::write(dir.join("2026-11-01.md"), "note\n").unwrap();

        assert!(commit(&dir).unwrap());

        let status = run(Some(&dir), &["status", "--porcelain"]).unwrap();
        assert!(
            status.stdout.is_empty(),
            "提交后工作区应保持干净：{}",
            String::from_utf8_lossy(&status.stdout)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn commit_refuses_external_markdown_filter() {
        if !available() {
            return;
        }
        let dir = temp_dir("filter");
        init(&dir).unwrap();
        fs::write(dir.join("2026-11-01.md"), "note\n").unwrap();
        fs::write(dir.join(".gitattributes"), "*.md filter=evil\n").unwrap();

        let error = commit(&dir).unwrap_err();
        assert!(error.contains("filter"), "{error}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn commit_result_is_recorded_and_cleared() {
        let mut last = GitCommitState::default();
        record_commit(&mut last, &Err("index.lock 已存在".to_string()), "10:00");
        assert_eq!(last.last_error.as_deref(), Some("index.lock 已存在"));
        assert!(last.last_success.is_none());

        record_commit(&mut last, &Ok(true), "10:05");
        assert!(last.last_error.is_none());
        assert_eq!(last.last_success.as_deref(), Some("10:05"));

        record_commit(&mut last, &Ok(false), "10:10");
        assert!(last.last_error.is_none());
        assert_eq!(
            last.last_success.as_deref(),
            Some("10:05"),
            "没有产生提交时不要刷新成功时间"
        );
    }

    #[test]
    fn commit_outside_a_repo_is_an_error() {
        let dir = temp_dir("norepo");
        assert!(commit(&dir).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
