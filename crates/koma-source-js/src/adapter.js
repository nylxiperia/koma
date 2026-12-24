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

function __metadata(s) {
    ComicSource.sources[s.key] = s;
    return {
        descriptor: {
            id: s.key,
            name: s.name,
            version: String(s.version),
            kind: "venera_js",
            capabilities: {
                explore: !!s.explore?.length,
                latest: typeof s.latest?.load === "function" || typeof s.latest?.loadNext === "function",
                categories: !!s.category,
                search: !!s.search,
                downloadable: !!s.comic?.loadEp,
            },
        },
        settings: __entries(s.settings).map(__setting),
        explore: (s.explore ?? []).map(({ title, type }, index) => ({ index, title, kind: type })),
        search: (s.search?.optionList ?? []).map((g) => ({
            label: g.label ?? "",
            options: __choices(g.options),
        })),
    };
}

async function __initialize(s, strict) {
    const key = s.key;
    try {
        await s.init?.();
    } catch (e) {
        if (strict || e instanceof SourceStateError) throw e;
        console.warn("init", e);
    }
    if (s.key !== key) throw new Error("source key changed during init");
}

function __remote(url) {
    return { kind: "remote_url", source_id: __koma_source.key, url };
}
function __summary(c, id = c.id) {
    if (id == null || c.title == null) throw new Error("missing comic id or title");
    const tags = Array.isArray(c.tags) ? c.tags : __entries(c.tags).flatMap(([, values]) => values);
    return {
        id: { source_id: __koma_source.key, raw_id: String(id) },
        title: String(c.title),
        subtitle: c.subtitle ?? c.subTitle ?? null,
        cover: c.cover ? __remote(c.cover) : null,
        tags: tags.filter((t) => t != null).map(String),
    };
}
function __paged(result, page) {
    return {
        items: (result.comics ?? result).map((c) => __summary(c)),
        page,
        max_page: result.maxPage ?? null,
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
    const cursor = args.pop();
    const page = args[args.length - 1];
    if (typeof spec?.load === "function") return __paged(await spec.load(...args), page);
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
    const info = await s.comic.loadInfo(id);
    const chapters = [];
    function add(chapterId, title, group) {
        chapters.push({
            id: String(chapterId),
            title: String(title),
            group,
            order: chapters.length,
            page_count: null,
            is_downloaded: false,
        });
    }
    if (info.chapters == null) add(implicitSingle, "正文", null);
    for (const [key, value] of __entries(info.chapters)) {
        if (value && typeof value === "object") {
            for (const [chapter, title] of __entries(value)) add(chapter, title, String(key));
        } else add(key, value, null);
    }
    const authorTags = __entries(info.tags)
        .filter(([k]) => /^(作者|authors?|artists?)$/i.test(k))
        .flatMap(([, v]) => v);
    const authors = info.authors ?? info.author ?? authorTags;
    return {
        summary: __summary(info, id),
        description: info.description ?? null,
        authors: [authors].flat().filter(Boolean).map(String),
        chapters,
    };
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
            if (thumbnail || attempt || !config.onLoadFailed) throw e;
            config = (await config.onLoadFailed()) ?? {};
        }
    }
}

async function __koma_call(op, args) {
    const s = __koma_source;
    switch (op) {
        case "initialize":
            await __initialize(s, args[0]);
            return null;
        case "explore":
            return __explore(...args);
        case "catalog":
            return __categories(s);
        case "latest":
            return __feed(s.latest, args);
        case "category":
            return __feed(s.categoryComics, args);
        case "search":
            return __feed(s.search, args);
        case "detail":
            return __detail(s, ...args);
        case "pages": {
            const result = await s.comic.loadEp(...args);
            return (result.images ?? result).map((url, index) => ({
                index,
                location: __remote(url),
                width: null,
                height: null,
            }));
        }
        case "image":
            return __image(s, ...args);
        case "callback":
            await s.settings[args[0]].callback();
            return null;
        default:
            throw new Error("unknown source operation");
    }
}
