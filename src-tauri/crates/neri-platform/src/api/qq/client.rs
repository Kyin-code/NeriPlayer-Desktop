use rand::Rng;
use reqwest::{Client, RequestBuilder};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::Duration;

use super::lyric::lyrics_from_play_lyric_info;
use super::parsing::{
    parse_legacy_songs, parse_musicu_songs, parse_qq_json, search_with_fallback, QqFailure,
    SearchBackend,
};
use crate::api::transport::FallbackHttp;
use crate::auth::state::{qq_encrypt_uin_cookie, qq_login_identity, QqAuth};
use neri_common::error::{AppError, AppResult};

const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/136.0.0.0 Safari/537.36";
const WEB_ORIGIN: &str = "https://y.qq.com";
const WEB_REFERER: &str = "https://y.qq.com/";
const MUSICU_URL: &str = "https://u.y.qq.com/cgi-bin/musicu.fcg";
const LEGACY_SEARCH_URL: &str = "https://c.y.qq.com/soso/fcgi-bin/client_search_cp";
// 网页端身份：安卓 App 的 cv 会让搜索返回 code=0 的空列表
const WEB_CT: u32 = 11;
const WEB_CV: &str = "1003006";
const MAX_RETRIES: u32 = 2;
const RETRY_BACKOFF: Duration = Duration::from_millis(500);

