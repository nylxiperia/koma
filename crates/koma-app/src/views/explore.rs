mod panels;

use super::{
    AppShell,
    detail::OpenTarget,
    grid::{CARD_WIDTH, Grid},
    input::{self, Input},
    pages,
};
use crate::{
    router::Route,
    sources::{SourceInfo, SourceManager},
    theme::{TEXT_BODY, TEXT_CONTROL, ThemePalette},
    ui::{ContextMenu, ContextMenuExt, button, icon, popover},
};
use gpui::{
    Anchor, AnchoredPositionMode, Bounds, Div, Entity, Pixels, ScrollHandle, Task, Window,
    anchored, deferred, div, point, prelude::*, px, rems, size,
};
use koma_core::{
    CategoryCatalog, CategoryItem, CategoryOptionGroup, ComicSummary, ExploreContent,
    InstalledSourceRecord, OptionChoice, SourceId, SourcePageResult,
};
pub(super) use panels::SourceSettings;
use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    rc::Rc,
};

#[derive(Default)]
pub(super) struct Explore {
    installed: Vec<InstalledSourceRecord>,
    loaded: HashMap<SourceId, SourceInfo>,
    pub(super) restoring: HashSet<SourceId>,
    broken: HashMap<SourceId, String>,
    active: Option<SourceId>,
    browser: Browser,
    pub(super) picker_open: bool,
    trigger_bounds: Rc<Cell<Bounds<Pixels>>>,
    pub(super) mutation: Option<Task<()>>,
    mutation_gen: u64,
}

#[derive(Default)]
struct Browser {
    mode: Option<Mode>,
    tab: usize,
    query: Option<Entity<Input>>,
    keyword: String,
    catalog: Option<CategoryCatalog>,
    category: Option<CategoryItem>,
    options: Vec<String>,
    content: Option<ExploreContent>,
    grids: Vec<Grid>,
    scroll: ScrollHandle,
    pending: Option<Task<()>>,
    error: Option<String>,
    started: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Discover,
    Latest,
    Categories,
    Search,
}

impl Mode {
    fn label(self) -> &'static str {
        match self {
            Self::Discover => "发现",
            Self::Latest => "最新",
            Self::Categories => "分类",
            Self::Search => "搜索",
        }
    }
}

fn modes(info: &SourceInfo) -> impl Iterator<Item = Mode> {
    let c = info.descriptor.capabilities;
    [
        (c.explore, Mode::Discover),
        (c.latest, Mode::Latest),
        (c.categories, Mode::Categories),
        (c.search, Mode::Search),
    ]
    .into_iter()
    .filter_map(|(enabled, mode)| enabled.then_some(mode))
}

fn visible(group: &CategoryOptionGroup, category: &str) -> bool {
    let matches = |names: &Vec<String>| names.iter().any(|n| n == category);
    group.show_when.as_ref().is_none_or(matches)
        && !group.not_show_when.as_ref().is_some_and(matches)
}

fn has_more<T>(page: &SourcePageResult<T>) -> bool {
    page.next_cursor.is_some() || page.max_page.is_some_and(|max| page.page < max)
}

fn target(item: &CategoryItem) -> &str {
    item.target.as_deref().unwrap_or(&item.label)
}

fn default_option(choices: &[OptionChoice]) -> String {
    choices.first().map_or_default(|v| v.value.clone())
}

impl Explore {
    pub(super) fn can_refresh(&self) -> bool {
        self.active.is_some() || self.browser.pending.is_some()
    }

    fn info(&self) -> Option<&SourceInfo> {
        self.loaded.get(self.active.as_ref()?)
    }
}

enum Request {
    Discover(usize),
    Latest,
    Categories,
    Category(CategoryItem, Vec<String>),
    Search(String, Vec<String>),
}

enum Response {
    Feed(ExploreContent),
    Categories(CategoryCatalog),
}

