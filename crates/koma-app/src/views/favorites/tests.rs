use super::remote::is_transient_503;
use super::*;
use crate::views::dialogs::Dialog;
use koma_core::FavoriteImageId;

use koma_core::{ChapterId, ComicId, SourceId};

#[test]
fn shared_source_switch_and_cloud_folder_workflow() -> anyhow::Result<()> {
    use crate::sources::Change;
    use koma_storage::{AppPaths, ConfigStore};
    let dir = tempfile::tempdir()?;
    let paths = AppPaths::under_root(dir.path());
    paths.ensure_all()?;
    let mut scripts = Vec::new();
    for source in ["alpha", "beta"] {
        let path = dir.path().join(format!("{source}.js"));
        let script = r#"class Demo extends ComicSource {
                key="SOURCE"
                name="SOURCE"
                version="1"
                latest={loadNext:()=>({comics:[]})}
                favorites={
                    multiFolder:true,
                    loadFolders:id=>({folders:this.loadData("folders")??{},
                        favorited:id==="existing"?["first","second"]:[]}),
                    addFolder:name=>this.saveData("folders",{...this.loadData("folders"),[name]:name}),
                    deleteFolder:id=>{let folders=this.loadData("folders");delete folders[id];this.saveData("folders",folders)},
                    addOrDelFavorite:(id,folder,add)=>{
                        if (id==="existing") {
                            if (add || folder==="second") throw "blocked";
                            return;
                        }
                        this.saveData("books_"+folder,add?[{id,title:"Demo"}]:[]);
                    },
                    loadComics:(page,folder)=>({comics:this.loadData("books_"+folder)??[],maxPage:1})
                }
            }"#;
        std::fs::write(&path, script.replace("SOURCE", source))?;
        scripts.push(path);
    }
    gpui_platform::headless().run(move |cx| {
        let store = ConfigStore::new(paths.config_file());
        let shell = cx.new(|cx| AppShell::new(koma_core::AppConfig::default(), store, &paths, cx));
        cx.spawn(async move |cx| {
            if let Some(job) = shell.update(cx, |s, _| s.persistence.pending.take()) {
                job.await;
            }
            for script in scripts {
                if let Some(job) = shell.update(cx, |s, cx| {
                    s.change_source(Change::Import(script), cx);
                    s.explore.mutation.take()
                }) {
                    job.await;
                }
            }
            let alpha = SourceId("alpha".into());
            let beta = SourceId("beta".into());
            let mut book = ComicSummary {
                id: ComicId {
                    source_id: alpha.clone(),
                    raw_id: "one".into(),
                },
                title: "Demo".into(),
                subtitle: None,
                tags: vec![],
                cover: None,
            };
            shell.update(cx, |s, cx| {
                assert_eq!(s.explore.loaded.len(), 2, "{:?}", s.toast.message);
                s.history.navigate(Route::Explore);
                s.select_source(Some(alpha.clone()), cx);
                assert!(matches!(s.gallery.remote, RemoteSyncState::Idle));
                s.history.navigate(Route::Favorites);
                s.start_favorites(cx);
                assert!(!matches!(s.gallery.remote, RemoteSyncState::Idle));
                assert!(s.can_refresh_favorites());
                assert_eq!(s.refresh_generation(), None);
                s.select_source(Some(beta.clone()), cx);
                assert_eq!(s.explore.info().map(|i| &i.descriptor.id), Some(&beta));
                assert!(s.gallery.remote.busy());
                s.history.navigate(Route::Explore);
                s.select_source(Some(alpha.clone()), cx);
                assert!(!s.gallery.remote.busy());
                s.toggle_remote_favorite(&book, cx);
            });
            if let Some(job) = shell.update(cx, |s, _| s.explore.mutation.take()) {
                job.await;
            }
            shell.update(cx, |s, cx| {
                let Some(Dialog::Create { name, pending, .. }) = s.dialog.current() else {
                    panic!("expected create dialog: {:?}", s.toast.message);
                };
                assert_eq!(pending.as_ref(), Some(&book.id));
                name.update(cx, |input, cx| input.set_text("first".into(), cx));
                s.submit_dialog(cx);
            });
            if let Some(job) = shell.update(cx, |s, _| s.explore.mutation.take()) {
                job.await;
            }
            shell.update(cx, |s, cx| {
                assert!(
                    s.gallery.has_remote_favorite(&book.id),
                    "{:?}",
                    s.toast.message
                );
                book.id.raw_id = "two".into();
                s.toggle_remote_favorite(&book, cx);
            });
            while let Some(job) = shell.update(cx, |s, _| s.explore.mutation.take()) {
                job.await;
            }
            shell.update(cx, |s, cx| {
                assert!(s.gallery.has_remote_favorite(&book.id));
                assert!(s.dialog.current().is_none());
                s.create_folder(alpha.clone(), "second".into(), None, cx);
            });
            if let Some(job) = shell.update(cx, |s, _| s.explore.mutation.take()) {
                job.await;
            }
            shell.update(cx, |s, cx| {
                // Still on Explore, so no Favorites fetch can mask a discarded creation result.
                assert_eq!(s.gallery.remote_folders.len(), 2);
                assert_eq!(s.gallery.active_folder.as_deref(), Some("second"));
                assert!(s.gallery.remote_folders.iter().any(|f| f.id == "first"));
                // An uncached comic is already in two folders. First click
                // learns that state without sending a duplicate add.
                book.id.raw_id = "existing".into();
                s.toggle_remote_favorite(&book, cx);
            });
            if let Some(job) = shell.update(cx, |s, _| s.explore.mutation.take()) {
                job.await;
            }
            shell.update(cx, |s, cx| {
                assert!(s.dialog.current().is_none());
                assert!(s.gallery.has_remote_favorite(&book.id));
                s.toggle_remote_favorite(&book, cx);
            });
            if let Some(job) = shell.update(cx, |s, _| s.explore.mutation.take()) {
                job.await;
            }
            shell.update(cx, |s, cx| {
                let member = |folder: &str| {
                    s.gallery.remote_folder_ids[&(alpha.clone(), Some(folder.into()))]
                        .contains(&book.id)
                };
                assert!(!member("first"));
                assert!(member("second"));
                assert!(
                    s.toast
                        .message
                        .as_deref()
                        .is_some_and(|m| m.contains("blocked"))
                );
                book.id.raw_id = "three".into();
                s.toggle_remote_favorite(&book, cx);
            });
            if let Some(job) = shell.update(cx, |s, _| s.explore.mutation.take()) {
                job.await;
            }
            shell.update(cx, |s, cx| {
                let Some(Dialog::Choose {
                    folders,
                    can_create,
                    ..
                }) = s.dialog.current()
                else {
                    panic!("expected a choice of folders")
                };
                assert!(*can_create);
                assert_eq!(folders.len(), 2);
                s.dismiss_overlays();
                assert!(!s.gallery.has_remote_favorite(&book.id));
                s.history.navigate(Route::Favorites);
                // Simulate a stale, non-empty folder cache before a forced reload.
                s.gallery.remote_folders.retain(|f| f.id == "first");
                s.reload_favorites(&alpha, cx);
            });
            if let Some(job) = shell.update(cx, |s, _| s.gallery.remote.take_task()) {
                job.await;
            }
            shell.update(cx, |s, cx| {
                assert_eq!(s.gallery.remote_folders.len(), 2);
                assert_eq!(s.gallery.active_folder.as_deref(), Some("second"));
                let palette = ThemePalette::from(s.config.theme);
                assert!(s.sync_button(palette, cx).style().background.is_none());
                s.gallery.remote = RemoteSyncState::Failed {
                    message: "offline".into(),
                    previous: None,
                };
                assert_eq!(
                    s.sync_button(palette, cx).style().background,
                    Some(palette.surface.into())
                );
                s.delete_folder(alpha, "second".into(), cx);
            });
            if let Some(job) = shell.update(cx, |s, _| s.explore.mutation.take()) {
                job.await;
            }
            if let Some(job) = shell.update(cx, |s, _| s.gallery.remote.take_task()) {
                job.await;
            }
            shell.update(cx, |s, _| {
                assert_eq!(s.gallery.remote_folders.len(), 1);
                assert_eq!(s.gallery.active_folder.as_deref(), Some("first"));
                assert_eq!(s.gallery.remote.page().map(|p| p.items.len()), Some(1));
            });
            shell.update(cx, AppShell::close_services).await;
            cx.update(|cx| cx.quit());
        })
        .detach();
    });
    Ok(())
}