pub struct QqMusicClient {
    http: FallbackHttp,
    auth: Option<QqAuth>,
    musicu_url: String,
    legacy_search_url: String,
    retry_backoff: Duration,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QqSongUrl {
    pub url: Option<String>,
    pub bitrate: u64,
    pub format: String,
    pub requires_login: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QqSearchResult {
    pub song_mid: String,
    pub song_name: String,
    pub artists: Vec<String>,
    pub album_name: String,
    pub album_mid: Option<String>,
    pub singer_mid: Option<String>,
    pub duration_ms: u64,
}

impl QqSearchResult {
    /// 专辑封面，地址规格与 Android QQMusicSearchParsing 一致
    pub fn cover_url(&self) -> Option<String> {
        self.album_mid
            .as_deref()
            .map(str::trim)
            .filter(|mid| !mid.is_empty())
            .map(|mid| format!("https://y.qq.com/music/photo_new/T002R800x800M000{mid}.jpg"))
    }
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

/// QQ 歌单摘要。自建歌单的 `tid` 是歌单 id，`dirId` 是详情接口需要的目录 id；
/// 收藏歌单通常也同时带这两个字段。camelCase 直接供前端复用 PlaylistInfo。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct QqPlaylistSummary {
    /// 前端稳定 key；内置歌单没有 tid 时使用目录 id。
    pub id: u64,
    /// CgiGetDiss 的 disstid；内置“我喜欢/默认收藏”为 0。
    pub detail_id: u64,
    pub dir_id: u64,
    pub name: String,
    pub cover_url: String,
    pub track_count: u64,
    pub creator: String,
}

impl QqMusicClient {
    pub fn with_transport(http: FallbackHttp) -> Self {
        Self {
            http,
            auth: None,
            musicu_url: MUSICU_URL.to_owned(),
            legacy_search_url: LEGACY_SEARCH_URL.to_owned(),
            retry_backoff: RETRY_BACKOFF,
        }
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
        let value: serde_json::Value = Value::Object(parse_qq_json(&response_text)?);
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
        let mut encrypt_uin = data["creator"]["encrypt_uin"]
            .as_str()
            .or_else(|| data["creator"]["encryptUin"].as_str())
            .or_else(|| data["profile"]["encrypt_uin"].as_str())
            .or_else(|| data["profile"]["encryptUin"].as_str())
            .or_else(|| data["encrypt_uin"].as_str())
            .or_else(|| data["encryptUin"].as_str())
            .or_else(|| qq_encrypt_uin_cookie(&auth.cookies))
            .and_then(valid_encrypt_uin)
            .map(String::from);
        if encrypt_uin.is_none() {
            encrypt_uin = self.get_login_user_encrypt_uin(auth).await.ok().flatten();
        }
        Ok(QqAccountProfile {
            nickname,
            avatar_url,
            encrypt_uin,
        })
    }

    async fn get_login_user_encrypt_uin(&self, auth: &QqAuth) -> AppResult<Option<String>> {
        let value = self
            .musicu_request(
                "music.UserInfo.userInfoServer",
                "GetLoginUserInfo",
                serde_json::json!({}),
                Some(auth),
            )
            .await?;
        Ok(find_string_by_keys(
            &value["req"]["data"],
            &["encryptUin", "encrypt_uin", "EncryptUin", "encUin"],
        )
        .and_then(|value| valid_encrypt_uin(&value).map(String::from)))
    }

    /// 获取当前账号创建/默认歌单。QQ 的“我喜欢”“默认收藏”也在这个列表里。
    pub async fn get_created_playlists(&self) -> AppResult<Vec<QqPlaylistSummary>> {
        Ok(self.get_account_playlists().await?.0)
    }

    /// 一次加载账号自建与收藏歌单。自建列表经常带完整的 encrypted UIN，
    /// 比公开个人页更可靠；个人页只返回 `...**` 时收藏接口仍然可用。
    pub async fn get_account_playlists(
        &self,
    ) -> AppResult<(Vec<QqPlaylistSummary>, Vec<QqPlaylistSummary>)> {
        let auth = self
            .auth
            .as_ref()
            .ok_or_else(|| AppError::Other("QQ Music login required".into()))?;
        let (uin, _) = qq_login_identity(&auth.cookies)
            .ok_or_else(|| AppError::Other("QQ Music login required".into()))?;
        let value = self
            .musicu_request(
                "music.musicasset.PlaylistBaseRead",
                "GetPlaylistByUin",
                serde_json::json!({ "uin": uin }),
                Some(auth),
            )
            .await?;
        let created = parse_created_playlists(&value);
        let encrypt_uin = extract_playlist_encrypt_uin(&value);
        let favorites = match self
            .get_favorite_playlists_with_encrypt_uin(encrypt_uin)
            .await
        {
            Ok(items) => items,
            Err(error) => {
                log::warn!(target: "qq", "QQ favorite playlists unavailable: {error}");
                Vec::new()
            }
        };
        Ok((created, favorites))
    }

    /// 获取收藏的他人歌单。接口要求 encrypted UIN；优先使用登录时缓存，
    /// 老版本保存的凭据没有该字段时从个人页补取。
    pub async fn get_favorite_playlists(&self) -> AppResult<Vec<QqPlaylistSummary>> {
        self.get_favorite_playlists_with_encrypt_uin(None).await
    }

    async fn get_favorite_playlists_with_encrypt_uin(
        &self,
        known_encrypt_uin: Option<String>,
    ) -> AppResult<Vec<QqPlaylistSummary>> {
        let auth = self
            .auth
            .as_ref()
            .ok_or_else(|| AppError::Other("QQ Music login required".into()))?;
        let mut encrypt_uin = known_encrypt_uin
            .or_else(|| auth.encrypt_uin.clone())
            .or_else(|| qq_encrypt_uin_cookie(&auth.cookies).map(String::from));
        encrypt_uin = encrypt_uin.filter(|value| valid_encrypt_uin(value).is_some());
        if encrypt_uin.is_none() {
            encrypt_uin = self.get_account_profile().await?.encrypt_uin;
        }
        let encrypt_uin = encrypt_uin
            .ok_or_else(|| AppError::Api("QQ Music encrypted UIN unavailable".into()))?;

        let mut all = Vec::new();
        let mut offset = 0_u64;
        const PAGE_SIZE: u64 = 50;
        // 收藏歌单通常很少；限制翻页，避免上游异常时无限请求。
        for _ in 0..20 {
            let value = self
                .musicu_request(
                    "music.musicasset.PlaylistFavRead",
                    "CgiGetPlaylistFavInfo",
                    serde_json::json!({
                        "uin": encrypt_uin,
                        "offset": offset,
                        "size": PAGE_SIZE,
                    }),
                    Some(auth),
                )
                .await?;
            let data = &value["req"]["data"];
            let page = parse_favorite_playlists(&value);
            let page_len = page.len() as u64;
            all.extend(page);
            let total = json_u64(&data["total"]).unwrap_or(0);
            let has_more = data["hasmore"]
                .as_bool()
                .unwrap_or_else(|| json_u64(&data["hasmore"]).unwrap_or(0) != 0);
            offset += page_len;
            if page_len == 0 || offset >= total || !has_more {
                break;
            }
        }
        Ok(dedupe_playlists(all))
    }

    /// 拉取完整歌单详情。CgiGetDiss 单次返回的歌曲数有限，因此按
    /// total_song_num/hasmore 继续翻页，输出与网易云详情页共用的字段形状。
    pub async fn get_playlist_detail(
        &self,
        playlist_id: u64,
        dir_id: u64,
    ) -> AppResult<serde_json::Value> {
        let auth = self.auth.as_ref().filter(|auth| auth.has_login());
        let mut songs = Vec::new();
        let mut dir_info = serde_json::Value::Null;
        let mut total = 0_u64;
        let mut begin = 0_u64;
        const PAGE_SIZE: u64 = 100;
        const MAX_PAGES: usize = 100;

        for _ in 0..MAX_PAGES {
            let value = self
                .musicu_request(
                    "music.srfDissInfo.DissInfo",
                    "CgiGetDiss",
                    serde_json::json!({
                        "disstid": playlist_id,
                        "dirid": dir_id,
                        "tag": true,
                        "song_begin": begin,
                        "song_num": PAGE_SIZE,
                        "userinfo": true,
                        "orderlist": true,
                        "onlysonglist": false,
                    }),
                    auth,
                )
                .await?;
            let data = &value["req"]["data"];
            if dir_info.is_null() {
                dir_info = data["dirinfo"].clone();
            }
            if let Some(page) = data["songlist"].as_array() {
                songs.extend(page.iter().cloned());
            }
            total = json_u64(&data["total_song_num"])
                .or_else(|| json_u64(&data["dirinfo"]["songnum"]))
                .unwrap_or(total);
            let page_len = data["songlist"].as_array().map_or(0, Vec::len) as u64;
            let has_more = data["hasmore"]
                .as_bool()
                .unwrap_or_else(|| json_u64(&data["hasmore"]).unwrap_or(0) != 0);
            begin += page_len;
            if page_len == 0 || begin >= total || !has_more {
                break;
            }
        }
        let songs = normalize_paged_songs(songs);
        Ok(playlist_detail_json(playlist_id, dir_id, &dir_info, &songs))
    }

    /// 先走 musicu 网页身份，失败或为空再回退旧版 CGI（对齐 Android QQMusicSearchApi）
    ///
    /// 网络被拦截、限流、业务码非 0 都返回错误，只有接口真的回了空列表才是“没有结果”
    pub async fn search(
        &self,
        keyword: &str,
        page: u32,
        limit: u32,
    ) -> AppResult<Vec<QqSearchResult>> {
        let query = keyword.trim();
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let page = page.max(1);
        let backends: Vec<SearchBackend<'_>> = vec![
            Box::pin(self.search_musicu(query, page, limit)),
            Box::pin(self.search_legacy(query, page, limit)),
        ];
        Ok(search_with_fallback(backends).await?)
    }

    async fn search_musicu(
        &self,
        query: &str,
        page: u32,
        limit: u32,
    ) -> Result<Vec<QqSearchResult>, QqFailure> {
        let data = musicu_payload(
            "req",
            "music.search.SearchCgiService",
            "DoSearchForQQMusicMobile",
            json!({
                "query": query,
                "search_type": 0,
                "num_per_page": limit,
                "page_num": page,
            }),
        );
        let text = self
            .execute_text(|client| {
                client
                    .get(&self.musicu_url)
                    .query(&[("format", "json"), ("data", data.as_str())])
            })
            .await?;
        parse_musicu_songs(&parse_qq_json(&text)?)
    }

    async fn search_legacy(
        &self,
        query: &str,
        page: u32,
        limit: u32,
    ) -> Result<Vec<QqSearchResult>, QqFailure> {
        let limit_text = limit.to_string();
        let page_text = page.to_string();
        let text = self
            .execute_text(|client| {
                client.get(&self.legacy_search_url).query(&[
                    ("format", "json"),
                    ("n", limit_text.as_str()),
                    ("p", page_text.as_str()),
                    ("w", query),
                    ("cr", "1"),
                    ("g_tk", "5381"),
                ])
            })
            .await?;
        parse_legacy_songs(&parse_qq_json(&text)?)
    }

    /// 走 musicu GetPlayLyricInfo：旧版 fcg_query_lyric_new 的 trans 对所有歌曲都只回空串
    ///
    /// 业务码非 0 视为没有歌词；网络、HTTP 与非 JSON 响应返回错误，由调用方记日志
    pub async fn get_lyrics(&self, song_mid: &str) -> AppResult<(Option<String>, Option<String>)> {
        let data = musicu_payload(
            "req",
            "music.musichallSong.PlayLyricInfo",
            "GetPlayLyricInfo",
            // 不显式要翻译，接口只回一个空的 trans
            json!({"songMID": song_mid, "trans": 1, "qrc": 0, "crypt": 0}),
        );
        let text = self
            .execute_text(|client| {
                client
                    .get(&self.musicu_url)
                    .query(&[("format", "json"), ("data", data.as_str())])
            })
            .await?;
        Ok(
            lyrics_from_play_lyric_info(&parse_qq_json(&text)?).unwrap_or_else(|code| {
                log::warn!(
                    target: "qq",
                    "QQ lyric request rejected: song_mid={song_mid} code={code}"
                );
                (None, None)
            }),
        )
    }

    /// 网络抖动与 5xx 退避重试；429、其他 4xx 重试也不会变好
    ///
    /// 换代理重试由 FallbackHttp 负责，这里包在它外层
    async fn execute_text(
        &self,
        build: impl Fn(&Client) -> RequestBuilder,
    ) -> Result<String, QqFailure> {
        let mut attempt = 0;
        loop {
            match self.fetch_text(&build).await {
                Err(error) if error.is_retryable() && attempt < MAX_RETRIES => {
                    attempt += 1;
                    tokio::time::sleep(retry_delay(self.retry_backoff, attempt)).await;
                }
                result => return result,
            }
        }
    }

    async fn fetch_text(
        &self,
        build: &impl Fn(&Client) -> RequestBuilder,
    ) -> Result<String, QqFailure> {
        let response = self
            .http
            .send(|client| with_web_identity(build(client)))
            .await
            .map_err(QqFailure::Transport)?;
        let status = response.status();
        if !status.is_success() {
            return Err(QqFailure::Http(status.as_u16()));
        }
        response
            .text()
            .await
            .map_err(|error| QqFailure::Transport(error.without_url()))
    }

    pub async fn get_song_url(&self, song_mid: &str, quality: &str) -> AppResult<QqSongUrl> {
        let media_mid = self.get_media_mid(song_mid).await.ok().flatten();
        let candidates = qq_filename_candidates(song_mid, media_mid.as_deref(), quality);
        let (uin, cookie_header) = self
            .auth
            .as_ref()
            .and_then(|auth| qq_login_identity(&auth.cookies))
            .map(|(uin, key)| {
                (
                    uin.to_string(),
                    format!("uin={uin}; qm_keyst={key}; qqmusic_key={key}"),
                )
            })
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
                        .get(&self.musicu_url)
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

            let response: QqVkeyEnvelope =
                serde_json::from_value(Value::Object(parse_qq_json(&response_text)?))?;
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
                requires_login: false,
            });
        }

        Ok(QqSongUrl {
            url: None,
            bitrate: 0,
            format: String::new(),
            requires_login: !logged_in,
        })
    }

    /// 搜索结果里的 songmid 不等于文件 media_mid；vkey 的 filename 必须用
    /// media_mid，否则部分歌曲会拿到 404 的地址。
    async fn get_media_mid(&self, song_mid: &str) -> AppResult<Option<String>> {
        Ok(
            self.get_song_detail(song_mid).await?["req"]["data"]["track_info"]["file"]["media_mid"]
                .as_str()
                .map(str::trim)
                .filter(|mid| !mid.is_empty())
                .map(String::from),
        )
    }

    pub async fn get_song_detail(&self, song_mid: &str) -> AppResult<serde_json::Value> {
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
                    .get(&self.musicu_url)
                    .query(&[("data", data_text.as_str())])
                    .header("User-Agent", USER_AGENT)
                    .header("Referer", "https://y.qq.com/")
            })
            .await?
            .text()
            .await?;
        let value: serde_json::Value = Value::Object(parse_qq_json(&response_text)?);
        Ok(value)
    }

    async fn musicu_request(
        &self,
        module: &str,
        method: &str,
        param: serde_json::Value,
        auth: Option<&QqAuth>,
    ) -> AppResult<serde_json::Value> {
        let (uin, cookie_header) = auth
            .and_then(|auth| {
                qq_login_identity(&auth.cookies).map(|(uin, key)| {
                    (
                        uin.to_string(),
                        format!("uin={uin}; qm_keyst={key}; qqmusic_key={key}"),
                    )
                })
            })
            .unwrap_or_else(|| ("0".to_string(), String::new()));
        let logged_in = uin != "0";
        let data = serde_json::json!({
            "comm": {
                "ct": 24,
                "cv": 0,
                "format": "json",
                "uin": uin,
                "tmeLoginType": if logged_in { 2 } else { 0 }
            },
            "req": { "module": module, "method": method, "param": param }
        });
        let data_text = data.to_string();
        let response_text = self
            .http
            .send(|client| {
                let request = client
                    .get(&self.musicu_url)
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
        let value: serde_json::Value = Value::Object(parse_qq_json(&response_text)?);
        if value["req"]["code"].as_i64().unwrap_or(0) != 0 {
            return Err(AppError::Api(format!(
                "QQ Music {module}.{method} failed: {}",
                value["req"]["code"]
            )));
        }
        if value["code"].as_i64().unwrap_or(0) != 0 {
            return Err(AppError::Api(format!(
                "QQ Music {module}.{method} failed: {}",
                value["code"]
            )));
        }
        Ok(value)
    }
}

#[derive(Debug, Clone, Default)]
pub struct QqAccountProfile {
    pub nickname: Option<String>,
    pub avatar_url: Option<String>,
    pub encrypt_uin: Option<String>,
}

fn json_u64(value: &serde_json::Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|v| v.parse().ok()))
}

