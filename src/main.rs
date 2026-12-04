//! xreal-youtube: a headless YouTube service for the XREAL glasses.
//!
//! The YouTube side (sign-in via youtube.com/activate, feeds, stream URLs with the
//! JavaScript challenges solved in QuickJS) is Stream Tube's api module
//! (github.com/Avaneesh-Inamdar/Stream-Tube-Desktop, MIT, see src/api/UPSTREAM). This file
//! is the part for the glasses: a small HTTP server answering in the same XML shape the
//! glasses' Plex client already reads, thumbnails resized for the cards, and a proxy for
//! the media so the glasses never talk to googlevideo directly.
mod api;
mod downloads;
mod feed;
mod i18n;
mod links;
mod perf;
mod player;
mod store;

use api::types::{Item, VideoItem};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tiny_http::{Header, Request, Response, Server, StatusCode};

// ------------------------------------------------------------------ password

fn http() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(ureq::Agent::new_with_defaults)
}

/* PASSWORD (env): every request must start with /p/<password>; the glasses keep it in the
 * service URL (URL=http://host:27200/p/<password>) and the player's HLS URLs carry it. */
fn password() -> &'static str {
    static P: OnceLock<String> = OnceLock::new();
    P.get_or_init(|| std::env::var("PASSWORD").unwrap_or_default())
}

thread_local! {
    /// 1080 normally; 720 when the glasses say their video memory is short (DP input on)
    static MAX_H: std::cell::Cell<u32> = const { std::cell::Cell::new(1080) };
    static PREFIX: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

fn prefix() -> String {
    PREFIX.with(|p| p.borrow().clone())
}

// ------------------------------------------------------------------ helpers

fn esc(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\n' | '\r' | '\t' => o.push(' '),
            _ => o.push(c),
        }
    }
    o
}

fn enc(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn header(name: &str, value: &str) -> Header {
    Header::from_bytes(name.as_bytes(), value.as_bytes()).unwrap()
}

fn xml(body: String) -> Response<std::io::Cursor<Vec<u8>>> {
    Response::from_data(format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n{body}").into_bytes())
        .with_header(header("Content-Type", "application/xml; charset=utf-8"))
}

fn error(code: u16, msg: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    xml(format!("<Error message=\"{}\"/>", esc(msg))).with_status_code(StatusCode(code))
}

fn query(url: &str) -> HashMap<String, String> {
    url.split_once('?')
        .map(|(_, q)| url::form_urlencoded::parse(q.as_bytes()).into_owned().collect())
        .unwrap_or_default()
}

/// only YouTube's own hosts, over HTTPS: the service fetches what the client names
fn allowed(u: &str, hosts: &[&str]) -> bool {
    let Ok(url) = url::Url::parse(u) else { return false };
    if url.scheme() != "https" { return false; }
    let Some(host) = url.host_str() else { return false };
    hosts.iter().any(|h| host == h.trim_start_matches('.') || (h.starts_with('.') && host.ends_with(h)))
}
const THUMB_HOSTS: &[&str] = &["i.ytimg.com", ".ytimg.com", ".ggpht.com", ".googleusercontent.com"];
const MEDIA_HOSTS: &[&str] = &[".googlevideo.com"];

fn thumb_url(u: &str) -> String {
    if u.is_empty() { String::new() } else { format!("/thumb?u={}", enc(u)) }
}

// ------------------------------------------------------------------- playback positions (last 50 videos)

mod positions {
    use parking_lot::Mutex;
    use serde::{Deserialize, Serialize};
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    const MAX_ENTRIES: usize = 20;

    #[derive(Clone, Serialize, Deserialize)]
    struct Entry {
        position_ms: u64,
        duration_ms: u64,
        updated_at: u64,
    }

    static MAP: Mutex<Option<HashMap<String, Entry>>> = Mutex::new(None);

    fn file_path() -> PathBuf {
        crate::store::data_dir().join("positions.json")
    }

    fn now_secs() -> u64 {
        SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
    }

    pub fn init() {
        let map = std::fs::read_to_string(file_path())
            .ok()
            .and_then(|s| serde_json::from_str::<HashMap<String, Entry>>(&s).ok())
            .unwrap_or_default();
        *MAP.lock() = Some(map);
    }

    pub fn get(video_id: &str) -> Option<u64> {
        let g = MAP.lock();
        g.as_ref()?.get(video_id).map(|e| e.position_ms).filter(|&ms| ms >= 5_000)
    }

    pub fn set(video_id: &str, position_ms: u64, duration_ms: u64) {
        if video_id.is_empty() || video_id.len() > 32 { return; }
        let mut g = MAP.lock();
        let map = g.get_or_insert_with(HashMap::new);
        let finished = duration_ms > 0 && position_ms >= duration_ms.saturating_sub(15_000);
        if finished || position_ms < 5_000 {
            if map.remove(video_id).is_none() { return; }
        } else {
            map.insert(video_id.to_string(), Entry { position_ms, duration_ms, updated_at: now_secs() });
            while map.len() > MAX_ENTRIES {
                if let Some(oldest) = map.iter().min_by_key(|(_, e)| e.updated_at).map(|(k, _)| k.clone()) {
                    map.remove(&oldest);
                } else {
                    break;
                }
            }
        }
        if let Ok(json) = serde_json::to_string(map) {
            let p = file_path();
            let tmp = p.with_extension("json.tmp");
            if std::fs::write(&tmp, json).is_ok() {
                let _ = std::fs::rename(&tmp, &p);
            }
        }
    }
}

mod yt_report {
    use crate::api::web::{self, PlaybackReport};
    use parking_lot::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};

    static ACTIVE: Mutex<Option<(String, PlaybackReport)>> = Mutex::new(None);
    static SERIAL: AtomicU64 = AtomicU64::new(1);

    pub fn update(video_id: &str, state: &str, time_ms: u64, dur_ms: u64) {
        if !web::connected() || video_id.is_empty() { return; }
        let pos = time_ms as f64 / 1000.0;
        let len = dur_ms as f64 / 1000.0;
        let mut active = ACTIVE.lock();
        if state == "stopped" {
            if active.as_ref().map(|(id, _)| id == video_id).unwrap_or(false) {
                if let Some((_, rep)) = active.take() {
                    rep.finish(pos);
                }
            }
            return;
        }
        let same = active.as_ref().map(|(id, _)| id == video_id).unwrap_or(false);
        if !same {
            if let Some((_, old)) = active.take() {
                old.abandon();
            }
            let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
            if let Some(mut rep) = PlaybackReport::new(video_id.to_string(), serial) {
                rep.start(pos.max(1.0), len);
                *active = Some((video_id.to_string(), rep));
            }
        }
        if let Some((_, rep)) = active.as_ref() {
            let playing = state == "playing";
            rep.progress(pos, playing, !playing);
        }
    }
}

// ------------------------------------------------------------------- items

fn video_xml(v: &VideoItem, progress: Option<f64>) -> String {
    let dur_ms = v.duration_secs.unwrap_or(0) * 1000;
    let mut sub = Vec::new();
    if let Some(p) = &v.published_text { sub.push(p.clone()); }
    if let Some(p) = &v.views_text { sub.push(p.clone()); }
    let offset = positions::get(&v.id)
        .or_else(|| progress.map(|s| (s * 1000.0) as u64).filter(|&ms| ms >= 5_000))
        .unwrap_or(0);
    format!(
        "<Video type=\"video\" ratingKey=\"{}\" title=\"{}\" grandparentTitle=\"{}\" channelId=\"{}\" duration=\"{}\" viewOffset=\"{}\" thumb=\"{}\" summary=\"{}\" live=\"{}\"/>\n",
        esc(&v.id), esc(&v.title), esc(&v.channel_name), esc(v.channel_id.as_deref().unwrap_or("")), dur_ms, offset,
        esc(&thumb_url(&v.thumbnail)), esc(&sub.join(" · ")), v.is_live as u8
    )
}

fn item_xml(it: &Item) -> String {
    match it {
        Item::Video(v) => video_xml(v, None),
        Item::Channel(c) => format!(
            "<Directory type=\"channel\" key=\"/channel?id={}\" title=\"{}\" thumb=\"{}\" summary=\"{}\"/>\n",
            enc(&c.id), esc(&c.name), esc(&thumb_url(c.avatar.as_deref().unwrap_or(""))),
            esc(c.subscribers_text.as_deref().unwrap_or(""))
        ),
        Item::Playlist(p) => format!(
            "<Directory type=\"playlist\" key=\"/playlist?id={}\" title=\"{}\" thumb=\"{}\" summary=\"{}\"/>\n",
            enc(&p.id), esc(&p.title), esc(&thumb_url(p.thumbnail.as_deref().unwrap_or(""))),
            esc(p.video_count_text.as_deref().unwrap_or(""))
        ),
    }
}

static NEXT_MAP: once_map::Map = once_map::Map::new();
mod once_map {
    use parking_lot::Mutex;
    use std::collections::HashMap;
    pub struct Map(Mutex<Option<HashMap<String, String>>>);
    impl Map {
        pub const fn new() -> Self { Map(Mutex::new(None)) }
        pub fn lock(&self) -> MapGuard<'_> { MapGuard(self.0.lock()) }
    }
    pub struct MapGuard<'a>(parking_lot::MutexGuard<'a, Option<HashMap<String, String>>>);
    impl MapGuard<'_> {
        pub fn get(&mut self, k: &str) -> Option<&String> { self.0.get_or_insert_with(HashMap::new).get(k) }
        pub fn insert(&mut self, k: String, v: String) {
            let m = self.0.get_or_insert_with(HashMap::new);
            if m.len() > 2000 { m.clear(); }
            m.insert(k, v);
        }
    }
}