impl Request {
    fn run(
        self,
        manager: &SourceManager,
        id: &SourceId,
        page: u32,
        cursor: Option<String>,
    ) -> anyhow::Result<Response> {
        let src = manager.source(id)?;
        let rt = &manager.runtime;
        let result = match self {
            Self::Discover(index) => rt.block_on(src.load_explore(index, page, cursor))?,
            Self::Latest => ExploreContent::Paged(rt.block_on(src.load_latest(page, cursor))?),
            Self::Categories => {
                return Ok(Response::Categories(
                    rt.block_on(src.load_category_catalog())?
                        .ok_or_else(|| anyhow::anyhow!("未能加载分类。"))?,
                ));
            }
            Self::Category(item, options) => {
                ExploreContent::Paged(rt.block_on(src.load_category_comics(
                    target(&item),
                    item.param.as_deref(),
                    options,
                    page,
                    cursor,
                ))?)
            }
            Self::Search(keyword, options) => {
                ExploreContent::Paged(rt.block_on(src.search(&keyword, options, page, cursor))?)
            }
        };
        // A script can redefine its adapter. Never let it turn a result into
        // a local path, or ask another source to handle a thumbnail.
        let valid = |c: &ComicSummary| SourceManager::valid_summary(c, id);
        anyhow::ensure!(
            match &result {
                ExploreContent::Paged(p) => p.items.iter().all(valid),
                ExploreContent::Sections(s) => s.iter().all(|s| s.comics.iter().all(valid)),
            },
            "漫画来源无效。"
        );
        Ok(Response::Feed(result))
    }
}

impl Browser {
    fn request(&self) -> Option<Request> {
        Some(match self.mode? {
            Mode::Discover => Request::Discover(self.tab),
            Mode::Latest => Request::Latest,
            Mode::Categories => self.category.clone().map_or(Request::Categories, |item| {
                Request::Category(item, self.options.clone())
            }),
            Mode::Search if self.keyword.is_empty() => return None,
            Mode::Search => Request::Search(self.keyword.clone(), self.options.clone()),
        })
    }

    fn reset_results(&mut self) {
        self.pending = None;
        self.content = None;
        self.grids.clear();
        self.scroll.set_offset(gpui::point(px(0.), px(0.)));
        self.error = None;
    }

    fn accept(&mut self, response: Response, append: bool) {
        match response {
            Response::Categories(catalog) => self.catalog = Some(catalog),
            Response::Feed(mut content) => {
                if append
                    && let (Some(ExploreContent::Paged(old)), ExploreContent::Paged(new)) =
                        (&mut self.content, &mut content)
                {
                    old.items.append(&mut new.items);
                    std::mem::swap(&mut old.items, &mut new.items);
                }
                let count = match &content {
                    ExploreContent::Paged(_) => 1,
                    ExploreContent::Sections(s) => s.len(),
                };
                self.grids
                    .resize_with(count, || Grid::sharing(&self.scroll));
                self.content = Some(content);
            }
        }
    }

    fn category_filters(&self) -> impl Iterator<Item = &CategoryOptionGroup> {
        self.catalog
            .iter()
            .flat_map(|c| &c.option_groups)
            .filter(|group| {
                self.category
                    .as_ref()
                    .is_some_and(|item| visible(group, target(item)))
            })
    }

    fn sections(&self) -> Vec<(&str, &[ComicSummary])> {
        match &self.content {
            Some(ExploreContent::Sections(sections)) => sections
                .iter()
                .map(|s| (s.title.as_str(), s.comics.as_slice()))
                .collect(),
            Some(ExploreContent::Paged(result)) => vec![("", &result.items)],
            None => Vec::new(),
        }
    }
}

