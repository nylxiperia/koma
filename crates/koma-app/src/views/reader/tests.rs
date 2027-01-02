use super::*;
use super::{
    drawer::{page_from_fraction, page_index},
    hud::{adjacent_chapters, parse_zoom_percent},
    layout::horizontal_turn,
    page_favorite::{
        DisplayedPage, PageFavoriteAction, PageFavoriteOutcome, extension, matches_page,
    },
};
use crate::media::PageReader;
use crate::router::Route;
use gpui::{point, size};
use koma_core::{Chapter, FavoriteImageId};
use koma_storage::{FavoriteImageMeta, LibraryDb, content_hash_hex};

use koma_core::{PageLocation, SourceId};

fn page(index: usize) -> PageRef {
    PageRef {
        index,
        location: PageLocation::LocalFile {
            path: format!("{index}.jpg"),
        },
        width: Some(400),
        height: Some(800),
    }
}

fn reader(count: usize, mode: ReadingMode) -> ReaderView {
    reader_at(count, mode, (0, 0.))
}

fn reader_at(count: usize, mode: ReadingMode, position: (usize, f32)) -> ReaderView {
    ReaderView::new(
        ComicId {
            source_id: SourceId("demo".into()),
            raw_id: "demo".into(),
        },
        ChapterId("volume".into()),
        (0..count).map(page).collect(),
        mode,
        position,
    )
}

#[test]
fn neighbors_follow_source_order_without_crossing_groups() {
    let mut chapters = ["a", "b", "c", "d", "e"].map(|id| Chapter {
        id: ChapterId(id.into()),
        title: id.into(),
        group: None,
        order: 0,
        page_count: None,
    });
    let [first, second, third, fourth, last] = chapters.each_ref().map(|ch| ch.id.clone());
    assert_eq!(adjacent_chapters(&chapters, &first), [None, Some(&second)]);
    assert_eq!(
        adjacent_chapters(&chapters, &third),
        [Some(&second), Some(&fourth)]
    );
    assert_eq!(adjacent_chapters(&chapters, &last), [Some(&fourth), None]);
    chapters[1].group = Some("extra".into());
    chapters[3].group = Some("extra".into());
    assert_eq!(adjacent_chapters(&chapters, &second), [None, Some(&fourth)]);
    assert_eq!(adjacent_chapters(&chapters, &fourth), [Some(&second), None]);
    assert_eq!(
        adjacent_chapters(&chapters, &third),
        [Some(&first), Some(&last)]
    );
    assert_eq!(adjacent_chapters(&chapters[..1], &first), [None, None]);
    assert_eq!(adjacent_chapters(&chapters[..1], &second), [None, None]);
}

#[test]
fn comic_navigation_leaves_the_drawer_at_its_own_scroll_position() {
    let mut reader = reader(100, ReadingMode::VerticalContinuous);
    reader.toggle_drawer();
    reader.thumb_scroll.0.borrow_mut().deferred_scroll_to_item = None;
    reader.command(Command::Last);
    reader.jump_to(22);
    reader.strip = Strip::layout(&reader.pages, 400., false);
    reader.follow_offset(reader.strip.edges[42]);
    assert_eq!(reader.state.current_page(), 42);
    assert!(
        reader
            .thumb_scroll
            .0
            .borrow()
            .deferred_scroll_to_item
            .is_none()
    );
    reader.toggle_drawer();
    reader.toggle_drawer();
    let target = reader.thumb_scroll.0.borrow().deferred_scroll_to_item;
    assert!(target.is_some_and(|item| item.item_index == 42
        && item.strategy == ScrollStrategy::Center
        && item.scroll_strict));
}

#[test]
fn page_input_accepts_positive_numbers_and_clamps_to_last_page() {
    assert_eq!(page_index("1", 24), Some(0));
    assert_eq!(page_index(" 008 ", 24), Some(7));
    assert_eq!(page_index("999", 24), Some(23));
    assert_eq!(page_index("8", 0), None);
    for invalid in ["", "0", " -1", "八", "1.5", "25a"] {
        assert_eq!(page_index(invalid, 24), None);
    }
}

#[test]
fn scrubber_clamps_to_valid_pages_and_rounds_to_nearest() {
    for fraction in [-2., 0., 0.5, 1., 3.] {
        assert_eq!(page_from_fraction(fraction, 0), 0);
        assert_eq!(page_from_fraction(fraction, 1), 0);
    }
    for (fraction, page) in [
        (-1., 0),
        (0., 0),
        (0.24, 0),
        (0.25, 1),
        (0.5, 1),
        (1., 2),
        (1.2, 2),
    ] {
        assert_eq!(page_from_fraction(fraction, 3), page);
    }
}

#[test]
fn paged_click_has_inclusive_dead_middle_in_both_directions() {
    for left in [0., DRAWER_WIDTH] {
        for dir in [ReadingDirection::Ltr, ReadingDirection::Rtl] {
            for x in [300., 450., 600.] {
                assert_eq!(page_turn(left + x, left, 900., dir), None);
            }
            let (prev, next) = if dir == ReadingDirection::Ltr {
                (Command::Previous, Command::Next)
            } else {
                (Command::Next, Command::Previous)
            };
            assert_eq!(page_turn(left + 299., left, 900., dir), Some(prev));
            assert_eq!(page_turn(left + 601., left, 900., dir), Some(next));
        }
    }
}

