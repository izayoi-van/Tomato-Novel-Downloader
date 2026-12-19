//! Persist normalized text sources and only the books selected for download.
//! Transient search results are bounded and never written into the library.
use super::{Book, Source, http, rules};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    fs,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex, OnceLock},
};

const MAX_IMPORT: usize = 8 * 1024 * 1024;
const MAX_SOURCES: usize = 3000;
const MAX_RECENT: usize = 3000;

static DATA_DIR: OnceLock<PathBuf> = OnceLock::new();
static STATE: LazyLock<Mutex<Store>> = LazyLock::new(|| Mutex::new(Store::default()));

pub(crate) fn init(dir: &Path) {
    let _ = DATA_DIR.set(dir.to_owned());
}

#[derive(Default, Serialize, Deserialize)]
struct Library {
    sources: Vec<Source>,
    books: HashMap<String, Book>,
}

#[derive(Default)]
struct Store {
    library: Option<Library>,
    recent: VecDeque<Book>,
}

fn path() -> PathBuf {
    DATA_DIR
        .get()
        .cloned()
        .unwrap_or_else(|| ".".into())
        .join("book-sources.json")
}

fn with_store<T>(op: impl FnOnce(&mut Store) -> Result<T>) -> Result<T> {
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if state.library.is_none() {
        state.library = Some(match fs::read(path()) {
            Ok(bytes) => {
                serde_json::from_slice(&bytes).context("book-sources.json 损坏，请先备份并修复")?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Library::default(),
            Err(e) => return Err(e.into()),
        });
    }
    op(&mut state)
}

impl Store {
    fn library(&self) -> &Library {
        self.library.as_ref().unwrap()
    }

    fn save<T>(&mut self, op: impl FnOnce(&mut Library) -> Result<T>) -> Result<T> {
        let library = self.library.as_mut().unwrap();
        let result = (|| {
            let result = op(library)?;
            let dest = path();
            let dir = dest.parent().unwrap_or(Path::new("."));
            fs::create_dir_all(dir)?;
            let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
            serde_json::to_writer(&mut tmp, library)?;
            tmp.as_file_mut().sync_all()?;
            tmp.persist(dest).context("无法写入书源库")?;
            Ok(result)
        })();
        if result.is_err() {
            self.library = None;
        }
        result
    }
}

fn string(v: &Value, key: &str) -> String {
    v[key].as_str().unwrap_or_default().trim().to_owned()
}

fn group(v: &Value, key: &str) -> Result<Value> {
    match &v[key] {
        Value::Null => Ok(Value::Null),
        Value::Object(_) => Ok(v[key].clone()),
        Value::String(s) if s.trim().is_empty() => Ok(Value::Null),
        Value::String(s) => {
            serde_json::from_str(s).with_context(|| format!("{key} 不是有效 JSON 对象"))
        }
        _ => bail!("{key} 格式错误"),
    }
}

fn parse(value: &Value) -> Result<Source> {
    let name = string(value, "bookSourceName");
    ensure!(
        !name.is_empty() && name.chars().count() <= 120,
        "需要有效的 bookSourceName"
    );
    ensure!(
        matches!(&value["bookSourceType"], Value::Null)
            || value["bookSourceType"] == 0
            || value["bookSourceType"] == "0",
        "仅支持文字书源"
    );
    let raw = string(value, "bookSourceUrl");
    ensure!(
        raw.starts_with("https://") || raw.starts_with("http://"),
        "bookSourceUrl 须为 HTTP(S) 地址"
    );
    let url = http::resolve(&raw, &raw)?;
    let header = if value["header"].is_object() {
        value["header"].to_string()
    } else {
        string(value, "header")
    };
    let search_url = string(value, "searchUrl");
    http::validate_request(&search_url, &header)?;
    let search = group(value, "ruleSearch")?;
    let detail = group(value, "ruleBookInfo")?;
    let toc = group(value, "ruleToc")?;
    let content = group(value, "ruleContent")?;
    let mut fields = HashMap::new();
    for (object, key, alias, required) in [
        (&search, "bookList", "bookList", !search_url.is_empty()),
        (&search, "name", "name", !search_url.is_empty()),
        (&search, "author", "author", false),
        (&search, "bookUrl", "bookUrl", false),
        (&detail, "init", "init", false),
        (&detail, "name", "detailName", false),
        (&detail, "author", "detailAuthor", false),
        (&detail, "intro", "intro", false),
        (&detail, "tocUrl", "tocUrl", false),
        (&toc, "chapterList", "chapterList", true),
        (&toc, "chapterName", "chapterName", true),
        (&toc, "chapterUrl", "chapterUrl", true),
        (&toc, "nextTocUrl", "nextTocUrl", false),
        (&toc, "isVolume", "isVolume", false),
        (&content, "content", "content", true),
        (&content, "nextContentUrl", "nextContentUrl", false),
        (&content, "replaceRegex", "replaceRegex", false),
    ] {
        let mut rule = string(object, key);
        ensure!(!required || !rule.is_empty(), "缺少规则 {key}");
        if !rule.is_empty() {
            if key == "replaceRegex" && !rule.starts_with("##") {
                rule.insert_str(0, "##");
            }
            let validation = if key == "chapterUrl" {
                rules::validate_chapter_url(&rule)
            } else {
                rules::validate(&rule)
            };
            validation.map_err(|e| anyhow::anyhow!("{key}：{e}"))?;
            fields.insert(alias.to_string(), rule);
        }
    }
    Ok(Source {
        id: super::id(&url),
        name,
        url,
        header,
        search_url,
        fields,
        group: string(value, "bookSourceGroup").chars().take(120).collect(),
        enabled: value["enabled"].as_bool().unwrap_or(true),
        interval_ms: interval(&string(value, "concurrentRate"))?,
    })
}

fn interval(rule: &str) -> Result<u64> {
    let ms = if rule.is_empty() {
        0
    } else if let Some((count, span)) = rule.split_once('/') {
        let count = count
            .trim()
            .parse::<u64>()
            .context("concurrentRate 次数无效")?;
        ensure!(count > 0, "concurrentRate 次数须为正整数");
        span.trim()
            .parse::<u64>()
            .context("concurrentRate 时长无效")?
            .div_ceil(count)
    } else {
        rule.parse::<u64>()
            .context("concurrentRate 仅支持毫秒数或次数/毫秒数")?
    };
    ensure!(ms <= 60_000, "访问间隔超过 60 秒");
    Ok(ms.max(350))
}

pub(crate) fn list() -> Result<Value> {
    with_store(|s| {
        let items: Vec<_> = s
            .library()
            .sources
            .iter()
            .map(|v| {
                json!({
                    "id":v.id,"name":v.name,"url":v.url,"group":v.group,"enabled":v.enabled,
                    "searchable": !v.search_url.is_empty()
                })
            })
            .collect();
        Ok(
            json!({"items":items, "official_search":cfg!(feature="official-api") || crate::download::official_bridge::available()}),
        )
    })
}

pub(crate) fn manage(id: &str, action: &str) -> Result<Value> {
    with_store(|s| {
        s.save(|db| {
            let pos = db
                .sources
                .iter()
                .position(|v| v.id == id)
                .context("书源不存在")?;
            match action {
                "enable" => db.sources[pos].enabled = true,
                "disable" => db.sources[pos].enabled = false,
                "delete" => {
                    db.sources.remove(pos);
                    // Keep downloaded book references for resume after the same source is re-imported.
                }
                _ => bail!("未知书源操作"),
            }
            Ok(())
        })?;
        if action == "delete" {
            s.recent.retain(|b| b.source != id);
        }
        Ok(json!({"ok":true}))
    })
}

pub(crate) fn import(input: &str) -> Result<Value> {
    ensure!(input.len() <= MAX_IMPORT, "单次导入最多 8 MiB");
    let raw: Value = serde_json::from_str(input.trim().trim_start_matches('\u{feff}'))
        .context("请导入阅读 3.x 书源 JSON 对象或数组")?;
    let entries = match raw {
        Value::Array(v) => v,
        Value::Object(_) => vec![raw],
        _ => bail!("书源 JSON 须为对象或数组"),
    };
    ensure!(
        !entries.is_empty() && entries.len() <= MAX_SOURCES,
        "请每次导入 1–3000 个书源"
    );
    let mut errors = Vec::new();
    let mut accepted = Vec::new();
    let mut skipped = 0;
    for (i, v) in entries.iter().enumerate() {
        match parse(v) {
            Ok(s) => accepted.push(s),
            Err(e) => {
                skipped += 1;
                if errors.len() < 30 {
                    let name: String = string(v, "bookSourceName").chars().take(60).collect();
                    errors.push(
                        format!("第 {} 条 {}：{e:#}", i + 1, name)
                            .chars()
                            .take(300)
                            .collect::<String>(),
                    );
                }
            }
        }
    }
    let (added, updated) = if accepted.is_empty() {
        (0, 0)
    } else {
        with_store(|s| {
            s.save(|db| {
                let mut index: HashMap<_, _> = db
                    .sources
                    .iter()
                    .enumerate()
                    .map(|(i, v)| (v.id.clone(), i))
                    .collect();
                let (mut added, mut updated) = (0, 0);
                for src in accepted {
                    if let Some(&i) = index.get(&src.id) {
                        db.sources[i] = src;
                        updated += 1;
                    } else {
                        ensure!(
                            db.sources.len() < MAX_SOURCES,
                            "书源库已满，最多保存 3000 条"
                        );
                        index.insert(src.id.clone(), db.sources.len());
                        db.sources.push(src);
                        added += 1;
                    }
                }
                Ok((added, updated))
            })
        })?
    };
    Ok(json!({"added":added,"updated":updated,"skipped":skipped,"errors":errors}))
}

pub(super) fn enabled(id: &str) -> Result<Vec<Source>> {
    with_store(|s| {
        Ok(s.library()
            .sources
            .iter()
            .filter(|v| v.enabled && (id == "all" || v.id == id))
            .cloned()
            .collect())
    })
}

pub(super) fn remember(books: Vec<Book>) -> Result<()> {
    with_store(|s| {
        s.recent.extend(books);
        while s.recent.len() > MAX_RECENT {
            s.recent.pop_front();
        }
        Ok(())
    })
}

pub(super) fn find(id: &str) -> Result<(Source, Book)> {
    with_store(|s| {
        let db = s.library();
        let book = s
            .recent
            .iter()
            .rev()
            .find(|b| b.id == id)
            .or_else(|| db.books.get(id))
            .context("书籍记录已过期，请重新搜索")?;
        let source = db
            .sources
            .iter()
            .find(|v| v.id == book.source && v.enabled)
            .context("该书源已禁用或删除，请启用或重新导入")?;
        Ok((source.clone(), book.clone()))
    })
}

pub(super) fn persist(book: Book) -> Result<()> {
    with_store(|s| {
        s.save(|db| {
            ensure!(
                db.sources.iter().any(|v| v.id == book.source && v.enabled),
                "书源已停用"
            );
            db.books.insert(book.id.clone(), book);
            Ok(())
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_toc_chapter_url_can_use_book_url() -> Result<()> {
        let source = json!({
            "bookSourceName": "目录变量测试",
            "bookSourceUrl": "https://books.example.org/",
            "ruleToc": {
                "chapterList": "$.rows[*]",
                "chapterName": "$.title",
                "chapterUrl": "{{book.bookUrl}}/{{$.id}}"
            },
            "ruleContent": { "content": "p@text" }
        });
        let parsed = parse(&source)?;
        assert_eq!(parsed.rule("chapterUrl"), "{{book.bookUrl}}/{{$.id}}");
        for (group, key) in [
            ("ruleSearch", "bookUrl"),
            ("ruleBookInfo", "tocUrl"),
            ("ruleToc", "chapterList"),
            ("ruleToc", "chapterName"),
            ("ruleToc", "nextTocUrl"),
            ("ruleContent", "content"),
            ("ruleContent", "replaceRegex"),
        ] {
            let mut invalid = source.clone();
            invalid[group][key] = json!("{{book.bookUrl}}");
            assert!(parse(&invalid).is_err(), "{group}.{key}");
        }
        Ok(())
    }
}
