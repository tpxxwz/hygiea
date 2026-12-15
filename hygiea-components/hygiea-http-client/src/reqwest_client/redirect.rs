//! （feature `manual-redirect`）自己跟随跳转：reqwest 建 client 时设成不跟随，这里一跳一跳地发。
//!
//! 规则：
//! - 跟随 301、302、303、307、308，要有 `Location`；没有的按这个 3xx 返回
//! - 303，或者 301 / 302 并且原来不是 GET / HEAD：改成 GET，去掉请求体和描述它的头（`Content-Type`、`Content-Length`……）
//! - 307、308，和 GET / HEAD 的 301 / 302：方法、请求体不变；请求体是流、重发不了的，不跟随，按这个 3xx 返回
//! - `Location` 相对的按当前地址拼；拼不成、不是 http / https 的报 [`InvalidRedirect`](super::HttpClientErr::InvalidRedirect)
//! - 跳到别的 origin（scheme、主机、端口）时去掉 `Authorization`、`Cookie`、`Proxy-Authorization`
//! - 跳的次数超过 [`ReqwestConfig::max_redirects`](super::ReqwestConfig::max_redirects) 报
//!   [`TooManyRedirects`](super::HttpClientErr::TooManyRedirects)
//! - [`ReqwestConfig::referer`](super::ReqwestConfig::referer) 开着时下一跳带上一跳的地址做 `Referer`，https 跳到 http 时不带
//! - cookie：client 开了 `cookie_store` 时由那个罐子管（每一跳都经过它）；没开时每次发送用一个自己的罐子，
//!   按 RFC 6265 的 Domain、Path、Secure、过期把前面几跳设的 cookie 带到下一跳，和请求自己带的 `Cookie` 合在一起，同名的以罐子里的为准。
//!   这个罐子只在这一次发送里用，发完就丢

use reqwest::cookie::{CookieStore, Jar};
use reqwest::header::{
    AUTHORIZATION, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, COOKIE, LOCATION, PROXY_AUTHORIZATION, REFERER,
    SET_COOKIE, TRANSFER_ENCODING,
};

use hygiea_core::HyErr;

use super::error::{invalid_redirect, too_many_redirects};
use super::{HeaderMap, HeaderValue, Method, ReqwestClient, StatusCode, Url};

/// client 上和跳转有关的配置，建 client 时从 [`ReqwestConfig`](super::ReqwestConfig) 取
#[derive(Debug, Clone)]
pub(super) struct RedirectSettings {
    pub(super) max_redirects: usize,
    pub(super) referer: bool,
    pub(super) cookie_store: bool,
}

/// 跟随跳转时经过的一跳：发出去的方法、地址，收到的状态码、响应头。
/// 第一跳的地址和 [`HttpResponse::url`](super::HttpResponse::url) 一样，params 打码过；后面几跳是服务端 `Location` 给的原样地址，不打码
#[derive(Debug, Clone)]
pub struct RedirectHop {
    pub method: Method,
    pub url: Url,
    pub status: StatusCode,
    pub headers: HeaderMap,
}

/// 发出去之后的失败
pub(super) enum FollowFailed {
    /// reqwest 发送失败（连不上、超时……）；`status` 是前一跳的 3xx，第一跳失败时是 `None`
    Transport(reqwest::Error, Option<StatusCode>),
    /// 跳转本身的问题：超过上限、`Location` 用不了；带着出问题那一跳的 3xx
    Redirect(HyErr, StatusCode),
}

/// 跟完跳转的结果：最后一跳的响应，前面经过的每一跳
pub(super) struct Followed {
    pub(super) resp: reqwest::Response,
    pub(super) hops: Vec<RedirectHop>,
}

