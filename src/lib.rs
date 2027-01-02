use axum::{
    Json, Router,
    body::Body,
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderName, HeaderValue, Request, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use moviebox_tui::providers::moviebox::client::MovieBoxClient;
use moviebox_tui::providers::{
    MediaDetails, ProviderKind, Release, ResolutionIntent, SourceMirror,
};
use moviebox_tui::service::MovieBoxService;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;

mod config;
use config::{ConfigStore, MovieBoxConfig, find_array};

const INDEX: &str = include_str!("../static/index.html");

// Serve static/index.html from disk when present (UI edits need no rebuild)
async fn index() -> Html<String> {
    for p in ["static/index.html", "../../static/index.html"] {
        if let Ok(s) = std::fs::read_to_string(p) {
            return Html(s);
        }
    }
    Html(INDEX.to_string())
}

async fn auth(req: Request<Body>, next: Next) -> Response {
    use base64::Engine;
    if let Ok(pw) = std::env::var("MBW_PASSWORD") {
        let ok = req
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Basic "))
            .and_then(|b| {
                base64::engine::general_purpose::STANDARD
                    .decode(b.trim())
                    .ok()
            })
            .and_then(|b| String::from_utf8(b).ok())
            .map(|up| up.splitn(2, ':').nth(1).unwrap_or("") == pw)
            .unwrap_or(false);
        if !ok {
            return Response::builder()
                .status(StatusCode::UNAUTHORIZED)
                .header(header::WWW_AUTHENTICATE, "Basic realm=\"MovieBox Web\"")
                .body(Body::from("Login required"))
                .unwrap();
        }
    }
    next.run(req).await
}

#[derive(Clone)]
struct App {
    svc: Arc<MovieBoxService>,
    /// Raw MovieBox client for the detail/play-info/resource payloads the
    /// service layer no longer exposes (upstream made its client private).
    mb: MovieBoxClient,
    http: reqwest::Client,
    cfg: Arc<ConfigStore>,
}

type Res = Result<Json<Value>, (StatusCode, String)>;
fn err<E: ToString>(e: E) -> (StatusCode, String) {
    (StatusCode::BAD_GATEWAY, e.to_string())
}

fn prov(p: &Option<String>) -> ProviderKind {
    p.as_deref()
        .and_then(ProviderKind::parse)
        .unwrap_or(ProviderKind::MovieBox)
}

#[derive(Deserialize)]
struct SearchQ {
    q: String,
    page: Option<usize>,
    p: Option<String>,
}
#[derive(Deserialize)]
struct HomeQ {
    tab: Option<String>,
    page: Option<usize>,
}
#[derive(Deserialize)]
struct IdQ {
    id: String,
    p: Option<String>,
}
#[derive(Deserialize)]
struct StreamQ {
    id: String,
    season: Option<usize>,
    episode: Option<usize>,
    p: Option<String>,
}
#[derive(Deserialize)]
struct ProxyQ {
    dl: Option<String>,
    name: Option<String>,
    url: String,
    /// base64(json [[k,v],...])
    h: Option<String>,
}
#[derive(Deserialize, Serialize)]
struct DashRelay {
    base_url: String,
    headers: Vec<(String, String)>,
}
#[derive(Deserialize)]
struct DebugQ {
    id: String,
    season: Option<usize>,
    episode: Option<usize>,
}

async fn search(State(a): State<App>, Query(q): Query<SearchQ>) -> Res {
    let items = a
        .svc
        .search_typed(prov(&q.p), &q.q, q.page.unwrap_or(1))
        .await
        .map_err(err)?;
    Ok(Json(serde_json::to_value(items).map_err(err)?))
}

async fn home(State(a): State<App>, Query(q): Query<HomeQ>) -> Res {
    let (items, _m) = a
        .svc
        .homepage(q.tab.as_deref().unwrap_or("2"), q.page.unwrap_or(0))
        .await
        .map_err(err)?;
    Ok(Json(serde_json::to_value(items).map_err(err)?))
}

async fn details(State(a): State<App>, Query(q): Query<IdQ>) -> Res {
    let d: MediaDetails = a.svc.details_typed(prov(&q.p), &q.id).await.map_err(err)?;
    Ok(Json(serde_json::to_value(d).map_err(err)?))
}

/// Upstream sometimes answers with a short "update the app" clip instead of
/// the media. Never offer that clip as a playable source.
fn is_notice_url(url: &str, cfg: &MovieBoxConfig) -> bool {
    let u = url.to_ascii_lowercase();
    cfg.notice_patterns
        .iter()
        .any(|pattern| !pattern.is_empty() && u.contains(pattern.as_str()))
}

/// The upgrade clip is ~23 seconds and <1 MB, while full episodes/movies are
/// much larger. Catch copies that use a CDN/URL we do not know yet.
fn is_notice_media(
    url: Option<&str>,
    duration_secs: Option<u64>,
    size_bytes: Option<u64>,
    cfg: &MovieBoxConfig,
) -> bool {
    if url.is_some_and(|u| is_notice_url(u, cfg)) {
        return true;
    }
    let small = size_bytes.is_some_and(|s| s > 0 && s <= cfg.notice_max_bytes);
    let short = duration_secs.is_some_and(|d| d > 0 && d <= cfg.notice_max_duration_secs);
    small && (short || duration_secs.is_none())
}

fn is_media_url(url: &str, cfg: &MovieBoxConfig) -> bool {
    let u = url.to_ascii_lowercase();
    u.starts_with("http")
        && !is_notice_url(url, cfg)
        && cfg
            .media_extensions
            .iter()
            .any(|ext| !ext.is_empty() && u.contains(ext.as_str()))
}

fn release_is_notice(release: &Release, cfg: &MovieBoxConfig) -> bool {
    is_notice_media(release.direct_url(), None, release.size_bytes, cfg)
}

fn field_str<'a>(value: &'a Value, field: &str) -> Option<&'a str> {
    value
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn json_usize(v: &Value) -> Option<usize> {
    v.as_u64()
        .map(|n| n as usize)
        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
}

fn json_size(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| {
        v.as_str()
            .and_then(|s| s.trim().replace([',', '_'], "").parse().ok())
    })
}

fn json_quality(v: &Value) -> Option<String> {
    if let Some(n) = v.as_u64() {
        Some(format!("{n}p"))
    } else if let Some(n) = v.as_i64() {
        Some(format!("{n}p"))
    } else {
        v.as_str()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }
}

