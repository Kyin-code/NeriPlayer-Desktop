use base64::{engine::general_purpose::STANDARD, Engine};
use reqwest::Client;
use serde::{Deserialize, Serialize};

use crate::auth::state::{qq_encrypt_uin_cookie, qq_login_identity, QqAuth};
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
    pub requires_login: bool,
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

#[derive(Debug, Clone)]
pub struct QqSearchPage {
    pub songs: Vec<QqSearchResult>,
    pub total: u64,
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
    #[serde(default, rename = "totalnum")]
    totalnum: u64,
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
        Ok(QqAccountProfile { nickname, avatar_url, encrypt_uin })
    }

    async fn get_login_user_encrypt_uin(&self, auth: &QqAuth) -> AppResult<Option<String>> {
        let value = self.musicu_request(
            "music.UserInfo.userInfoServer",
            "GetLoginUserInfo",
            serde_json::json!({}),
            Some(auth),
        ).await?;
        Ok(find_string_by_keys(
            &value["req"]["data"],
            &["encryptUin", "encrypt_uin", "EncryptUin", "encUin"],
        ).and_then(|value| valid_encrypt_uin(&value).map(String::from)))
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
        let auth = self.auth.as_ref()
            .ok_or_else(|| AppError::Other("QQ Music login required".into()))?;
        let (uin, _) = qq_login_identity(&auth.cookies)
            .ok_or_else(|| AppError::Other("QQ Music login required".into()))?;
        let value = self.musicu_request(
            "music.musicasset.PlaylistBaseRead",
            "GetPlaylistByUin",
            serde_json::json!({ "uin": uin }),
            Some(auth),
        ).await?;
        let created = parse_created_playlists(&value);
        let encrypt_uin = extract_playlist_encrypt_uin(&value);
        let favorites = match self.get_favorite_playlists_with_encrypt_uin(encrypt_uin).await {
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
        let auth = self.auth.as_ref()
            .ok_or_else(|| AppError::Other("QQ Music login required".into()))?;
        let mut encrypt_uin = known_encrypt_uin
            .or_else(|| auth.encrypt_uin.clone())
            .or_else(|| qq_encrypt_uin_cookie(&auth.cookies).map(String::from));
        encrypt_uin = encrypt_uin.filter(|value| valid_encrypt_uin(value).is_some());
        if encrypt_uin.is_none() {
            encrypt_uin = self.get_account_profile().await?.encrypt_uin;
        }
        let encrypt_uin = encrypt_uin.ok_or_else(|| AppError::Api(
            "QQ Music encrypted UIN unavailable".into(),
        ))?;

        let mut all = Vec::new();
        let mut offset = 0_u64;
        const PAGE_SIZE: u64 = 50;
        // 收藏歌单通常很少；限制翻页，避免上游异常时无限请求。
        for _ in 0..20 {
            let value = self.musicu_request(
                "music.musicasset.PlaylistFavRead",
                "CgiGetPlaylistFavInfo",
                serde_json::json!({
                    "uin": encrypt_uin,
                    "offset": offset,
                    "size": PAGE_SIZE,
                }),
                Some(auth),
            ).await?;
            let data = &value["req"]["data"];
            let page = parse_favorite_playlists(&value);
            let page_len = page.len() as u64;
            all.extend(page);
            let total = json_u64(&data["total"]).unwrap_or(0);
            let has_more = data["hasmore"].as_bool().unwrap_or_else(|| {
                json_u64(&data["hasmore"]).unwrap_or(0) != 0
            });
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
            let value = self.musicu_request(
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
            ).await?;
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
            let has_more = data["hasmore"].as_bool().unwrap_or_else(|| {
                json_u64(&data["hasmore"]).unwrap_or(0) != 0
            });
            begin += page_len;
            if page_len == 0 || begin >= total || !has_more {
                break;
            }
        }
        let songs = normalize_paged_songs(songs);
        Ok(playlist_detail_json(playlist_id, dir_id, &dir_info, &songs))
    }

    pub async fn search(
        &self,
        keyword: &str,
        page: u32,
        limit: u32,
    ) -> AppResult<Vec<QqSearchResult>> {
        Ok(self.search_page(keyword, page, limit).await?.songs)
    }

    pub async fn search_page(
        &self,
        keyword: &str,
        page: u32,
        limit: u32,
    ) -> AppResult<QqSearchPage> {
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
        let (songs, total) = value
            .data
            .and_then(|d| d.song)
            .map(|song| (song.list.unwrap_or_default(), song.totalnum))
            .unwrap_or_default();

        let songs = songs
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
            .collect();
        Ok(QqSearchPage { songs, total })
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
        Ok(self.get_song_detail(song_mid).await?["req"]["data"]["track_info"]["file"]["media_mid"]
            .as_str()
            .map(str::trim)
            .filter(|mid| !mid.is_empty())
            .map(String::from))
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
                    .get("https://u.y.qq.com/cgi-bin/musicu.fcg")
                    .query(&[("data", data_text.as_str())])
                    .header("User-Agent", USER_AGENT)
                    .header("Referer", "https://y.qq.com/")
            })
            .await?
            .text()
            .await?;
        let value: serde_json::Value = serde_json::from_str(&unwrap_jsonp(&response_text)?)?;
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
            .and_then(|auth| qq_login_identity(&auth.cookies)
                .map(|(uin, key)| (uin.to_string(), format!("uin={uin}; qm_keyst={key}; qqmusic_key={key}"))))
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
        let value: serde_json::Value = serde_json::from_str(&unwrap_jsonp(&response_text)?)?;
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