fn container(items: &str, count: usize, next: Option<String>, path: &str) -> String {
    let next = next.map(|t| {
        use sha2::Digest;
        let d = sha2::Sha256::digest(t.as_bytes());
        let key = format!("{:016x}", u64::from_be_bytes(d[..8].try_into().unwrap()));
        NEXT_MAP.lock().insert(key.clone(), t);
        key
    });
    let more = next.map(|k| format!(" next=\"{}?next={}\"", esc(path.split('?').next().unwrap_or(path)), k)).unwrap_or_default();
    format!("<MediaContainer size=\"{count}\"{more}>\n{items}</MediaContainer>\n")
}

fn page_xml(page: api::types::Page, path: &str) -> String {
    let items: String = page.items.iter().filter(|i| !matches!(i, Item::Video(v) if v.is_short)).map(item_xml).collect();
    container(&items, page.items.len(), page.continuation, path)
}

// ---------------------------------------------------------------- sign-in

static LOGIN: Mutex<Option<(api::auth::DeviceCode, Instant)>> = Mutex::new(None);

fn signin_start() -> Result<String, String> {
    let dc = api::auth::start_login().map_err(|e| e.to_string())?;
    let s = format!("<Signin code=\"{}\" url=\"youtube.com/activate\" expires=\"{}\"/>\n", esc(&dc.user_code), dc.expires_in);
    *LOGIN.lock() = Some((dc, Instant::now()));
    Ok(s)
}

fn signin_poll() -> String {
    if api::auth::signed_in() {
        let name = api::auth::account().map(|a| a.name).unwrap_or_default();
        return format!("<Signin state=\"done\" account=\"{}\"/>\n", esc(&name));
    }
    let pending = LOGIN.lock().clone();
    let Some((dc, at)) = pending else { return "<Signin state=\"none\"/>\n".into() };
    if at.elapsed() > Duration::from_secs(dc.expires_in) {
        *LOGIN.lock() = None;
        return "<Signin state=\"expired\"/>\n".into();
    }
    match api::auth::poll_login(&dc) {
        Ok(api::auth::PollResult::Approved(grant)) => {
            let acc = grant.activate();
            *LOGIN.lock() = None;
            eprintln!("signed in as {}", acc.name);
            format!("<Signin state=\"done\" account=\"{}\"/>\n", esc(&acc.name))
        }
        Ok(_) => "<Signin state=\"pending\"/>\n".into(),
        Err(e) => format!("<Signin state=\"pending\" error=\"{}\"/>\n", esc(&e.to_string())),
    }
}

// ------------------------------------------------------------------ thumbs

fn thumb(u: &str, w: u32, h: u32) -> Result<Vec<u8>, String> {
    use sha2::Digest;
    let dir = store::data_dir().join("thumbs");
    let _ = std::fs::create_dir_all(&dir);
    let d = sha2::Sha256::digest(format!("{u}@{w}x{h}").as_bytes());
    let file = dir.join(format!("{:016x}.jpg", u64::from_be_bytes(d[..8].try_into().unwrap())));
    if let Ok(b) = std::fs::read(&file) { return Ok(b); }
    let url = if u.starts_with("//") { format!("https:{u}") } else { u.to_string() };
    if !allowed(&url, THUMB_HOSTS) { return Err("not a YouTube image".into()); }
    let mut resp = http().get(&url).call().map_err(|e| e.to_string())?;
    let mut raw = Vec::new();
    resp.body_mut().as_reader().take(8 << 20).read_to_end(&mut raw).map_err(|e| e.to_string())?;
    let img = image::load_from_memory(&raw).map_err(|e| e.to_string())?;
    let img = img.resize_to_fill(w, h, image::imageops::FilterType::Triangle);
    let mut out = Vec::new();
    img.to_rgb8().write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Jpeg).map_err(|e| e.to_string())?;
    let _ = std::fs::write(&file, &out);
    Ok(out)
}

