use crate::scan::{collect_music_paths, extract_first_artist, is_music_file};
use crate::tag::{ALBUM_ID_KEY, ARTIST_ID_KEY, SONG_ID_KEY, read_omm_key, save_with_ids};
use console::style;
use indicatif::{ProgressBar, ProgressStyle};
use lofty::prelude::*;
use lofty::tag::{ItemKey, Tag, TagType};
use rayon::prelude::*;
use reqwest::blocking::Client;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use std::cmp::Ordering;
use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use tracing::{debug, error, info, warn};

const LRCLIB_API: &str = "https://lrclib.net/api";
const MAX_WORKERS: usize = 4;
const MAX_ATTEMPTS: u32 = 6;
const REQUEST_INTERVAL: Duration = Duration::from_millis(700);
const MAX_BACKOFF_SECS: u64 = 60;
const DURATION_TOLERANCE_SECS: f64 = 3.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Quality {
    Missing,
    Plain,
    Synced,
    Enhanced,
}

impl Quality {
    fn label(self) -> &'static str {
        match self {
            Quality::Missing => "none",
            Quality::Plain => "plain",
            Quality::Synced => "lrc",
            Quality::Enhanced => "enhanced lrc",
        }
    }
}

#[derive(Debug, Clone)]
struct Fetched {
    quality: Quality,
    text: String,
}

#[derive(Debug, PartialEq, Eq)]
enum Decision {
    Write,
    Same,
    KeepBetter,
    KeepGoodEnough,
}

enum Lookup {
    Found(Fetched),
    Instrumental,
    NotFound,
}

