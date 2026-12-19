//! 阅读 3 文本书源的声明式规则子集。规则只读取本次传入的数据，不执行脚本或网络请求。
use std::collections::HashSet;

use anyhow::{Context, Result, anyhow, ensure};
use regex::RegexBuilder;
use scraper::{ElementRef, Html, Selector};
use serde_json::Value;

const MAX_ITEMS: usize = 30_000;
const MAX_BYTES: usize = 12 * 1024 * 1024;

#[derive(Clone, Copy)]
enum Mode<'a> {
    List,
    Field,
    ChapterUrl(&'a str),
}

pub(super) fn list(body: &str, rule: &str) -> Result<Vec<String>> {
    let rule = rule.trim();
    let mut items = evaluate(Some(body), rule.trim_start_matches(['-', '+']), Mode::List)?;
    if rule.starts_with('-') {
        items.reverse();
    }
    Ok(items)
}

pub(super) fn field(body: &str, rule: &str) -> Result<String> {
    Ok(evaluate(Some(body), rule, Mode::Field)?.join("\n"))
}

pub(super) fn chapter_url(body: &str, rule: &str, book_url: &str) -> Result<String> {
    Ok(evaluate(Some(body), rule, Mode::ChapterUrl(book_url))?.join("\n"))
}

pub(super) fn validate_chapter_url(rule: &str) -> Result<()> {
    evaluate(None, rule, Mode::ChapterUrl(""))?;
    Ok(())
}

/// 检查所有分支，包括运行时可能因前一条规则匹配而跳过的备选规则。
pub(super) fn validate(rule: &str) -> Result<()> {
    evaluate(
        None,
        rule.trim().trim_start_matches(['-', '+']),
        Mode::Field,
    )?;
    Ok(())
}

fn evaluate(body: Option<&str>, rule: &str, mode: Mode<'_>) -> Result<Vec<String>> {
    let is_list = matches!(mode, Mode::List);
    let rule = rule.trim();
    if rule.is_empty() {
        return Ok(vec![]);
    }
    ensure!(rule.len() <= 8192, "单条书源规则过长");
    let lower = rule.to_ascii_lowercase();
    ensure!(
        !["@js:", "<js", "javascript:", "@webjs:", "@put:", "@get:"]
            .iter()
            .any(|key| lower.contains(key))
            && !lower.starts_with("js:"),
        "暂不支持 JavaScript、WebView 或变量规则"
    );
    ensure!(
        rule.split_once("##")
            .is_none_or(|(_, tail)| !tail.contains("{{")),
        "正则和替换文本不支持模板变量"
    );
    let mut parts = rule.split("##");
    let query = parts.next().unwrap_or_default().trim();
    let pattern = parts.next().unwrap_or_default();
    let replacement = parts.next().unwrap_or_default();
    let first_only = parts.next().is_some();
    let regex = if pattern.is_empty() {
        None
    } else {
        Some(
            RegexBuilder::new(pattern)
                .size_limit(2 << 20)
                .build()
                .context("无效的替换正则（不支持环视或反向引用）")?,
        )
    };
    let mut results = Vec::new();
    let mut bytes = 0;
    if query.is_empty() {
        if let Some(body) = body {
            results.push(body.to_owned());
        }
    } else if query.contains("{{") {
        ensure!(!is_list, "列表不支持模板");
        let value = template(body, query, mode)?;
        // 未取到行字段时没有有效章节链接，不能让匹配空字符串的正则凭空生成链接。
        if !value.is_empty() || !matches!(mode, Mode::ChapterUrl(_)) {
            results.push(value);
        }
    } else {
        for fallback in split(query, "||")? {
            for expr in split(fallback, "&&")? {
                let values = extract(body, expr.trim(), is_list)?;
                for value in values {
                    if !value.trim().is_empty() {
                        bytes += value.len();
                        ensure!(
                            results.len() < MAX_ITEMS && bytes <= MAX_BYTES,
                            "规则匹配结果过多"
                        );
                        results.push(value);
                    }
                }
            }
            if !results.is_empty() && body.is_some() {
                break;
            }
        }
    }
    if let Some(regex) = regex {
        // 限制替换扩张，以免短规则将大段正文或捕获分组重复展开到任意大小。
        let mut remaining = MAX_BYTES;
        let references = replacement.matches('$').count();
        for value in &mut results {
            let mut out = String::new();
            let mut end = 0;
            for captures in regex.captures_iter(value) {
                let m = captures.get(0).unwrap();
                if !first_only {
                    out.push_str(&value[end..m.start()]);
                }
                ensure!(
                    m.len().saturating_mul(references) <= MAX_BYTES,
                    "正则替换结果过长"
                );
                captures.expand(replacement, &mut out);
                ensure!(out.len() <= remaining, "正则替换结果过长");
                end = m.end();
                if first_only {
                    break;
                }
            }
            if !first_only {
                out.push_str(&value[end..]);
            }
            remaining = remaining
                .checked_sub(out.len())
                .context("正则替换结果过长")?;
            *value = out;
        }
    }
    Ok(results)
}

