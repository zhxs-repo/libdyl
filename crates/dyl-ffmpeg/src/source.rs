//! `load_file` 的来源判定与来源级选项（规范 2.1）。
//!
//! 内核接受两类来源：本地路径，以及 [`ACCEPTED_SOURCE_PROTOCOLS`] 里列出、
//! 且本构建真的能打开的 URL。本地路径由调用方先做存在性检查；URL 交给
//! FFmpeg 的对应协议/demuxer 打开。不认识的 scheme 在这里就返回
//! `not_supported`，而不是让 `Path::exists()` 把它误报成 `file_not_found`。
//! `file://` 也走这条拒绝分支：本地文件请直接传路径，省掉一层 URL 解码后的
//! 一致性问题。
//!
//! HTTP(S) 来源额外接受请求头与显式代理（[`SourceOptions`]）。校验在这里做，
//! 而不是在打开时：`load_file` 是同步命令，坏头的调用方应当在收到
//! `invalid_argument` 时就知道自己写错了，而不是等一次网络往返。

use std::collections::BTreeMap;

use dyl_core::{DylError, Result};

use crate::capabilities::{protocol_supported, ACCEPTED_SOURCE_PROTOCOLS};

/// 单个请求头的名字上限（RFC 7230 token 一般远小于这个值）。
const MAX_HEADER_NAME_BYTES: usize = 64;
/// 单个请求头的值上限。签名 URL 的 `Authorization` 偶尔接近 1 KB。
const MAX_HEADER_VALUE_BYTES: usize = 2048;
/// 请求头条数上限。
pub const MAX_HEADERS: usize = 32;
/// 请求头总字节上限（名字 + 值），挡住把 AVDictionary 当内存用的调用方。
pub const MAX_HEADER_BYTES: usize = 8 * 1024;

/// 内核放行的来源类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    /// 没有 `scheme://` 前缀，按本地文件处理
    LocalPath,
    Http,
    Https,
    /// 其余网络协议（`ftp` / `sftp` / `smb` / `rtsp` / `rtmp` / `tcp` / `udp` / `srt`）。
    ///
    /// 与 `Http` 分开是因为只有 HTTP(S) 吃自定义请求头与代理；播放语义
    /// （超时、重连）对所有网络来源相同。
    Remote,
}

impl SourceKind {
    /// 是否需要走网络（决定读超时与看门狗宽限）。
    pub fn is_network(self) -> bool {
        !matches!(self, SourceKind::LocalPath)
    }

    /// 是否接受 [`SourceOptions`] 里的 HTTP 头与代理。
    pub fn accepts_http_options(self) -> bool {
        matches!(self, SourceKind::Http | SourceKind::Https)
    }
}

/// 一次加载的来源级选项。
///
/// 值都已在构造时校验：头名是 RFC 7230 token、头值不含 CR/LF/NUL，条数与
/// 总字节有上限。构造成功后可以安全地拼进 FFmpeg 的 `headers` AVOption。
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SourceOptions {
    /// 已校验的请求头，按名字排序（保留调用方给的大小写）
    headers: Vec<(String, String)>,
    proxy: Option<String>,
}

impl std::fmt::Debug for SourceOptions {
    /// 只打印头名与代理：`Authorization`/`Cookie` 的值是凭据，不能进日志。
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<&str> = self.headers.iter().map(|(name, _)| name.as_str()).collect();
        f.debug_struct("SourceOptions")
            .field("headers", &names)
            .field("proxy", &self.proxy)
            .finish()
    }
}

