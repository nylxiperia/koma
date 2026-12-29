use super::install::{Origin, script_filename};
use super::*;
use koma_source_js::http::COOKIE_STORE_KEY;
use std::collections::HashSet;
use std::io;

const SCRIPT: &str = r#"class Demo extends ComicSource {
        key="demo"
        name="Demo"
        version="2"
        settings={
            base:{type:"input",default:"default"},
            reset:{type:"callback",callback:()=>this.saveSetting("base","reset")}
        }
        comic={
            loadInfo:id=>({title:this.loadSetting("base"),cover:"https://demo/shared",chapters:{One:{ep:"Chapter"}}}),
            loadEp:(id,ep)=>({images:["https://demo/shared"]}),
            onThumbnailLoad:url=>({url:"https://demo/cover"}),
            onImageLoad:(url,id,ep)=>{
                if(url!=="https://demo/shared" || id!=="book" || ep!=="ep") throw "bad context";
                return {url:"https://demo/page",onResponse:bytes=>new Uint8Array(bytes).reverse()};
            }
        }
    }"#;

async fn serve(listener: tokio::net::TcpListener) -> io::Result<()> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let upgrade = SCRIPT.replace(r#"version="2""#, r#"version="3""#);
    let alien = SCRIPT.replace(r#"key="demo""#, r#"key="other""#);
    loop {
        let (mut socket, _) = listener.accept().await?;
        let mut request = String::new();
        BufReader::new(&mut socket).read_line(&mut request).await?;
        let body = match request.split_whitespace().nth(1) {
            Some("/custom/index.json") => {
                r#"[{"name":"Demo","key":"demo","version":"2","fileName":"demo.js"}]"#
            }
            Some("/mirror/index.json") => {
                r#"[{"name":"Demo","key":"demo","version":"2","fileName":"upgrade.js"}]"#
            }
            Some("/other/index.json") => {
                r#"[{"name":"Other","key":"other","version":"3","fileName":"other.js"}]"#
            }
            Some("/custom/demo.js") => SCRIPT,
            Some("/custom/upgrade.js" | "/mirror/upgrade.js") => &upgrade,
            Some("/custom/alien.js") => &alien,
            Some("/page") => "abc",
            Some("/cover") => "cover",
            _ => {
                socket.write_all(b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\nContent-Length: 0\r\n\r\n").await?;
                continue;
            }
        };
        let response = format!(
            "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(response.as_bytes()).await?;
    }
}

fn check_update(record: &InstalledSourceRecord, catalogs: &[&str]) -> Change {
    Change::CheckUpdate {
        record: record.clone(),
        catalog_urls: catalogs.iter().map(|url| (*url).to_owned()).collect(),
    }
}

#[test]
fn check_update_prefers_configured_mirror_and_falls_back_without_a_match() -> Result<()> {
    with_installed(|manager, mut record, _| {
        let mut manager = manager.clone();
        let listener = manager
            .runtime
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
        manager.http = Arc::new(HttpClient::for_loopback(listener.local_addr()?)?);
        let server = manager.runtime.spawn(serve(listener));
        let pending = HashSet::new();
        let dead = "https://demo/old/index.json";
        let other = "https://demo/other/index.json";
        let mirror = "https://demo/mirror/index.json";
        let current = "https://demo/custom/index.json";
        record.source_url = Some("https://demo/old/demo.js".into());
        manager
            .db
            .commit_source_install(&record, Some(dead), &HashMap::new(), &HashMap::new())?;

        assert!(matches!(
            manager.change(check_update(&record, &[current, mirror]), 2, &pending)?,
            ImportOutcome::UpToDate { .. }
        ));
        // The mirror index still says v2, but its script already contains v3.
        let ImportOutcome::NeedsReplaceConfirmation {
            script, catalog, ..
        } = manager.change(
            check_update(&record, &[dead, other, mirror, current]),
            2,
            &pending,
        )?
        else {
            anyhow::bail!("expected mirror migration prompt");
        };
        assert_eq!(manager.installed()?, std::slice::from_ref(&record));
        assert_eq!(manager.db.source_catalog("demo")?.as_deref(), Some(dead));
        manager.change(
            Change::ConfirmUpdate {
                record,
                script,
                catalog,
            },
            3,
            &pending,
        )?;
        let updated = manager.installed()?.remove(0);
        assert_eq!(updated.version, "3");
        assert_eq!(
            updated.source_url.as_deref(),
            Some("https://demo/mirror/upgrade.js")
        );
        assert_eq!(manager.db.source_catalog("demo")?.as_deref(), Some(mirror));
        assert!(matches!(
            manager.change(check_update(&updated, &[dead, other]), 4, &pending)?,
            ImportOutcome::UpToDate { version, .. } if version == "3"
        ));
        server.abort();
        Ok(())
    })
}

#[test]
fn check_update_is_read_only_until_a_newer_matching_script_arrives() -> Result<()> {
    with_installed(|manager, mut record, _| {
        let mut manager = manager.clone();
        let listener = manager
            .runtime
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
        manager.http = Arc::new(HttpClient::for_loopback(listener.local_addr()?)?);
        let server = manager.runtime.spawn(serve(listener));
        let pending = HashSet::new();
        assert!(
            manager
                .change(check_update(&record, &[]), 2, &pending)
                .is_err()
        );
        let entry = catalog_entry("2");
        record.source_url = Some("https://demo/custom/demo.js".into());
        manager.db.upsert_installed_source(&record)?;
        let epoch = manager.cache_generation(&record.id);
        let path = manager.managed_path(&record)?;
        for change in [
            Change::Install {
                entry: SourceCatalogEntry {
                    download_url: "https://demo/custom/demo.js".into(),
                    ..entry
                },
                overwrite: true,
            },
            check_update(&record, &[]),
        ] {
            assert!(
                matches!(manager.change(change, 2, &pending)?, ImportOutcome::UpToDate {name, version}
                    if name == "Demo" && version == "2")
            );
            assert_eq!(manager.installed()?, std::slice::from_ref(&record));
            assert_eq!(manager.cache_generation(&record.id), epoch);
            assert_eq!(fs::read_to_string(&path)?, SCRIPT);
        }
        manager
            .store()
            .save_data("demo", "token", &Value::from("session"))?;
        record.source_url = Some("https://demo/custom/alien.js".into());
        manager.db.upsert_installed_source(&record)?;
        assert!(
            manager
                .change(check_update(&record, &[]), 3, &pending)
                .is_err()
        );
        assert_eq!(manager.cache_generation(&record.id), epoch);
        record.source_url = Some("https://demo/custom/upgrade.js".into());
        manager.db.upsert_installed_source(&record)?;
        manager.change(Change::Toggle(record), 3, &pending)?;
        let record = manager.installed()?.remove(0);
        let url = record.source_url.clone();
        let ImportOutcome::NeedsReplaceConfirmation {
            script, catalog, ..
        } = manager.change(check_update(&record, &[]), 3, &pending)?
        else {
            anyhow::bail!("legacy update must prompt");
        };
        assert!(catalog.is_none());
        assert_eq!(script, SCRIPT.replace(r#"version="2""#, r#"version="3""#));
        assert_eq!(manager.installed()?, std::slice::from_ref(&record));
        assert_eq!(manager.cache_generation(&record.id), epoch);
        assert_eq!(fs::read_to_string(&path)?, SCRIPT);
        server.abort();
        assert!(matches!(
            manager.change(
                Change::ConfirmUpdate {
                    record,
                    script,
                    catalog
                },
                3,
                &pending
            )?,
            ImportOutcome::Disabled(_)
        ));
        let updated = manager.installed()?.remove(0);
        assert_eq!(updated.version, "3");
        assert_eq!(updated.source_url, url);
        assert!(!updated.enabled);
        assert_eq!(manager.db.source_catalog("demo")?, None);
        assert_eq!(
            manager.store().load_data("demo", "token")?,
            Some(Value::from("session"))
        );
        Ok(())
    })
}

#[test]
fn direct_updates_require_current_record_and_matching_catalog_origin() -> Result<()> {
    with_installed(|manager, mut record, _| {
        let mut manager = manager.clone();
        let listener = manager
            .runtime
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
        manager.http = Arc::new(HttpClient::for_loopback(listener.local_addr()?)?);
        record.source_url = Some("https://demo/custom/upgrade.js".into());
        let check = || manager.change(check_update(&record, &[]), 2, &HashSet::new());
        // No server is accepting requests yet. Reject the stale URL before fetching.
        let error = check().err().context("stale update accepted")?;
        assert!(error.to_string().contains("已更改"));
        let server = manager.runtime.spawn(serve(listener));
        for index in [
            "https://demo/other/index.json",
            "https://demo/custom/index.json",
        ] {
            manager.db.commit_source_install(
                &record,
                Some(index),
                &HashMap::new(),
                &HashMap::new(),
            )?;
            if index.contains("/other/") {
                assert!(matches!(
                    check()?,
                    ImportOutcome::NeedsReplaceConfirmation { .. }
                ));
                assert_eq!(manager.source(&record.id)?.descriptor().version, "2");
            } else {
                assert!(matches!(check()?, ImportOutcome::Loaded(..)));
                assert_eq!(manager.source(&record.id)?.descriptor().version, "3");
                assert_eq!(manager.db.source_catalog("demo")?.as_deref(), Some(index));
                assert!(
                    manager
                        .db
                        .commit_source_install_checked(
                            &record,
                            Some(index),
                            &HashMap::new(),
                            &HashMap::new(),
                            Some((&record, Some(index)))
                        )
                        .is_err()
                );
                assert_eq!(manager.installed()?[0].version, "3");
            }
        }
        server.abort();
        Ok(())
    })
}

#[test]
fn import_catalog_update_restore_image_hooks_and_removal() -> Result<()> {
    use crate::media::MediaWindow;
    let root = std::env::temp_dir().join(format!("koma-manager-{}", std::process::id()));
    fs::create_dir(&root)?;
    let db = LibraryDb::open(root.join("db"), root.join("gallery"))?;
    let dir = root.join("sources");
    let mut manager = SourceManager::new(db.clone(), &dir)?;
    let listener = manager
        .runtime
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
    manager.http = Arc::new(HttpClient::for_loopback(listener.local_addr()?)?);
    let server = manager.runtime.spawn(serve(listener));
    let original = root.join("original.js");
    fs::write(&original, SCRIPT.replace("version=\"2\"", "version=\"1\""))?;
    let pending = HashSet::new();
    manager.change(Change::Import(original.clone()), 1, &pending)?;
    let id = SourceId("demo".into());
    assert_eq!(manager.settings(&id)?["base"], "default");
    manager.set(&id, "base", Some(&Value::from("edited")))?;
    let catalog_url = "https://demo/custom/index.json";
    let custom = manager.catalog(catalog_url)?;
    assert_eq!(custom[0].download_url, "https://demo/custom/demo.js");
    let entry = custom.into_iter().next().context("catalog entry")?;
    let mut wrong = entry.clone();
    wrong.key = "other".into();
    assert!(
        manager
            .change(
                Change::Install {
                    entry: wrong,
                    overwrite: true
                },
                2,
                &pending
            )
            .is_err()
    );
    assert_eq!(manager.installed()?[0].version, "1");
    let prompt = manager.change(
        Change::Install {
            entry,
            overwrite: true,
        },
        2,
        &pending,
    )?;
    assert_eq!(manager.installed()?[0].version, "1");
    confirm_catalog(&manager, prompt)?;
    assert_eq!(
        manager.db.source_catalog("demo")?.as_deref(),
        Some(catalog_url)
    );
    let record = manager.installed()?.pop().context("installed source")?;
    assert_eq!(record.version, "2");
    let installed_path = dir.join(&record.script_file);
    assert_eq!(fs::read_to_string(&installed_path)?, SCRIPT);
    assert!(!dir.join("demo.js").exists());
    let comic = ComicId {
        source_id: id.clone(),
        raw_id: "book".into(),
    };
    let detail = manager.detail(&comic)?;
    assert_eq!(detail.summary.title, "edited");
    let chapter = &detail.chapters[0].id;
    let pages = manager
        .runtime
        .block_on(manager.load_chapter_pages(&comic, chapter))?;
    let reader = MediaWindow::new(16, Some(manager.clone()), None).page_reader();
    let url = &pages[0].location;
    assert_eq!(detail.summary.cover.as_ref(), Some(url));
    assert_eq!(
        reader.cover_bytes(url).map_err(anyhow::Error::msg)?,
        b"cover"
    );
    let bytes = reader
        .read_page_bytes_any(url, Some((&comic, chapter)))
        .map_err(anyhow::Error::msg)?;
    assert_eq!(bytes, b"cba");
    assert!(reader.read_page_bytes_any(url, None).is_err());
    manager.set(&id, "reset", None)?;
    assert_eq!(manager.settings(&id)?["base"], "reset");
    manager.change(Change::Toggle(record.clone()), 3, &pending)?;
    assert!(manager.source(&id).is_err());
    let disabled = manager.installed()?.pop().context("disabled")?;
    assert!(!disabled.enabled);
    manager.change(Change::Toggle(disabled), 4, &pending)?;
    manager.unload(&id)?;
    manager.restore(&record)?;
    assert_eq!(manager.detail(&comic)?.summary.title, "reset");
    manager.change(Change::Remove(record), 5, &pending)?;
    assert_eq!(manager.installed()?, []);
    assert!(!installed_path.exists());
    assert!(original.exists());
    assert!(reader.cover_bytes(url).is_err());
    server.abort();
    drop((reader, manager, db));
    fs::remove_dir_all(root)?;
    Ok(())
}

impl SourceManager {
    fn unload(&self, id: &SourceId) -> Result<()> {
        self.retire_on_commit(&mut self.starting(), id, || Ok(()))
    }
}

fn with_installed(
    test: impl FnOnce(&SourceManager, InstalledSourceRecord, &Path) -> Result<()>,
) -> Result<()> {
    let root = tempfile::tempdir()?;
    let paths = koma_storage::AppPaths::under_root(root.path());
    let db = LibraryDb::open(paths.library_db(), paths.favorite_images_dir())?;
    let manager = SourceManager::new(db, &paths.sources_dir())?;
    let path = root.path().join("import.js");
    fs::write(&path, SCRIPT)?;
    manager.change(Change::Import(path.clone()), 1, &HashSet::new())?;
    let record = manager.installed()?.pop().context("initial install")?;
    let result = test(&manager, record, &path);
    drop(manager);
    root.close()?;
    result
}

#[test]
fn failed_callback_still_publishes_the_saved_setting_epoch() -> Result<()> {
    with_installed(|manager, record, _| {
        let id = &record.id;
        let script = SCRIPT.replace(
            r#"()=>this.saveSetting("base","reset")"#,
            r#"()=>{this.saveSetting("base","changed");throw "after save"}"#,
        );
        manager.change(
            Change::Replace {
                source_id: id.clone(),
                script,
                catalog: None,
            },
            2,
            &HashSet::new(),
        )?;
        let before = manager.source_and_epoch(id)?.epoch;
        let error = manager
            .set(id, "reset", None)
            .err()
            .context("expected callback error")?;
        assert!(error.to_string().contains("after save"));
        assert_eq!(manager.settings(id)?["base"], "changed");
        assert!(manager.cache_generation(id) > before);
        assert_eq!(
            manager.source_and_epoch(id)?.epoch,
            manager.cache_generation(id)
        );
        Ok(())
    })
}

#[test]
fn replacement_merges_init_cookies_with_authenticated_session_across_restart() -> Result<()> {
    with_installed(|manager, record, _| {
        let script = r#"class Session extends ComicSource {
                key="demo"
                name="Demo"
                version="1"
                url="https://example.org/"
                account={login:()=>Network.setCookies(this.url, [
                    {name:"TSID",value:"session"}, {name:"pref",value:"0"}
                ])}
                async init() { INIT }
                settings={check:{callback:async()=>{
                    const values = (await Network.getCookies(this.url)).map(c=>c.name+"="+c.value);
                    this.saveData("live", values.sort().join(";"));
                }}}
            }"#;
        let replace = |script| {
            manager.change(
                Change::Replace {
                    source_id: record.id.clone(),
                    script,
                    catalog: None,
                },
                2,
                &HashSet::new(),
            )
        };
        replace(script.replace("INIT", ""))?;
        manager.login(&record.id, "alice", "password")?;
        replace(script.replace(r#"version="1""#, r#"version="2""#).replace(
            "INIT",
            r#"Network.setCookies(this.url,[{name:"pref",value:"1"}]);"#,
        ))?;
        let check = || -> Result<()> {
            manager
                .runtime
                .block_on(manager.source(&record.id)?.run_setting_callback("check"))?;
            assert_eq!(
                manager.store().load_data("demo", "live")?,
                Some("TSID=session;pref=1".into())
            );
            Ok(())
        };
        check()?;
        let snapshot = manager
            .store()
            .load_data("demo", COOKIE_STORE_KEY)?
            .context("cookies")?;
        assert_eq!(snapshot.as_array().map(Vec::len), Some(2));
        manager.unload(&record.id)?;
        manager.restore(&manager.installed()?.remove(0))?;
        check()
    })
}

#[test]
fn replacement_inherits_only_untouched_cookies_and_retires_old_writers() -> Result<()> {
    with_installed(|manager, record, _| {
        let id = &record.id;
        let replace = |version, init: &str| -> Result<()> {
            let script = r#"class Session extends ComicSource {
                    key="demo"
                    name="Session"
                    version="VERSION"
                    url="https://example.org/"
                    set(value) { Network.setCookies(this.url, [{name:"session",value}]); }
                    async read() { return (await Network.getCookies(this.url))[0]?.value ?? "empty"; }
                    async init(){ this.saveData("at_init", await this.read()); INIT }
                    account={login:()=>this.set("authenticated")}
                    settings={
                        stale:{callback:()=>this.set("stale")},
                        check:{callback:async()=>this.saveData("live", await this.read())}
                    }
                }"#.replace("VERSION", version).replace("INIT", init);
            manager.change(
                Change::Replace {
                    source_id: id.clone(),
                    script,
                    catalog: None,
                },
                2,
                &HashSet::new(),
            )?;
            Ok(())
        };
        let check = |expected: &str| -> Result<()> {
            manager
                .runtime
                .block_on(manager.source(id)?.run_setting_callback("check"))?;
            assert_eq!(
                manager.store().load_data("demo", "live")?,
                Some(expected.into())
            );
            Ok(())
        };
        replace("3", "")?;
        let original = manager.source(id)?;
        assert!(
            manager
                .retire_on_commit(&mut manager.starting(), id, || anyhow::bail!("rollback"))
                .is_err()
        );
        manager.login(id, "alice", "secret")?;
        assert!(manager.db.load_data("demo", COOKIE_STORE_KEY)?.is_some());
        replace("4", "")?;
        assert_eq!(
            manager.store().load_data("demo", "at_init")?,
            Some("empty".into())
        );
        check("authenticated")?;
        manager
            .runtime
            .block_on(original.run_setting_callback("stale"))?;
        manager.unload(id)?;
        manager.restore(&manager.installed()?.pop().context("replacement")?)?;
        check("authenticated")?;
        let old = manager.source(id)?;
        replace("5", r#"this.set("replacement");"#)?;
        manager
            .runtime
            .block_on(old.run_setting_callback("stale"))?;
        check("replacement")?;
        let saved = manager
            .store()
            .load_data("demo", COOKIE_STORE_KEY)?
            .context("snapshot")?;
        assert_eq!(saved[0]["value"], "replacement");
        replace("6", "Network.deleteCookies(this.url);")?;
        check("empty")?;
        assert_eq!(manager.db.load_data("demo", COOKIE_STORE_KEY)?, None);
        Ok(())
    })
}

#[test]
fn cookie_credentials_survive_restart_and_are_removed_on_logout_and_uninstall() -> Result<()> {
    with_installed(|manager, record, _| {
        let script = r#"class Session extends ComicSource {
                key="demo"
                name="Session"
                version="3"
                url="https://a.example.org/"
                async init() {
                    this.saveData("restored", (await Network.getCookies("https://b.example.org/")).length);
                }
                settings={late:{callback:()=>Network.setCookies(this.url,[{name:"late",value:"1"}])}}
                account={login:()=>Network.setCookies(this.url,[
                    new Cookie({name:"TSID",value:"private-session",domain:".example.org"})
                ])}
            }"#;
        let id = &record.id;
        manager.change(
            Change::Replace {
                source_id: id.clone(),
                script: script.into(),
                catalog: None,
            },
            2,
            &HashSet::new(),
        )?;
        let updated = manager.installed()?.pop().context("session source")?;
        manager.login(id, "alice", "password")?;
        let key = "__koma_cookies";
        let raw = manager
            .db
            .load_data("demo", key)?
            .context("cookie snapshot")?;
        #[cfg(windows)]
        assert!(cred::wrapped(&raw) && !raw.to_string().contains("private-session"));
        assert!(raw.is_object() || raw.is_array());
        manager.unload(id)?;
        manager.restore(&updated)?;
        assert_eq!(
            manager.store().load_data("demo", "restored")?,
            Some(1.into())
        );
        manager.logout(id)?;
        assert_eq!(manager.db.load_data("demo", key)?, None);
        manager.login(id, "alice", "password")?;
        let retired = manager.source(id)?;
        manager.change(Change::Remove(updated), 3, &HashSet::new())?;
        manager
            .runtime
            .block_on(retired.run_setting_callback("late"))?;
        assert_eq!(manager.db.load_data("demo", key)?, None);
        Ok(())
    })
}

#[test]
fn signed_covers_and_empty_chapter_results_are_refetched() -> Result<()> {
    with_installed(|manager, record, _| {
        let script = r#"class Transient extends ComicSource {
                key="demo"
                name="Transient"
                version="3"
                details=0
                pages=0
                comic={
                    loadInfo:cover=>({title:String(++this.details),cover}),
                    loadEp:()=>({images:++this.pages===1 ? [] : ["https://example.org/page"]})
                }
            }"#;
        manager.change(
            Change::Replace {
                source_id: record.id.clone(),
                script: script.into(),
                catalog: None,
            },
            2,
            &HashSet::new(),
        )?;
        let comic = |cover: &str| ComicId {
            source_id: record.id.clone(),
            raw_id: cover.into(),
        };
        for url in [
            "komiic-ticket:abc",
            "https://example.org/cover?expiresAt=1700000000",
            "https://example.org/cover?sig=a&exp=1700000000",
            "https://example.org/cover?Expires=1700000000",
            "https://example.org/cover?arg=expires%3D1700000000",
        ] {
            let id = comic(url);
            assert_ne!(
                manager.detail(&id)?.summary.title,
                manager.detail(&id)?.summary.title
            );
        }
        let id = comic("https://example.org/cover");
        assert_eq!(manager.detail(&id)?, manager.detail(&id)?);
        let pages = || {
            manager
                .runtime
                .block_on(manager.load_chapter_pages(&id, &ChapterId("ep".into())))
        };
        assert_eq!(pages()?.len(), 0);
        assert_eq!(pages()?.len(), 1);
        Ok(())
    })
}

#[test]
fn metadata_refresh_epochs_tickets_and_favorites() -> Result<()> {
    with_installed(|manager, record, _| {
        let script = r#"class Cache extends ComicSource {
                key="demo"
                name="Cache"
                version="3"
                details=0
                pages=0
                favorites={addOrDelFavorite:()=>{}}
                comic={
                    loadInfo:()=>({title:String(++this.details)}),
                    loadEp:(_,ep)=>({images:[ep+String(++this.pages)]})
                }
            }"#;
        let id = ComicId {
            source_id: record.id.clone(),
            raw_id: "book".into(),
        };
        manager.change(
            Change::Replace {
                source_id: record.id.clone(),
                script: script.into(),
                catalog: None,
            },
            2,
            &HashSet::new(),
        )?;
        let pages = |prefix: &str, force| {
            manager
                .runtime
                .block_on(manager.load_chapter_pages_with_refresh(
                    &id,
                    &ChapterId(prefix.into()),
                    force,
                ))
        };
        let prefix = "https://demo/";
        assert_eq!(manager.detail(&id)?.summary.title, "1");
        assert_eq!(manager.clone().detail(&id)?.summary.title, "1");
        let original = pages(prefix, false)?;
        assert_eq!(original, pages(prefix, false)?);
        let forced = pages(prefix, true)?;
        assert_ne!(original, forced);
        manager.invalidate_comic_metadata(&id);
        assert_eq!(manager.detail_with_refresh(&id, true)?.summary.title, "2");
        let refreshed = pages(prefix, false)?;
        assert_ne!(refreshed, forced);
        for ticket in ["komiic-ticket:abc", "https://demo/?expiresAt="] {
            assert_ne!(pages(ticket, false)?, pages(ticket, false)?);
        }
        manager.add_or_del_favorite(&record.id, "book", None, true)?;
        assert_eq!(manager.detail(&id)?.summary.title, "3");
        assert_eq!(pages(prefix, false)?, refreshed);
        manager.set(&record.id, "mode", Some(&true.into()))?;
        assert_eq!(manager.detail(&id)?.summary.title, "4");
        assert_ne!(pages(prefix, false)?, refreshed);
        Ok(())
    })
}

#[test]
fn source_credentials_round_trip_through_store_and_account_status() -> Result<()> {
    with_installed(|manager, record, _| {
        let id = &record.id;
        let store = manager.store();
        for (key, value, secret) in [
            (
                "account",
                serde_json::json!(["读者", "secret-password"]),
                "secret-password",
            ),
            ("token", Value::from("demo-token"), "demo-token"),
        ] {
            store.save_data(&id.0, key, &value)?;
            let raw = manager
                .db
                .load_data(&id.0, key)?
                .context("stored credential")?;
            if cfg!(windows) {
                let payload = raw["__koma_dpapi_v1"].as_str().context("DPAPI wrapper")?;
                assert_ne!(payload, "");
                assert!(!raw.to_string().contains(secret));
            } else {
                assert_eq!(raw, value);
            }
            assert_eq!(store.load_data(&id.0, key)?, Some(value));
            #[cfg(windows)]
            assert!(
                manager
                    .db
                    .load_data(&id.0, key)?
                    .is_some_and(|raw| cred::wrapped(&raw))
            );
            let status = manager.account_status_from_db(id, true);
            assert!(status.logged_in);
            assert_eq!(
                status.username.as_deref(),
                (key == "account").then_some("读者")
            );
            store.delete_data(&id.0, key)?;
        }
        Ok(())
    })
}

#[test]
fn legacy_plaintext_credentials_remain_readable() -> Result<()> {
    with_installed(|manager, record, _| {
        let id = &record.id;
        let store = manager.store();
        for (key, value) in [
            ("account", serde_json::json!(["legacy", "password"])),
            ("token", Value::from("old-token")),
        ] {
            manager.db.save_data(&id.0, key, &value)?;
            assert_eq!(store.load_data(&id.0, key)?, Some(value));
            #[cfg(windows)]
            assert!(
                manager
                    .db
                    .load_data(&id.0, key)?
                    .is_some_and(|raw| cred::wrapped(&raw))
            );
            let status = manager.account_status_from_db(id, true);
            assert!(status.logged_in);
            assert_eq!(
                status.username.as_deref(),
                (key == "account").then_some("legacy")
            );
            store.delete_data(&id.0, key)?;
        }
        Ok(())
    })
}

#[cfg(windows)]
#[test]
fn custom_keys_migrate_and_unreadable_dpapi_data_is_missing() -> Result<()> {
    with_installed(|manager, record, _| {
        let store = manager.store();
        for key in ["refresh_token", "cookies", "session", "custom"] {
            manager.db.save_data("demo", key, &Value::from("legacy"))?;
            assert_eq!(store.load_data("demo", key)?, Some(Value::from("legacy")));
            assert!(
                manager
                    .db
                    .load_data("demo", key)?
                    .is_some_and(|v| cred::wrapped(&v))
            );
        }
        manager.db.save_data(
            "demo",
            "token",
            &serde_json::json!({"__koma_dpapi_v1":"AQID"}),
        )?;
        assert_eq!(store.load_data("demo", "token")?, None);
        assert!(!manager.restore(&record)?.account_status.logged_in);
        store.save_data("demo", "token", &Value::from("fresh"))?;
        assert_eq!(
            store.load_data("demo", "token")?,
            Some(Value::from("fresh"))
        );
        Ok(())
    })
}

#[test]
fn catalog_changes_require_confirmation_and_preserve_original_until_commit() -> Result<()> {
    with_installed(|manager, record, _| {
        let entry = catalog_entry("3");
        let update = |entry: &SourceCatalogEntry, version: &str| {
            manager.install(
                SCRIPT.replace("version=\"2\"", &format!("version=\"{version}\"")),
                Origin::Catalog(entry),
                true,
                2,
                &HashSet::new(),
            )
        };
        let old = manager.source_and_epoch(&record.id)?;
        let initial = manager.cache_generation(&record.id);
        confirm_catalog(manager, update(&entry, "3")?)?;
        assert_eq!(old.epoch, initial);
        assert_eq!(old.source.descriptor().version, "2");
        let new = manager.source_and_epoch(&record.id)?;
        assert!(new.epoch > initial);
        assert_eq!(new.source.descriptor().version, "3");
        assert!(matches!(update(&entry, "4")?, ImportOutcome::Loaded(..)));
        let mut other = entry.clone();
        other.catalog_url = "https://demo/other/index.json".into();
        other.download_url = "https://demo/other/demo.js".into();
        let prompt = update(&other, "5")?;
        assert_eq!(manager.installed()?[0].version, "4");
        assert_eq!(manager.db.source_catalog("demo")?, Some(entry.catalog_url));
        confirm_catalog(manager, prompt)?;
        assert_eq!(manager.db.source_catalog("demo")?, Some(other.catalog_url));
        Ok(())
    })
}

#[test]
fn new_sources_append_and_replacements_keep_their_position() -> Result<()> {
    with_installed(|manager, first, path| {
        let pending = HashSet::new();
        fs::write(path, SCRIPT.replace("key=\"demo\"", "key=\"second\""))?;
        manager.change(Change::Import(path.into()), 2, &pending)?;
        let second = SourceId("second".into());
        let order = [second.clone(), first.id.clone()];
        let rows = manager.installed()?;
        assert_eq!(rows[0], first);
        assert_eq!(rows[1].id, second);
        assert_eq!(rows[1].sort_order, 1);
        let sorted = manager.reorder(&order)?;
        assert_eq!(sorted[0].id, second);
        manager.change(
            Change::Replace {
                catalog: None,
                source_id: first.id.clone(),
                script: SCRIPT.into(),
            },
            3,
            &pending,
        )?;
        let rows = manager.installed()?;
        assert_eq!(rows[1].id, first.id);
        assert_eq!(rows[1].sort_order, 1);
        manager.change(Change::Toggle(rows[1].clone()), 4, &pending)?;
        assert!(!manager.installed()?[1].enabled);
        Ok(())
    })
}

fn confirm_catalog(manager: &SourceManager, prompt: ImportOutcome) -> Result<ImportOutcome> {
    let ImportOutcome::NeedsReplaceConfirmation {
        source_id,
        script,
        catalog,
        ..
    } = prompt
    else {
        anyhow::bail!("missing catalog replacement prompt");
    };
    ensure!(catalog.is_some());
    manager.change(
        Change::Replace {
            source_id,
            script,
            catalog,
        },
        3,
        &HashSet::new(),
    )
}

fn catalog_entry(version: &str) -> SourceCatalogEntry {
    SourceCatalogEntry {
        key: "demo".into(),
        version: version.into(),
        name: "Demo".into(),
        file_name: "demo.js".into(),
        description: None,
        download_url: "https://demo/demo.js".into(),
        catalog_url: "https://demo/index.json".into(),
    }
}

#[test]
fn local_conflict_requires_confirmation_before_startup() -> Result<()> {
    with_installed(|manager, record, path| {
        let incoming = r#"class NewSource extends ComicSource {
                key="demo"
                name="Incoming"
                version="3"
                init(){ throw new Error("incoming init ran"); }
            }"#;
        fs::write(path, incoming)?;
        let outcome = manager.change(Change::Import(path.to_owned()), 2, &HashSet::new())?;
        let ImportOutcome::NeedsReplaceConfirmation {
            existing_name,
            incoming_name,
            incoming_version,
            source_id,
            script,
            catalog,
        } = outcome
        else {
            anyhow::bail!("missing replacement prompt")
        };
        assert_eq!(existing_name, record.name);
        assert_eq!(incoming_name, "Incoming");
        assert_eq!(incoming_version, "3");
        assert_eq!(source_id, record.id);
        assert_eq!(script, incoming);
        assert_eq!(manager.source(&record.id)?.descriptor().name, "Demo");
        assert_eq!(fs::read_to_string(manager.managed_path(&record)?)?, SCRIPT);
        assert_eq!(manager.installed()?, [record]);
        // Even if the file changes, only the inspected bytes may run.
        fs::write(path, SCRIPT)?;
        let err = manager
            .change(
                Change::Replace {
                    source_id,
                    script,
                    catalog,
                },
                3,
                &HashSet::new(),
            )
            .err()
            .context("confirmed candidate should fail in init")?;
        assert!(err.to_string().contains("incoming init ran"), "{err}");
        Ok(())
    })
}