/// 只允许模板中的声明式取值，例如 /book/{{$.id}}。不解释表达式或嵌套模板。
fn template(body: Option<&str>, mut rule: &str, mode: Mode<'_>) -> Result<String> {
    let mut result = String::new();
    let mut slots = 0;
    while let Some((prefix, rest)) = rule.split_once("{{") {
        let (expr, tail) = rest.split_once("}}").context("书源模板缺少 }}")?;
        let expr = expr.trim();
        slots += 1;
        ensure!(
            slots <= 16 && !expr.contains("{{"),
            "模板变量过多或存在嵌套"
        );
        result.push_str(prefix);
        if expr == "book.bookUrl" {
            let Mode::ChapterUrl(book_url) = mode else {
                anyhow::bail!("仅 ruleToc.chapterUrl 支持 book.bookUrl");
            };
            if body.is_some() && book_url.is_empty() {
                return Ok(String::new());
            }
            // 仅向结果追加原始值，不把网址插入规则、选择器、正则或替换文本。
            result.push_str(book_url);
        } else {
            ensure!(
                expr.starts_with(['$', '@']),
                "仅支持 JSONPath 或 @ 选择器模板，不支持动态表达式"
            );
            let values = evaluate(body, expr, Mode::Field)?;
            if let Some(value) = values.first() {
                result.push_str(value);
            } else if body.is_some() {
                return Ok(String::new());
            }
        }
        ensure!(result.len() <= MAX_BYTES, "模板结果过长");
        rule = tail;
    }
    result.push_str(rule);
    Ok(result)
}

/// 跳过 CSS 属性值、引号及括号内的操作符。
fn split<'a>(rule: &'a str, op: &str) -> Result<Vec<&'a str>> {
    let mut segments = Vec::new();
    let (mut quote, mut escaped, mut depth, mut start) = (None, false, 0, 0);
    for (i, ch) in rule.char_indices() {
        if i < start {
            continue;
        }
        if escaped {
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
        } else if matches!(ch, '\'' | '"') {
            quote = Some(ch);
        } else if matches!(ch, '[' | '(') {
            depth += 1;
            ensure!(depth <= 16, "书源规则嵌套过深");
        } else if matches!(ch, ']' | ')') {
            depth -= 1;
            ensure!(depth >= 0, "书源规则括号不匹配");
        } else if depth == 0 && rule[i..].starts_with(op) {
            ensure!(segments.len() < 32, "书源规则分支或层级过多");
            segments.push(rule[start..i].trim());
            start = i + op.len();
        }
    }
    ensure!(depth == 0 && quote.is_none(), "书源规则括号或引号不匹配");
    segments.push(rule[start..].trim());
    Ok(segments)
}