#[test]
fn jump_requires_a_complete_source_and_preserves_page_zero() {
    let page = PageId {
        comic_id: ComicId {
            source_id: SourceId::local(),
            raw_id: "book".into(),
        },
        chapter_id: ChapterId("part".into()),
        index: 0,
    };
    let mut image = FavoriteImage {
        id: FavoriteImageId("hash".into()),
        local_file_path: "plate.png".into(),
        source_comic_id: Some(page.comic_id.clone()),
        source_chapter_id: Some(page.chapter_id.clone()),
        source_comic_title: None,
        source_page_index: Some(0),
        width: 500,
        height: 800,
        added_at_unix: 0,
    };
    assert_eq!(source_page(&image), Some(page));
    image.source_page_index = None;
    assert_eq!(source_page(&image), None);
    image.source_page_index = Some(5);
    image.source_chapter_id = None;
    assert_eq!(source_page(&image), None);
}

#[test]
fn transient_503_matches_standalone_status_code_only() {
    assert!(is_transient_503("Invalid status code: 503"));
    assert!(is_transient_503("Invalid Status Code 503"));
    assert!(is_transient_503("HTTP 503 Service Unavailable"));
    assert!(!is_transient_503("Invalid status code: 210"));
    assert!(!is_transient_503("Login expired"));
    assert!(!is_transient_503("comic 15032 not found"));
}

