//! 阅读文本书源的静态 HTTP 请求。规则来自外部，所有跳转都复用初次请求的校验。

use std::io::Read;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use encoding_rs::{Encoding, GBK, UTF_8};
use regex::Regex;
use reqwest::blocking::Client;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{
    CONTENT_ENCODING, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, LOCATION, RETRY_AFTER,
};
use reqwest::{Url, redirect};
use serde_json::Value;

const MAX_URL: usize = 16 * 1024;
const MAX_RULE: usize = 64 * 1024;
const MAX_RESPONSE: usize = 4 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
const TIMEOUT: Duration = Duration::from_secs(20);

/// 下载器可以用 anyhow::Error::is 识别限流，中断任务，避免不断请求后续章节。
#[derive(Debug, thiserror::Error)]
#[error("书源返回 HTTP 429，请求过于频繁{0}")]
pub(super) struct RateLimited(String);

fn rate_limited(headers: &HeaderMap) -> RateLimited {
    let retry = headers
        .get(RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or("");
    let detail = if let Ok(seconds) = retry.parse::<u64>() {
        format!("，请在 {seconds} 秒后重试（Retry-After）")
    } else if (1..=64).contains(&retry.len())
        && retry
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" ,-:".contains(&b))
    {
        format!("，Retry-After 为 {retry}")
    } else {
        "，请稍后重试".to_owned()
    };
    RateLimited(detail)
}

// 保守排除 IANA 特殊用途网段、过渡地址和云平台内部服务地址。
fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => !matches!(
            v4.octets(),
            [0 | 10 | 127 | 224..=255, ..]
                | [100, 64..=127, ..]
                | [168, 63, 129, 16]
                | [169, 254, ..]
                | [172, 16..=31, ..]
                | [192, 0, 0 | 2, _]
                | [192, 88, 99, _]
                | [192, 168, ..]
                | [198, 18 | 19, ..]
                | [198, 51, 100, _]
                | [203, 0, 113, _]
        ),
        IpAddr::V6(v6) => {
            let [a, b, ..] = v6.segments();
            // 仅允许 2000::/3 的普通全球单播，排除 6to4、文档和协议保留前缀。
            (0x2000..=0x3fff).contains(&a)
                && !matches!(
                    (a, b),
                    (0x2001, 0..=0x1ff | 0xdb8) | (0x2002, _) | (0x3fff, 0..=0x0fff)
                )
        }
    }
}

struct PublicDns;

#[derive(Debug, thiserror::Error)]
enum DnsError {
    #[error("书源域名仅允许解析到公网地址")]
    Blocked,
    #[error(
        "DNS 返回了 198.18.0.0/15 保留地址。仅在确认本机使用可信 Fake-IP 服务后，可设置 TOMATO_SOURCE_FAKE_IP=1 再启动"
    )]
    FakeIp,
}

fn check_dns(ips: &[SocketAddr], allow_fake: bool) -> Result<(), DnsError> {
    if ips.is_empty() {
        return Err(DnsError::Blocked);
    }
    for addr in ips {
        match addr.ip() {
            IpAddr::V4(v4) if matches!(v4.octets(), [198, 18 | 19, ..]) => {
                if !allow_fake {
                    return Err(DnsError::FakeIp);
                }
            }
            ip if !public_ip(ip) => return Err(DnsError::Blocked),
            _ => {}
        }
    }
    Ok(())
}

impl Resolve for PublicDns {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            // 在连接器内解析，直接传递本次已检查的地址，防止校验和连接之间再次解析。
            let ips: Vec<_> = tokio::net::lookup_host((name.as_str(), 0)).await?.collect();
            let allow_fake = std::env::var("TOMATO_SOURCE_FAKE_IP").is_ok_and(|v| v == "1");
            check_dns(&ips, allow_fake)?;
            Ok(Box::new(ips.into_iter()) as Addrs)
        })
    }
}