fn json_u64(value: &serde_json::Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str().and_then(|v| v.parse().ok()))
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
            map.values().find_map(|child| find_string_by_keys(child, keys))
        }
        serde_json::Value::Array(items) => {
            items.iter().find_map(|child| find_string_by_keys(child, keys))
        }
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
    playlists.into_iter()
        .filter(|playlist| seen.insert(playlist.id))
        .collect()
}

fn normalize_paged_songs(songs: Vec<serde_json::Value>) -> Vec<serde_json::Value> {
    let mut seen = std::collections::HashSet::new();
    songs.into_iter()
        .filter(|song| {
            let mid = song["mid"].as_str().unwrap_or("");
            !mid.is_empty()
        })
        .filter(|song| {
            let key = song["mid"].as_str()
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
    let normalized_songs: Vec<serde_json::Value> = songs.iter().map(|song| {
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
    }).collect();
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
    use super::{
        normalize_paged_songs, parse_created_playlists, parse_favorite_playlists,
        playlist_detail_json, qq_filename_candidates, valid_encrypt_uin,
    };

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

    #[test]
    fn masked_profile_encrypted_uin_is_never_treated_as_an_account_key() {
        assert_eq!(valid_encrypt_uin("oi4zNKckowE57z**"), None);
        assert_eq!(valid_encrypt_uin("  oi4zNKckowE57zAB  "), Some("oi4zNKckowE57zAB"));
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
        let detail = playlist_detail_json(5, 2, &serde_json::json!({
            "title": "List", "picurl": "https://cover/list", "songnum": 1
        }), &[serde_json::json!({
            "id": 11, "mid": "songmid", "name": "Song", "interval": 90,
            "singer": [{"name": "Singer"}], "file": {"media_mid": "mediamid"},
            "album": {"mid": "albummid", "name": "Album"}
        })]);
        assert_eq!(detail["songs"][0]["mid"], "songmid");
        assert_eq!(detail["songs"][0]["album"]["mid"], "albummid");
        assert_eq!(detail["songs"][0]["durationMs"], 90_000);
        assert!(detail["songs"][0]["coverUrl"].as_str().unwrap().contains("T002R800x800M000albummid.jpg"));
    }
}
