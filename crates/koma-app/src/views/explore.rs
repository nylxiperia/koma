mod panels;
#[cfg(test)]
mod tests;

use super::{
    AppShell,
    detail::OpenTarget,
    grid::{Grid, card_metrics},
    input::{self, Input},
    pages,
};
use crate::{
    router::Route,
    sources::{SourceInfo, SourceManager},
    theme::{TEXT_CONTROL, ThemePalette},
    ui::{ContextMenu, ContextMenuExt, button, scrollbar},
};
use gpui::{Div, Entity, ScrollHandle, Task, Window, div, prelude::*, px, rems};
use koma_core::{
    CategoryCatalog, CategoryItem, CategoryOptionGroup, ComicSummary, ExploreContent,
    InstalledSourceRecord, OptionChoice, SourceId,
};
pub(super) use panels::SourceSettings;
use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub(super) struct Explore {
    pub(super) installed: Vec<InstalledSourceRecord>,
    pub(super) loaded: HashMap<SourceId, SourceInfo>,
    pub(super) restoring: HashSet<SourceId>,
    pub(super) broken: HashMap<SourceId, String>,
    pub(super) active: Option<SourceId>,
    browser: Browser,
    pub(super) mutation: Option<Task<()>>,
    mutation_gen: u64,
    source_selection_gen: u64,
}

#[derive(Default)]
struct Browser {
    state: BrowseState,
    content: Option<ExploreContent>,
    grids: Vec<Grid>,
    scroll: ScrollHandle,
    pending: Option<Task<()>>,
    started: bool,
}

#[derive(Default)]
enum BrowseState {
    #[default]
    Inactive,
    Discover {
        tab: usize,
    },
    Latest,
    Categories {
        catalog: Option<CategoryCatalog>,
        selected: Option<CategorySelection>,
    },
    Search {
        query: Entity<Input>,
        keyword: String,
        options: Vec<String>,
    },
}

struct CategorySelection {
    item: CategoryItem,
    options: Vec<String>,
}

impl BrowseState {
    fn mode(&self) -> Option<Mode> {
        Some(match self {
            Self::Inactive => return None,
            Self::Discover { .. } => Mode::Discover,
            Self::Latest => Mode::Latest,
            Self::Categories { .. } => Mode::Categories,
            Self::Search { .. } => Mode::Search,
        })
    }

    fn search(text: String, info: Option<&SourceInfo>, cx: &mut Context<AppShell>) -> Self {
        let options = info
            .into_iter()
            .flat_map(|s| &s.search)
            .map(|group| default_option(&group.options))
            .collect();
        Self::Search {
            keyword: text.trim().to_owned(),
            query: Input::new(text, cx),
            options,
        }
    }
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

    pub(super) fn info(&self) -> Option<&SourceInfo> {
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
        Some(match &self.state {
            BrowseState::Discover { tab } => Request::Discover(*tab),
            BrowseState::Latest => Request::Latest,
            BrowseState::Categories { selected: None, .. } => Request::Categories,
            BrowseState::Categories {
                selected: Some(s), ..
            } => Request::Category(s.item.clone(), s.options.clone()),
            BrowseState::Search {
                keyword, options, ..
            } if !keyword.is_empty() => Request::Search(keyword.clone(), options.clone()),
            BrowseState::Inactive | BrowseState::Search { .. } => return None,
        })
    }

    fn reset_results(&mut self) {
        self.pending = None;
        self.content = None;
        self.grids.clear();
        self.scroll.set_offset(gpui::point(px(0.), px(0.)));
    }

