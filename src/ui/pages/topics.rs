//! Topics: every local list shown as a shelf.
//!
//! Made for collecting candidates by theme — a few videos of games, AI, ASMR and
//! so on — and picking one later when the mood comes. A topic is not a queue to
//! play in order; it is a box with a name, and all boxes are visible at once.

use crate::store;
use crate::ui::app::{Route, navigate, prompt_text};
use crate::ui::cards::*;
use crate::ui::widgets::*;
use crate::ui::*;

const PREVIEWS: usize = 3;

pub struct TopicsPage {
    scroll: ScrollHandle,
}

impl TopicsPage {
    pub fn new(_window: &mut Window, _cx: &mut Context<Self>) -> Self {
        Self { scroll: ScrollHandle::new() }
    }
}

/// "12 видео · 9 новых" or "всё просмотрено" — the number that matters on a shelf.
fn fresh_line(pl: &store::LocalPlaylist) -> String {
    if pl.count == 0 {
        return "пусто".to_string();
    }
    let fresh = store::playlist_new_count(pl.id);
    if fresh == 0 {
        format!("{} видео · всё просмотрено", pl.count)
    } else {
        format!("{} видео · {} новых", pl.count, fresh)
    }
}

fn shelf(pl: &store::LocalPlaylist, w: Pixels, cx: &mut Context<TopicsPage>) -> AnyElement {
    let p = pal(cx);
    let id = pl.id;
    let name = pl.name.clone();
    let items = store::playlist_previews(id, PREVIEWS);
    let slot = (w - px(8.)) / 3.0;
    let cell_h = slot * (9. / 16.);
    let mut thumbs: Vec<AnyElement> = Vec::new();
    for i in 0..PREVIEWS {
        let cell = match items.get(i).map(|v| v.thumbnail.clone()).filter(|u| !u.is_empty()) {
            Some(url) => playlist_thumb(Some(url), None, slot, cell_h, cx).into_any_element(),
            None => div()
                .flex_none()
                .w(slot)
                .h(cell_h)
                .rounded_lg()
                .bg(p.surface)
                .into_any_element(),
        };
        thumbs.push(cell);
    }
    div()
        .id(SharedString::from(format!("topic-{id}")))
        .flex()
        .flex_col()
        .gap_2()
        .w(w)
        .cursor_pointer()
        .hover(move |s| s.opacity(0.9))
        .on_click(move |_, window, cx| navigate(Route::LocalPlaylist(id), window, cx))
        .child(div().flex().gap_1().children(thumbs))
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .min_w_0()
                .child(icon("layers").size_4().text_color(p.accent))
                .child(div().flex_1().min_w_0().truncate().text_sm().font_weight(FontWeight::SEMIBOLD).text_color(p.text).child(name)),
        )
        .child(div().text_xs().text_color(p.text2).child(fresh_line(pl)))
        .into_any_element()
}

impl Render for TopicsPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = pal(cx);
        let width = content_width(cx);
        let (_, w) = grid_columns(width, 300.0, window.rem_size());
        // the two built-in lists keep their own place on the Playlists page
        let topics: Vec<store::LocalPlaylist> = store::playlists().into_iter().filter(|pl| !pl.protected).collect();
        let mut cards: Vec<AnyElement> = topics.iter().map(|pl| shelf(pl, w, cx)).collect();
        cards.push(
            div()
                .id("topic-new")
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_2()
                .w(w)
                .h(w * (9. / 16.) + px(34.))
                .rounded_xl()
                .border_2()
                .border_dashed()
                .border_color(p.border)
                .cursor_pointer()
                .hover(move |s| s.bg(p.surface))
                .child(icon("plus").size_8().text_color(p.text2))
                .child(div().text_sm().text_color(p.text2).child("Новая тема"))
                .on_click(|_, window, cx| {
                    prompt_text("Новая тема", "Название темы", window, cx, |name, _, cx| {
                        if !name.trim().is_empty() {
                            store::playlist_create(name.trim());
                        }
                        cx.refresh_windows();
                    });
                })
                .into_any_element(),
        );
        page_scroll("topics-scroll", &self.scroll).child(
            div()
                .flex()
                .flex_col()
                .gap_4()
                .p_6()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(div().text_2xl().font_weight(FontWeight::BOLD).text_color(p.text).child("Темы"))
                        .child(
                            div()
                                .text_sm()
                                .text_color(p.text2)
                                .child("Копилка по темам: откладываешь видео одной кнопкой, смотришь, когда захочется темы. В тему — правый клик по карточке видео."),
                        ),
                )
                .child(div().flex().flex_wrap().gap_4().children(cards)),
        )
    }
}