enum Outcome {
    Updated(Quality, Quality),
    Same,
    Kept,
    NotFound,
    Instrumental,
    Skipped(&'static str),
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Track {
    #[serde(default)]
    track_name: Option<String>,
    #[serde(default)]
    artist_name: Option<String>,
    #[serde(default)]
    duration: Option<f64>,
    #[serde(default)]
    instrumental: bool,
    #[serde(default)]
    plain_lyrics: Option<String>,
    #[serde(default)]
    synced_lyrics: Option<String>,
    #[serde(default)]
    has_word_sync: bool,
    #[serde(default)]
    lyricsfile: Option<String>,
}

#[derive(Debug, Deserialize)]
struct LyricsFile {
    #[serde(default)]
    lines: Vec<LyricsFileLine>,
}

#[derive(Debug, Deserialize)]
struct LyricsFileLine {
    #[serde(default)]
    text: String,
    #[serde(default)]
    start_ms: Option<u64>,
    #[serde(default)]
    end_ms: Option<u64>,
    #[serde(default)]
    words: Vec<LyricsFileWord>,
}

#[derive(Debug, Deserialize)]
struct LyricsFileWord {
    #[serde(default)]
    text: String,
    #[serde(default)]
    start_ms: Option<u64>,
}

struct Query {
    title: String,
    artist: String,
    duration: Option<f64>,
}

fn stamp_len(s: &str, open: u8, close: u8) -> Option<usize> {
    let b = s.as_bytes();
    if b.first() != Some(&open) {
        return None;
    }
    let mut i = 1;
    let start = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    if i == start || i - start > 3 || b.get(i) != Some(&b':') {
        return None;
    }
    i += 1;
    let start = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    if i - start != 2 {
        return None;
    }
    if matches!(b.get(i), Some(b'.') | Some(b':')) {
        i += 1;
        let start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == start || i - start > 3 {
            return None;
        }
    }
    if b.get(i) == Some(&close) {
        Some(i + 1)
    } else {
        None
    }
}

fn strip_line_stamps(line: &str) -> (usize, &str) {
    let mut rest = line.trim_start();
    let mut count = 0;
    while let Some(len) = stamp_len(rest, b'[', b']') {
        count += 1;
        rest = rest[len..].trim_start();
    }
    (count, rest)
}

fn has_word_stamp(s: &str) -> bool {
    s.char_indices()
        .any(|(i, c)| c == '<' && stamp_len(&s[i..], b'<', b'>').is_some())
}

fn strip_word_stamps(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if s.as_bytes()[i] == b'<'
            && let Some(len) = stamp_len(&s[i..], b'<', b'>')
        {
            i += len;
            continue;
        }
        let ch = s[i..].chars().next().expect("index is on a char boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn classify(text: &str) -> Quality {
    if text.trim().is_empty() {
        return Quality::Missing;
    }
    let mut timed = false;
    let mut enhanced = false;
    for line in text.lines() {
        let (count, rest) = strip_line_stamps(line);
        if count > 0 {
            timed = true;
            if has_word_stamp(rest) {
                enhanced = true;
            }
        }
    }
    if enhanced {
        Quality::Enhanced
    } else if timed {
        Quality::Synced
    } else {
        Quality::Plain
    }
}

fn normalize(text: &str) -> String {
    text.trim_start_matches('\u{feff}')
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

fn words_only(text: &str) -> String {
    text.lines()
        .map(|line| {
            let (_, rest) = strip_line_stamps(line);
            strip_word_stamps(rest)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        })
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn richness(text: &str) -> usize {
    if classify(text) >= Quality::Synced {
        text.lines()
            .filter(|line| strip_line_stamps(line).0 > 0)
            .count()
    } else {
        text.lines().filter(|line| !line.trim().is_empty()).count()
    }
}

fn decide(existing: &str, fetched: &Fetched, force: bool) -> Decision {
    let existing = normalize(existing);
    if existing == fetched.text {
        return Decision::Same;
    }
    let existing_quality = classify(&existing);
    match fetched.quality.cmp(&existing_quality) {
        Ordering::Greater => Decision::Write,
        Ordering::Less => Decision::KeepBetter,
        Ordering::Equal => {
            let existing_words = words_only(&existing);
            let fetched_words = words_only(&fetched.text);
            let richer = fetched_words.contains(&existing_words)
                && richness(&fetched.text) > richness(&existing);
            if existing_words == fetched_words && !force {
                Decision::Same
            } else if force || richer {
                Decision::Write
            } else {
                Decision::KeepGoodEnough
            }
        }
    }
}

fn stamp(ms: u64, open: char, close: char) -> String {
    let cs = (ms + 5) / 10;
    format!(
        "{open}{:02}:{:02}.{:02}{close}",
        cs / 6000,
        cs / 100 % 60,
        cs % 100
    )
}

fn enhanced_from_lyricsfile(yaml: &str) -> Option<String> {
    let file: LyricsFile = serde_norway::from_str(yaml).ok()?;
    let mut out = Vec::new();
    let mut has_words = false;
    for line in &file.lines {
        let Some(start) = line.start_ms else {
            continue;
        };
        let words: Vec<(u64, &str)> = line
            .words
            .iter()
            .filter_map(|w| Some((w.start_ms?, w.text.trim())))
            .filter(|(_, text)| !text.is_empty())
            .collect();
        if words.is_empty() {
            out.push(format!("{}{}", stamp(start, '[', ']'), line.text.trim()));
            continue;
        }
        has_words = true;
        let mut text = stamp(start, '[', ']');
        for (i, (ms, word)) in words.iter().enumerate() {
            if i > 0 {
                text.push(' ');
            }
            text.push_str(&stamp(*ms, '<', '>'));
            text.push_str(word);
        }
        if let Some(end) = line.end_ms {
            text.push(' ');
            text.push_str(&stamp(end, '<', '>'));
        }
        out.push(text);
    }
    has_words.then(|| out.join("\n"))
}

fn pick_lyrics(track: &Track) -> Option<Fetched> {
    if track.has_word_sync
        && let Some(yaml) = track.lyricsfile.as_deref()
        && let Some(raw) = enhanced_from_lyricsfile(yaml)
    {
        let text = normalize(&raw);
        if classify(&text) == Quality::Enhanced {
            return Some(Fetched {
                quality: Quality::Enhanced,
                text,
            });
        }
    }
    if let Some(synced) = track.synced_lyrics.as_deref() {
        let text = normalize(synced);
        let quality = classify(&text);
        if quality >= Quality::Synced {
            return Some(Fetched { quality, text });
        }
    }
    let text = normalize(track.plain_lyrics.as_deref()?);
    if text.is_empty() {
        return None;
    }
    let quality = classify(&text);
    Some(Fetched { quality, text })
}

fn fold(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

static NEXT_SLOT: LazyLock<Mutex<Instant>> = LazyLock::new(|| Mutex::new(Instant::now()));

fn throttle() {
    let wait = {
        let mut next = NEXT_SLOT.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let at = (*next).max(now);
        *next = at + REQUEST_INTERVAL;
        at - now
    };
    if !wait.is_zero() {
        std::thread::sleep(wait);
    }
}

fn penalize(secs: u64) {
    let mut next = NEXT_SLOT.lock().unwrap_or_else(|e| e.into_inner());
    let until = Instant::now() + Duration::from_secs(secs);
    if until > *next {
        *next = until;
    }
}

fn request<T: DeserializeOwned>(
    client: &Client,
    path: &str,
    query: &[(&str, String)],
) -> Result<Option<T>, String> {
    let url = format!("{LRCLIB_API}/{path}");
    for attempt in 1..=MAX_ATTEMPTS {
        let last = attempt == MAX_ATTEMPTS;
        throttle();
        match client.get(&url).query(query).send() {
            Ok(resp) => {
                let status = resp.status();
                if status == reqwest::StatusCode::NOT_FOUND
                    || status == reqwest::StatusCode::BAD_REQUEST
                {
                    return Ok(None);
                }
                if status.is_success() {
                    return resp.json::<T>().map(Some).map_err(|e| e.to_string());
                }
                if (status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error())
                    && !last
                {
                    let wait = resp
                        .headers()
                        .get(reqwest::header::RETRY_AFTER)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.parse::<u64>().ok())
                        .unwrap_or(1 << attempt)
                        .clamp(1, MAX_BACKOFF_SECS);
                    warn!("lrclib returned {}, pausing {}s", status, wait);
                    penalize(wait);
                    continue;
                }
                return Err(format!("lrclib returned {status}"));
            }
            Err(e) => {
                if last {
                    return Err(e.to_string());
                }
                penalize(1 << attempt.min(5));
            }
        }
    }
    Err("lrclib request failed".to_string())
}

fn duration_ok(wanted: Option<f64>, got: Option<f64>) -> bool {
    match (wanted, got) {
        (Some(w), Some(g)) => (w - g).abs() <= DURATION_TOLERANCE_SECS,
        _ => true,
    }
}

fn from_track(track: &Track) -> Option<Lookup> {
    if let Some(fetched) = pick_lyrics(track) {
        return Some(Lookup::Found(fetched));
    }
    if track.instrumental {
        return Some(Lookup::Instrumental);
    }
    None
}

fn consider(best: &mut Option<(Fetched, f64)>, fetched: Fetched, diff: f64) {
    let better = match best {
        None => true,
        Some((b, bd)) => {
            fetched.quality > b.quality || (fetched.quality == b.quality && diff < *bd)
        }
    };
    if better {
        *best = Some((fetched, diff));
    }
}

fn duration_diff(wanted: Option<f64>, got: Option<f64>) -> f64 {
    match (wanted, got) {
        (Some(w), Some(g)) => (w - g).abs(),
        _ => 0.0,
    }
}

const CONNECTORS: &[&str] = &["and", "feat", "ft", "featuring", "with", "x", "vs"];

fn artist_tokens(s: &str) -> Vec<String> {
    let mut tokens: Vec<String> = s
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(str::to_lowercase)
        .filter(|t| !CONNECTORS.contains(&t.as_str()))
        .collect();
    tokens.sort();
    tokens.dedup();
    tokens
}

fn artist_ok(wanted: &str, got: Option<&str>) -> bool {
    let want = artist_tokens(wanted);
    let got = got.map(artist_tokens).unwrap_or_default();
    if want.is_empty() || got.is_empty() {
        return false;
    }
    got.iter().all(|t| want.contains(t)) || want.iter().all(|t| got.contains(t))
}

fn is_enhanced(best: &Option<(Fetched, f64)>) -> bool {
    best.as_ref()
        .is_some_and(|(f, _)| f.quality == Quality::Enhanced)
}

fn lookup(client: &Client, q: &Query) -> Result<Lookup, String> {
    let mut artists = vec![q.artist.clone()];
    let first = extract_first_artist(&q.artist);
    if !first.is_empty() && first != q.artist {
        artists.push(first);
    }

    let mut best: Option<(Fetched, f64)> = None;
    let mut instrumental = false;

    let wanted = fold(&q.title);
    let mut scan = |tracks: &[Track], best: &mut Option<(Fetched, f64)>| -> bool {
        let mut matched = false;
        for track in tracks {
            if !duration_ok(q.duration, track.duration) {
                continue;
            }
            if track.track_name.as_deref().map(fold).as_deref() != Some(wanted.as_str()) {
                continue;
            }
            if !artist_ok(&q.artist, track.artist_name.as_deref()) {
                continue;
            }
            matched = true;
            match from_track(track) {
                Some(Lookup::Found(fetched)) => {
                    let diff = duration_diff(q.duration, track.duration);
                    consider(best, fetched, diff);
                }
                Some(Lookup::Instrumental) => instrumental = true,
                _ => {}
            }
        }
        matched
    };

    for artist in &artists {
        let params = [
            ("track_name", q.title.clone()),
            ("artist_name", artist.clone()),
        ];
        let Some(tracks) = request::<Vec<Track>>(client, "search", &params)? else {
            continue;
        };
        if scan(&tracks, &mut best) {
            break;
        }
    }

    let mut broad = vec![q.artist.clone()];
    broad.extend(artists.iter().skip(1).cloned());
    for artist in &broad {
        if is_enhanced(&best) || (best.is_some() && *artist != q.artist) {
            break;
        }
        let params = [("q", format!("{} {}", q.title, artist))];
        if let Some(tracks) = request::<Vec<Track>>(client, "search", &params)? {
            scan(&tracks, &mut best);
        }
    }

    drop(scan);
    if let Some((fetched, _)) = best {
        return Ok(Lookup::Found(fetched));
    }
    if instrumental {
        return Ok(Lookup::Instrumental);
    }
    Ok(Lookup::NotFound)
}

fn existing_lyrics(tag: &Tag) -> String {
    [ItemKey::Lyrics, ItemKey::UnsyncLyrics]
        .into_iter()
        .filter_map(|key| tag.get_string(key))
        .find(|s| !s.trim().is_empty())
        .unwrap_or_default()
        .to_string()
}

fn write_lyrics(path: &Path, text: &str) -> Result<(), String> {
    let mut tagged = lofty::read_from_path(path).map_err(|e| e.to_string())?;
    if tagged.primary_tag().is_none() && tagged.first_tag().is_none() {
        let tag_type = tagged.primary_tag_type();
        tagged.insert_tag(Tag::new(tag_type));
    }
    let has_primary = tagged.primary_tag().is_some();
    let tag = if has_primary {
        tagged.primary_tag_mut()
    } else {
        tagged.first_tag_mut()
    }
    .expect("a tag was just ensured");

    let ids: Vec<(&'static str, String)> = [SONG_ID_KEY, ALBUM_ID_KEY, ARTIST_ID_KEY]
        .into_iter()
        .filter_map(|key| read_omm_key(tag, key).map(|value| (key, value)))
        .collect();

    let key = if tag.tag_type() == TagType::Id3v2 {
        ItemKey::UnsyncLyrics
    } else {
        ItemKey::Lyrics
    };
    tag.remove_key(key);
    if !tag.insert_text(key, text.to_string()) {
        return Err("tag format does not support lyrics".to_string());
    }
    save_with_ids(tag.clone(), &ids, path).map_err(|e| e.to_string())
}

fn process_file(client: &Client, path: &Path, force: bool) -> Result<Outcome, String> {
    let tagged = lofty::read_from_path(path).map_err(|e| e.to_string())?;
    let duration = tagged.properties().duration().as_secs_f64();
    let tag = tagged
        .primary_tag()
        .or_else(|| tagged.first_tag())
        .ok_or_else(|| "no tags".to_string())?;

    let clean = |s: Option<std::borrow::Cow<'_, str>>| {
        s.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
    };
    let (Some(title), Some(artist)) = (clean(tag.title()), clean(tag.artist())) else {
        return Ok(Outcome::Skipped("missing title or artist"));
    };

    let existing = existing_lyrics(tag);
    let existing_quality = classify(&existing);
    if existing_quality == Quality::Enhanced && !force {
        return Ok(Outcome::Kept);
    }

    let query = Query {
        title,
        artist,
        duration: (duration > 0.0).then_some(duration),
    };

    let fetched = match lookup(client, &query)? {
        Lookup::Found(f) => f,
        Lookup::Instrumental => return Ok(Outcome::Instrumental),
        Lookup::NotFound => return Ok(Outcome::NotFound),
    };

    match decide(&existing, &fetched, force) {
        Decision::Write => {
            write_lyrics(path, &fetched.text)?;
            Ok(Outcome::Updated(existing_quality, fetched.quality))
        }
        Decision::Same => Ok(Outcome::Same),
        Decision::KeepBetter | Decision::KeepGoodEnough => Ok(Outcome::Kept),
    }
}

pub fn fetch_lyrics(path: &Path, force: bool) -> Result<(), Box<dyn Error>> {
    let files: Vec<PathBuf> = if path.is_file() {
        if !is_music_file(path) {
            return Err(format!("{} is not a supported audio file", path.display()).into());
        }
        vec![path.to_path_buf()]
    } else {
        collect_music_paths(path)
    };

    if files.is_empty() {
        println!("No music files found to process.");
        return Ok(());
    }

    let client = Client::builder()
        .user_agent(format!(
            "ufrume/{} (https://github.com/0PandaDEV/ufrume)",
            env!("CARGO_PKG_VERSION")
        ))
        .timeout(Duration::from_secs(20))
        .build()?;

    info!("fetching lyrics for {} files", files.len());
    println!(
        "  Found {} music files, fetching from lrclib",
        style(files.len()).cyan()
    );

    let start = Instant::now();
    let pb = Arc::new(ProgressBar::new(files.len() as u64));
    pb.set_style(
        ProgressStyle::default_bar()
            .template("  [{bar:40.cyan/blue}] {pos}/{len} [{elapsed_precise}] {msg}")?
            .progress_chars("█▉▊▋▌▍▎▏  "),
    );

    let updated = AtomicUsize::new(0);
    let same = AtomicUsize::new(0);
    let kept = AtomicUsize::new(0);
    let not_found = AtomicUsize::new(0);
    let instrumental = AtomicUsize::new(0);
    let skipped = AtomicUsize::new(0);
    let failed = AtomicUsize::new(0);

    let workers = rayon::current_num_threads().clamp(1, MAX_WORKERS);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .build()?;

    pool.install(|| {
        files.par_iter().for_each(|file| {
            if let Some(name) = file.file_name() {
                pb.set_message(name.to_string_lossy().to_string());
            }

            match process_file(&client, file, force) {
                Ok(Outcome::Updated(from, to)) => {
                    debug!("{}: {} -> {}", file.display(), from.label(), to.label());
                    pb.println(format!(
                        "  {} {} ({} -> {})",
                        style("Updated").green(),
                        file.display(),
                        from.label(),
                        to.label()
                    ));
                    updated.fetch_add(1, AtomicOrdering::Relaxed);
                }
                Ok(Outcome::Same) => {
                    same.fetch_add(1, AtomicOrdering::Relaxed);
                }
                Ok(Outcome::Kept) => {
                    kept.fetch_add(1, AtomicOrdering::Relaxed);
                }
                Ok(Outcome::NotFound) => {
                    debug!("no lyrics found for {}", file.display());
                    not_found.fetch_add(1, AtomicOrdering::Relaxed);
                }
                Ok(Outcome::Instrumental) => {
                    instrumental.fetch_add(1, AtomicOrdering::Relaxed);
                }
                Ok(Outcome::Skipped(reason)) => {
                    warn!("skipped {}: {}", file.display(), reason);
                    skipped.fetch_add(1, AtomicOrdering::Relaxed);
                }
                Err(err) => {
                    error!("lyrics failed for {}: {}", file.display(), err);
                    pb.println(format!("  Failed {}: {}", file.display(), err));
                    failed.fetch_add(1, AtomicOrdering::Relaxed);
                }
            }
            pb.inc(1);
        });
    });

    pb.finish_and_clear();

    let get = |c: &AtomicUsize| c.load(AtomicOrdering::Relaxed);
    println!(
        "  Updated: {}  Unchanged: {}  Kept existing: {}  Not found: {}  Instrumental: {}  Skipped: {}  Failed: {}",
        style(get(&updated)).green(),
        get(&same),
        get(&kept),
        get(&not_found),
        get(&instrumental),
        get(&skipped),
        if get(&failed) > 0 {
            style(get(&failed)).red()
        } else {
            style(get(&failed))
        }
    );
    println!("  Done in {:.1?}", start.elapsed());

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAIN: &str = "hello\nworld";
    const LRC: &str = "[00:01.00]hello\n[00:02.50]world";
    const ENH: &str = "[00:01.00]<00:01.00>hel<00:01.40>lo\n[00:02.50]<00:02.50>world";

    fn fetched(text: &str) -> Fetched {
        Fetched {
            quality: classify(text),
            text: normalize(text),
        }
    }

    #[test]
    fn classifies() {
        assert_eq!(classify(""), Quality::Missing);
        assert_eq!(classify("  \n "), Quality::Missing);
        assert_eq!(classify(PLAIN), Quality::Plain);
        assert_eq!(classify(LRC), Quality::Synced);
        assert_eq!(classify(ENH), Quality::Enhanced);
        assert_eq!(classify("[ar:someone]\nhello"), Quality::Plain);
        assert_eq!(classify("[01:2.5]x"), Quality::Plain);
        assert_eq!(classify("[01:02]x"), Quality::Synced);
        assert_eq!(classify("[00:01.00][00:20.00]x"), Quality::Synced);
    }

    #[test]
    fn upgrades_plain_to_synced() {
        assert_eq!(decide(PLAIN, &fetched(LRC), false), Decision::Write);
        assert_eq!(decide("", &fetched(PLAIN), false), Decision::Write);
        assert_eq!(decide(LRC, &fetched(ENH), false), Decision::Write);
    }

    #[test]
    fn never_downgrades() {
        assert_eq!(decide(LRC, &fetched(PLAIN), false), Decision::KeepBetter);
        assert_eq!(decide(LRC, &fetched(PLAIN), true), Decision::KeepBetter);
        assert_eq!(decide(ENH, &fetched(LRC), true), Decision::KeepBetter);
    }

    #[test]
    fn same_is_untouched() {
        assert_eq!(decide(LRC, &fetched(LRC), false), Decision::Same);
        assert_eq!(
            decide(
                "[00:01.00]hello\r\n[00:02.50]world\r\n",
                &fetched(LRC),
                false
            ),
            Decision::Same
        );
        assert_eq!(
            decide("[00:01.20]hello\n[00:02.80]world", &fetched(LRC), false),
            Decision::Same
        );
    }

    #[test]
    fn equal_rank_keeps_unless_richer_or_forced() {
        let longer = "[00:01.00]hello\n[00:02.50]world\n[00:03.00]again";
        assert_eq!(decide(LRC, &fetched(longer), false), Decision::Write);
        assert_eq!(
            decide(longer, &fetched(LRC), false),
            Decision::KeepGoodEnough
        );
        let other = "[00:01.00]hallo\n[00:02.50]welt";
        assert_eq!(
            decide(LRC, &fetched(other), false),
            Decision::KeepGoodEnough
        );
        assert_eq!(decide(LRC, &fetched(other), true), Decision::Write);
    }

    #[test]
    fn converts_lyricsfile_to_enhanced() {
        let yaml = "version: '1.0'\nlines:\n- text: Time slows\n  start_ms: 6890\n  end_ms: 11915\n  words:\n  - text: 'Time '\n    start_ms: 6890\n  - text: slows\n    start_ms: 7306\n- text: second\n  start_ms: 12000\n";
        let out = enhanced_from_lyricsfile(yaml).unwrap();
        assert_eq!(
            out,
            "[00:06.89]<00:06.89>Time <00:07.31>slows <00:11.92>\n[00:12.00]second"
        );
        assert_eq!(classify(&out), Quality::Enhanced);
        assert_eq!(stamp(61_005, '[', ']'), "[01:01.01]");
        assert!(enhanced_from_lyricsfile("lines: []").is_none());
    }

    #[test]
    fn artist_matching() {
        let file = "VALORANT Music & Grabbitz";
        assert!(artist_ok(file, Some("Grabbitz")));
        assert!(artist_ok(file, Some("VALORANT & Grabbitz")));
        assert!(artist_ok(file, Some("VALORANT\u{0}Grabbitz")));
        assert!(artist_ok("Simon and Garfunkel", Some("Simon & Garfunkel")));
        assert!(!artist_ok(file, Some("The Weeknd")));
        assert!(!artist_ok(file, None));
    }

    #[test]
    fn picks_synced_then_plain() {
        let t = Track {
            track_name: None,
            artist_name: None,
            duration: None,
            instrumental: false,
            plain_lyrics: Some(PLAIN.into()),
            synced_lyrics: Some(LRC.into()),
            has_word_sync: false,
            lyricsfile: None,
        };
        assert_eq!(pick_lyrics(&t).unwrap().quality, Quality::Synced);
        let t = Track {
            synced_lyrics: Some("garbage".into()),
            ..t
        };
        assert_eq!(pick_lyrics(&t).unwrap().quality, Quality::Plain);
        let t = Track {
            plain_lyrics: None,
            synced_lyrics: None,
            ..t
        };
        assert!(pick_lyrics(&t).is_none());
    }
}
