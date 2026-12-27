use crate::api::innertube::{self, EXPLORE};
use crate::i18n::{t, tf};
use crate::api::types::*;
use crate::store;
use crate::ui::cards::*;
use crate::ui::widgets::*;
use crate::ui::*;
use std::sync::Arc;

/// Marks continuations of the signed-in home feed (they need the TV client).
const ACCOUNT: &str = "acct:";
/// Continuation of the account's music picks.
const MUSIC: &str = "music:";
/// The chip of the "Music" explore page.
const MUSIC_CHIP: usize = 1;
/// Marks continuations of the home feed loaded with the browser sign-in.
const WEB: &str = "web:";

/// Videos already shown in the feed, remembered across restarts, so a refresh
/// brings what has not been seen instead of the same page again.
const SHOWN_KEY: &str = "feed_shown";
/// How many shown ids to keep; older ones fall off.
const SHOWN_MAX: usize = 4000;
/// How often a kept (already seen) video is inserted between the new ones when
/// the setting says "everything new": not too pushy, one in six.
const KEEP_EVERY: usize = 6;
/// How many extra pages to ask for in a row when YouTube answers with videos
/// that are already on screen.
const RETRY_LIMIT: u8 = 3;

/// Queries the feed borrows from once the category pages have been used up.
const MORE_QUERIES: &[&str] = &[
    "музыка",
    "игры",
    "новости",
    "asmr",
    "обзор техники",
    "документальное кино",
    "наука",
    "спорт",
    "авто",
    "кино",
];

/// One loaded page of the feed: what to show, where the single stream continues,
/// and the tails of the separate lists the anonymous feed is stitched from.
struct FeedPage {
    items: Vec<Item>,
    cont: Option<String>,
    tails: Vec<String>,
    /// how many further sources were used to top the feed up
    sources: usize,
}

fn id_of(i: &Item) -> Option<String> {
    match i {
        Item::Video(v) => Some(v.id.clone()),
        // playlists repeated on every extra page unless they are remembered too
        Item::Playlist(p) => Some(format!("pl:{}", p.id)),
        Item::Channel(c) => Some(format!("ch:{}", c.id)),
    }
}

fn shown_set() -> std::collections::HashSet<String> {
    store::kv_get(SHOWN_KEY)
        .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
        .unwrap_or_default()
        .into_iter()
        .collect()
}

/// Records what the feed is about to show, newest last, dropping the oldest.
fn remember_shown(items: &[Item]) {
    let mut list: Vec<String> = store::kv_get(SHOWN_KEY)
        .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
        .unwrap_or_default();
    for i in items {
        if let Some(id) = id_of(i) {
            list.push(id);
        }
    }
    if list.len() > SHOWN_MAX {
        list.drain(0..list.len() - SHOWN_MAX);
    }
    store::kv_set(SHOWN_KEY, &serde_json::to_string(&list).unwrap_or_default());
}

/// Only what has not been shown yet. Used for the extra pages a refresh pulls in.
fn novel(items: Vec<Item>) -> Vec<Item> {
    let shown = shown_set();
    let out: Vec<Item> = items
        .into_iter()
        .filter(|i| id_of(i).map(|id| !shown.contains(&id)).unwrap_or(true))
        .collect();
    remember_shown(&out);
    out
}

/// A refresh should show what has not been seen. YouTube hands back much the same
/// first page, so the seen part is dropped — except a small share from subscribed
/// channels, which is the one thing worth repeating.
fn freshen(items: Vec<Item>) -> Vec<Item> {
    use rand::seq::SliceRandom;
    let mut rng = rand::rng();
    let shown = shown_set();
    let subs: std::collections::HashSet<String> = store::subscriptions().into_iter().map(|s| s.channel_id).collect();
    let (mut fresh, known): (Vec<Item>, Vec<Item>) =
        items.into_iter().partition(|i| id_of(i).map(|x| !shown.contains(&x)).unwrap_or(true));
    // from the already-seen part only videos of subscribed channels: that is the
    // one repetition worth having
    let mut subscribed: Vec<Item> = known
        .into_iter()
        .filter(|i| match i {
            Item::Video(v) => v.channel_id.as_ref().map(|c| subs.contains(c)).unwrap_or(false),
            _ => false,
        })
        .collect();
    subscribed.shuffle(&mut rng);
    // keep the feed's rough order but mix it within small windows
    for chunk in fresh.chunks_mut(8) {
        chunk.shuffle(&mut rng);
    }
    // how many seen videos the setting allows next to this many new ones
    let pct = (store::settings_snapshot().feed_new_percent as usize).clamp(0, 100);
    let keep = if pct >= 100 {
        0
    } else if fresh.is_empty() {
        // nothing new at all: fall back to a short page of subscriptions
        subscribed.len().min(8)
    } else {
        (fresh.len() * (100 - pct) / pct.max(1)).min(subscribed.len())
    };
    let mut kept: Vec<Item> = subscribed.into_iter().take(keep).collect();
    // spread them evenly instead of pushing everything to the tail
    let step = (fresh.len() / (kept.len() + 1)).max(1);
    for (n, item) in kept.drain(..).enumerate() {
        let at = ((n + 1) * step).min(fresh.len());
        fresh.insert(at, item);
    }
    remember_shown(&fresh);
    fresh
}

