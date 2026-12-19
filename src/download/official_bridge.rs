//! 使用上游发布版的本机 Web 接口。每次调用使用独立的工作目录和会话。
use super::models::{ChapterRef, DownloadResult};
use super::progress::ProgressReporter;
use crate::book_parser::book_manager::BookManager;
use anyhow::{Context, Result, bail, ensure};
use reqwest::blocking::{Client, RequestBuilder};
use reqwest::header::{COOKIE, ORIGIN, SET_COOKIE};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs;
use std::net::TcpListener;
use std::ops::Range;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const EXE: &str = "TomatoNovelDownloader-Win64-v2.5.2.exe";
// GitHub release v2.5.2, asset 861852885.
const SHA256: &str = "0bfbbcfee5e30e0c18f221b3c007fe18e98e037a39b9123dab3f930d394fda31";

fn executable() -> Result<PathBuf> {
    Ok(std::env::current_exe()?
        .with_file_name("upstream")
        .join(EXE))
}

pub(crate) fn available() -> bool {
    cfg!(windows) && executable().is_ok_and(|p| p.is_file())
}

// 部分 Windows 环境仅允许已安装的系统工具读取其他可执行文件。
// 始终验证相同的发布指纹，失败时不启动任何未核验版本。
fn verify_release(exe: &std::path::Path) -> Result<()> {
    let matches = match fs::File::open(exe) {
        Ok(mut file) => {
            let mut hash = Sha256::new();
            std::io::copy(&mut file, &mut hash)?;
            hex::encode(hash.finalize()) == SHA256
        }
        #[cfg(windows)]
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            use std::os::windows::process::CommandExt;
            let system =
                PathBuf::from(std::env::var_os("SystemRoot").context("缺少 Windows 系统目录")?);
            let result = Command::new(system.join(r"System32\certutil.exe"))
                .args(["-hashfile"])
                .arg(exe)
                .arg("SHA256")
                .creation_flags(0x08000000)
                .output()
                .context("Windows 文件校验失败")?;
            result.status.success()
                && String::from_utf8_lossy(&result.stdout)
                    .lines()
                    .any(|line| line.trim().replace(' ', "").eq_ignore_ascii_case(SHA256))
        }
        Err(e) => return Err(e).context("无法打开 upstream 目录中的番茄下载器"),
    };
    ensure!(
        matches,
        "上游下载器校验未通过，请检查 v2.5.2 Windows x64 发布文件"
    );
    Ok(())
}

fn check_cancel(cancel: Option<&Arc<AtomicBool>>) -> Result<()> {
    ensure!(
        !cancel.is_some_and(|v| v.load(Ordering::Relaxed)),
        "用户停止下载"
    );
    Ok(())
}

struct Session {
    child: Child,
    dir: TempDir,
    base: String,
    client: Client,
    cookie: String,
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Session {
    fn start(cancel: Option<&Arc<AtomicBool>>) -> Result<Self> {
        check_cancel(cancel)?;
        let exe = executable()?;
        verify_release(&exe)?;
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(1))
            .timeout(Duration::from_secs(5))
            .build()?;
        let dir = tempfile::tempdir()?;
        let password = uuid::Uuid::new_v4().to_string();
        let addr = TcpListener::bind("127.0.0.1:0")?.local_addr()?;
        let mut cmd = Command::new(exe);
        cmd.current_dir(dir.path())
            .arg("--server")
            .arg("--data-dir")
            .arg(dir.path())
            .env("TOMATO_WEB_ADDR", addr.to_string())
            .env("TOMATO_WEB_PASSWORD", &password)
            .env_remove("TOMATO_WEB_BASE_PATH")
            // 上游在 Cargo 运行模式下跳过启动时的自动热更新，固定已校验的版本。
            .env("CARGO", "cargo")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
        }
        let mut s = Self {
            child: cmd.spawn().context("启动上游番茄下载器失败")?,
            dir,
            base: format!("http://{addr}"),
            client,
            cookie: String::new(),
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            check_cancel(cancel)?;
            ensure!(s.child.try_wait()?.is_none(), "上游番茄下载器意外退出");
            ensure!(Instant::now() < deadline, "上游番茄下载器启动超时");
            let login = s
                .client
                .post(format!("{}/api/login", s.base))
                .header(ORIGIN, &s.base)
                .json(&json!({"password":password}))
                .send();
            match login {
                Err(e) if e.is_connect() => std::thread::sleep(Duration::from_millis(150)),
                result => {
                    let response = result?.error_for_status()?;
                    s.cookie = response
                        .headers()
                        .get_all(SET_COOKIE)
                        .iter()
                        .filter_map(|h| h.to_str().ok()?.split(';').next())
                        .find(|v| v.starts_with("tomato_session="))
                        .context("上游番茄下载器登录失败")?
                        .to_owned();
                    break;
                }
            }
        }
        let status = s
            .get("status")
            .send()?
            .error_for_status()?
            .json::<Value>()?;
        ensure!(
            status["version"] == "2.5.2"
                && status["locked"] == true
                && status["config"]["use_official_api"] == true
                && status["save_dir"].as_str().map(std::path::Path::new) == Some(s.dir.path()),
            "上游番茄下载器版本、模式或保存目录不匹配"
        );
        Ok(s)
    }

    fn get(&self, route: &str) -> RequestBuilder {
        self.client
            .get(format!("{}/api/{route}", self.base))
            .header(COOKIE, &self.cookie)
    }

    fn post(&self, route: &str, body: Value) -> Result<Value> {
        Ok(self
            .client
            .post(format!("{}/api/{route}", self.base))
            .header(COOKIE, &self.cookie)
            .header(ORIGIN, &self.base)
            .json(&body)
            .send()?
            .error_for_status()?
            .json()?)
    }

    fn run(
        &self,
        book_id: &str,
        range: &Range<usize>,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> Result<()> {
        let job = self.post(
            "jobs",
            json!({
                "book_id": book_id, "range_start":range.start+1, "range_end":range.end
            }),
        )?;
        let id = job["id"].as_u64().context("番茄任务 ID 无效")?;
        let deadline = Instant::now() + Duration::from_secs(300);
        loop {
            if check_cancel(cancel).is_err() || Instant::now() >= deadline {
                let _ = self.post(&format!("jobs/{id}/cancel"), json!({}));
                check_cancel(cancel)?;
                bail!("番茄分批下载超时，已保存此前进度");
            }
            let jobs: Value = self
                .get(&format!("jobs?id={id}"))
                .send()?
                .error_for_status()?
                .json()?;
            let job = &jobs["items"][0];
            ensure!(
                job["id"] == id && job["book_id"] == book_id,
                "番茄任务与书号不匹配"
            );
            match job["state"]
                .as_str()
                .unwrap_or("")
                .to_ascii_lowercase()
                .as_str()
            {
                "done" => return Ok(()),
                "failed" | "canceled" => {
                    bail!("{}", job["message"].as_str().unwrap_or("番茄下载未完成"))
                }
                "running" | "queued" => (),
                _ => bail!("番茄任务状态无效"),
            }
            for (field, action) in [
                ("book_name_options", "book_name"),
                ("format_options", "format"),
            ] {
                if job[field].is_array() {
                    self.post(&format!("jobs/{id}/{action}"), json!({"value":null}))?;
                }
            }
            std::thread::sleep(Duration::from_millis(400));
        }
    }
}