#[test]
fn failed_init_discards_settings_writes_and_deletions() -> Result<()> {
    with_installed(|manager, record, _| {
        let db = &manager.db;
        db.save_setting("demo", "base", &Value::from("original"))?;
        db.save_data("demo", "account", &Value::from("old"))?;
        db.save_data("demo", "token", &Value::from("secret"))?;
        let script = r#"class Candidate extends ComicSource {
                key="demo"
                name="New"
                version="3"
                init() {
                    if (this.loadSetting("base") === "original" || this.loadData("token") != null ||
                        this.loadData("account") != null) throw "leaked live state";
                    this.saveSetting("base", "replaced");
                    this.saveData("account", "new");
                    this.saveData("extra", true);
                    this.deleteData("token");
                    if (this.loadSetting("base") !== "replaced" ||
                        this.loadData("account") !== "new" || this.loadData("token") != null)
                        throw "bad overlay";
                    throw new Error("after writes");
                }
            }"#;
        let error = manager
            .change(
                Change::Replace {
                    catalog: None,
                    source_id: record.id.clone(),
                    script: script.into(),
                },
                2,
                &HashSet::new(),
            )
            .err()
            .context("failed init accepted")?;
        assert!(error.to_string().contains("after writes"), "{error}");
        assert_eq!(
            db.load_setting("demo", "base")?,
            Some(Value::from("original"))
        );
        assert_eq!(db.load_data("demo", "account")?, Some(Value::from("old")));
        assert_eq!(db.load_data("demo", "token")?, Some(Value::from("secret")));
        assert_eq!(db.load_data("demo", "extra")?, None);
        assert_eq!(manager.source(&record.id)?.descriptor().version, "2");
        assert_eq!(fs::read_to_string(manager.managed_path(&record)?)?, SCRIPT);
        assert_eq!(manager.installed()?, [record]);
        Ok(())
    })
}