fn build_client(allow_folded_headers: bool) -> reqwest::Result<Client> {
    Client::builder()
        .no_proxy()
        .dns_resolver(Arc::new(PublicDns))
        .redirect(redirect::Policy::none())
        .http1_allow_obsolete_multiline_headers_in_responses(allow_folded_headers)
        .connect_timeout(Duration::from_secs(8))
        .timeout(TIMEOUT)
        .user_agent("Tomato-Novel-Downloader/BookSource")
        .build()
}

static CLIENT: LazyLock<reqwest::Result<Client>> = LazyLock::new(|| build_client(false));
static QIMAO_CLIENT: LazyLock<reqwest::Result<Client>> = LazyLock::new(|| build_client(true));

// 七猫部分 HTTP/1.1 响应含以空格起始的续行。仅此 HTTPS 来源接受折行，
// 不忽略无效响应头，重定向后也按实际目标重新选择客户端。
fn qimao_origin(url: &Url) -> bool {
    url.scheme() == "https" && url.host_str() == Some("www.qimao.com") && url.port().is_none()
}

fn check_url(url: &Url) -> Result<()> {
    ensure!(url.as_str().len() <= MAX_URL, "书源网址过长");
    ensure!(
        matches!(url.scheme(), "http" | "https") && url.port() != Some(0),
        "书源仅支持 HTTP 或 HTTPS"
    );
    ensure!(
        url.username().is_empty() && url.password().is_none(),
        "网址不能包含凭据"
    );
    let host = url
        .host_str()
        .context("书源缺少域名")?
        .trim_end_matches('.');
    // IP 字面量直接连接，通常不会进入 DNS 解析器。
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
        ensure!(public_ip(ip), "书源仅支持公网地址");
    } else {
        ensure!(
            host.contains('.')
                && ![".localhost", ".local", ".internal", ".lan", ".home.arpa"]
                    .iter()
                    .any(|suffix| host.ends_with(suffix)),
            "书源仅支持公网域名"
        );
    }
    Ok(())
}

fn split_options(rule: &str) -> (&str, Option<&str>) {
    for (i, _) in rule.match_indices(',') {
        let tail = rule[i + 1..].trim_start();
        if tail.starts_with('{') && !tail.starts_with("{{") {
            return (rule[..i].trim(), Some(tail));
        }
    }
    (rule.trim(), None)
}

fn join(base: &str, href: &str) -> Result<Url> {
    let href = href.trim();
    ensure!(
        !href.is_empty() && href.len() <= MAX_URL,
        "书源链接为空或过长"
    );
    ensure!(!href.chars().any(char::is_control), "书源链接含控制符");
    // 解析出来的章节链接和重定向只能是网址，不允许附带请求选项或脚本。
    let lower = href.to_ascii_lowercase();
    ensure!(
        !lower.contains("@js:")
            && !lower.contains("<js")
            && !href.contains("{{")
            && split_options(href).1.is_none(),
        "书源链接不支持脚本或动态请求参数"
    );
    let mut url = Url::parse(href)
        .or_else(|_| Url::parse(base)?.join(href))
        .context("无法解析书源链接")?;
    url.set_fragment(None);
    check_url(&url)?;
    Ok(url)
}

pub(super) fn resolve(base: &str, href: &str) -> Result<String> {
    Ok(join(base, href)?.to_string())
}

// 百分号编码不能先转 UTF-8 再编码，否则 GBK 站点搜不到中文关键词。
fn percent(text: &str, encoding: &'static Encoding) -> Result<String> {
    let (bytes, _, errors) = encoding.encode(text);
    ensure!(!errors, "关键词不能用 {} 编码", encoding.name());
    let mut out = String::new();
    for &byte in bytes.iter() {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
            out.push(byte as char);
        } else {
            use std::fmt::Write;
            write!(out, "%{byte:02X}")?;
        }
    }
    Ok(out)
}

struct Vars<'a> {
    base: &'a str,
    key: &'a str,
    page: usize,
    encoding: &'static Encoding,
}