impl SourceOptions {
    /// 校验并归一化来源选项。
    ///
    /// `headers` 来自契约的 `Map<String,String>`；名字大小写不敏感，只允许
    /// 出现一种写法（重复直接报错）。结果按名字排序，保证日志与测试可复现。
    pub fn new(headers: Option<&BTreeMap<String, String>>, proxy: Option<&str>) -> Result<Self> {
        let mut normalized: Vec<(String, String)> = Vec::new();
        let mut total = 0usize;
        if let Some(headers) = headers {
            if headers.len() > MAX_HEADERS {
                return Err(DylError::InvalidArgument(format!(
                    "too many request headers: {} (limit {MAX_HEADERS})",
                    headers.len()
                )));
            }
            for (name, value) in headers {
                validate_header(name, value)?;
                total += name.len() + value.len();
                if total > MAX_HEADER_BYTES {
                    return Err(DylError::InvalidArgument(format!(
                        "request headers exceed {MAX_HEADER_BYTES} bytes"
                    )));
                }
                // 头名大小写不敏感：`Authorization` 与 `authorization` 同时出现
                // 时谁覆盖谁都是猜的（JSON 对象顺序不承载语义），直接报错让
                // 调用方写清楚。
                let lower = name.to_ascii_lowercase();
                if normalized
                    .iter()
                    .any(|(n, _)| n.to_ascii_lowercase() == lower)
                {
                    return Err(DylError::InvalidArgument(format!(
                        "duplicate request header '{name}' (header names are case-insensitive)"
                    )));
                }
                normalized.push((name.clone(), value.clone()));
            }
            normalized.sort_by_key(|(name, _)| name.to_ascii_lowercase());
        }

        let proxy = match proxy {
            Some(raw) => Some(validate_proxy(raw)?),
            None => None,
        };

        Ok(Self {
            headers: normalized,
            proxy,
        })
    }

    pub fn headers(&self) -> &[(String, String)] {
        &self.headers
    }

    pub fn proxy(&self) -> Option<&str> {
        self.proxy.as_deref()
    }

    pub fn is_empty(&self) -> bool {
        self.headers.is_empty() && self.proxy.is_none()
    }

    /// FFmpeg `headers` AVOption 的值：`Name: Value` 以 CRLF 分隔，**不带**结尾 CRLF。
    ///
    /// `User-Agent` / `Referer` 有各自的专用 AVOption，混在 `headers` 里会和
    /// FFmpeg 自己写的那一行重复，所以这里排除它们，由调用方分别设置。
    pub fn header_block(&self) -> Option<String> {
        let lines: Vec<String> = self
            .headers
            .iter()
            .filter(|(name, _)| !has_dedicated_option(name))
            .map(|(name, value)| format!("{name}: {value}"))
            .collect();
        (!lines.is_empty()).then(|| lines.join("\r\n"))
    }

    /// 取某个头（大小写不敏感）。
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// 有专用 AVOption 的头，不能重复进 `headers`。
fn has_dedicated_option(name: &str) -> bool {
    name.eq_ignore_ascii_case("user-agent") || name.eq_ignore_ascii_case("referer")
}

/// RFC 7230 `token`：`!#$%&'*+-.^_`|~` 与字母数字。
fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

/// 校验一个请求头。头值允许可见 ASCII 与 HTAB；其他控制字符（尤其 CR/LF/NUL）
/// 一律拒绝 —— 否则调用方能往 FFmpeg 的 `headers` 字符串里注入额外的头或请求行。
pub fn validate_header(name: &str, value: &str) -> Result<()> {
    if name.is_empty() {
        return Err(DylError::InvalidArgument(
            "request header name must not be empty".into(),
        ));
    }
    if name.len() > MAX_HEADER_NAME_BYTES {
        return Err(DylError::InvalidArgument(format!(
            "request header name '{name}' exceeds {MAX_HEADER_NAME_BYTES} bytes"
        )));
    }
    if !name.bytes().all(is_token_char) {
        return Err(DylError::InvalidArgument(format!(
            "request header name '{name}' contains characters outside the HTTP token set"
        )));
    }
    if value.len() > MAX_HEADER_VALUE_BYTES {
        return Err(DylError::InvalidArgument(format!(
            "request header '{name}' value exceeds {MAX_HEADER_VALUE_BYTES} bytes"
        )));
    }
    if value
        .bytes()
        .any(|b| b == b'\r' || b == b'\n' || b == 0 || (b < 0x20 && b != b'\t') || b == 0x7f)
    {
        return Err(DylError::InvalidArgument(format!(
            "request header '{name}' value contains control characters"
        )));
    }
    Ok(())
}

/// 代理只接受 `http://host:port`：FFmpeg 的 `http_proxy` 只做 TCP 连接，
/// 端口缺省时 `atoi("")` 得到 0，连接必然失败。提前拒绝比运行时超时清楚。
fn validate_proxy(raw: &str) -> Result<String> {
    let proxy = raw.trim();
    if proxy.is_empty() {
        return Err(DylError::InvalidArgument("proxy must not be empty".into()));
    }
    if proxy
        .bytes()
        .any(|b| b == b'\r' || b == b'\n' || b == 0 || b == b' ' || b == b'\t')
    {
        return Err(DylError::InvalidArgument(
            "proxy must be a single http:// URL without whitespace".into(),
        ));
    }
    let Some(rest) = proxy.strip_prefix("http://") else {
        return Err(DylError::InvalidArgument(format!(
            "unsupported proxy '{proxy}': only http://host:port is accepted"
        )));
    };
    let authority = rest.split('/').next().unwrap_or_default();
    let Some((host, port)) = authority.rsplit_once(':') else {
        return Err(DylError::InvalidArgument(format!(
            "proxy '{proxy}' is missing a port (expected http://host:port)"
        )));
    };
    if host.is_empty() || port.is_empty() || port.parse::<u16>().is_err() {
        return Err(DylError::InvalidArgument(format!(
            "proxy '{proxy}' is not a valid http://host:port"
        )));
    }
    Ok(proxy.to_string())
}

/// 取出 URL 的 scheme（RFC 3986：字母开头，后接字母/数字/`+`/`-`/`.`），
/// 统一转小写。只有跟着 `://` 才算 scheme —— 否则 `C:\x.mp4` 这类
/// Windows 路径里的冒号会被误认。
pub fn scheme_of(url: &str) -> Option<String> {
    let (scheme, _) = url.split_once("://")?;
    let mut chars = scheme.chars();
    let first = chars.next()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')) {
        return None;
    }
    Some(scheme.to_ascii_lowercase())
}