#[test]
fn confirmed_install_commits_init_once_then_writes_live() -> Result<()> {
    with_installed(|manager, record, _| {
        manager.db.save_data("demo", "token", &Value::from("old"))?;
        let script = SCRIPT.replace(
            "class Demo extends ComicSource {",
            r#"class Demo extends ComicSource {
                init() {
                    this.saveData("starts", (this.loadData("starts") ?? 0) + 1);
                    this.saveSetting("base", "ready");
                    this.deleteData("token");
                }"#,
        );
        manager.change(
            Change::Replace {
                catalog: None,
                source_id: record.id.clone(),
                script,
            },
            2,
            &HashSet::new(),
        )?;
        assert_eq!(
            manager.store().load_data("demo", "starts")?,
            Some(Value::from(1))
        );
        assert_eq!(manager.db.load_data("demo", "token")?, None);
        assert_eq!(manager.settings(&record.id)?["base"], "ready");
        manager.set(&record.id, "reset", None)?;
        assert_eq!(manager.settings(&record.id)?["base"], "reset");
        Ok(())
    })
}

#[test]
fn disabled_catalog_update_stays_disabled() -> Result<()> {
    with_installed(|manager, record, _| {
        let id = record.id.clone();
        manager.change(Change::Toggle(record), 2, &HashSet::new())?;
        let script = SCRIPT.replace("version=\"2\"", "version=\"3\"");
        let result = manager.install(
            script.clone(),
            Origin::Catalog(&catalog_entry("3")),
            true,
            3,
            &HashSet::new(),
        )?;
        assert!(matches!(
            confirm_catalog(manager, result)?,
            ImportOutcome::Disabled(_)
        ));
        let updated = manager.installed()?.pop().context("updated record")?;
        assert!(!updated.enabled);
        assert_eq!(updated.version, "3");
        assert_eq!(fs::read_to_string(manager.managed_path(&updated)?)?, script);
        assert!(manager.source(&id).is_err());
        Ok(())
    })
}