fn detector_releases_from(
    details: &Value,
    se: usize,
    ep: usize,
    ua: &str,
    language: Option<&str>,
    cfg: &MovieBoxConfig,
) -> Vec<Release> {
    let mut out = Vec::new();
    // Primary configured paths first, then the known fallbacks. This is what
    // makes playback self-heal when MovieBox renames fields / restructures the
    // payload: we probe the alternatives before giving up.
    for detector_path in cfg.detector_paths() {
        let Some(detectors) = find_array(details, std::slice::from_ref(&detector_path)) else {
            continue;
        };
        for det in detectors {
            let det_codec = field_str(det, &cfg.codec_field);
            let det_uploader = field_str(det, &cfg.uploader_field).unwrap_or("MovieBox");
            let det_source = field_str(det, &cfg.source_field)
                .map(str::to_string)
                .unwrap_or_else(|| {
                    cfg.source_fields()
                        .get(1)
                        .and_then(|f| field_str(det, f).map(str::to_string))
                        .unwrap_or_else(|| "MovieBox".to_string())
                });
            let entries = det
                .get(&cfg.resolution_list_field)
                .and_then(Value::as_array)
                .or_else(|| {
                    cfg.entries_keys()
                        .get(1)
                        .and_then(|k| det.get(k).and_then(Value::as_array))
                });
            let Some(entries) = entries else {
                continue;
            };

            for entry in entries {
                let entry_se = entry
                    .get(&cfg.season_field)
                    .and_then(json_usize)
                    .or_else(|| {
                        cfg.season_fields()
                            .get(1)
                            .and_then(|f| entry.get(f).and_then(json_usize))
                    });
                let entry_ep = cfg
                    .episode_fields()
                    .iter()
                    .find_map(|field| entry.get(field).and_then(json_usize))
                    .or_else(|| {
                        cfg.episode_fields()
                            .get(1)
                            .and_then(|field| entry.get(field).and_then(json_usize))
                    });
                if se != 0 || ep != 0 {
                    if entry_se != Some(se) || entry_ep != Some(ep) {
                        continue;
                    }
                }

                let Some(link) = cfg.link_keys().iter().find_map(|field| {
                    entry
                        .get(field)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                }) else {
                    continue;
                };
                if !is_media_url(link, cfg) {
                    continue;
                }

                let quality = entry
                    .get(&cfg.quality_field)
                    .and_then(json_quality)
                    .or_else(|| {
                        cfg.quality_fields()
                            .get(1)
                            .and_then(|f| entry.get(f).and_then(json_quality))
                    });
                let codec = field_str(entry, &cfg.codec_field)
                    .map(str::to_string)
                    .or_else(|| {
                        cfg.codec_fields()
                            .get(1)
                            .and_then(|f| field_str(entry, f).map(str::to_string))
                    })
                    .or_else(|| det_codec.map(str::to_string));
                let size_bytes = entry.get(&cfg.size_field).and_then(json_size).or_else(|| {
                    cfg.size_fields()
                        .get(1)
                        .and_then(|f| entry.get(f).and_then(json_size))
                });
                let duration_secs = entry.get("duration").and_then(json_usize).map(|d| d as u64);
                if is_notice_media(Some(link), duration_secs, size_bytes, cfg) {
                    continue;
                }
                let resource_id = cfg.resource_id_fields.iter().find_map(|field| {
                    entry.get(field).and_then(|v| {
                        v.as_str()
                            .map(str::to_string)
                            .or_else(|| v.as_u64().map(|n| n.to_string()))
                    })
                });
                let filename = field_str(entry, &cfg.title_field)
                    .map(str::to_string)
                    .or_else(|| {
                        cfg.title_fields()
                            .get(1)
                            .and_then(|f| field_str(entry, f).map(str::to_string))
                    })
                    .unwrap_or_else(|| match &quality {
                        Some(q) => format!("{det_source} {q}"),
                        None => det_source.clone(),
                    });
                let label = field_str(entry, &cfg.uploader_field)
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        cfg.uploader_fields()
                            .get(1)
                            .and_then(|f| field_str(entry, f).map(str::to_string))
                            .unwrap_or_else(|| det_uploader.to_string())
                    });

                out.push(Release {
                    provider: ProviderKind::MovieBox,
                    filename,
                    quality,
                    codec,
                    language: language.map(str::to_string),
                    size_bytes,
                    season: entry_se,
                    episode: entry_ep,
                    mirrors: vec![SourceMirror {
                        label,
                        resolver_url: link.to_string(),
                        headers: vec![("User-Agent".to_string(), ua.to_string())],
                        direct_file: true,
                    }],
                    resource_id,
                });
            }
        }
    }

    out.sort_by(|x, y| {
        y.resolution_u64()
            .cmp(&x.resolution_u64())
            .then_with(|| y.size_bytes.cmp(&x.size_bytes))
    });
    out.dedup_by(|x, y| x.quality == y.quality && x.size_bytes == y.size_bytes);
    out
}

/// Read the real media links from the subject details payload.
///
/// `play-info` and `resource` currently return a 23 second upgrade clip, but
/// `resourceDetectors[].resolutionList[]` still carries the actual signed
/// `*.hakunaymatata.com` files. Building releases from those links restores
/// playback without touching the upstream crate.
///
/// A few parent movie entries (for example the original-audio Interstellar
/// result) have no detector links of their own. Their `dubs` list points at the
/// per-language subjects that do, so try those before giving up and label the
/// releases with the dub language.
async fn detector_releases_with_cfg(
    a: &App,
    details: &Value,
    id: &str,
    se: usize,
    ep: usize,
    ua: &str,
    cfg: &MovieBoxConfig,
) -> Vec<Release> {
    let out = detector_releases_from(details, se, ep, ua, None, cfg);
    if !out.is_empty() || se != 0 || ep != 0 || !cfg.fallback_to_dubs {
        return out;
    }

    let Some(dubs) = find_array(details, &cfg.dubs_paths) else {
        return out;
    };
    for dub in dubs.iter().take(cfg.max_dub_fallbacks.min(50)) {
        let Some(sid) = dub.get(&cfg.dub_subject_field).and_then(Value::as_str) else {
            continue;
        };
        if sid.is_empty() || sid == id {
            continue;
        }
        let Ok(d) = a.mb.get_details(sid).await else {
            continue;
        };
        let language = dub
            .get(&cfg.dub_language_field)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let rels = detector_releases_from(&d, se, ep, ua, language, cfg);
        if !rels.is_empty() {
            return rels;
        }
    }
    out
}

/// MovieBox's web player endpoint still returns the real episode files when the
/// native `play-info`/`resource` APIs only send the upgrade-notice clip. This
/// is what makes series playback work. It needs the visitor token, a matching
/// `Referer`, and the subject's `detailPath`.
const WEB_PLAY_UA: &str = "Mozilla/5.0 (Linux; Android 15; Pixel 9) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/154.0.0.0 Mobile Safari/537.36";

fn moviebox_detail_path(details: &Value) -> Option<String> {
    details
        .get("detailPath")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            details
                .get("detailUrl")
                .and_then(Value::as_str)
                .and_then(|u| u.split('?').next())
                .map(|u| u.trim_end_matches('/'))
                .and_then(|u| u.rsplit('/').next())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
}

/// Current MovieBox web API requires the browser's anti-bot headers. The
/// suffix on these values is a Latin-1 NBSP (`0xA0`), not an ASCII space and
/// not the two-byte UTF-8 encoding of U+00A0. Without the exact bytes the play
/// endpoint returns only the 23-second upgrade notice (or an empty stream list).
fn web_anti_bot_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    for (name, value) in [
        ("x-fetch-thief", b"everyday\xa0".as_slice()),
        ("x-fetch-thief1", b"everyday1\xa0".as_slice()),
        ("x-fetc-url", b"h5sec\xa0".as_slice()),
    ] {
        if let Ok(value) = HeaderValue::from_bytes(value) {
            headers.insert(HeaderName::from_static(name), value);
        }
    }
    for (name, value) in [
        ("x-vip-restrict", "1"),
        ("x-no-high-risk-restrict", "1"),
        ("x-watch-restrict", "0"),
        ("accept", "application/json"),
        ("x-client-info", "{\"timezone\":\"UTC\"}"),
        ("x-request-lang", "en"),
    ] {
        headers.insert(
            HeaderName::from_static(name),
            HeaderValue::from_static(value),
        );
    }
    headers
}

/// Extract `detailPath` from the web detail endpoint payload. The path lives at
/// `data.subject.detailPath` today; also accept the shallow fallbacks.
fn web_detail_path_from_payload(payload: &Value) -> Option<String> {
    let data = payload.get("data").unwrap_or(payload);
    data.get("subject")
        .and_then(moviebox_detail_path)
        .or_else(|| moviebox_detail_path(data))
        .or_else(|| moviebox_detail_path(payload))
}

