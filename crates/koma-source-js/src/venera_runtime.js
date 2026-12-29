// Venera host API. Keep binary payloads as ArrayBuffers across the native boundary.
function __buffer(value) {
    if (value instanceof ArrayBuffer) return value;
    if (ArrayBuffer.isView(value))
        return value.buffer.slice(value.byteOffset, value.byteOffset + value.byteLength);
    if (Array.isArray(value)) return new Uint8Array(value).buffer;
    return value;
}

class SourceStateError extends Error {}

const sendMessage = ((__sync, __async, __convert, __buffer, SourceStateError) => function sendMessage(m) {
    switch (m.method) {
        case "load_data":
        case "save_data":
        case "delete_data":
        case "load_setting":
        case "save_setting":
        case "isLogged":
            try {
                return __sync(m);
            } catch (e) {
                throw new SourceStateError(String(e));
            }
        case "convert":
            return __convert(
                m.type,
                !!m.isEncode,
                __buffer(m.value),
                __buffer(m.key),
                __buffer(m.iv),
                m.hash,
                !!m.isString,
            );
        case "http": {
            let { data, headers, ...request } = m;
            request.headers = {};
            for (let [name, value] of Object.entries(headers ?? {}))
                if (value != null) request.headers[name] = String(value);
            if (data != null && typeof data !== "string") {
                if (data instanceof ArrayBuffer || ArrayBuffer.isView(data)) data = __buffer(data);
                else data = JSON.stringify(data);
            }
            return __async(request, data);
        }
        case "delay":
            return __async(m);
        case "compute":
            return __async({ ...m, function: String(m.function) });
        case "cookie":
            return m.function === "get" ? __async(m) : __sync(m);
        case "UI":
            return m.function === "showLoading" ? 0 : null;
        case "getLocale":
            return "zh_CN";
        case "getPlatform":
            return "windows";
        case "getClipboard":
            return Promise.resolve("");
        case "setClipboard":
            return Promise.resolve();
        default:
            return __sync(m);
    }
})(__sync, __async, __convert, __buffer, SourceStateError);

function setTimeout(callback, delay, ...args) {
    let timer = {
        active: true,
        cancel() {
            this.active = false;
        },
    };
    sendMessage({ method: "delay", time: Number(delay) || 0 })
        .then(() => {
            if (timer.active) return callback(...args);
        })
        .catch((e) => {
            if (e?.name !== "AbortError") console.error(e);
        });
    return timer;
}
function setInterval(callback, delay, ...args) {
    let timer = {
        active: true,
        cancel() {
            this.active = false;
        },
    };
    function tick() {
        if (!timer.active) return;
        callback(...args);
        if (timer.active) setTimeout(tick, delay);
    }
    setTimeout(tick, delay);
    return timer;
}
function clearTimeout(timer) {
    timer?.cancel();
}
function clearInterval(timer) {
    timer?.cancel();
}

const Convert = {
    hmac: (key, value, hash) => sendMessage({ method: "convert", type: "hmac", key, value, hash }),
    hmacString: (key, value, hash) =>
        sendMessage({ method: "convert", type: "hmac", key, value, hash, isString: true }),
    decryptAesEcb: (value, key) => sendMessage({ method: "convert", type: "aes-ecb", value, key }),
    decryptAesCbc: (value, key, iv) => sendMessage({ method: "convert", type: "aes-cbc", value, key, iv }),
    hexEncode: (value) => sendMessage({ method: "convert", type: "hex", value }),
};
for (const codec of ["Utf8", "Gbk", "Base64"]) {
    for (const prefix of ["encode", "decode"])
        Convert[prefix + codec] = (value) =>
            sendMessage({
                method: "convert",
                type: codec.toLowerCase(),
                value,
                isEncode: prefix === "encode",
            });
}
for (const type of ["md5", "sha1", "sha256", "sha512"])
    Convert[type] = (value) => sendMessage({ method: "convert", type, value, isEncode: true });

function createUuid() {
    return sendMessage({ method: "uuid" });
}
function randomInt(min, max) {
    return sendMessage({ method: "random", type: "int", min, max });
}
function randomDouble(min, max) {
    return sendMessage({ method: "random", type: "double", min, max });
}

function Cookie(fields) {
    Object.assign(this, fields);
}
const Network = {
    fetchBytes(http_method, url, headers, data) {
        return sendMessage({ method: "http", http_method, url, headers, data, bytes: true });
    },
    sendRequest(http_method, url, headers, data) {
        return sendMessage({ method: "http", http_method, url, headers, data });
    },
    setCookies(url, cookies) {
        sendMessage({ method: "cookie", function: "set", url, cookies });
    },
    getCookies(url) {
        return sendMessage({ method: "cookie", function: "get", url });
    },
    deleteCookies(url) {
        sendMessage({ method: "cookie", function: "delete", url });
    },
};
for (const verb of ["get", "post", "put", "patch", "delete"])
    Network[verb] = (url, headers, data) => Network.sendRequest(verb.toUpperCase(), url, headers, data);

async function fetch(url, options) {
    const { status, headers, body } = await Network.fetchBytes(
        options?.method ?? "GET",
        url,
        options?.headers,
        options?.body,
    );
    return {
        ok: status >= 200 && status < 300,
        status,
        headers,
        statusText: "",
        arrayBuffer: async () => body,
        text: async () => Convert.decodeUtf8(body),
        json: async () => JSON.parse(Convert.decodeUtf8(body)),
    };
}