impl AppShell {
    // Dropping a read task cancels delivery. Mutations have an independent
    // lifetime and are awaited on shutdown even if their panel has closed.
    fn source_job<T: Send + 'static>(
        &self,
        cx: &mut Context<Self>,
        work: impl FnOnce(&SourceManager) -> anyhow::Result<T> + Send + 'static,
        apply: impl FnOnce(&mut Self, anyhow::Result<T>, &mut Context<Self>) + 'static,
    ) -> Task<()> {
        self.source_job_after(None, cx, work, apply)
    }

    // Each save owns the previous tail, so shutdown waits for every submission.
    fn mutate_source<T: Send + 'static>(
        &mut self,
        cx: &mut Context<Self>,
        work: impl FnOnce(&SourceManager) -> anyhow::Result<T> + Send + 'static,
        apply: impl FnOnce(&mut Self, anyhow::Result<T>, &mut Context<Self>) + 'static,
    ) {
        let previous = self.explore.mutation.take();
        self.explore.mutation_gen += 1;
        let generation = self.explore.mutation_gen;
        self.explore.mutation =
            Some(
                self.source_job_after(previous, cx, work, move |shell, result, cx| {
                    if shell.explore.mutation_gen == generation {
                        shell.explore.mutation = None;
                    }
                    apply(shell, result, cx);
                }),
            );
        cx.notify();
    }

    fn source_job_after<T: Send + 'static>(
        &self,
        previous: Option<Task<()>>,
        cx: &mut Context<Self>,
        work: impl FnOnce(&SourceManager) -> anyhow::Result<T> + Send + 'static,
        apply: impl FnOnce(&mut Self, anyhow::Result<T>, &mut Context<Self>) + 'static,
    ) -> Task<()> {
        let manager = self.sources.clone();
        cx.spawn(async move |shell, cx| {
            if let Some(previous) = previous {
                previous.await;
            }
            let result = cx
                .background_spawn(async move {
                    let manager = manager.ok_or_else(|| anyhow::anyhow!("漫画源服务尚未就绪。"))?;
                    work(&manager)
                })
                .await;
            if let Err(e) = shell.update(cx, |shell, cx| {
                apply(shell, result, cx);
                cx.notify();
            }) {
                eprintln!("Updating sources: {e}");
            }
        })
    }

    fn select_source(&mut self, id: Option<SourceId>, cx: &mut Context<Self>) {
        self.explore.picker_open = false;
        self.explore.active = id;
        let mode = self.explore.info().and_then(|s| modes(s).next());
        self.explore.browser = Browser::default();
        if let Some(mode) = mode {
            self.select_mode(mode, cx);
        }
        cx.notify();
    }

    fn select_mode(&mut self, mode: Mode, cx: &mut Context<Self>) {
        let mut browser = Browser {
            mode: Some(mode),
            ..Browser::default()
        };
        if mode == Mode::Search {
            browser.query = Some(Input::new(String::new(), cx));
            if let Some(info) = self.explore.info() {
                browser.options = info
                    .search
                    .iter()
                    .map(|g| default_option(&g.options))
                    .collect();
            }
        }
        self.explore.browser = browser;
        self.start_exploring(cx);
        cx.notify();
    }

    pub(super) fn start_exploring(&mut self, cx: &mut Context<Self>) {
        if self.history.current() == &Route::Explore
            && !self.explore.browser.started
            && self.explore.active.is_some()
        {
            self.fetch_feed(false, cx);
        }
    }

    pub(super) fn refresh_explore(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.explore.picker_open = false;
        window.focus(&self.focus_handle(), cx);
        self.media.reset(self.config.decode_cache_mib, cx);
        self.fetch_feed(false, cx);
    }

    fn fetch_feed(&mut self, append: bool, cx: &mut Context<Self>) {
        let Some(id) = self.explore.active.clone() else {
            return;
        };
        let browser = &mut self.explore.browser;
        let (page, cursor) = if append {
            if browser.pending.is_some() {
                return;
            }
            let Some(ExploreContent::Paged(p)) = &browser.content else {
                return;
            };
            (p.page.saturating_add(1), p.next_cursor.clone())
        } else {
            browser.reset_results();
            (1, None)
        };
        browser.started = true;
        browser.error = None;
        cx.notify();
        let Some(request) = browser.request() else {
            return;
        };
        self.explore.browser.pending = Some(self.source_job(
            cx,
            move |manager| request.run(manager, &id, page, cursor),
            move |shell, result, _| {
                let browser = &mut shell.explore.browser;
                browser.pending = None;
                match result {
                    Ok(response) => browser.accept(response, append),
                    Err(e) => browser.error = Some(format!("加载失败。{e}")),
                }
            },
        ));
    }

    fn submit_search(&mut self, cx: &mut Context<Self>) {
        let browser = &mut self.explore.browser;
        if let Some(query) = &browser.query {
            browser.keyword = query.read(cx).text.trim().to_owned();
            self.fetch_feed(false, cx);
        }
    }

    fn open_category(&mut self, item: CategoryItem, cx: &mut Context<Self>) {
        if item.triggers_search {
            self.select_mode(Mode::Search, cx);
            self.explore.browser.query = Some(Input::new(target(&item).to_owned(), cx));
            self.submit_search(cx);
        } else {
            let browser = &mut self.explore.browser;
            browser.category = Some(item);
            let options = browser
                .category_filters()
                .map(|g| default_option(&g.options))
                .collect();
            browser.options = options;
            self.fetch_feed(false, cx);
        }
    }

    pub(super) fn escape_explore(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.explore.picker_open {
            self.explore.picker_open = false;
        } else if self.explore.browser.mode == Some(Mode::Search) {
            self.explore.browser.query = Some(Input::new(String::new(), cx));
            self.submit_search(cx);
        } else {
            return;
        }
        window.focus(&self.focus_handle(), cx);
        cx.stop_propagation();
        cx.notify();
    }

    pub(super) fn explore_view(
        &mut self,
        palette: ThemePalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let state = &self.explore;
        let browser = &state.browser;
        let viewport = div()
            .id("explore")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .items_center()
            .when(
                state.loaded.is_empty() && state.restoring.is_empty(),
                |el| {
                    el.context_menu(cx, |_, position| {
                        ContextMenu::new(position).item("管理漫画源", Self::manage_sources)
                    })
                },
            )
            .on_scroll(cx.listener(|shell, _, _, cx| {
                if shell.explore.picker_open {
                    shell.explore.picker_open = false;
                    cx.notify();
                }
            }))
            .overflow_y_scroll()
            .px(px(32.))
            .py(px(36.));
        let mut column = div()
            .flex()
            .flex_none()
            .flex_col()
            .w_full()
            .max_w(px(960.))
            .gap(px(20.));
        if let Some(info) = state.info() {
            column = column.child(self.running_head(info, palette, cx));
            match browser.mode {
                Some(Mode::Search) => {
                    if let Some(query) = &browser.query {
                        column = column.child(
                            div()
                                .flex()
                                .max_w(px(600.))
                                .gap(px(6.))
                                .items_center()
                                .child(input::field(
                                    query,
                                    "搜索漫画…",
                                    palette,
                                    Some(window),
                                    cx,
                                    |s, _, cx| s.submit_search(cx),
                                ))
                                .child(pages::pill(
                                    "submit-search",
                                    "搜索",
                                    false,
                                    palette,
                                    cx.listener(|s, _, _, cx| s.submit_search(cx)),
                                )),
                        );
                    }
                    for (i, group) in info.search.iter().enumerate() {
                        column = column.child(self.options(
                            i,
                            &group.label,
                            &group.options,
                            palette,
                            cx,
                        ));
                    }
                }
                Some(Mode::Categories) => column = column.child(self.categories(palette, cx)),
                _ => {}
            }
        }
        let line = (self.config.font.base_size_px * 1.4).ceil();
        let height = (CARD_WIDTH * 1.4).ceil() + 12. + 2. * line;
        let sections = browser.sections();
        let rows: Vec<_> = sections
            .iter()
            .zip(&browser.grids)
            .map(|((_, items), grid)| grid.visible_section(items.len(), height))
            .collect();
        let locations: Vec<_> = sections
            .iter()
            .zip(&rows)
            .flat_map(|((_, items), row)| {
                items[row.cards.clone()]
                    .iter()
                    .filter_map(|c| c.cover.as_ref())
            })
            .collect();
        self.media.thumbnails(&locations, window, cx);
        for (index, ((title, items), row)) in sections.into_iter().zip(rows).enumerate() {
            let cards = row.rows(height, |i| {
                let comic = &items[i];
                let id = comic.id.clone();
                let target = comic.clone();
                button(
                    format!("explore-{index}-{i}"),
                    comic.title.clone(),
                    palette,
                    true,
                    cx.listener(move |shell, _, window, cx| {
                        shell.open_comic(id.clone(), OpenTarget::Detail, window, cx);
                    }),
                )
                .context_menu(cx, move |shell, position| {
                    ContextMenu::new(position).favorite_comic(shell, target.clone())
                })
                .flex_col()
                .items_start()
                .rounded(px(10.))
                .w(px(CARD_WIDTH))
                .h(px(height))
                .line_height(px(line))
                .gap(px(4.))
                .child(self.cover(comic.cover.as_ref(), CARD_WIDTH, palette))
                .child(
                    div()
                        .mt(px(4.))
                        .w_full()
                        .truncate()
                        .text_size(rems(TEXT_BODY))
                        .child(comic.title.clone()),
                )
                .when_some(comic.subtitle.clone(), |el, label| {
                    el.child(
                        div()
                            .w_full()
                            .truncate()
                            .text_size(rems(TEXT_CONTROL))
                            .text_color(palette.muted)
                            .child(label),
                    )
                })
                .into_any_element()
            });
            let section = div()
                .flex()
                .flex_col()
                .flex_none()
                .gap(px(16.))
                .w_full()
                .when(!title.is_empty(), |el| {
                    el.child(pages::heading(self, title.to_owned()))
                })
                .child(cards);
            column = column.child(
                browser.grids[index]
                    .measure_section(section, cx, move |s| s.explore.browser.grids.get_mut(index)),
            );
        }
        column = column.children(browser.error.clone());
        if browser.pending.is_some() {
            column = column.child(
                div()
                    .text_color(palette.muted)
                    .text_size(rems(TEXT_CONTROL))
                    .child("正在加载…"),
            );
        } else if matches!(&browser.content,Some(ExploreContent::Paged(p)) if has_more(p)) {
            column = column.child(div().flex().justify_center().child(pages::pill(
                "more",
                "加载更多",
                true,
                palette,
                cx.listener(|shell, _, _, cx| shell.fetch_feed(true, cx)),
            )));
        }
        viewport.track_scroll(&browser.scroll).child(column)
    }

    fn source_picker(&self, info: &SourceInfo, palette: ThemePalette, cx: &Context<Self>) -> Div {
        let state = &self.explore;
        let bounds = state.trigger_bounds.clone();
        let open = state.picker_open;
        let chevron = if open {
            "M6 15l6-6 6 6"
        } else {
            "M6 9l6 6 6-6"
        };
        let height = px(26.);
        let trigger = button(
            "source-picker",
            info.descriptor.name.clone(),
            palette,
            true,
            cx.listener(|shell, _, _, cx| {
                shell.explore.picker_open = !shell.explore.picker_open;
                cx.notify();
            }),
        )
        .aria_expanded(open)
        .h(height)
        .px(px(10.))
        .gap(px(6.))
        .max_w(px(220.))
        .text_size(rems(TEXT_CONTROL))
        .child(
            div()
                .min_w_0()
                .truncate()
                .child(info.descriptor.name.clone()),
        )
        .child(icon(chevron, palette.muted, 12.));
        div()
            .flex()
            .mr(px(8.))
            .on_children_prepainted(move |children, _, _| {
                if let Some(trigger) = children.first() {
                    bounds.set(*trigger);
                }
            })
            .child(trigger)
            .when(open, |el| {
                let rows = state
                    .installed
                    .iter()
                    .filter(|r| state.loaded.contains_key(&r.id))
                    .enumerate()
                    .map(|(i, r)| {
                        let id = r.id.clone();
                        let selected = state.active.as_ref() == Some(&id);
                        button(
                            ("source-choice", i),
                            r.name.clone(),
                            palette,
                            true,
                            cx.listener(move |shell, _, window, cx| {
                                window.focus(&shell.focus_handle(), cx);
                                shell.explore.picker_open = false;
                                if !selected {
                                    shell.select_source(Some(id.clone()), cx);
                                }
                                cx.notify();
                            }),
                        )
                        .aria_selected(selected)
                        .rounded(px(7.))
                        .h(px(30.))
                        .px(px(10.))
                        .gap(px(8.))
                        .child(div().flex_1().min_w_0().truncate().child(r.name.clone()))
                        .when(selected, |el| {
                            el.bg(palette.hover)
                                .child(icon("M5 12l4 4 10-10", palette.ink, 14.))
                        })
                    });
                let panel = popover("source-popover", palette)
                    .w(px(224.))
                    .on_mouse_down_out(cx.listener(|shell, event: &gpui::MouseDownEvent, _, cx| {
                        if !shell.explore.trigger_bounds.get().contains(&event.position) {
                            shell.explore.picker_open = false;
                            cx.notify();
                        }
                    }))
                    .child(
                        div()
                            .id("source-choices")
                            .flex()
                            .flex_col()
                            .max_h(px(240.))
                            .overflow_y_scroll()
                            .children(rows),
                    )
                    .child(div().mx(px(8.)).my(px(4.)).h(px(1.)).bg(palette.rule))
                    .child(
                        button(
                            "manage-sources",
                            "管理漫画源",
                            palette,
                            true,
                            cx.listener(|shell, _, window, cx| shell.manage_sources(window, cx)),
                        )
                        .rounded(px(7.))
                        .h(px(30.))
                        .px(px(10.))
                        .child("管理漫画源…"),
                    );
                let menu = anchored()
                    .position_mode(AnchoredPositionMode::Local)
                    .anchor(Anchor::TopLeft)
                    .attach(
                        Bounds::new(point(px(0.), px(0.)), size(px(0.), height)),
                        Anchor::BottomLeft,
                    )
                    .offset(point(px(0.), px(6.)))
                    .snap_to_window_with_margin(px(12.))
                    .child(panel);
                el.child(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_0()
                        .child(deferred(menu)),
                )
            })
    }

    fn running_head(&self, info: &SourceInfo, palette: ThemePalette, cx: &Context<Self>) -> Div {
        let browser = &self.explore.browser;
        let head = pills()
            .child(self.source_picker(info, palette, cx))
            .children(modes(info).map(|mode| {
                pages::pill(
                    mode.label(),
                    mode.label(),
                    browser.mode == Some(mode),
                    palette,
                    cx.listener(move |shell, _, _, cx| shell.select_mode(mode, cx)),
                )
            }));
        div().flex().flex_col().gap(px(10.)).child(head).when(
            browser.mode == Some(Mode::Discover) && info.pages.len() > 1,
            |el| {
                el.child(pills().children(info.pages.iter().map(|page| {
                    let i = page.index;
                    pages::pill(
                        ("page", i),
                        page.title.clone(),
                        browser.tab == i,
                        palette,
                        cx.listener(move |shell, _, _, cx| {
                            shell.explore.browser.tab = i;
                            shell.fetch_feed(false, cx);
                        }),
                    )
                })))
            },
        )
    }

    fn categories(&self, palette: ThemePalette, cx: &Context<Self>) -> Div {
        let browser = &self.explore.browser;
        let mut column = div().flex().flex_col().flex_none().gap(px(18.));
        if let Some(item) = &browser.category {
            column = column.child(
                pills()
                    .child(pages::pill(
                        "all-categories",
                        "← 返回分类",
                        false,
                        palette,
                        cx.listener(|s, _, _, cx| {
                            let browser = &mut s.explore.browser;
                            browser.reset_results();
                            browser.category = None;
                            cx.notify();
                        }),
                    ))
                    .child(pages::heading(self, item.label.clone())),
            );
            for (i, group) in browser.category_filters().enumerate() {
                column = column.child(self.options(i, "", &group.options, palette, cx));
            }
        } else if let Some(catalog) = &browser.catalog {
            for (i, group) in catalog.groups.iter().enumerate() {
                column = column
                    .when(!group.name.is_empty(), |el| {
                        el.child(pages::heading(self, group.name.clone()))
                    })
                    .child(
                        pills().children(group.items.iter().enumerate().map(|(j, item)| {
                            let item = item.clone();
                            pages::pill(
                                format!("category-{i}-{j}"),
                                item.label.clone(),
                                false,
                                palette,
                                cx.listener(move |s, _, _, cx| s.open_category(item.clone(), cx)),
                            )
                            .bg(palette.surface)
                        })),
                    );
            }
        }
        column
    }

    fn options(
        &self,
        index: usize,
        label: &str,
        choices: &[OptionChoice],
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Div {
        let selected = self.explore.browser.options.get(index);
        pills()
            .when(!label.is_empty(), |el| {
                el.child(
                    div()
                        .mr(px(8.))
                        .text_color(palette.muted)
                        .text_size(rems(TEXT_CONTROL))
                        .child(label.to_owned()),
                )
            })
            .children(choices.iter().enumerate().map(|(i, choice)| {
                let value = choice.value.clone();
                pages::pill(
                    format!("option-{index}-{i}"),
                    choice.label.clone(),
                    selected == Some(&value),
                    palette,
                    cx.listener(move |s, _, _, cx| {
                        if let Some(slot) = s.explore.browser.options.get_mut(index) {
                            slot.clone_from(&value);
                            if s.explore.browser.mode == Some(Mode::Search) {
                                s.submit_search(cx);
                            } else {
                                s.fetch_feed(false, cx);
                            }
                        }
                    }),
                )
            }))
    }
}

