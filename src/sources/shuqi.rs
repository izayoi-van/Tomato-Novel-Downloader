//! 书旗官网公开章节。仅允许程序内固定页面，绝不把导入的脚本交给浏览器。
use super::{Source, rules};
use anyhow::{Context, Result, ensure};
use reqwest::Url;
use std::sync::{Arc, atomic::AtomicBool};

const CONTENT: &str = "@css:.js-chapContainer:not(.loading) .chapter-content@text";

pub(super) fn enabled(src: &Source) -> bool {
    src.url == "https://shuqi.com/" && src.rule("content") == CONTENT
}

fn official(url: &Url) -> bool {
    url.scheme() == "https"
        && matches!(url.host_str(), Some("shuqi.com" | "www.shuqi.com"))
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
}

fn number(value: &str) -> Option<u64> {
    if !value.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    value.parse().ok().filter(|n| *n > 0)
}

pub(super) fn book_number(url: &Url) -> Option<u64> {
    if !official(url) {
        return None;
    }
    number(url.path().strip_prefix("/book/")?.strip_suffix(".html")?)
}

fn ids(link: &str) -> Result<(u64, u64)> {
    let u = Url::parse(link)?;
    ensure!(
        official(&u) && u.path() == "/reader" && u.fragment().is_none(),
        "书旗章节地址无效"
    );
    let (mut bid, mut cid) = (None, None);
    for (k, v) in u.query_pairs() {
        let n = number(&v).context("书旗章节编号无效")?;
        match k.as_ref() {
            "bid" if bid.is_none() => bid = Some(n),
            "cid" if cid.is_none() => cid = Some(n),
            _ => anyhow::bail!("书旗章节参数异常"),
        }
    }
    Ok((bid.context("缺少书号")?, cid.context("缺少章节号")?))
}

pub(super) fn chapter_number(link: &str, expected: u64) -> Result<u64> {
    let (bid, cid) = ids(link)?;
    ensure!(bid == expected, "书旗目录与作品书号不符");
    Ok(cid)
}

fn parse(page: &str, title: &str) -> Result<String> {
    let rows = rules::list(
        page,
        "@css:.js-chapContainer:not(.loading) .chapter-content",
    )?;
    for row in rows {
        let heading = rules::field(&row, "@css:h3.chapter-title@text")?;
        if heading.is_empty()
            || heading.split_whitespace().collect::<String>()
                != title.split_whitespace().collect::<String>()
        {
            continue;
        }
        let raw = rules::field(&row, "@css:.chapter-content@text")?;
        let text = raw.trim().strip_prefix(&heading).unwrap_or(&raw).trim();
        ensure!(
            text.chars().count() >= 80
                && ![
                    "正文加载中",
                    "本章为付费章节",
                    "购买本章",
                    "登录后阅读",
                    "订阅本章",
                    "解锁本章"
                ]
                .iter()
                .any(|s| text.contains(s)),
            "书旗未返回完整的公开正文，请检查本章是否可免费阅读"
        );
        return Ok(text.to_owned());
    }
    anyhow::bail!("书旗公开正文未正常加载，或章节标题不符。请稍后重试")
}

#[cfg(windows)]
fn render(bid: u64, cid: u64, title: &str, cancel: Option<&Arc<AtomicBool>>) -> Result<String> {
    use std::{
        env, fs,
        os::windows::process::CommandExt,
        process::{Command, Stdio},
        sync::atomic::Ordering,
        time::{Duration, Instant},
    };
    let browser = env::current_exe()?
        .with_file_name("renderer")
        .join("ShuqiReader.exe");
    ensure!(browser.is_file(), "缺少 renderer 目录中的 ShuqiReader.exe");
    let tmp = tempfile::Builder::new().prefix("tomato-shuqi-").tempdir()?;
    let output = tmp.path().join("chapter.html");
    fs::File::create(&output)?;
    // WinForms 组件由 Windows PowerShell 以普通用户身份启动。命令固定，
    // 路径、标题不拼入命令行，书号和章节号均已验证为正整数。
    let system =
        std::path::PathBuf::from(env::var_os("SystemRoot").context("缺少 Windows 系统目录")?);
    let host = system.join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    const START: &str = r#"
        $ErrorActionPreference = 'Stop'
        $reader = Start-Process -FilePath $env:TOMATO_SHUQI_RENDERER -ArgumentList @($env:TOMATO_SHUQI_BOOK, $env:TOMATO_SHUQI_CHAPTER) -WorkingDirectory (Get-Location).Path -WindowStyle Hidden -PassThru
        $reader.WaitForExit()
        exit $reader.ExitCode
    "#;
    let mut proc = Command::new(host)
        .creation_flags(0x08000000)
        .current_dir(tmp.path())
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            START,
        ])
        .env("TOMATO_SHUQI_RENDERER", browser)
        .env("TOMATO_SHUQI_BOOK", bid.to_string())
        .env("TOMATO_SHUQI_CHAPTER", cid.to_string())
        .env_remove("TOMATO_WEB_PASSWORD")
        .env("TOMATO_SHUQI_TITLE", title)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("启动 Edge 网页渲染失败")?;
    let start = Instant::now();
    let deadline = Duration::from_secs(40);
    let result = (|| -> Result<String> {
        loop {
            ensure!(
                !cancel.is_some_and(|c| c.load(Ordering::Relaxed)),
                "用户停止下载"
            );
            ensure!(start.elapsed() < deadline, "等待书旗官网渲染超时");
            let done = proc.try_wait()?;
            ensure!(
                fs::metadata(&output)?.len() <= 4 * 1024 * 1024,
                "书旗页面过大"
            );
            if let Some(status) = done {
                match status.code() {
                    Some(0) => (),
                    Some(4 | 7) => anyhow::bail!("书旗正文未加载完成，请稍后重试"),
                    Some(5) => anyhow::bail!(
                        "请检查 Microsoft Edge WebView2 运行时与 renderer 文件夹是否完整"
                    ),
                    Some(6) => anyhow::bail!("书旗官网未提供此章节的公开页面"),
                    Some(9) => {
                        let seconds = fs::read_to_string(tmp.path().join("retry-after.txt"))
                            .ok()
                            .and_then(|v| v.trim().parse::<u64>().ok())
                            .unwrap_or(150)
                            .max(30);
                        return Err(RateLimit(seconds).into());
                    }
                    _ => anyhow::bail!("书旗网页渲染失败 {status}"),
                }
                break;
            }
            std::thread::sleep(Duration::from_millis(120));
        }
        fs::read_to_string(output).context("无法读取书旗网页")
    })();
    if result.is_err() {
        let _ = proc.kill();
        let _ = proc.wait();
    }
    result
}

