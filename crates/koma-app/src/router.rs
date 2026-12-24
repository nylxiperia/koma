use koma_core::{ChapterId, ComicId};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Route {
    #[default]
    Library,
    FavoriteImages,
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
    pub const fn active_sidebar_route(&self) -> &Self {
        match self {
            Self::ComicDetail(_) | Self::Reader { .. } => &Self::Library,
            other => other,
        }
    }

    pub const fn label(&self) -> &'static str {
        match self {
            Self::Library | Self::ComicDetail(_) | Self::Reader { .. } => "书架",
            Self::FavoriteImages => "收藏图片",
            Self::Explore => "探索",
            Self::Downloads => "下载",
            Self::Settings => "设置",
        }
    }
}

#[derive(Default)]
pub struct NavigationHistory {
    current: Route,
    past: Vec<Route>,
    future: Vec<Route>,
}

impl NavigationHistory {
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
            Route::FavoriteImages,
            Route::Explore,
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
        history.navigate(Route::FavoriteImages);
        assert!(!history.can_go_forward());
        history.forward();
        assert_eq!(history.current(), &Route::FavoriteImages);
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
            assert_eq!(history.current().active_sidebar_route(), &Route::Library);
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
