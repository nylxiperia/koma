((SourceStateError, sendMessage, __buffer, __modify, race) => (joinLogin) => {
let __koma_source, __declaredCapabilities;

// Normalize ordered Maps and objects before crossing the JSON boundary.
function __entries(value) {
    return value instanceof Map ? Array.from(value) : Object.entries(value ?? {});
}
function __choices(options) {
    return (options ?? []).map((option) => {
        if (typeof option === "object")
            return {
                value: String(option.value),
                label: String(option.text ?? option.label ?? option.value),
            };
        const text = String(option),
            split = text.indexOf("-");
        return split < 0
            ? { value: text, label: text }
            : { value: text.slice(0, split), label: text.slice(split + 1) };
    });
}
function __setting([key, spec]) {
    let kind;
    switch (spec?.type) {
        case "select":
            kind = { Select: { options: __choices(spec.options) } };
            break;
        case "switch":
            kind = "Switch";
            break;
        case "callback":
            kind = { Callback: { button_text: spec.buttonText ?? spec.title ?? key } };
            break;
        default:
            kind = { Input: { validator: typeof spec?.validator === "string" ? spec.validator : null } };
    }
    return {
        key,
        title: spec?.title ?? key,
        kind,
        default_value: typeof spec === "object" ? (spec?.default ?? null) : spec,
    };
}

function __favoriteCapabilities(fav) {
    return {
        favorites: typeof fav?.loadComics === "function" || typeof fav?.loadNext === "function",
        favorites_multi_folder: !!fav?.multiFolder,
        favorites_can_add_folder: typeof fav?.addFolder === "function",
        favorites_can_delete_folder: typeof fav?.deleteFolder === "function",
        favorites_modifiable: typeof fav?.addOrDelFavorite === "function",
    };
}

function __metadata(s) {
    __koma_source = s;
    ComicSource.sources[s.key] = s;
    const cookieFields = Array.isArray(s.account?.loginWithCookies?.fields)
        ? s.account.loginWithCookies.fields.map(String)
        : [];
    const hasPasswordLogin = typeof s.account?.login === "function";
    const hasCookieLogin =
        !hasPasswordLogin &&
        cookieFields.length > 0 &&
        typeof s.account?.loginWithCookies?.validate === "function";
    __declaredCapabilities = {
        explore: !!s.explore?.length,
        latest: typeof s.latest?.load === "function" || typeof s.latest?.loadNext === "function",
        categories: !!s.category,
        search: !!s.search,
        downloadable: !!s.comic?.loadEp,
        account_login: hasPasswordLogin,
        account_cookies: hasCookieLogin,
        account_webview: !!s.account?.loginWithWebview,
        ...__favoriteCapabilities(s.favorites),
    };
    return {
        descriptor: {
            id: s.key,
            name: s.name,
            version: String(s.version),
            kind: "venera_js",
            capabilities: __declaredCapabilities,
        },
        settings: __entries(s.settings).map(__setting),
        explore: (s.explore ?? []).map(({ title, type }, index) => ({ index, title, kind: type })),
        search: (s.search?.optionList ?? []).map((g) => ({
            label: g.label ?? "",
            options: __choices(g.options),
        })),
        account: {
            has_password_login: hasPasswordLogin,
            cookie_fields: hasCookieLogin ? cookieFields : [],
            has_webview_login: !!s.account?.loginWithWebview,
            has_logout: typeof s.account?.logout === "function",
            register_url:
                typeof s.account?.registerWebsite === "string"
                    ? s.account.registerWebsite
                    : null,
        },
    };
}

async function __initialize(s, strict) {
    const key = s.key;
    let initialized = false;
    try {
        await s.init?.();
        initialized = true;
        if (
            typeof s.account?.login !== "function" &&
            typeof s.account?.loginWithCookies?.validate === "function"
        ) {
            const saved = s.loadData("account");
            if (Array.isArray(saved) && saved.length > 0) {
                const ok = await s.account.loginWithCookies.validate(saved.map(String));
                if (!ok) {
                    clearCredentials(s);
                }
            }
        }
    } catch (e) {
        if (strict || e instanceof SourceStateError) throw e;
        console.warn("init", e);
    }
    if (s.key !== key) throw new Error("source key changed during init");
    // Some scripts install favorites during init. Never turn a previously
    // declared cloud feature into local storage when login or setup fails.
    const capabilities = { ...__declaredCapabilities, favorites_unconfirmed: !initialized };
    const current = __favoriteCapabilities(s.favorites);
    for (const name of Object.keys(current)) {
        capabilities[name] ||= current[name];
    }
    return capabilities;
}

function __clear_all_cookies() {
    sendMessage({ method: "cookie", function: "clear_all" });
}

function clearCredentials(s) {
    let failed = false, first;
    for (const clean of [() => s.deleteData("account"), () => s.deleteData("token"), __clear_all_cookies]) {
        try {
            clean();
        } catch (error) {
            if (!failed) first = error;
            failed = true;
        }
    }
    if (failed) throw first;
}

function __remote(url) {
    return { kind: "remote_url", source_id: __koma_source.key, url };
}
function __authors(c) {
    const authorTags = Array.isArray(c.tags)
        ? []
        : __entries(c.tags)
              .filter(([k]) => /^(作者|authors?|artists?)$/i.test(k))
              .flatMap(([, v]) => v);
    const raw = c.authors ?? c.author ?? authorTags;
    return [raw].flat().filter(Boolean).map(String);
}
function __summary(c, id = c.id) {
    if (id == null || c.title == null) throw new Error("missing comic id or title");
    const tags = Array.isArray(c.tags) ? c.tags : __entries(c.tags).flatMap(([, values]) => values);
    let subtitle = c.subtitle ?? c.subTitle ?? null;
    if (subtitle != null) {
        subtitle = String(subtitle).trim() || null;
    }
    if (!subtitle) {
        const authors = __authors(c);
        if (authors.length) subtitle = authors.join(" · ");
    }
    return {
        id: { source_id: __koma_source.key, raw_id: String(id) },
        title: String(c.title),
        subtitle,
        cover: c.cover ? __remote(c.cover) : null,
        tags: tags.filter((t) => t != null).map(String),
    };
}
function __paged(result, page) {
    const rawMax = result.maxPage;
    const max_page =
        rawMax == null || !Number.isFinite(Number(rawMax))
            ? null
            : Math.max(1, Math.floor(Number(rawMax)));
    return {
        items: (result.comics ?? result).map((c) => __summary(c)),
        page,
        max_page,
        next_cursor: result.next == null ? null : String(result.next),
    };
}
function __section(title, comics, more) {
    return {
        title: title ?? "",
        comics: comics.map((c) => __summary(c)),
        view_more_target: more == null ? null : typeof more === "string" ? more : JSON.stringify(more),
    };
}
async function __feed(spec, args) {
    const cursor = args[args.length - 1];
    const loadArgs = args.slice(0, -1);
    const page = loadArgs[loadArgs.length - 1];
    if (typeof spec?.load === "function") return __paged(await spec.load(...loadArgs), page);
    if (typeof spec?.loadNext === "function") return __paged(await spec.loadNext(cursor ?? null), page);
    throw new Error("missing feed loader");
}

async function __explore(pageIndex, page, cursor) {
    const spec = __koma_source.explore[pageIndex];
    if (spec.type === "multiPageComicList") return { Paged: await __feed(spec, [page, cursor]) };
    const result = spec.type === "singlePageWithMultiPart" ? await spec.load() : await spec.load(page);
    switch (spec.type) {
        case "singlePageWithMultiPart":
            return { Sections: __entries(result).map(([name, list]) => __section(name, list)) };
        case "multiPartPage":
            return { Sections: result.map((p) => __section(p.title, p.comics, p.viewMore)) };
        case "mixed": {
            const sections = [];
            let pending = [];
            function flush() {
                if (pending.length) sections.push(__section("", pending));
                pending = [];
            }
            for (const item of result.data) {
                if (item?.id != null) {
                    pending.push(item);
                    continue;
                }
                flush();
                if (Array.isArray(item)) sections.push(__section("", item));
                else if (item?.comics) sections.push(__section(item.title, item.comics, item.viewMore));
                else if (typeof item === "string") sections.push(__section(item, []));
                else if (item?.title) sections.push(__section(item.title, [], item.viewMore));
            }
            flush();
            return { Sections: sections };
        }
        default:
            throw new Error("unsupported explore page");
    }
}

async function __categories(s) {
    if (!s.category) return null;
    const groups = [];
    for (const part of s.category.parts ?? []) {
        const loader = part.loader ?? part.load;
        const loaded = typeof loader === "function" ? await loader.call(part) : part;
        if (loaded == null) continue;
        const entries = Array.isArray(loaded)
            ? loaded
            : typeof loaded.categories === "function"
              ? await loaded.categories()
              : (loaded.categories ?? []);
        const params = loaded.categoryParams ?? part.categoryParams;
        groups.push({
            name: part.name ?? "",
            items: entries.map((item, i) => {
                const route = item.target;
                const target = typeof route === "string" ? route : route?.param;
                const attributes = route?.attributes ?? null;
                const param = attributes?.param ?? item.param ?? params?.[i];
                return {
                    label: String(item.label ?? item.name ?? item),
                    target: target == null ? null : String(target),
                    attributes,
                    param: param == null ? null : String(param),
                    triggers_search: (route?.action ?? item.itemType ?? part.itemType) === "search",
                };
            }),
        });
    }
    const option_groups = (s.categoryComics?.optionList ?? []).map((g) => ({
        options: __choices(g.options),
        show_when: g.showWhen ?? null,
        not_show_when: g.notShowWhen ?? null,
    }));
    return { title: s.category.title ?? s.name, groups, option_groups };
}

async function __detail(s, id, implicitSingle) {
    const info = await __with_relogin(s, () => s.comic.loadInfo(id));
    const chapters = [];
    function add(chapterId, title, group) {
        chapters.push({
            id: String(chapterId),
            title: String(title),
            group,
            order: chapters.length,
            page_count: null,
        });
    }
    if (info.chapters == null) add(implicitSingle, "正文", null);
    for (const [key, value] of __entries(info.chapters)) {
        if (value && typeof value === "object") {
            for (const [chapter, title] of __entries(value)) add(chapter, title, String(key));
        } else add(key, value, null);
    }
    const authors = __authors(info);
    const summary = __summary(info, id);
    return {
        summary,
        description: info.description ?? null,
        authors,
        chapters,
    };
}

let __auth_gen = 0;
let __logout_in_progress = 0;

function __is_login_expired(err) {
    const msg = String(err?.message ?? err ?? "").toLowerCase();
    return msg.includes("login expired") || msg.includes("token is expired");
}

async function __relogin(s, gen) {
    if (__logout_in_progress || gen !== __auth_gen) return false;
    if (typeof s.account?.login !== "function") return false;
    return joinLogin(async (start) => {
        await start;
        if (__logout_in_progress || gen !== __auth_gen) return false;
        const saved = s.loadData("account");
        if (!Array.isArray(saved) || saved.length < 2) return false;
        await s.account.login(String(saved[0]), String(saved[1]));
        return !__logout_in_progress && gen === __auth_gen;
    });
}

async function __with_relogin(s, fn) {
    const gen = __auth_gen;
    try {
        return await fn();
    } catch (e) {
        if (
            __is_login_expired(e) &&
            (await __relogin(s, gen)) &&
            !__logout_in_progress && gen === __auth_gen
        ) {
            return await fn();
        }
        throw e;
    }
}

async function __favorite_folders(s, comicId) {
    if (!s.favorites?.multiFolder || typeof s.favorites?.loadFolders !== "function") {
        return { folders: [], favorited: [] };
    }
    return __with_relogin(s, async () => {
        const res = await s.favorites.loadFolders(comicId ?? null);
        const folders = __entries(res?.folders).map(([id, name]) => ({
            id: String(id),
            name: String(name),
        }));
        const favorited = Array.isArray(res?.favorited) ? res.favorited.map(String) : [];
        return { folders, favorited };
    });
}

async function __favorite_comics(s, folderId, page, cursor) {
    const fav = s.favorites;
    if (!fav) throw new Error("source does not support favorites");
    return __with_relogin(s, async () => {
        if (typeof fav.loadComics === "function") {
            return __paged(await fav.loadComics(page, folderId ?? null), page);
        }
        if (typeof fav.loadNext === "function") {
            return __paged(await fav.loadNext(cursor ?? null, folderId ?? null), page);
        }
        throw new Error("missing favorites loader");
    });
}

async function __image(s, url, comic, ep) {
    const thumbnail = comic == null;
    let config =
        (thumbnail
            ? await s.comic?.onThumbnailLoad?.(url)
            : await s.comic?.onImageLoad?.(url, comic, ep)) ?? {};
    for (let attempt = 0; ; attempt++) {
        try {
            let { body, status } = await Network.fetchBytes(
                config.method ?? "GET",
                config.url ?? url,
                config.headers,
                config.data,
            );
            if (status < 200 || status >= 300) throw new Error("image HTTP status " + status);
            if (config.onResponse) body = __buffer(await config.onResponse(body));
            if (!thumbnail && config.modifyImage) body = __modify(body, config.modifyImage);
            return body;
        } catch (e) {
            if (
                e?.name === "AbortError" ||
                __is_login_expired(e) ||
                thumbnail ||
                attempt ||
                !config.onLoadFailed
            ) {
                throw e;
            }
            config = (await config.onLoadFailed()) ?? {};
        }
    }
}

async function __koma_call(op, args, cancelled) {
    const s = __koma_source;
    switch (op) {
        case "initialize":
            return __initialize(s, args[0]);
        case "explore":
            return __with_relogin(s, () => __explore(...args));
        case "catalog":
            return __with_relogin(s, () => __categories(s));
        case "latest":
            return __with_relogin(s, () => __feed(s.latest, args));
        case "category":
            return __with_relogin(s, () => __feed(s.categoryComics, args));
        case "search":
            return __with_relogin(s, () => __feed(s.search, args));
        case "detail":
            return __detail(s, ...args);
        case "pages": {
            const result = await __with_relogin(s, () => s.comic.loadEp(...args));
            return (result.images ?? result).map((url, index) => ({
                index,
                location: __remote(url),
                width: null,
                height: null,
            }));
        }
        case "image":
            return __with_relogin(s, () => __image(s, ...args));
        case "callback":
            await s.settings[args[0]].callback();
            return null;
        case "login": {
            if (typeof s.account?.login !== "function") {
                throw new Error("source does not support password login");
            }
            const gen = ++__auth_gen;
            await s.account.login(String(args[0]), String(args[1]));
            if (gen !== __auth_gen) {
                clearCredentials(s);
                throw new Error("login canceled by logout");
            }
            s.saveData("account", [String(args[0]), String(args[1])]);
            return true;
        }
        case "login_cookies": {
            const cfg = s.account?.loginWithCookies;
            if (typeof cfg?.validate !== "function") {
                throw new Error("source does not support cookie login");
            }
            const gen = ++__auth_gen;
            const values = Array.isArray(args[0]) ? args[0].map(String) : [];
            const ok = await cfg.validate(values);
            if (!ok) {
                __clear_all_cookies();
                throw new Error("cookie validation failed");
            }
            if (gen !== __auth_gen) {
                clearCredentials(s);
                throw new Error("login canceled by logout");
            }
            s.saveData("account", values);
            return true;
        }
        case "logout": {
            __logout_in_progress++;
            __auth_gen++;
            try {
                try {
                    await joinLogin();
                } catch (error) {
                    if (error?.name === "AbortError") return null;
                }
                await race([s.account?.logout?.(), cancelled]);
            } finally {
                __auth_gen++;
                __logout_in_progress--;
                clearCredentials(s);
            }
            return null;
        }
        case "is_logged":
            return !!s.isLogged;
        case "favorite_folders":
            return __favorite_folders(s, args[0]);
        case "favorite_comics":
            return __favorite_comics(s, args[0], args[1], args[2]);
        case "add_favorite_folder":
        case "delete_favorite_folder": {
            const method = op === "add_favorite_folder" ? "addFolder" : "deleteFolder";
            if (typeof s.favorites?.[method] !== "function") {
                throw new Error("source does not support " + method);
            }
            return __with_relogin(s, async () => {
                await s.favorites[method](args[0]);
                return null;
            });
        }
        case "add_or_del_favorite": {
            if (typeof s.favorites?.addOrDelFavorite !== "function") {
                throw new Error("source does not support remote favorites modification");
            }
            const [comicId, folderId, isAdding] = args;
            return __with_relogin(s, async () => {
                await s.favorites.addOrDelFavorite(comicId, folderId ?? null, !!isAdding, null);
                return null;
            });
        }
        default:
            throw new Error("unknown source operation");
    }
}

return { metadata: __metadata, call: __koma_call };
})(SourceStateError, sendMessage, __buffer, __modify, Promise.race.bind(Promise))