// ------------------------------------------------------------------ media

#[derive(Clone)]
struct Media {
    url: String,
    len: Option<u64>,
    mime: String,
}

static MEDIA: Mutex<Option<HashMap<String, (Media, Instant)>>> = Mutex::new(None);

fn media_token(m: Media) -> String {
    use sha2::Digest;
    let d = sha2::Sha256::digest(m.url.as_bytes());
    let key = format!("{:016x}", u64::from_be_bytes(d[..8].try_into().unwrap()));
    let mut g = MEDIA.lock();
    let map = g.get_or_insert_with(HashMap::new);
    map.retain(|_, (_, at)| at.elapsed() < Duration::from_secs(6 * 3600));
    map.insert(key.clone(), (m, Instant::now()));
    key
}

/// whether YouTube's HLS has a working H.264 <= 1080p variant and a working audio rendition
fn hls_usable(master: &str) -> bool {
    let Ok(mut r) = http().get(master).call() else { return false };
    let Ok(text) = r.body_mut().read_to_string() else { return false };
    let alive = |u: &str| http().get(u).call().map(|r| r.status() == 200).unwrap_or(false);
    let lines: Vec<&str> = text.lines().collect();
    let mut avc: Vec<(u32, usize)> = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        if !l.starts_with("#EXT-X-STREAM-INF") || !l.contains("avc1") { continue; }
        let h: u32 = l.split("RESOLUTION=").nth(1).and_then(|r| r.split(',').next()).and_then(|r| r.split('x').nth(1)).and_then(|v| v.parse().ok()).unwrap_or(0);
        if h <= MAX_H.with(|m| m.get()) { avc.push((h, i)); }
    }
    avc.sort_by(|a, b| b.0.cmp(&a.0));
    let video = avc.iter().any(|&(_, i)| lines.get(i + 1).is_some_and(|u| alive(u)));
    let audio = lines.iter().filter(|l| l.starts_with("#EXT-X-MEDIA") && l.contains("TYPE=AUDIO"))
        .filter_map(|l| l.split("URI=\"").nth(1).and_then(|s| s.split('"').next()))
        .any(alive);
    eprintln!("hls check: h264 {} audio {}", video, audio);
    video && audio
}

/// yt-dlp's pick for the glasses: H.264 <= 1080p + m4a, else the best <= 1080p video + audio
fn ytdlp(id: &str) -> Result<(String, Option<String>, bool), String> {
    let mh = MAX_H.with(|m| m.get());
    let fmt = format!("bv*[height<={mh}][vcodec^=avc1]+ba[ext=m4a]/bv*[height<={mh}][vcodec^=avc1]+ba/bv*[height<={mh}]+ba[ext=m4a]/bv*[height<={mh}]+ba/b[height<={mh}]");
    let out = std::process::Command::new("yt-dlp")
        .args(["--no-warnings", "--no-playlist", "-f", &fmt, "--print", "%(vcodec)s", "-g"])
        .arg(format!("https://www.youtube.com/watch?v={id}"))
        .output().map_err(|e| format!("yt-dlp: {e}"))?;
    if !out.status.success() {
        return Err(format!("yt-dlp: {}", String::from_utf8_lossy(&out.stderr).lines().last().unwrap_or("")));
    }
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let lines: Vec<&str> = text.lines().filter(|l| !l.is_empty()).collect();
    // --print comes before the URLs: vcodec, then video URL, then audio URL
    let vcodec = lines.first().copied().unwrap_or("");
    let urls: Vec<&str> = lines.iter().copied().filter(|l| l.starts_with("http")).collect();
    let video = urls.first().ok_or("yt-dlp: no URL")?.to_string();
    let audio = urls.get(1).map(|s| s.to_string());
    eprintln!("yt-dlp {id}: {vcodec}{}", if audio.is_some() { " + audio" } else { "" });
    Ok((video, audio, vcodec.starts_with("avc1")))
}

// SponsorBlock runs beside stream resolution and never blocks playback on a slow server.
static SPONSORS: Mutex<Option<HashMap<String, (String, Instant)>>> = Mutex::new(None);

const SB_OPTIONS: &[(&str, &str)] = &[
    ("sponsor", "Реклама"), ("selfpromo", "Самореклама"), ("interaction", "Просьбы подписаться"),
    ("intro", "Заставки"), ("outro", "Концовки"), ("filler", "Заполнители"),
    ("hook", "Вступительные зацепки"), ("preview", "Пересказы и анонсы"), ("music_offtopic", "Посторонняя музыка"),
];

fn sponsor_settings() -> String {
    let settings = store::settings_snapshot();
    let mut xml = format!("<MediaContainer size=\"{}\">", SB_OPTIONS.len() + 1);
    xml += &format!("<Directory title=\"SponsorBlock: {}\" key=\"/settings/toggle?category=enabled\"/>", if settings.sponsorblock { "ВКЛ" } else { "ВЫКЛ" });
    for (category, title) in SB_OPTIONS {
        let enabled = settings.glasses_sb_actions.get(*category).copied().unwrap_or(false);
        xml += &format!("<Directory title=\"{} {}\" summary=\"Автоматический пропуск\" key=\"/settings/toggle?category={}\"/>", if enabled { "[ВКЛ]" } else { "[ВЫКЛ]" }, title, category);
    }
    xml + "</MediaContainer>"
}

fn sponsor_xml(id: &str) -> String {
    let settings = store::settings_snapshot();
    if !settings.sponsorblock { return String::new(); }
    let key = format!("{id}|{}|{:?}|{}", settings.sponsorblock_server, settings.glasses_sb_actions, settings.sb_min_duration);
    {
        let mut g = SPONSORS.lock();
        let cache = g.get_or_insert_with(HashMap::new);
        cache.retain(|_, (_, at)| at.elapsed() < Duration::from_secs(3600));
        if let Some((xml, _)) = cache.get(&key) { return xml.clone(); }
    }
    // Glasses preset: keep previews/recaps and all actual content.
    let categories = settings.glasses_sb_actions.iter().filter(|(_, enabled)| **enabled).map(|(c, _)| c.clone()).collect::<Vec<_>>();
    let segments = match api::services::sponsor_segments(id, &settings.sponsorblock_server, &categories) {
        Ok(s) => s,
        Err(e) => { eprintln!("SponsorBlock {id}: {e:#}"); return String::new(); }
    };
    let mut xml = String::new();
    for seg in segments {
        if seg.action != "skip" || !seg.start.is_finite() || !seg.end.is_finite() || seg.start < 0.0 ||
            seg.end <= seg.start || seg.end - seg.start < settings.sb_min_duration { continue; }
        xml += &format!("<Skip start=\"{}\" end=\"{}\" category=\"{}\"/>\n",
                        (seg.start * 1000.0) as u64, (seg.end * 1000.0) as u64, esc(&seg.category));
    }
    let mut g = SPONSORS.lock();
    let cache = g.get_or_insert_with(HashMap::new);
    if cache.len() >= 128 { cache.clear(); }
    cache.insert(key, (xml.clone(), Instant::now()));
    xml
}

