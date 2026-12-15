//! （feature `manual-redirect`）自己跟随跳转：单个请求关掉跟随、跟随时带上中途设的 cookie、每一跳、跳到别的主机、上限

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use hygiea_http_client::reqwest_client::*;
use serde_json::Value;

use crate::support::*;

async fn client() -> ReqwestClient {
    ReqwestClient::from_config(&local_config(), &Default::default()).await.unwrap()
}

/// 表单登录的样子：POST /signin 302 到 /home 并设 SESSION；/home 要带着 SESSION；/stream-307 307 到 /echo；
/// /goto?to=.. 302 到 to；/loop 302 到自己；别的回显
async fn server() -> String {
    serve(|req| match req.path.as_str() {
        "/signin" => Reply::empty(302)
            .header("location", "/home")
            .header("set-cookie", "SESSION=s1; Path=/; HttpOnly")
            .header("set-cookie", "other=x; Path=/elsewhere"),
        "/home" => {
            let cookie = req.headers.iter().find(|(k, _)| k == "cookie").map(|(_, v)| v.clone()).unwrap_or_default();
            if cookie.split("; ").any(|pair| pair == "SESSION=s1") { echo(req) } else { Reply::empty(401) }
        }
        "/keep" => Reply::empty(307).header("location", "/echo"),
        "/goto" => {
            let to = req.query.as_deref().and_then(|q| q.strip_prefix("to=")).unwrap_or("/echo");
            Reply::empty(302).header("location", &percent_decode(to))
        }
        "/loop" => Reply::empty(302).header("location", "/loop"),
        _ => echo(req),
    })
    .await
}

fn percent_decode(text: &str) -> String {
    text.replace("%3A", ":").replace("%2F", "/")
}

/// POST 的 302：改成 GET、去掉请求体，中途设的 SESSION 带到下一跳（Path 不匹配的 other 不带）；
/// 每一跳在 redirects 里，cookie() 能取到中途设的，url 是最后一跳的地址
#[tokio::test]
async fn form_login_carries_session_cookie() {
    let base = server().await;
    let resp = RequestConfig::with_body(Method::POST, format!("{base}/signin"), Form([("user", "a")]))
        .send::<Json<Value>>(&client().await)
        .await
        .unwrap();
    assert_eq!(resp.status, StatusCode::OK);
    assert_eq!(resp.body["method"], "GET");
    assert_eq!(resp.body["body"], "");
    assert_eq!(resp.body["headers"]["cookie"], "SESSION=s1");
    assert!(resp.body["headers"].get("content-type").is_none(), "{}", resp.body);
    assert_eq!(resp.url.path(), "/signin");
    assert_eq!(resp.final_url.path(), "/home");
    assert_eq!(resp.redirects.len(), 1);
    assert_eq!((resp.redirects[0].method.clone(), resp.redirects[0].status), (Method::POST, StatusCode::FOUND));
    assert_eq!(resp.redirects[0].url.path(), "/signin");
    assert_eq!(resp.cookie("SESSION"), Some("s1"));
    assert_eq!(resp.cookie("other"), Some("x"));
    assert_eq!(resp.cookie("missing"), None);
}

/// follow_redirects(false)：302 原样回来，redirects 是空的，cookie() 照样取得到
#[tokio::test]
async fn single_request_can_stop_following() {
    let base = server().await;
    let resp = RequestConfig::with_body(Method::POST, format!("{base}/signin"), Form([("user", "a")]))
        .follow_redirects(false)
        .non_success_as_err(false)
        .send::<Bytes>(&client().await)
        .await
        .unwrap();
    assert_eq!(resp.status, StatusCode::FOUND);
    assert!(resp.redirects.is_empty());
    assert_eq!(resp.cookie("SESSION"), Some("s1"));
}

/// 307 保持方法和请求体
#[tokio::test]
async fn temporary_redirect_keeps_method_and_body() {
    let base = server().await;
    let resp = RequestConfig::with_body(Method::POST, format!("{base}/keep"), Raw::new(ContentType::Plain, "hello"))
        .send::<Json<Value>>(&client().await)
        .await
        .unwrap();
    assert_eq!((resp.body["method"].as_str(), resp.body["body"].as_str()), (Some("POST"), Some("hello")));
}

/// 同一个 origin 带 Authorization、Cookie；跳到别的主机（127.0.0.1 和 localhost）都去掉；Referer 是上一跳的地址
#[tokio::test]
async fn credentials_dropped_across_origins() {
    let base = server().await;
    let client = client().await;
    let send = |to: String| {
        let client = client.clone();
        let url = format!("{base}/goto?to={}", to.replace(':', "%3A").replace('/', "%2F"));
        async move {
            RequestConfig::plain(Method::GET, url)
                .auth(Auth::Bearer("t".into()))
                .headers([("cookie", "mine=1")])
                .unwrap()
                .send::<Json<Value>>(&client)
                .await
                .unwrap()
        }
    };
    let same = send("/echo".to_owned()).await;
    assert_eq!(same.body["headers"]["authorization"], "Bearer t");
    assert_eq!(same.body["headers"]["cookie"], "mine=1");
    assert!(same.body["headers"]["referer"].as_str().unwrap().contains("/goto"));

    let other_host = base.replace("127.0.0.1", "localhost");
    let cross = send(format!("{other_host}/echo")).await;
    assert!(cross.body["headers"].get("authorization").is_none(), "{}", cross.body);
    assert!(cross.body["headers"].get("cookie").is_none(), "{}", cross.body);
}

/// 超过上限报 TooManyRedirects，走过的地址在 err_args 里；服务端收到的请求数是上限 + 1
#[tokio::test]
async fn exceeding_limit_is_error() {
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    let base = serve(move |_| {
        counter.fetch_add(1, Ordering::SeqCst);
        Reply::empty(302).header("location", "/loop")
    })
    .await;
    let client = ReqwestClient::from_config(&ReqwestConfig { max_redirects: 2, ..local_config() }, &Default::default())
        .await
        .unwrap();
    let err = RequestConfig::plain(Method::GET, format!("{base}/loop")).send::<Bytes>(&client).await.unwrap_err();
    assert!(err.is(HttpClientErr::TooManyRedirects), "{err:#}");
    assert_eq!(err.err_args()["urls"].as_array().unwrap().len(), 3);
    assert_eq!(hits.load(Ordering::SeqCst), 3);
}

/// client 的 max_redirects 是 0 时一律不跟随
#[tokio::test]
async fn zero_limit_never_follows() {
    let base = server().await;
    let client = ReqwestClient::from_config(&ReqwestConfig { max_redirects: 0, ..local_config() }, &Default::default())
        .await
        .unwrap();
    let resp = RequestConfig::plain(Method::GET, format!("{base}/loop"))
        .non_success_as_err(false)
        .send::<Bytes>(&client)
        .await
        .unwrap();
    assert_eq!(resp.status, StatusCode::FOUND);
}
