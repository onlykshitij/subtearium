use crate::server::state::{AppState, LyricSource, SongStatus};
use crate::server::calls::{get_lyric, netease_lyric, ytmusic_lyric};
use crate::server::matching::{pick, Candidate};
use std::path::PathBuf;
use lofty::file::{AudioFile, TaggedFileExt};
use lofty::tag::Accessor;
use reqwest::Client;
use futures::stream::{self, StreamExt};
use tokio::fs;
use crate::server::misc::{log, shift_lrc_timestamps, is_synced};

pub fn offset_lrc(state: &AppState, offset_lyric: Option<(String, f32)>){
    if let Some((path, offset)) = offset_lyric {
        let lrc_path = PathBuf::from(&path).with_extension("lrc");
        let lrc_path_str = lrc_path.to_string_lossy().to_string();

        match shift_lrc_timestamps(&lrc_path_str, offset) {
            Ok(_) => log(state, 2, &format!("Subtitle at path {} shifted by {}s", path, offset )),
            Err(e) => log(state, 3, &format!("Subtitle at path {} failed shifting with: {}", path, e )),
        }
    }
}

pub fn lock_lrc(state: &AppState, toggle_lock: Option<String>){
    if let Some(path) = toggle_lock {
        let mut data = state.write().unwrap();
        
        if let Some(current_status) = data.library.get(&path).cloned() {
            if current_status == SongStatus::Locked {
                let lrc_path = PathBuf::from(&path).with_extension("lrc");
                
                let new_status = if lrc_path.exists() {
                    if is_synced(&lrc_path) {
                        SongStatus::Synced
                    } else {
                        SongStatus::Plain
                    }
                } else {
                    SongStatus::NoResult
                };
                
                data.library.insert(path.clone(), new_status);
                data.save_trig = true;
                
                drop(data); 
                log(state, 1, &format!("Unlocked: {}", path));
                
            } else {
                data.library.insert(path.clone(), SongStatus::Locked);
                data.save_trig = true;
                
                drop(data);
                log(state, 1, &format!("Locked: {}", path));
            }
            let _ = update_stats(state);
        }
    }
}


pub fn update_stats(state: &AppState) -> std::io::Result<()> {
    let mut data = state.write().unwrap();
    data.songs_amount = data.library.len() as i32;
    data.songs_locked = data.library.values().filter(|s| **s==SongStatus::Locked).count() as i32;
    data.songs_unaccounted = data.library.values().filter(|s| **s==SongStatus::Unaccounted).count() as i32;
    data.songs_tagerr = data.library.values().filter(|s| **s==SongStatus::TagErr).count() as i32;
    data.songs_noresult = data.library.values().filter(|s| **s==SongStatus::NoResult).count() as i32;
    data.songs_plain = data.library.values().filter(|s| **s==SongStatus::Plain).count() as i32;
    data.songs_synced = data.library.values().filter(|s| **s==SongStatus::Synced).count() as i32;
    Ok(())
}


pub async fn search_missing(state: &AppState) -> std::io::Result<()> {
    let songs;
    let enable_synced;
    {
        let data = state.read().unwrap();
        songs = data.library.clone();
        enable_synced = data.enable_synced;
    }
    let paths: Vec<&String> = songs.iter().filter_map(|s| {
        if 
            *s.1 >= SongStatus::Synced || 
            (*s.1 == SongStatus::Plain && !enable_synced)
        {
            None
        } else {
            Some(s.0)
        }
    } ).collect();

    let client = Client::new();
    let concurrency_limit = 4;

    stream::iter(paths).for_each_concurrent(concurrency_limit, |path| {
        let state_clone = state.clone(); 
        let client_clone = client.clone();
        async move {
            let _ = search_single(&state_clone, &client_clone, path).await;
        }
    }).await;

    Ok(())
}

pub async fn search_single(state: &AppState, client: &Client, path: &str) -> std::io::Result<()> {
    if let Ok(status) = handle_song(state, client, path.into()).await {
        let mut data = state.write().unwrap(); 
        if 
            let Some(val) = data.library.get_mut(path)
            && status > *val 
        {
            let old_status = val.clone();
            *val = status.clone();
            match old_status {
                SongStatus::Unaccounted => data.songs_unaccounted -= 1,
                SongStatus::TagErr      => data.songs_tagerr -= 1,
                SongStatus::NoResult    => data.songs_noresult -= 1,
                SongStatus::Plain       => data.songs_plain -= 1,
                SongStatus::Synced      => data.songs_synced -= 1,
                SongStatus::Locked      => data.songs_locked -= 1,
            }
            match status {
                SongStatus::Unaccounted => data.songs_unaccounted += 1,
                SongStatus::TagErr      => data.songs_tagerr += 1,
                SongStatus::NoResult    => data.songs_noresult += 1,
                SongStatus::Plain       => data.songs_plain += 1,
                SongStatus::Synced      => data.songs_synced += 1,
                SongStatus::Locked      => data.songs_locked += 1,
            }
        }
    }
    
    Ok(())
}


