use crate::server::state::LyricSource;
use std::cmp::Reverse;
use std::collections::HashSet;

/// Search hits further apart in length are almost always another recording.
const MAX_DURATION_DELTA: f64 = 5.0;
const MIN_TITLE_SIMILARITY: f64 = 0.6;
/// Word overlap from which two lyrics count as the same song.
const MIN_TEXT_AGREEMENT: f64 = 0.5;
/// Tag durations are whole seconds and sources time lines a little differently.
const END_SLACK: f64 = 2.0;

/// A search result, reduced to what `rank` compares.
pub struct Hit<T> {
    pub title: String,
    pub artist: String,
    pub duration: Option<f64>,
    pub id: T,
}

/// Lyrics one source returned for a track.
pub struct Candidate {
    pub source: LyricSource,
    pub synced: Option<String>,
    pub plain: Option<String>,
}

#[derive(Debug, PartialEq)]
pub struct Pick {
    pub source: LyricSource,
    pub text: String,
    pub synced: bool,
    /// How many other sources have the same words
    pub agreeing: usize,
}

fn words(s: &str) -> HashSet<String> {
    let mut out = String::new();
    for c in s.to_lowercase().chars() {
        // Chinese and Japanese have no spaces, so each character counts as a word
        if matches!(c, '\u{3040}'..='\u{30ff}' | '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}') {
            out.extend([' ', c, ' ']);
        } else if c.is_alphanumeric() || c.is_whitespace() {
            out.push(c);
        }
    }
    out.split_whitespace().map(str::to_string).collect()
}

fn jaccard(a: &HashSet<String>, b: &HashSet<String>) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    a.intersection(b).count() as f64 / a.union(b).count() as f64
}

fn similarity(a: &str, b: &str) -> f64 {
    jaccard(&words(a), &words(b))
}

/// Drops brackets, " - ..." suffixes and featured artists, so "Song (Remastered 2011)",
/// "Song - Radio Edit" and "Song feat. X" all compare as "Song". Applied to both sides.
fn clean_title(title: &str) -> String {
    let mut out = String::new();
    let mut depth = 0i32;
    for c in title.chars() {
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' => depth = (depth - 1).max(0),
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    for sep in [" - ", " feat. ", " feat ", " ft. ", " featuring "] {
        if let Some(i) = out.to_ascii_lowercase().find(sep) {
            out.truncate(i);
        }
    }
    if out.trim().is_empty() { title.to_string() } else { out }
}

/// Search hits worth fetching lyrics for, best first. The title must match and the length must be
/// within 5 s; a same-artist hit with the wrong title would otherwise slip through.
pub fn rank<T>(title: &str, artist: &str, duration: f64, hits: Vec<Hit<T>>) -> Vec<Hit<T>> {
    let title = clean_title(title);
    let mut scored: Vec<(f64, Hit<T>)> = hits
        .into_iter()
        .filter_map(|h| {
            let title_sim = similarity(&clean_title(&h.title), &title);
            let delta = h.duration.map(|d| (d - duration).abs());
            if title_sim < MIN_TITLE_SIMILARITY || delta.is_some_and(|d| d > MAX_DURATION_DELTA) {
                return None;
            }
            let score = title_sim * 0.5
                + similarity(&h.artist, artist) * 0.3
                + delta.map_or(0.0, |d| 0.15 * (1.0 - d / MAX_DURATION_DELTA));
            Some((score, h))
        })
        .collect();
    scored.sort_by(|a, b| b.0.total_cmp(&a.0));
    scored.into_iter().map(|(_, h)| h).collect()
}

/// "mm:ss.xx", "mm:ss" or "mm:ss:xx" in seconds; None for metadata tags like "ar:Artist".
fn parse_time(tag: &str) -> Option<f64> {
    let (min, sec) = tag.split_once(':')?;
    let sec = sec.replacen(':', ".", 1);
    if !sec.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return None;
    }
    Some(min.parse::<u32>().ok()? as f64 * 60.0 + sec.parse::<f64>().ok()?)
}