fn pills() -> Div {
    div().flex().flex_wrap().items_center().gap(px(5.))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_isolates_broken_sources_and_resumes_a_remote_favorite() -> anyhow::Result<()> {
        use koma_core::{AppConfig, ChapterId, ComicId, FavoriteComic, ReadingProgress};
        use koma_storage::{AppPaths, ConfigStore, LibraryDb};
        let root = std::env::temp_dir().join(format!("koma-explore-{}", std::process::id()));
        std::fs::create_dir(&root)?;
        let paths = AppPaths::under_root(&root);
        paths.ensure_all()?;
        let db = LibraryDb::open(paths.library_db(), paths.favorite_images_dir())?;
        for name in ["broken", "demo", "disabled"] {
            db.upsert_installed_source(&InstalledSourceRecord {
                id: SourceId(name.into()),
                name: name.into(),
                version: "1".into(),
                script_file: format!("{name}-source.js"),
                source_url: None,
                enabled: name != "disabled",
                added_at_unix: 0,
                sort_order: 0,
            })?;
        }
        std::fs::write(
            paths.sources_dir().join("demo-source.js"),
            r#"class Demo extends ComicSource {
            key="demo"
            name="Demo"
            version="1"
            latest={loadNext:cursor=>({comics:[{id:"book",title:cursor??"First"}],next:cursor?null:"Second"})}
            comic={
                loadInfo:id=>({title:"Book",chapters:{Main:{a:"A"},Extras:{b:"B"}}}),
                loadEp:(id,ep)=>({images:["https://demo/1","https://demo/2"]})
            }
        }"#,
        )?;
        let id = ComicId {
            source_id: SourceId("demo".into()),
            raw_id: "book".into(),
        };
        db.add_favorite_comic(&FavoriteComic {
            summary: ComicSummary {
                id: id.clone(),
                title: "Book".into(),
                subtitle: None,
                tags: vec![],
                cover: None,
            },
            group_name: None,
            added_at_unix: 0,
        })?;
        db.upsert_reading_progress(&ReadingProgress {
            comic_id: id.clone(),
            chapter_id: ChapterId("b".into()),
            page_index: 1,
            scroll_fraction: 0.,
            updated_at_unix: 1,
        })?;
        drop(db);
        gpui_platform::headless().run(move |cx| {
            let store = ConfigStore::new(paths.config_file());
            let shell = cx.new(|cx| AppShell::new(AppConfig::default(), store, &paths, cx));
            shell.update(cx, |s, _| s.history.navigate(Route::Explore));
            cx.spawn(async move |cx| {
                let start = std::time::Instant::now();
                loop {
                    let ready = cx.update(|cx| {
                        let state = &shell.read(cx).explore;
                        state.installed.len() == 3
                            && state.restoring.is_empty()
                            && state.browser.pending.is_none()
                    });
                    if ready {
                        break;
                    }
                    assert!(start.elapsed() < std::time::Duration::from_secs(15));
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(10))
                        .await;
                }
                let page = shell.update(cx, |s, cx| {
                    assert_eq!(s.explore.broken.len(), 1);
                    assert!(s.explore.broken.contains_key(&SourceId("broken".into())));
                    assert_eq!(s.explore.active.as_ref(), Some(&id.source_id));
                    assert_eq!(s.refresh_generation(), Some(0));
                    assert!(s.favorite_comic_ids.contains(&id));
                    assert_eq!(s.favorite_comics[0].summary.id, id);
                    s.fetch_feed(true, cx);
                    s.explore.browser.pending.take()
                });
                if let Some(page) = page {
                    page.await;
                }
                let detail = shell.update(cx, |s, cx| {
                    let sections = s.explore.browser.sections();
                    let titles: Vec<_> = sections[0].1.iter().map(|c| c.title.as_str()).collect();
                    assert_eq!(titles, ["First", "Second"]);
                    s.load_detail(id, OpenTarget::Browse, cx);
                    s.opening.take()
                });
                if let Some(detail) = detail {
                    detail.await;
                }
                if let Some(pages) = shell.update(cx, |s, _| s.opening.take()) {
                    pages.await;
                }
                let pending = shell.update(cx, |s, cx| {
                    assert_eq!(s.chapter_group, 1);
                    assert_eq!(
                        s.reader
                            .as_ref()
                            .map(super::super::reader::ReaderView::mode),
                        Some(s.config.default_reading_mode)
                    );
                    assert!(s.comic_reading_modes.is_empty());
                    let saved = s
                        .reader
                        .as_ref()
                        .map(super::super::reader::ReaderView::progress);
                    assert_eq!(
                        saved.map(|p| (p.chapter_id.0, p.page_index)),
                        Some(("b".to_owned(), 1))
                    );
                    s.take_pending_saves(cx)
                });
                for task in pending.into_iter().flatten() {
                    task.await;
                }
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
        std::fs::remove_dir_all(root)?;
        Ok(())
    }
    #[test]
    fn category_visibility_obeys_both_lists() {
        let mut group = CategoryOptionGroup {
            options: vec![],
            show_when: None,
            not_show_when: None,
        };
        assert!(visible(&group, "A"));
        group.not_show_when = Some(vec!["A".into()]);
        assert!(!visible(&group, "A"));
        assert!(visible(&group, "B"));
        group.show_when = Some(vec!["A".into(), "C".into()]);
        assert!(!visible(&group, "A"));
        assert!(!visible(&group, "B"));
        assert!(visible(&group, "C"));
    }

    #[test]
    fn pagination_accepts_page_or_cursor() {
        let mut p = SourcePageResult {
            items: vec![1],
            page: 1,
            max_page: Some(2),
            next_cursor: None,
        };
        assert!(has_more(&p));
        p.page = 2;
        assert!(!has_more(&p));
        p.next_cursor = Some("token".into());
        assert!(has_more(&p));
        p.max_page = None;
        assert!(has_more(&p));
        p.next_cursor = None;
        assert!(!has_more(&p));
    }
}
