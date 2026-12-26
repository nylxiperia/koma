use koma_core::{ChapterId, ComicId, SidebarTab};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Route {
    #[default]
    Library,
    Favorites,
    History,
    Explore,
    Downloads,
    Settings,
    ComicDetail(ComicId),
    Reader {
        comic_id: ComicId,
        chapter_id: ChapterId,
    },
}

impl Route {
    pub const fn is_sidebar_tab(&self) -> bool {
        matches!(
            self,
            Self::Library
                | Self::Favorites
                | Self::History
                | Self::Explore
                | Self::Downloads
                | Self::Settings
        )
    }

    pub const fn label(&self) -> &'static str {
        match self {
            Self::Library | Self::ComicDetail(_) | Self::Reader { .. } => "本地",
            Self::Favorites => "收藏",
            Self::History => "历史",
            Self::Explore => "探索",
            Self::Downloads => "下载",
            Self::Settings => "设置",
        }
    }
}

pub const fn route_for_tab(tab: SidebarTab) -> Route {
    match tab {
        SidebarTab::Library => Route::Library,
        SidebarTab::Favorites => Route::Favorites,
        SidebarTab::History => Route::History,
        SidebarTab::Explore => Route::Explore,
        SidebarTab::Downloads => Route::Downloads,
        SidebarTab::Settings => Route::Settings,
    }
}

pub const fn tab_for_route(route: &Route) -> SidebarTab {
    match route {
        Route::Favorites => SidebarTab::Favorites,
        Route::History => SidebarTab::History,
        Route::Explore => SidebarTab::Explore,
        Route::Downloads => SidebarTab::Downloads,
        Route::Settings => SidebarTab::Settings,
        Route::Library | Route::ComicDetail(_) | Route::Reader { .. } => SidebarTab::Library,
    }
}

#[derive(Default)]
pub struct NavigationHistory {
    initial_tab: Route,
    current: Route,
    past: Vec<Route>,
    future: Vec<Route>,
}

impl NavigationHistory {
    pub fn starting_at(initial: Route) -> Self {
        let initial_tab = if initial.is_sidebar_tab() {
            initial
        } else {
            Route::Library
        };
        Self {
            current: initial_tab.clone(),
            initial_tab,
            ..Self::default()
        }
    }

    pub fn active_sidebar_route(&self) -> &Route {
        if self.current.is_sidebar_tab() {
            return &self.current;
        }
        self.past
            .iter()
            .rev()
            .find(|route| route.is_sidebar_tab())
            .unwrap_or(&self.initial_tab)
    }

    pub fn current(&self) -> &Route {
        &self.current
    }

    pub fn can_go_back(&self) -> bool {
        !self.past.is_empty()
    }

    pub fn can_go_forward(&self) -> bool {
        !self.future.is_empty()
    }

    pub fn navigate(&mut self, route: Route) {
        if self.current != route {
            self.past.push(std::mem::replace(&mut self.current, route));
            self.future.clear();
        }
    }

    /// Chapter changes stay in the same reader visit.
    pub fn replace_chapter(&mut self, next: ChapterId) -> bool {
        if let Route::Reader { chapter_id, .. } = &mut self.current
            && *chapter_id != next
        {
            *chapter_id = next;
            self.future.clear();
            return true;
        }
        false
    }

    pub fn back(&mut self) {
        if let Some(route) = self.past.pop() {
            self.future
                .push(std::mem::replace(&mut self.current, route));
        }
    }

