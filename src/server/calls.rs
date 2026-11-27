use crate::server::matching::{rank, Hit};
use reqwest::{Client, RequestBuilder};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::time::{sleep, Duration};

#[allow(unused)]
#[derive(Debug, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct LrcTrack {
    pub id: u64,
    pub track_name: String,
    pub artist_name: String,
    pub album_name: String,
    pub duration: f64, 
    pub instrumental: bool,
    pub plain_lyrics: Option<String>,
    pub synced_lyrics: Option<String>,
}

#[allow(unused)]
#[derive(Debug, Deserialize)]
pub struct LrcError {
    pub code: u16,
    pub name: String,
    pub message: String,
}

pub async fn get_lyric(client: &Client, title: &str, artist: &str, album: &str, duration: &str) -> Result<LrcTrack, LrcError> {
    let url = "https://lrclib.net/api/get";

    let params = [
        ("artist_name", artist),
        ("track_name", title),
        ("album_name", album),
        ("duration", duration),
    ];

    let max_retries = 3;
    let mut attempt = 0;

    loop {
        attempt += 1;

        let response_result = client
            .get(url)
            .query(&params)
            .send()
            .await;

        match response_result {
            Ok(response) => {
                if response.status().is_success() {
                    let body_text = response.text().await.unwrap_or_default();
                    return match serde_json::from_str::<LrcTrack>(&body_text) {
                        Ok(track) => Ok(track),
                        Err(e) => Err(LrcError {
                            code: 2137, 
                            name: "serde".to_string(), 
                            message: e.to_string()
                        }),
                    };
                } else if response.status().as_u16() == 429 {
                    if attempt >= max_retries {
                        return Err(LrcError {
                            code: 429,
                            name: "RateLimit".to_string(),
                            message: "Max retries exceeded due to rate limiting.".to_string(),
                        });
                    }
                    
                    let backoff = attempt * 3; 
                    sleep(Duration::from_secs(backoff as u64)).await;
                    continue; 
                    
                } else {
                    let code = response.status().as_u16();
                    let message = response.text().await.unwrap_or_default();
                    return match serde_json::from_str::<LrcError>(&message) {
                        Ok(err) => Err(err),
                        Err(_) => Err(LrcError {
                            code, 
                            name: "ApiError".to_string(), 
                            message
                        }),
                    };
                }
            }
            Err(e) => {
                if attempt >= max_retries {
                    return Err(LrcError {
                        code: 2139, 
                        name: "Network".to_string(), 
                        message: e.to_string()
                    });
                }
                
                sleep(Duration::from_secs(2)).await;
                continue;
            }
        }
    }
}

const USER_AGENT: &str = concat!("Subtearium/", env!("CARGO_PKG_VERSION"), " (https://github.com/hvlife-dev/subtearium)");

async fn get_json(req: RequestBuilder) -> Result<Value, String> {
    let response = req.timeout(Duration::from_secs(15)).send().await.map_err(|e| e.to_string())?;
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status()));
    }
    response.json().await.map_err(|e| e.to_string())
}

/// Synced lyrics from NetEase Cloud Music (unofficial web API), strongest for Chinese, Japanese
/// and Korean music. Ok(None) when it has none for this track.
pub async fn netease_lyric(client: &Client, title: &str, artist: &str, duration: f64) -> Result<Option<String>, String> {
    let get = |url: &str| client.get(url).header("User-Agent", USER_AGENT).header("Referer", "https://music.163.com/");
    let query = format!("{title} {artist}");
    let search = get_json(get("https://music.163.com/api/search/get").query(&[("s", query.as_str()), ("type", "1"), ("limit", "10")])).await?;
    for hit in rank(title, artist, duration, netease_search(&search)).into_iter().take(3) {
        let id = hit.id.to_string();
        let body = get_json(get("https://music.163.com/api/song/lyric").query(&[("id", id.as_str()), ("lv", "1"), ("tv", "-1")])).await?;
        if let Some(lrc) = netease_lrc(&body) {
            return Ok(Some(lrc));
        }
    }
    Ok(None)
}