impl Vars<'_> {
    // 一次替换，关键词本身含有 {{...}} 也不能再作为表达式解析。
    fn expand(&self, mut rule: &str, json: bool) -> Result<String> {
        let lower = rule.to_ascii_lowercase();
        ensure!(
            !lower.contains("@js:") && !lower.contains("<js"),
            "暂不支持 JS 书源"
        );
        let mut out = String::new();
        while let Some((head, suffix)) = rule.split_once("{{") {
            let (name, tail) = suffix.split_once("}}").context("书源变量缺少结束符")?;
            out.push_str(head);
            let value = match name.trim() {
                "page" => self.page.to_string(),
                "key" if json => self.key.to_string(),
                "key" => percent(self.key, self.encoding)?,
                "baseUrl" if tail.starts_with('/') => self.base.trim_end_matches('/').to_string(),
                "baseUrl" => self.base.to_string(),
                _ => bail!("书源请求仅支持 key、page、baseUrl 变量，不能执行脚本"),
            };
            if json {
                let quoted = serde_json::to_string(&value)?;
                out.push_str(&quoted[1..quoted.len() - 1]);
            } else {
                out.push_str(&value);
            }
            ensure!(out.len() <= MAX_RULE, "书源请求参数展开后过长");
            rule = tail;
        }
        out.push_str(rule);
        ensure!(out.len() <= MAX_RULE, "书源请求参数过长");
        Ok(out)
    }

    fn params(&self, rule: &str) -> Result<String> {
        static NON_ASCII: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^\x00-\x7f]+").unwrap());
        let value = self.expand(rule, false)?;
        // 保留书源里已有的分隔符与百分号转义，只转义额外的字面中文和空格。
        let mut out = String::new();
        let mut last = 0;
        for m in NON_ASCII.find_iter(&value) {
            out.push_str(&value[last..m.start()]);
            out.push_str(&percent(m.as_str(), self.encoding)?);
            last = m.end();
        }
        out.push_str(&value[last..]);
        Ok(out.replace(' ', "%20"))
    }

    fn headers(&self, map: &mut HeaderMap, raw: &Value) -> Result<()> {
        if raw.is_null() {
            return Ok(());
        }
        let parsed;
        let value = match raw.as_str() {
            Some(s) if s.trim().is_empty() => return Ok(()),
            Some(s) => {
                parsed = serde_json::from_str(s).context("请求头须为静态 JSON 对象")?;
                &parsed
            }
            None => raw,
        };
        let obj = value.as_object().context("请求头须为 JSON 对象")?;
        for (key, val) in obj {
            let name = HeaderName::from_bytes(key.as_bytes()).context("书源请求头名称无效")?;
            match name.as_str() {
                "user-agent" | "accept" | "accept-language" | "content-type" | "referer"
                | "origin" | "x-requested-with" | "cache-control" | "pragma" | "dnt" => {}
                // 让 reqwest 协商与自动解压 gzip，不接受规则强制指定压缩方式。
                "accept-encoding" => continue,
                _ => bail!("不支持此请求头（不允许凭据、代理或自定义主机）"),
            }
            let v = self.expand(val.as_str().context("请求头值必须为文本")?, false)?;
            ensure!(v.len() <= 4096, "请求头过长");
            map.insert(name, HeaderValue::from_str(&v).context("请求头值无效")?);
        }
        Ok(())
    }
}

struct Request {
    url: Url,
    headers: HeaderMap,
    body: Option<Vec<u8>>,
    charset: Option<&'static Encoding>,
    follow: bool,
    timeout: Duration,
}