fn extract(body: Option<&str>, expr: &str, is_list: bool) -> Result<Vec<String>> {
    let lower = expr.to_ascii_lowercase();
    ensure!(!expr.is_empty(), "书源规则包含空分支");
    ensure!(
        !expr.starts_with('/') && !lower.starts_with("@xpath:") && !lower.starts_with("xpath:"),
        "暂不支持 XPath 规则"
    );
    ensure!(
        !expr.starts_with(':') && !lower.starts_with("@regex:") && !expr.contains("%%"),
        "暂不支持正则列表或交错规则"
    );
    if lower.starts_with("@json:") {
        return json(body, expr[6..].trim(), is_list);
    }
    if expr.starts_with('$')
        || (body.is_some_and(|s| s.trim_start().starts_with(['{', '['])) && !expr.contains('@'))
    {
        return json(body, expr, is_list);
    }
    let explicit_css = lower.starts_with("@css:");
    let expr = if explicit_css {
        &expr[5..]
    } else {
        expr.trim_start_matches('@')
    };
    let mut steps = split(expr, "@")?;
    let attr = if !is_list
        && (steps.len() > 1
            || !explicit_css
                && (matches!(
                    expr,
                    "text"
                        | "textNodes"
                        | "ownText"
                        | "html"
                        | "outerHtml"
                        | "innerHtml"
                        | "all"
                        | "href"
                        | "src"
                        | "title"
                        | "alt"
                        | "value"
                        | "content"
                        | "name"
                        | "id"
                        | "class"
                ) || expr.starts_with("data-")))
    {
        steps.pop().unwrap()
    } else {
        "text"
    };
    let source = body.unwrap_or_default();
    let mut doc = parse_html(source);
    if attr == "html" {
        // 阅读的 html 模式会先除去脚本和样式，all 模式保留原始节点。
        let hidden = doc
            .root_element()
            .descendent_elements()
            .filter(|el| matches!(el.value().name(), "script" | "style"))
            .map(|el| el.id())
            .collect::<Vec<_>>();
        for id in hidden {
            if let Some(mut node) = doc.tree.get_mut(id) {
                node.detach();
            }
        }
    }
    let doc_root = doc.root_element();
    // 列表元素以外层 HTML 传入。恢复其根节点，以便直接使用 href、textNodes 或 children。
    let tag = first_tag(source);
    let root = if matches!(tag, "tr" | "td" | "th" | "tbody" | "thead" | "tfoot")
        && let Some(item) = doc_root
            .descendent_elements()
            .find(|el| el.value().name() == tag)
        && item.next_siblings().all(|s| !s.value().is_element())
    {
        item
    } else if let Some(first) = doc_root.child_elements().next()
        && doc_root.child_elements().nth(1).is_none()
        && !doc_root
            .children()
            .any(|node| node.value().as_text().is_some_and(|s| !s.trim().is_empty()))
    {
        first
    } else {
        doc_root
    };
    let mut elements = vec![root];
    for step in steps {
        elements = select(elements, step)?;
    }
    let mut bytes = 0;
    let mut values = Vec::new();
    for el in elements {
        let value = if is_list {
            el.html()
        } else {
            match attr {
                "text" => element_text(el),
                "textNodes" => own_text(el, "\n"),
                "ownText" => own_text(el, " "),
                "html" | "outerHtml" | "all" => el.html(),
                "innerHtml" => el.inner_html(),
                key => el.attr(key).unwrap_or_default().trim().to_owned(),
            }
        };
        bytes += value.len();
        ensure!(bytes <= MAX_BYTES, "规则匹配结果过长");
        values.push(value);
    }
    Ok(values)
}

fn first_tag(body: &str) -> &str {
    body.trim_start()
        .strip_prefix('<')
        .unwrap_or_default()
        .split([' ', '>', '\t', '\n', '\r'])
        .next()
        .unwrap_or_default()
}

fn parse_html(body: &str) -> Html {
    // HTML5 在普通片段上下文中会丢弃独立的表格行与单元格。
    match first_tag(body) {
        "tr" => Html::parse_fragment(&format!("<table><tbody>{body}</tbody></table>")),
        "td" | "th" => {
            Html::parse_fragment(&format!("<table><tbody><tr>{body}</tr></tbody></table>"))
        }
        "tbody" | "thead" | "tfoot" => Html::parse_fragment(&format!("<table>{body}</table>")),
        "html" | "head" | "body" | "!DOCTYPE" | "!doctype" => Html::parse_document(body),
        _ => Html::parse_fragment(body),
    }
}