#[test]
fn catalog_allows_lagging_index_version_and_rejects_downgrades() -> Result<()> {
    with_installed(|manager, record, _| {
        for (advertised, actual) in [("3", "1"), ("2", "2"), ("1", "1"), ("3", " ")] {
            let script = SCRIPT.replace("version=\"2\"", &format!("version=\"{actual}\""));
            let outcome = manager.install(
                script,
                Origin::Catalog(&catalog_entry(advertised)),
                true,
                2,
                &HashSet::new(),
            );
            if actual.trim().is_empty() {
                assert!(outcome.is_err());
            } else {
                assert!(matches!(outcome?, ImportOutcome::UpToDate { .. }));
            }
            assert_eq!(manager.installed()?, std::slice::from_ref(&record));
            assert_eq!(fs::read_to_string(manager.managed_path(&record)?)?, SCRIPT);
            assert_eq!(manager.source(&record.id)?.descriptor().version, "2");
        }
        // Upstream index.json may lag behind the script's own newer version (e.g. manwaba 1.0.2 vs 1.0.3).
        let newer = SCRIPT.replace("version=\"2\"", "version=\"3\"");
        let prompt = manager.install(
            newer.clone(),
            Origin::Catalog(&catalog_entry("2.5")),
            true,
            3,
            &HashSet::new(),
        )?;
        confirm_catalog(manager, prompt)?;
        let updated = manager.installed()?.pop().context("updated")?;
        assert_eq!(updated.version, "3");
        assert_eq!(fs::read_to_string(manager.managed_path(&updated)?)?, newer);
        Ok(())
    })
}