fn prepare(base: &str, rule: &str, key: &str, page: usize, header: &str) -> Result<Request> {
    ensure!(
        rule.len() <= MAX_RULE
            && header.len() <= MAX_URL
            && key.len() <= 4096
            && base.len() <= MAX_URL,
        "书源请求规则、关键词或请求头过长"
    );
    let (target, options) = split_options(rule);
    let opts: Value = match options {
        Some(raw) => serde_json::from_str(&raw.replace("{{page}}", &page.to_string()))
            .context("URL 后的请求选项须为标准 JSON 对象")?,
        None => Value::Object(Default::default()),
    };
    for (name, value) in opts.as_object().context("请求选项必须是 JSON 对象")? {
        match name.as_str() {
            "method" | "charset" => {
                ensure!(value.is_string() || value.is_null(), "{name} 必须是字符串")
            }
            "headers" | "header" | "body" | "followRedirects" | "timeout" => {}
            "webView" if value == false || value == "false" || value == 0 || value == "0" => {}
            "retry" if value == 0 => {}
            _ if value.is_null() || value == "" => {}
            _ => bail!("不支持请求选项 {name}，限静态 GET/POST，不执行 JS 或 WebView"),
        }
    }
    let charset = opts["charset"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(|s| Encoding::for_label(s.as_bytes()).context("不支持书源指定的字符集"))
        .transpose()?;
    let vars = Vars {
        base,
        key,
        page,
        encoding: charset.unwrap_or(UTF_8),
    };
    let mut headers = HeaderMap::new();
    vars.headers(&mut headers, &Value::String(header.to_string()))?;
    vars.headers(&mut headers, &opts["header"])?;
    vars.headers(&mut headers, &opts["headers"])?;
    // 阅读的 <首页,其余页> 简写，例如 /s?q={{key}}<,&page={{page}}>。
    static PAGES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<([^<>]*,[^<>]*)>").unwrap());
    ensure!(
        !target.to_ascii_lowercase().contains("<js"),
        "不支持 JS 书源"
    );
    let target = PAGES.replace_all(target, |caps: &regex::Captures<'_>| {
        caps[1]
            .split(',')
            .take(page.max(1))
            .last()
            .unwrap_or("")
            .trim()
            .to_string()
    });
    ensure!(!target.contains(['<', '>']), "不支持此书源网址表达式");
    let url = join(base, &vars.params(&target)?)?;
    let body = match opts["method"]
        .as_str()
        .unwrap_or("GET")
        .to_ascii_uppercase()
        .as_str()
    {
        "GET" | "" => {
            ensure!(
                opts["body"].is_null() || opts["body"] == "",
                "GET 请求不能带 body"
            );
            None
        }
        "POST" => {
            let raw = match &opts["body"] {
                Value::Null => String::new(),
                Value::String(s) => s.clone(),
                other => serde_json::to_string(other)?,
            };
            let json = raw.trim_start().starts_with(['{', '['])
                && !raw.trim_start().starts_with("{{")
                || headers
                    .get(CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|v| v.to_ascii_lowercase().contains("json"));
            let data = if json {
                let rendered = vars.expand(&raw, true)?;
                serde_json::from_str::<Value>(&rendered).context("POST JSON 请求体无效")?;
                headers
                    .entry(CONTENT_TYPE)
                    .or_insert(HeaderValue::from_static("application/json"));
                rendered
            } else {
                headers
                    .entry(CONTENT_TYPE)
                    .or_insert(HeaderValue::from_static(
                        "application/x-www-form-urlencoded",
                    ));
                vars.params(&raw)?
            };
            Some(data.into_bytes())
        }
        _ => bail!("书源仅支持 GET 或 POST"),
    };
    let follow = match &opts["followRedirects"] {
        Value::Null => true,
        Value::Bool(b) => *b,
        Value::String(s) => s.parse().context("followRedirects 须为布尔值")?,
        _ => bail!("followRedirects 须为布尔值"),
    };
    let timeout = match &opts["timeout"] {
        Value::Null => TIMEOUT,
        value => {
            let millis = value
                .as_u64()
                .or_else(|| value.as_str()?.parse().ok())
                .filter(|&ms| ms > 0)
                .context("timeout 须为正整数毫秒数")?;
            Duration::from_millis(millis).min(TIMEOUT)
        }
    };
    Ok(Request {
        url,
        headers,
        body,
        charset,
        follow,
        timeout,
    })
}