pub(crate) fn search(query: &str) -> Result<Value> {
    let s = Session::start(None)?;
    let reply: Value = s
        .get("search")
        .query(&[("q", query)])
        .timeout(Duration::from_secs(40))
        .send()?
        .json()?;
    ensure!(
        reply["items"].is_array(),
        "{}",
        reply["error"].as_str().unwrap_or("番茄搜索失败")
    );
    Ok(reply)
}

// 使用完整目录的下标，不能把用户选择的起始章或断点当作第一章。
fn batches(chosen: &[ChapterRef], pending: &[ChapterRef]) -> Result<Vec<Range<usize>>> {
    let mut ids: HashSet<_> = pending.iter().map(|ch| ch.id.as_str()).collect();
    let mut ranges: Vec<Range<usize>> = Vec::new();
    for (i, ch) in chosen.iter().enumerate() {
        if !ids.remove(ch.id.as_str()) {
            continue;
        }
        match ranges.last_mut() {
            Some(r) if r.end == i && r.len() < 50 => r.end += 1,
            _ => ranges.push(i..i + 1),
        }
    }
    ensure!(ids.is_empty(), "待下载章节不在番茄目录中，请重新预览");
    Ok(ranges)
}

pub(crate) fn download(
    book_id: &str,
    chosen: &[ChapterRef],
    pending: &[ChapterRef],
    manager: &mut BookManager,
    reporter: &mut ProgressReporter,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<DownloadResult> {
    let mut counts = DownloadResult::default();
    if pending.is_empty() {
        return Ok(counts);
    }
    ensure!(
        !book_id.is_empty()
            && book_id.bytes().all(|b| b.is_ascii_digit())
            && book_id == manager.book_id,
        "番茄书号无效"
    );
    let ranges = batches(chosen, pending)?;
    let s = Session::start(cancel)?;
    s.post(
        "config",
        json!({"novel_format":"txt","enable_audiobook":false,"ask_format_after_download":false}),
    )?;
    let path = s.dir.path().join(book_id).join("status.json");
    reporter.snapshot.group_total = ranges.len();
    reporter.snapshot.group_done = 0;
    reporter.snapshot.comment_total = 0;
    reporter.emit();
    for range in ranges {
        check_cancel(cancel)?;
        s.run(book_id, &range, cancel)?;
        let status: Value =
            serde_json::from_slice(&fs::read(&path).context("未找到番茄下载记录")?)?;
        ensure!(status["book_id"] == book_id, "番茄下载记录书号不匹配");
        for ch in &chosen[range] {
            // 书名可能有别名，始终以书号和章节 ID 为准。仅导入正文，忽略其他记录。
            let text = status["downloaded"][ch.id.as_str()][1].as_str();
            if let Some(body) = text.filter(|v| !v.trim().is_empty()) {
                manager.save_chapter(&ch.id, &ch.title, body);
                manager.append_downloaded_chapter(&ch.id, &ch.title, body);
                counts.success += 1;
            } else {
                manager.save_error_chapter(&ch.id, &ch.title);
                counts.failed += 1;
            }
            reporter.inc_saved();
        }
        manager.save_download_status();
        reporter.inc_group();
        ensure!(
            counts.failed == 0,
            "上游未返回所选章节的有效正文，请核对目录后续传"
        );
    }
    Ok(counts)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn gaps_and_ranges_use_the_original_directory() {
        let all: Vec<_> = (0..55)
            .map(|id| ChapterRef {
                id: id.to_string(),
                title: String::new(),
            })
            .collect();
        let pending = [&all[2..4], &all[5..7]].concat();
        assert_eq!(batches(&all, &pending).unwrap(), vec![2..4, 5..7]);
        assert_eq!(batches(&all, &all).unwrap(), vec![0..50, 50..55]);
        assert!(batches(&all[1..], &all).is_err());
    }
}