#[cfg(debug_assertions)]
#[gpui::test]
fn reader_hud_only_renders_available_chapter_buttons(cx: &mut gpui::TestAppContext) {
    use koma_core::{ComicDetail, ComicSummary};
    use koma_storage::{AppPaths, ConfigStore};

    let Ok(root) = tempfile::tempdir() else {
        panic!("temp dir")
    };
    let paths = AppPaths::under_root(root.path());
    let (shell, cx) = cx.add_window_view(|_, cx| {
        let mut shell = AppShell::new(
            koma_core::AppConfig::default(),
            ConfigStore::new(paths.config_file()),
            &paths,
            cx,
        );
        shell.persistence.pending = None;
        shell
    });
    for (count, current, expected) in [
        (3, 0, [false, true]),
        (3, 1, [true, true]),
        (3, 2, [true, false]),
        (1, 0, [false, false]),
    ] {
        shell.update(cx, |s, cx| {
            let id = ComicId {
                source_id: SourceId("demo".into()),
                raw_id: "book".into(),
            };
            let chapter_id = ChapterId(current.to_string());
            s.reader = Some(ReaderView::new(
                id.clone(),
                chapter_id.clone(),
                vec![page(0)],
                ReadingMode::HorizontalPaged,
                (0, 0.),
            ));
            s.history.navigate(Route::Reader {
                comic_id: id.clone(),
                chapter_id,
            });
            s.detail = Some(ComicDetail {
                summary: ComicSummary {
                    id,
                    title: "Book".into(),
                    subtitle: None,
                    cover: None,
                    tags: vec![],
                },
                description: None,
                authors: vec![],
                chapters: (0..count)
                    .map(|order| Chapter {
                        id: ChapterId(order.to_string()),
                        title: order.to_string(),
                        order,
                        group: None,
                        page_count: Some(1),
                    })
                    .collect(),
            });
            assert_eq!(s.reader_neighbors().map(|id| id.is_some()), expected);
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(
            ["上一章", "下一章"].map(|label| cx.debug_bounds(label).is_some()),
            expected
        );
    }
}

#[cfg(debug_assertions)]
#[gpui::test]
fn mode_menu_blocks_reader_shortcuts(cx: &mut gpui::TestAppContext) {
    use koma_storage::{AppPaths, ConfigStore};
    let Ok(root) = tempfile::tempdir() else {
        panic!("temp dir")
    };
    let paths = AppPaths::under_root(root.path());
    let (shell, cx) = cx.add_window_view(|window, cx| {
        let mut shell = AppShell::new(
            koma_core::AppConfig::default(),
            ConfigStore::new(paths.config_file()),
            &paths,
            cx,
        );
        shell.persistence.pending = None;
        let view = reader(5, ReadingMode::HorizontalPaged);
        let page = view.page_id();
        shell.history.navigate(Route::Reader {
            comic_id: page.comic_id,
            chapter_id: page.chapter_id,
        });
        shell.reader = Some(view);
        window.focus(&shell.focus_handle(), cx);
        shell
    });
    let Some(button) = cx.debug_bounds("reading-mode") else {
        panic!("mode trigger")
    };
    cx.simulate_click(button.center(), gpui::Modifiers::none());
    for key in ["right", "space", "=", "-"] {
        cx.simulate_keystrokes(key);
        shell.read_with(cx, |s, _| {
            assert!(matches!(
                s.popover,
                crate::views::shell::ActivePopover::Mode(_)
            ));
            let Some(view) = &s.reader else {
                panic!("reader")
            };
            assert_eq!(view.state.current_page(), 0);
            assert!((view.state.zoom() - 1.).abs() < f32::EPSILON);
        });
    }
    cx.simulate_keystrokes("escape right");
    assert!(shell.read_with(cx, |s, _| {
        s.reader
            .as_ref()
            .is_some_and(|v| v.state.current_page() == 1)
    }));
}

#[test]
fn fractional_rtl_jump_stays_exact_across_renders_resize_and_zoom() {
    let mut view = reader(10, ReadingMode::HorizontalContinuous);
    for page in &mut view.pages {
        page.width = Some(800);
        page.height = Some(1120);
    }
    view.set_direction(ReadingDirection::Rtl);
    view.jump_to(2);
    for (width, height, zoom) in [(1280., 684., 1.), (1024., 717., 1.), (1024., 717., 1.3)] {
        view.command(Command::SetZoom(zoom));
        for _ in 0..5 {
            view.layout_strip(size(width, height), false);
            assert_eq!(view.strip.page_at(view.strip.edges[2] - 0.01), 2);
            view.scroll_strip(view.scroll.offset());
            assert_eq!(view.state.current_page(), 2);
            assert_eq!(view.fraction.to_bits(), 0);
        }
    }
}

#[test]
fn horizontal_rtl_mirrors_offsets_but_preserves_logical_ranges_and_fraction() {
    let mut r = reader(30, ReadingMode::HorizontalContinuous);
    r.set_direction(ReadingDirection::Rtl);
    let view = size(500., 200.);
    assert_eq!(r.layout_strip(view, false), 0..7);
    assert_eq!(r.scroll.offset().x, px(-2500.));
    r.command(horizontal_turn(false, r.direction));
    r.layout_strip(view, false);
    assert_eq!(r.scroll.offset().x, px(-2400.));
    r.scroll_strip(point(px(-1950.), px(0.)));
    assert_eq!(r.state.current_page(), 5);
    assert!((r.fraction - 0.5).abs() < 0.001);
    r.pages[5].width = Some(800);
    assert_eq!(r.layout_strip(view, true), 3..12);
    assert_eq!(r.scroll.offset().x, px(-2000.));
    r.layout_strip(size(600., 200.), false);
    assert_eq!(r.scroll.offset().x, px(-1900.));
    r.jump_to(10);
    r.layout_strip(view, false);
    assert_eq!(r.scroll.offset().x, px(-1500.));
    r.set_direction(ReadingDirection::Ltr);
    r.layout_strip(view, false);
    assert_eq!(r.scroll.offset().x, px(-1100.));
    assert_eq!(r.state.current_page(), 10);
}

#[test]
fn paged_wheel_only_mirrors_the_horizontal_axis() {
    for mode in [ReadingMode::HorizontalPaged, ReadingMode::VerticalPaged] {
        let mut r = reader(4, mode);
        r.set_direction(ReadingDirection::Rtl);
        for (x, y, index) in [(0., -1., 1), (1., 0., 2), (-1., 0., 1), (0., 1., 0)] {
            r.wheel(&ScrollEvent {
                delta: ScrollDelta::Lines(point(x, y)),
                ..ScrollEvent::default()
            });
            assert_eq!(r.state.current_page(), index);
        }
    }
}

#[test]
fn stationary_drawer_reissues_requests_after_pipeline_changes() {
    gpui_platform::headless().run(move |cx| {
        let mut media = crate::media::MediaWindow::new(16, None, None);
        let mut view = reader_at(20, ReadingMode::VerticalContinuous, (1, 0.0));
        view.toggle_drawer();
        let visible = 0..5;
        assert!(view.request_thumbnails(&visible, media.pipeline_gen));
        assert!(!view.request_thumbnails(&visible, media.pipeline_gen));
        media.reset(16, cx);
        assert!(view.request_thumbnails(&visible, media.pipeline_gen));
        media.set_sources(None, None, 32, cx);
        assert!(view.request_thumbnails(&visible, media.pipeline_gen));
        media.invalidate_source(&koma_core::SourceId("demo".into()), cx);
        assert!(view.request_thumbnails(&visible, media.pipeline_gen));
        cx.quit();
    });
}

#[test]
fn drawer_centers_current_page_and_limits_overscan() {
    let mut reader = reader_at(100, ReadingMode::VerticalContinuous, (77, 0.4));
    assert!(!reader.drawer_open);
    reader.toggle_drawer();
    assert!(reader.drawer_open);
    assert!(reader.request_thumbnails(&(0..5), 0));
    assert!(!reader.request_thumbnails(&(0..5), 0));
    assert!(reader.request_thumbnails(&(0..5), 1));
    assert!(!reader.request_thumbnails(&(0..5), 1));
    assert!(reader.request_thumbnails(&(1..6), 1));
    let target = reader.thumb_scroll.0.borrow().deferred_scroll_to_item;
    assert!(target.is_some_and(|item| {
        item.item_index == 77 && item.strategy == ScrollStrategy::Center && item.scroll_strict
    }));
    for (visible, expected) in [
        (0..0, 0..0),
        (0..3, 0..5),
        (75..79, 73..81),
        (98..100, 96..100),
    ] {
        assert_eq!(reader.thumbnail_window(&visible), expected);
    }
    reader.jump_to(96);
    assert_eq!(reader.pending_target, Some(96));
    assert!(reader.fraction.abs() < f32::EPSILON);
    reader.scrubber_dragging = true;
    reader.toggle_drawer();
    assert!(!reader.drawer_open && !reader.scrubber_dragging);
    assert!(reader.requested_thumbs.is_none());
}

#[test]
fn headless_page_menu_targets_the_clicked_page_and_checks_its_hash() -> anyhow::Result<()> {
    use koma_core::AppConfig;
    use koma_storage::{AppPaths, ConfigStore};

    let root = std::env::temp_dir().join(format!("koma-page-menu-{}", std::process::id()));
    let paths = AppPaths::under_root(&root);
    paths.ensure_all()?;
    let path = root.join("target.png");
    image::RgbaImage::new(3, 2).save(&path)?;
    let location = PageLocation::LocalFile {
        path: path.to_string_lossy().into_owned(),
    };
    let mut view = reader(3, ReadingMode::VerticalContinuous);
    view.pages[1].location = location.clone();
    let target = view.page_id_at(1);
    assert_ne!(target, view.page_id());
    gpui_platform::headless().run(move |cx| {
        let store = ConfigStore::new(paths.config_file());
        let shell = cx.new(|cx| AppShell::new(AppConfig::default(), store, &paths, cx));
        cx.spawn(async move |cx| {
            if let Some(startup) = shell.update(cx, |s, _| s.persistence.pending.take()) {
                startup.await;
            }
            let save = shell.update(cx, |s, cx| {
                s.reader = Some(view);
                s.media.mount_local_page(location.clone());
                assert_eq!(s.page_menu(1, Point::default()).labels(), ["收藏此页"]);
                s.update_reader_page(1, PageFavoriteAction::Save, cx);
                s.update_reader_page(1, PageFavoriteAction::Save, cx);
                assert!(s.persistence.saving.contains(&target));
                s.persistence.pending.take()
            });
            if let Some(save) = save {
                save.await;
            }
            let remove = shell.update(cx, |s, cx| {
                assert_eq!(s.favorite_images.len(), 1);
                assert!(matches_page(&s.favorite_images[0], &target));
                assert_eq!(s.page_menu(0, Point::default()).labels(), ["收藏此页"]);
                assert_eq!(s.page_menu(1, Point::default()).labels(), ["取消收藏此页"]);
                let original = s.favorite_images[0].id.clone();
                s.favorite_images[0].id = FavoriteImageId("old-content".into());
                assert!(s.page_favorite_status(&target, &location).0.is_none());
                s.favorite_images[0].id.clone_from(&original);
                assert!(
                    s.reader
                        .as_ref()
                        .is_some_and(|r| r.page_id().index == 0 && r.hint.is_some())
                );
                s.update_reader_page(1, PageFavoriteAction::Remove(original), cx);
                s.persistence.pending.take()
            });
            if let Some(remove) = remove {
                remove.await;
            }
            shell.update(cx, |s, _| assert_eq!(s.favorite_images, []));
            shell.update(cx, AppShell::close_services).await;
            cx.update(|cx| cx.quit());
        })
        .detach();
    });
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn headless_reader_toolbar_and_open_drawer_render_in_every_mode() -> anyhow::Result<()> {
    use koma_core::{AppConfig, ThemeMode};
    use koma_storage::{AppPaths, ConfigStore};

    let root = std::env::temp_dir().join(format!("koma-reader-render-{}", std::process::id()));
    let paths = AppPaths::under_root(&root);
    paths.ensure_all()?;
    gpui_platform::headless().run(move |cx| {
        let store = ConfigStore::new(paths.config_file());
        let shell = cx.new(|cx| AppShell::new(AppConfig::default(), store, &paths, cx));
        shell.update(cx, |shell, cx| {
            for palette in [ThemeMode::Light, ThemeMode::Dark].map(ThemePalette::from) {
                for mode in ReadingMode::ALL {
                    let view = reader_at(24, mode, (7, 0.));
                    assert_eq!(view.page_label(), "08 / 24");
                    shell.reader = Some(view);
                    for menu in crate::views::mode_picker::ModeMenu::STATES {
                        shell.popover = menu;
                        let _ = shell.reader_hud(palette, None, cx);
                    }
                    shell.dismiss_overlays();
                    assert!(!shell.popover.is_open());
                    let Some(view) = &mut shell.reader else {
                        panic!("missing reader")
                    };
                    view.toggle_drawer();
                    view.scrubber_dragging = true;
                    let _ = shell.reader_hud(palette, None, cx);
                    let _ = shell.reader_drawer(palette, false, None, cx);
                    let _ = shell.reader_drawer(palette, true, None, cx);
                    // Windows headless has no native window to drive uniform_list.
                    // Build both selected and unselected rows just as the list does.
                    let Some(view) = &shell.reader else {
                        panic!("missing reader")
                    };
                    let _ = shell.thumbnail(view, 7, palette, cx);
                    let _ = shell.thumbnail(view, 8, palette, cx);
                    view.scrubber_bounds
                        .set(Bounds::new(point(px(18.), px(0.)), size(px(180.), px(24.))));
                    shell.scrub(px(250.), cx);
                    assert_eq!(
                        shell.reader.as_ref().map(ReaderView::page_label).as_deref(),
                        Some("24 / 24")
                    );
                    shell.scrub(px(-10.), cx);
                    assert_eq!(
                        shell.reader.as_ref().map(ReaderView::page_label).as_deref(),
                        Some("01 / 24")
                    );
                }
            }
        });
        cx.spawn(async move |cx| {
            shell.update(cx, AppShell::take_pending_saves).await;
            shell.update(cx, AppShell::close_services).await;
            cx.update(|cx| cx.quit());
        })
        .detach();
    });
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn progress_survives_estimated_dimensions_on_both_axes() {
    let view = size(200., 200.);
    for mode in [
        ReadingMode::HorizontalContinuous,
        ReadingMode::VerticalContinuous,
    ] {
        let mut reader = reader_at(20, mode, (5, 0.375));
        reader.pages[3].width = None;
        reader.pages[5].width = None;
        reader.layout_strip(view, false);
        let saved = reader.progress();
        assert_eq!(saved.page_index, 5);
        assert!((saved.scroll_fraction - 0.375).abs() < f32::EPSILON);
        reader.pages[5].width = Some(800);
        reader.layout_strip(view, true);
        reader.pages[3].width = Some(400);
        reader.layout_strip(view, true);
        let (distance, moved) = if mode == ReadingMode::HorizontalContinuous {
            (-reader.scroll.offset().x, point(px(-650.), px(0.)))
        } else {
            (-reader.scroll.offset().y, point(px(0.), px(-2150.)))
        };
        assert_eq!(distance, px(reader.strip.edges[5] + 75.));
        reader.scroll_strip(moved);
        assert!((reader.progress().scroll_fraction - 0.75).abs() < f32::EPSILON);
        reader.command(Command::Next);
        assert_eq!(reader.progress().page_index, 6);
        assert!(reader.progress().scroll_fraction.abs() < f32::EPSILON);
    }
}

#[test]
fn shorter_chapter_clamps_resume_and_discards_invalid_fraction() {
    let reader = reader_at(4, ReadingMode::VerticalContinuous, (9, 0.5));
    assert_eq!(reader.progress().page_index, 3);
    assert!(reader.progress().scroll_fraction.abs() < f32::EPSILON);
    let reader = reader_at(4, ReadingMode::VerticalContinuous, (1, f32::NAN));
    assert!(reader.progress().scroll_fraction.abs() < f32::EPSILON);
}

#[test]
fn changed_page_preserves_original_favorite_and_removes_only_matching_bytes() -> anyhow::Result<()>
{
    let root =
        std::env::temp_dir().join(format!("koma-page-{}-{}", std::process::id(), timestamp()));
    std::fs::create_dir(&root)?;
    let db = LibraryDb::open(root.join("library.sqlite"), root.join("gallery"))?;
    let path = root.join("page.png");
    let location = PageLocation::LocalFile {
        path: path.to_string_lossy().into_owned(),
    };
    let local = PageReader::default();
    let page = reader(1, ReadingMode::HorizontalPaged).page_id();
    let apply = |action: PageFavoriteAction| {
        action.apply(
            &db,
            &local,
            &location,
            DisplayedPage::default(),
            FavoriteImageMeta {
                source_comic_id: Some(page.comic_id.clone()),
                source_chapter_id: Some(page.chapter_id.clone()),
                source_page_index: Some(page.index),
                ..FavoriteImageMeta::default()
            },
        )
    };

    image::RgbaImage::new(2, 2).save(&path)?;
    let original_bytes = std::fs::read(&path)?;
    let original = FavoriteImageId(content_hash_hex(&original_bytes));
    apply(PageFavoriteAction::Save)?;
    image::RgbaImage::new(3, 2).save(&path)?;
    let current = FavoriteImageId(content_hash_hex(&std::fs::read(&path)?));
    assert!(matches!(
        apply(PageFavoriteAction::Remove(original.clone()))?,
        PageFavoriteOutcome::ContentChanged
    ));
    assert!(matches!(
        apply(PageFavoriteAction::Save)?,
        PageFavoriteOutcome::Saved(image) if image.id == current
    ));
    // Repeated saves must keep the same favorite.
    apply(PageFavoriteAction::Save)?;
    let images = db.list_favorite_images()?;
    assert_eq!(images.len(), 2);
    assert!(images.iter().all(|image| matches_page(image, &page)));
    assert!(images.iter().any(|image| image.id == current));
    assert!(matches!(
        apply(PageFavoriteAction::Remove(current.clone()))?,
        PageFavoriteOutcome::Removed(id) if id == current
    ));
    let remaining = db.list_favorite_images()?;
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].id, original);
    assert_eq!(
        std::fs::read(&remaining[0].local_file_path)?,
        original_bytes
    );
    drop(db);
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn remote_favorites_hash_and_save_the_displayed_bytes_offline() -> anyhow::Result<()> {
    let root = std::env::temp_dir().join(format!("koma-remote-page-{}", std::process::id()));
    let db = LibraryDb::open(root.join("db"), root.join("gallery"))?;
    let location = PageLocation::RemoteUrl {
        source_id: SourceId("demo".into()),
        url: "https://demo/page".into(),
    };
    let mut encoded = std::io::Cursor::new(Vec::new());
    image::RgbaImage::new(3, 2).write_to(&mut encoded, image::ImageFormat::Png)?;
    let bytes = encoded.into_inner();
    let id = FavoriteImageId(content_hash_hex(&bytes));
    // No manager is installed. Any attempt to re-fetch the page fails.
    let apply = |action: PageFavoriteAction| {
        action.apply(
            &db,
            &PageReader::default(),
            &location,
            DisplayedPage {
                dimensions: Some((3, 2)),
                content_id: Some(&id),
                source_bytes: Some(&bytes),
            },
            FavoriteImageMeta {
                source_comic_id: Some(ComicId {
                    source_id: SourceId("demo".into()),
                    raw_id: "book".into(),
                }),
                source_chapter_id: Some(ChapterId("chapter".into())),
                ..FavoriteImageMeta::default()
            },
        )
    };
    apply(PageFavoriteAction::Save)?;
    let saved = db.list_favorite_images()?.remove(0);
    assert_eq!(saved.id, id);
    assert_eq!(std::fs::read(saved.local_file_path)?, bytes);
    assert!(
        matches!(apply(PageFavoriteAction::Remove(id.clone()))?, PageFavoriteOutcome::Removed(removed) if removed == id)
    );
    assert_eq!(db.list_favorite_images()?, []);
    drop(db);
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn rendered_local_page_save_verifies_content_hash_and_rejects_modified_file() -> anyhow::Result<()>
{
    let root = tempfile::tempdir()?;
    let db = LibraryDb::open(
        root.path().join("library.sqlite"),
        root.path().join("gallery"),
    )?;
    let path = root.path().join("local_page.png");
    let location = PageLocation::LocalFile {
        path: path.to_string_lossy().into_owned(),
    };
    let local = PageReader::default();
    let page = reader(1, ReadingMode::HorizontalPaged).page_id();
    let meta = || FavoriteImageMeta {
        source_comic_id: Some(page.comic_id.clone()),
        source_chapter_id: Some(page.chapter_id.clone()),
        source_page_index: Some(page.index),
        ..FavoriteImageMeta::default()
    };

    image::RgbaImage::new(2, 2).save(&path)?;
    let rendered_id = FavoriteImageId(content_hash_hex(&std::fs::read(&path)?));

    // Mutate the file on disk after rendering (different dimensions and content).
    image::RgbaImage::new(5, 3).save(&path)?;
    let updated_id = FavoriteImageId(content_hash_hex(&std::fs::read(&path)?));
    assert_ne!(rendered_id, updated_id);

    // Saving with the stale rendered content_id must be rejected without writing stale dimensions.
    let stale_outcome = PageFavoriteAction::Save.apply(
        &db,
        &local,
        &location,
        DisplayedPage {
            dimensions: Some((2, 2)),
            content_id: Some(&rendered_id),
            source_bytes: None,
        },
        meta(),
    )?;
    assert!(matches!(stale_outcome, PageFavoriteOutcome::ContentChanged));
    assert_eq!(db.list_favorite_images()?, []);

    // Once reloaded with matching content_id and dimensions, save succeeds.
    let fresh_outcome = PageFavoriteAction::Save.apply(
        &db,
        &local,
        &location,
        DisplayedPage {
            dimensions: Some((5, 3)),
            content_id: Some(&updated_id),
            source_bytes: None,
        },
        meta(),
    )?;
    let PageFavoriteOutcome::Saved(saved) = fresh_outcome else {
        anyhow::bail!("expected matching local page to be saved");
    };
    assert_eq!(saved.id, updated_id);
    assert_eq!((saved.width, saved.height), (5, 3));
    Ok(())
}

#[test]
fn headless_rendered_local_page_save_rejects_file_modified_after_render() -> anyhow::Result<()> {
    use koma_core::AppConfig;
    use koma_storage::{AppPaths, ConfigStore};

    let root = tempfile::tempdir()?;
    let paths = AppPaths::under_root(root.path());
    paths.ensure_all()?;
    let path = root.path().join("target.png");
    image::RgbaImage::new(3, 2).save(&path)?;
    let location = PageLocation::LocalFile {
        path: path.to_string_lossy().into_owned(),
    };
    let mut view = reader(2, ReadingMode::VerticalContinuous);
    view.pages[1].location = location.clone();

    let paths_for_ui = paths.clone();
    gpui_platform::headless().run(move |cx| {
        let store = ConfigStore::new(paths_for_ui.config_file());
        let shell = cx.new(|cx| AppShell::new(AppConfig::default(), store, &paths_for_ui, cx));
        cx.spawn(async move |cx| {
            if let Some(startup) = shell.update(cx, |s, _| s.persistence.pending.take()) {
                startup.await;
            }
            let save = shell.update(cx, |s, cx| {
                s.reader = Some(view);
                s.media.mount_local_page(location.clone());
                // Overwrite the image file on disk after the reader rendered it.
                assert!(image::RgbaImage::new(7, 4).save(&path).is_ok());
                s.update_reader_page(1, PageFavoriteAction::Save, cx);
                s.persistence.pending.take()
            });
            if let Some(save) = save {
                save.await;
            }
            shell.update(cx, |s, _| {
                assert_eq!(s.favorite_images, []);
                assert_eq!(
                    s.reader
                        .as_ref()
                        .and_then(|r| r.hint.as_ref().map(|(text, _)| *text)),
                    Some("图片文件已变动，请重新加载页面后再收藏。")
                );
            });
            shell.update(cx, AppShell::close_services).await;
            cx.update(|cx| cx.quit());
        })
        .detach();
    });

    let db = LibraryDb::open(paths.library_db(), paths.favorite_images_dir())?;
    assert_eq!(db.list_favorite_images()?, []);
    Ok(())
}

#[test]
fn local_file_image_uses_path_extension() {
    assert_eq!(
        extension(&PageLocation::LocalFile {
            path: "02/001.WebP".into(),
        }),
        Some("WebP")
    );
    assert_eq!(
        extension(&PageLocation::RemoteUrl {
            source_id: SourceId("demo".into()),
            url: "https://example.invalid/001.png".into(),
        }),
        None
    );
}

#[test]
fn paged_zoom_anchors_current_page_for_horizontal_centering() {
    let mut paged = reader(3, ReadingMode::HorizontalPaged);
    paged.pending_target = None;
    paged.command(Command::In);
    assert_eq!(paged.pending_target, Some(0));

    let mut continuous = reader(3, ReadingMode::VerticalContinuous);
    continuous.pending_target = None;
    continuous.command(Command::In);
    assert_eq!(continuous.pending_target, None);
}

#[test]
fn mode_changes_keep_the_selected_page() {
    let mut reader = reader(150, ReadingMode::HorizontalPaged);
    reader.command(Command::Last);
    for mode in ReadingMode::ALL {
        reader.set_mode(mode);
        assert_eq!(reader.state.current_page(), 149);
        assert_eq!(reader.pending_target, Some(149));
    }
    reader.command(Command::First);
    assert_eq!(reader.state.current_page(), 0);
}

#[test]
fn remaps_fractional_scroll_when_dimensions_arrive_or_zoom_changes() {
    let mut pages = [page(0), page(1), page(2)];
    let original = Strip::layout(&pages, 100., false);
    assert_eq!(original.page_at(199.), 0);
    assert_eq!(original.page_at(200.), 1);
    assert_eq!(original.page_at(600.), 2);
    pages[0].height = Some(400);
    let new = Strip::layout(&pages, 200., false);
    assert!((original.remap(&new, 250.) - 300.).abs() < 0.001);
    let horizontal = Strip::layout(&pages, 200., true);
    assert_eq!(horizontal.page_at(299.), 1);
    assert_eq!(horizontal.page_at(300.), 2);
    assert!((horizontal.total() - 400.).abs() < 0.001);
}

#[test]
fn mounts_all_intersecting_pages_plus_two_on_either_side() {
    let pages = (0..150).map(page).collect::<Vec<_>>();
    let strip = Strip::layout(&pages, 140., true);
    assert_eq!(strip.window(0., 1120.), 0..18);
    assert_eq!(strip.window(700., 1120.), 8..28);
    assert_eq!(strip.window(701., 1120.), 8..29);
    assert_eq!(strip.window(0., strip.total()), 0..150);
}

#[test]
fn last_page_stays_aligned_when_landscape_dimensions_arrive() {
    let mut reader = reader(3, ReadingMode::HorizontalContinuous);
    let view = size(1120., 700.);
    reader.pages[1].width = None;
    reader.pages[2].width = None;
    reader.command(Command::Last);
    reader.layout_strip(view, false);
    assert_eq!(reader.pending_target, Some(2));
    assert!(-reader.scroll.offset().x < px(reader.strip.edges[2]));
    reader.pages[2].width = Some(1600);
    reader.layout_strip(view, true);
    assert_eq!(-reader.scroll.offset().x, px(850.));
    assert_eq!(reader.pending_target, Some(2));
    reader.pages[1].width = Some(1200);
    reader.layout_strip(view, true);
    assert_eq!(-reader.scroll.offset().x, px(1400.));
    assert_eq!(reader.pending_target, None);
}

#[test]
fn manual_scroll_cancels_pending_jump_and_keys_follow_the_leading_edge() {
    let mut reader = reader(30, ReadingMode::HorizontalContinuous);
    reader.pages[29].height = None;
    let view = size(1000., 200.);
    reader.command(Command::Last);
    reader.layout_strip(view, false);
    assert_eq!(reader.pending_target, Some(29));
    for (command, expected) in [(Command::Previous, 400.), (Command::Next, 600.)] {
        reader.scroll_strip(point(px(-550.), px(0.)));
        assert_eq!(reader.pending_target, None);
        assert_eq!(reader.state.current_page(), 5);
        reader.command(command);
        reader.layout_strip(view, false);
        assert_eq!(-reader.scroll.offset().x, px(expected));
    }
}

#[test]
fn previous_after_resize_follows_the_new_leading_edge() {
    let mut reader = reader(30, ReadingMode::HorizontalContinuous);
    reader.command(Command::Last);
    reader.layout_strip(size(1000., 200.), false);
    assert_eq!(-reader.scroll.offset().x, px(2000.));
    let smaller = size(500., 200.);
    reader.layout_strip(smaller, false);
    reader.command(Command::Previous);
    reader.layout_strip(smaller, false);
    assert_eq!(-reader.scroll.offset().x, px(1900.));
}

#[test]
fn precision_scroll_accumulates_turns_and_resets_on_reversal_or_jump() {
    let mut reader = reader(6, ReadingMode::VerticalPaged);
    let pixels = |dy| ScrollEvent {
        delta: ScrollDelta::Pixels(point(px(0.), px(dy))),
        ..ScrollEvent::default()
    };
    for _ in 0..5 {
        reader.wheel(&pixels(-8.));
        assert_eq!(reader.state.current_page(), 0);
    }
    reader.wheel(&pixels(-8.));
    assert_eq!(reader.state.current_page(), 1);
    reader.wheel(&pixels(-40.));
    reader.wheel(&pixels(16.));
    reader.wheel(&pixels(-8.));
    assert_eq!(reader.state.current_page(), 1);
    reader.command(Command::Next);
    reader.wheel(&pixels(-40.));
    assert_eq!(reader.state.current_page(), 2);
    reader.wheel(&pixels(-180.));
    reader.wheel(&pixels(-1.));
    assert_eq!(reader.state.current_page(), 3);
    reader.wheel(&ScrollEvent {
        delta: ScrollDelta::Lines(point(0., 1.)),
        ..ScrollEvent::default()
    });
    assert_eq!(reader.state.current_page(), 2);
}

#[test]
fn zoom_percent_parses_clamps_and_rejects_invalid_values() {
    assert_eq!(parse_zoom_percent("125"), Some(1.25));
    assert_eq!(parse_zoom_percent(" 75% "), Some(0.75));
    assert_eq!(parse_zoom_percent("10"), Some(ReaderState::MIN_ZOOM));
    assert_eq!(parse_zoom_percent("900%"), Some(ReaderState::MAX_ZOOM));
    assert_eq!(parse_zoom_percent("0"), None);
    assert_eq!(parse_zoom_percent("-50"), None);
    assert_eq!(parse_zoom_percent("abc"), None);
}

#[test]
fn fit_preserves_aspect_before_zoom() {
    let viewport = size(1000., 600.);
    assert_eq!(fitted(viewport, 0.5, 1.), size(300., 600.));
    assert_eq!(fitted(viewport, 2., 1.5), size(1500., 750.));
}

#[test]
fn horizontal_shortcuts_follow_direction_and_vertical_keys_follow_axis() {
    for mode in ReadingMode::ALL {
        assert_eq!(
            shortcut("left", mode, ReadingDirection::Rtl),
            Some(Command::Next)
        );
        assert_eq!(
            shortcut("right", mode, ReadingDirection::Rtl),
            Some(Command::Previous)
        );
        let vertical = mode != ReadingMode::HorizontalContinuous;
        for key in ["left", "a"] {
            assert_eq!(
                shortcut(key, mode, ReadingDirection::Ltr),
                Some(Command::Previous)
            );
        }
        for key in ["right", "d"] {
            assert_eq!(
                shortcut(key, mode, ReadingDirection::Ltr),
                Some(Command::Next)
            );
        }
        for key in ["up", "w", "pageup"] {
            assert_eq!(
                shortcut(key, mode, ReadingDirection::Ltr),
                vertical.then_some(Command::Previous)
            );
        }
        for key in ["down", "s", "pagedown"] {
            assert_eq!(
                shortcut(key, mode, ReadingDirection::Ltr),
                vertical.then_some(Command::Next)
            );
        }
        assert_eq!(
            shortcut("space", mode, ReadingDirection::Ltr),
            Some(Command::Next)
        );
        assert_eq!(shortcut("h", mode, ReadingDirection::Ltr), None);
        assert_eq!(
            shortcut("=", mode, ReadingDirection::Ltr),
            Some(Command::In)
        );
        assert_eq!(
            shortcut("0", mode, ReadingDirection::Ltr),
            Some(Command::Reset)
        );
    }
}

#[gpui::test]
fn escape_from_reader_fields_keeps_drawer_and_dropdown_blocks_shortcuts(
    cx: &mut gpui::TestAppContext,
) {
    use crate::views::{dropdown::DropdownKind, shell::ActivePopover};
    use koma_storage::{AppPaths, ConfigStore};
    let Ok(root) = tempfile::tempdir() else {
        panic!("temp directory")
    };
    let paths = AppPaths::under_root(root.path());
    let (shell, cx) = cx.add_window_view(|window, cx| {
        let mut s = AppShell::new(
            koma_core::AppConfig::default(),
            ConfigStore::new(paths.config_file()),
            &paths,
            cx,
        );
        s.persistence.pending = None;
        let mut view = reader(5, ReadingMode::HorizontalPaged);
        view.toggle_drawer();
        let page = view.page_id();
        s.history.navigate(Route::Reader {
            comic_id: page.comic_id,
            chapter_id: page.chapter_id,
        });
        s.reader = Some(view);
        window.focus(&s.focus_handle(), cx);
        s
    });
    let fields = shell.read_with(cx, |s, _| [s.page_input.clone(), s.zoom_input.clone()]);
    for field in fields {
        cx.update(|window, cx| {
            field.update(cx, |input, cx| {
                input.focus_and_select_all(window, cx);
                input.replace(None, "42", false, None, cx);
            });
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("escape");
        cx.update(|window, cx| {
            assert!(!field.read(cx).is_focused(window));
            assert_eq!(field.read(cx).text, "42");
            assert!(
                shell
                    .read(cx)
                    .reader
                    .as_ref()
                    .is_some_and(|v| v.drawer_open)
            );
        });
    }
    cx.simulate_keystrokes("escape");
    shell.update(cx, |s, cx| {
        assert!(s.reader.as_ref().is_some_and(|v| !v.drawer_open));
        s.popover = ActivePopover::Dropdown(DropdownKind::Style);
        cx.notify();
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("tab right space escape");
    shell.read_with(cx, |s, _| {
        assert!(!s.popover.is_open());
        assert!(
            s.reader
                .as_ref()
                .is_some_and(|v| v.state.current_page() == 0)
        );
    });
}