fn netease_search(body: &Value) -> Vec<Hit<u64>> {
    body["result"]["songs"].as_array().into_iter().flatten().filter_map(|s| Some(Hit {
        title: s["name"].as_str()?.to_string(),
        artist: s["artists"].as_array().into_iter().flatten().filter_map(|a| a["name"].as_str()).collect::<Vec<_>>().join(", "),
        duration: s["duration"].as_f64().filter(|ms| *ms > 0.0).map(|ms| ms / 1000.0),
        id: s["id"].as_u64()?,
    })).collect()
}

/// None when NetEase has no lyrics or marks the song as instrumental ("纯音乐").
fn netease_lrc(body: &Value) -> Option<String> {
    if body["nolyric"] == true || body["uncollected"] == true {
        return None;
    }
    let lrc = body["lrc"]["lyric"].as_str()?;
    if lrc.contains("纯音乐") {
        return None;
    }
    let lrc = lrc.lines().filter(|l| !is_credit(l)).collect::<Vec<_>>().join("\n");
    crate::server::matching::parse_lrc(&lrc).iter().any(|(_, t)| !t.is_empty()).then_some(lrc)
}

/// NetEase puts credits ("作词 : ...", "制作人 : ...") on timed lines, with a Chinese label even for Western songs.
fn is_credit(line: &str) -> bool {
    let Some((tag, rest)) = line.trim().strip_prefix('[').and_then(|l| l.split_once(']')) else { return false };
    let Some((label, _)) = rest.split_once([':', '：']) else { return false };
    tag.chars().all(|c| c.is_ascii_digit() || c == ':' || c == '.')
        && label.chars().count() <= 21
        && !label.contains(['[', ']'])
        && label.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c))
}

/// Synced lyrics from YouTube Music (unofficial InnerTube API, mostly Musixmatch data).
/// Ok(None) when it has none for this track.
pub async fn ytmusic_lyric(client: &Client, title: &str, artist: &str, duration: f64) -> Result<Option<String>, String> {
    let post = |endpoint: &str, mut body: Value, android: bool| {
        // only the Android app client gets timed lyrics from browse
        let (context, user_agent) = if android {
            (json!({"clientName": "ANDROID_MUSIC", "clientVersion": "7.21.50", "androidSdkVersion": 30, "hl": "en", "gl": "US"}),
             "com.google.android.apps.youtube.music/7.21.50 (Linux; U; Android 11) gzip")
        } else {
            (json!({"clientName": "WEB_REMIX", "clientVersion": "1.20241111.01.00", "hl": "en", "gl": "US"}), USER_AGENT)
        };
        body["context"] = json!({"client": context});
        let mut req = client
            .post(format!("https://music.youtube.com/youtubei/v1/{endpoint}?prettyPrint=false"))
            .header("User-Agent", user_agent)
            .json(&body);
        if !android {
            req = req.header("Origin", "https://music.youtube.com").header("Referer", "https://music.youtube.com/");
        }
        get_json(req)
    };
    // "Songs" filter of the search page
    let search = post("search", json!({"query": format!("{title} {artist}"), "params": "EgWKAQIIAWoMEA4QChADEAQQCRAF"}), false).await?;
    for hit in rank(title, artist, duration, ytmusic_search(&search)).into_iter().take(2) {
        let next = post("next", json!({"videoId": hit.id}), false).await?;
        let Some(browse_id) = ytmusic_browse_id(&next) else { continue };
        let browse = post("browse", json!({"browseId": browse_id}), true).await?;
        if let Some(lrc) = ytmusic_lrc(&browse) {
            return Ok(Some(lrc));
        }
    }
    Ok(None)
}

