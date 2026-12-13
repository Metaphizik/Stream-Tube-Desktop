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
/// At most this many videos of one channel: YouTube's related lists lean on the
/// channel being watched, and one busy channel used to fill the feed (#309).
const PER_CHANNEL: usize = 4;

static CACHE: Mutex<Option<(Vec<Item>, Instant, u64)>> = Mutex::new(None);

/// Whether there's anything to base recommendations on.
pub fn available() -> bool {
    !crate::incognito::active()
        && crate::store::settings_snapshot().history_enabled
        && !crate::store::history_list("", 1).is_empty()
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
    let mut per_channel: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut iters: Vec<_> = lists.into_iter().map(|l| l.into_iter()).collect();
    loop {
        let mut any = false;
        for it in iters.iter_mut() {
            // up to two from each list per round
            for _ in 0..2 {
                if let Some(v) = it.next() {
                    any = true;
                    if seen.insert(v.id.clone()) {
                        let count = per_channel.entry(channel_key(&v)).or_default();
                        if *count < PER_CHANNEL {
                            *count += 1;
                            out.push(Item::Video(v));
                        }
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
    let kept: Vec<VideoItem> = out
        .into_iter()
        .filter_map(|i| match i {
            Item::Video(v) if wanted_language(&v.title) => Some(v),
            _ => None,
        })
        .collect();
    let taste = crate::store::taste_scores(&kept);
    let mut scored: Vec<(f64, VideoItem)> = kept
        .into_iter()
        .zip(taste)
        .map(|(v, taste)| (taste + freshness_bonus(&v), v))
        .collect();
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let ordered: Vec<VideoItem> = spread_videos_by_channel(scored.into_iter().map(|(_, v)| v).collect(), 3);
    let scored: Vec<(f64, VideoItem)> = ordered.into_iter().map(|v| (0.0, v)).collect();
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


/// Words that make a video time-sensitive: news and AI releases age fast, a
/// concert or a three-hour ASMR mix does not age at all.
const TIMELY: &[&str] = &[
    "новост", "news", "ии", "ai", "gpt", "llm", "нейросет", "релиз", "release", "анонс",
    "announce", "update", "обновлен", "patch", "патч", "обзор", "review", "инсайд", "сегодня",
    "breaking", "urgent", "срочно", "итоги",
];
const EVERGREEN: &[&str] = &["asmr", "relax", "sleep", "сон", "музык", "music", "mix", "live", "стрим"];

/// How much freshness is worth for this video, and how quickly it fades.
fn freshness_rank(title: &str) -> (f64, f64) {
    let low = title.to_lowercase();
    if EVERGREEN.iter().any(|w| low.contains(w)) {
        // развлечение не стареет: свежесть почти не важна
        return (0.05, 30.0);
    }
    if TIMELY.iter().any(|w| low.contains(w)) {
        // новости и ИИ: свежее заметно лучше, но вкус всё равно главнее
        return (0.9, 2.0);
    }
    (0.25, 14.0)
}

/// A small bonus for a fresh video, sized by how time-sensitive its topic is.
fn freshness_bonus(v: &VideoItem) -> f64 {
    let Some(ts) = v
        .published_ts
        .or_else(|| v.published_text.as_deref().and_then(crate::api::json::parse_relative_time))
    else {
        return 0.0;
    };
    let age_days = ((crate::api::json::now() - ts).max(0) as f64) / 86_400.0;
    let (weight, tau) = freshness_rank(&v.title);
    weight * (-age_days / tau).exp()
}

/// Keeps one author from filling a block: no more than one video of the same
/// channel inside a window of neighbouring places. When the batch has too few
/// authors, the window shrinks instead of leaving a block at the end.
fn spread_videos_by_channel(items: Vec<VideoItem>, window: usize) -> Vec<VideoItem> {
    let mut w = window;
    loop {
        let (out, clean) = spread_once(&items, w);
        if clean || w == 0 {
            return out;
        }
        w -= 1;
    }
}

/// One greedy pass with a fixed window; the flag says whether anything clashed.
fn spread_once(items: &[VideoItem], window: usize) -> (Vec<VideoItem>, bool) {
    let mut out: Vec<VideoItem> = Vec::with_capacity(items.len());
    let mut rest: Vec<VideoItem> = items.to_vec();
    loop {
        let mut placed = false;
        let mut i = 0;
        while i < rest.len() {
            let key = channel_key(&rest[i]);
            let clash = out.iter().rev().take(window).any(|v| channel_key(v) == key);
            if clash {
                i += 1;
            } else {
                out.push(rest.remove(i));
                placed = true;
            }
        }
        if !placed {
            out.extend(rest);
            break;
        }
    }
    let mut clean = true;
    for i in 0..out.len() {
        let key = channel_key(&out[i]);
        let from = i.saturating_sub(window);
        if out[from..i].iter().any(|v| channel_key(v) == key) {
            clean = false;
            break;
        }
    }
    (out, clean)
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
    let taste = crate::store::taste_scores(&videos);
    let mut scored: Vec<(f64, VideoItem)> = videos
        .into_iter()
        .zip(taste)
        .map(|(v, taste)| (taste + freshness_bonus(&v), v))
        .collect();
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    // один автор не должен занимать 3-4 места подряд
    let ordered: Vec<VideoItem> = spread_videos_by_channel(scored.into_iter().map(|(_, v)| v).collect(), 3);
    let scored: Vec<(f64, VideoItem)> = ordered.into_iter().map(|v| (0.0, v)).collect();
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
    // последний проход: даже подмешанный «хвост» не должен вставать блоком
    // одного автора
    let videos: Vec<VideoItem> = out
        .into_iter()
        .filter_map(|i| match i {
            Item::Video(v) => Some(v),
            _ => None,
        })
        .collect();
    // двух проходов хватает: второй разносит то, что в первом осталось в хвосте
    let once = spread_videos_by_channel(videos, 3);
    let twice = spread_videos_by_channel(once, 3);
    twice.into_iter().map(Item::Video).collect()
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

fn channel_key(v: &VideoItem) -> String {
    v.channel_id.clone().filter(|id| !id.is_empty()).unwrap_or_else(|| v.channel_name.clone())
}

/// Keeps the order, but holds a channel's video back while that channel already
/// has two among the last eight, so one channel that uploads a lot can't fill the
/// screen (#309). Nothing is dropped: held-back videos come once there's room.
pub fn spread_by_channel(items: Vec<Item>) -> Vec<Item> {
    const WINDOW: usize = 8;
    const MAX_IN_WINDOW: usize = 2;
    let mut pending: std::collections::VecDeque<Item> = items.into();
    let mut out: Vec<Item> = Vec::with_capacity(pending.len());
    while !pending.is_empty() {
        let recent: Vec<String> = out
            .iter()
            .rev()
            .take(WINDOW)
            .filter_map(|i| match i {
                Item::Video(v) => Some(channel_key(v)),
                _ => None,
            })
            .collect();
        let fits = pending.iter().position(|i| match i {
            Item::Video(v) => {
                let key = channel_key(v);
                recent.iter().filter(|k| **k == key).count() < MAX_IN_WINDOW
            }
            _ => true,
        });
        // every channel left is crowded: take the next one anyway
        let next = pending.remove(fits.unwrap_or(0)).expect("not empty");
        out.push(next);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(id: &str, channel: &str) -> Item {
        Item::Video(VideoItem { id: id.into(), channel_id: Some(channel.into()), ..Default::default() })
    }

    fn channels(items: &[Item]) -> String {
        items.iter().filter_map(|i| i.as_video()).map(|v| v.channel_id.clone().unwrap()).collect()
    }

    #[test]
    fn a_busy_channel_is_spread_out_without_losing_videos() {
        let items = vec![v("1", "a"), v("2", "a"), v("3", "a"), v("4", "a"), v("5", "b"), v("6", "c"), v("7", "a")];
        let out = spread_by_channel(items);
        assert_eq!(out.len(), 7);
        // two of "a", then the others get a turn before more of "a"
        assert_eq!(channels(&out), "aabcaaa");
    }

    #[test]
    fn varied_feeds_keep_their_order() {
        let items = vec![v("1", "a"), v("2", "b"), v("3", "a"), v("4", "c")];
        assert_eq!(channels(&spread_by_channel(items)), "abac");
    }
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