function __element(key, doc) {
    return key == null ? null : new HtmlElement(key, doc);
}
class HtmlDocument {
    static _key = 0;
    constructor(data) {
        this.key = HtmlDocument._key++;
        this._call("parse", { data });
    }
    _call(fn, args) {
        return sendMessage({ method: "html", function: fn, key: this.key, ...args });
    }
    dispose() {
        this._call("dispose");
    }
    querySelector(query) {
        return __element(this._call("querySelector", { query }), this.key);
    }
    querySelectorAll(query) {
        return this._call("querySelectorAll", { query }).map((k) => __element(k, this.key));
    }
    getElementById(id) {
        return __element(this._call("getElementById", { id }), this.key);
    }
}
class HtmlNode {
    constructor(key, doc) {
        this.key = key;
        this.doc = doc;
    }
    _call(fn, query) {
        return sendMessage({ method: "html", function: fn, key: this.key, doc: this.doc, query });
    }
    get text() {
        return this._call("node_text");
    }
    get type() {
        return this._call("node_type");
    }
    toElement() {
        return __element(this._call("node_toElement"), this.doc);
    }
}
class HtmlElement extends HtmlNode {
    get text() {
        return this._call("getText");
    }
    get attributes() {
        return this._call("getAttributes");
    }
    get children() {
        return this._call("getChildren").map((k) => __element(k, this.doc));
    }
    get nodes() {
        return this._call("getNodes").map((k) => new HtmlNode(k, this.doc));
    }
    get innerHTML() {
        return this._call("getInnerHTML");
    }
    get parent() {
        return __element(this._call("getParent"), this.doc);
    }
    get classNames() {
        return this._call("getClassNames");
    }
    get id() {
        return this._call("getId");
    }
    get localName() {
        return this._call("getLocalName");
    }
    get previousElementSibling() {
        return __element(this._call("getPreviousSibling"), this.doc);
    }
    get nextElementSibling() {
        return __element(this._call("getNextSibling"), this.doc);
    }
    querySelector(query) {
        return __element(this._call("dom_querySelector", query), this.doc);
    }
    querySelectorAll(query) {
        return this._call("dom_querySelectorAll", query).map((k) => __element(k, this.doc));
    }
}

function log(level, title, content) {
    sendMessage({ method: "log", level, title, content: String(content) });
}
const console = {
    log: (...args) => log("info", "JS Console", args.join(" ")),
    warn: (...args) => log("warning", "JS Console", args.join(" ")),
    error: (...args) => log("error", "JS Console", args.join(" ")),
};

function Comic(fields) {
    Object.assign(this, fields);
}
function ComicDetails(fields) {
    Object.assign(this, fields);
    this.subtitle ??= fields.subTitle;
}
function Comment(fields) {
    Object.assign(this, fields);
}
function ImageLoadingConfig(fields) {
    Object.assign(this, fields);
}

class ComicSource {
    name = "";
    key = "";
    version = "";
    minAppVersion = "";
    url = "";
    translation = {};
    static sources = Object.create(null);
    loadData(data_key) {
        return sendMessage({ method: "load_data", key: this.key, data_key });
    }
    saveData(data_key, data) {
        sendMessage({ method: "save_data", key: this.key, data_key, data });
    }
    deleteData(data_key) {
        sendMessage({ method: "delete_data", key: this.key, data_key });
    }
    loadSetting(setting_key) {
        const saved = sendMessage({ method: "load_setting", key: this.key, setting_key });
        if (saved !== undefined) return saved;
        const spec = this.settings?.[setting_key];
        return spec && typeof spec === "object" ? spec.default : spec;
    }
    saveSetting(setting_key, data) {
        sendMessage({ method: "save_setting", key: this.key, setting_key, data });
    }
    get isLogged() {
        return sendMessage({ method: "isLogged", key: this.key });
    }
    translate(key) {
        return this.translation[APP.locale]?.[key] ?? key;
    }
    init() {}
}

var Image = class Image {
    constructor(key) {
        this.key = key;
    }
    _call(fn, args) {
        return sendMessage({ method: "image", function: fn, key: this.key, ...args });
    }
    get width() {
        return this._call("getWidth");
    }
    get height() {
        return this._call("getHeight");
    }
    static empty(width, height) {
        return new Image(sendMessage({ method: "image", function: "emptyImage", width, height }));
    }
    copyRange(x, y, width, height) {
        const key = this._call("copyRange", { x, y, width, height });
        return key == null ? null : new Image(key);
    }
    copyAndRotate90() {
        return new Image(this._call("copyAndRotate90"));
    }
    fillImageAt(x, y, image) {
        this._call("fillImageAt", { x, y, image: image.key });
    }
    fillImageRangeAt(x, y, image, srcX, srcY, width, height) {
        this._call("fillImageRangeAt", { x, y, image: image.key, srcX, srcY, width, height });
    }
};

const __modify = __modify_native.bind(null, Image);
delete globalThis.__modify_native;

// A headless source cannot open dialogs, the system clipboard or a browser.
const UI = {};
for (const fn of [
    "showMessage",
    "showDialog",
    "launchUrl",
    "showLoading",
    "cancelLoading",
    "showInputDialog",
    "showSelectDialog",
])
    UI[fn] = (...args) => sendMessage({ method: "UI", function: fn, args });
const appVersion = "1.6.0";
const APP = {
    version: appVersion,
    get locale() {
        return sendMessage({ method: "getLocale" });
    },
    get platform() {
        return sendMessage({ method: "getPlatform" });
    },
};
function getClipboard() {
    return sendMessage({ method: "getClipboard" });
}
function setClipboard(text) {
    return sendMessage({ method: "setClipboard", text });
}
function compute(func, ...args) {
    return sendMessage({ method: "compute", function: func, args });
}