/// Resolve the canonical web `detailPath` (and visitor token) for a subject.
/// The mobile details payload no longer includes `detailPath`/`detailUrl`, so
/// the web endpoint keyed by subject ID is the source of truth.
async fn web_detail_for(
    a: &App,
    subject_id: &str,
    cfg: &MovieBoxConfig,
) -> Option<(String, Option<String>)> {
    let site = cfg.web_play_referer.trim_end_matches('/');
    for domain in &cfg.web_play_domains {
        let Ok(mut url) = reqwest::Url::parse(&format!("{domain}{}", cfg.web_detail_path)) else {
            continue;
        };
        url.query_pairs_mut().append_pair("subjectId", subject_id);
        let request =
            a.mb.http_client()
                .get(url)
                .header("User-Agent", WEB_PLAY_UA)
                .header("Referer", format!("{site}/"))
                .headers(web_anti_bot_headers())
                .timeout(std::time::Duration::from_secs(8));
        let Ok(response) = request.send().await else {
            continue;
        };
        if !response.status().is_success() {
            continue;
        }
        let token = response
            .headers()
            .get("x-user")
            .and_then(|v| v.to_str().ok())
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .and_then(|value| {
                value
                    .get("token")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .filter(|token| !token.is_empty());
        let Ok(payload) = response.json::<Value>().await else {
            continue;
        };
        if let Some(detail_path) = web_detail_path_from_payload(&payload) {
            return Some((detail_path, token));
        }
    }
    None
}

fn quality_from_resolutions(v: &Value) -> Option<String> {
    if let Some(s) = v.as_str() {
        if let Some(best) = s
            .split(',')
            .filter_map(|part| part.trim().parse::<u32>().ok())
            .max()
        {
            return Some(format!("{best}p"));
        }
    }
    json_quality(v)
}

fn web_play_release(
    out: &mut Vec<Release>,
    item: &Value,
    title: &str,
    se: usize,
    ep: usize,
    language: Option<&str>,
    referer: &str,
    dash: bool,
    cfg: &MovieBoxConfig,
) {
    let Some(url) = item
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|u| u.starts_with("http"))
    else {
        return;
    };
    if is_notice_url(url, cfg) {
        return;
    }
    let duration_secs = item.get("duration").and_then(json_usize).map(|d| d as u64);
    let size_bytes = item.get("size").and_then(json_size);
    if is_notice_media(Some(url), duration_secs, size_bytes, cfg) {
        return;
    }
    let quality = item
        .get("resolutions")
        .or_else(|| item.get("resolution"))
        .and_then(quality_from_resolutions);
    let codec = item
        .get("codecName")
        .and_then(Value::as_str)
        .map(str::to_string);
    let resource_id = item.get("id").map(|v| {
        v.as_str()
            .map(str::to_string)
            .unwrap_or_else(|| v.to_string())
    });
    let mut headers = vec![
        ("User-Agent".to_string(), WEB_PLAY_UA.to_string()),
        ("Referer".to_string(), referer.to_string()),
    ];
    // DASH/HLS streams are gated by a signed request header returned alongside
    // the manifest URL (usually X-MB-Token with an Edge-Cache-Cookie value).
    if let (Some(key), Some(value)) = (
        item.get("signHeaderKey")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        item.get("signCookie")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    ) {
        headers.push((key.to_string(), value.to_string()));
    }
    let filename = match &quality {
        Some(q) => format!("{title} {q}"),
        None => title.to_string(),
    };
    out.push(Release {
        provider: ProviderKind::MovieBox,
        filename,
        quality,
        codec,
        language: language.map(str::to_string),
        size_bytes,
        season: (se != 0).then_some(se),
        episode: (ep != 0).then_some(ep),
        mirrors: vec![SourceMirror {
            label: if dash {
                "MovieBox DASH"
            } else {
                "MovieBox Web"
            }
            .to_string(),
            resolver_url: url.to_string(),
            headers,
            direct_file: true,
        }],
        resource_id,
    });
}

fn web_play_payload_releases(
    payload: &Value,
    details: &Value,
    se: usize,
    ep: usize,
    language: Option<&str>,
    referer: &str,
    cfg: &MovieBoxConfig,
) -> Vec<Release> {
    let data = payload.get("data").unwrap_or(payload);
    let title = details
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("MovieBox");
    let mut out = Vec::new();
    let mut mp4 = 0usize;
    for item in data
        .get("streams")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let before = out.len();
        web_play_release(&mut out, item, title, se, ep, language, referer, false, cfg);
        if out.len() > before {
            mp4 += 1;
        }
    }
    // DASH is a last resort: browsers cannot play .mpd, but external players can.
    if mp4 == 0 {
        for item in data
            .get("dash")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            web_play_release(&mut out, item, title, se, ep, language, referer, true, cfg);
        }
    }
    out.sort_by(|x, y| {
        y.resolution_u64()
            .cmp(&x.resolution_u64())
            .then_with(|| y.size_bytes.cmp(&x.size_bytes))
    });
    out.dedup_by(|x, y| x.quality == y.quality && x.size_bytes == y.size_bytes);
    out
}

async fn web_play_for(
    a: &App,
    details: &Value,
    se: usize,
    ep: usize,
    language: Option<&str>,
    cfg: &MovieBoxConfig,
) -> Vec<Release> {
    if !cfg.web_play {
        return Vec::new();
    }
    let Some(subject_id) = details.get("subjectId").and_then(Value::as_str) else {
        return Vec::new();
    };
    // The mobile details payload no longer carries detailPath/detailUrl. Ask
    // the web detail endpoint for the canonical slug and visitor token; fall
    // back to any path already present in the payload if the lookup fails.
    let (detail_path, token) = match web_detail_for(a, subject_id, cfg).await {
        Some((path, token)) => (path, token),
        None => match moviebox_detail_path(details) {
            Some(path) => (path, None),
            None => return Vec::new(),
        },
    };
    // The play API expects the full detail-page Referer (it rejects a bare
    // origin with an empty stream list). The CDN only serves the media when
    // the Referer comes from the current site origin, not an API host.
    let site = cfg.web_play_referer.trim_end_matches('/');
    let page_referer = format!("{site}/movies/{detail_path}");
    let media_referer = format!("{site}/");

    for domain in &cfg.web_play_domains {
        let Ok(mut url) = reqwest::Url::parse(&format!("{domain}{}", cfg.web_play_path)) else {
            continue;
        };
        url.query_pairs_mut()
            .append_pair("subjectId", subject_id)
            .append_pair("detailPath", &detail_path)
            .append_pair("streamSignType", "1")
            .append_pair("supportCodecs[hevc]", "1")
            .append_pair("supportCodecs[h264]", "1")
            .append_pair("seep", "all");
        if se != 0 {
            url.query_pairs_mut().append_pair("se", &se.to_string());
        }
        if ep != 0 {
            url.query_pairs_mut().append_pair("ep", &ep.to_string());
        }
        let mut request =
            a.mb.http_client()
                .get(url)
                .header("User-Agent", WEB_PLAY_UA)
                .header("Referer", &page_referer)
                .headers(web_anti_bot_headers())
                .timeout(std::time::Duration::from_secs(8));
        if let Some(token) = token.as_deref() {
            request = request.header("Authorization", format!("Bearer {token}"));
        }
        let response = request.send().await;
        let Ok(response) = response else {
            continue;
        };
        if !response.status().is_success() {
            continue;
        }
        let Ok(payload) = response.json::<Value>().await else {
            continue;
        };
        let releases =
            web_play_payload_releases(&payload, details, se, ep, language, &media_referer, cfg);
        if !releases.is_empty() {
            return releases;
        }
        // A successful reply with no streams means the episode is locked, not
        // that the host is down. Do not hammer the other domains.
        break;
    }
    Vec::new()
}

/// Fetch real series/episode files through the web player, falling back to the
/// original-audio dub subject when the localized subject has no streams.
async fn moviebox_web_releases(a: &App, id: &str, se: usize, ep: usize) -> Vec<Release> {
    a.cfg.maybe_refresh();
    let cfg = a.cfg.current();
    let details = match a.mb.get_details(id).await {
        Ok(details) => details,
        Err(_) => return Vec::new(),
    };
    let out = web_play_for(a, &details, se, ep, None, &cfg.moviebox).await;
    if !out.is_empty() || !cfg.moviebox.fallback_to_dubs {
        return out;
    }

    let Some(dubs) = find_array(&details, &cfg.moviebox.dubs_paths) else {
        return out;
    };
    for dub in dubs.iter().take(cfg.moviebox.max_dub_fallbacks.min(6)) {
        let Some(sid) = dub
            .get(&cfg.moviebox.dub_subject_field)
            .and_then(Value::as_str)
        else {
            continue;
        };
        if sid.is_empty() || sid == id {
            continue;
        }
        let Ok(dub_details) = a.mb.get_details(sid).await else {
            continue;
        };
        let language = dub
            .get(&cfg.moviebox.dub_language_field)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let releases = web_play_for(a, &dub_details, se, ep, language, &cfg.moviebox).await;
        if !releases.is_empty() {
            return releases;
        }
    }
    out
}

async fn moviebox_detector_releases(a: &App, id: &str, se: usize, ep: usize) -> Vec<Release> {
    let ua = a.mb.user_agent().to_string();
    a.cfg.maybe_refresh();
    let cfg = a.cfg.current();

    let Ok(details) = a.mb.get_details(id).await else {
        return Vec::new();
    };
    let out = detector_releases_with_cfg(a, &details, id, se, ep, &ua, &cfg.moviebox).await;
    if !out.is_empty() || se != 0 || ep != 0 {
        return out;
    }

    // No links at all. The remote rules may be stale; fetch them once without
    // blocking normal playback for more than a moment, then re-parse the same
    // details payload (no extra MovieBox request).
    if a.cfg.stale() && a.cfg.refresh_now().await {
        let fresh = a.cfg.current();
        if !Arc::ptr_eq(&cfg, &fresh) {
            return detector_releases_with_cfg(a, &details, id, se, ep, &ua, &fresh.moviebox).await;
        }
    }
    out
}

