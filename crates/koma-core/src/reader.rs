use crate::config::ReadingMode;
use crate::error::{CoreError, CoreResult};
use crate::model::{ChapterId, ComicId};

/// Immutable snapshot of reader navigation state suitable for UI rendering or persistence.
#[derive(Debug, Clone, PartialEq)]
pub struct ReaderSnapshot {
    pub comic_id: ComicId,
    pub chapter_id: ChapterId,
    pub current_page: usize,
    pub total_pages: usize,
    pub mode: ReadingMode,
    pub zoom: f32,
    pub hud_visible: bool,
}

/// Pure, UI-independent state machine for the comic reader.
#[derive(Debug, Clone, PartialEq)]
pub struct ReaderState {
    comic_id: ComicId,
    chapter_id: ChapterId,
    current_page: usize,
    total_pages: usize,
    mode: ReadingMode,
    zoom: f32,
    hud_visible: bool,
}

impl ReaderState {
    pub const MIN_ZOOM: f32 = 0.25;
    pub const MAX_ZOOM: f32 = 4.0;
    pub const ZOOM_STEP: f32 = 0.15;

    pub fn new(
        comic_id: ComicId,
        chapter_id: ChapterId,
        total_pages: usize,
        initial_page: usize,
        mode: ReadingMode,
    ) -> Self {
        let clamped_page = if total_pages == 0 {
            0
        } else {
            initial_page.min(total_pages - 1)
        };
        Self {
            comic_id,
            chapter_id,
            current_page: clamped_page,
            total_pages,
            mode,
            zoom: 1.0,
            hud_visible: true,
        }
    }

    pub fn snapshot(&self) -> ReaderSnapshot {
        ReaderSnapshot {
            comic_id: self.comic_id.clone(),
            chapter_id: self.chapter_id.clone(),
            current_page: self.current_page,
            total_pages: self.total_pages,
            mode: self.mode,
            zoom: self.zoom,
            hud_visible: self.hud_visible,
        }
    }

    pub const fn current_page(&self) -> usize {
        self.current_page
    }

    pub const fn total_pages(&self) -> usize {
        self.total_pages
    }

    pub const fn mode(&self) -> ReadingMode {
        self.mode
    }

    pub const fn zoom(&self) -> f32 {
        self.zoom
    }

    pub const fn hud_visible(&self) -> bool {
        self.hud_visible
    }

    /// Advances by one page. Returns `true` if the page changed.
    pub fn next_page(&mut self) -> bool {
        if self.total_pages == 0 || self.current_page + 1 >= self.total_pages {
            return false;
        }
        self.current_page += 1;
        true
    }

    /// Moves back by one page. Returns `true` if the page changed.
    pub fn prev_page(&mut self) -> bool {
        if self.current_page == 0 {
            return false;
        }
        self.current_page -= 1;
        true
    }

    pub fn jump_to(&mut self, index: usize) -> CoreResult<()> {
        if index >= self.total_pages {
            return Err(CoreError::PageOutOfBounds {
                index,
                total: self.total_pages,
            });
        }
        self.current_page = index;
        Ok(())
    }

    pub fn set_mode(&mut self, mode: ReadingMode) {
        self.mode = mode;
    }

    pub fn set_zoom(&mut self, zoom: f32) {
        if zoom.is_finite() {
            self.zoom = zoom.clamp(Self::MIN_ZOOM, Self::MAX_ZOOM);
        }
    }

    pub fn zoom_in(&mut self) {
        self.set_zoom(self.zoom + Self::ZOOM_STEP);
    }

    pub fn zoom_out(&mut self) {
        self.set_zoom(self.zoom - Self::ZOOM_STEP);
    }

    pub fn reset_zoom(&mut self) {
        self.zoom = 1.0;
    }

    pub fn toggle_hud(&mut self) {
        self.hud_visible = !self.hud_visible;
    }

    /// Computes page indices to keep decoded in memory, ordered by priority:
    /// current page first, then forward pages (`1..=ahead`), then backward (`1..=behind`).
    pub fn prefetch_window(&self, behind: usize, ahead: usize) -> Vec<usize> {
        if self.total_pages == 0 {
            return Vec::new();
        }
        let mut pages = Vec::with_capacity(1 + behind + ahead);
        pages.push(self.current_page);

        for offset in 1..=ahead {
            let idx = self.current_page.saturating_add(offset);
            if idx < self.total_pages {
                pages.push(idx);
            }
        }
        for offset in 1..=behind {
            if let Some(idx) = self.current_page.checked_sub(offset) {
                pages.push(idx);
            }
        }
        pages
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::SourceId;

    fn sample_state(total: usize, initial: usize) -> ReaderState {
        ReaderState::new(
            ComicId {
                source_id: SourceId::local(),
                raw_id: "demo".to_owned(),
            },
            ChapterId("ch-1".to_owned()),
            total,
            initial,
            ReadingMode::HorizontalPaged,
        )
    }

    #[test]
    fn clamps_initial_and_navigates_safely() {
        let mut st = sample_state(5, 99);
        assert_eq!(st.current_page(), 4);
        assert!(!st.next_page());
        assert!(st.prev_page());
        assert_eq!(st.current_page(), 3);
        assert!(st.jump_to(0).is_ok());
        assert!(!st.prev_page());
        assert_eq!(
            st.jump_to(5),
            Err(CoreError::PageOutOfBounds { index: 5, total: 5 })
        );
    }

    #[test]
    fn prefetch_window_prioritizes_current_then_ahead_then_behind() {
        let st = sample_state(10, 2);
        assert_eq!(st.prefetch_window(2, 3), vec![2, 3, 4, 5, 1, 0]);
    }

    #[test]
    fn empty_chapter_is_safe() {
        let mut st = sample_state(0, 0);
        assert!(!st.next_page());
        assert!(!st.prev_page());
        assert_eq!(st.prefetch_window(2, 4), Vec::<usize>::new());
    }

    #[test]
    fn zoom_clamps_and_ignores_nan() {
        let mut st = sample_state(3, 0);
        st.set_zoom(f32::NAN);
        assert!((st.zoom() - 1.0).abs() < f32::EPSILON);
        st.set_zoom(100.0);
        assert!((st.zoom() - ReaderState::MAX_ZOOM).abs() < f32::EPSILON);
        st.reset_zoom();
        assert!((st.zoom() - 1.0).abs() < f32::EPSILON);
    }
}