#[cfg(not(windows))]
fn render(_: u64, _: u64, _: &str, _: Option<&Arc<AtomicBool>>) -> Result<String> {
    anyhow::bail!("书旗网页阅读目前仅支持 Windows 版 Edge")
}

#[derive(Debug, thiserror::Error)]
#[error("书旗请求过于频繁（HTTP 429），请在 {0} 秒后再试")]
struct RateLimit(u64);

fn once_after_limit<T>(
    mut request: impl FnMut() -> Result<T>,
    wait: impl FnOnce(u64) -> Result<()>,
) -> Result<T> {
    let err = match request() {
        Ok(v) => return Ok(v),
        Err(e) => e,
    };
    if let Some(limit) = err.downcast_ref::<RateLimit>() {
        if limit.0 <= 300 {
            wait(limit.0)?;
            return request();
        }
    }
    Err(err)
}

pub(super) fn read(
    link: &str,
    title: &str,
    cancel: Option<&Arc<AtomicBool>>,
    mut progress: impl FnMut(u64),
) -> Result<String> {
    use std::{sync::atomic::Ordering, time::Duration};
    let (bid, cid) = ids(link)?;
    let page = once_after_limit(
        || render(bid, cid, title, cancel),
        |seconds| {
            for left in (1..=seconds).rev() {
                progress(left);
                for _ in 0..5 {
                    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                        progress(0);
                        anyhow::bail!("用户停止下载");
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
            progress(0);
            ensure!(
                !cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)),
                "用户停止下载"
            );
            Ok(())
        },
    )?;
    parse(&page, title)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_only_once_on_reader_throttling() {
        let mut count = 0;
        let result = once_after_limit(
            || {
                count += 1;
                if count == 1 {
                    return Err(RateLimit(150).into());
                }
                Ok("正文")
            },
            |s| {
                assert_eq!(s, 150);
                Ok(())
            },
        );
        assert_eq!(result.unwrap(), "正文");
        assert_eq!(count, 2);
        count = 0;
        assert!(
            once_after_limit::<()>(
                || {
                    count += 1;
                    Err(RateLimit(45).into())
                },
                |_| Ok(())
            )
            .is_err()
        );
        assert_eq!(count, 2);
        assert!(once_after_limit::<()>(|| Err(RateLimit(301).into()), |_| panic!()).is_err());
        assert!(once_after_limit::<()>(|| anyhow::bail!("其他错误"), |_| panic!()).is_err());
        count = 0;
        assert!(
            once_after_limit::<()>(
                || {
                    count += 1;
                    Err(RateLimit(60).into())
                },
                |_| anyhow::bail!("取消")
            )
            .is_err()
        );
        assert_eq!(count, 1);
    }

    #[test]
    fn restrict_reader_to_matching_public_site() {
        assert_eq!(
            book_number(&Url::parse("https://shuqi.com/book/8612461.html?spm=foo").unwrap()),
            Some(8612461)
        );
        assert_eq!(
            chapter_number("https://shuqi.com/reader?cid=1&bid=2", 2).unwrap(),
            1
        );
        for url in [
            "http://shuqi.com/reader?bid=2&cid=1",
            "https://shuqi.com.evil.example/reader?bid=2&cid=1",
            "https://shuqi.com/reader?bid=3&cid=1",
            "https://shuqi.com/reader?bid=2&cid=1&cid=2",
            "https://shuqi.com/reader?bid=2&cid=1&next=x",
            "https://shuqi.com/reader?bid=2&cid=0",
        ] {
            assert!(chapter_number(url, 2).is_err());
        }
    }

    #[test]
    fn verify_reader_text_with_expected_heading() {
        let p = "公开正文。".repeat(18);
        let html = format!(
            r#"<div class="js-chapContainer"><div class="chapter-content"><h3 class="chapter-title">第一章</h3><p>{p}</p><p>第二段</p></div><div>不应包含</div></div>"#
        );
        assert_eq!(parse(&html, "第一章").unwrap(), format!("{p}\n第二段"));
        assert!(parse(&html, "第二章").is_err());
        let pair = format!(
            "{html}{}",
            html.replace("第一章", "第二章").replace("第二段", "另段")
        );
        assert_eq!(parse(&pair, "第二章").unwrap(), format!("{p}\n另段"));
        assert!(parse(&html.replace(&p, "正文加载中..."), "第一章").is_err());
        assert!(
            parse(
                &html.replace("js-chapContainer", "js-chapContainer loading"),
                "第一章"
            )
            .is_err()
        );
    }
}