fn play_with_sponsors(id: &str, max_h: u32) -> Result<String, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    let owned = id.to_string();
    std::thread::spawn(move || { let _ = tx.send(sponsor_xml(&owned)); });
    let mut xml = play(id, max_h)?;
    if let Ok(segments) = rx.recv_timeout(Duration::from_millis(200)) { xml += &segments; }
    Ok(format!("<MediaContainer>{xml}</MediaContainer>"))
}

/// what the glasses play: H.264 up to 1080p (their hardware decoder) + AAC
fn play(id: &str, max_h: u32) -> Result<String, String> {
    MAX_H.with(|m| m.set(max_h));
    let info = api::streams::get_streams(id).map_err(|e| e.to_string())?;
    let video = info.video.iter()
        .filter(|f| api::streams::is_avc(&f.codecs) && f.height <= 1080 && !api::streams::is_hdr_codecs(&f.codecs))
        .max_by_key(|f| ((f.fps <= 30) as u8, f.height, f.fps.min(30), f.bitrate));
    let audio = info.audio.iter()
        .filter(|f| f.codecs.contains("mp4a"))
        .max_by_key(|f| (f.audio_original as u8, f.audio_default as u8, f.bitrate));
    let muxed = info.muxed.iter().filter(|f| api::streams::is_avc(&f.codecs)).max_by_key(|f| f.height);
    let tok = |f: &api::types::StreamFormat| media_token(Media { url: f.url.clone(), len: f.content_length, mime: f.mime.clone() });
    let (v, a, h) = match (video, audio, muxed) {
        (Some(v), Some(a), _) => (tok(v), tok(a), v.height),
        (_, _, Some(m)) => (tok(m), String::new(), m.height),
        _ => match info.hls_url.as_deref() {
            Some(hls) if !hls_usable(hls) => {
                let (v, a, avc) = ytdlp(id)?;
                if avc {
                    let tv = media_token(Media { url: v, len: None, mime: "video/mp4".into() });
                    let ta = a.map(|u| media_token(Media { url: u, len: None, mime: "audio/mp4".into() }));
                    return Ok(format!("<Play title=\"{}\" channel=\"{}\" video=\"/media/{tv}\" audio=\"{}\" duration=\"{}\"/>\n",
                                      esc(&info.title), esc(&info.author),
                                      ta.map(|t| format!("/media/{t}")).unwrap_or_default(), info.length_secs * 1000));
                }
                // no H.264 at all: convert on the iGPU from yt-dlp's video + audio
                let key = media_token(Media { url: v.clone(), len: None, mime: "tx".into() });
                tx_start(&key, &v, a.as_deref())?;
                return Ok(format!("<Play title=\"{}\" channel=\"{}\" video=\"/hls/{key}.m3u8\" audio=\"\" duration=\"{}\"/>\n",
                                  esc(&info.title), esc(&info.author), info.length_secs * 1000));
            }
            Some(hls) => {
                let key = media_token(Media { url: hls.to_string(), len: None, mime: "hls".into() });
                KEY_MAX.lock().get_or_insert_with(HashMap::new).insert(key.clone(), MAX_H.with(|m| m.get()));
                eprintln!("play {id}: HLS via {}", info.source);
                return Ok(format!("<Play title=\"{}\" channel=\"{}\" video=\"/hls/{key}.m3u8\" audio=\"\" duration=\"{}\"/>\n",
                                  esc(&info.title), esc(&info.author), info.length_secs * 1000));
            }
            None => return Err("no playable H.264 stream".into()),
        },
    };
    eprintln!("play {id}: {}p via {}", h, info.source);
    Ok(format!(
        "<Play title=\"{}\" channel=\"{}\" video=\"/media/{}\" audio=\"{}\" height=\"{}\" duration=\"{}\"/>\n",
        esc(&info.title), esc(&info.author), v, if a.is_empty() { String::new() } else { format!("/media/{a}") }, h, info.length_secs * 1000
    ))
}

// Bounded RAM cache on the YouTube service; never writes video bytes to flash.
const VIDEO_RAM_LIMIT: usize = 100 * 1024 * 1024;
static VIDEO_RAM: Mutex<Option<HashMap<String, (Arc<Vec<u8>>, Instant)>>> = Mutex::new(None);

fn ram_get(key: &str) -> Option<Arc<Vec<u8>>> {
    let mut guard = VIDEO_RAM.lock();
    let cache = guard.get_or_insert_with(HashMap::new);
    cache.retain(|_, (_, at)| at.elapsed() < Duration::from_secs(1800));
    let (data, at) = cache.get_mut(key)?;
    *at = Instant::now();
    Some(data.clone())
}

fn ram_put(key: String, data: Vec<u8>) {
    if data.is_empty() || data.len() > 8 * 1024 * 1024 { return; }
    let mut guard = VIDEO_RAM.lock();
    let cache = guard.get_or_insert_with(HashMap::new);
    cache.remove(&key);
    while cache.values().map(|(data, _)| data.len()).sum::<usize>() + data.len() > VIDEO_RAM_LIMIT {
        let oldest = cache.iter().min_by_key(|(_, (_, at))| *at).map(|(k, _)| k.clone());
        if let Some(oldest) = oldest { cache.remove(&oldest); } else { break; }
    }
    cache.insert(key, (Arc::new(data), Instant::now()));
}

struct RamReader<R> { inner: R, key: Option<String>, bytes: Vec<u8> }
impl<R: Read> Read for RamReader<R> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(out)?;
        if n == 0 {
            if let Some(key) = self.key.take() { ram_put(key, std::mem::take(&mut self.bytes)); }
        } else if self.key.is_some() {
            if self.bytes.len() + n <= 8 * 1024 * 1024 { self.bytes.extend_from_slice(&out[..n]); }
            else { self.key = None; self.bytes = Vec::new(); }
        }
        Ok(n)
    }
}