/// 发出去；`follow` 时按模块文档的规则跟随跳转。`shown_url` 是第一跳给日志、错误、[`RedirectHop`] 看的地址（打码过）
pub(super) async fn execute(
    client: &ReqwestClient,
    request: reqwest::Request,
    follow: bool,
    shown_url: &Url,
) -> Result<Followed, FollowFailed> {
    let settings = &client.redirect;
    let jar = (!settings.cookie_store).then(Jar::default);
    let mut hops: Vec<RedirectHop> = Vec::new();
    let mut current = request;
    loop {
        // 发出去会消费 current，下一跳要用的先取出来；请求体是流的 try_clone 是 None
        let resend = current.try_clone();
        let method = current.method().clone();
        let url = current.url().clone();
        let headers = current.headers().clone();
        let timeout = current.timeout().copied();
        let status_before = hops.last().map(|hop| hop.status);
        let resp = client
            .inner
            .execute(current)
            .await
            .map_err(|e| FollowFailed::Transport(e, status_before))?;
        let status = resp.status();
        let location = if follow && is_redirect(status) { resp.headers().get(LOCATION).cloned() } else { None };
        let Some(location) = location else {
            return Ok(Followed { resp, hops });
        };
        let url_shown = if hops.is_empty() { shown_url.clone() } else { url.clone() };
        if hops.len() >= settings.max_redirects {
            let mut urls: Vec<String> = hops.iter().map(|hop| hop.url.to_string()).collect();
            urls.push(url_shown.to_string());
            let err = too_many_redirects(&method, shown_url.as_str(), status, settings.max_redirects, &urls);
            return Err(FollowFailed::Redirect(err, status));
        }
        if let Some(jar) = &jar {
            jar.set_cookies(&mut resp.headers().get_all(SET_COOKIE).iter(), &url);
        }
        let location_text = String::from_utf8_lossy(location.as_bytes()).into_owned();
        let Some(next_url) = next_url(&url, &location_text) else {
            let err = invalid_redirect(&method, url_shown.as_str(), status, &location_text);
            return Err(FollowFailed::Redirect(err, status));
        };
        let to_get = status == StatusCode::SEE_OTHER
            || (matches!(status, StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND)
                && !matches!(method, Method::GET | Method::HEAD));
        let mut next_headers = headers;
        let mut next = if to_get {
            for name in [CONTENT_TYPE, CONTENT_LENGTH, CONTENT_ENCODING, TRANSFER_ENCODING] {
                next_headers.remove(name);
            }
            reqwest::Request::new(Method::GET, next_url.clone())
        } else {
            let Some(mut again) = resend else {
                // 请求体是流，重发不了：按这个 3xx 返回
                return Ok(Followed { resp, hops });
            };
            *again.url_mut() = next_url.clone();
            again
        };
        if url.origin() != next_url.origin() {
            for name in [AUTHORIZATION, COOKIE, PROXY_AUTHORIZATION] {
                next_headers.remove(name);
            }
        }
        next_headers.remove(REFERER);
        if settings.referer
            && !(url.scheme() == "https" && next_url.scheme() == "http")
            && let Some(referer) = referer_of(&url)
        {
            next_headers.insert(REFERER, referer);
        }
        if let Some(jar) = &jar
            && let Some(carried) = jar.cookies(&next_url)
        {
            merge_cookies(&mut next_headers, &carried);
        }
        *next.headers_mut() = next_headers;
        *next.timeout_mut() = timeout;
        hops.push(RedirectHop { method, url: url_shown, status, headers: resp.headers().clone() });
        current = next;
    }
}

/// 会跟随的 3xx
fn is_redirect(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::MOVED_PERMANENTLY
            | StatusCode::FOUND
            | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT
    )
}

/// `location` 按 `current` 拼成下一跳的地址；拼不成、不是 http / https、没有主机的是 `None`
fn next_url(current: &Url, location: &str) -> Option<Url> {
    let next = current.join(location).ok()?;
    (matches!(next.scheme(), "http" | "https") && next.has_host()).then_some(next)
}

/// `Referer` 用的地址：去掉用户名密码和 fragment
fn referer_of(url: &Url) -> Option<HeaderValue> {
    let mut referer = url.clone();
    referer.set_fragment(None);
    referer.set_username("").ok()?;
    referer.set_password(None).ok()?;
    HeaderValue::from_str(referer.as_str()).ok()
}

/// 把罐子给的 `name=value; ..` 合进请求的 `Cookie` 头：同名的换成罐子里的值，原来没有的接在后面
fn merge_cookies(headers: &mut HeaderMap, carried: &HeaderValue) {
    let mut pairs: Vec<(String, String)> = Vec::new();
    let existing = headers.get_all(COOKIE).iter().chain(std::iter::once(carried));
    for value in existing {
        for pair in String::from_utf8_lossy(value.as_bytes()).split(';') {
            let Some((name, value)) = pair.split_once('=') else {
                continue;
            };
            let (name, value) = (name.trim().to_owned(), value.trim().to_owned());
            match pairs.iter_mut().find(|(existing_name, _)| *existing_name == name) {
                Some(pair) => pair.1 = value,
                None => pairs.push((name, value)),
            }
        }
    }
    let joined: Vec<String> = pairs.iter().map(|(name, value)| format!("{name}={value}")).collect();
    headers.remove(COOKIE);
    if let Ok(value) = HeaderValue::from_str(&joined.join("; ")) {
        headers.insert(COOKIE, value);
    }
}

