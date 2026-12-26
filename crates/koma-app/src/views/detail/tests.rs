use super::loader::{destination, explorer_path};
use super::*;
use crate::router::Route;
use koma_core::ReadingProgress;

#[test]
fn long_lists_allow_top_alignment_even_for_the_last_chapter() {
    assert_eq!(chapter_scroll_rows(3, 2), 3);
    assert_eq!(chapter_scroll_rows(24, 14), 24);
    assert_eq!(chapter_scroll_rows(24, 15), 25);
    assert_eq!(chapter_scroll_rows(24, 23), 33);
}

#[test]
fn jump_matches_only_the_first_case_insensitive_title_substring() {
    let chapters = [
        "第 145 话",
        "序章",
        "第 045 话",
        "An EXTRA",
        "Extra II",
        "12",
    ]
    .map(|title| Chapter {
        id: ChapterId(title.into()),
        title: title.into(),
        group: None,
        order: 0,
        page_count: None,
        is_downloaded: false,
    });
    let refs = chapters.each_ref();
    for (query, target) in [
        ("45", Some(0)),
        (" 045 ", Some(2)),
        ("12", Some(5)),
        ("1", Some(0)),
        ("2", Some(5)),
        ("3", None),
        ("999", None),
        ("eXtra", Some(3)),
        ("序", Some(1)),
        ("missing", None),
        (" ", None),
    ] {
        assert_eq!(find_chapter_jump_target(&refs, query), target, "{query}");
    }
    assert_eq!(find_chapter_jump_target(&[], "1"), None);
}

#[test]
fn groups_preserve_first_appearance_and_ungrouped_chapters() {
    let chapter = |name: Option<&str>| Chapter {
        id: ChapterId("1".into()),
        title: String::new(),
        group: name.map(str::to_owned),
        order: 0,
        page_count: None,
        is_downloaded: false,
    };
    let mut chapters = vec![chapter(None), chapter(None)];
    assert_eq!(chapter_groups(&chapters), [None]);
    chapters.extend([
        chapter(Some("默认")),
        chapter(Some("番外")),
        chapter(Some("默认")),
    ]);
    assert_eq!(
        chapter_groups(&chapters),
        [None, Some("默认"), Some("番外")]
    );
    assert_eq!(chapter_groups(&chapters[2..3]), [Some("默认")]);
}

#[test]
fn explicit_destinations_override_progress_and_missing_chapters_fall_back() {
    let id = ComicId {
        source_id: SourceId::local(),
        raw_id: "book".into(),
    };
    let mut detail = ComicDetail {
        summary: ComicSummary {
            id: id.clone(),
            title: "Book".into(),
            subtitle: None,
            cover: None,
            tags: vec![],
        },
        description: None,
        authors: vec![],
        chapters: (0..2)
            .map(|order| Chapter {
                id: ChapterId(order.to_string()),
                title: order.to_string(),
                order,
                page_count: Some(30),
                group: None,
                is_downloaded: true,
            })
            .collect(),
    };
    let first = chapter_route(&id, &detail.chapters[0].id);
    let second = detail.chapters[1].id.clone();
    let progress = ReadingProgress {
        comic_title: None,
        chapter_title: None,
        cover: None,
        total_pages: None,
        comic_id: id.clone(),
        chapter_id: second.clone(),
        page_index: 13,
        scroll_fraction: 0.3,
        updated_at_unix: 1,
    };
    let saved = Some(&progress);
    let contents = (Route::ComicDetail(id.clone()), None);
    assert_eq!(
        destination(&detail, &OpenTarget::Browse, None, false),
        contents
    );
    assert_eq!(
        destination(&detail, &OpenTarget::Detail, saved, false),
        contents
    );
    assert_eq!(
        destination(&detail, &OpenTarget::Browse, saved, false),
        (chapter_route(&id, &second), None)
    );
    assert_eq!(
        destination(&detail, &OpenTarget::FirstChapter, saved, false),
        (first.clone(), Some(0))
    );
    assert_eq!(
        destination(&detail, &OpenTarget::Page(second.clone(), 8), saved, false),
        (chapter_route(&id, &second), Some(8))
    );
    detail.chapters[1].id = ChapterId("replacement".into());
    assert_eq!(
        destination(&detail, &OpenTarget::Browse, saved, false),
        contents
    );
    detail.chapters.truncate(1);
    assert_eq!(
        destination(&detail, &OpenTarget::Browse, saved, false),
        (first, None)
    );
}

