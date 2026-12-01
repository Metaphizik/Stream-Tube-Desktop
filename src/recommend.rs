//! Recommendations without an account: videos related to what was watched and
//! searched in Stream Tube. Everything it starts from is the local history; the
//! only requests are YouTube's ordinary "related videos" and search calls.
use crate::api::innertube;
use crate::api::types::{Item, VideoItem};
use parking_lot::Mutex;
use std::collections::HashSet;
use std::time::{Duration, Instant};

/// Recent videos the feed is built from, and how many come from further back.
const RECENT_SEEDS: usize = 6;
const OLDER_SEEDS: usize = 2;
const SEARCHES: usize = 3;
/// A finished feed is reused for a while; building one takes ~8 requests.
const KEEP: Duration = Duration::from_secs(20 * 60);

static CACHE: Mutex<Option<(Vec<Item>, Instant, u64)>> = Mutex::new(None);

/// Whether there's anything to base recommendations on.
pub fn available() -> bool {
    crate::store::settings_snapshot().history_enabled && !crate::store::history_list("", 1).is_empty()
}

/// A fingerprint of the newest history entries, so a fresh watch rebuilds the feed.
fn history_mark() -> u64 {
    crate::store::history_list("", 3).iter().map(|h| h.watched_at as u64).sum()
}

/// Videos related to the local watch and search history, newest interests first,
/// without anything already watched. Empty when there's no history.
pub fn for_you() -> Vec<Item> {
    let mark = history_mark();
    if let Some((items, at, m)) = CACHE.lock().as_ref() {
        if at.elapsed() < KEEP && *m == mark {
            return items.clone();
        }
    }
    let history = crate::store::history_list("", 400);
    if history.is_empty() {
        return Vec::new();
    }
    let watched: HashSet<String> = history.iter().map(|h| h.video.id.clone()).collect();
    // seeds: the latest long videos (one per channel, for variety) plus a couple older ones
    let mut channels = HashSet::new();
    let longs: Vec<&VideoItem> = history
        .iter()
        .map(|h| &h.video)
        .filter(|v| !v.is_short)
        .filter(|v| channels.insert(v.channel_id.clone().unwrap_or_else(|| v.channel_name.clone())))
        .collect();
    let mut seeds: Vec<String> = longs.iter().take(RECENT_SEEDS).map(|v| v.id.clone()).collect();
    {
        use rand::seq::IndexedRandom;
        let older: Vec<&&VideoItem> = longs.iter().skip(RECENT_SEEDS).collect();
        seeds.extend(older.choose_multiple(&mut rand::rng(), OLDER_SEEDS).map(|v| v.id.clone()));
    }
    let queries = crate::store::search_history("", SEARCHES);
    let lists: Vec<Vec<VideoItem>> = std::thread::scope(|s| {
        let mut hs = Vec::new();
        for id in &seeds {
            hs.push(s.spawn(move || innertube::watch_next(id, None).map(|w| videos(w.related)).unwrap_or_default()));
        }
        for q in &queries {
            hs.push(s.spawn(move || {
                innertube::search(q, &Default::default()).map(|p| videos(p.items).into_iter().take(8).collect()).unwrap_or_default()
            }));
        }
        hs.into_iter().map(|h| h.join().unwrap_or_default()).collect()
    });
    // round robin across the lists, so every interest shows up near the top
    let mut out = Vec::new();
    let mut seen = watched;
    let mut iters: Vec<_> = lists.into_iter().map(|l| l.into_iter()).collect();
    loop {
        let mut any = false;
        for it in iters.iter_mut() {
            // up to two from each list per round
            for _ in 0..2 {
                if let Some(v) = it.next() {
                    any = true;
                    if seen.insert(v.id.clone()) {
                        out.push(Item::Video(v));
                    }
                }
            }
        }
        if !any {
            break;
        }
    }
    // теперь порядок задаёт вкус: канал и слова из названия, накопленные из
    // того, что здесь действительно смотрели
    let mut scored: Vec<(f64, VideoItem)> = out
        .into_iter()
        .filter_map(|i| match i {
            Item::Video(v) => Some(v),
            _ => None,
        })
        .map(|v| (crate::store::taste_score(&v), v))
        .collect();
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    // верх — то, что нравится; каждое четвёртое место отдаём хвосту, чтобы
    // лента не замкнулась на одном и том же
    let split = (scored.len() * 7) / 10;
    let (head, tail) = scored.split_at(split.min(scored.len()));
    let mut tail_videos: Vec<VideoItem> = tail.iter().map(|(_, v)| v.clone()).collect();
    {
        use rand::seq::SliceRandom;
        tail_videos.shuffle(&mut rand::rng());
    }
    let mut out: Vec<Item> = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < head.len() || j < tail_videos.len() {
        if out.len() % 4 == 3 && j < tail_videos.len() {
            out.push(Item::Video(tail_videos[j].clone()));
            j += 1;
        } else if i < head.len() {
            out.push(Item::Video(head[i].1.clone()));
            i += 1;
        } else if j < tail_videos.len() {
            out.push(Item::Video(tail_videos[j].clone()));
            j += 1;
        } else {
            break;
        }
    }
    if !out.is_empty() {
        *CACHE.lock() = Some((out.clone(), Instant::now(), mark));
    }
    out
}