fn find_string_by_keys(value: &serde_json::Value, keys: &[&str]) -> Option<String> {
    match value {
        serde_json::Value::Object(map) => {
            for key in keys {
                if let Some(text) = map.get(*key).and_then(serde_json::Value::as_str) {
                    let text = text.trim();
                    if !text.is_empty() {
                        return Some(text.to_string());
                    }
                }
            }
            map.values()
                .find_map(|child| find_string_by_keys(child, keys))
        }
        serde_json::Value::Array(items) => items
            .iter()
            .find_map(|child| find_string_by_keys(child, keys)),
        _ => None,
    }
}

fn parse_created_playlists(value: &serde_json::Value) -> Vec<QqPlaylistSummary> {
    value["req"]["data"]["v_playlist"]
        .as_array()
        .map(|items| items.iter().filter_map(parse_playlist_summary).collect())
        .unwrap_or_default()
}

fn parse_favorite_playlists(value: &serde_json::Value) -> Vec<QqPlaylistSummary> {
    value["req"]["data"]["v_list"]
        .as_array()
        .map(|items| items.iter().filter_map(parse_playlist_summary).collect())
        .unwrap_or_default()
}

fn extract_playlist_encrypt_uin(value: &serde_json::Value) -> Option<String> {
    value["req"]["data"]["v_playlist"]
        .as_array()
        .into_iter()
        .flatten()
        .find_map(|playlist| {
            for key in ["encrypt_uin", "encryptUin", "EncryptUin"] {
                if let Some(text) = playlist[key].as_str().and_then(valid_encrypt_uin) {
                    return Some(text.to_string());
                }
            }
            None
        })
}