/// Timed lines of an LRC text, sorted by time. A line with several tags appears once per tag.
pub fn parse_lrc(text: &str) -> Vec<(f64, String)> {
    let mut lines = Vec::new();
    for line in text.lines() {
        let mut rest = line.trim();
        let mut times = Vec::new();
        while let Some((tag, after)) = rest.strip_prefix('[').and_then(|r| r.split_once(']')) {
            let Some(t) = parse_time(tag) else { break };
            times.push(t);
            rest = after;
        }
        lines.extend(times.into_iter().map(|t| (t, rest.trim().to_string())));
    }
    lines.sort_by(|a, b| a.0.total_cmp(&b.0));
    lines
}

/// The lyrics to write, or None. Lyrics whose words match another source's beat lyrics that match
/// none, since a wrong-song entry rarely agrees with anything. Then synced beats plain, more
/// agreement beats less, and the position in `order` breaks ties. Synced lyrics whose last line
/// starts after the track ends are only used as plain text.
pub fn pick(
    candidates: &[Candidate],
    duration: f64,
    enable_synced: bool,
    enable_plain: bool,
    order: &[LyricSource],
) -> Option<Pick> {
    let mut texts = Vec::new();
    let mut options = Vec::new();
    for c in candidates {
        let lines = c.synced.as_deref().map(parse_lrc).unwrap_or_default();
        let has_synced = lines.iter().any(|(_, t)| !t.is_empty());
        let plain = c.plain.clone().filter(|p| !p.trim().is_empty()).or_else(|| {
            has_synced.then(|| lines.iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>().join("\n"))
        });
        texts.push(words(plain.as_deref().unwrap_or_default()));
        let fits = lines.last().is_some_and(|(t, _)| *t <= duration + END_SLACK);
        options.push(if enable_synced && has_synced && fits {
            c.synced.clone().map(|s| (s, true))
        } else if enable_plain {
            plain.map(|p| (p, false))
        } else {
            None
        });
    }

    options
        .into_iter()
        .enumerate()
        .filter_map(|(i, option)| {
            let (text, synced) = option?;
            let agreeing = (0..texts.len())
                .filter(|&j| j != i && jaccard(&texts[i], &texts[j]) >= MIN_TEXT_AGREEMENT)
                .count();
            Some(Pick { source: candidates[i].source, text, synced, agreeing })
        })
        .max_by_key(|p| {
            let rank = order.iter().position(|s| *s == p.source).unwrap_or(usize::MAX);
            (p.agreeing > 0, p.synced, p.agreeing, Reverse(rank))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use LyricSource::*;

    const ORDER: [LyricSource; 3] = [Lrclib, NetEase, YouTubeMusic];

    const SONG: &str = "[00:01.00]Paper boats along the canal\n[00:05.50]Carry every word I never said\n[02:58.00]Lanterns fading in the rain";
    const SONG_PLAIN: &str = "Paper boats along the canal\nCarry every word I never said\nLanterns fading in the rain";
    const OTHER_SONG: &str = "[00:02.00]Copper wires humming through the night\n[00:06.00]Static voices calling out my name\n[03:01.00]Satellites are falling into place";

    fn synced(source: LyricSource, text: &str) -> Candidate {
        Candidate { source, synced: Some(text.to_string()), plain: None }
    }

    fn plain(source: LyricSource, text: &str) -> Candidate {
        Candidate { source, synced: None, plain: Some(text.to_string()) }
    }

    fn hit(title: &str, artist: &str, duration: Option<f64>, id: u32) -> Hit<u32> {
        Hit { title: title.to_string(), artist: artist.to_string(), duration, id }
    }

    #[test]
    fn parses_lrc_lines() {
        let lines = parse_lrc("[ar:Glass Harbour]\n[00:12.50][01:02:25]Chorus line\n[00:01.000]First\nno tag");
        assert_eq!(
            lines,
            vec![(1.0, "First".to_string()), (12.5, "Chorus line".to_string()), (62.25, "Chorus line".to_string())]
        );
    }

    #[test]
    fn ranks_by_title_and_duration() {
        let hits = vec![
            hit("Another Song", "Glass Harbour", Some(180.0), 1),
            hit("Paper Boats (Remastered 2011)", "Someone Else", Some(181.0), 2),
            hit("Paper Boats", "Glass Harbour", Some(200.0), 3),
            hit("Paper Boats feat. Lantern Choir", "Glass Harbour", Some(182.0), 4),
            hit("Paper Boats - Radio Edit", "Glass Harbour", None, 5),
        ];
        let ids: Vec<u32> = rank("Paper Boats", "Glass Harbour", 180.0, hits).into_iter().map(|h| h.id).collect();
        // 1 has the wrong title, 3 is 20 s longer, 2 is by another artist
        assert_eq!(ids, vec![4, 5, 2]);
    }

    #[test]
    fn synced_beats_plain() {
        let c = [plain(Lrclib, SONG_PLAIN), synced(YouTubeMusic, SONG)];
        let p = pick(&c, 180.0, true, true, &ORDER).unwrap();
        assert_eq!((p.source, p.synced, p.agreeing), (YouTubeMusic, true, 1));
    }

    #[test]
    fn agreement_beats_order() {
        let c = [synced(Lrclib, OTHER_SONG), synced(NetEase, SONG), synced(YouTubeMusic, SONG)];
        let p = pick(&c, 185.0, true, true, &ORDER).unwrap();
        assert_eq!((p.source, p.agreeing), (NetEase, 1));
    }

    #[test]
    fn agreeing_plain_beats_lone_synced() {
        let c = [
            synced(Lrclib, OTHER_SONG),
            plain(NetEase, "Paper boats along the canal\nCarry every word I never said"),
            plain(YouTubeMusic, SONG_PLAIN),
        ];
        let p = pick(&c, 185.0, true, true, &ORDER).unwrap();
        assert_eq!((p.source, p.synced), (NetEase, false));
    }

    #[test]
    fn chinese_lines_agree_despite_line_breaks() {
        let c = [
            synced(Lrclib, "[00:01.00]纸船顺着运河漂\n[00:05.00]带走我没说的话\n[02:50.00]灯笼在雨里慢慢暗"),
            synced(NetEase, "[00:02.00]夜里铜线嗡嗡响\n[00:06.00]静电在喊我的名字\n[02:55.00]卫星一颗颗落下"),
            synced(YouTubeMusic, "[00:01.00]纸船顺着运河漂带走我没说的话\n[02:50.00]灯笼在雨里慢慢暗"),
        ];
        let p = pick(&c, 180.0, true, true, &[NetEase, Lrclib, YouTubeMusic]).unwrap();
        assert_eq!((p.source, p.agreeing), (Lrclib, 1));
    }

    #[test]
    fn order_breaks_ties() {
        let c = [synced(YouTubeMusic, SONG), synced(NetEase, OTHER_SONG)];
        assert_eq!(pick(&c, 185.0, true, true, &ORDER).unwrap().source, NetEase);
        assert_eq!(pick(&c, 185.0, true, true, &[YouTubeMusic, NetEase]).unwrap().source, YouTubeMusic);
    }

    #[test]
    fn lyrics_past_the_end_are_not_synced() {
        let c = [synced(Lrclib, SONG)];
        // last line at 2:58, track is 2:50
        assert_eq!(pick(&c, 170.0, true, false, &ORDER), None);
        let p = pick(&c, 170.0, true, true, &ORDER).unwrap();
        assert_eq!((p.synced, p.text.as_str()), (false, SONG_PLAIN));
    }

    #[test]
    fn respects_disabled_kinds() {
        assert_eq!(pick(&[plain(Lrclib, SONG_PLAIN)], 180.0, true, false, &ORDER), None);
        assert_eq!(pick(&[synced(Lrclib, "[00:01.00]")], 180.0, true, true, &ORDER), None);
    }
}