/// What identifies an item in the feed, so the same video, channel or playlist
/// isn't shown twice.
fn item_key(i: &Item) -> (u8, &str) {
    match i {
        Item::Video(v) => (0, v.id.as_str()),
        Item::Channel(c) => (1, c.id.as_str()),
        Item::Playlist(p) => (2, p.id.as_str()),
    }
}

/// Keeps the first of each item, and drops any already in `shown`. YouTube's
/// next pages often repeat videos from earlier ones, and a feed mixed from
/// several sources can hold the same video twice.
fn unique(items: Vec<Item>, shown: &[Item]) -> Vec<Item> {
    let mut seen: std::collections::HashSet<(u8, String)> =
        shown.iter().map(|i| { let (k, id) = item_key(i); (k, id.to_owned()) }).collect();
    items
        .into_iter()
        .filter(|i| { let (k, id) = item_key(i); id.is_empty() || seen.insert((k, id.to_owned())) })
        .collect()
}

/// Where the home feed comes from, so a cached feed is only shown for the same source.
fn feed_source() -> &'static str {
    if crate::api::web::connected() {
        "web"
    } else if crate::api::auth::signed_in() {
        "account"
    } else {
        "local"
    }
}

/// Bumped when the cached items change shape (a new field, a different reading of a
/// tile), so a feed cached by an older version is not shown.
const CACHE_VERSION: i64 = 2;