/// Fetch the real files for ONE resolution (recovering from the upgrade-notice clip).
async fn moviebox_res(a: &App, id: &str, se: usize, ep: usize, res: u32) -> Vec<Release> {
    use moviebox_tui::providers::moviebox::adapt;
    let c = &a.mb;
    let cfg = a.cfg.current();
    let ua = c.user_agent().to_string();
    let mut pages = vec![ep.saturating_sub(1) / 20 + 1];
    if pages[0] != 1 {
        pages.push(1);
    }
    let mut out: Vec<Release> = Vec::new();
    for pg in pages {
        let Ok((items, _)) = c.fetch_resource_page(id, se, ep, res, pg).await else {
            continue;
        };
        for item in items {
            let mut rel = adapt::moviebox_resource_item_to_release(&item);
            if (se != 0 || ep != 0) && (rel.season != Some(se) || rel.episode != Some(ep)) {
                continue;
            }
            if rel.mirrors.is_empty() {
                let origin = item
                    .get("resourceLink")
                    .or_else(|| item.get("url"))
                    .and_then(Value::as_str)
                    .filter(|u| adapt::is_deprecation_notice_url(u));
                let (Some(rid), Some(origin)) = (rel.resource_id.clone(), origin) else {
                    continue;
                };
                let Ok(payload) = c.get_resource_position(id, &rid, origin).await else {
                    continue;
                };
                let data = payload.get("data").unwrap_or(&payload);
                let Some(list) = data.get("list").and_then(Value::as_array) else {
                    continue;
                };
                // lenient: same resource id, or the only entry returned
                let pick = list
                    .iter()
                    .find(|i| {
                        adapt::moviebox_resource_item_to_release(i)
                            .resource_id
                            .as_deref()
                            == Some(rid.as_str())
                    })
                    .or(if list.len() == 1 { list.first() } else { None });
                let Some(pick) = pick else { continue };
                let cand = adapt::moviebox_resource_item_to_release(pick);
                let Some(url) = cand.direct_url().map(str::to_string) else {
                    continue;
                };
                if !url.starts_with("http") || adapt::is_deprecation_notice_url(&url) {
                    continue;
                }
                rel.mirrors = cand.mirrors;
                for m in &mut rel.mirrors {
                    m.direct_file = true;
                    m.headers = vec![("User-Agent".to_string(), ua.clone())];
                }
            }
            if release_is_notice(&rel, &cfg.moviebox) {
                continue;
            }
            out.push(rel);
        }
        if !out.is_empty() {
            break;
        }
    }
    out
}

/// Resolutions MovieBox lists for this subject. Upstream dropped this helper
/// in the v0.1.32 refactor, so read `collectionResolutions` off the resource
/// listing ourselves (same endpoint the old fork used).
async fn fetch_collection_resolutions(mb: &MovieBoxClient, subject_id: &str) -> Vec<u32> {
    let path = format!(
        "/wefeed-mobile-bff/subject-api/resource?subjectId={}&page=1&perPage=20",
        subject_id
    );
    let Ok(res) = mb.get(&path).await else {
        return Vec::new();
    };
    fn push_resolution(resolutions: &mut Vec<u32>, v: Option<&Value>) {
        if let Some(r) = v.and_then(Value::as_u64)
            && r > 0
            && !resolutions.contains(&(r as u32))
        {
            resolutions.push(r as u32);
        }
    }
    let mut resolutions: Vec<u32> = Vec::new();
    if let Some(cols) = res.get("collectionResolutions").and_then(Value::as_array) {
        for col in cols {
            push_resolution(&mut resolutions, col.get("resolution"));
        }
    }
    if resolutions.is_empty()
        && let Some(list) = res.get("list").and_then(Value::as_array)
    {
        for item in list {
            push_resolution(&mut resolutions, item.get("resolution"));
        }
    }
    resolutions.sort_by(|a, b| b.cmp(a));
    if resolutions.is_empty() {
        resolutions = vec![1080, 720, 480, 360];
    }
    resolutions
}

/// All resolutions (1080p/720p/480p/...) that are not already in `have`, fetched in parallel.
async fn moviebox_fallback(
    a: &App,
    id: &str,
    se: usize,
    ep: usize,
    have: &std::collections::HashSet<String>,
) -> Vec<Release> {
    let mut resolutions = fetch_collection_resolutions(&a.mb, id).await;
    if resolutions.is_empty() {
        resolutions.push(0);
    }
    resolutions.retain(|r| *r == 0 || !have.contains(&format!("{r}p")));
    let lists =
        futures::future::join_all(resolutions.iter().map(|r| moviebox_res(a, id, se, ep, *r)))
            .await;
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for rel in lists.into_iter().flatten() {
        if let Some(u) = rel.direct_url() {
            if !seen.insert(u.split('?').next().unwrap_or(u).to_string()) {
                continue;
            }
        }
        out.push(rel);
    }
    out
}

async fn fetch_releases(
    a: &App,
    p: ProviderKind,
    id: &str,
    se: usize,
    ep: usize,
) -> Result<Vec<Release>, String> {
    let s = &a.svc;
    match p {
        ProviderKind::MovieBox => {
            // Prefer the detector links: play-info/resource currently return the
            // upgrade clip, while the details payload still exposes the real
            // signed files.
            let detector = moviebox_detector_releases(a, id, se, ep).await;
            if !detector.is_empty() {
                return Ok(detector);
            }

            // Native play-info/resource still return the upgrade clip for
            // series. The web player endpoint has the real files.
            let web = moviebox_web_releases(a, id, se, ep).await;
            if !web.is_empty() {
                return Ok(web);
            }

            let cfg = a.cfg.current();
            let main = s
                .episode_streams(ProviderKind::MovieBox, id, se, ep)
                .await
                .map(|items| {
                    items
                        .into_iter()
                        .filter(|r| !release_is_notice(r, &cfg.moviebox))
                        .collect::<Vec<_>>()
                });
            // resolutions we already have as real (non-DASH) files
            let have: std::collections::HashSet<String> = main
                .as_ref()
                .map(|v| {
                    v.iter()
                        .filter(|r| !r.direct_url().unwrap_or("").contains(".mpd"))
                        .filter_map(|r| r.quality.clone())
                        .collect()
                })
                .unwrap_or_default();
            let extra: Vec<Release> = moviebox_fallback(a, id, se, ep, &have)
                .await
                .into_iter()
                .filter(|r| !release_is_notice(r, &cfg.moviebox))
                .collect();
            match main {
                Ok(mut v) => {
                    v.retain(|r| !release_is_notice(r, &cfg.moviebox));
                    let mut seen: std::collections::HashSet<String> = v
                        .iter()
                        .filter_map(|r| r.direct_url())
                        .map(|u| u.split('?').next().unwrap_or(u).to_string())
                        .collect();
                    for r in extra {
                        let key = r
                            .direct_url()
                            .map(|u| u.split('?').next().unwrap_or(u).to_string());
                        if key.map_or(true, |k| seen.insert(k)) {
                            v.push(r);
                        }
                    }
                    v.sort_by(|x, y| y.resolution_u64().cmp(&x.resolution_u64()));
                    if v.is_empty() {
                        return Err(if se != 0 || ep != 0 {
                            "MovieBox only returned the 23-second upgrade clip for this episode. Try 4KHDHub/Dramachi from the provider menu, or update the app."
                                .to_string()
                        } else {
                            "MovieBox only returned the 23-second upgrade clip. Try another quality or provider."
                                .to_string()
                        });
                    }
                    Ok(v)
                }
                Err(e) => {
                    if !extra.is_empty() {
                        let mut v = extra;
                        v.sort_by(|x, y| y.resolution_u64().cmp(&x.resolution_u64()));
                        return Ok(v);
                    }
                    // surface the real upstream errors instead of a generic message
                    let pi = a.mb.get_play_info(id, se, ep).await;
                    let rs =
                        a.mb.get(&moviebox_tui::providers::moviebox::resource_page_path(
                            id, se, ep, 0, 1,
                        ))
                        .await;
                    let detail = format!(
                        "{e} | play-info: {} | resources: {}",
                        short_err(&pi),
                        short_err(&rs)
                    );
                    if se != 0 || ep != 0 {
                        Err(format!(
                            "MovieBox has no direct link for this episode. Switch to 4KHDHub or Dramachi from the provider menu (sliders icon). [{detail}]"
                        ))
                    } else {
                        Err(detail)
                    }
                }
            }
        }
        ProviderKind::FourKHdHub
        | ProviderKind::Dramachi
        | ProviderKind::BdixCircleFtp
        | ProviderKind::BdixDhakaFlix => s
            .episode_streams(p, id, se, ep)
            .await
            .map_err(|e| e.to_string()),
        ProviderKind::Addons => Err("Addons not supported here".into()),
    }
}

fn short_err<E: std::fmt::Display>(r: &Result<serde_json::Value, E>) -> String {
    match r {
        Ok(j) => {
            let t = j.to_string();
            format!("ok(no streams) {}", t.chars().take(160).collect::<String>())
        }
        Err(e) => e.to_string(),
    }
}