pub(super) fn validate_request(url_rule: &str, header: &str) -> Result<()> {
    // 仅校验语法，不向导入的书源发起请求。没有搜索能力的源也要检查 header。
    let rule = if url_rule.trim().is_empty() {
        "/"
    } else {
        url_rule
    };
    prepare("https://example.org/", rule, "test", 1, header)?;
    Ok(())
}

fn decode(bytes: &[u8], content_type: &str, fallback: Option<&'static Encoding>) -> String {
    static CHARSET: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?i)charset\s*=\s*["']?\s*([a-z0-9._-]+)"#).unwrap());
    static META: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)<meta\b[^>]+>").unwrap());
    let label = |s: &str| Encoding::for_label(CHARSET.captures(s)?.get(1)?.as_str().as_bytes());
    let encoding = Encoding::for_bom(bytes)
        .map(|p| p.0)
        .or_else(|| label(content_type))
        .or_else(|| {
            let start = String::from_utf8_lossy(&bytes[..bytes.len().min(8192)]);
            META.find_iter(&start).find_map(|m| label(m.as_str()))
        })
        .unwrap_or_else(|| {
            if std::str::from_utf8(bytes).is_ok() {
                UTF_8
            } else {
                fallback.unwrap_or(GBK)
            }
        });
    encoding.decode(bytes).0.into_owned()
}

impl Request {
    fn redirect(&mut self, status: u16, location: &str) -> Result<()> {
        ensure!(self.follow, "书源禁止跳转，服务器返回了重定向");
        let next = join(self.url.as_str(), location)?;
        ensure!(
            self.url.scheme() != "https" || next.scheme() == "https",
            "拒绝 HTTPS 降级重定向"
        );
        if matches!(status, 301..=303) {
            self.body = None;
            self.headers.remove(CONTENT_TYPE);
        }
        if self.url.origin() != next.origin() {
            ensure!(self.body.is_none(), "拒绝跨站转发 POST 请求体");
            self.headers.clear();
        }
        self.url = next;
        Ok(())
    }
}