/// 判定来源；不支持的 scheme、或本构建没有对应协议时返回 `NotSupported`。
///
/// 放行的 scheme 由 [`ACCEPTED_SOURCE_PROTOCOLS`]（产品清单）与
/// [`protocol_supported`]（本构建的 FFmpeg 实况）共同决定。Android 的静态
/// FFmpeg 没有 TLS 后端，`https` 在那里会以 `not_supported` 被拒绝，而不是
/// 等到打开时抛一个含糊的 demux 错误。
pub fn classify(url: &str) -> Result<SourceKind> {
    let Some(scheme) = scheme_of(url) else {
        return Ok(SourceKind::LocalPath);
    };
    if !ACCEPTED_SOURCE_PROTOCOLS.contains(&scheme.as_str()) {
        return Err(DylError::NotSupported(format!(
            "unsupported source scheme '{scheme}': accepted protocols are {}; \
             everything else must be a local path",
            ACCEPTED_SOURCE_PROTOCOLS.join(", ")
        )));
    }
    if !protocol_supported(&scheme) {
        let hint = if scheme == "https" {
            " (this build has no TLS backend)"
        } else if scheme == "smb" {
            " (FFmpeg was built without libsmbclient)"
        } else {
            ""
        };
        return Err(DylError::NotSupported(format!(
            "this build has no {scheme} support: FFmpeg was compiled without the {scheme} protocol{hint}"
        )));
    }
    Ok(match scheme.as_str() {
        "http" => SourceKind::Http,
        "https" => SourceKind::Https,
        _ => SourceKind::Remote,
    })
}