async fn streams(State(a): State<App>, Query(q): Query<StreamQ>) -> Res {
    let rels = fetch_releases(
        &a,
        prov(&q.p),
        &q.id,
        q.season.unwrap_or(0),
        q.episode.unwrap_or(0),
    )
    .await
    .map_err(err)?;
    let out: Vec<Value> = rels
        .iter()
        .filter_map(|r| {
            let m = r.mirrors.first()?;
            let hdrs = serde_json::to_vec(&m.headers).ok()?;
            // 4KHDHub mirrors are landing pages and MovieBox links are signed,
            // so both are re-resolved on demand via /api/resolve.
            let is_moviebox = r.provider == ProviderKind::MovieBox;
            let rel = if is_moviebox || r.provider == ProviderKind::FourKHdHub {
                serde_json::to_vec(r).ok().map(|b| base64_encode(&b))
            } else {
                None
            };
            Some(json!({
                "rel": rel,
                "sid": if is_moviebox { Some(q.id.clone()) } else { None },
                "quality": r.quality,
                "language": r.language,
                "size": r.size_bytes,
                "filename": r.filename,
                "rid": r.resource_id,
                "url": m.resolver_url,
                "h": base64_encode(&hdrs),
            }))
        })
        .collect();
    Ok(Json(Value::Array(out)))
}

/// Match a freshly fetched MovieBox release to the specific variant selected
/// by the user. Resource IDs can be shared across resolutions, so they are
/// only a useful fallback when the selected release has no variant metadata.
fn same_moviebox_release(candidate: &Release, selected: &Release) -> bool {
    if selected.quality.is_some() || selected.size_bytes.is_some() {
        return (selected.quality.is_none() || candidate.quality == selected.quality)
            && (selected.size_bytes.is_none() || candidate.size_bytes == selected.size_bytes);
    }
    selected.resource_id.is_some() && candidate.resource_id == selected.resource_id
}

#[derive(Deserialize)]
struct ResolveIn {
    rel: String,
    sid: Option<String>,
    season: Option<usize>,
    episode: Option<usize>,
}
async fn resolve(State(a): State<App>, Json(b): Json<ResolveIn>) -> Res {
    let bytes = base64_decode(&b.rel).ok_or_else(|| err("bad release"))?;
    let rel: Release = serde_json::from_slice(&bytes).map_err(err)?;

    if rel.provider == ProviderKind::MovieBox {
        if let Some(sid) = b.sid.as_deref().filter(|s| !s.is_empty()) {
            let se = b.season.unwrap_or(0);
            let ep = b.episode.unwrap_or(0);
            let same_release = |r: &Release| same_moviebox_release(r, &rel);
            let fresh = moviebox_detector_releases(&a, sid, se, ep).await;
            let web = if fresh.iter().any(|r| same_release(r)) {
                Vec::new()
            } else {
                moviebox_web_releases(&a, sid, se, ep).await
            };
            let found = fresh
                .iter()
                .find(|r| same_release(r))
                .or_else(|| web.iter().find(|r| same_release(r)));
            if let Some(found) = found {
                let m = found.mirrors.first().ok_or_else(|| err("no mirror"))?;
                let h = serde_json::to_vec(&m.headers).map_err(err)?;
                return Ok(Json(json!({
                    "url": m.resolver_url,
                    "h": base64_encode(&h),
                    "label": m.label,
                })));
            }
        }
        let m = rel.mirrors.first().ok_or_else(|| err("no mirror"))?;
        let h = serde_json::to_vec(&m.headers).map_err(err)?;
        return Ok(Json(json!({
            "url": m.resolver_url,
            "h": base64_encode(&h),
            "label": m.label,
        })));
    }

    let ps = a
        .svc
        .resolve_fourk_release(&rel, ResolutionIntent::Playback)
        .await
        .map_err(err)?;
    let h = serde_json::to_vec(&ps.headers).map_err(err)?;
    Ok(Json(
        json!({"url": ps.url, "h": base64_encode(&h), "label": ps.source_label}),
    ))
}

#[derive(Deserialize)]
struct SubQ {
    id: String,
    rid: Option<String>,
    sib: Option<String>,
    season: Option<usize>,
    episode: Option<usize>,
}
/// Subtitle list (MovieBox): [{name, url}]; the page fetches `url` through /proxy
async fn subs(State(a): State<App>, Query(q): Query<SubQ>) -> Json<Value> {
    let sib: Vec<String> = q
        .sib
        .unwrap_or_default()
        .split(',')
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    let list = a
        .svc
        .get_ext_captions(
            &q.id,
            q.rid.as_deref().unwrap_or(""),
            &sib,
            q.season.unwrap_or(0),
            q.episode.unwrap_or(0),
        )
        .await
        .unwrap_or_default();
    Json(Value::Array(
        list.iter()
            .map(|s| {
                json!({
                    "name": moviebox_tui::tui::text::sanitize_language_label(&s.name),
                    "url": s.url,
                })
            })
            .collect(),
    ))
}

async fn providers() -> Json<Value> {
    Json(Value::Array(
        ProviderKind::ENABLED
            .iter()
            .map(|p| json!({"id": p.cache_key(), "label": p.label()}))
            .collect(),
    ))
}

async fn config_info(State(a): State<App>) -> Json<Value> {
    Json(a.cfg.info())
}

async fn config_refresh(State(a): State<App>) -> Json<Value> {
    let _ = a.cfg.refresh_now().await;
    Json(a.cfg.info())
}

fn version_parts(v: &str) -> Vec<u64> {
    v.trim()
        .trim_start_matches('v')
        .split('.')
        .map(|part| {
            part.chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
                .parse()
                .unwrap_or(0)
        })
        .collect()
}

/// True when `current` is older than `latest` (numeric dotted comparison).
fn version_is_older(current: &str, latest: &str) -> bool {
    let a = version_parts(current);
    let b = version_parts(latest);
    for i in 0..a.len().max(b.len()) {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        if x != y {
            return x < y;
        }
    }
    false
}

/// Fetch the latest published GitHub release tag (e.g. "v1.0.6" -> "1.0.6").
/// Used as the source of truth for the update prompt so a renamed/new release
/// is picked up automatically instead of relying on a manually edited rules file.
async fn github_latest_release(http: &reqwest::Client) -> Option<String> {
    let url = "https://api.github.com/repos/MasadMoral/moviebox-web/releases/latest";
    let response = http
        .get(url)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .timeout(std::time::Duration::from_secs(3))
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let body: Value = response.json().await.ok()?;
    let tag = body.get("tag_name")?.as_str()?.trim().to_string();
    Some(tag.trim_start_matches('v').to_string())
}

async fn version_info(State(a): State<App>) -> Json<Value> {
    let cfg = a.cfg.current();
    let current = env!("CARGO_PKG_VERSION");
    let latest = github_latest_release(&a.http).await.unwrap_or_default();
    let latest = if latest.trim().is_empty() {
        cfg.latest_version.trim().to_string()
    } else {
        latest
    };
    Json(json!({
        "version": current,
        "latest_version": latest,
        "latest_url": cfg.latest_url,
        "message": cfg.update_message,
        "update_available": !latest.is_empty() && version_is_older(current, &latest),
    }))
}

/// The quickest way to see what the app actually receives from MovieBox.
/// Open this in a browser while the server is running:
/// `/api/debug/moviebox?id=SUBJECT_ID&season=1&episode=1`
async fn debug_moviebox(State(a): State<App>, Query(q): Query<DebugQ>) -> Res {
    let se = q.season.unwrap_or(0);
    let ep = q.episode.unwrap_or(0);
    let details = a.mb.get_details(&q.id).await.map_err(err)?;
    let play_info = a.mb.get_play_info(&q.id, se, ep).await;
    let resources =
        a.mb.get(&moviebox_tui::providers::moviebox::resource_page_path(
            &q.id, se, ep, 0, 1,
        ))
        .await;
    let cfg = a.cfg.current();
    let parsed = detector_releases_from(&details, se, ep, a.mb.user_agent(), None, &cfg.moviebox);
    // For series the detector payload often has an empty resolutionList; the
    // real episode links live behind resource-position. Probe every resolution
    // so a failed episode can be diagnosed from the browser.
    let mut resource_probes = Vec::new();
    if se != 0 || ep != 0 {
        let resolutions = fetch_collection_resolutions(&a.mb, &q.id).await;
        for resolution in resolutions {
            let probe = match a.mb.fetch_resource_page(&q.id, se, ep, resolution, 1).await {
                Ok((items, pager)) => {
                    let mut matches = Vec::new();
                    for item in items.iter().filter(|item| {
                        use moviebox_tui::providers::moviebox::adapt;
                        let rel = adapt::moviebox_resource_item_to_release(item);
                        rel.season == Some(se) && rel.episode == Some(ep)
                    }) {
                        let rid = item
                            .get("resourceId")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let origin = item
                            .get("resourceLink")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let recovered = if rid.is_empty() || origin.is_empty() {
                            Value::Null
                        } else {
                            match a.mb.get_resource_position(&q.id, &rid, &origin).await {
                                Ok(payload) => payload,
                                Err(e) => json!({"error": e.to_string()}),
                            }
                        };
                        matches.push(json!({"item": item, "recovered": recovered}));
                    }
                    json!({
                        "resolution": resolution,
                        "page_items": items.len(),
                        "pager": pager,
                        "matches": matches,
                    })
                }
                Err(e) => json!({"resolution": resolution, "error": e.to_string()}),
            };
            resource_probes.push(probe);
        }
    }
    let web_releases = moviebox_web_releases(&a, &q.id, se, ep).await;
    Ok(Json(json!({
        "id": q.id,
        "season": se,
        "episode": ep,
        "config_version": cfg.version,
        "details": details,
        "play_info": play_info.as_ref().ok(),
        "play_info_error": play_info.as_ref().err().map(ToString::to_string),
        "resources": resources.as_ref().ok(),
        "resources_error": resources.as_ref().err().map(ToString::to_string),
        "parsed_releases": serde_json::to_value(&parsed).unwrap_or(Value::Null),
        "web_play_releases": serde_json::to_value(&web_releases).unwrap_or(Value::Null),
        "resource_probes": resource_probes,
    })))
}