/// Every value stored under `key`, anywhere in `node`.
fn find_all<'a>(node: &'a Value, key: &str, out: &mut Vec<&'a Value>) {
    match node {
        Value::Object(map) => map.iter().for_each(|(k, v)| if k == key { out.push(v) } else { find_all(v, key, out) }),
        Value::Array(items) => items.iter().for_each(|v| find_all(v, key, out)),
        _ => {}
    }
}

fn ytmusic_search(body: &Value) -> Vec<Hit<String>> {
    let mut items = Vec::new();
    find_all(body, "musicResponsiveListItemRenderer", &mut items);
    items.into_iter().filter_map(|r| {
        let id = r["playlistItemData"]["videoId"].as_str().filter(|id| !id.is_empty())?;
        let column = |i: usize| -> String {
            r["flexColumns"][i]["musicResponsiveListItemFlexColumnRenderer"]["text"]["runs"]
                .as_array().into_iter().flatten().filter_map(|run| run["text"].as_str()).collect()
        };
        let title = Some(column(0)).filter(|t| !t.trim().is_empty())?;
        // "Artist • Album • 3:22"
        let details = column(1);
        let parts: Vec<&str> = details.split(" • ").collect();
        let duration = parts.last().and_then(|d| d.trim().split_once(':')).and_then(|(m, s)| Some(m.parse::<f64>().ok()? * 60.0 + s.parse::<f64>().ok()?));
        Some(Hit { title, artist: parts[0].to_string(), duration, id: id.to_string() })
    }).collect()
}

fn ytmusic_browse_id(next: &Value) -> Option<String> {
    next["contents"]["singleColumnMusicWatchNextResultsRenderer"]["tabbedRenderer"]["watchNextTabbedResultsRenderer"]["tabs"]
        .as_array()?
        .iter()
        .filter_map(|tab| tab["tabRenderer"]["endpoint"]["browseEndpoint"]["browseId"].as_str())
        .find(|id| id.starts_with("MPLY"))
        .map(str::to_string)
}

