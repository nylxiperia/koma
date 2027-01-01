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
        comic_title: None,
        chapter_title: None,
        cover: None,
        total_pages: None,
        comic_id: id.clone(),
        chapter_id: ChapterId("b".into()),
        page_index: 1,
        scroll_fraction: 0.,
        updated_at_unix: 1,
    })?;
    drop(db);
    gpui_platform::headless().run(move |cx| {
        let store = ConfigStore::new(paths.config_file());
        let config = AppConfig {
            last_tab: koma_core::SidebarTab::Explore,
            active_source: Some("broken".into()),
            ..AppConfig::default()
        };
        let shell = cx.new(|cx| AppShell::new(config, store, &paths, cx));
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
                assert_eq!(s.config.active_source.as_deref(), Some("demo"));
                assert_eq!(s.refresh_generation(), Some(0));
                assert!(!s.gallery.has_remote_favorite(&id));
                assert_eq!(s.favorite_state(&id), Some(true));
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
                s.open.take_task()
            });
            if let Some(detail) = detail {
                detail.await;
            }
            if let Some(pages) = shell.update(cx, |s, _| s.open.take_task()) {
                pages.await;
            }
            let pending = shell.update(cx, |s, cx| {
                assert_eq!(s.history.active_sidebar_route(), &Route::Explore);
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
            pending.await;
            cx.update(|cx| cx.quit());
        })
        .detach();
    });
    let paths = AppPaths::under_root(&root);
    assert_eq!(
        ConfigStore::new(paths.config_file())
            .load()?
            .active_source
            .as_deref(),
        Some("demo")
    );
    let row = LibraryDb::open(paths.library_db(), paths.favorite_images_dir())?
        .list_all_reading_progress()?
        .remove(0);
    assert_eq!(row.comic_title.as_deref(), Some("Book"));
    assert_eq!(row.chapter_title.as_deref(), Some("B"));
    assert_eq!(row.total_pages, Some(2));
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
    let mut p = koma_core::SourcePageResult {
        items: vec![1],
        page: 1,
        max_page: Some(2),
        next_cursor: None,
    };
    assert!(pages::has_more(&p));
    p.page = 2;
    assert!(!pages::has_more(&p));
    p.next_cursor = Some("token".into());
    assert!(pages::has_more(&p));
    p.max_page = None;
    assert!(pages::has_more(&p));
    p.next_cursor = None;
    assert!(!pages::has_more(&p));
}

#[gpui::test]
fn category_search_escape_defocuses_before_clearing_the_same_input(cx: &mut gpui::TestAppContext) {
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
        window.focus(&s.focus_handle(), cx);
        let id = SourceId("demo".into());
        let mut info = crate::views::test_source(&id);
        info.descriptor.capabilities.search = true;
        s.explore.loaded.insert(id.clone(), info);
        s.explore.active = Some(id);
        s.history.navigate(Route::Explore);
        s.open_category(
            CategoryItem {
                label: "标签".into(),
                target: Some("原词".into()),
                attributes: None,
                param: None,
                triggers_search: true,
            },
            cx,
        );
        s
    });
    let field = shell.read_with(cx, |s, _| {
        let BrowseState::Search { query, keyword, .. } = &s.explore.browser.state else {
            panic!("search")
        };
        assert_eq!(keyword, "原词");
        query.clone()
    });
    cx.update(|window, cx| field.update(cx, |input, cx| input.focus_and_select_all(window, cx)));
    cx.run_until_parked();
    cx.simulate_input("新词");
    cx.simulate_keystrokes("escape");
    cx.update(|window,cx| {
        assert_eq!(field.read(cx).text,"新词");
        assert!(!field.read(cx).is_focused(window));
        assert!(matches!(&shell.read(cx).explore.browser.state,BrowseState::Search {query,keyword,..} if *query==field && keyword=="原词"));
    });
    cx.simulate_keystrokes("escape");
    shell.read_with(cx,|s,cx|{
        assert!(matches!(&s.explore.browser.state,BrowseState::Search {query,keyword,..} if *query==field && keyword.is_empty()));
        assert_eq!(field.read(cx).text, "");
    });
}
