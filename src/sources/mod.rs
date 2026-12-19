//! Importable declarative text sources. Search and content share one guarded transport.
//! Never pass a remote URL as a cache component, a job identifier, or an EPUB resource.
mod http;
mod reader;
mod rules;
mod shuqi;
mod store;
#[cfg(test)]
mod tests;

pub(crate) use reader::{download, plan};
pub(crate) use store::{import, init, list, manage};

use anyhow::{Context, Result, ensure};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Serialize, Deserialize)]
struct Source {
    id: String,
    name: String,
    url: String,
    group: String,
    enabled: bool,
    header: String,
    search_url: String,
    fields: HashMap<String, String>,
    interval_ms: u64,
}

#[derive(Clone, Serialize, Deserialize)]
struct Book {
    id: String,
    source: String,
    url: String,
    title: String,
    author: String,
}

fn id(s: &str) -> String {
    uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_URL, s.as_bytes())
        .simple()
        .to_string()
}

pub(crate) fn is_id(s: &str) -> bool {
    s.strip_prefix("src_")
        .is_some_and(|t| t.len() == 32 && t.bytes().all(|b| b.is_ascii_hexdigit()))
}

pub(crate) fn import_url(url: &str) -> Result<Value> {
    ensure!(url.starts_with("https://"), "远程导入仅支持 HTTPS");
    let url = http::resolve(url, url)?;
    let (_, text) = http::fetch(&url, &url, "", 1, "")?;
    import(&text)
}

static LAST: LazyLock<Mutex<HashMap<String, Instant>>> = LazyLock::new(Default::default);

fn wait_turn(source: &Source) {
    loop {
        let delay = {
            let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
            let interval = Duration::from_millis(source.interval_ms.clamp(350, 60_000));
            let delay = last
                .get(&source.id)
                .map(|t| interval.saturating_sub(t.elapsed()))
                .unwrap_or_default();
            if delay.is_zero() {
                last.insert(source.id.clone(), Instant::now());
                return;
            }
            delay
        };
        std::thread::sleep(delay);
    }
}

impl Source {
    fn rule(&self, name: &str) -> &str {
        self.fields
            .get(name)
            .map(String::as_str)
            .unwrap_or_default()
    }

    fn field(&self, body: &str, name: &str) -> Result<String> {
        rules::field(body, self.rule(name)).with_context(|| format!("解析 {name} 失败"))
    }

    fn fetch(&self, url: &str, key: &str, page: usize) -> Result<(String, String)> {
        // A reserved, non-routable fixture demonstrates the same selectors and download path offline.
        if self.url == "https://demo.invalid/" {
            return demo(url, key);
        }
        wait_turn(self);
        http::fetch(&self.url, url, key, page, &self.header)
    }

    fn book(&self, url: String, title: String, author: String) -> Book {
        Book {
            id: format!("src_{}", id(&format!("{}:{}", self.id, url))),
            source: self.id.clone(),
            url,
            title: title.trim().chars().take(160).collect(),
            author: author.trim().chars().take(100).collect(),
        }
    }

    fn search(&self, q: &str, direct: bool) -> Result<Vec<Book>> {
        if direct {
            let mut url = http::resolve(&self.url, q)?;
            if shuqi::enabled(self) {
                let book =
                    shuqi::book_number(&Url::parse(&url)?).context("请输入书旗官网作品链接")?;
                url = format!("https://shuqi.com/book/{book}.html");
            }
            return Ok(vec![self.book(url, String::new(), String::new())]);
        }
        ensure!(
            !self.search_url.is_empty(),
            "仅支持书籍链接，请直接粘贴详情页地址"
        );
        let (base, body) = self.fetch(&self.search_url, q, 1)?;
        let mut found = HashSet::new();
        let mut books = Vec::new();
        for row in rules::list(&body, self.rule("bookList"))?
            .into_iter()
            .take(100)
        {
            let title = self.field(&row, "name")?;
            let link = if self.rule("bookUrl").is_empty() {
                base.clone()
            } else {
                self.field(&row, "bookUrl")?
            };
            if title.trim().is_empty() || link.trim().is_empty() {
                continue;
            }
            let Ok(url) = http::resolve(&base, &link) else {
                continue;
            };
            if found.insert(url.clone()) {
                books.push(self.book(url, title, self.field(&row, "author")?));
            }
            if books.len() == 50 {
                break;
            }
        }
        Ok(books)
    }
}