pub(super) fn fetch(
    base: &str,
    url_rule: &str,
    key: &str,
    page: usize,
    header: &str,
) -> Result<(String, String)> {
    let mut req = prepare(base, url_rule, key, page, header)?;
    let deadline = Instant::now() + req.timeout;
    for _ in 0..=MAX_REDIRECTS {
        let client = if qimao_origin(&req.url) {
            &QIMAO_CLIENT
        } else {
            &CLIENT
        }
        .as_ref()
        .map_err(|_| anyhow!("书源网络客户端初始化失败"))?;
        let builder = match &req.body {
            Some(data) => client.post(req.url.clone()).body(data.clone()),
            None => client.get(req.url.clone()),
        };
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .context("书源请求超时")?;
        let mut res = builder
            .headers(req.headers.clone())
            .timeout(remaining)
            .send()
            .map_err(|e| {
                let err = anyhow::Error::from(e.without_url());
                for cause in err.chain() {
                    if let Some(reason) = cause.downcast_ref::<DnsError>() {
                        return anyhow!("{reason}");
                    }
                }
                err
            })?;
        let status = res.status();
        if status.as_u16() == 429 {
            return Err(rate_limited(res.headers()).into());
        }
        if matches!(status.as_u16(), 301..=303 | 307 | 308) {
            let location = res
                .headers()
                .get(LOCATION)
                .context("缺少重定向地址")?
                .to_str()?;
            req.redirect(status.as_u16(), location)?;
            continue;
        }
        ensure!(status.is_success(), "书源返回 HTTP {status}");
        ensure!(
            res.headers()
                .get_all(CONTENT_ENCODING)
                .iter()
                .all(|v| v.as_bytes().eq_ignore_ascii_case(b"identity")),
            "书源返回不支持的压缩数据"
        );
        ensure!(
            res.content_length().unwrap_or(0) <= MAX_RESPONSE as u64,
            "书源响应超过 4 MiB"
        );
        // reqwest 会移除自动解压响应的 Content-Length，读取时独立限制解压后的字节数。
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 16 * 1024];
        loop {
            ensure!(Instant::now() < deadline, "书源响应超时");
            let n = res.read(&mut chunk)?;
            if n == 0 {
                break;
            }
            ensure!(bytes.len() + n <= MAX_RESPONSE, "书源响应超过 4 MiB");
            bytes.extend_from_slice(&chunk[..n]);
        }
        let ct = res
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|h| h.to_str().ok())
            .unwrap_or("");
        return Ok((req.url.to_string(), decode(&bytes, ct, req.charset)));
    }
    bail!("书源重定向次数过多")
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "https://books.example.org/";

    #[test]
    fn folded_headers_only_on_qimao_https_origin() {
        assert!(qimao_origin(
            &Url::parse("https://www.qimao.com:443/shuku/").unwrap()
        ));
        for link in [
            "http://www.qimao.com/",
            "https://www.qimao.com:8443/",
            "https://www.qimao.com.example.org/",
            "https://example.org/?host=www.qimao.com",
        ] {
            assert!(!qimao_origin(&Url::parse(link).unwrap()));
        }
    }

    #[test]
    fn rate_limit_survives_context_and_shows_retry_after() {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("120"));
        let err = anyhow::Error::from(rate_limited(&headers)).context("请求章节失败");
        assert!(err.is::<RateLimited>());
        assert!(format!("{err:#}").contains("120 秒"));
        let date = "Sun, 06 Nov 1994 08:49:37 GMT";
        headers.insert(RETRY_AFTER, HeaderValue::from_static(date));
        assert!(rate_limited(&headers).to_string().contains(date));
        assert!(rate_limited(&HeaderMap::new()).to_string().contains("429"));
    }

    #[test]
    fn resolve_relative_and_reject_non_public_links() {
        assert_eq!(
            resolve("https://example.org/toc/12", "../ch/7?q=1#pos").unwrap(),
            "https://example.org/ch/7?q=1"
        );
        assert_eq!(
            resolve(BASE, "//cdn.example.org/1").unwrap(),
            "https://cdn.example.org/1"
        );
        for bad in [
            "",
            "file:///etc/hosts",
            "javascript:alert(1)",
            "http://name:pass@example.org/",
            "http://127.1/",
            "http://2130706433/",
            "http://0x7f000001/",
            "http://169.254.169.254/",
            "http://100.100.100.200/",
            "https://10.0.0.1/",
            "http://172.16.1.2/",
            "http://192.168.0.2/",
            "https://localhost./",
            "http://foo.localhost/",
            "https://metadata.google.internal/",
            "http://[::ffff:127.0.0.1]/",
            "http://[::1]/",
            "http://[fc00::1]/",
            "http://[64:ff9b::a00:1]/",
            "http://[2002:7f00:1::]/",
            "http://198.18.0.1/",
            r#"/book,{"method":"POST"}"#,
        ] {
            assert!(resolve(BASE, bad).is_err(), "{bad} should not resolve");
        }
    }

    #[test]
    fn dns_all_addresses_are_checked_and_fake_ip_is_opt_in() {
        let public = "8.8.8.8:0".parse().unwrap();
        let private = "10.1.1.1:0".parse().unwrap();
        let fake = "198.19.0.7:0".parse().unwrap();
        let v6 = "[2606:4700:4700::1111]:0".parse().unwrap();
        assert!(check_dns(&[public, v6], false).is_ok());
        assert!(matches!(
            check_dns(&[public, fake], false),
            Err(DnsError::FakeIp)
        ));
        assert!(check_dns(&[public, fake], true).is_ok());
        assert!(check_dns(&[public, private], true).is_err());
        assert!(check_dns(&[], true).is_err());
        assert!(!public_ip(fake.ip()));
    }

    #[test]
    fn get_keyword_and_page_alternatives() {
        let url = "{{baseUrl}}/s?key={{key}}<,&page={{page}}>&x=%2F";
        let first = prepare(BASE, url, "书 a&=+", 1, "").unwrap();
        assert_eq!(first.url.query(), Some("key=%E4%B9%A6%20a%26%3D%2B&x=%2F"));
        let other = prepare(BASE, url, "x", 3, r#"{"User-Agent":"demo"}"#).unwrap();
        assert_eq!(
            other.url.as_str(),
            "https://books.example.org/s?key=x&page=3&x=%2F"
        );
        assert_eq!(other.headers["user-agent"], "demo");
        assert!(other.body.is_none());
    }

    #[test]
    fn post_form_uses_charset_and_merges_headers() {
        let rule = r#"/s, {"method":"post","charset":"gbk","headers":{"Referer":"{{baseUrl}}"},"body":"q={{key}}&page={{page}}&type=书"}"#;
        let req = prepare(BASE, rule, "中文", 2, r#"{"User-Agent":"demo"}"#).unwrap();
        assert_eq!(req.body.unwrap(), b"q=%D6%D0%CE%C4&page=2&type=%CA%E9");
        assert_eq!(req.headers["referer"], BASE);
        assert_eq!(req.headers["user-agent"], "demo");
        assert_eq!(
            req.headers[CONTENT_TYPE],
            "application/x-www-form-urlencoded"
        );
    }

    #[test]
    fn post_json_escapes_user_input() {
        let key = "\"}\n{{page}}";
        for rule in [
            r#"/s,{"method":"POST","body":{"q":"{{key}}","n":{{page}}}}"#,
            r#"/s,{"method":"POST","body":"{\"q\":\"{{key}}\",\"n\":{{page}}}"}"#,
        ] {
            let req = prepare(BASE, rule, key, 2, "").unwrap();
            let data: Value = serde_json::from_slice(&req.body.unwrap()).unwrap();
            assert_eq!(data["q"], key);
            assert_eq!(data["n"], 2);
            assert_eq!(req.headers[CONTENT_TYPE], "application/json");
        }
    }

    #[test]
    fn reject_active_rules_or_unsafe_headers_without_network() {
        for rule in [
            "@js:foo",
            "<js>foo</js>",
            "/s?q={{java.encode(key)}}",
            r#"/s,{"webView":true}"#,
            r#"/s,{"js":"foo"}"#,
            r#"/s,{"dnsIp":"8.8.8.8"}"#,
            r#"/s,{"method":"DELETE"}"#,
            r#"/s,{"headers":{"Host":"localhost"}}"#,
        ] {
            assert!(validate_request(rule, "").is_err(), "{rule}");
        }
        for h in [
            "@js:foo",
            r#"{"Cookie":"secret"}"#,
            r#"{"User-Agent":"a\r\nX: y"}"#,
            r#"{"proxy":"http://example.org"}"#,
            r#"{"authorization":"token"}"#,
        ] {
            assert!(validate_request("", h).is_err(), "{h}");
        }
    }

    #[test]
    fn redirects_revalidate_and_do_not_forward_across_origins() {
        let mut req = prepare(
            BASE,
            r#"/s,{"method":"POST","body":"q=1"}"#,
            "",
            1,
            r#"{"Referer":"test"}"#,
        )
        .unwrap();
        assert!(req.redirect(302, "https://127.0.0.1/").is_err());
        assert!(req.redirect(302, "http://books.example.org/").is_err());
        assert!(req.redirect(307, "//other.example.org/").is_err());
        req.redirect(307, "/moved").unwrap();
        assert!(req.body.is_some());
        req.redirect(303, "//other.example.org/new").unwrap();
        assert!(req.body.is_none() && req.headers.is_empty());
    }

    #[test]
    fn response_encoding_uses_http_or_html_declarations() {
        let (gbk, _, _) = GBK.encode("<meta charset='gb2312'>目录");
        assert_eq!(decode(&gbk, "", None), "<meta charset='gb2312'>目录");
        let content = GBK.encode("正文").0;
        assert_eq!(decode(&content, "text/html; charset=GBK", None), "正文");
        assert_eq!(decode("书名".as_bytes(), "", Some(GBK)), "书名");
    }
}