/// 只看 URL 语法，不查 FFmpeg 编译了哪些协议（给看门狗挑宽限期用）。
///
/// 本构建不支持的 `rtmp://` 也应拿到网络宽限：连接它会立刻失败，但失败方式
/// 是网络错误而不是本地文件不存在。
pub fn is_network_url(url: &str) -> bool {
    scheme_of(url).is_some_and(|scheme| ACCEPTED_SOURCE_PROTOCOLS.contains(&scheme.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    #[test]
    fn plain_paths_are_local() {
        for path in [
            "test_video.mp4",
            "videos/test.mp4",
            "D:\\media\\test.mkv",
            "D:/media/test.mkv",
            "/data/data/app/files/test.mp4",
            "./relative.mp4",
            "smb-share/test.mkv",
        ] {
            assert_eq!(classify(path).unwrap(), SourceKind::LocalPath, "{path}");
            assert!(!is_network_url(path), "{path}");
        }
    }

    #[test]
    fn http_and_https_are_urls() {
        assert_eq!(
            classify("http://example.com/a.mp4").unwrap(),
            SourceKind::Http
        );
        // scheme 大小写不敏感
        assert_eq!(
            classify("HTTP://example.com/a.mp4").unwrap(),
            SourceKind::Http
        );
        assert!(is_network_url("https://example.com/a.mp4"));
    }

    /// 清单 URL 不按后缀细分：HLS/DASH 由 FFmpeg 按内容探测，这里只判网络来源
    #[test]
    fn manifest_urls_are_plain_http_sources() {
        assert_eq!(
            classify("http://example.com/stream.m3u8").unwrap(),
            SourceKind::Http
        );
        assert_eq!(
            classify("https://example.com/stream.m3u8?token=abc").unwrap(),
            SourceKind::Https
        );
        assert_eq!(
            classify("http://example.com/stream.mpd").unwrap(),
            SourceKind::Http
        );
        assert!(is_network_url("https://example.com/stream.m3u8"));
    }

    /// 局域网/直播协议按本构建实况放行：编进了就是 `Remote`，没编进就是
    /// `not_supported`，两种都不能被当成本地路径。
    #[test]
    fn remote_protocols_follow_the_build() {
        for url in [
            "ftp://example.com/a.mkv",
            "sftp://example.com/a.mkv",
            "smb://server/share/a.mkv",
            "rtsp://example.com/live",
            "rtmp://example.com/live",
            "tcp://example.com:1234",
            "udp://239.0.0.1:1234",
            "srt://example.com:9000",
        ] {
            match classify(url) {
                Ok(kind) => {
                    assert_eq!(kind, SourceKind::Remote, "{url}");
                    assert!(kind.is_network(), "{url}");
                    assert!(!kind.accepts_http_options(), "{url}");
                }
                Err(DylError::NotSupported(message)) => {
                    let scheme = &url[..url.find(':').unwrap()];
                    assert!(!protocol_supported(scheme), "{message}");
                }
                Err(other) => panic!("{url}: unexpected error {other}"),
            }
            assert!(is_network_url(url), "{url}");
        }
    }

    #[test]
    fn https_is_accepted_exactly_when_the_build_has_tls() {
        match classify("https://example.com/a.mp4") {
            Ok(kind) => {
                assert_eq!(kind, SourceKind::Https);
                assert!(protocol_supported("https"));
            }
            Err(DylError::NotSupported(message)) => {
                assert!(!protocol_supported("https"), "{message}");
                assert!(message.contains("https"), "{message}");
            }
            Err(other) => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn unsupported_schemes_are_rejected_as_not_supported() {
        for url in ["gopher://example.com/a.mp4", "foo://bar", "smb2://host/x"] {
            match classify(url) {
                Err(DylError::NotSupported(message)) => {
                    assert!(
                        message.contains("scheme") || message.contains("support"),
                        "{url}: {message}"
                    );
                }
                other => panic!("{url}: expected NotSupported, got {other:?}"),
            }
        }
    }

    /// 没有 `://` 的伪协议被当成路径：调用方会先做存在性检查，到不了 FFmpeg。
    /// 这条断言钉住的是「不把它们当 URL 放行」。
    #[test]
    fn protocol_shaped_paths_are_not_urls() {
        for url in ["data:text/plain,hello", "concat:a.mp4|b.mp4", "subfile:0,1"] {
            assert_eq!(classify(url).unwrap(), SourceKind::LocalPath, "{url}");
        }
    }

    /// `file://` 不是本地路径的另一种写法：它在这里被明确拒绝
    #[test]
    fn file_urls_are_rejected_with_a_pointer_to_plain_paths() {
        match classify("file:///C:/media/test.mp4") {
            Err(DylError::NotSupported(message)) => {
                assert!(message.contains("local path"), "{message}");
            }
            other => panic!("expected NotSupported, got {other:?}"),
        }
    }

    /// 不是合法 scheme 的 `://` 不能被当成 URL
    #[test]
    fn invalid_scheme_shapes_fall_back_to_local_paths() {
        assert_eq!(scheme_of("://example.com"), None);
        assert_eq!(scheme_of("1http://example.com"), None);
        assert_eq!(scheme_of("ht tp://example.com"), None);
        assert_eq!(scheme_of("http:/example.com"), None);
        assert_eq!(classify("://example.com").unwrap(), SourceKind::LocalPath);
    }

    #[test]
    fn headers_are_kept_in_a_stable_order() {
        let opts = SourceOptions::new(
            Some(&map(&[
                ("Referer", "https://example.com/"),
                ("User-Agent", "dyl/1.0"),
                ("Authorization", "Bearer xyz"),
                ("X-Trace", "42"),
            ])),
            None,
        )
        .unwrap();
        assert_eq!(opts.header("authorization"), Some("Bearer xyz"));
        assert_eq!(opts.header("referer"), Some("https://example.com/"));
        // 有专用 AVOption 的头不进 header_block；其余按名字排序
        assert_eq!(
            opts.header_block().as_deref(),
            Some("Authorization: Bearer xyz\r\nX-Trace: 42")
        );
        assert!(opts.proxy().is_none());
        assert!(!opts.is_empty());
    }

    /// 大小写不同的同名头是调用方写错了，不能靠“谁覆盖谁”猜
    #[test]
    fn case_variant_duplicate_headers_are_rejected() {
        let err = SourceOptions::new(
            Some(&map(&[
                ("authorization", "Bearer abc"),
                ("Authorization", "Bearer xyz"),
            ])),
            None,
        )
        .unwrap_err();
        assert!(matches!(err, DylError::InvalidArgument(_)), "{err}");
        assert!(err.to_string().contains("duplicate"), "{err}");
    }

    #[test]
    fn header_injection_is_rejected() {
        // CRLF 注入：值里带换行等于让调用方写任意头
        let err =
            SourceOptions::new(Some(&map(&[("X-Test", "a\r\nX-Evil: 1")])), None).unwrap_err();
        assert!(matches!(err, DylError::InvalidArgument(_)), "{err}");
        assert!(err.to_string().contains("control"), "{err}");

        // 冒号/空格不是 token 字符
        for name in ["Bad Name", "X-Test:", "X-Test\r\n"] {
            let err = SourceOptions::new(Some(&map(&[(name, "v")])), None).unwrap_err();
            assert!(matches!(err, DylError::InvalidArgument(_)), "{name}: {err}");
        }

        // 空名、超长值、超量条数
        assert!(SourceOptions::new(Some(&map(&[("", "v")])), None).is_err());
        let long = "x".repeat(MAX_HEADER_VALUE_BYTES + 1);
        assert!(SourceOptions::new(Some(&map(&[("X-Long", &long)])), None).is_err());
        let many: BTreeMap<String, String> = (0..=MAX_HEADERS)
            .map(|i| (format!("X-{i}"), "v".to_string()))
            .collect();
        assert!(SourceOptions::new(Some(&many), None).is_err());
    }

    #[test]
    fn proxy_requires_http_host_and_port() {
        for ok in ["http://127.0.0.1:7890", "http://proxy.local:8080/"] {
            let opts = SourceOptions::new(None, Some(ok)).unwrap();
            assert!(opts.proxy().is_some(), "{ok}");
        }
        for bad in [
            "127.0.0.1:7890",
            "https://proxy:443",
            "socks5://127.0.0.1:1080",
            "http://proxy",
            "http://proxy:not-a-port",
            "http://proxy:8080 extra",
        ] {
            assert!(
                SourceOptions::new(None, Some(bad)).is_err(),
                "{bad} must be rejected"
            );
        }
    }

    /// 日志里只能出现头名：凭据值一旦进 tracing 就等于泄露到磁盘
    #[test]
    fn debug_output_does_not_leak_header_values() {
        let opts = SourceOptions::new(
            Some(&map(&[("Authorization", "Bearer super-secret")])),
            Some("http://127.0.0.1:7890"),
        )
        .unwrap();
        let text = format!("{opts:?}");
        assert!(text.contains("Authorization"), "{text}");
        assert!(!text.contains("super-secret"), "{text}");
    }

    #[test]
    fn empty_options_are_cheap_and_empty() {
        let opts = SourceOptions::new(None, None).unwrap();
        assert!(opts.is_empty());
        assert!(opts.header_block().is_none());
    }
}