pub(crate) fn search(source: &str, query: &str) -> Result<Value> {
    let q = query.trim();
    ensure!(
        !q.is_empty() && q.len() <= 4096,
        "请输入书名、作者或书籍链接"
    );
    let mut sources = store::enabled(source)?;
    let direct = q.starts_with("http://") || q.starts_with("https://");
    if direct {
        let target = Url::parse(&http::resolve(q, q)?)?;
        if source == "all" {
            sources.retain(|s| {
                Url::parse(&s.url).is_ok_and(|u| u.host_str() == target.host_str())
                    || (shuqi::enabled(s) && shuqi::book_number(&target).is_some())
            });
            ensure!(
                !sources.is_empty(),
                "该域名没有匹配的已启用书源，请导入或手动选择对应书源"
            );
        }
    } else if source == "all" {
        sources.retain(|s| !s.search_url.is_empty());
    }
    ensure!(
        !sources.is_empty(),
        "没有可用书源，请检查启用状态。仅支持链接的书源请粘贴书籍网址"
    );
    let mut items = Vec::new();
    let mut errors = Vec::new();
    if sources.len() > 12 {
        errors.push("本次仅查询前 12 个匹配书源，其他书源请单独选择".to_string());
        sources.truncate(12);
    }
    for group in sources.chunks(4) {
        let results = std::thread::scope(|scope| {
            let handles: Vec<_> = group
                .iter()
                .map(|s| scope.spawn(move || s.search(q, direct)))
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("书源解析异常")))
                })
                .collect::<Vec<_>>()
        });
        for (src, result) in group.iter().zip(results) {
            match result {
                Ok(books) => {
                    for b in &books {
                        let title = if b.title.is_empty() { &b.url } else { &b.title };
                        items.push(json!({"book_id":b.id,"title":title,"author":b.author,"source_name":src.name,"raw":{}}));
                    }
                    store::remember(books)?;
                }
                Err(e) => errors.push(format!("{}：{e:#}", src.name).chars().take(450).collect()),
            }
        }
    }
    Ok(json!({"items":items,"errors":errors}))
}

fn demo(url: &str, key: &str) -> Result<(String, String)> {
    let base = "https://demo.invalid/";
    let path = if url.starts_with("/search?") {
        "/search"
    } else {
        url.strip_prefix("https://demo.invalid")
            .context("离线示例仅支持示例站点")?
    };
    let html = match path {
        "/search" if "夜航小记 纸舟".contains(key) => {
            r#"<article><a href="/book">夜航小记</a><span>纸舟</span></article>"#
        }
        "/search" => "",
        "/book" => {
            r#"<h1>夜航小记</h1><span>纸舟</span><p>一艘小船的三个夜晚。离线书源演示。</p><a class="toc" href="/toc">目录</a>"#
        }
        "/toc" => {
            r#"<ol><li><a href="/1">第一章 离岸</a></li><li><a href="/2">第二章 桥灯</a></li></ol><a class="next" href="/toc2">下一页</a>"#
        }
        "/toc2" => {
            r#"<ol><li><a href="/2">第二章 桥灯</a></li><li><a href="/3">第三章 到家</a></li></ol>"#
        }
        "/1" => {
            r#"<main><p>晚风刚把芦苇吹向东边，爷爷就收起了跳板。</p><p>我把船头的灯拧亮，岸上的家渐渐缩成一粒光。</p></main>"#
        }
        "/2" => {
            r#"<main><p>桥洞里传来两声短笛。爷爷说，那是对面的船在问好。</p></main><a class="next" href="/2b">下一页</a>"#
        }
        "/2b" => r#"<main><p>我也试着吹了一声。水面轻轻一颤，桥灯碎成了金色的鱼鳞。</p></main>"#,
        "/3" => {
            r#"<main><p>回程遇上了雾。我一眼就认出了岸上那粒光。</p><p>妈妈用手挡着风，站在老地方等我们。</p></main>"#
        }
        _ => anyhow::bail!("离线示例中没有该页面"),
    };
    Ok((http::resolve(base, path)?, html.to_string()))
}