fn ytmusic_lrc(browse: &Value) -> Option<String> {
    let lines = browse["contents"]["elementRenderer"]["newElement"]["type"]["componentType"]["model"]["timedLyricsModel"]["lyricsData"]["timedLyricsData"].as_array()?;
    let lrc: Vec<String> = lines.iter().filter_map(|line| {
        let ms: u64 = line["cueRange"]["startTimeMilliseconds"].as_str()?.parse().ok()?;
        let text = line["lyricLine"].as_str().unwrap_or_default().trim();
        // "♪" marks an instrumental break
        let text = if text == "♪" { "" } else { text };
        Some(format!("[{:02}:{:02}.{:02}]{}", ms / 60_000, ms / 1000 % 60, ms % 1000 / 10, text))
    }).collect();
    lrc.iter().any(|l| !l.ends_with(']')).then(|| lrc.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_netease_search() {
        let body = json!({"result": {"songs": [
            {"id": 101, "name": "Paper Boats", "artists": [{"name": "Glass Harbour"}, {"name": "Lantern Choir"}], "duration": 181500},
            {"id": 102, "name": "Paper Boats", "artists": [], "duration": 0},
            {"name": "No id"}
        ]}});
        let hits = netease_search(&body);
        assert_eq!(hits.len(), 2);
        assert_eq!((hits[0].id, hits[0].artist.as_str(), hits[0].duration), (101, "Glass Harbour, Lantern Choir", Some(181.5)));
        assert_eq!(hits[1].duration, None);
        assert!(netease_search(&json!({"code": 200})).is_empty());
    }

    #[test]
    fn netease_drops_credits() {
        let body = json!({"lrc": {"lyric": "[00:00.000] 作词 : Someone\n[00:00.025] 制作人：Someone Else\n[00:01.500]Paper boats along the canal\n[00:05.000]Time: half past nine"}});
        assert_eq!(netease_lrc(&body).unwrap(), "[00:01.500]Paper boats along the canal\n[00:05.000]Time: half past nine");
    }

    #[test]
    fn netease_without_lyrics() {
        assert_eq!(netease_lrc(&json!({"nolyric": true, "lrc": {"lyric": ""}})), None);
        assert_eq!(netease_lrc(&json!({"uncollected": true})), None);
        assert_eq!(netease_lrc(&json!({"lrc": {"lyric": "[00:00.00] 纯音乐，请欣赏"}})), None);
        assert_eq!(netease_lrc(&json!({"lrc": {"lyric": "[00:00.000] 作词 : Someone\n[00:00.100]"}})), None);
    }

    fn ytm_item(video_id: &str, title: &str, details: &str) -> Value {
        json!({"musicResponsiveListItemRenderer": {
            "playlistItemData": {"videoId": video_id},
            "flexColumns": [
                {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": title}]}}},
                {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": details.split_inclusive(" • ").map(|t| json!({"text": t})).collect::<Vec<_>>()}}}
            ]
        }})
    }

    #[test]
    fn parses_ytmusic_search() {
        let body = json!({"contents": {"tabbedSearchResultsRenderer": {"tabs": [{"tabRenderer": {"content": {"sectionListRenderer": {"contents": [
            {"musicShelfRenderer": {"contents": [
                ytm_item("vid00000001", "Paper Boats", "Glass Harbour • Harbour Lights • 3:01"),
                ytm_item("", "No video", "Glass Harbour • Harbour Lights • 3:01"),
                ytm_item("vid00000002", "Paper Boats (Live)", "Glass Harbour • Live at Somewhere")
            ]}}
        ]}}}}]}}});
        let hits = ytmusic_search(&body);
        assert_eq!(hits.len(), 2);
        assert_eq!((hits[0].id.as_str(), hits[0].title.as_str(), hits[0].artist.as_str(), hits[0].duration), ("vid00000001", "Paper Boats", "Glass Harbour", Some(181.0)));
        assert_eq!(hits[1].duration, None);
    }

    #[test]
    fn finds_ytmusic_lyrics_tab() {
        let next = json!({"contents": {"singleColumnMusicWatchNextResultsRenderer": {"tabbedRenderer": {"watchNextTabbedResultsRenderer": {"tabs": [
            {"tabRenderer": {"title": "Up next"}},
            {"tabRenderer": {"endpoint": {"browseEndpoint": {"browseId": "MPLYt_invented-1"}}}},
            {"tabRenderer": {"endpoint": {"browseEndpoint": {"browseId": "MPTRt_invented-1"}}}}
        ]}}}}});
        assert_eq!(ytmusic_browse_id(&next).as_deref(), Some("MPLYt_invented-1"));
        assert_eq!(ytmusic_browse_id(&json!({})), None);
    }

    fn ytm_browse(lines: Value) -> Value {
        json!({"contents": {"elementRenderer": {"newElement": {"type": {"componentType": {"model": {"timedLyricsModel": {"lyricsData": {"timedLyricsData": lines}}}}}}}}})
    }

    #[test]
    fn parses_ytmusic_timed_lyrics() {
        let browse = ytm_browse(json!([
            {"lyricLine": "Paper boats along the canal", "cueRange": {"startTimeMilliseconds": "1170", "endTimeMilliseconds": "5000"}},
            {"lyricLine": "♪", "cueRange": {"startTimeMilliseconds": "65430"}},
            {"lyricLine": "Lanterns fading in the rain", "cueRange": {"startTimeMilliseconds": "178000"}}
        ]));
        assert_eq!(ytmusic_lrc(&browse).unwrap(), "[00:01.17]Paper boats along the canal\n[01:05.43]\n[02:58.00]Lanterns fading in the rain");
        assert_eq!(ytmusic_lrc(&ytm_browse(json!([{"lyricLine": "♪", "cueRange": {"startTimeMilliseconds": "0"}}]))), None);
        assert_eq!(ytmusic_lrc(&json!({"contents": {}})), None);
    }
}
