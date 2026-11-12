use base64::{engine::general_purpose::STANDARD, Engine};
use reqwest::Client;
use serde::{Deserialize, Serialize};

use crate::auth::state::{qq_login_identity, QqAuth};
use crate::error::{AppError, AppResult};
use crate::api::transport::FallbackHttp;

const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/136.0.0.0 Safari/537.36";

pub struct QqMusicClient {
    http: FallbackHttp,
    auth: Option<QqAuth>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QqSongUrl {
    pub url: Option<String>,
    pub bitrate: u64,
    pub format: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QqSearchResult {
    pub song_mid: String,
    pub media_mid: Option<String>,
    pub song_name: String,
    pub artists: Vec<String>,
    pub album_name: String,
    pub album_mid: Option<String>,
    pub singer_mid: Option<String>,
    pub duration_ms: u64,
}

#[derive(Debug, Deserialize)]
struct QqSearchResponse {
    data: Option<QqSearchData>,
}

#[derive(Debug, Deserialize)]
struct QqSearchData {
    song: Option<QqSearchSong>,
}

#[derive(Debug, Deserialize)]
struct QqSearchSong {
    list: Option<Vec<QqSongSummary>>,
}

#[derive(Debug, Deserialize)]
struct QqSongSummary {
    #[serde(rename = "songmid")]
    song_mid: String,
    #[serde(rename = "media_mid", default)]
    media_mid: Option<String>,
    #[serde(rename = "songname")]
    song_name: String,
    singer: Vec<QqArtist>,
    #[serde(rename = "albummid")]
    album_mid: Option<String>,
    #[serde(rename = "albumname")]
    album_name: Option<String>,
    interval: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct QqArtist {
    name: String,
    #[serde(default)]
    mid: Option<String>,
}

#[derive(Debug, Deserialize)]
struct QqLyricResponse {
    lyric: Option<String>,
    trans: Option<String>,
}

#[derive(Debug, Deserialize)]
struct QqVkeyEnvelope {
    req: Option<QqVkeyResponse>,
}

#[derive(Debug, Deserialize)]
struct QqVkeyResponse {
    data: Option<QqVkeyData>,
}

#[derive(Debug, Deserialize)]
struct QqVkeyData {
    sip: Option<Vec<String>>,
    midurlinfo: Option<Vec<QqMidUrlInfo>>,
}

#[derive(Debug, Deserialize)]
struct QqMidUrlInfo {
    purl: Option<String>,
    #[serde(default)]
    songmid: String,
    #[serde(default)]
    filename: String,
}

impl QqMusicClient {
    pub fn with_transport(http: FallbackHttp) -> Self {
        Self { http, auth: None }
    }

    pub fn new(http: &Client) -> Self {
        Self::with_transport(FallbackHttp::new(http, "qq"))
    }

    pub fn with_auth(mut self, auth: Option<QqAuth>) -> Self {
        self.auth = auth.filter(QqAuth::has_login);
        self
    }

    /// 验证当前网页登录态。QQ 网页个人页在未登录时会返回 code=1000，
    /// 登录成功则返回 code=0 及用户资料。
    pub async fn get_account_profile(&self) -> AppResult<QqAccountProfile> {
        let Some(auth) = self.auth.as_ref() else {
            return Err(AppError::Other("QQ Music login required".into()));
        };
        let (uin, key) = qq_login_identity(&auth.cookies)
            .ok_or_else(|| AppError::Other("QQ Music login required".into()))?;
        let cookie_header = format!("uin={uin}; qm_keyst={key}; qqmusic_key={key}");
        let response_text = self
            .http
            .send(|client| {
                client
                    .get("https://c6.y.qq.com/rsc/fcgi-bin/fcg_get_profile_homepage.fcg")
                    .query(&[
                        ("cid", "205360838"),
                        ("userid", uin),
                        ("format", "json"),
                        ("inCharset", "utf-8"),
                        ("outCharset", "utf-8"),
                        ("notice", "0"),
                        ("needNewCode", "0"),
                        ("loginUin", uin),
                        ("hostUin", "0"),
                        ("reqfrom", "1"),
                    ])
                    .header("User-Agent", USER_AGENT)
                    .header("Referer", "https://y.qq.com/")
                    .header("Cookie", cookie_header.as_str())
            })
            .await?
            .text()
            .await?;
        let value: serde_json::Value = serde_json::from_str(&unwrap_jsonp(&response_text)?)?;
        if value["code"].as_i64().unwrap_or(-1) != 0 {
            return Err(AppError::Other("QQ Music login expired or invalid".into()));
        }
        let data = &value["data"];
        let nickname = data["creator"]["nick"]
            .as_str()
            .or_else(|| data["profile"]["nickname"].as_str())
            .or_else(|| data["nickname"].as_str())
            .map(String::from);
        let avatar_url = data["creator"]["headpic"]
            .as_str()
            .or_else(|| data["creator"]["avatar"].as_str())
            .or_else(|| data["profile"]["avatarUrl"].as_str())
            .or_else(|| data["avatarUrl"].as_str())
            .map(String::from);
        Ok(QqAccountProfile { nickname, avatar_url })
    }

    pub async fn search(
        &self,
        keyword: &str,
        page: u32,
        limit: u32,
    ) -> AppResult<Vec<QqSearchResult>> {
        let limit_text = limit.to_string();
        let page_text = page.to_string();
        let resp_text = self
            .http
            .send(|client| {
                client
                    .get("https://c.y.qq.com/soso/fcgi-bin/client_search_cp")
                    .query(&[
                        ("format", "json"),
                        ("n", limit_text.as_str()),
                        ("p", page_text.as_str()),
                        ("w", keyword),
                        ("cr", "1"),
                        ("g_tk", "5381"),
                    ])
                    .header("User-Agent", USER_AGENT)
                    .header("Referer", "https://y.qq.com")
            })
            .await?
            .text()
            .await?;

        let value: QqSearchResponse = serde_json::from_str(&unwrap_jsonp(&resp_text)?)?;
        let songs = value
            .data
            .and_then(|d| d.song)
            .and_then(|s| s.list)
            .unwrap_or_default();

        Ok(songs
            .into_iter()
            .map(|song| {
                let singer_mid = song
                    .singer
                    .iter()
                    .find_map(|a| a.mid.as_deref().filter(|mid| !mid.is_empty()))
                    .map(String::from);
                QqSearchResult {
                    song_mid: song.song_mid,
                    media_mid: song.media_mid.filter(|mid| !mid.trim().is_empty()),
                    song_name: song.song_name,
                    artists: song.singer.into_iter().map(|a| a.name).collect(),
                    album_name: song.album_name.unwrap_or_default(),
                    album_mid: song.album_mid,
                    singer_mid,
                    duration_ms: song.interval.unwrap_or(0) * 1000,
                }
            })
            .collect())
    }

    pub async fn get_lyrics(&self, song_mid: &str) -> AppResult<(Option<String>, Option<String>)> {
        let response_text = self
            .http
            .send(|client| {
                client
                    .get("https://c.y.qq.com/lyric/fcgi-bin/fcg_query_lyric_new.fcg")
                    .query(&[
                        ("songmid", song_mid),
                        ("format", "json"),
                        ("inCharset", "utf8"),
                        ("outCharset", "utf-8"),
                        ("nobase64", "1"),
                        ("g_tk", "5381"),
                    ])
                    .header("User-Agent", USER_AGENT)
                    .header("Referer", "https://y.qq.com")
            })
            .await?
            .text()
            .await?;
        let response: QqLyricResponse = serde_json::from_str(&unwrap_jsonp(&response_text)?)?;

        Ok((
            decode_qq_lyric_payload(response.lyric),
            strip_untranslated_placeholder_lines(decode_qq_lyric_payload(response.trans)),
        ))
    }

    pub async fn get_song_url(&self, song_mid: &str, quality: &str) -> AppResult<QqSongUrl> {
        let media_mid = self.get_media_mid(song_mid).await.ok().flatten();
        let candidates = qq_filename_candidates(song_mid, media_mid.as_deref(), quality);
        let (uin, cookie_header) = self
            .auth
            .as_ref()
            .and_then(|auth| qq_login_identity(&auth.cookies))
            .map(|(uin, key)| (uin.to_string(), format!("uin={uin}; qm_keyst={key}; qqmusic_key={key}")))
            .unwrap_or_else(|| ("0".to_string(), String::new()));
        let logged_in = uin != "0";

        for (filename, bitrate, format) in candidates {
            let data = serde_json::json!({
                "comm": {
                    "uin": uin,
                    "format": "json",
                    "ct": 24,
                    "cv": 0,
                    "tmeLoginType": if logged_in { 2 } else { 0 }
                },
                "req": {
                    "module": "music.vkey.GetVkey",
                    "method": "UrlGetVkey",
                    "param": {
                        "guid": "10000",
                        "songmid": [song_mid],
                        "songtype": [0],
                        "filename": [filename],
                        "uin": uin,
                        "ctx": 0,
                        "loginflag": 1,
                        "platform": "20",
                        "refer": "y.qq.com"
                    }
                }
            });

            let data_text = data.to_string();
            let response_text = self
                .http
                .send(|client| {
                    let request = client
                        .get("https://u.y.qq.com/cgi-bin/musicu.fcg")
                        .query(&[("data", data_text.as_str())])
                        .header("User-Agent", USER_AGENT)
                        .header("Referer", "https://y.qq.com/");
                    if cookie_header.is_empty() {
                        request
                    } else {
                        request.header("Cookie", cookie_header.as_str())
                    }
                })
                .await?
                .text()
                .await?;

            let response: QqVkeyEnvelope = serde_json::from_str(&unwrap_jsonp(&response_text)?)?;
            let Some(data) = response.req.and_then(|r| r.data) else {
                continue;
            };
            let Some(info) = data
                .midurlinfo
                .unwrap_or_default()
                .into_iter()
                .find(|info| info.songmid.is_empty() || info.songmid == song_mid)
            else {
                continue;
            };
            let Some(purl) = info.purl.filter(|v| !v.trim().is_empty()) else {
                continue;
            };

            let base = data
                .sip
                .unwrap_or_default()
                .into_iter()
                .find(|s| s.starts_with("http"))
                .unwrap_or_else(|| "https://dl.stream.qqmusic.qq.com/".to_string());
            let url = if purl.starts_with("http") {
                purl
            } else {
                format!(
                    "{}{}",
                    base.trim_end_matches('/'),
                    ensure_leading_slash(&purl)
                )
            };

            let resolved_format = if !info.filename.is_empty() {
                format_from_filename(&info.filename).unwrap_or(format)
            } else {
                format
            };

            return Ok(QqSongUrl {
                url: Some(url),
                bitrate,
                format: resolved_format,
            });
        }

        Ok(QqSongUrl {
            url: None,
            bitrate: 0,
            format: String::new(),
        })
    }

    /// 搜索结果里的 songmid 不等于文件 media_mid；vkey 的 filename 必须用
    /// media_mid，否则部分歌曲会拿到 404 的地址。
    async fn get_media_mid(&self, song_mid: &str) -> AppResult<Option<String>> {
        let data = serde_json::json!({
            "comm": {"ct": 24, "cv": 0},
            "req": {
                "module": "music.pf_song_detail_svr",
                "method": "get_song_detail_yqq",
                "param": {"song_mid": song_mid}
            }
        });
        let data_text = data.to_string();
        let response_text = self
            .http
            .send(|client| {
                client
                    .get("https://u.y.qq.com/cgi-bin/musicu.fcg")
                    .query(&[("data", data_text.as_str())])
                    .header("User-Agent", USER_AGENT)
                    .header("Referer", "https://y.qq.com/")
            })
            .await?
            .text()
            .await?;
        let value: serde_json::Value = serde_json::from_str(&unwrap_jsonp(&response_text)?)?;
        Ok(value["req"]["data"]["track_info"]["file"]["media_mid"]
            .as_str()
            .map(str::trim)
            .filter(|mid| !mid.is_empty())
            .map(String::from))
    }
}

#[derive(Debug, Clone, Default)]
pub struct QqAccountProfile {
    pub nickname: Option<String>,
    pub avatar_url: Option<String>,
}

fn unwrap_jsonp(raw: &str) -> AppResult<String> {
    let trimmed = raw.trim();
    if trimmed.starts_with('{') {
        return Ok(trimmed.to_string());
    }

    let start = trimmed
        .find('{')
        .ok_or_else(|| AppError::Api("QQ search response missing JSON body".into()))?;
    let end = trimmed
        .rfind('}')
        .ok_or_else(|| AppError::Api("QQ search response missing JSON end".into()))?;
    if end <= start {
        return Err(AppError::Api("QQ search JSONP format invalid".into()));
    }

    Ok(trimmed[start..=end].to_string())
}

fn decode_qq_lyric_payload(input: Option<String>) -> Option<String> {
    let raw = input?.trim().to_string();
    if raw.is_empty() {
        return None;
    }

    let unescaped = html_unescape(&raw);
    if let Some(decoded) = decode_base64_lrc(&unescaped) {
        return Some(html_unescape(&decoded));
    }
    Some(unescaped)
}

// QQ 用只含 // 的一行表示这句未翻译，原样保留会在歌词视图里显示成整排斜杠
// 去掉时间标签后内容恰为 // 的行整行丢弃，其余翻译行仍各自对准原句
fn strip_untranslated_placeholder_lines(input: Option<String>) -> Option<String> {
    let source = input?;
    let filtered = source
        .lines()
        .filter(|line| {
            let content = match line.rfind(']') {
                Some(idx) => &line[idx + 1..],
                None => line,
            };
            content.trim() != "//"
        })
        .collect::<Vec<_>>()
        .join("\n");
    if filtered.trim().is_empty() {
        None
    } else {
        Some(filtered)
    }
}

fn decode_base64_lrc(value: &str) -> Option<String> {
    if !value.len().is_multiple_of(4) {
        return None;
    }
    if !value.chars().all(|c| {
        c.is_ascii_alphanumeric() || c == '+' || c == '/' || c == '=' || c == '\r' || c == '\n'
    }) {
        return None;
    }

    let decoded = STANDARD.decode(value.as_bytes()).ok()?;
    let as_text = String::from_utf8(decoded).ok()?;
    if as_text.contains('[') || as_text.contains('\n') || as_text.contains('\r') {
        return Some(as_text);
    }
    None
}

fn html_unescape(value: &str) -> String {
    value
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&quot;", "\"")
        .replace("&amp;", "&")
}

fn qq_filename_candidates(song_mid: &str, media_mid: Option<&str>, quality: &str) -> Vec<(String, u64, String)> {
    let ordered = match quality {
        "lossless" | "flac" => vec![
            ("F000", "flac", 999_000),
            ("M800", "mp3", 320_000),
            ("M500", "mp3", 128_000),
            ("C400", "m4a", 96_000),
        ],
        "high" | "exhigh" | "320k" => vec![
            ("M800", "mp3", 320_000),
            ("M500", "mp3", 128_000),
            ("C400", "m4a", 96_000),
        ],
        _ => vec![
            ("M500", "mp3", 128_000),
            ("C400", "m4a", 96_000),
            ("M800", "mp3", 320_000),
        ],
    };

    let file_mid = media_mid.filter(|mid| !mid.is_empty()).unwrap_or(song_mid);
    ordered
        .into_iter()
        .map(|(prefix, ext, bitrate)| {
            (
                format!("{}{}.{}", prefix, file_mid, ext),
                bitrate,
                ext.to_string(),
            )
        })
        .collect()
}

fn ensure_leading_slash(value: &str) -> String {
    if value.starts_with('/') {
        value.to_string()
    } else {
        format!("/{}", value)
    }
}

fn format_from_filename(filename: &str) -> Option<String> {
    filename.rsplit_once('.').map(|(_, ext)| ext.to_lowercase())
}

#[cfg(test)]
mod tests {
    use super::qq_filename_candidates;

    #[test]
    fn vkey_filenames_use_media_mid_when_available() {
        let names: Vec<String> = qq_filename_candidates(
            "002iuMFp4IQ8bN",
            Some("000atbo641nQ3b"),
            "high",
        )
        .into_iter()
        .map(|(filename, _, _)| filename)
        .collect();
        assert_eq!(names[0], "M800000atbo641nQ3b.mp3");
        assert!(names.iter().all(|name| !name.contains("002iuMFp4IQ8bN")));
    }

    #[test]
    fn vkey_filenames_fall_back_to_song_mid() {
        let names = qq_filename_candidates("002iuMFp4IQ8bN", None, "high");
        assert_eq!(names[0].0, "M800002iuMFp4IQ8bN.mp3");
    }
}