/// googlevideo answers fast only for bounded ranges: fetch in 4 MiB steps
fn serve_media(req: Request, key: &str) {
    let media = MEDIA.lock().as_ref().and_then(|m| m.get(key).map(|(m, _)| m.clone()));
    let Some(m) = media else { let _ = req.respond(error(404, "unknown media")); return };
    let clen = url::Url::parse(&m.url).ok()
        .and_then(|u| u.query_pairs().find(|(k, _)| k == "clen").and_then(|(_, v)| v.parse::<u64>().ok()));
    let len = match m.len.or(clen) {
        Some(l) => l,
        None => {
            // HEAD-like probe for the length
            match http().get(&format!("{}&range=0-0", m.url)).call() {
                Ok(r) => r.headers().get("content-range").and_then(|v| v.to_str().ok())
                    .and_then(|v| v.rsplit('/').next()).and_then(|v| v.parse().ok()).unwrap_or(0),
                Err(_) => 0,
            }
        }
    };
    let range = req.headers().iter().find(|h| h.field.equiv("Range")).map(|h| h.value.as_str().to_string());
    let (start, end) = range.as_deref().and_then(|r| r.strip_prefix("bytes="))
        .and_then(|r| r.split_once('-'))
        .map(|(a, b)| (a.parse::<u64>().unwrap_or(0), b.parse::<u64>().ok().unwrap_or(len.saturating_sub(1))))
        .unwrap_or((0, len.saturating_sub(1)));
    if len == 0 || start >= len {
        let _ = req.respond(Response::empty(416));
        return;
    }
    let end = end.min(len - 1);
    let body_len = end - start + 1;
    let status = if range.is_some() { 206 } else { 200 };
    let mut headers = vec![
        header("Content-Type", &m.mime.split(';').next().unwrap_or("application/octet-stream")),
        header("Accept-Ranges", "bytes"),
    ];
    if status == 206 { headers.push(header("Content-Range", &format!("bytes {start}-{end}/{len}"))); }
    let (r, w) = std::io::pipe().expect("pipe");
    let url = m.url.clone();
    std::thread::spawn(move || {
        let mut w = w;
        let mut pos = start;
        const STEP: u64 = 4 << 20;
        while pos <= end {
            let to = (pos + STEP - 1).min(end);
            let cache_key = format!("{url}&range={pos}-{to}");
            let ok = if let Some(bytes) = ram_get(&cache_key) {
                w.write_all(&bytes).ok().map(|_| bytes.len() as u64)
            } else {
                http().get(&cache_key).call().ok().and_then(|mut resp| {
                    let source = resp.body_mut().with_config().limit(STEP + 1024).reader();
                    let mut reader = RamReader { inner: source, key: Some(cache_key.clone()), bytes: Vec::new() };
                    std::io::copy(&mut reader, &mut w).ok()
                })
            };
            match ok {
                Some(n) if n > 0 => pos += n,
                _ => break,
            }
        }
    });
    let resp = Response::new(StatusCode(status), headers, r, Some(body_len as usize), None);
    let _ = req.respond(resp);
}

/// YouTube's HLS master for the glasses: the best H.264 variant up to 1080p and its AAC
/// audio rendition only; every playlist and segment goes through this server, so the
/// glasses never need the address YouTube bound the URLs to.
static KEY_MAX: Mutex<Option<HashMap<String, u32>>> = Mutex::new(None);