#[test]
fn expired_startup_cookies_retire_authenticated_images() -> Result<()> {
    with_installed(|manager, record, _| {
        let script = SCRIPT.replace(
            "class Demo extends ComicSource {",
            r#"class Demo extends ComicSource {
                account = { loginWithCookies: { fields: ["session"], validate: () => false } }
            "#,
        );
        fs::write(manager.managed_path(&record)?, script)?;
        manager
            .store()
            .save_data("demo", "account", &serde_json::json!(["expired"]))?;
        manager
            .store()
            .save_data("demo", "token", &Value::from("old"))?;
        let before = manager.cache_generation(&record.id);
        assert!(!manager.restore(&record)?.account_status.logged_in);
        assert!(manager.source_and_epoch(&record.id)?.epoch > before);
        Ok(())
    })
}

#[test]
fn remote_logout_failure_still_clears_local_credentials_and_changes_epoch() -> Result<()> {
    with_installed(|manager, record, _| {
        let id = record.id;
        let store = manager.store();
        let script = SCRIPT.replace(
            "class Demo extends ComicSource {",
            r#"class Demo extends ComicSource {
                account = {
                    login: () => { this.saveData("refresh_token", "secret"); },
                    logout: () => { throw "remote unavailable"; }
                }"#,
        );
        manager.change(
            Change::Replace {
                source_id: id.clone(),
                script,
                catalog: None,
            },
            2,
            &HashSet::new(),
        )?;
        let before = manager.cache_generation(&id);
        manager.login(&id, "alice", "password")?;
        let login = manager.cache_generation(&id);
        assert!(login > before);
        assert!(store.load_data("demo", "refresh_token")?.is_some());
        store.save_data("demo", "session", &Value::from("private"))?;
        store.save_data("demo", "unrelated", &Value::from(true))?;
        let (status, remote_error) = manager.logout(&id)?;
        assert!(!status.logged_in);
        assert!(remote_error.is_some());
        assert!(manager.cache_generation(&id) > login);
        for key in ["account", "refresh_token", "session"] {
            assert_eq!(manager.db.load_data("demo", key)?, None);
        }
        assert_eq!(
            store.load_data("demo", "unrelated")?,
            Some(Value::from(true))
        );
        Ok(())
    })
}