pub async fn handle_song(state: &AppState, client: &Client, path: PathBuf) -> std::io::Result<SongStatus> {
    let enable_synced;
    let enable_plain;
    let sources;
    {
        let data = state.read().unwrap();
        enable_synced = data.enable_synced;
        enable_plain = data.enable_plain;
        sources = data.sources.clone();
    }

    // to avoid blocking tokio with slow drives
    let path_clone = path.clone();
    let blocking_result = tokio::task::spawn_blocking(move || {
        lofty::read_from_path(&path_clone)
    }).await;
    let tag = match blocking_result {
        Ok(Ok(t)) => t, // Thread joined and file readed
        _ => {
            log(state, 0, &format!("Corrupted tags: {}", path.to_str().unwrap_or("Logging err")));
            return Ok(SongStatus::TagErr);
        }
    };

    let duration = tag.properties().duration().as_secs() as u32;
    let primary = match tag.primary_tag() {
        Some(t) => t,
        None => {return Ok(SongStatus::TagErr)},
    };
    let title = primary.title().unwrap_or_default();
    let artist = primary.artist().unwrap_or_default();
    let album = primary.album().unwrap_or_default();

    if title.trim().is_empty() {
        log(state, 0, &format!("Missing title: {} | {}", path.to_str().unwrap_or("Logging err"), title));
        return Ok(SongStatus::TagErr);
    } else if artist.trim().is_empty() {
        log(state, 0, &format!("Missing artist: {} | {}", path.to_str().unwrap_or("Logging err"), artist));
        return Ok(SongStatus::TagErr);
    } else if album.trim().is_empty() {
        log(state, 0, &format!("Missing album: {} | {}", path.to_str().unwrap_or("Logging err"), album));
        return Ok(SongStatus::TagErr);
    } else if !(3..=36000).contains(&duration) {
        log(state, 0, &format!("Missing duration: {} | {}", path.to_str().unwrap_or("Logging err"), duration));
        return Ok(SongStatus::TagErr);
    }
    let secs = duration as f64;
    let duration = duration.to_string();
    // if duration.chars().count() < 2 {
    //     log(state, 0, &format!("Missing duration: {} | {}", path.to_str().unwrap_or("Logging err"), duration));
    //     return Ok(SongStatus::TagErr);
    // }
    let path_str = path.to_str().unwrap_or("Logging err");

    let enabled = |source| sources.contains(&source);
    let (lrclib, netease, ytmusic) = futures::join!(
        async { if enabled(LyricSource::Lrclib) { Some(get_lyric(client, &title, &artist, &album, &duration).await) } else { None } },
        async { if enabled(LyricSource::NetEase) { Some(netease_lyric(client, &title, &artist, secs).await) } else { None } },
        async { if enabled(LyricSource::YouTubeMusic) { Some(ytmusic_lyric(client, &title, &artist, secs).await) } else { None } },
    );

    let mut candidates = Vec::new();
    let mut bad_request = None;
    match lrclib {
        Some(Ok(track)) => candidates.push(Candidate { source: LyricSource::Lrclib, synced: track.synced_lyrics, plain: track.plain_lyrics }),
        Some(Err(e)) if e.code == 400 => bad_request = Some(e.message),
        _ => {}
    }
    for (source, result) in [(LyricSource::NetEase, netease), (LyricSource::YouTubeMusic, ytmusic)] {
        match result {
            Some(Ok(Some(lyrics))) => candidates.push(Candidate { source, synced: Some(lyrics), plain: None }),
            Some(Err(e)) => log(state, 0, &format!("{} lookup failed: {} | {}", source.name(), e, path_str)),
            _ => {}
        }
    }

    let Some(best) = pick(&candidates, secs, enable_synced, enable_plain, &sources) else {
        if let Some(message) = bad_request {
            log(state, 3, &format!(
                "400 api error: {} | {}. Sent -> Title: {}, Artist: {}, Album: {}, Duration: {}s", 
                message, path_str, title, artist, album, duration
            ));
            return Ok(SongStatus::TagErr);
        }
        log(state, 0, &format!("\nFound no results: {}", path_str));
        return Ok(SongStatus::NoResult);
    };

    let lrc_path = path.with_extension("lrc");
    // plain lyrics never replace an existing file, which may hold manual edits
    if !best.synced && lrc_path.exists() {
        return Ok(SongStatus::Plain);
    }
    fs::write(&lrc_path, best.text.as_bytes()).await?;
    let kind = if best.synced { "synced" } else { "only plain" };
    log(state, 0, &format!("\nFound {} lyrics on {} ({} other sources agree): {}", kind, best.source.name(), best.agreeing, path_str));
    Ok(if best.synced { SongStatus::Synced } else { SongStatus::Plain })
}