fn parse_playlist_summary(value: &serde_json::Value) -> Option<QqPlaylistSummary> {
    let detail_id = json_u64(&value["tid"])
        .or_else(|| json_u64(&value["dissid"]))
        .or_else(|| json_u64(&value["id"]))
        .filter(|id| *id != 0)
        .unwrap_or(0);
    let dir_id = json_u64(&value["dirId"])
        .or_else(|| json_u64(&value["dirid"]))
        .unwrap_or(0);
    let id = if detail_id != 0 { detail_id } else { dir_id };
    if id == 0 {
        return None;
    }
    let name = value["dirName"]
        .as_str()
        .or_else(|| value["dissname"].as_str())
        .or_else(|| value["title"].as_str())
        .or_else(|| value["name"].as_str())?
        .trim();
    if name.is_empty() {
        return None;
    }
    let cover_url = value["bigpicUrl"]
        .as_str()
        .or_else(|| value["picUrl"].as_str())
        .or_else(|| value["picurl"].as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let track_count = json_u64(&value["songNum"])
        .or_else(|| json_u64(&value["songnum"]))
        .unwrap_or(0);
    let creator = value["nick"]
        .as_str()
        .or_else(|| value["nickname"].as_str())
        .or_else(|| value["creator"]["nick"].as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    Some(QqPlaylistSummary {
        id,
        detail_id,
        dir_id,
        name: name.to_string(),
        cover_url,
        track_count,
        creator,
    })
}

/// 公开个人页会把加密 UIN 打码成 `...**`，打码值不能用于收藏歌单接口。
fn valid_encrypt_uin(value: &str) -> Option<&str> {
    let value = value.trim();
    (!value.is_empty() && !value.contains('*')).then_some(value)
}

fn dedupe_playlists(playlists: Vec<QqPlaylistSummary>) -> Vec<QqPlaylistSummary> {
    let mut seen = std::collections::HashSet::new();
    playlists
        .into_iter()
        .filter(|playlist| seen.insert(playlist.id))
        .collect()
}

fn normalize_paged_songs(songs: Vec<serde_json::Value>) -> Vec<serde_json::Value> {
    let mut seen = std::collections::HashSet::new();
    songs
        .into_iter()
        .filter(|song| {
            let mid = song["mid"].as_str().unwrap_or("");
            !mid.is_empty()
        })
        .filter(|song| {
            let key = song["mid"]
                .as_str()
                .filter(|mid| !mid.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("id:{}", song["id"].as_i64().unwrap_or(0)));
            seen.insert(key)
        })
        .collect()
}

fn playlist_detail_json(
    playlist_id: u64,
    dir_id: u64,
    dir_info: &serde_json::Value,
    songs: &[serde_json::Value],
) -> serde_json::Value {
    let name = dir_info["title"]
        .as_str()
        .or_else(|| dir_info["name"].as_str())
        .unwrap_or("QQ Music Playlist");
    let cover_url = dir_info["picurl"]
        .as_str()
        .or_else(|| dir_info["cover"].as_str())
        .unwrap_or("");
    let description = dir_info["desc"].as_str().unwrap_or("");
    let creator = dir_info["creator"]["nick"]
        .as_str()
        .or_else(|| dir_info["host_nick"].as_str())
        .unwrap_or("");
    let track_count = json_u64(&dir_info["songnum"]).unwrap_or(songs.len() as u64);
    let play_count = json_u64(&dir_info["listennum"]).unwrap_or(0);
    let normalized_songs: Vec<serde_json::Value> = songs
        .iter()
        .map(|song| {
            let mid = song["mid"].as_str().unwrap_or("");
            let media_mid = song["file"]["media_mid"].as_str().unwrap_or("");
            let album_mid = song["album"]["mid"].as_str().unwrap_or("");
            serde_json::json!({
                "id": song["id"].as_i64().unwrap_or(0),
                "mid": mid,
                "mediaMid": media_mid,
                "name": song["name"].as_str().or_else(|| song["title"].as_str()).unwrap_or(""),
                "artists": song["singer"].as_array().map(|items| items.iter()
                    .filter_map(|item| item["name"].as_str())
                    .collect::<Vec<_>>()).unwrap_or_default(),
                "album": {
                    "mid": album_mid,
                    "name": song["album"]["name"].as_str().unwrap_or("")
                },
                "durationMs": json_u64(&song["interval"]).unwrap_or(0) * 1000,
                "coverUrl": qq_album_cover(album_mid),
            })
        })
        .collect();
    serde_json::json!({
        "id": playlist_id,
        "dirId": dir_id,
        "name": name,
        "coverUrl": cover_url,
        "description": description,
        "creator": creator,
        "trackCount": track_count,
        "playCount": play_count,
        "songs": normalized_songs,
    })
}

fn qq_album_cover(album_mid: &str) -> String {
    if album_mid.trim().is_empty() {
        String::new()
    } else {
        format!("https://y.gtimg.cn/music/photo_new/T002R800x800M000{album_mid}.jpg")
    }
}

/// musicu.fcg 的请求体，带网页端身份（ct=11、cv=1003006）；取流的 vkey 请求用另一套身份，不共用
fn musicu_payload(key: &str, module: &str, method: &str, param: Value) -> String {
    let mut payload = json!({"comm": {"ct": WEB_CT, "cv": WEB_CV}});
    payload[key] = json!({"module": module, "method": method, "param": param});
    payload.to_string()
}

/// 搜索与歌词统一以 y.qq.com 网页身份请求
fn with_web_identity(builder: RequestBuilder) -> RequestBuilder {
    builder
        .header("User-Agent", USER_AGENT)
        .header("Referer", WEB_REFERER)
        .header("Origin", WEB_ORIGIN)
        .header("Accept", "application/json, text/plain, */*")
        .header("Accept-Language", "zh-CN,zh;q=0.9,en;q=0.8")
}

/// 第 n 次重试等 base×2^(n-1)，再乘 [0.5, 1.5) 的抖动，避免多个请求同时撞回去
fn retry_delay(base: Duration, attempt: u32) -> Duration {
    let scaled = base.saturating_mul(1 << attempt.saturating_sub(1).min(16));
    scaled.mul_f64(rand::thread_rng().gen_range(0.5..1.5))
}

fn qq_filename_candidates(
    song_mid: &str,
    media_mid: Option<&str>,
    quality: &str,
) -> Vec<(String, u64, String)> {
    let ordered = match quality {
        "lossless" | "flac" => vec![
            ("F000", "flac", 0),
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
    use super::*;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    type Requests = Arc<Mutex<Vec<String>>>;

    /// 按顺序回放固定的 (状态码, 响应体)，并记下每个请求头
    async fn fixture_server(replies: Vec<(u16, String)>) -> (String, Requests) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let requests = Requests::default();
        let captured = Arc::clone(&requests);
        let mut replies = VecDeque::from(replies);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut head = Vec::new();
                let mut buffer = [0_u8; 4096];
                while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                    match socket.read(&mut buffer).await {
                        Ok(0) | Err(_) => break,
                        Ok(read) => head.extend_from_slice(&buffer[..read]),
                    }
                }
                captured
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&head).into_owned());
                // 多出来的请求回 418，靠请求计数断言暴露出来
                let (status, body) = replies
                    .pop_front()
                    .unwrap_or_else(|| (418, "unexpected".to_owned()));
                // 状态码 0 表示不回应直接断开，模拟网络抖动
                if status == 0 {
                    continue;
                }
                let response = format!(
                    "HTTP/1.1 {status} Fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        (base, requests)
    }

    /// 收下连接后一直不回应，只数连了几次
    async fn hanging_server() -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&accepted);
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                held.push(socket);
            }
        });
        (base, accepted)
    }

    fn fixture_client(base: &str) -> QqMusicClient {
        let http = Client::builder().no_proxy().build().unwrap();
        client_with_transport(base, FallbackHttp::new(&http, "qq-test"))
    }

    fn client_with_transport(base: &str, http: FallbackHttp) -> QqMusicClient {
        QqMusicClient {
            http,
            auth: None,
            musicu_url: format!("{base}/cgi-bin/musicu.fcg"),
            legacy_search_url: format!("{base}/soso/fcgi-bin/client_search_cp"),
            retry_backoff: Duration::ZERO,
        }
    }

    fn request_url(request: &str) -> url::Url {
        let target = request.split_whitespace().nth(1).unwrap();
        url::Url::parse(&format!("http://fixture{target}")).unwrap()
    }

    fn query(request: &str, name: &str) -> Option<String> {
        request_url(request)
            .query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    }

    fn header(request: &str, name: &str) -> Option<String> {
        request.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name)
                .then(|| value.trim().to_owned())
        })
    }

    fn musicu(items: &str) -> String {
        format!(
            r#"{{"code":0,"req":{{"code":0,"data":{{"meta":{{"sum":2}},"body":{{"item_song":[{items}]}}}}}}}}"#
        )
    }

    fn legacy(items: &str) -> String {
        format!(r#"{{"code":0,"data":{{"song":{{"list":[{items}]}}}}}}"#)
    }

    #[tokio::test]
    async fn search_uses_the_web_musicu_identity_and_strips_highlight_markup() {
        let (base, requests) = fixture_server(vec![(
            200,
            musicu(
                r#"{"mid":"mid-1","name":"<em>Signal</em>","singer":[{"name":"A"},{"name":"B &amp; C"}],"album":{"mid":"alb","name":"Album"},"interval":185},{"mid":"","name":"dropped"},{"mid":"mid-2","title":"Title Only","singer":null,"album":null}"#,
            ),
        )])
        .await;

        let songs = fixture_client(&base)
            .search("  Signal  ", 2, 20)
            .await
            .unwrap();

        let summary: Vec<_> = songs
            .iter()
            .map(|song| {
                (
                    song.song_mid.as_str(),
                    song.song_name.as_str(),
                    song.artists.join("/"),
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("mid-1", "Signal", "A/B & C".to_owned()),
                ("mid-2", "Title Only", String::new())
            ]
        );
        assert_eq!(songs[0].album_mid.as_deref(), Some("alb"));
        assert_eq!(
            songs[0].cover_url().as_deref(),
            Some("https://y.qq.com/music/photo_new/T002R800x800M000alb.jpg")
        );
        assert_eq!(songs[1].cover_url(), None, "没有专辑 mid 时不拼封面");
        assert_eq!(songs[0].duration_ms, 185_000);
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(request_url(request).path(), "/cgi-bin/musicu.fcg");
        assert_eq!(
            header(request, "Referer").as_deref(),
            Some("https://y.qq.com/")
        );
        assert_eq!(
            header(request, "Origin").as_deref(),
            Some("https://y.qq.com")
        );
        assert!(header(request, "User-Agent")
            .unwrap()
            .starts_with("Mozilla/5.0"));
        assert_eq!(query(request, "format").as_deref(), Some("json"));
        let data: Value = serde_json::from_str(&query(request, "data").unwrap()).unwrap();
        assert_eq!(data["comm"], json!({"ct": 11, "cv": "1003006"}));
        assert_eq!(data["req"]["module"], "music.search.SearchCgiService");
        assert_eq!(data["req"]["method"], "DoSearchForQQMusicMobile");
        assert_eq!(
            data["req"]["param"],
            json!({"query": "Signal", "search_type": 0, "num_per_page": 20, "page_num": 2})
        );
    }

    #[tokio::test]
    async fn search_falls_back_to_the_legacy_endpoint_when_musicu_is_empty_or_rejected() {
        let (base, requests) = fixture_server(vec![
            (200, musicu("")),
            (
                200,
                legacy(
                    r#"{"songmid":"mid-1","songname":"Signal","singer":[{"name":"A"}],"albummid":"alb","albumname":"Album","interval":59}"#,
                ),
            ),
            (200, r#"{"code":0,"req":{"code":500003,"message":"denied"}}"#.into()),
            (200, legacy(r#"{"songmid":"mid-3","songname":"Fallback"}"#)),
        ])
        .await;
        let client = fixture_client(&base);

        let first = client.search("Signal", 0, 20).await.unwrap();
        let second = client.search("Signal", 1, 20).await.unwrap();

        assert_eq!(
            first
                .iter()
                .map(|song| song.song_mid.as_str())
                .collect::<Vec<_>>(),
            ["mid-1"]
        );
        assert_eq!(second[0].song_name, "Fallback");
        assert!(second[0].artists.is_empty());
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 4);
        let legacy_request = &requests[1];
        assert_eq!(
            request_url(legacy_request).path(),
            "/soso/fcgi-bin/client_search_cp"
        );
        let params: Vec<_> = ["format", "n", "p", "w", "cr", "g_tk"]
            .iter()
            .map(|name| query(legacy_request, name).unwrap())
            .collect();
        assert_eq!(params, ["json", "20", "1", "Signal", "1", "5381"]);
        assert_eq!(
            header(legacy_request, "Referer").as_deref(),
            Some("https://y.qq.com/")
        );
    }

    #[tokio::test]
    async fn search_reports_no_results_only_when_a_backend_actually_answered() {
        let (base, requests) = fixture_server(vec![
            (200, "<html>portal</html>".into()),
            (200, r#"{"code":0,"data":{"song":{"list":[]}}}"#.into()),
        ])
        .await;
        let client = fixture_client(&base);

        assert!(client.search("Signal", 1, 20).await.unwrap().is_empty());
        assert!(client.search("   ", 1, 20).await.unwrap().is_empty());
        assert_eq!(requests.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn responses_without_a_song_list_or_business_code_are_failures() {
        for second in [r#"{"code":0,"data":null}"#, "{}"] {
            let (base, requests) = fixture_server(vec![
                (
                    200,
                    r#"{"code":0,"req":{"code":0,"data":{"body":{}}}}"#.into(),
                ),
                (200, second.to_owned()),
            ])
            .await;

            assert!(
                fixture_client(&base).search("Signal", 1, 20).await.is_err(),
                "{second}"
            );
            assert_eq!(requests.lock().unwrap().len(), 2);
        }
    }

    #[tokio::test]
    async fn search_surfaces_a_hijacked_network_instead_of_an_empty_list() {
        let (base, requests) = fixture_server(vec![
            (200, "<html>portal</html>".into()),
            (403, "forbidden".into()),
        ])
        .await;

        let error = fixture_client(&base)
            .search("Signal", 1, 20)
            .await
            .unwrap_err();

        assert!(error.to_string().contains("non-JSON"), "{error}");
        assert_eq!(requests.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn transient_failures_are_retried_before_falling_back() {
        let (base, requests) = fixture_server(vec![
            (503, "busy".into()),
            (200, musicu(r#"{"mid":"mid-1","name":"Signal"}"#)),
        ])
        .await;

        let songs = fixture_client(&base).search("Signal", 1, 20).await.unwrap();

        assert_eq!(songs[0].song_mid, "mid-1");
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests
            .iter()
            .all(|request| request_url(request).path() == "/cgi-bin/musicu.fcg"));
    }

    #[tokio::test]
    async fn dropped_connections_are_retried() {
        let (base, requests) = fixture_server(vec![
            (0, String::new()),
            (200, musicu(r#"{"mid":"mid-1","name":"Signal"}"#)),
        ])
        .await;

        let songs = fixture_client(&base).search("Signal", 1, 20).await.unwrap();

        assert_eq!(songs[0].song_mid, "mid-1");
        assert_eq!(requests.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn timeouts_are_not_retried_on_top_of_the_proxy_fallback() {
        let (base, accepted) = hanging_server().await;
        let http = Client::builder()
            .no_proxy()
            .read_timeout(Duration::from_millis(200))
            .build()
            .unwrap();
        let client =
            client_with_transport(&base, FallbackHttp::with_fallback(&http, &http, "qq-test"));

        assert!(client.search("Signal", 1, 20).await.is_err());
        assert!(client.get_lyrics("mid-1").await.is_err());

        // 搜索两个后端、取词一个，各自只有主通道加换代理的一次，不再叠加退避重试
        assert_eq!(accepted.load(std::sync::atomic::Ordering::SeqCst), 6);
    }

    #[tokio::test]
    async fn throttling_stops_the_whole_search() {
        let (base, requests) = fixture_server(vec![(429, "slow down".into())]).await;

        let error = fixture_client(&base)
            .search("Signal", 1, 20)
            .await
            .unwrap_err();

        assert!(error.to_string().contains("HTTP 429"), "{error}");
        assert_eq!(requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn retries_stop_after_the_limit() {
        let (base, requests) = fixture_server(vec![(502, "bad gateway".into()); 6]).await;

        let error = fixture_client(&base)
            .search("Signal", 1, 20)
            .await
            .unwrap_err();

        assert!(error.to_string().contains("HTTP 502"), "{error}");
        assert_eq!(requests.lock().unwrap().len(), 6);
    }

    #[tokio::test]
    async fn lyrics_ask_for_the_translation_and_decode_both_tracks() {
        let (base, requests) = fixture_server(vec![(
            200,
            r#"{"code":0,"req":{"code":0,"data":{"lyric":"WzAwOjAxLjAwXWhlbGxv","trans":"[00:01.00]你好\n[00:02.00]//"}}}"#
                .to_owned(),
        )])
        .await;

        let lyrics = fixture_client(&base)
            .get_lyrics("003WFMXk4O5ywc")
            .await
            .unwrap();

        assert_eq!(
            lyrics,
            (
                Some("[00:01.00]hello".to_owned()),
                Some("[00:01.00]你好\n[00:02.00]//".to_owned())
            )
        );
        let requests = requests.lock().unwrap();
        let request = &requests[0];
        assert_eq!(request_url(request).path(), "/cgi-bin/musicu.fcg");
        assert_eq!(query(request, "format").as_deref(), Some("json"));
        assert_eq!(
            header(request, "Referer").as_deref(),
            Some("https://y.qq.com/")
        );
        let data: Value = serde_json::from_str(&query(request, "data").unwrap()).unwrap();
        assert_eq!(data["comm"], json!({"ct": 11, "cv": "1003006"}));
        assert_eq!(data["req"]["module"], "music.musichallSong.PlayLyricInfo");
        assert_eq!(data["req"]["method"], "GetPlayLyricInfo");
        assert_eq!(
            data["req"]["param"],
            json!({"songMID": "003WFMXk4O5ywc", "trans": 1, "qrc": 0, "crypt": 0})
        );
    }

    #[tokio::test]
    async fn lyric_rejections_are_empty_and_unreadable_responses_are_errors() {
        let (base, requests) = fixture_server(vec![
            (200, r#"{"req":{"code":0}}"#.into()),
            (200, r#"{"req":{"code":-1}}"#.into()),
            (200, "{}".into()),
            (200, "<html>portal</html>".into()),
            (404, "missing".into()),
        ])
        .await;
        let client = fixture_client(&base);

        for _ in 0..3 {
            assert_eq!(client.get_lyrics("mid-1").await.unwrap(), (None, None));
        }
        assert!(client.get_lyrics("mid-1").await.is_err());
        let missing = client.get_lyrics("mid-1").await.unwrap_err();
        assert!(missing.to_string().contains("HTTP 404"), "{missing}");
        assert_eq!(requests.lock().unwrap().len(), 5, "404 must not be retried");
    }
}

#[cfg(test)]
mod playlist_tests {
    use super::{
        normalize_paged_songs, parse_created_playlists, parse_favorite_playlists,
        playlist_detail_json, qq_filename_candidates, valid_encrypt_uin,
    };

    #[test]
    fn vkey_filenames_use_media_mid_when_available() {
        let names: Vec<String> =
            qq_filename_candidates("002iuMFp4IQ8bN", Some("000atbo641nQ3b"), "high")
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

    #[test]
    fn masked_profile_encrypted_uin_is_never_treated_as_an_account_key() {
        assert_eq!(valid_encrypt_uin("oi4zNKckowE57z**"), None);
        assert_eq!(
            valid_encrypt_uin("  oi4zNKckowE57zAB  "),
            Some("oi4zNKckowE57zAB")
        );
    }

    #[test]
    fn created_and_favorite_playlist_shapes_normalize_to_one_contract() {
        let created = serde_json::json!({
            "req": {"data": {"v_playlist": [
                {"tid": 7, "dirId": 201, "dirName": "我喜欢", "songNum": 8,
                 "picUrl": "https://cover/1", "uin": "1", "nick": "me"},
                {"dirId": 0, "dirName": "missing id"}
            ]}}
        });
        let favorite = serde_json::json!({
            "req": {"data": {"v_list": [
                {"tid": 9, "dirId": 2, "dissname": "收藏", "songnum": 3,
                 "bigpicUrl": "https://cover/2", "nickname": "owner"}
            ]}}
        });
        let created = parse_created_playlists(&created);
        let favorite = parse_favorite_playlists(&favorite);
        assert_eq!(created.len(), 1);
        assert_eq!(created[0].id, 7);
        assert_eq!(created[0].dir_id, 201);
        assert_eq!(favorite[0].id, 9);
        assert_eq!(favorite[0].creator, "owner");
    }

    #[test]
    fn paged_songs_keep_input_order_while_removing_cross_page_duplicates() {
        let songs = normalize_paged_songs(vec![
            serde_json::json!({"mid": "a", "id": 1}),
            serde_json::json!({"mid": "b", "id": 2}),
            serde_json::json!({"mid": "a", "id": 1}),
            serde_json::json!({"mid": "", "id": 4}),
        ]);
        let mids: Vec<_> = songs.iter().filter_map(|s| s["mid"].as_str()).collect();
        assert_eq!(mids, ["a", "b"]);
    }

    #[test]
    fn detail_conversion_preserves_qq_playback_identity_and_cover_url() {
        let detail = playlist_detail_json(
            5,
            2,
            &serde_json::json!({
                "title": "List", "picurl": "https://cover/list", "songnum": 1
            }),
            &[serde_json::json!({
                "id": 11, "mid": "songmid", "name": "Song", "interval": 90,
                "singer": [{"name": "Singer"}], "file": {"media_mid": "mediamid"},
                "album": {"mid": "albummid", "name": "Album"}
            })],
        );
        assert_eq!(detail["songs"][0]["mid"], "songmid");
        assert_eq!(detail["songs"][0]["album"]["mid"], "albummid");
        assert_eq!(detail["songs"][0]["durationMs"], 90_000);
        assert!(detail["songs"][0]["coverUrl"]
            .as_str()
            .unwrap()
            .contains("T002R800x800M000albummid.jpg"));
    }
}