#[cfg(debug_assertions)]
#[gpui::test]
fn first_sync_failure_renders_retry_and_reload_invalidates_error(cx: &mut gpui::TestAppContext) {
    use koma_storage::{AppPaths, ConfigStore};
    let Ok(root) = tempfile::tempdir() else {
        panic!("temp directory")
    };
    let paths = AppPaths::under_root(root.path());
    let id = SourceId("demo".into());
    let (shell, cx) = cx.add_window_view(|_, cx| {
        let mut s = AppShell::new(
            koma_core::AppConfig::default(),
            ConfigStore::new(paths.config_file()),
            &paths,
            cx,
        );
        s.persistence.pending = None;
        let mut info = crate::views::test_source(&id);
        info.descriptor.capabilities.favorites = true;
        s.explore.loaded.insert(id.clone(), info);
        s.explore.active = Some(id.clone());
        s.history.navigate(Route::Favorites);
        s.start_favorites(cx);
        s
    });
    cx.run_until_parked();
    let Some(retry) = cx.debug_bounds("retry-favorites") else {
        panic!("missing inline retry")
    };
    let generation = shell.read_with(cx, |s,_| {
        assert!(matches!(&s.gallery.remote, RemoteSyncState::Failed {message, previous:None} if message.contains("漫画源服务尚未就绪")));
        s.gallery.remote_gen
    });
    cx.simulate_click(retry.center(), gpui::Modifiers::none());
    cx.run_until_parked();
    shell.update(cx, |s, cx| {
        assert!(s.gallery.remote_gen > generation);
        assert!(matches!(s.gallery.remote, RemoteSyncState::Failed { .. }));
        let generation = s.gallery.remote_gen;
        s.history.navigate(Route::Explore);
        s.reload_favorites(&id, cx);
        assert!(s.gallery.remote_gen > generation);
        assert!(matches!(s.gallery.remote, RemoteSyncState::Idle));
    });
}