#[test]
fn account_login_relogin_and_remote_favorites_sync() -> Result<()> {
    with_installed(|manager, _, _| {
        let script = r#"class SyncSource extends ComicSource {
                key = "sync"
                name = "Sync"
                version = "1.0.0"
                account = {
                    login: async (user, pwd) => {
                        if (user !== "alice" || pwd !== "secret") throw "bad credentials";
                        this.saveData("token", "fresh-token");
                        return "ok";
                    },
                    logout: () => {
                        this.deleteData("token");
                    }
                }
                favorites = {
                    multiFolder: true,
                    addFolder: async (name) => {
                        if (this.loadData("token") === "expired") throw "Login expired";
                        this.saveData("folder", name);
                    },
                    deleteFolder: async (id) => {
                        if (this.loadData("token") === "expired") throw "Login expired";
                        if (id !== "f3" || this.loadData("folder") !== "新建") throw "wrong folder";
                        this.deleteData("folder");
                    },
                    loadFolders: async (comicId) => {
                        if (this.loadData("token") === "expired") throw "Login expired";
                        return {
                            folders: { f1: "默认收藏", f2: "待看" },
                            favorited: comicId === "c1" ? ["f1"] : []
                        };
                    },
                    loadComics: async (page, folder) => {
                        if (this.loadData("token") === "expired") throw "Login expired";
                        const list = this.loadData("favs_" + folder) ?? [];
                        return { comics: list, maxPage: 1 };
                    },
                    addOrDelFavorite: async (comicId, folderId, isAdding) => {
                        if (this.loadData("token") === "expired") throw "Login expired";
                        const key = "favs_" + folderId;
                        let list = this.loadData(key) ?? [];
                        if (isAdding) list.push({ id: comicId, title: "Title " + comicId, subTitle: "Author" });
                        else list = list.filter(c => c.id !== comicId);
                        this.saveData(key, list);
                        return "ok";
                    }
                }
                comic = {
                    loadInfo: async (id) => ({
                        title: "Title " + id,
                        tags: { "作者": ["むちまろ"] },
                        chapters: { One: { ep1: "第1话" } }
                    }),
                    loadEp: async () => ({ images: [] })
                }
            }"#;
        let ImportOutcome::Loaded(_, info) =
            manager.install(script.into(), Origin::Local, false, 1, &HashSet::new())?
        else {
            anyhow::bail!("missing sync source");
        };
        let id = SourceId("sync".into());
        assert!(info.descriptor.capabilities.account_login);
        assert!(info.descriptor.capabilities.favorites);
        assert!(info.descriptor.capabilities.favorites_multi_folder);
        assert!(!info.account_status.logged_in);

        let detail = manager.detail(&ComicId {
            source_id: id.clone(),
            raw_id: "c1".into(),
        })?;
        assert_eq!(detail.summary.subtitle.as_deref(), Some("むちまろ"));

        let status = manager.login(&id, "alice", "secret")?;
        assert!(status.logged_in);
        assert_eq!(status.username.as_deref(), Some("alice"));

        assert!(info.descriptor.capabilities.favorites_can_add_folder);
        assert!(info.descriptor.capabilities.favorites_can_delete_folder);
        manager
            .store()
            .save_data("sync", "token", &Value::from("expired"))?;
        manager.add_favorite_folder(&id, "新建")?;
        manager
            .store()
            .save_data("sync", "token", &Value::from("expired"))?;
        manager.delete_favorite_folder(&id, "f3")?;
        assert!(manager.store().load_data("sync", "folder")?.is_none());
        manager.add_or_del_favorite(&id, "c1", Some("f1"), true)?;
        // Simulate token expiry and confirm automatic re-login retries transparently.
        manager
            .db
            .save_data("sync", "token", &Value::from("expired"))?;
        let folders = manager.favorite_folders(&id, Some("c1"))?;
        assert_eq!(folders.folders.len(), 2);
        assert_eq!(folders.favorited, vec!["f1"]);

        let page = manager.favorite_comics(&id, Some("f1"), 1, None)?;
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].subtitle.as_deref(), Some("Author"));

        let (status, remote_err) = manager.logout(&id)?;
        assert_eq!(remote_err, None);
        assert!(!status.logged_in);
        assert_eq!(status.username, None);
        Ok(())
    })
}

