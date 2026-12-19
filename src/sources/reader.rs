use super::{Source, http, id, rules, shuqi, store};
use crate::book_parser::{book_manager::BookManager, html_utils::escape_html};
use crate::download::downloader::{
    BookMeta, ChapterRef, DownloadPlan, DownloadResult, ProgressReporter,
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

fn text(s: &str, limit: usize) -> String {
    s.chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .take(limit)
        .collect::<String>()
        .trim()
        .to_string()
}

fn first(value: String, fallback: &str, limit: usize) -> String {
    text(
        if value.trim().is_empty() {
            fallback
        } else {
            &value
        },
        limit,
    )
}

fn next_link(source: &Source, body: &str, field: &str, base: &str) -> Result<Option<String>> {
    let href = source.field(body, field)?;
    let href = href.trim();
    if href.is_empty() || href.starts_with('#') || href.starts_with("javascript:") {
        return Ok(None);
    }
    ensure!(!href.contains('\n'), "{field} 匹配了多个链接，请调整书源");
    Ok(Some(http::resolve(base, href)?))
}

pub(crate) fn plan(book_id: &str) -> Result<DownloadPlan> {
    let (src, book) = store::find(book_id)?;
    let shuqi_book = if shuqi::enabled(&src) {
        Some(
            shuqi::book_number(&reqwest::Url::parse(&book.url)?)
                .context("请输入书旗官网作品链接")?,
        )
    } else {
        None
    };
    let (base, body) = src.fetch(&book.url, "", 1).context("获取书籍详情失败")?;
    let initialized;
    let detail = if src.rule("init").is_empty() {
        body.as_str()
    } else {
        initialized = rules::list(&body, src.rule("init"))?
            .into_iter()
            .next()
            .context("详情 init 未匹配")?;
        &initialized
    };
    let mut title = first(src.field(detail, "detailName")?, &book.title, 150);
    if title.is_empty() {
        title = rules::field(&body, "h1.0@text||title.0@text")
            .map(|s| text(&s, 150))
            .unwrap_or_default();
    }
    if title.is_empty() {
        title = format!("{}-{}", src.name, &book_id[4..12]);
    }
    let author = first(src.field(detail, "detailAuthor")?, &book.author, 100);
    let intro = text(&src.field(detail, "intro")?, 5000);
    let toc = next_link(&src, detail, "tocUrl", &base)?;
    let (mut url, mut page) = match toc {
        Some(url) if url != base => src.fetch(&url, "", 1).context("获取目录失败")?,
        _ => (base, body),
    };
    let mut chapters = Vec::new();
    let mut links = HashMap::new();
    let mut seen = HashSet::new();
    let mut total_bytes = 0;
    let rule = src.rule("chapterList");
    let descending = rule.starts_with('-');
    // Reverse once, across the whole directory, including page boundaries.
    let rule = rule.trim_start_matches('-');
    loop {
        if !seen.insert(url.clone()) {
            break;
        }
        ensure!(seen.len() <= 40, "目录超过 40 页，请检查 nextTocUrl");
        let rows = rules::list(&page, rule)?;
        ensure!(
            !rows.is_empty(),
            "目录第 {} 页未匹配 chapterList，请检查书源或页面",
            seen.len()
        );
        for row in rows {
            if shuqi_book.is_some() && !rules::field(&row, "@css:.vip-tag@text")?.is_empty() {
                continue;
            }
            let volume = src.field(&row, "isVolume")?;
            if !matches!(volume.as_str(), "" | "false" | "0" | "null") {
                continue;
            }
            let href = rules::chapter_url(&row, src.rule("chapterUrl"), &book.url)
                .context("解析 chapterUrl 失败")?;
            if href.is_empty() || href.starts_with('#') || href.starts_with("javascript:") {
                continue;
            }
            let link = http::resolve(&url, &href).context("章节链接格式错误")?;
            if let Some(number) = shuqi_book {
                shuqi::chapter_number(&link, number)?;
            }
            let cid = id(&link);
            if links.contains_key(&cid) {
                continue;
            }
            let title = text(&src.field(&row, "chapterName")?, 220);
            if title.is_empty() {
                continue;
            }
            total_bytes += link.len() + title.len();
            ensure!(
                chapters.len() < 30_000 && total_bytes < 16 * 1024 * 1024,
                "目录过大"
            );
            links.insert(cid.clone(), link);
            chapters.push(ChapterRef { id: cid, title });
        }
        let Some(next) = next_link(&src, &page, "nextTocUrl", &url)? else {
            break;
        };
        if seen.contains(&next) {
            break;
        }
        (url, page) = src
            .fetch(&next, "", seen.len() + 1)
            .context("目录翻页失败")?;
    }
    ensure!(
        !chapters.is_empty(),
        "目录没有有效章节，请检查 chapterName 和 chapterUrl"
    );
    if descending {
        chapters.reverse();
    }
    let meta = BookMeta {
        book_name: Some(title),
        author: Some(author),
        description: Some(intro),
        chapter_count: Some(chapters.len()),
        first_chapter_title: chapters.first().map(|c| c.title.clone()),
        last_chapter_title: chapters.last().map(|c| c.title.clone()),
        ..BookMeta::default()
    };
    Ok(DownloadPlan {
        book_id: book_id.to_owned(),
        meta,
        chapters,
        _raw: json!({"source":src.id, "links":links}),
    })
}

fn canceled(cancel: Option<&Arc<AtomicBool>>) -> bool {
    cancel.is_some_and(|c| c.load(Ordering::Relaxed))
}

fn chapter(
    src: &Source,
    start: &str,
    title: &str,
    links: &Value,
    cancel: Option<&Arc<AtomicBool>>,
    reporter: &mut ProgressReporter,
) -> Result<String> {
    let mut seen = HashSet::new();
    let mut url = start.to_owned();
    let mut full = String::new();
    loop {
        ensure!(!canceled(cancel), "用户停止下载");
        if shuqi::enabled(src) {
            super::wait_turn(src);
            full = shuqi::read(start, title, cancel, |seconds| {
                reporter.snapshot.retry_after_seconds = seconds;
                reporter.emit();
            })?;
            break;
        }
        let (base, page) = src.fetch(&url, "", seen.len() + 1)?;
        if !seen.insert(base.clone()) {
            break;
        }
        let raw = src.field(&page, "content")?;
        let content_rule = src.rule("content");
        let returns_text = content_rule.split("##").next().is_some_and(|r| {
            ["@text", "@textNodes", "@ownText"]
                .iter()
                .any(|suffix| r.ends_with(suffix))
        });
        let content = if !returns_text && raw.contains('<') && raw.contains('>') {
            rules::plain_text(&raw)
        } else {
            raw
        };
        ensure!(!content.trim().is_empty(), "正文规则没有匹配到内容");
        full.push_str(&content);
        full.push('\n');
        ensure!(full.len() <= 4 * 1024 * 1024, "单章内容过大");
        let Some(next) = next_link(src, &page, "nextContentUrl", &base)? else {
            break;
        };
        if seen.contains(&next) || links.get(id(&next)).is_some() {
            break;
        }
        ensure!(seen.len() < 16, "单章超过 16 页，请检查 nextContentUrl");
        url = next;
    }
    if !src.rule("replaceRegex").is_empty() {
        full = src.field(&full, "replaceRegex")?;
    }
    let mut xhtml = String::new();
    for line in full.lines().map(str::trim).filter(|s| !s.is_empty()) {
        xhtml.push_str("<p>");
        xhtml.push_str(&escape_html(line));
        xhtml.push_str("</p>\n");
    }
    ensure!(!xhtml.is_empty(), "正文清理后为空");
    Ok(xhtml)
}

pub(crate) fn download(
    manager: &mut BookManager,
    pending: &[ChapterRef],
    raw: Option<&Value>,
    reporter: &mut ProgressReporter,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<DownloadResult> {
    let (src, book) = store::find(&manager.book_id)?;
    store::persist(book)?;
    let links = &raw.context("缺少书源下载计划")?["links"];
    let mut counts = DownloadResult::default();
    reporter.snapshot.group_total = pending.len();
    reporter.snapshot.group_done = 0;
    reporter.snapshot.comment_total = 0;
    reporter.emit();
    let mut failures = 0;
    for ch in pending {
        if canceled(cancel) {
            manager.save_download_status();
            bail!("用户停止下载");
        }
        let url = links[&ch.id]
            .as_str()
            .context("章节地址缺失，请重新加载目录")?;
        match chapter(&src, url, &ch.title, links, cancel, reporter) {
            Ok(content) => {
                failures = 0;
                manager.save_chapter(&ch.id, &ch.title, &content);
                manager.append_downloaded_chapter(&ch.id, &ch.title, &content);
                counts.success += 1;
            }
            Err(e) => {
                manager.save_error_chapter(&ch.id, &ch.title);
                counts.failed += 1;
                failures += 1;
                manager.save_download_status();
                tracing::warn!("书源章节 {} 获取失败：{e:#}", ch.title);
                if canceled(cancel)
                    || shuqi::enabled(&src)
                    || e.is::<http::RateLimited>()
                    || failures >= 3
                    || pending.len() == 1
                {
                    bail!("{} · {}：{e:#}，已保存进度", src.name, ch.title);
                }
            }
        }
        reporter.inc_group();
        reporter.inc_saved();
        if shuqi::enabled(&src) || counts.success.is_multiple_of(20) {
            manager.save_download_status();
        }
    }
    manager.save_download_status();
    if counts.success == 0 && counts.failed > 0 {
        bail!("未获得有效正文，请检查书源规则");
    }
    Ok(counts)
}