    fn accept(&mut self, response: Response, append: bool) {
        match response {
            Response::Categories(next) => {
                if let BrowseState::Categories { catalog, .. } = &mut self.state {
                    *catalog = Some(next);
                }
            }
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
    pub(super) fn source_job<T: Send + 'static>(
        &self,
        cx: &mut Context<Self>,
        work: impl FnOnce(&SourceManager) -> anyhow::Result<T> + Send + 'static,
        apply: impl FnOnce(&mut Self, anyhow::Result<T>, &mut Context<Self>) + 'static,
    ) -> Task<()> {
        self.source_job_after(None, cx, work, apply)
    }

    // Each save owns the previous tail, so shutdown waits for every submission.
    pub(super) fn mutate_source<T: Send + 'static>(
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

    pub(super) fn select_source(&mut self, id: Option<SourceId>, cx: &mut Context<Self>) {
        self.explore.source_selection_gen += 1;
        self.activate_source(id, cx);
    }

    fn activate_source(&mut self, id: Option<SourceId>, cx: &mut Context<Self>) {
        // Startup can select a source while an unrelated settings picker is open.
        if matches!(self.popover, super::shell::ActivePopover::Dropdown(_)) {
            self.close_popovers();
        }
        let active = id.as_ref().map(|source| source.0.clone());
        if (active.is_some() || self.explore.restoring.is_empty())
            && self.config.active_source != active
        {
            self.change_config(cx, |config| config.active_source = active);
        }
        self.explore.active = id;
        self.gallery.reset_remote();
        self.start_favorites(cx);
        let mode = self.explore.info().and_then(|s| modes(s).next());
        if let Some(mode) = mode {
            self.select_mode(mode, cx);
        } else {
            self.explore.browser = Browser::default();
            cx.notify();
        }
    }

    fn select_mode(&mut self, mode: Mode, cx: &mut Context<Self>) {
        let state = match mode {
            Mode::Discover => BrowseState::Discover { tab: 0 },
            Mode::Latest => BrowseState::Latest,
            Mode::Categories => BrowseState::Categories {
                catalog: None,
                selected: None,
            },
            Mode::Search => BrowseState::search(String::new(), self.explore.info(), cx),
        };
        self.show_browser(state, cx);
    }

    fn show_browser(&mut self, state: BrowseState, cx: &mut Context<Self>) {
        self.explore.browser = Browser {
            state,
            ..Browser::default()
        };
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
        self.close_popovers();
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
        cx.notify();
        let Some(request) = browser.request() else {
            return;
        };
        self.explore.browser.pending = Some(self.source_job(
            cx,
            move |manager| request.run(manager, &id, page, cursor),
            move |shell, result, cx| {
                let browser = &mut shell.explore.browser;
                browser.pending = None;
                match result {
                    Ok(response) => browser.accept(response, append),
                    Err(e) => shell.toast.show(format!("加载失败。{e}"), cx),
                }
            },
        ));
    }

    fn submit_search(&mut self, cx: &mut Context<Self>) {
        if let BrowseState::Search { query, keyword, .. } = &mut self.explore.browser.state {
            query.read(cx).text.trim().clone_into(keyword);
            self.fetch_feed(false, cx);
        }
    }

    fn open_category(&mut self, item: CategoryItem, cx: &mut Context<Self>) {
        if item.triggers_search {
            let state = BrowseState::search(target(&item).to_owned(), self.explore.info(), cx);
            self.show_browser(state, cx);
        } else if let BrowseState::Categories {
            catalog: Some(catalog),
            selected,
        } = &mut self.explore.browser.state
        {
            let options = catalog
                .option_groups
                .iter()
                .filter(|g| visible(g, target(&item)))
                .map(|g| default_option(&g.options))
                .collect();
            *selected = Some(CategorySelection { item, options });
            self.fetch_feed(false, cx);
        }
    }

    pub(super) fn escape_explore(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let BrowseState::Search { query, .. } = &self.explore.browser.state {
            query.update(cx, |input, cx| input.set_text(String::new(), cx));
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
            .items_start()
            .overflow_y_scroll()
            .pl(pages::PAGE_PAD_LEFT)
            .pr(pages::PAGE_PAD_RIGHT)
            .pt(pages::PAGE_PAD_TOP)
            .pb(px(20.));
        let mut column = div().flex().flex_none().flex_col().w_full().gap(px(20.));
        if let Some(info) = state.info() {
            column = column.child(self.running_head(info, palette, cx));
            match &browser.state {
                BrowseState::Search { query, options, .. } => {
                    column = column.child(
                        div()
                            .flex()
                            .max_w(px(480.))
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
                    for (i, group) in info.search.iter().enumerate() {
                        column = column.child(Self::options(
                            i,
                            options.get(i),
                            &group.label,
                            &group.options,
                            palette,
                            cx,
                        ));
                    }
                }
                BrowseState::Categories {
                    catalog: Some(catalog),
                    selected,
                } => {
                    column = column.child(self.categories(catalog, selected.as_ref(), palette, cx));
                }
                _ => {}
            }
        } else if !state.loaded.is_empty() {
            column = column.child(pills().child(self.source_picker(palette, cx)));
        }
        if state.loaded.is_empty() && state.restoring.is_empty() {
            column = column.child(pages::empty_sources_cta(palette, cx));
        }
        let (line, height) = card_metrics(self.config.font.base_size_px);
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
                let card = button(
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
                });
                self.comic_card(
                    card,
                    comic.cover.as_ref(),
                    comic.title.clone(),
                    comic.subtitle.clone(),
                    (line, height),
                    palette,
                )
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
        if browser.pending.is_some() {
            column = column.child(
                div()
                    .text_color(palette.muted)
                    .text_size(rems(TEXT_CONTROL))
                    .child("正在加载…"),
            );
        } else if matches!(&browser.content,Some(ExploreContent::Paged(p)) if pages::has_more(p)) {
            column = column.child(div().flex().justify_center().child(pages::pill(
                "more",
                "加载更多",
                false,
                palette,
                cx.listener(|shell, _, _, cx| shell.fetch_feed(true, cx)),
            )));
        }
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(viewport.track_scroll(&browser.scroll).child(column))
            .child(scrollbar("explore-scrollbar", &browser.scroll, palette))
    }

    fn running_head(&self, info: &SourceInfo, palette: ThemePalette, cx: &Context<Self>) -> Div {
        let browser = &self.explore.browser;
        let head = pills()
            .child(self.source_picker(palette, cx))
            .children(modes(info).map(|mode| {
                pages::pill(
                    mode.label(),
                    mode.label(),
                    browser.state.mode() == Some(mode),
                    palette,
                    cx.listener(move |shell, _, _, cx| shell.select_mode(mode, cx)),
                )
            }));
        div()
            .flex()
            .flex_col()
            .gap(pages::HEADER_GAP)
            .child(head)
            .when(
                matches!(browser.state, BrowseState::Discover { .. }) && info.pages.len() > 1,
                |el| {
                    el.child(pills().children(info.pages.iter().map(|page| {
                        let i = page.index;
                        pages::pill(
                            ("page", i),
                            page.title.clone(),
                            matches!(browser.state,BrowseState::Discover {tab} if tab == i),
                            palette,
                            cx.listener(move |shell, _, _, cx| {
                                if let BrowseState::Discover { tab } =
                                    &mut shell.explore.browser.state
                                {
                                    *tab = i;
                                    shell.fetch_feed(false, cx);
                                }
                            }),
                        )
                    })))
                },
            )
    }

    fn categories(
        &self,
        catalog: &CategoryCatalog,
        selection: Option<&CategorySelection>,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Div {
        let mut column = div().flex().flex_col().flex_none().gap(px(18.));
        if let Some(CategorySelection { item, options }) = selection {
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
                            if let BrowseState::Categories { selected, .. } = &mut browser.state {
                                *selected = None;
                            }
                            cx.notify();
                        }),
                    ))
                    .child(pages::heading(self, item.label.clone())),
            );
            for (i, group) in catalog
                .option_groups
                .iter()
                .filter(|g| visible(g, target(item)))
                .enumerate()
            {
                column = column.child(Self::options(
                    i,
                    options.get(i),
                    "",
                    &group.options,
                    palette,
                    cx,
                ));
            }
        } else {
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
                        })),
                    );
            }
        }
        column
    }

    fn options(
        index: usize,
        selected: Option<&String>,
        label: &str,
        choices: &[OptionChoice],
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Div {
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
                        let (BrowseState::Search { options, .. }
                        | BrowseState::Categories {
                            selected: Some(CategorySelection { options, .. }),
                            ..
                        }) = &mut s.explore.browser.state
                        else {
                            return;
                        };
                        if let Some(slot) = options.get_mut(index) {
                            slot.clone_from(&value);
                            if matches!(s.explore.browser.state, BrowseState::Search { .. }) {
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
    pages::header_row()
}