/// Only Russian or English: Cyrillic in the title means we can read it, plain
/// Latin without accents means English. Anything else (Turkish ı/ğ, Spanish ñ,
/// CJK, Greek) is dropped — the audio track would not be any use either.
pub fn wanted_language(title: &str) -> bool {
    if title.trim().is_empty() {
        return true;
    }
    if title
        .chars()
        .any(|c| ('\u{0400}'..='\u{04FF}').contains(&c))
    {
        return true;
    }
    title
        .chars()
        .all(|c| c.is_ascii() || !c.is_alphabetic())
}

/// Orders videos by the local taste, keeping every fourth place for the tail so
/// the feed does not close in on one channel. Used for the account feed too.
pub fn rank(items: Vec<Item>) -> Vec<Item> {
    let videos: Vec<VideoItem> = items
        .into_iter()
        .filter_map(|i| match i {
            Item::Video(v) if wanted_language(&v.title) => Some(v),
            _ => None,
        })
        .collect();
    if videos.is_empty() {
        return Vec::new();
    }
    let mut scored: Vec<(f64, VideoItem)> = videos
        .into_iter()
        .map(|v| (crate::store::taste_score(&v), v))
        .collect();
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let split = (scored.len() * 7) / 10;
    let (head, tail) = scored.split_at(split.min(scored.len()));
    let mut tail_videos: Vec<VideoItem> = tail.iter().map(|(_, v)| v.clone()).collect();
    {
        use rand::seq::SliceRandom;
        tail_videos.shuffle(&mut rand::rng());
    }
    let mut out: Vec<Item> = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < head.len() || j < tail_videos.len() {
        if out.len() % 4 == 3 && j < tail_videos.len() {
            out.push(Item::Video(tail_videos[j].clone()));
            j += 1;
        } else if i < head.len() {
            out.push(Item::Video(head[i].1.clone()));
            i += 1;
        } else if j < tail_videos.len() {
            out.push(Item::Video(tail_videos[j].clone()));
            j += 1;
        } else {
            break;
        }
    }
    out
}


/// Where the endless feed takes its next page from: related videos of what was
/// watched here, then searches by the words the taste likes most, then the
/// channels of the subscriptions. Ordered, so every page is a different source.
fn more_sources() -> (Vec<String>, Vec<String>, Vec<String>) {
    use std::collections::HashSet;
    let history = crate::store::history_list("", 200);
    let mut channels: HashSet<String> = HashSet::new();
    let seeds: Vec<String> = history
        .iter()
        .map(|h| &h.video)
        .filter(|v| !v.is_short)
        .filter(|v| channels.insert(v.channel_id.clone().unwrap_or_else(|| v.channel_name.clone())))
        .map(|v| v.id.clone())
        .collect();
    let words: Vec<String> = crate::store::taste_top("word", 12).into_iter().map(|(w, _)| w).collect();
    let subs: Vec<String> = crate::store::subscriptions().into_iter().map(|s| s.channel_id).collect();
    (seeds, words, subs)
}

/// How many sources the endless feed can take pages from.
pub fn more_total() -> usize {
    let (seeds, words, subs) = more_sources();
    seeds.len() + words.len() + subs.len()
}

/// One more page for the endless feed, from the step-th source. Empty when the
/// sources run out.
pub fn more(step: usize) -> Vec<Item> {
    let (seeds, words, subs) = more_sources();
    let watched: HashSet<String> = crate::store::history_list("", 400).iter().map(|h| h.video.id.clone()).collect();
    let mut items: Vec<Item> = Vec::new();
    if step < seeds.len() {
        if let Ok(next) = innertube::watch_next(&seeds[step], None) {
            items = videos(next.related).into_iter().filter(|v| !watched.contains(&v.id)).map(Item::Video).collect();
        }
    } else if step - seeds.len() < words.len() {
        let word = &words[step - seeds.len()];
        if let Ok(page) = innertube::search(word, &Default::default()) {
            items = videos(page.items).into_iter().filter(|v| !watched.contains(&v.id)).map(Item::Video).collect();
        }
    } else if step - seeds.len() - words.len() < subs.len() {
        let channel = &subs[step - seeds.len() - words.len()];
        if let Ok(page) = innertube::explore_videos(channel) {
            items = videos(page.items).into_iter().filter(|v| !watched.contains(&v.id)).map(Item::Video).collect();
        }
    }
    rank(items)
}

fn videos(items: Vec<Item>) -> Vec<VideoItem> {
    items
        .into_iter()
        .filter_map(|i| match i {
            Item::Video(v) if !v.is_short && !v.is_upcoming => Some(v),
            _ => None,
        })
        .collect()
}