#[test]
fn managed_scripts_are_single_safe_windows_filenames() -> Result<()> {
    assert_eq!(script_filename("copy_Manga-2.0")?, "copy_Manga-2.0.js");
    for key in [
        "", " ", "local", "LOCAL", "..", "../x", r"a\b", "C:foo", "a%2fb", "x:ads", "con",
        "aux.txt", "LPT1", "a.", "a?", "x\0",
    ] {
        assert!(script_filename(key).is_err(), "{key:?}");
    }
    Ok(())
}

#[test]
fn compares_versions_numerically() {
    assert!(newer_version("v1.10.0", "1.9.2"));
    assert!(!newer_version("1.2", "1.2.0"));
    assert!(!newer_version("1.0", "2.0"));
    assert!(newer_version("1.2", "1.2-rc.1"));
    assert!(!newer_version("1.2.0+other", "1.2"));
}

#[test]
fn retired_workers_cannot_read_or_mutate_state() -> Result<()> {
    with_installed(|manager, record, _| {
        let id = &record.id;
        let pending = HashSet::new();
        let script = SCRIPT.replace(
            "settings={",
            r#"settings={
            write:{callback:async()=>{await Promise.resolve(); this.saveData("key","stale")}},
            remove:{callback:async()=>this.deleteData("key")},
            read:{callback:async()=>this.loadData("key")},
            setting:{callback:async()=>this.saveSetting("base","stale")},
            readSetting:{callback:async()=>this.loadSetting("base")},"#,
        );
        let replace = || {
            manager.change(
                Change::Replace {
                    source_id: id.clone(),
                    script: script.clone(),
                    catalog: None,
                },
                2,
                &pending,
            )
        };
        let check = |old: &VeneraSource, expected: Option<Value>| -> Result<()> {
            let epoch = manager.db.cache_generation("demo")?;
            for key in ["write", "remove", "read", "setting", "readSetting"] {
                let error = manager
                    .runtime
                    .block_on(old.run_setting_callback(key))
                    .err()
                    .with_context(|| format!("retired {key} succeeded"))?;
                assert!(
                    error.to_string().contains("漫画源已停用或已替换"),
                    "{key}: {error}"
                );
                assert_eq!(manager.store().load_data("demo", "key")?, expected);
                assert_eq!(
                    manager.store().load_setting("demo", "base")?,
                    Some("fresh".into())
                );
                assert_eq!(manager.db.cache_generation("demo")?, epoch);
            }
            Ok(())
        };
        replace()?;
        let old = manager.source(id)?;
        replace()?;
        manager.set(id, "base", Some(&"fresh".into()))?;
        manager.store().save_data("demo", "key", &"fresh".into())?;
        check(&old, Some("fresh".into()))?;
        let updated = manager.installed()?.remove(0);
        let old = manager.source(id)?;
        manager.change(Change::Toggle(updated.clone()), 3, &pending)?;
        check(&old, Some("fresh".into()))?;
        manager.change(Change::Toggle(manager.installed()?.remove(0)), 4, &pending)?;
        let old = manager.source(id)?;
        manager.change(Change::Remove(updated), 5, &pending)?;
        check(&old, None)
    })
}

#[test]
fn pending_blocks_toggle_and_remove_before_any_side_effect() -> Result<()> {
    with_installed(|manager, record, _| {
        let pending = HashSet::from([record.id.clone()]);
        let source = manager.source(&record.id)?;
        for change in [
            Change::Toggle(record.clone()),
            Change::Remove(record.clone()),
        ] {
            let err = manager
                .change(change, 2, &pending)
                .err()
                .context("pending mutation")?;
            assert!(err.to_string().contains("正在启动"));
            assert_eq!(manager.installed()?, std::slice::from_ref(&record));
            assert!(manager.source(&record.id)?.same_worker(&source));
            assert_eq!(fs::read_to_string(manager.managed_path(&record)?)?, SCRIPT);
        }
        Ok(())
    })
}