fn hls_master(key: &str) -> Result<String, String> {
    if let Some(m) = KEY_MAX.lock().as_ref().and_then(|m| m.get(key).copied()) { MAX_H.with(|x| x.set(m)); }
    if TX.lock().as_ref().is_some_and(|t| t.key == key) || tx_dir(key).join("index.m3u8").exists() {
        return tx_playlist(key);
    }
    let media = MEDIA.lock().as_ref().and_then(|m| m.get(key).map(|(m, _)| m.clone())).ok_or("unknown media")?;
    let text = http().get(&media.url).call().map_err(|e| e.to_string())?.body_mut().read_to_string().map_err(|e| e.to_string())?;
    let lines: Vec<&str> = text.lines().collect();
    let attr = |l: &str, name: &str| -> Option<String> {
        let i = l.find(&format!("{name}="))? + name.len() + 1;
        let rest = &l[i..];
        Some(if let Some(r) = rest.strip_prefix('"') { r.split('"').next()?.to_string() } else { rest.split(',').next()?.to_string() })
    };
    // the variants, best first; YouTube sometimes lists one whose playlist answers 404
    let mut cands: Vec<(u32, u8, u8, u32, u64, usize)> = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        if !l.starts_with("#EXT-X-STREAM-INF") { continue; }
        let codecs = attr(l, "CODECS").unwrap_or_default();
        if !codecs.contains("mp4a.40.2") || !(codecs.contains("avc1") || codecs.contains("vp09")) { continue; }
        let avc = codecs.contains("avc1") as u8;
        let h: u32 = attr(l, "RESOLUTION").and_then(|r| r.split('x').nth(1).and_then(|v| v.parse().ok())).unwrap_or(0);
        let fps: u32 = attr(l, "FRAME-RATE").and_then(|v| v.parse::<f32>().ok()).map(|v| v as u32).unwrap_or(30);
        let bw: u64 = attr(l, "BANDWIDTH").and_then(|v| v.parse().ok()).unwrap_or(0);
        if h > MAX_H.with(|m| m.get()) { continue; }
        /* Highest resolution first (<= MAX_H), then H.264, then <= 30 fps (so 60fps-only videos
         * stay 1080p and get hardware-transcoded to 1080p30 on the NAS instead of dropping to 480p). */
        cands.push((h, avc, (fps <= 30) as u8, fps.min(30), bw, i));
    }
    cands.sort_by(|a, b| (b.0, b.1, b.2, b.3, b.4).cmp(&(a.0, a.1, a.2, a.3, a.4)));
    let alive = |u: &str| http().get(u).call().map(|r| r.status() == 200).unwrap_or(false);
    let vi = cands.iter().map(|c| c.5)
        .find(|&i| lines.get(i + 1).is_some_and(|u| { let ok = alive(u); if !ok { eprintln!("hls: variant gone: {}", lines[i]); } ok }))
        .ok_or("no playable variant")?;
    let group = attr(lines[vi], "AUDIO");
    /* Audio: the original-language track, never one of YouTube's auto-dubs. The dubs are
     * listed in no fixed order (the interface language's dub often first) and none of them
     * is marked DEFAULT, so taking the first rendition that answers gave a dub. The
     * original is named "… - original", carries the `.4` audio-content id and
     * `acont=original` in its URI; DEFAULT and then any answering rendition are the
     * fallbacks for videos that have a single, unlabelled track. */
    let is_orig = |l: &str| -> bool {
        api::streams::hls_media_name(l).is_some_and(|n| api::streams::is_original_audio_label(&n))
            || attr(l, "YT-EXT-AUDIO-CONTENT-ID").is_some_and(|id| id.ends_with(".4"))
            || l.contains("acont=original")
            || l.contains("acont%3Doriginal")
    };
    let rank = |l: &str| ((!is_orig(l)) as u8, (attr(l, "DEFAULT").as_deref() != Some("YES")) as u8);
    let mut renditions: Vec<&str> = lines.iter().copied()
        .filter(|l| l.starts_with("#EXT-X-MEDIA") && group.as_deref().is_some_and(|g| attr(l, "GROUP-ID").as_deref() == Some(g)))
        .collect();
    renditions.sort_by_key(|l| rank(l));
    let mut others: Vec<&str> = lines.iter().copied()
        .filter(|l| l.starts_with("#EXT-X-MEDIA") && l.contains("TYPE=AUDIO") && !renditions.contains(l))
        .collect();
    others.sort_by_key(|l| rank(l));
    let audio_line: Option<&str> = renditions.iter().chain(others.iter()).copied()
        .find(|l| attr(l, "URI").is_some_and(|u| { let ok = alive(&u); if !ok { eprintln!("hls: audio gone: {} {}", attr(l, "GROUP-ID").unwrap_or_default(), attr(l, "NAME").unwrap_or_default()); } ok }));
    if let Some(l) = audio_line {
        eprintln!("hls: audio {} {} ({})", attr(l, "NAME").unwrap_or_default(), attr(l, "LANGUAGE").unwrap_or_default(),
                  if is_orig(l) { "original" } else if renditions.len() + others.len() == 1 { "only track" } else { "dub" });
    }
    let vi_fps: u32 = attr(lines[vi], "FRAME-RATE").and_then(|v| v.parse::<f32>().ok()).map(|v| v as u32).unwrap_or(30);
    if !attr(lines[vi], "CODECS").unwrap_or_default().contains("avc1") || vi_fps > 30 {
        // VP9 or >30 fps (e.g. 1080p60 H.264): convert to 1080p30 H.264 on the NAS iGPU
        let audio = audio_line.and_then(|l| attr(l, "URI"));
        eprintln!("hls: converting {}", lines[vi]);
        tx_start(key, lines[vi + 1], audio.as_deref())?;
        return tx_playlist(key);
    }
    let mut out = String::from("#EXTM3U\n#EXT-X-INDEPENDENT-SEGMENTS\n");
    if let Some(l) = audio_line {
        if let Some(uri) = attr(l, "URI") {
            let mut line = l.replace(&uri, &format!("{}/hlsp?u={}", prefix(), enc(&uri)))
                .replace("DEFAULT=NO", "DEFAULT=YES");
            if let (Some(g), Some(mine)) = (group.as_deref(), attr(l, "GROUP-ID")) {
                if g != mine { line = line.replace(&format!("GROUP-ID=\"{mine}\""), &format!("GROUP-ID=\"{g}\"")); }
            }
            out += &line;
            out.push('\n');
        }
    }
    out += lines[vi];
    out.push('\n');
    let uri = lines.get(vi + 1).ok_or("variant without URI")?;
    out += &format!("{}/hlsp?u={}\n", prefix(), enc(uri));
    eprintln!("hls: {}", lines[vi]);
    Ok(out)
}

// ------------------------------------------------------------- transcoding

/* Some videos have no working H.264 variant (only VP9): the NAS iGPU converts the best
 * VP9 <= 1080p variant to H.264 (VAAPI) into an HLS event playlist the glasses play while
 * it grows. One conversion at a time; it stops when nobody reads it for a minute. */
struct Tx {
    key: String,
    child: std::process::Child,
    dir: std::path::PathBuf,
    last: Instant,
}

static TX: Mutex<Option<Tx>> = Mutex::new(None);

fn tx_dir(key: &str) -> std::path::PathBuf {
    std::env::temp_dir().join("xyt-tx").join(key)
}

fn tx_reaper() {
    std::thread::spawn(|| loop {
        std::thread::sleep(Duration::from_secs(10));
        let mut g = TX.lock();
        /* disk budget: a long video stops converting past 4 GB (about 1.5 h at 6 Mbit/s) */
        let big = g.as_ref().is_some_and(|t| std::fs::read_dir(&t.dir).map(|d| d.flatten().filter_map(|e| e.metadata().ok()).map(|m| m.len()).sum::<u64>() > (4u64 << 30)).unwrap_or(false));
        if big {
            if let Some(t) = g.as_mut() { let _ = t.child.kill(); eprintln!("tx {}: disk budget reached", t.key); }
        }
        let idle = g.as_ref().is_some_and(|t| t.last.elapsed() > Duration::from_secs(60));
        if idle {
            if let Some(mut t) = g.take() {
                let _ = t.child.kill();
                let _ = t.child.wait();
                let _ = std::fs::remove_dir_all(&t.dir);
                eprintln!("tx {}: stopped (idle)", t.key);
            }
        }
    });
}

fn tx_start(key: &str, video: &str, audio: Option<&str>) -> Result<(), String> {
    let mut g = TX.lock();
    if g.as_ref().is_some_and(|t| t.key == key) { return Ok(()); }
    if let Some(mut old) = g.take() {
        let _ = old.child.kill();
        let _ = old.child.wait();
        let _ = std::fs::remove_dir_all(&old.dir);
    }
    let dir = tx_dir(key);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let dri = std::env::var("DRI").unwrap_or_else(|_| "/dev/dri/renderD128".into());
    let mut cmd = std::process::Command::new("ffmpeg");
    cmd.args(["-hide_banner", "-loglevel", "warning", "-nostdin",
              "-hwaccel", "vaapi", "-hwaccel_device", &dri, "-hwaccel_output_format", "vaapi", "-i", video]);
    if let Some(a) = audio { cmd.args(["-i", a]); }
    cmd.args(["-map", "0:v:0"]);
    cmd.args(["-map", if audio.is_some() { "1:a:0" } else { "0:a:0?" }]);
    cmd.args(["-vf", "scale_vaapi=w=-2:h='min(1080,ih)':format=nv12",
              "-r", "30",
              "-c:v", "h264_vaapi", "-low_power", "1", "-rc_mode", "VBR", "-b:v", "8M", "-maxrate", "12M",
              "-g", "60", "-bf", "0", "-profile:v", "high",
              "-c:a", "aac", "-b:a", "160k", "-ac", "2",
              "-f", "hls", "-hls_time", "4", "-hls_list_size", "0", "-hls_playlist_type", "event",
              "-hls_segment_filename"]);
    cmd.arg(dir.join("%05d.ts")).arg(dir.join("index.m3u8"));
    cmd.stdout(std::process::Stdio::null());
    let child = cmd.spawn().map_err(|e| format!("ffmpeg: {e}"))?;
    eprintln!("tx {key}: started (VP9 -> H.264 on the iGPU)");
    *g = Some(Tx { key: key.into(), child, dir, last: Instant::now() });
    Ok(())
}