    pub fn forward(&mut self) {
        if let Some(route) = self.future.pop() {
            self.past.push(std::mem::replace(&mut self.current, route));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{NavigationHistory, Route};

    #[test]
    fn starts_at_library_and_stops_at_both_ends() {
        let mut history = NavigationHistory::default();
        history.back();
        history.forward();
        assert_eq!(history.current(), &Route::Library);
        assert!(!history.can_go_back());
        assert!(!history.can_go_forward());
    }

    #[test]
    fn traverses_all_routes_in_order_in_both_directions() {
        let mut history = NavigationHistory::default();
        let visits = [
            Route::Favorites,
            Route::Explore,
            Route::History,
            Route::Downloads,
            Route::Settings,
        ];
        for route in &visits {
            history.navigate(route.clone());
            assert_eq!(history.current(), route);
            assert!(history.can_go_back());
            assert!(!history.can_go_forward());
        }
        for route in visits.iter().rev() {
            assert_eq!(history.current(), route);
            history.back();
            assert!(history.can_go_forward());
        }
        history.back();
        assert_eq!(history.current(), &Route::Library);
        assert!(!history.can_go_back());
        for route in &visits {
            history.forward();
            assert_eq!(history.current(), route);
            assert!(history.can_go_back());
        }
        history.forward();
        assert_eq!(history.current(), &Route::Settings);
        assert!(!history.can_go_forward());
    }

    #[test]
    fn reselecting_current_route_preserves_forward_history() {
        let mut history = NavigationHistory::default();
        history.navigate(Route::Downloads);
        history.back();
        history.navigate(Route::Library);
        assert!(!history.can_go_back());
        assert!(history.can_go_forward());
        history.forward();
        assert_eq!(history.current(), &Route::Downloads);
    }

    #[test]
    fn branching_discards_only_the_forward_stack() {
        let mut history = NavigationHistory::default();
        history.navigate(Route::Explore);
        history.navigate(Route::Downloads);
        history.navigate(Route::Settings);
        history.back();
        history.back();
        assert!(history.can_go_back() && history.can_go_forward());
        history.navigate(Route::Favorites);
        assert!(!history.can_go_forward());
        history.forward();
        assert_eq!(history.current(), &Route::Favorites);
        history.back();
        assert_eq!(history.current(), &Route::Explore);
        history.back();
        assert_eq!(history.current(), &Route::Library);
    }

    #[test]
    fn revisiting_an_earlier_route_creates_a_new_entry() {
        let mut history = NavigationHistory::default();
        history.navigate(Route::Settings);
        history.navigate(Route::Library);
        history.back();
        assert_eq!(history.current(), &Route::Settings);
        history.back();
        assert_eq!(history.current(), &Route::Library);
        assert!(!history.can_go_back());
    }

    #[test]
    fn chapter_changes_replace_the_reader_and_preserve_the_detail_entry() {
        let mut history = NavigationHistory::default();
        let comic_id = koma_core::ComicId {
            source_id: koma_core::SourceId::local(),
            raw_id: "book".into(),
        };
        let detail = Route::ComicDetail(comic_id.clone());
        let chapter = |id: &str| koma_core::ChapterId(id.into());
        let reader = |id: &str| Route::Reader {
            comic_id: comic_id.clone(),
            chapter_id: chapter(id),
        };
        history.navigate(detail.clone());
        assert!(!history.replace_chapter(chapter("2")));
        history.navigate(reader("1"));
        history.navigate(Route::Settings);
        history.back();
        assert!(history.replace_chapter(chapter("2")));
        assert!(!history.can_go_forward());
        assert!(history.replace_chapter(chapter("3")));
        assert_eq!(history.current(), &reader("3"));
        history.back();
        assert_eq!(history.current(), &detail);
        history.forward();
        assert_eq!(history.current(), &reader("3"));
    }

    #[test]
    fn comic_visits_keep_their_origin_across_history_traversal() {
        let id = koma_core::ComicId {
            source_id: koma_core::SourceId("demo".into()),
            raw_id: "book".into(),
        };
        let mut history = NavigationHistory::starting_at(Route::Explore);
        assert!(!history.can_go_back());
        for origin in [
            Route::Explore,
            Route::Favorites,
            Route::History,
            Route::Downloads,
            Route::Library,
            Route::Settings,
        ] {
            history.navigate(origin.clone());
            history.navigate(Route::ComicDetail(id.clone()));
            assert_eq!(history.active_sidebar_route(), &origin);
            history.navigate(Route::Reader {
                comic_id: id.clone(),
                chapter_id: koma_core::ChapterId("1".into()),
            });
            assert_eq!(history.active_sidebar_route(), &origin);
            history.navigate(Route::Favorites);
            history.back();
            assert_eq!(history.active_sidebar_route(), &origin);
            history.back();
            assert_eq!(history.active_sidebar_route(), &origin);
            history.forward();
            assert_eq!(history.active_sidebar_route(), &origin);
            history.forward();
            assert_eq!(history.active_sidebar_route(), &Route::Favorites);
        }
    }

    #[test]
    fn local_routes_preserve_chapter_and_library_selection() {
        let comic_id = koma_core::ComicId {
            source_id: koma_core::SourceId::local(),
            raw_id: "book".into(),
        };
        let detail = Route::ComicDetail(comic_id.clone());
        let reader = Route::Reader {
            comic_id,
            chapter_id: koma_core::ChapterId("02".into()),
        };
        let mut history = NavigationHistory::default();
        for route in [&detail, &reader] {
            history.navigate(route.clone());
            assert_eq!(history.active_sidebar_route(), &Route::Library);
        }
        history.back();
        assert_eq!(history.current(), &detail);
        history.forward();
        assert_eq!(history.current(), &reader);
        history.back();
        history.back();
        assert_eq!(history.current(), &Route::Library);
        history.navigate(reader);
        history.back();
        assert_eq!(history.current(), &Route::Library);
    }
}