/// The home feed from the last session, shown at once when the app starts while
/// the new one loads. Kept for three days.
fn cached_home() -> Option<Vec<Item>> {
    if crate::incognito::active() {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(&store::kv_get("home_cache")?).ok()?;
    if v.get("version").and_then(serde_json::Value::as_i64) != Some(CACHE_VERSION)
        || v.get("source")?.as_str()? != feed_source()
        || crate::api::json::now() - v.get("at")?.as_i64()? > 3 * 24 * 3600
    {
        return None;
    }
    let items: Vec<Item> = serde_json::from_value(v.get("items")?.clone()).ok()?;
    (!items.is_empty()).then_some(items)
}

fn save_home(items: &[Item]) {
    if crate::incognito::active() {
        return;
    }
    let v = serde_json::json!({
        "version": CACHE_VERSION,
        "source": feed_source(),
        "at": crate::api::json::now(),
        "items": items.iter().take(60).collect::<Vec<_>>(),
    });
    store::kv_set("home_cache", &v.to_string());
}

/// The "Recently uploaded" chip (after All and the Explore categories).
const RECENT: usize = usize::MAX;
/// How far back "Recently uploaded" reaches.
const RECENT_DAYS: i64 = 14;

/// Videos from the Home feed and the subscriptions uploaded in the last two
/// weeks, newest first, like youtube.com's "Recently uploaded" chip.
fn recently_uploaded() -> anyhow::Result<Vec<Item>> {
    let mut videos: Vec<VideoItem> = Vec::new();
    let mut add = |p: anyhow::Result<Page>| {
        if let Ok(p) = p {
            videos.extend(p.items.into_iter().filter_map(|i| if let Item::Video(v) = i { Some(v) } else { None }));
        }
    };
    // the personal Home feed, two pages of it, from whichever sign-in there is
    if crate::api::web::connected() {
        let first = crate::api::web::home();
        let next = first.as_ref().ok().and_then(|p| p.continuation.clone());
        add(first);
        if let Some(t) = next {
            add(crate::api::web::browse_continue(&t));
        }
    } else if crate::api::auth::signed_in() {
        let first = crate::api::auth::home();
        let next = first.as_ref().ok().and_then(|p| p.continuation.clone());
        add(first);
        if let Some(t) = next {
            add(crate::api::auth::browse_continue(&t));
        }
    } else if crate::recommend::available() {
        add(Ok(Page { items: crate::recommend::for_you(), continuation: None }));
    }
    // new uploads from the subscriptions
    if crate::api::auth::signed_in() {
        add(crate::api::auth::subscriptions_feed());
    }
    if !crate::incognito::active() && !store::subscriptions().is_empty() {
        let (feed, _) = crate::feed::cached_feed(None);
        videos.extend(feed.into_iter().take(150));
    }
    let since = crate::api::json::now() - RECENT_DAYS * 86400;
    let mut seen = std::collections::HashSet::new();
    let mut recent: Vec<(i64, VideoItem)> = videos
        .into_iter()
        .filter(|v| !v.is_short && !v.is_upcoming && !v.is_live)
        .filter_map(|v| {
            let ts = v.published_ts.or_else(|| v.published_text.as_deref().and_then(crate::api::json::parse_relative_time))?;
            (ts >= since && seen.insert(v.id.clone())).then_some((ts, v))
        })
        .collect();
    if recent.is_empty() {
        anyhow::bail!("{}", tf!("No videos from the last {0} days in your feed yet. Sign in or subscribe to some channels to fill this up.", RECENT_DAYS));
    }
    recent.sort_by(|a, b| b.0.cmp(&a.0));
    Ok(recent
        .into_iter()
        .take(120)
        .map(|(ts, mut v)| {
            // a saved feed keeps the "2 days ago" it was fetched with; say it from
            // the upload time instead, so the dates match the order
            v.published_text = Some(crate::api::json::relative_from_ts(ts));
            Item::Video(v)
        })
        .collect())
}

/// Only the first home load of a session starts from the cache.
static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub struct HomePage {
    chip: usize,
    items: Load<Arc<Vec<Item>>>,
    continuation: Option<String>,
    /// tails of the separate lists the anonymous feed is stitched from
    tails: Vec<String>,
    /// how many extra sources the feed has already drawn from
    more_sources: usize,
    /// Сколько личных источников у ленты: считается один раз при загрузке,
    /// а не в каждом кадре отрисовки.
    liked_total: usize,
    /// pages in a row that brought nothing new (the account feed runs out that way)
    empty_pages: u8,
    loading_more: bool,
    /// how many extra pages a refresh has pulled in to fill the screen
    top_ups: u8,
    scroll: ListState,
    chip_scroll: ScrollHandle,
    rows: Arc<Vec<FeedRow>>,
    row_size: (Pixels, Pixels),
    serial: u64,
    feed_hidden: bool,
    /// redraws the music mode button when the mode changes elsewhere
    _music: Subscription,
}

#[derive(PartialEq)]
enum FeedRow {
    Cards { indices: Vec<usize>, gap: Pixels },
    Shorts { indices: Vec<usize>, gap: Pixels },
    Loading { gap: Pixels },
}

fn feed_rows(items: &[Item], settings: &store::Settings, columns: usize, width: Pixels, rem: Pixels, cx: &App) -> Vec<FeedRow> {
    let shorts_count = ((f32::from(width + rem) / f32::from(px(200.) + rem)).ceil() as usize).clamp(1, 8);
    let row_gap = grid_row_gap();
    let section_gap = rem * 2.0;
    let mut cards = Vec::new();
    let mut shorts = Vec::new();
    for (index, item) in items.iter().enumerate() {
        if let Item::Video(video) = item {
            if store::is_filtered(video, settings) || (settings.hide_watched_in_feed && is_watched(&video.id, cx)) {
                continue;
            }
            if video.is_short {
                if !settings.hide_shorts && shorts.len() < shorts_count {
                    shorts.push(index);
                }
                continue;
            }
        }
        // a blocked channel's card leaves the feed like its videos do (#267)
        if matches!(item, Item::Channel(c) if store::is_blocked_channel(&c.id, settings)) {
            continue;
        }
        cards.push(index);
    }

    // about 12 cards before the Shorts shelf, in whole rows: 12 leaves a ragged
    // third row at 5 or 7 columns (#480)
    let columns = columns.max(1);
    let split = cards.len().min(12usize.div_ceil(columns) * columns);
    let (first, rest) = cards.split_at(split);
    let mut rows = Vec::new();
    for (index, row) in first.chunks(columns).enumerate() {
        let gap = if index + 1 < first.len().div_ceil(columns) {
            row_gap
        } else if !shorts.is_empty() || !rest.is_empty() {
            section_gap
        } else {
            px(0.)
        };
        rows.push(FeedRow::Cards { indices: row.to_vec(), gap });
    }
    if !shorts.is_empty() {
        rows.push(FeedRow::Shorts { indices: shorts, gap: if rest.is_empty() { px(0.) } else { section_gap } });
    }
    for (index, row) in rest.chunks(columns).enumerate() {
        let gap = if index + 1 < rest.len().div_ceil(columns) { row_gap } else { px(0.) };
        rows.push(FeedRow::Cards { indices: row.to_vec(), gap });
    }
    rows
}

fn render_feed_row(row: &FeedRow, items: &[Item], card_width: Pixels, cx: &mut App) -> AnyElement {
    match row {
        FeedRow::Cards { indices, gap } => grid(
            indices.iter().map(|&index| grid_item(&items[index], card_width, true, cx)).collect(),
            card_width,
        ).flex_nowrap().pb(*gap).into_any_element(),
        FeedRow::Shorts { indices, gap } => {
            let p = pal(cx);
            div()
                .flex()
                .flex_col()
                .w_full()
                .gap_4()
                .pb(*gap)
                .child(div().flex().items_center().gap_2().child(icon("zap").text_color(p.accent)).child(section_title("Shorts", cx)))
                .child(div().flex().gap_4().overflow_hidden().children(
                    indices.iter().filter_map(|&index| items[index].as_video()).map(|video| shorts_card(video, px(200.), cx)),
                ))
                .into_any_element()
        }
        FeedRow::Loading { gap } => div().pb(*gap).child(spinner(cx)).into_any_element(),
    }
}

impl HomePage {
    pub fn new(chip: usize, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut s = Self {
            chip,
            items: Load::Loading,
            continuation: None,
            tails: Vec::new(),
            more_sources: 0,
            liked_total: 0,
            empty_pages: 0,
            loading_more: false,
            top_ups: 0,
            scroll: ListState::new(0, ListAlignment::Top, px(0.)),
            chip_scroll: ScrollHandle::new(),
            rows: Arc::default(),
            row_size: (px(0.), px(0.)),
            serial: 0,
            feed_hidden: false,
            _music: cx.observe_global::<crate::ui::music::MusicMode>(|this, cx| {
                if this.chip == MUSIC_CHIP {
                    cx.notify();
                }
            }),
        };
        s.load(cx);
        s
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        self.items = Load::Loading;
        self.continuation = None;
        self.tails.clear();
        self.more_sources = 0;
        self.liked_total = 0;
        self.empty_pages = 0;
        self.loading_more = false;
        self.top_ups = 0;
        self.scroll.reset(0);
        self.rows = Arc::default();
        self.serial += 1;
        let serial = self.serial;
        let chip = self.chip;
        self.feed_hidden = chip == 0 && store::settings_snapshot().hide_home_feed;
        if self.feed_hidden {
            cx.notify();
            return;
        }
        // at startup, show the last feed right away instead of a spinner
        let mut from_cache = false;
        if chip == 0 && !crate::incognito::active() && !STARTED.swap(true, std::sync::atomic::Ordering::SeqCst) {
            if let Some(items) = cached_home() {
                // the feed kept on disk may hold titles from before the language
                // filter existed, and the same video twice
                let items: Vec<Item> = unique(items, &[])
                    .into_iter()
                    .filter(|i| match i {
                        Item::Video(v) => crate::recommend::wanted_language(&v.title),
                        _ => true,
                    })
                    .collect();
                self.items = Load::Ready(Arc::new(items));
                from_cache = true;
            }
        }
        let shown_at = std::time::Instant::now();
        cx.spawn(async move |this, cx| {
            let res = blocking(move || -> anyhow::Result<FeedPage> {
                if chip == 0 && crate::api::web::connected() {
                    // the account's home feed exactly as youtube.com builds it
                    for _ in 0..2 {
                        match crate::api::web::home() {
                            Ok(p) if !p.items.is_empty() => {
                                return Ok(FeedPage {
                                    items: crate::recommend::rank(freshen(p.items)),
                                    cont: p.continuation.map(|c| format!("{WEB}{c}")),
                                    tails: Vec::new(), sources: 0 })
                            }
                            _ => std::thread::sleep(std::time::Duration::from_millis(400)),
                        }
                    }
                }
                if chip == 0 && crate::api::auth::signed_in() {
                    // YouTube's own recommendations for the account (a failed request is
                    // retried once before falling back, so the feed stays personal)
                    let home = crate::api::auth::home().ok().filter(|p| !p.items.is_empty()).or_else(|| {
                        std::thread::sleep(std::time::Duration::from_millis(400));
                        crate::api::auth::home().ok()
                    });
                    if let Some(p) = home {
                        if !p.items.is_empty() {
                            // shown as soon as the first page is in; the next page loads
                            // when scrolling, instead of making the start wait for it
                            return Ok(FeedPage {
                                items: crate::recommend::rank(freshen(p.items)),
                                cont: p.continuation.map(|c| format!("{ACCOUNT}{c}")),
                                tails: Vec::new(), sources: 0 });
                        }
                    }
                }
                if chip == 0 && crate::recommend::available() {
                    // no account: videos related to what was watched and searched here,
                    // with new uploads from local subscriptions mixed in
                    let mut picks = crate::recommend::for_you();
                    if !picks.is_empty() {
                        if !store::subscriptions().is_empty() {
                            let (feed, _) = crate::feed::cached_feed(None);
                            let mut subs = feed.into_iter().take(30).map(Item::Video);
                            let mut out = Vec::new();
                            for (i, it) in picks.drain(..).enumerate() {
                                out.push(it);
                                if i % 3 == 2 {
                                    out.extend(subs.next());
                                }
                            }
                            picks = out;
                        }
                        return Ok(FeedPage { items: freshen(picks), cont: None, tails: Vec::new(), sources: 0 });
                    }
                }
                if chip == RECENT {
                    return Ok(FeedPage { items: recently_uploaded()?, cont: None, tails: Vec::new(), sources: 0 });
                }
                if chip == 0 {
                    if !crate::incognito::active() {
                        let subs = store::subscriptions();
                        if !subs.is_empty() {
                            let (mut feed, oldest) = crate::feed::cached_feed(None);
                            let stale = oldest.map(|o| crate::api::json::now() - o > 3600).unwrap_or(true);
                            if feed.is_empty() || stale {
                                feed = crate::feed::refresh(None, |_, _| {}).0;
                            }
                            // only the subscriptions: popular videos from unrelated channels mixed
                            // in here read as random videos in the feed
                            let items: Vec<Item> = feed.into_iter().take(80).map(Item::Video).collect();
                            // newest first, but one channel that uploads a lot doesn't fill the screen (#309)
                            return Ok(FeedPage { items: freshen(crate::recommend::spread_by_channel(items)), cont: None, tails: Vec::new(), sources: 0 });
                        }
                    }
                    // no subscriptions: popular from several categories, interleaved
                    let lists: Vec<(Vec<Item>, Option<String>)> = std::thread::scope(|s| {
                        let hs: Vec<_> = EXPLORE
                            .iter()
                            .take(4)
                            .map(|(_, id)| s.spawn(move || innertube::explore(id).map(|p| (p.items, p.continuation)).unwrap_or_default()))
                            .collect();
                        hs.into_iter().map(|h| h.join().unwrap_or_default()).collect()
                    });
                    // each category keeps a tail of its own, so "load more" can go on
                    let tails: Vec<String> = lists.iter().filter_map(|(_, c)| c.clone()).collect();
                    let mut out = Vec::new();
                    let mut iters: Vec<_> = lists.into_iter().map(|(l, _)| l.into_iter().filter(|i| matches!(i, Item::Video(_)))).collect();
                    let mut seen = std::collections::HashSet::new();
                    loop {
                        let mut any = false;
                        for it in iters.iter_mut() {
                            if let Some(x) = it.next() {
                                any = true;
                                if let Item::Video(v) = &x {
                                    if seen.insert(v.id.clone()) {
                                        out.push(x);
                                    }
                                }
                            }
                        }
                        if !any {
                            break;
                        }
                    }
                    Ok(FeedPage { items: freshen(out), cont: None, tails, sources: 0 })
                } else {
                    if chip == MUSIC_CHIP && crate::api::auth::signed_in() {
                        // the account's own music picks, each opening as a mix
                        if let Ok(p) = crate::api::auth::music() {
                            if !p.items.is_empty() {
                                return Ok(FeedPage {
                                    items: p.items,
                                    cont: p.continuation.map(|c| format!("{MUSIC}{c}")),
                                    tails: Vec::new(), sources: 0 });
                            }
                        }
                    }
                    let p = innertube::explore(EXPLORE[chip - 1].1)?;
                    Ok(FeedPage { items: p.items, cont: p.continuation, tails: Vec::new(), sources: 0 })
                }
            })
            .await;
            let _ = this.update(cx, |this, cx| {
                if this.serial != serial {
                    return;
                }
                crate::perf::mark("home feed fetched");
                match res {
                    Ok(mut page) => {
                        page.items = unique(page.items, &[]);
                        if chip == 0 && !page.items.is_empty() {
                            save_home(&page.items);
                        }
                        // the cached feed stays if the user is already scrolling through it,
                        // or has been looking at it for a while: a slow fetch must not swap the
                        // videos under the pointer (the new feed is saved for the next start)
                        let scrolled = this.scroll.scroll_px_offset_for_scrollbar().y < px(-40.);
                        let settled = shown_at.elapsed() > std::time::Duration::from_secs(8);
                        if !(from_cache && (scrolled || settled)) {
                            this.items = Load::Ready(Arc::new(page.items));
                            this.continuation = page.cont;
                            this.tails = page.tails;
                        }
                    }
                    Err(_) if from_cache => {}
                    Err(e) => this.items = Load::Error(e.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn load_more(&mut self, cx: &mut Context<Self>) {
        let tok = self.continuation.clone();
        let tails = self.tails.clone();
        let done = self.more_sources;
        if self.liked_total == 0 {
            self.liked_total = crate::recommend::more_total();
        }
        let liked_total = self.liked_total;
        let sources_left = self.chip == 0
            && self.more_sources < liked_total + EXPLORE.len() + MORE_QUERIES.len();
        if tok.is_none() && tails.is_empty() && !sources_left {
            self.loading_more = false;
            return;
        }
        let serial = self.serial;
        cx.spawn(async move |this, cx| {
            let res = blocking(move || -> anyhow::Result<FeedPage> {
                if let Some(tok) = tok {
                    if let Some(t) = tok.strip_prefix(WEB) {
                        return crate::api::web::browse_continue(t).map(|p| FeedPage {
                            items: p.items,
                            cont: p.continuation.map(|c| format!("{WEB}{c}")),
                            tails: Vec::new(), sources: 0 });
                    }
                    if let Some(t) = tok.strip_prefix(MUSIC) {
                        return crate::api::auth::music_continue(t).map(|p| FeedPage {
                            items: p.items,
                            cont: p.continuation.map(|c| format!("{MUSIC}{c}")),
                            tails: Vec::new(), sources: 0 });
                    }
                    if let Some(t) = tok.strip_prefix(ACCOUNT) {
                        return crate::api::auth::browse_continue(t).map(|p| FeedPage {
                            items: p.items,
                            cont: p.continuation.map(|c| format!("{ACCOUNT}{c}")),
                            tails: Vec::new(), sources: 0 });
                    }
                    return innertube::browse_continue(&tok).map(|p| FeedPage {
                        items: p.items,
                        cont: p.continuation,
                        tails: Vec::new(), sources: 0 });
                }
                if tails.is_empty() {
                    // Сначала личные источники: «похожие» на просмотренное, поиск по
                    // словам, которые нравятся, каналы подписок. По одной странице
                    // за раз, чтобы каждая догрузка была новой.
                    if done < liked_total {
                        let items = crate::recommend::more(done);
                        return Ok(FeedPage { items, cont: None, tails: Vec::new(), sources: done + 1 });
                    }
                    // Когда личные кончились — общие категории и широкий поиск.
                    let total = EXPLORE.len() + MORE_QUERIES.len();
                    let mut index = done.saturating_sub(liked_total);
                    let mut items = Vec::new();
                    let mut next: Vec<String> = Vec::new();
                    while index < total && items.len() < 60 {
                        let page = if index < EXPLORE.len() {
                            innertube::explore_videos(EXPLORE[index].1)
                        } else {
                            innertube::search(MORE_QUERIES[index - EXPLORE.len()], &Default::default())
                        };
                        index += 1;
                        if let Ok(p) = page {
                            // search pages can be continued, so keep their token
                            if let Some(c) = p.continuation {
                                next.push(format!("s:{c}"));
                            }
                            items.extend(p.items.into_iter().filter(|i| matches!(i, Item::Video(_))));
                        }
                    }
                    return Ok(FeedPage { items, cont: None, tails: next, sources: index + liked_total });
                }
                // the stitched feed: one more page from every category it was built from
                let mut items = Vec::new();
                let mut next: Vec<String> = Vec::new();
                for t in tails {
                    let page = if let Some(q) = t.strip_prefix("s:") {
                        innertube::search_continue(q)
                    } else {
                        innertube::browse_continue(&t)
                    };
                    if let Ok(p) = page {
                        if let Some(c) = p.continuation {
                            next.push(if t.starts_with("s:") { format!("s:{c}") } else { c });
                        }
                        // videos only: a page of playlists repeated over and over reads
                        // as spam in the feed
                        items.extend(p.items.into_iter().filter(|i| matches!(i, Item::Video(_))));
                    }
                }
                Ok(FeedPage { items, cont: None, tails: next, sources: 0 })
            })
            .await;
            let _ = this.update(cx, |this, cx| {
                if this.serial != serial {
                    return;
                }
                this.loading_more = false;
                if let Ok(page) = res {
                    // the extra pages are filtered the same way: only new videos,
                    // no repeats of what is already on screen, and the extra pages
                    // follow the same taste order
                    let incoming = match this.items.ready() {
                        Some(items) => unique(page.items, items.as_slice()),
                        None => unique(page.items, &[]),
                    };
                    let extra = crate::recommend::rank(novel(incoming));
                    let empty = extra.is_empty();
                    if let Some(items) = this.items.ready_mut() {
                        Arc::make_mut(items).extend(extra);
                    }
                    this.continuation = page.cont;
                    this.tails = page.tails;
                    if page.sources > 0 {
                        this.more_sources = page.sources;
                    }
                    // the account feed answers with pages that hold nothing new once
                    // its few pages are spent: stop following it and let the queue
                    // of categories and searches take over
                    if empty {
                        this.empty_pages = this.empty_pages.saturating_add(1);
                        if this.empty_pages >= 2 {
                            this.continuation = None;
                            this.tails.clear();
                            this.empty_pages = 0;
                        }
                    } else {
                        this.empty_pages = 0;
                    }
                    // YouTube often answers with videos that are already on screen;
                    // ask again instead of stopping in the middle of the feed
                    let short = this.items.ready().map(|i| i.len() < 18).unwrap_or(false);
                    let more = this.continuation.is_some() || !this.tails.is_empty();
                    if (empty || short) && more && this.top_ups < RETRY_LIMIT {
                        this.top_ups += 1;
                        this.load_more(cx);
                    } else if !empty {
                        this.top_ups = 0;
                    }
                } else {
                    this.continuation = None;
                    this.tails.clear();
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn sync_rows(&mut self, rows: Vec<FeedRow>, card_width: Pixels, rem: Pixels, window: &Window, cx: &Context<Self>) -> bool {
        let geometry_changed = self.row_size != (card_width, rem);
        if !geometry_changed && self.rows.as_ref() == &rows {
            return false;
        }

        let old_count = self.scroll.item_count();
        let new_count = rows.len();
        let shared = old_count.min(new_count);
        if new_count != old_count {
            self.scroll.splice(shared..old_count, new_count - shared);
        }
        if geometry_changed {
            self.scroll.remeasure();
        } else if let Some(first_changed) = self.rows.iter().zip(&rows).position(|(old, new)| old != new) {
            self.scroll.remeasure_items(first_changed..shared);
        }
        self.rows = Arc::new(rows);
        self.row_size = (card_width, rem);

        // Width changes clear the list's estimates during layout. Seed any still
        // unmeasured rows after that layout so the scrollbar can reach the end.
        let state = self.scroll.clone();
        let entity = cx.entity_id();
        let estimate = card_width * (9. / 16.) + rem * 7.0 + grid_row_gap();
        window.on_next_frame(move |_, cx| {
            state.with_uniform_item_height(estimate);
            cx.notify(entity);
        });
        true
    }
}

impl Render for HomePage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = pal(cx);
        let s = store::settings_snapshot();
        if self.feed_hidden != (self.chip == 0 && s.hide_home_feed) {
            self.load(cx);
        }
        let rem = window.rem_size();
        let width = content_width(cx);
        let (columns, card_width) = grid_columns(width, 340.0, rem);
        let mut chips: Vec<AnyElement> = vec![
            chip(
                "chip-all",
                if !crate::incognito::active() && (crate::api::auth::signed_in() || crate::api::web::connected() || !store::subscriptions().is_empty()) {
                    t("All")
                } else if crate::recommend::available() {
                    t("For you")
                } else {
                    t("Popular")
                },
                self.chip == 0,
                cx,
            )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.chip = 0;
                    this.load(cx);
                }))
                .into_any_element(),
        ];
        if !crate::incognito::active() {
            chips.push(
                chip("chip-recent", t("Recently uploaded"), self.chip == RECENT, cx)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.chip = RECENT;
                        this.load(cx);
                    }))
                    .into_any_element(),
            );
        }
        if !s.hide_explore {
            for (i, (name, _)) in EXPLORE.iter().enumerate() {
                chips.push(
                    chip(SharedString::from(format!("chip-{i}")), t(name), self.chip == i + 1, cx)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.chip = i + 1;
                            this.load(cx);
                        }))
                        .into_any_element(),
                );
            }
        }
        if self.chip == MUSIC_CHIP {
            let on = crate::ui::music::on(cx);
            chips.push(div().flex_1().into_any_element());
            chips.push(
                chip("chip-music-mode", t(if on { "Leave music mode" } else { "Music mode" }), on, cx)
                    .on_click(move |_, _, cx| crate::ui::music::set(!on, cx))
                    .into_any_element(),
            );
        }
        let message = |content: AnyElement| {
            div().absolute().inset_0().px_6().pt_2().pb_24().child(content).into_any_element()
        };
        let body: AnyElement = match &self.items {
            _ if self.feed_hidden => div().into_any_element(),
            Load::Loading => message(spinner(cx).into_any_element()),
            Load::Error(e) => message(error_state(e, cx).into_any_element()),
            Load::Ready(items) => {
                let items = items.clone();
                let mut rows = feed_rows(&items, &s, columns, width, rem, cx);
                if rows.is_empty() && self.continuation.is_none() && self.tails.is_empty() {
                    message(empty_state("tv", "Nothing here yet", "", cx).into_any_element())
                } else {
                    if self.loading_more {
                        rows.push(FeedRow::Loading { gap: rem * 6.0 });
                    } else if let Some(FeedRow::Cards { gap, .. } | FeedRow::Shorts { gap, .. }) = rows.last_mut() {
                        // Include the bottom margin in the last item's measured height
                        // so jumping to the end also reveals the last card's metadata.
                        *gap += rem * 6.0;
                    }
                    let changed = self.sync_rows(rows, card_width, rem, window, cx);
                    if !changed
                        && !self.loading_more
                        && (self.continuation.is_some()
                            || !self.tails.is_empty()
                            || (self.chip == 0
                                && self.more_sources
                                    < self.liked_total + EXPLORE.len() + MORE_QUERIES.len()))
                        && near_bottom(&self.scroll, 900.0)
                    {
                        self.loading_more = true;
                        cx.defer_in_entity(|page, cx| page.load_more(cx));
                        cx.notify();
                    }
                    let rows = self.rows.clone();
                    list(self.scroll.clone(), move |index, _, cx| render_feed_row(&rows[index], &items, card_width, cx))
                        .absolute().inset_0().px_6().pt_2().into_any_element()
                }
            }
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(chip_row("home-chips", &self.chip_scroll, chips, cx.entity_id(), cx).py_3().bg(p.bg))
            .child(div().flex_1().min_h_0().child(scroll_viewport(
                "home-scroll", &self.scroll, body, window, cx,
            )))
    }
}

#[cfg(test)]
mod tests {
    use super::{item_key, unique};
    use crate::api::types::{Item, VideoItem};

    fn video(id: &str) -> Item {
        Item::Video(VideoItem { id: id.into(), ..Default::default() })
    }

    fn ids(items: &[Item]) -> Vec<&str> {
        items.iter().map(|i| item_key(i).1).collect()
    }

    #[test]
    fn unique_drops_repeats_within_and_across_pages() {
        let first = unique(vec![video("a"), video("b"), video("a")], &[]);
        assert_eq!(ids(&first), ["a", "b"]);
        let next = unique(vec![video("b"), video("c"), video("c")], &first);
        assert_eq!(ids(&next), ["c"]);
    }

    #[test]
    fn unique_keeps_items_without_an_id() {
        assert_eq!(unique(vec![video(""), video("")], &[]).len(), 2);
    }
}