fn css_selector(css: &str) -> Result<Selector> {
    if let Ok(selector) = Selector::parse(css) {
        return Ok(selector);
    }
    // Jsoup 还允许 meta[property=og:novel:book_name] 这类未加引号的属性值。
    static ATTRIBUTE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"(\[[\w:-]+[~|^$*]?=)([^\s'"\\\]]+)\]"#).unwrap()
    });
    let quoted = ATTRIBUTE.replace_all(css, r#"$1"$2"]"#);
    Selector::parse(&quoted).map_err(|_| anyhow!("无效或不支持的 CSS 选择器：{css}"))
}

fn select<'a>(parents: Vec<ElementRef<'a>>, step: &str) -> Result<Vec<ElementRef<'a>>> {
    let (base, index, exclude, range) = index_suffix(step);
    let (base, contains) = if let Some(value) = base.strip_prefix("text.") {
        ("*", Some(value))
    } else if let Some((selector, arg)) = base
        .strip_suffix(')')
        .and_then(|s| s.split_once(":contains("))
    {
        (selector, Some(arg.trim_matches(['\'', '"'])))
    } else {
        (base, None)
    };
    let css = if let Some(class) = base.strip_prefix("class.") {
        format!(".{class}")
    } else if let Some(id) = base.strip_prefix("id.") {
        format!("#{id}")
    } else {
        base.strip_prefix("tag.").unwrap_or(base).to_owned()
    };
    let selector = if css.is_empty() || css == "children" {
        None
    } else {
        Some(css_selector(&css)?)
    };
    let mut out = Vec::new();
    let mut count = 0;
    for parent in parents {
        let mut matches = Vec::new();
        if let Some(ref sel) = selector {
            if sel.matches(&parent) {
                matches.push(parent);
            }
            matches.extend(parent.select(sel).take(MAX_ITEMS + 1));
        } else {
            matches.extend(parent.child_elements().take(MAX_ITEMS + 1));
        }
        count += matches.len();
        ensure!(count <= MAX_ITEMS, "选择器匹配元素过多");
        if let Some(text) = contains {
            matches.retain(|el| own_text(*el, " ").contains(text));
        }
        if let Some(spec) = index {
            let selected = indices(spec, matches.len(), range)?;
            if exclude {
                let omit: HashSet<_> = selected.into_iter().collect();
                out.extend(
                    matches
                        .into_iter()
                        .enumerate()
                        .filter_map(|(i, el)| (!omit.contains(&i)).then_some(el)),
                );
            } else {
                out.extend(selected.into_iter().map(|i| matches[i]));
            }
        } else {
            out.extend(matches);
        }
    }
    Ok(out)
}

// 旧格式 .0:2 / !0:2 表示多个单独索引。方括号里的 [0:2] 表示闭区间。
fn index_suffix(step: &str) -> (&str, Option<&str>, bool, bool) {
    if let Some((base, suffix)) = step.strip_suffix(']').and_then(|s| s.rsplit_once('[')) {
        let spec = suffix.trim_start_matches('!');
        if spec
            .chars()
            .all(|c| c.is_ascii_digit() || "-:, ".contains(c))
        {
            return (base, Some(spec), suffix.starts_with('!'), true);
        }
    }
    if let Some((base, spec)) = step.rsplit_once(['.', '!'])
        && !spec.is_empty()
        && spec.chars().all(|c| c.is_ascii_digit() || "-:".contains(c))
    {
        return (base, Some(spec), step.as_bytes()[base.len()] == b'!', false);
    }
    (step, None, false, false)
}