#[test]
fn explorer_accepts_canonical_drive_and_network_paths() {
    assert_eq!(explorer_path(r"\\?\D:\漫画\A B.cbz"), r"D:\漫画\A B.cbz");
    assert_eq!(
        explorer_path(r"\\?\UNC\server\share\book"),
        r"\\server\share\book"
    );
    assert_eq!(explorer_path(r"C:\Books"), r"C:\Books");
}

fn assert_scroll(shell: &AppShell, expected: usize) {
    let state = shell.chapter_scroll.0.borrow();
    let Some(scroll) = state.deferred_scroll_to_item else {
        panic!("missing chapter scroll")
    };
    assert_eq!(scroll.item_index, expected);
    assert!(scroll.scroll_strict);
    assert_eq!(scroll.strategy, ScrollStrategy::Top);
}

#[test]
fn headless_detail_restores_progress_across_groups_and_history() -> anyhow::Result<()> {
    use koma_core::AppConfig;
    use koma_storage::{AppPaths, ConfigStore};

    let root = std::env::temp_dir().join(format!("koma-detail-render-{}", std::process::id()));
    std::fs::create_dir_all(&root)?;
    let paths = AppPaths::under_root(&root);
    paths.ensure_all()?;
    let id = ComicId {
        source_id: SourceId("demo".into()),
        raw_id: "book".into(),
    };
    let detail = ComicDetail {
        summary: ComicSummary {
            id: id.clone(),
            title: "Book".into(),
            subtitle: Some("Author".into()),
            cover: None,
            tags: vec!["tag".into()],
        },
        description: Some("Summary".into()),
        authors: vec!["Author".into()],
        chapters: vec![
            Chapter {
                id: ChapterId("ch1".into()),
                title: "Chapter 1".into(),
                group: Some("默认".into()),
                order: 0,
                page_count: Some(12),
                is_downloaded: false,
            },
            Chapter {
                id: ChapterId("ch2".into()),
                title: "Extra 1".into(),
                group: Some("番外".into()),
                order: 1,
                page_count: None,
                is_downloaded: true,
            },
        ],
    };
    let mut detail = detail;
    for i in 2..=25 {
        detail.chapters.push(Chapter {
            id: ChapterId(format!("main-{i}")),
            title: format!("第 {i} 话"),
            ..detail.chapters[0].clone()
        });
    }
    gpui_platform::headless().run(move |cx| {
        let store = ConfigStore::new(paths.config_file());
        let shell = cx.new(|cx| AppShell::new(AppConfig::default(), store, &paths, cx));
        // Headless GPUI cannot create a native window. Build the elements directly
        // so a second hover style on a button actually fails this test.
        shell.update(cx, |s, cx| {
            s.history.navigate(Route::ComicDetail(id.clone()));
            s.reading_progress.insert(
                id.clone(),
                ReadingProgress {
                    comic_title: None,
                    chapter_title: None,
                    cover: None,
                    total_pages: None,
                    comic_id: id.clone(),
                    chapter_id: ChapterId("main-12".into()),
                    page_index: 2,
                    scroll_fraction: 0.,
                    updated_at_unix: 1,
                },
            );
            let palette = ThemePalette::from(s.config.theme);
            s.detail = Some(detail.clone());
            s.restore_chapter_scroll(cx);
            assert_scroll(s, 11);
            let _ = s.detail_content(palette, None, cx);
            let _ = s.chapter_row(11, &detail, &detail.chapters[12], palette, cx);
            s.chapter_input
                .update(cx, |input, cx| input.set_text("5".into(), cx));
            s.jump_to_chapter(None, cx);
            assert_scroll(s, 4);
            assert_eq!(s.highlighted_chapter, Some(ChapterId("main-5".into())));
            s.chapter_group = 1;
            s.restore_chapter_scroll(cx);
            assert_scroll(s, 0);
            assert!(s.highlighted_chapter.is_none());
            assert_eq!(s.last_chapter().map(|c| c.title.as_str()), Some("第 12 话"));
            let _ = s.detail_content(palette, None, cx);
            s.locate_last_chapter(cx);
            assert_eq!(s.chapter_group, 0);
            assert_scroll(s, 11);
            s.history
                .navigate(chapter_route(&id, &ChapterId("main-12".into())));
            s.history.back();
            s.chapter_scroll.scroll_to_item(0, ScrollStrategy::Nearest);
            s.load_route(cx);
            assert_scroll(s, 11);
            let mut local = detail;
            local.summary.id.source_id = SourceId::local();
            s.detail = Some(local);
            let _ = s.detail_content(palette, None, cx);
            s.detail = None;
            s.toast.show("加载失败".into(), cx);
            let _ = s.detail_content(palette, None, cx);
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