#[test]
fn restore_cannot_republish_after_disable_or_remove() -> Result<()> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    for (remove, direct_db) in [(false, false), (true, false), (false, true), (true, true)] {
        with_installed(|manager, record, _| {
            let mut manager = manager.clone();
            manager.unload(&record.id)?;
            let listener = manager
                .runtime
                .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
            manager.use_loopback(listener.local_addr()?)?;
            fs::write(
                manager.managed_path(&record)?,
                SCRIPT.replace(
                    "settings={",
                    r#"
                async init() {
                    const response = await Network.get("https://demo/start");
                    if (response.body === "write") this.saveData("late", true);
                }
                settings={"#,
                ),
            )?;
            std::thread::scope(|scope| -> Result<()> {
                let restore = scope.spawn(|| manager.restore(&record));
                // Block inside init until the competing transaction has committed.
                let mut socket = manager.runtime.block_on(async {
                    let (mut socket, _) =
                        tokio::time::timeout(std::time::Duration::from_secs(5), listener.accept())
                            .await??;
                    BufReader::new(&mut socket)
                        .read_line(&mut String::new())
                        .await?;
                    anyhow::Ok(socket)
                })?;
                let starting = manager
                    .starting()
                    .get(&record.id)
                    .cloned()
                    .context("missing starting store")?;
                let body = if direct_db {
                    // Bypass the manager so only the final DB check can catch this race.
                    if remove {
                        assert!(manager.db.remove_installed_source("demo")?);
                    } else {
                        assert!(manager.db.set_installed_source_enabled("demo", false)?);
                    }
                    ""
                } else {
                    let change = if remove {
                        Change::Remove(record.clone())
                    } else {
                        Change::Toggle(record.clone())
                    };
                    manager.change(change, 2, &HashSet::new())?;
                    assert!(starting.load_data("demo", "late").is_err());
                    "write"
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                manager
                    .runtime
                    .block_on(socket.write_all(response.as_bytes()))?;
                assert!(
                    restore
                        .join()
                        .map_err(|_| anyhow::anyhow!("restore panicked"))?
                        .is_err()
                );
                assert!(manager.source(&record.id).is_err());
                assert!(starting.save_data("demo", "late", &true.into()).is_err());
                assert_eq!(manager.store().load_data("demo", "late")?, None);
                assert!(manager.installed()?.iter().all(|r| !r.enabled));
                Ok(())
            })
        })?;
    }
    Ok(())
}

#[test]
fn failed_logins_publish_settings_and_auth_epochs() -> Result<()> {
    with_installed(|manager, record, _| {
        let id = &record.id;
        let script = SCRIPT.replace(
            "settings={",
            r#"
            account={
                login:()=>{this.saveSetting("base","changed"); throw "password failed"},
                loginWithCookies:{fields:["session"],validate:()=>{
                    this.deleteData("account"); throw "cookies failed"
                }}
            }
            settings={"#,
        );
        manager.change(
            Change::Replace {
                source_id: id.clone(),
                script,
                catalog: None,
            },
            2,
            &HashSet::new(),
        )?;
        let before = manager.source_and_epoch(id)?.epoch;
        let error = manager
            .login(id, "alice", "pw")
            .err()
            .context("password login succeeded")?;
        assert!(error.to_string().contains("password failed"));
        assert_eq!(manager.settings(id)?["base"], "changed");
        let next = manager.source_and_epoch(id)?.epoch;
        assert!(next > before);
        assert_eq!(next, manager.db.cache_generation("demo")?);
        manager
            .store()
            .save_data("demo", "account", &serde_json::json!(["old"]))?;
        let error = manager
            .login_with_cookies(id, vec!["new".into()])
            .err()
            .context("cookie login succeeded")?;
        assert!(error.to_string().contains("cookies failed"));
        assert!(!manager.account_status_from_db(id, true).logged_in);
        assert!(manager.source_and_epoch(id)?.epoch > next);
        assert_eq!(
            manager.source_and_epoch(id)?.epoch,
            manager.db.cache_generation("demo")?
        );
        Ok(())
    })
}

#[test]
fn check_update_reports_catalog_failure_without_fallback() -> Result<()> {
    with_installed(|manager, record, _| {
        let mut manager = manager.clone();
        let listener = manager
            .runtime
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
        manager.use_loopback(listener.local_addr()?)?;
        let server = manager.runtime.spawn(serve(listener));
        let error = manager
            .change(
                check_update(
                    &record,
                    &[
                        "https://demo/offline/index.json",
                        "https://demo/other/index.json",
                    ],
                ),
                2,
                &HashSet::new(),
            )
            .err()
            .context("missing catalog error")?;
        server.abort();
        assert!(error.to_string().contains("503"), "{error}");
        Ok(())
    })
}

#[test]
fn removal_failure_keeps_script_worker_and_metadata_until_commit() -> Result<()> {
    with_installed(|manager, record, _| {
        let id = &record.id;
        let path = manager.managed_path(&record)?;
        let old = manager.source_and_epoch(id)?;
        let comic = ComicId {
            source_id: id.clone(),
            raw_id: "book".into(),
        };
        let chapter = manager.detail(&comic)?.chapters[0].id.clone();
        manager
            .runtime
            .block_on(manager.load_chapter_pages(&comic, &chapter))?;
        let check_cache = |present| {
            assert_eq!(
                manager
                    .metadata
                    .details
                    .contains(&(comic.clone(), old.epoch)),
                present
            );
            assert_eq!(
                manager
                    .metadata
                    .pages
                    .contains(&(comic.clone(), chapter.clone(), old.epoch)),
                present
            );
        };
        check_cache(true);
        // Fail precisely at the DB boundary. Even before rollback the file must exist.
        let result = manager.remove(record.clone(), |key| {
            assert_eq!(key, "demo");
            assert_eq!(fs::read_to_string(&path)?, SCRIPT);
            Err(koma_storage::StorageError::DatabaseLockPoisoned.into())
        });
        assert!(
            result
                .err()
                .context("remove committed")?
                .is::<koma_storage::StorageError>()
        );
        assert_eq!(fs::read_to_string(&path)?, SCRIPT);
        assert_eq!(manager.installed()?, std::slice::from_ref(&record));
        assert!(old.source.same_worker(&manager.source(id)?));
        check_cache(true);
        manager
            .runtime
            .block_on(old.source.run_setting_callback("reset"))?;
        assert_eq!(manager.settings(id)?["base"], "reset");
        manager.change(Change::Remove(record), 3, &HashSet::new())?;
        assert!(!path.exists());
        check_cache(false);
        Ok(())
    })
}

#[test]
fn cross_origin_302_requires_confirmation_and_drops_catalog_trust() -> Result<()> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    with_installed(|manager, mut record, _| {
        // Use the normal redirect-following transport with two local origins.
        let repo = manager.runtime.block_on(TcpListener::bind("127.0.0.1:0"))?;
        let mirror = manager.runtime.block_on(TcpListener::bind("127.0.0.1:0"))?;
        let index = format!("http://{}/custom/index.json", repo.local_addr()?);
        let original = format!("http://{}/custom/upgrade.js", repo.local_addr()?);
        let target = format!("http://{}/custom/upgrade.js", mirror.local_addr()?);
        let response = format!(
            "HTTP/1.1 302 Found\r\nLocation: {target}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
        );
        let redirects = manager.runtime.spawn(async move {
            for _ in 0..2 {
                let (mut socket, _) = repo.accept().await?;
                BufReader::new(&mut socket)
                    .read_line(&mut String::new())
                    .await?;
                socket.write_all(response.as_bytes()).await?;
            }
            io::Result::Ok(())
        });
        let server = manager.runtime.spawn(serve(mirror));
        record.source_url = Some(original.clone());
        manager.db.commit_source_install(
            &record,
            Some(&index),
            &HashMap::new(),
            &HashMap::new(),
        )?;
        manager
            .store()
            .save_data("demo", "token", &"secret".into())?;
        let pending = HashSet::new();
        let old = manager.source(&record.id)?;
        let install = Change::Install {
            entry: SourceCatalogEntry {
                catalog_url: index.clone(),
                download_url: original,
                ..catalog_entry("3")
            },
            overwrite: true,
        };
        for change in [install, check_update(&record, &[])] {
            let direct = matches!(change, Change::CheckUpdate { .. });
            let ImportOutcome::NeedsReplaceConfirmation {
                script, catalog, ..
            } = manager.change(change, 2, &pending)?
            else {
                anyhow::bail!("redirect inherited catalog trust")
            };
            let origin = catalog.as_ref().context("missing effective URL")?;
            assert_eq!(origin.catalog_url, target);
            assert_eq!(origin.download_url, target);
            assert!(old.same_worker(&manager.source(&record.id)?));
            assert_eq!(manager.installed()?, std::slice::from_ref(&record));
            assert_eq!(manager.db.source_catalog("demo")?.as_ref(), Some(&index));
            assert_eq!(
                manager.store().load_data("demo", "token")?,
                Some("secret".into())
            );
            if direct {
                manager.change(
                    Change::ConfirmUpdate {
                        record: record.clone(),
                        script,
                        catalog,
                    },
                    3,
                    &pending,
                )?;
            }
        }
        manager.runtime.block_on(redirects)??;
        server.abort();
        let updated = manager.installed()?.remove(0);
        assert_eq!(updated.version, "3");
        assert_eq!(updated.source_url, Some(target));
        assert_eq!(manager.db.source_catalog("demo")?, None);
        Ok(())
    })
}