fn indices(spec: &str, len: usize, range: bool) -> Result<Vec<usize>> {
    let n = len as i64;
    let position = |s: &str, default: i64| -> Result<i64> {
        if s.trim().is_empty() {
            return Ok(default);
        }
        let pos: i64 = s.trim().parse().context("无效索引")?;
        Ok(if pos < 0 { n + pos } else { pos })
    };
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for (i, part) in spec.split(if range { ',' } else { ':' }).enumerate() {
        ensure!(i < 64, "索引数量过多");
        let mut parts = part.split(':');
        let start = position(parts.next().unwrap(), 0)?;
        let end = match parts.next() {
            Some(s) => position(s, n - 1)?,
            None => start,
        };
        let step = position(parts.next().unwrap_or(""), 1)?.max(1);
        ensure!(parts.next().is_none(), "无效索引区间");
        if n == 0 || start.min(end) >= n || start.max(end) < 0 {
            continue;
        }
        let start = start.clamp(0, n - 1);
        let end = end.clamp(0, n - 1);
        for j in 0..=(end - start).abs() / step {
            let idx = (start + (end - start).signum() * j * step) as usize;
            if seen.insert(idx) {
                result.push(idx);
            }
        }
    }
    Ok(result)
}

fn own_text(el: ElementRef<'_>, separator: &str) -> String {
    el.children()
        .filter_map(|node| node.value().as_text().map(|s| s.trim()))
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(separator)
}

pub(super) fn plain_text(body: &str) -> String {
    element_text(parse_html(body).root_element())
}