/// the growing playlist with its segment names routed through /tx; waits for the first
/// segments on the first call
fn tx_playlist(key: &str) -> Result<String, String> {
    let file = tx_dir(key).join("index.m3u8");
    for _ in 0..60 {
        {
            let mut g = TX.lock();
            if let Some(t) = g.as_mut().filter(|t| t.key == key) {
                t.last = Instant::now();
                if let Ok(Some(st)) = t.child.try_wait() {
                    if !file.exists() { return Err(format!("ffmpeg ended: {st}")); }
                }
            } else if !file.exists() {
                return Err("no conversion".into());
            }
        }
        if let Ok(text) = std::fs::read_to_string(&file) {
            if text.matches(".ts").count() >= 2 || text.contains("#EXT-X-ENDLIST") {
                let p = prefix();
                return Ok(text.lines().map(|l| if !l.is_empty() && !l.starts_with('#') { format!("{p}/tx/{key}/{l}\n") } else { format!("{l}\n") }).collect());
            }
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Err("conversion too slow".into())
}

fn serve_tx_segment(req: Request, key: &str, name: &str) {
    if name.contains('/') || name.contains("..") { let _ = req.respond(error(400, "name")); return; }
    if let Some(t) = TX.lock().as_mut().filter(|t| t.key == key) { t.last = Instant::now(); }
    match std::fs::read(tx_dir(key).join(name)) {
        Ok(b) => { let _ = req.respond(Response::from_data(b).with_header(header("Content-Type", "video/mp2t"))); }
        Err(_) => { let _ = req.respond(error(404, "segment")); }
    }
}

fn absolute(base: &str, u: &str) -> String {
    url::Url::parse(base).and_then(|b| b.join(u)).map(|x| x.to_string()).unwrap_or_else(|_| u.to_string())
}

/// a media playlist with its segments routed through /seg
fn hls_playlist(u: &str) -> Result<String, String> {
    if !allowed(u, MEDIA_HOSTS) { return Err("not a YouTube playlist".into()); }
    let text = http().get(u).call().map_err(|e| e.to_string())?.body_mut().with_config().limit(16 << 20).read_to_string().map_err(|e| e.to_string())?;
    let mut out = String::with_capacity(text.len() * 2);
    for l in text.lines() {
        if l.is_empty() { continue; }
        if l.starts_with('#') {
            if let Some(i) = l.find("URI=\"") {
                let rest = &l[i + 5..];
                let uri = rest.split('"').next().unwrap_or("");
                out += &l.replace(uri, &format!("{}/seg?u={}", prefix(), enc(&absolute(u, uri))));
            } else {
                out += l;
            }
        } else {
            out += &format!("{}/seg?u={}", prefix(), enc(&absolute(u, l)));
        }
        out.push('\n');
    }
    Ok(out)
}

fn serve_segment(req: Request, u: &str) {
    if !allowed(u, MEDIA_HOSTS) {
        let _ = req.respond(error(400, "not a YouTube segment"));
        return;
    }
    if let Some(bytes) = ram_get(u) {
        let len = bytes.len();
        let _ = req.respond(Response::new(StatusCode(200), vec![header("Content-Type", "application/octet-stream")], std::io::Cursor::new((*bytes).clone()), Some(len), None));
        return;
    }
    match http().get(u).call() {
        Ok(mut resp) => {
            let len = resp.headers().get("content-length").and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<usize>().ok());
            let ctype = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("video/mp2t").to_string();
            /* streamed through, not buffered: a segment starts reaching the glasses at once */
            let (_, body) = resp.into_parts();
            let source = body.into_with_config().limit(64 << 20).reader();
            let reader = RamReader { inner: source, key: Some(u.to_string()), bytes: Vec::new() };
            let _ = req.respond(Response::new(StatusCode(200), vec![header("Content-Type", &ctype)], reader, len, None));
        }
        Err(e) => { eprintln!("seg: {e}"); let _ = req.respond(error(502, &e.to_string())); }
    }
}

// ------------------------------------------------------------------ server

fn handle(req: Request) {
    let mut url = req.url().to_string();
    let pw = password();
    if !pw.is_empty() {
        let p = format!("/p/{pw}");
        let ok = url.strip_prefix(&p).filter(|rest| rest.is_empty() || rest.starts_with('/') || rest.starts_with('?'));
        match ok {
            Some(rest) => {
                url = if rest.is_empty() { "/".into() } else { rest.to_string() };
                PREFIX.with(|x| *x.borrow_mut() = p);
            }
            None => {
                let _ = req.respond(error(403, "password"));
                return;
            }
        }
    }
    let path = url.split('?').next().unwrap_or("").to_string();
    let q = query(&url);
    if let Some(key) = path.strip_prefix("/media/") {
        serve_media(req, key);
        return;
    }
    if path == "/seg" {
        let u = q.get("u").cloned().unwrap_or_default();
        serve_segment(req, &u);
        return;
    }
    let mpegurl = |body: Result<String, String>| match body {
        Ok(b) => Response::from_data(b.into_bytes()).with_header(header("Content-Type", "application/vnd.apple.mpegurl")),
        Err(e) => { eprintln!("{path}: {e}"); error(502, &e) }
    };
    if let Some(key) = path.strip_prefix("/hls/").and_then(|k| k.strip_suffix(".m3u8")) {
        let _ = req.respond(mpegurl(hls_master(key)));
        return;
    }
    if let Some(rest) = path.strip_prefix("/tx/") {
        if let Some((key, name)) = rest.split_once('/') {
            serve_tx_segment(req, key, name);
            return;
        }
    }
    if path == "/hlsp" {
        let u = q.get("u").cloned().unwrap_or_default();
        let _ = req.respond(mpegurl(hls_playlist(&u)));
        return;
    }
    let next = q.get("next").and_then(|k| NEXT_MAP.lock().get(k).cloned());
    let result: Result<String, String> = (|| {
        Ok(match path.as_str() {
            "/" | "/status" => format!(
                "<Status signedIn=\"{}\" account=\"{}\"/>\n",
                api::auth::signed_in() as u8,
                esc(&api::auth::account().map(|a| a.name).unwrap_or_default())
            ),
            "/signin/start" => signin_start()?,
            "/signin/poll" => signin_poll(),
            "/signout" => { api::auth::sign_out(); "<Status signedIn=\"0\"/>\n".into() }
            "/tabs" => {
                let mut t = String::new();
                if api::auth::signed_in() {
                    for (title, key) in [("Home", "/home"), ("Subscriptions", "/subscriptions"), ("Liked", "/playlist?id=LL"),
                                         ("Music", "/music"), ("History", "/history"), ("Playlists", "/playlists"),
                                         ("Channels", "/channels"), ("Настройки", "/settings")] {
                        t += &format!("<Directory title=\"{title}\" key=\"{key}\"/>\n");
                    }
                } else {
                    t += "<Directory title=\"Trending\" key=\"/search?q=trending\"/>\n";
                }
                format!("<MediaContainer>\n{t}</MediaContainer>\n")
            }
            "/settings" => sponsor_settings(),
            "/settings/toggle" => {
                let category = q.get("category").ok_or("category")?;
                if category != "enabled" && !SB_OPTIONS.iter().any(|(c, _)| *c == category) { return Err("category".into()); }
                store::update_settings(|s| {
                    if category == "enabled" { s.sponsorblock = !s.sponsorblock; }
                    else { let entry = s.glasses_sb_actions.entry(category.clone()).or_insert(false); *entry = !*entry; }
                });
                sponsor_settings()
            }
            "/home" => page_xml(match &next { Some(t) => api::auth::browse_continue(t), None => api::auth::home() }.map_err(|e| e.to_string())?, &url),
            "/music" => page_xml(match &next { Some(t) => api::auth::music_continue(t), None => api::auth::music() }.map_err(|e| e.to_string())?, &url),
            "/subscriptions" => page_xml(match &next { Some(t) => api::auth::browse_continue(t), None => api::auth::subscriptions_feed() }.map_err(|e| e.to_string())?, &url),
            "/history" => {
                let acc = api::history::Account::current().ok_or("not signed in")?;
                let p = acc.page(next.as_deref()).map_err(|e| e.to_string())?;
                let items: String = p.entries.iter().map(|e| video_xml(&e.video, e.progress.map(|p| p.seconds))).collect();
                container(&items, p.entries.len(), p.continuation, &url)
            }
            "/playlists" => {
                let lists = api::auth::my_playlists().map_err(|e| e.to_string())?;
                let items: String = lists.iter().map(|p| item_xml(&Item::Playlist(p.clone()))).collect();
                container(&items, lists.len(), None, &url)
            }
            "/channels" => {
                let ch = api::auth::subscribed_channels().map_err(|e| e.to_string())?;
                let items: String = ch.iter().map(|c| item_xml(&Item::Channel(c.clone()))).collect();
                container(&items, ch.len(), None, &url)
            }
            "/playlist" => {
                let id = q.get("id").ok_or("id")?;
                let p = api::auth::playlist(id).map_err(|e| e.to_string())?;
                let items: String = p.videos.iter().map(|v| video_xml(v, None)).collect();
                container(&items, p.videos.len(), None, &url)
            }
            "/channel" => {
                let id = q.get("id").ok_or("id")?;
                let page = match &next {
                    Some(t) => api::innertube::browse_continue(t).map_err(|e| e.to_string())?,
                    None => api::innertube::channel(id, Some(feed::VIDEOS_TAB)).map_err(|e| e.to_string())?.page,
                };
                page_xml(page, &url)
            }
            "/search" => {
                let qs = q.get("q").cloned().unwrap_or_default();
                let page = match &next {
                    Some(t) => api::innertube::search_continue(t),
                    None => api::innertube::search(&qs, &Default::default()),
                }.map_err(|e| e.to_string())?;
                page_xml(page, &url)
            }
            "/:/timeline" => {
                if let Some(id) = q.get("ratingKey") {
                    let time_ms = q.get("time").and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
                    let dur_ms = q.get("duration").and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
                    let state = q.get("state").map(|s| s.as_str()).unwrap_or("playing");
                    positions::set(id, time_ms, dur_ms);
                    yt_report::update(id, state, time_ms, dur_ms);
                }
                "<MediaContainer size=\"0\"/>\n".into()
            }
            p if p.starts_with("/prepare/") => {
                let id = &p[9..];
                if id.len() != 11 || !id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_') {
                    return Err("invalid video id".into());
                }
                api::streams::prefetch(id);
                let owned = id.to_string();
                std::thread::spawn(move || { sponsor_xml(&owned); });
                "<Prepared/>\n".into()
            }
            p if p.starts_with("/play/") => play_with_sponsors(&p[6..], q.get("max").and_then(|v| v.parse().ok()).filter(|&v: &u32| (240..=1080).contains(&v)).unwrap_or(1080))?,
            "/thumb" => return Err("binary".into()),
            _ => return Err("not found".into()),
        })
    })();
    if path == "/thumb" {
        let u = q.get("u").cloned().unwrap_or_default();
        let w = q.get("w").and_then(|v| v.parse().ok()).unwrap_or(320).clamp(16, 1280);
        let h = q.get("h").and_then(|v| v.parse().ok()).unwrap_or(180).clamp(16, 1280);
        let _ = match thumb(&u, w, h) {
            Ok(b) => req.respond(Response::from_data(b).with_header(header("Content-Type", "image/jpeg"))),
            Err(e) => req.respond(error(502, &e)),
        };
        return;
    }
    let _ = match result {
        Ok(body) => req.respond(xml(body)),
        Err(e) if e == "not found" => req.respond(error(404, &e)),
        Err(e) => { eprintln!("{path}: {e}"); req.respond(error(500, &e)) }
    };
}

fn main() {
    store::init();
    positions::init();
    let cookies_path = store::data_dir().join("cookies.txt");
    if cookies_path.is_file() {
        match api::web::load_cookies_txt(&cookies_path) {
            Ok(name) => eprintln!("xreal-youtube: loaded cookies.txt (account: {name})"),
            Err(e) => eprintln!("xreal-youtube: cookies.txt failed: {e:#}"),
        }
    } else if let Some(name) = api::web::account_name() {
        eprintln!("xreal-youtube: web session active (account: {name})");
    }
    tx_reaper();
    let port = std::env::var("PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(27200u16);
    let server = Arc::new(Server::http(("0.0.0.0", port)).expect("listen"));
    eprintln!("xreal-youtube on :{port}, data {}", store::data_dir().display());
    for req in server.incoming_requests() {
        std::thread::spawn(move || handle(req));
    }
}