#[derive(Deserialize)]
struct SugQ {
    q: String,
    p: Option<String>,
}
async fn suggest(State(a): State<App>, Query(q): Query<SugQ>) -> Json<Value> {
    let items = a
        .svc
        .search_typed(prov(&q.p), &q.q, 1)
        .await
        .unwrap_or_default();
    let mut seen = std::collections::HashSet::new();
    let out: Vec<Value> = items
        .into_iter()
        .filter(|i| seen.insert(i.id.value.clone()))
        .take(8)
        .map(|i| {
            json!({
                "id": i.id.value,
                "title": i.title,
                "year": i.year,
                "poster": i.poster_url,
                "type": if i.media_type == moviebox_tui::providers::MediaType::Series { "series" } else { "movie" },
            })
        })
        .collect();
    Json(Value::Array(out))
}

fn base64_encode(b: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
}
fn base64_decode(s: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(s)
        .ok()
}

fn proxy_response(up: reqwest::Response, download: bool, filename: Option<String>) -> Response {
    let mut out = Response::builder().status(up.status());
    for name in [
        header::CONTENT_TYPE,
        header::CONTENT_LENGTH,
        header::CONTENT_RANGE,
        header::ACCEPT_RANGES,
    ] {
        if let Some(v) = up.headers().get(&name) {
            out = out.header(name, v.clone());
        }
    }
    if download {
        let name: String = filename
            .unwrap_or_else(|| "video.mp4".into())
            .chars()
            .map(|c| {
                if c.is_alphanumeric() || " ._-()[]".contains(c) {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        out = out.header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{name}\""),
        );
    }
    out.body(Body::from_stream(up.bytes_stream()))
        .unwrap_or_else(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response())
}

fn is_dash_url(url: &str) -> bool {
    reqwest::Url::parse(url)
        .map(|u| u.path().to_ascii_lowercase().ends_with(".mpd"))
        .unwrap_or_else(|_| {
            url.split(['?', '#'])
                .next()
                .unwrap_or(url)
                .ends_with(".mpd")
        })
}

fn dash_directory(url: &str) -> Option<String> {
    let mut parsed = reqwest::Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let path = parsed.path();
    let directory = path.rsplit_once('/')?.0;
    parsed.set_path(&format!("{directory}/"));
    parsed.set_query(None);
    parsed.set_fragment(None);
    Some(parsed.to_string())
}

fn rewrite_dash_manifest(
    body: &[u8],
    url: &str,
    headers: Vec<(String, String)>,
) -> Option<Vec<u8>> {
    let body = std::str::from_utf8(body).ok()?;
    let base_url = dash_directory(url)?;
    let token = serde_json::to_vec(&DashRelay { base_url, headers }).ok()?;
    let token = base64_encode(&token);
    let root_start = body.find("<MPD")?;
    let root_end = body[root_start..].find('>')? + root_start + 1;
    let mut rewritten = String::with_capacity(body.len() + token.len() + 40);
    rewritten.push_str(&body[..root_end]);
    rewritten.push_str(&format!("\n<BaseURL>/dash/{token}/</BaseURL>"));
    rewritten.push_str(&body[root_end..]);
    Some(rewritten.into_bytes())
}

/// Range-aware passthrough; DASH manifests get a local base URL so their
/// relative media segments are relayed with the same signed request headers.
async fn proxy(State(a): State<App>, Query(q): Query<ProxyQ>, req: HeaderMap) -> Response {
    let is_dash = is_dash_url(&q.url);
    let headers =
        q.h.as_deref()
            .and_then(base64_decode)
            .and_then(|h| serde_json::from_slice::<Vec<(String, String)>>(&h).ok())
            .unwrap_or_default();
    let mut rb = a.http.get(&q.url);
    for (k, v) in &headers {
        rb = rb.header(k, v);
    }
    if !is_dash && let Some(r) = req.get(header::RANGE) {
        rb = rb.header(header::RANGE, r);
    }
    let up = match rb.send().await {
        Ok(r) => r,
        Err(e) => return (StatusCode::BAD_GATEWAY, e.to_string()).into_response(),
    };
    if is_dash && up.status().is_success() {
        let status = up.status();
        let bytes = match up.bytes().await {
            Ok(bytes) => bytes,
            Err(e) => return (StatusCode::BAD_GATEWAY, e.to_string()).into_response(),
        };
        if let Some(manifest) = rewrite_dash_manifest(&bytes, &q.url, headers) {
            return Response::builder()
                .status(status)
                .header(header::CONTENT_TYPE, "application/dash+xml")
                .header(header::CONTENT_LENGTH, manifest.len())
                .body(Body::from(manifest))
                .unwrap_or_else(|e| {
                    (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response()
                });
        }
        return Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, "application/dash+xml")
            .body(Body::from(bytes))
            .unwrap_or_else(|e| {
                (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response()
            });
    }
    proxy_response(up, q.dl.is_some(), q.name)
}

async fn dash_proxy(
    Path((token, path)): Path<(String, String)>,
    State(a): State<App>,
    req: HeaderMap,
) -> Response {
    let Some(bytes) = base64_decode(&token) else {
        return (StatusCode::BAD_REQUEST, "invalid DASH relay token").into_response();
    };
    let relay: DashRelay = match serde_json::from_slice(&bytes) {
        Ok(relay) => relay,
        Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    };
    let base = match reqwest::Url::parse(&relay.base_url) {
        Ok(base) if matches!(base.scheme(), "http" | "https") => base,
        _ => return (StatusCode::BAD_REQUEST, "invalid DASH relay base URL").into_response(),
    };
    let target = match base.join(&path) {
        Ok(target) if target.origin() == base.origin() => target,
        _ => return (StatusCode::BAD_REQUEST, "invalid DASH segment path").into_response(),
    };
    let mut rb = a.http.get(target);
    for (k, v) in relay.headers {
        rb = rb.header(k, v);
    }
    if let Some(r) = req.get(header::RANGE) {
        rb = rb.header(header::RANGE, r);
    }
    match rb.send().await {
        Ok(up) => proxy_response(up, false, None),
        Err(e) => (StatusCode::BAD_GATEWAY, e.to_string()).into_response(),
    }
}

/// Run the server. `wait_init`: try to open the MovieBox session (max 10s) before binding.
pub async fn serve(addr: String, wait_init: bool) -> std::io::Result<()> {
    let mb = MovieBoxClient::new();
    let svc = Arc::new(MovieBoxService::new().with_provider(Arc::new(mb.clone())));
    if wait_init {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(10), mb.init()).await;
        let _ = tokio::time::timeout(std::time::Duration::from_secs(10), svc.init_moviebox()).await;
    } else {
        let c = mb.clone();
        let svc2 = svc.clone();
        tokio::spawn(async move {
            let _ = c.init().await;
            let _ = svc2.init_moviebox().await;
        });
    }
    let http = reqwest::Client::builder().build().unwrap();
    let cfg = Arc::new(ConfigStore::new());
    // Fetch rules in the background; startup and requests keep using the
    // bundled/cached copy, so a slow network never delays the app.
    cfg.maybe_refresh();
    let app = Router::new()
        .route("/", get(index))
        .route("/api/search", get(search))
        .route("/api/home", get(home))
        .route("/api/details", get(details))
        .route("/api/streams", get(streams))
        .route("/api/providers", get(providers))
        .route("/api/config", get(config_info))
        .route("/api/version", get(version_info))
        .route("/api/config/refresh", post(config_refresh))
        .route("/api/debug/moviebox", get(debug_moviebox))
        .route("/api/subs", get(subs))
        .route("/api/resolve", post(resolve))
        .route("/api/suggest", get(suggest))
        .route("/proxy", get(proxy))
        .route("/dash/{token}/{*path}", get(dash_proxy))
        .with_state(App { svc, mb, http, cfg });
    // optional MBW_PASSWORD (HTTP basic auth, any username)
    let app = app.layer(middleware::from_fn(auth));
    if std::env::var("MBW_PASSWORD").is_ok() {
        println!("Password protection: ON");
    } else if !addr.starts_with("127.") && !addr.starts_with("localhost") {
        println!(
            "WARNING: listening on {addr} without MBW_PASSWORD - anyone who can reach it can use it!"
        );
    }
    println!("Open http://{addr} in your browser");
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    axum::serve(listener, app).await
}

// ---------- C ABI for the Android app (Flutter calls this through dart:ffi) ----------
static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Starts the server on 127.0.0.1:`port` in a background thread. `data_dir` is the app's
/// private files folder (used for the session/cache). Returns 0 on success, 1 if already running.
///
/// # Safety
/// `data_dir` must be a valid NUL-terminated string (or null).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mbw_start(port: u16, data_dir: *const std::os::raw::c_char) -> i32 {
    if STARTED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return 1;
    }
    if !data_dir.is_null() {
        if let Ok(dir) = unsafe { std::ffi::CStr::from_ptr(data_dir) }.to_str() {
            // the library finds its cache/session folders through these
            unsafe {
                std::env::set_var("HOME", dir);
                std::env::set_var("XDG_CONFIG_HOME", format!("{dir}/config"));
                std::env::set_var("XDG_CACHE_HOME", format!("{dir}/cache"));
                std::env::set_var("XDG_DATA_HOME", format!("{dir}/data"));
            }
        }
    }
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        if let Err(e) = rt.block_on(serve(format!("127.0.0.1:{port}"), false)) {
            eprintln!("moviebox-web server stopped: {e}");
            STARTED.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    });
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn detector_parser_uses_real_signed_links_only() {
        let payload = json!({
            "data": {
                "resourceDetectors": [{
                    "codecName": "h264",
                    "uploadBy": "uploader",
                    "source": "vegamovies",
                    "resolutionList": [
                        {
                            "resolution": 720,
                            "size": "1809858130",
                            "resourceId": "abc",
                            "resourceLink": "https://bcdn.hakunaymatata.com/vegamovies/x.mp4?sign=a&t=1",
                            "title": "Example"
                        },
                        {
                            "resolution": 480,
                            "size": "824720",
                            "resourceId": "def",
                            "resourceLink": "https://macdn.aoneroom.com/other/2026/10/10/notice.mp4",
                            "title": "Notice"
                        },
                        {
                            "resolution": 360,
                            "size": "204190718",
                            "resourceId": "ghi",
                            "resourceLink": "https://vegamovies.market/abc/Example-360P",
                            "title": "Landing page"
                        }
                    ]
                }]
            }
        });

        let releases = detector_releases_from(
            &payload,
            0,
            0,
            "TestAgent/1.0",
            None,
            &MovieBoxConfig::default(),
        );
        assert_eq!(releases.len(), 1);
        assert_eq!(releases[0].quality.as_deref(), Some("720p"));
        assert_eq!(releases[0].size_bytes, Some(1_809_858_130));
        assert_eq!(releases[0].resource_id.as_deref(), Some("abc"));
        assert!(releases[0].mirrors[0].direct_file);
        assert_eq!(
            releases[0].mirrors[0].headers,
            vec![("User-Agent".to_string(), "TestAgent/1.0".to_string())]
        );
    }

    #[test]
    fn detector_parser_filters_requested_episode() {
        let payload = json!({
            "data": {
                "resourceDetectors": [{
                    "uploadBy": "uploader",
                    "resolutionList": [
                        {
                            "se": 1, "ep": 1, "resolution": 1080, "size": "900000000",
                            "resourceId": "111", "resourceLink": "https://bcdn.hakunaymatata.com/ep1.mp4?sign=a&t=1"
                        },
                        {
                            "se": 1, "ep": 2, "resolution": 1080, "size": "800000000",
                            "resourceId": "222", "resourceLink": "https://bcdn.hakunaymatata.com/ep2.mp4?sign=b&t=1"
                        }
                    ]
                }]
            }
        });

        let releases = detector_releases_from(
            &payload,
            1,
            2,
            "TestAgent/1.0",
            None,
            &MovieBoxConfig::default(),
        );
        assert_eq!(releases.len(), 1);
        assert_eq!(releases[0].resource_id.as_deref(), Some("222"));
        assert_eq!(releases[0].season, Some(1));
        assert_eq!(releases[0].episode, Some(2));
    }

    #[test]
    fn detector_parser_follows_remote_rule_names() {
        let payload = json!({
            "result": {
                "rows": [{
                    "codec": "hevc",
                    "uploader": "AnotherUploader",
                    "origin": "MirrorSite",
                    "links": [{
                        "file": "https://cdn.example/movie.mkv?sign=a&t=1",
                        "height": 1080,
                        "bytes": "523456789",
                        "uuid": "remote-1",
                        "name": "Remote title",
                        "uploader": "Encoder"
                    }]
                }]
            }
        });

        let mut rules = MovieBoxConfig::default();
        rules.detectors_paths = vec!["result.rows".into()];
        rules.resolution_list_field = "links".into();
        rules.link_fields = vec!["file".into()];
        rules.quality_field = "height".into();
        rules.size_field = "bytes".into();
        rules.codec_field = "codec".into();
        rules.resource_id_fields = vec!["uuid".into()];
        rules.title_field = "name".into();
        rules.uploader_field = "uploader".into();
        rules.season_field = "season".into();
        rules.episode_fields = vec!["part".into()];
        rules.media_extensions = vec![".mkv".into()];

        let releases = detector_releases_from(&payload, 0, 0, "TestAgent/1.0", None, &rules);
        assert_eq!(releases.len(), 1);
        assert_eq!(releases[0].quality.as_deref(), Some("1080p"));
        assert_eq!(releases[0].size_bytes, Some(523456789));
        assert_eq!(releases[0].resource_id.as_deref(), Some("remote-1"));
        assert_eq!(releases[0].filename, "Remote title");
        assert_eq!(releases[0].mirrors[0].label, "Encoder");
        assert_eq!(releases[0].codec.as_deref(), Some("hevc"));
    }
    #[test]
    fn detector_parser_falls_back_to_alternative_field_names() {
        let payload = json!({
            "data": {
                "resourceDetectors": [{
                    "uploader": "uploader",
                    "source": "source",
                    "links": [{
                        "season": 1, "episode": 2, "height": 1080, "bytes": "523456789",
                        "uuid": "remote-1", "name": "Remote title", "uploader": "Encoder",
                        "file": "https://cdn.example/movie.mkv?sign=a&t=1"
                    }]
                }]
            }
        });

        let releases = detector_releases_from(
            &payload,
            1,
            2,
            "TestAgent/1.0",
            None,
            &MovieBoxConfig::default(),
        );
        assert_eq!(releases.len(), 1);
        assert_eq!(releases[0].quality.as_deref(), Some("1080p"));
        assert_eq!(releases[0].size_bytes, Some(523456789));
        assert_eq!(releases[0].filename, "Remote title");
        assert_eq!(releases[0].mirrors[0].label, "Encoder");
        assert!(releases[0].mirrors[0].direct_file);
    }

    #[test]
    fn moviebox_resolve_matches_selected_quality_when_resource_ids_are_shared() {
        let payload = json!({
            "data": {
                "resourceDetectors": [{
                    "resolutionList": [
                        {
                            "resolution": 1080,
                            "size": "900000000",
                            "resourceId": "shared-id",
                            "resourceLink": "https://cdn.example/video-1080.mp4?sign=a&t=1"
                        },
                        {
                            "resolution": 720,
                            "size": "500000000",
                            "resourceId": "shared-id",
                            "resourceLink": "https://cdn.example/video-720.mp4?sign=b&t=1"
                        }
                    ]
                }]
            }
        });
        let releases = detector_releases_from(
            &payload,
            0,
            0,
            "TestAgent/1.0",
            None,
            &MovieBoxConfig::default(),
        );
        let selected = releases
            .iter()
            .find(|r| r.quality.as_deref() == Some("720p"))
            .expect("720p variant");
        let resolved = releases
            .iter()
            .find(|r| same_moviebox_release(r, selected))
            .expect("matching selected variant");

        assert_eq!(resolved.quality.as_deref(), Some("720p"));
        assert_eq!(resolved.size_bytes, Some(500_000_000));
        assert!(resolved.mirrors[0].resolver_url.contains("video-720.mp4"));
    }

    #[test]
    fn version_comparison_handles_dotted_versions() {
        assert!(version_is_older("1.0.4", "1.0.5"));
        assert!(!version_is_older("1.0.5", "1.0.5"));
        assert!(version_is_older("1.0.5", "1.0.6"));
        assert!(version_is_older("1.0.9", "1.0.10"));
        assert!(version_is_older("v1.0.4", "1.0.5"));
        assert!(!version_is_older("1.2", "1.1.9"));
    }

    #[test]
    fn notice_clip_is_rejected_by_size_even_with_a_new_url() {
        let payload = json!({
            "data": {
                "resourceDetectors": [{
                    "resolutionList": [
                        {
                            "resolution": 1080, "size": "824720",
                            "resourceId": "notice",
                            "resourceLink": "https://new-cdn.example/update-app.mp4"
                        },
                        {
                            "resolution": 1080, "size": "900000000",
                            "resourceId": "real",
                            "resourceLink": "https://new-cdn.example/movie.mp4"
                        },
                        {
                            "resolution": 720, "size": "50000000", "duration": 40,
                            "resourceId": "short-but-real",
                            "resourceLink": "https://new-cdn.example/short.mp4"
                        }
                    ]
                }]
            }
        });

        let releases = detector_releases_from(
            &payload,
            0,
            0,
            "TestAgent/1.0",
            None,
            &MovieBoxConfig::default(),
        );
        assert_eq!(releases.len(), 2);
        assert!(
            releases
                .iter()
                .all(|r| r.resource_id.as_deref() != Some("notice"))
        );
        assert!(
            releases
                .iter()
                .any(|r| r.resource_id.as_deref() == Some("short-but-real"))
        );
    }

    #[test]
    fn web_play_parser_extracts_series_episode_streams() {
        let details = json!({
            "title": "Example Show",
            "subjectId": "123",
            "detailUrl": "https://movie-box.co/detail/example-show-abc"
        });
        let payload = json!({
            "code": 0,
            "data": {
                "streams": [
                    {
                        "id": "1",
                        "url": "https://bcdn.hakunaymatata.com/sd.mp4?sign=x",
                        "resolutions": "360",
                        "size": "187953280",
                        "codecName": "h264"
                    },
                    {
                        "id": "2",
                        "url": "https://bcdn.hakunaymatata.com/hd.mp4?sign=y",
                        "resolutions": "1080",
                        "size": "1499268646",
                        "codecName": "h264"
                    },
                    {
                        "id": "3",
                        "url": "https://macdn.aoneroom.com/other/notice.mp4",
                        "resolutions": "480",
                        "size": "5"
                    }
                ],
                "dash": [{
                    "url": "https://cdn.example/index.mpd",
                    "resolutions": "1080,720,480",
                    "size": "1263719178"
                }]
            }
        });

        let releases = web_play_payload_releases(
            &payload,
            &details,
            1,
            2,
            None,
            "https://movieboxwatch.com/",
            &MovieBoxConfig::default(),
        );
        assert_eq!(releases.len(), 2);
        assert_eq!(releases[0].quality.as_deref(), Some("1080p"));
        assert_eq!(releases[0].size_bytes, Some(1499268646));
        assert_eq!(releases[0].season, Some(1));
        assert_eq!(releases[0].episode, Some(2));
        assert_eq!(releases[0].mirrors[0].label, "MovieBox Web");
        assert!(releases[0].mirrors[0].direct_file);
        assert_eq!(releases[0].mirrors[0].headers[1].0, "Referer");
        assert_eq!(
            releases[0].mirrors[0].headers[1].1,
            "https://movieboxwatch.com/"
        );
        assert!(
            releases
                .iter()
                .all(|r| !r.mirrors[0].resolver_url.contains("macdn.aoneroom.com"))
        );
        assert_eq!(
            moviebox_detail_path(&details).as_deref(),
            Some("example-show-abc")
        );
    }

    #[test]
    fn web_detail_payload_extracts_nested_detail_path() {
        let payload = json!({
            "code": 0,
            "data": {
                "subject": {
                    "subjectId": "8906247916759695608",
                    "detailPath": "avatar-WLDIi21IUBa"
                }
            }
        });
        assert_eq!(
            web_detail_path_from_payload(&payload).as_deref(),
            Some("avatar-WLDIi21IUBa")
        );
        let shallow = json!({"data": {"detailPath": "from-data"}});
        assert_eq!(
            web_detail_path_from_payload(&shallow).as_deref(),
            Some("from-data")
        );
        let url_only = json!({
            "data": {
                "subject": {
                    "detailUrl": "https://movieboxwatch.com/movies/from-url-Xy"
                }
            }
        });
        assert_eq!(
            web_detail_path_from_payload(&url_only).as_deref(),
            Some("from-url-Xy")
        );
        let missing = json!({"data": {"subject": {"subjectId": "1"}}});
        assert!(web_detail_path_from_payload(&missing).is_none());
    }

    #[test]
    fn web_anti_bot_headers_use_latin1_nbsp_suffixes() {
        let headers = web_anti_bot_headers();
        assert_eq!(
            headers.get("x-fetch-thief").unwrap().as_bytes(),
            b"everyday\xa0"
        );
        assert_eq!(
            headers.get("x-fetch-thief1").unwrap().as_bytes(),
            b"everyday1\xa0"
        );
        assert_eq!(headers.get("x-fetc-url").unwrap().as_bytes(), b"h5sec\xa0");
        assert_eq!(headers.get("x-vip-restrict").unwrap(), "1");
        assert_eq!(headers.get("x-no-high-risk-restrict").unwrap(), "1");
        assert_eq!(headers.get("x-watch-restrict").unwrap(), "0");
        assert_eq!(headers.get("accept").unwrap(), "application/json");
        assert_eq!(
            headers.get("x-client-info").unwrap(),
            "{\"timezone\":\"UTC\"}"
        );
        assert_eq!(headers.get("x-request-lang").unwrap(), "en");
    }

    #[test]
    fn dash_proxy_rewrites_manifest_base_and_preserves_signing_headers() {
        let manifest = br#"<?xml version="1.0"?><MPD xmlns="urn:mpeg:dash:schema:mpd:2011"><Period><SegmentTemplate initialization="init-$RepresentationID$.m4s" media="chunk-$Number$.m4s"/></Period></MPD>"#;
        let headers = vec![(
            "X-MB-Token".to_string(),
            "Edge-Cache-Cookie=signature".to_string(),
        )];
        let rewritten = rewrite_dash_manifest(
            manifest,
            "https://cdn.example/dash/title/index_web.mpd?expires=123",
            headers.clone(),
        )
        .expect("valid DASH manifest should be rewritten");
        let rewritten = String::from_utf8(rewritten).unwrap();
        let marker = "<BaseURL>/dash/";
        let token = rewritten
            .split_once(marker)
            .and_then(|(_, tail)| tail.split_once("/</BaseURL>").map(|(token, _)| token))
            .expect("rewritten manifest should contain a DASH relay base URL");
        let relay: DashRelay = serde_json::from_slice(&base64_decode(token).unwrap()).unwrap();
        assert_eq!(relay.base_url, "https://cdn.example/dash/title/");
        assert_eq!(relay.headers, headers);
        assert!(rewritten.contains("<BaseURL>/dash/"));
        assert!(rewritten.contains("initialization=\"init-$RepresentationID$.m4s\""));
        assert!(is_dash_url("https://cdn.example/index.mpd?signature=abc"));
    }

    #[test]
    fn web_play_parser_includes_signed_dash_header() {
        let details = json!({
            "title": "Example Show",
            "subjectId": "123",
            "detailPath": "example-show-abc"
        });
        let payload = json!({
            "code": 0,
            "data": {
                "streams": [],
                "dash": [{
                    "url": "https://sbcdnw.hakunaymatata.com/dash/123/index.mpd",
                    "resolutions": "480",
                    "size": "158863197",
                    "codecName": "hevc",
                    "signHeaderKey": "X-MB-Token",
                    "signCookie": "Edge-Cache-Cookie=urlprefix=x:sign=y:"
                }]
            }
        });

        let releases = web_play_payload_releases(
            &payload,
            &details,
            1,
            1,
            None,
            "https://movieboxwatch.com/",
            &MovieBoxConfig::default(),
        );
        assert_eq!(releases.len(), 1);
        let headers = &releases[0].mirrors[0].headers;
        assert!(
            headers
                .iter()
                .any(|(k, v)| k == "X-MB-Token" && v == "Edge-Cache-Cookie=urlprefix=x:sign=y:")
        );
    }
}