/// 一组响应头里 `Set-Cookie` 的（名字、值），按顺序；属性（`Path`、`HttpOnly`……）不要
pub(super) fn set_cookie_pairs(headers: &HeaderMap) -> impl Iterator<Item = (&str, &str)> {
    headers.get_all(SET_COOKIE).iter().filter_map(|value| {
        let text = value.to_str().ok()?;
        let pair = text.split(';').next()?;
        let (name, value) = pair.split_once('=')?;
        let name = name.trim();
        (!name.is_empty()).then(|| (name, value.trim()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    /// 相对、绝对的 Location 都能拼；不是 http / https 的不跟
    #[test]
    fn next_url_joins_and_rejects_other_schemes() {
        let current = url("http://h/a/b?x=1");
        assert_eq!(next_url(&current, "c").unwrap().as_str(), "http://h/a/c");
        assert_eq!(next_url(&current, "/d?y=2").unwrap().as_str(), "http://h/d?y=2");
        assert_eq!(next_url(&current, "https://o:8443/e").unwrap().as_str(), "https://o:8443/e");
        assert!(next_url(&current, "ftp://h/f").is_none());
        assert!(next_url(&current, "javascript:alert(1)").is_none());
    }

    /// Referer 去掉用户名密码和 fragment
    #[test]
    fn referer_strips_credentials_and_fragment() {
        let referer = referer_of(&url("https://u:p@h/a?x=1#top")).unwrap();
        assert_eq!(referer, "https://h/a?x=1");
    }

    /// 合 Cookie 头：同名的换成罐子里的，新的接在后面
    #[test]
    fn merge_cookies_overrides_by_name() {
        let mut headers = HeaderMap::new();
        headers.insert(COOKIE, HeaderValue::from_static("mine=1; S=old"));
        merge_cookies(&mut headers, &HeaderValue::from_static("S=new; T=2"));
        assert_eq!(headers.get(COOKIE).unwrap(), "mine=1; S=new; T=2");
    }

    /// 罐子按 RFC 6265：Domain 设给父域名的子域名也带、别的域名不带；Path 不匹配的不带；Secure 的不发给 http；Max-Age=0 删掉
    #[test]
    fn jar_follows_domain_path_secure_expiry() {
        let names = |jar: &Jar, to: &str| -> Vec<String> {
            let Some(header) = jar.cookies(&url(to)) else {
                return Vec::new();
            };
            let mut names: Vec<String> = header
                .to_str()
                .unwrap()
                .split(';')
                .filter_map(|pair| pair.split_once('=').map(|(name, _)| name.trim().to_owned()))
                .collect();
            names.sort();
            names
        };
        let jar = Jar::default();
        let set = ["host=1", "parent=2; Domain=acme.test", "admin=3; Path=/admin", "sec=4; Secure"]
            .map(HeaderValue::from_static);
        jar.set_cookies(&mut set.iter(), &url("https://login.acme.test/signin"));
        assert_eq!(names(&jar, "https://login.acme.test/admin/home"), ["admin", "host", "parent", "sec"]);
        assert_eq!(names(&jar, "https://app.acme.test/"), ["parent"]);
        assert_eq!(names(&jar, "https://login.acme.test/shop"), ["host", "parent", "sec"]);
        assert_eq!(names(&jar, "http://login.acme.test/"), ["host", "parent"]);
        assert!(names(&jar, "https://other.test/").is_empty());
        let delete = [HeaderValue::from_static("host=; Max-Age=0")];
        jar.set_cookies(&mut delete.iter(), &url("https://login.acme.test/"));
        assert_eq!(names(&jar, "http://login.acme.test/"), ["parent"]);
    }

    /// Set-Cookie 只取名字和值
    #[test]
    fn set_cookie_pairs_takes_name_and_value() {
        let mut headers = HeaderMap::new();
        headers.append(SET_COOKIE, HeaderValue::from_static("S=1; Path=/; HttpOnly"));
        headers.append(SET_COOKIE, HeaderValue::from_static("T=2"));
        let pairs: Vec<_> = set_cookie_pairs(&headers).collect();
        assert_eq!(pairs, [("S", "1"), ("T", "2")]);
    }
}