fn element_text(el: ElementRef<'_>) -> String {
    fn append(el: ElementRef<'_>, out: &mut String, depth: usize) {
        let name = el.value().name();
        if depth > 128 || matches!(name, "script" | "style" | "noscript" | "template" | "head") {
            return;
        }
        let block = matches!(
            name,
            "p" | "br"
                | "dd"
                | "dt"
                | "dl"
                | "div"
                | "li"
                | "section"
                | "tr"
                | "article"
                | "h1"
                | "h2"
                | "h3"
                | "h4"
                | "h5"
                | "h6"
                | "blockquote"
        );
        if block {
            out.push('\n');
        }
        for node in el.children() {
            if let Some(text) = node.value().as_text() {
                out.push_str(text);
            } else if let Some(child) = ElementRef::wrap(node) {
                append(child, out, depth + 1);
            }
        }
        if block {
            out.push('\n');
        }
    }
    let mut text = String::new();
    append(el, &mut text, 0);
    text.lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// 支持 $.key、['key']、[n]、[*]，结尾的数组自动展开一层。
fn json(body: Option<&str>, path: &str, is_list: bool) -> Result<Vec<String>> {
    let value: Value = serde_json::from_str(body.unwrap_or("null")).context("书源响应不是 JSON")?;
    let mut values = vec![&value];
    let mut rest = path.strip_prefix('$').unwrap_or(path);
    while !rest.is_empty() {
        let bracket = rest.starts_with('[');
        let token = if bracket {
            let (key, suffix) = rest[1..].split_once(']').context("JSONPath 缺少 ]")?;
            rest = suffix;
            key.trim()
        } else {
            rest = rest.strip_prefix('.').unwrap_or(rest);
            let n = rest.find(['.', '[']).unwrap_or(rest.len());
            let key = &rest[..n];
            rest = &rest[n..];
            key
        };
        ensure!(!token.is_empty(), "不支持空键或递归 JSONPath");
        let mut next = Vec::new();
        if token == "*" {
            for item in values {
                match item {
                    Value::Array(items) => next.extend(items.iter()),
                    Value::Object(items) => next.extend(items.values()),
                    _ => {}
                }
            }
        } else if bracket && !token.starts_with(['\'', '"']) {
            let i: i64 = token.parse().context("JSONPath 仅支持键名、下标及通配符")?;
            for item in values.into_iter().filter_map(Value::as_array) {
                let index = if i < 0 { i + item.len() as i64 } else { i };
                if let Some(v) = item.get(index as usize) {
                    next.push(v);
                }
            }
        } else {
            ensure!(
                bracket || !token.contains(['(', ')', '?', ']']),
                "不支持 JSONPath 表达式"
            );
            let key = token.trim_matches(['\'', '"']);
            next.extend(values.into_iter().filter_map(|item| item.get(key)));
        }
        ensure!(next.len() <= MAX_ITEMS, "JSONPath 匹配结果过多");
        values = next;
    }
    let mut out = Vec::new();
    for item in values {
        let items = item
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(std::slice::from_ref(item));
        for v in items.iter().filter(|v| !v.is_null()) {
            ensure!(out.len() < MAX_ITEMS, "JSONPath 匹配结果过多");
            match v {
                Value::String(s) if !is_list => out.push(s.clone()),
                _ => out.push(v.to_string()),
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROWS: &str = r#"<ul class="books">
        <li><a href="/a?x=1&amp;y=2">甲</a><span>作者：一</span></li>
        <li><a href="/b">乙</a><span>作者：二</span></li>
        <li><a href="/c">丙</a><span>作者：三</span></li>
        </ul>"#;

    #[test]
    fn search_and_toc() -> Result<()> {
        let rows = list(ROWS, "@css:.books > li")?;
        assert_eq!(rows.len(), 3);
        assert_eq!(field(&rows[0], "tag.a.0@text")?, "甲");
        assert_eq!(field(&rows[0], "@css:a@href")?, "/a?x=1&y=2");
        assert_eq!(field(&rows[0], "span@text##^作者：")?, "一");
        let chapters = list(ROWS, "-class.books@tag.li!0@tag.a")?;
        assert_eq!(chapters.len(), 2);
        assert_eq!(field(&chapters[0], "text")?, "丙");
        assert_eq!(field(&chapters[1], "href")?, "/b");
        assert_eq!(field(&chapters[0], "tag.a@href")?, "/c");
        Ok(())
    }

    #[test]
    fn indexes_and_fallbacks() -> Result<()> {
        assert_eq!(field(ROWS, "li.-1:0@a@text")?, "丙\n甲");
        assert_eq!(field(ROWS, "li[1:]@a@text")?, "乙\n丙");
        assert_eq!(field(ROWS, "li[-1:0]@a@text")?, "丙\n乙\n甲");
        assert_eq!(field(ROWS, "li[!0,-1]@a@text")?, "乙");
        assert_eq!(field(ROWS, "li.7@text||a.0@text&&a.2@text")?, "甲\n丙");
        assert_eq!(field(ROWS, "li@a.0@text")?, "甲\n乙\n丙");
        assert_eq!(field(ROWS, "a:contains(乙)@href")?, "/b");
        assert_eq!(
            field("<a data-id='a@b||c'>ok</a>", "a[data-id='a@b||c']@text")?,
            "ok"
        );
        assert!(list("<main></main>", "class.missing@tag.a")?.is_empty());
        Ok(())
    }

    #[test]
    fn html_and_text_modes() -> Result<()> {
        let html = "<section id='story'>开头<br>第二行<p>第<b>三</b>行</p><script>bad()</script>结尾</section>";
        assert!(!field(html, "#story@html")?.contains("bad()"));
        assert!(field(html, "#story@all")?.contains("bad()"));
        let meta = "<meta property='og:novel:book_name' content='书名'>";
        assert_eq!(
            field(meta, "meta[property=og:novel:book_name]@content")?,
            "书名"
        );
        assert_eq!(
            field("<tr data-id='123'><td>A</td></tr>", "data-id")?,
            "123"
        );
        assert_eq!(field(html, "id.story@textNodes")?, "开头\n第二行\n结尾");
        assert_eq!(field(html, "#story@ownText")?, "开头 第二行 结尾");
        assert_eq!(field(html, "#story@text")?, "开头\n第二行\n第三行\n结尾");
        assert_eq!(field(html, "p@html")?, "<p>第<b>三</b>行</p>");
        assert_eq!(
            plain_text(&field(html, "@css:section@outerHtml")?),
            "开头\n第二行\n第三行\n结尾"
        );
        assert_eq!(field("<tr><td>甲</td><td>乙</td></tr>", "td.1@text")?, "乙");
        Ok(())
    }

    #[test]
    fn json_and_field_templates() -> Result<()> {
        let json = r#"{"data":{"books":[{"id":23,"name":"甲"},{"id":24,"name":"乙"}]}}"#;
        let books = list(json, "@json:$.data.books[*]")?;
        assert_eq!(books, list(json, "$['data'].books")?);
        assert_eq!(field(&books[0], "$.name")?, "甲");
        assert_eq!(field(&books[0], "/book/{{$.id}}.html")?, "/book/23.html");
        assert_eq!(field(json, "$.data.books[-1].name")?, "乙");
        assert_eq!(field(json, "$.data.books[*].name")?, "甲\n乙");
        assert_eq!(field(json, "$.missing||$.data.books[0].name")?, "甲");
        assert_eq!(field(ROWS, "/x/{{@a.0@text}}")?, "/x/甲");
        assert!(validate("$.books[?(@.id)]").is_err());
        Ok(())
    }

    #[test]
    fn chapter_template_uses_original_book_url_before_regex() -> Result<()> {
        let rule = r"{{book.bookUrl}}|{{$.id}}|{{$.is_vip}}##^https://books\.example\.org/shuku/(\d+)/?\|(\d+)\|0$##https://books.example.org/shuku/$1-$2/###";
        let book = "https://books.example.org/shuku/123/";
        validate_chapter_url(rule)?;
        assert_eq!(
            chapter_url(r#"{"id":42,"is_vip":0}"#, rule, book)?,
            "https://books.example.org/shuku/123-42/"
        );
        assert_eq!(chapter_url(r#"{"id":42,"is_vip":1}"#, rule, book)?, "");
        assert_eq!(chapter_url(r#"{"id":42}"#, rule, book)?, "");
        assert_eq!(
            chapter_url("{}", "{{book.bookUrl}}/{{$.id}}##^$##bad", book)?,
            ""
        );
        assert_eq!(chapter_url("{}", "{{book.bookUrl}}/1", "")?, "");
        assert_eq!(chapter_url(r#"{"id":42}"#, "/c/{{$.id}}", book)?, "/c/42");
        assert_eq!(chapter_url("<a href='/x'>一</a>", "href", book)?, "/x");
        Ok(())
    }

    #[test]
    fn untrusted_book_url_is_literal_text_only() -> Result<()> {
        let book = "https://books.example.org/?k={{$.id}}##^.*##@js:foo||$1&x=+";
        let row = r#"{"id":"42"}"#;
        assert_eq!(
            chapter_url(row, "{{book.bookUrl}}|{{$.id}}", book)?,
            format!("{book}|42")
        );
        assert_eq!(
            chapter_url(
                row,
                r"{{book.bookUrl}}|{{$.id}}##^(.*)\|(\d+)$##$1/$2###",
                book
            )?,
            format!("{book}/42")
        );
        Ok(())
    }

    #[test]
    fn reject_unknown_variables_and_out_of_scope_book_url() {
        let rule = "{{book.bookUrl}}";
        assert!(validate(rule).is_err());
        assert!(field("{}", rule).is_err());
        assert!(list("{}", rule).is_err());
        for bad in [
            "{{book.author}}",
            "{{book.bookURL}}",
            "{{book.bookUrl.slice(1)}}",
            "{{java.get('book')}}",
            "{{book.bookUrl",
            "{{$.id}}{{book.foo}}",
            "{{@a[title='{{book.bookUrl}}']@text}}",
            "$.id##.*##{{book.bookUrl}}",
        ] {
            assert!(validate_chapter_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn regex_replacement_and_first_match() -> Result<()> {
        assert_eq!(
            field("第一章 42 第二章 99", r"##(\d+)##编号$1###")?,
            "编号42"
        );
        assert_eq!(field("<p>A12 B34</p>", r"p@text##\d+##X")?, "AX BX");
        assert_eq!(field("message", r"##(\d+)##$1###")?, "");
        assert!(validate("p@text##[").is_err());
        Ok(())
    }

    #[test]
    fn unsupported_rules_are_rejected() {
        for rule in [
            "@Js:result",
            "<js>foo</js>",
            "p@text||@js:alert(1)",
            "//h1/text()",
            "@xpath://a",
            "{{java.get('key')}}",
            "@get:{page}",
            "p[",
            "a@text||//a",
        ] {
            assert!(validate(rule).is_err(), "{rule}");
        }
    }
}
