(() => {
    "use strict";

    if (window.__kmEditor) {
        return;
    }

    function sendMsg(msg) {
        try {
            window.chrome.webview.postMessage(msg);
        } catch (_) {}
    }

    const root = document.getElementById("km-editor");
    if (!root || typeof window.Squire !== "function" || !window.DOMPurify) {
        sendMsg("editor-action:failed");
        return;
    }

    const INLINE_VIRTUAL_PREFIX = "https://kitemail.invalid/compose-inline/";
    const INLINE_SCHEME_PREFIX = "kitemail-inline://";
    const ALLOWED_URI_REGEXP =
        /^(?:https?:|mailto:|data:image\/(?:png|jpeg|jpg|gif|webp);base64,|kitemail-inline:\/\/)/i;
    const FORBID_TAGS = [
        "script",
        "style",
        "iframe",
        "object",
        "embed",
        "form",
        "input",
        "button",
        "textarea",
        "select",
        "meta",
        "link",
        "base",
    ];
    const FORBID_ATTR = [
        "onerror",
        "onload",
        "onclick",
        "ondblclick",
        "onmouseover",
        "onmouseout",
        "onmouseenter",
        "onmouseleave",
        "onfocus",
        "onblur",
        "onkeydown",
        "onkeyup",
        "onkeypress",
        "onchange",
        "oninput",
        "onsubmit",
        "oncontextmenu",
        "onpaste",
    ];

    function sanitizeHtmlToFragment(html) {
        return window.DOMPurify.sanitize(String(html || ""), {
            RETURN_DOM_FRAGMENT: true,
            ALLOWED_URI_REGEXP,
            FORBID_TAGS,
            FORBID_ATTR,
            ALLOW_DATA_ATTR: true,
        });
    }

    function rewriteInlineToVirtual(html, sessionGen) {
        const gen = String(sessionGen || 0);
        return String(html || "").replace(
            /kitemail-inline:\/\/(\d+)/gi,
            INLINE_VIRTUAL_PREFIX + gen + "/$1"
        );
    }

    function normalizeVirtualToInline(html) {
        return String(html || "")
            .replace(
                /https:\/\/kitemail\.invalid\/compose-inline\/\d+\/(\d+)/gi,
                INLINE_SCHEME_PREFIX + "$1"
            )
            .replace(/\u200B/g, "");
    }

    const NAMED_CSS_COLORS = Object.freeze({
        transparent: [0, 0, 0, 0],
        black: [0, 0, 0, 1],
        white: [255, 255, 255, 1],
        gray: [128, 128, 128, 1],
        grey: [128, 128, 128, 1],
        darkgray: [169, 169, 169, 1],
        darkgrey: [169, 169, 169, 1],
        dimgray: [105, 105, 105, 1],
        dimgrey: [105, 105, 105, 1],
        lightgray: [211, 211, 211, 1],
        lightgrey: [211, 211, 211, 1],
        silver: [192, 192, 192, 1],
        gainsboro: [220, 220, 220, 1],
        whitesmoke: [245, 245, 245, 1],
        snow: [255, 250, 250, 1],
        ghostwhite: [248, 248, 255, 1],
        aliceblue: [240, 248, 255, 1],
        ivory: [255, 255, 240, 1],
        beige: [245, 245, 220, 1],
        linen: [250, 240, 230, 1],
        seashell: [255, 245, 238, 1],
        oldlace: [253, 245, 230, 1],
        floralwhite: [255, 250, 240, 1],
        mintcream: [245, 255, 250, 1],
        azure: [240, 255, 255, 1],
        darkslategray: [47, 79, 79, 1],
        darkslategrey: [47, 79, 79, 1],
        slategray: [112, 128, 144, 1],
        slategrey: [112, 128, 144, 1],
        lightslategray: [119, 136, 153, 1],
        lightslategrey: [119, 136, 153, 1],
        red: [255, 0, 0, 1],
        blue: [0, 0, 255, 1],
        green: [0, 128, 0, 1],
        yellow: [255, 255, 0, 1],
        orange: [255, 165, 0, 1],
        purple: [128, 0, 128, 1],
        teal: [0, 128, 128, 1],
        navy: [0, 0, 128, 1],
        maroon: [128, 0, 0, 1],
        olive: [128, 128, 0, 1],
        cyan: [0, 255, 255, 1],
        aqua: [0, 255, 255, 1],
        magenta: [255, 0, 255, 1],
        fuchsia: [255, 0, 255, 1],
        pink: [255, 192, 203, 1],
        gold: [255, 215, 0, 1],
        crimson: [220, 20, 60, 1],
        indigo: [75, 0, 130, 1],
        brown: [165, 42, 42, 1],
    });

    const SYSTEM_COLOR_KEYWORDS = new Set([
        "inherit",
        "initial",
        "unset",
        "revert",
        "revert-layer",
        "currentcolor",
        "transparent",
        "none",
        "canvas",
        "canvastext",
        "window",
        "windowtext",
        "field",
        "fieldtext",
        "buttonface",
        "buttontext",
        "highlight",
        "highlighttext",
        "graytext",
        "mark",
        "marktext",
        "-webkit-text",
        "-moz-default-color",
        "-moz-default-background-color",
    ]);

    function clampByte(n) {
        return Math.min(255, Math.max(0, Math.round(n)));
    }

    function clampUnit(n) {
        return Math.min(1, Math.max(0, n));
    }

    function isCssVarOrSystemColor(val) {
        const v = String(val || "")
            .replace(/!\s*important\s*$/i, "")
            .trim()
            .toLowerCase();
        if (!v) return false;
        if (v.includes("var(")) return true;
        return SYSTEM_COLOR_KEYWORDS.has(v);
    }

    function parseAlphaToken(token) {
        if (!token) return 1;
        const t = token.trim();
        if (t.endsWith("%")) {
            const num = parseFloat(t.slice(0, -1));
            return Number.isFinite(num) ? clampUnit(num / 100) : NaN;
        }
        const num = parseFloat(t);
        return Number.isFinite(num) ? clampUnit(num) : NaN;
    }

    function parseRgbChannel(token) {
        const t = token.trim();
        if (t.endsWith("%")) {
            const num = parseFloat(t.slice(0, -1));
            return Number.isFinite(num) ? clampByte(num * 2.55) : NaN;
        }
        const num = parseFloat(t);
        return Number.isFinite(num) ? clampByte(num) : NaN;
    }

    function parseHueDegrees(token) {
        const t = token.trim().toLowerCase();
        let num;
        if (t.endsWith("deg")) {
            num = parseFloat(t.slice(0, -3));
        } else if (t.endsWith("rad")) {
            num = (parseFloat(t.slice(0, -3)) * 180) / Math.PI;
        } else if (t.endsWith("turn")) {
            num = parseFloat(t.slice(0, -4)) * 360;
        } else if (t.endsWith("grad")) {
            num = parseFloat(t.slice(0, -4)) * 0.9;
        } else {
            num = parseFloat(t);
        }
        if (!Number.isFinite(num)) return NaN;
        return ((num % 360) + 360) % 360;
    }

    function hslToRgb(hDeg, s, l) {
        const c = (1 - Math.abs(2 * l - 1)) * s;
        const hp = hDeg / 60;
        const x = c * (1 - Math.abs((hp % 2) - 1));
        let r1 = 0;
        let g1 = 0;
        let b1 = 0;
        if (hp >= 0 && hp < 1) {
            r1 = c;
            g1 = x;
        } else if (hp < 2) {
            r1 = x;
            g1 = c;
        } else if (hp < 3) {
            g1 = c;
            b1 = x;
        } else if (hp < 4) {
            g1 = x;
            b1 = c;
        } else if (hp < 5) {
            r1 = x;
            b1 = c;
        } else {
            r1 = c;
            b1 = x;
        }
        const m = l - c / 2;
        return [clampByte((r1 + m) * 255), clampByte((g1 + m) * 255), clampByte((b1 + m) * 255)];
    }

    function splitColorFuncArgs(inner) {
        const slashParts = inner.split("/");
        if (slashParts.length > 2) return null;
        const channelsPart = slashParts[0].trim();
        const channels = channelsPart.includes(",")
            ? channelsPart.split(",").map((p) => p.trim()).filter(Boolean)
            : channelsPart.split(/\s+/).filter(Boolean);
        if (slashParts.length === 2) {
            if (channels.length !== 3) return null;
            return { channels, alphaToken: slashParts[1].trim() };
        }
        if (channels.length === 3) {
            return { channels, alphaToken: null };
        }
        if (channels.length === 4) {
            return { channels: channels.slice(0, 3), alphaToken: channels[3] };
        }
        return null;
    }

    function parseCssColor(raw) {
        if (!raw) return null;
        const v = String(raw)
            .replace(/!\s*important\s*$/i, "")
            .trim()
            .toLowerCase();
        if (!v) return null;
        if (Object.prototype.hasOwnProperty.call(NAMED_CSS_COLORS, v)) {
            const tuple = NAMED_CSS_COLORS[v];
            return { r: tuple[0], g: tuple[1], b: tuple[2], a: tuple[3] };
        }
        const hexMatch = v.match(/^#([0-9a-f]{3}|[0-9a-f]{4}|[0-9a-f]{6}|[0-9a-f]{8})$/);
        if (hexMatch) {
            const h = hexMatch[1];
            if (h.length === 3 || h.length === 4) {
                const r = parseInt(h[0] + h[0], 16);
                const g = parseInt(h[1] + h[1], 16);
                const b = parseInt(h[2] + h[2], 16);
                const a = h.length === 4 ? parseInt(h[3] + h[3], 16) / 255 : 1;
                return { r, g, b, a };
            }
            const r = parseInt(h.slice(0, 2), 16);
            const g = parseInt(h.slice(2, 4), 16);
            const b = parseInt(h.slice(4, 6), 16);
            const a = h.length === 8 ? parseInt(h.slice(6, 8), 16) / 255 : 1;
            return { r, g, b, a };
        }
        const rgbMatch = v.match(/^rgba?\(([^)]+)\)$/);
        if (rgbMatch) {
            const parsed = splitColorFuncArgs(rgbMatch[1]);
            if (!parsed) return null;
            const r = parseRgbChannel(parsed.channels[0]);
            const g = parseRgbChannel(parsed.channels[1]);
            const b = parseRgbChannel(parsed.channels[2]);
            const a = parsed.alphaToken !== null ? parseAlphaToken(parsed.alphaToken) : 1;
            if (!Number.isFinite(r) || !Number.isFinite(g) || !Number.isFinite(b) || !Number.isFinite(a)) {
                return null;
            }
            return { r, g, b, a };
        }
        const hslMatch = v.match(/^hsla?\(([^)]+)\)$/);
        if (hslMatch) {
            const parsed = splitColorFuncArgs(hslMatch[1]);
            if (!parsed) return null;
            const hDeg = parseHueDegrees(parsed.channels[0]);
            const sRaw = parseFloat(parsed.channels[1]);
            const lRaw = parseFloat(parsed.channels[2]);
            const a = parsed.alphaToken !== null ? parseAlphaToken(parsed.alphaToken) : 1;
            if (!Number.isFinite(hDeg) || !Number.isFinite(sRaw) || !Number.isFinite(lRaw) || !Number.isFinite(a)) {
                return null;
            }
            const rgb = hslToRgb(hDeg, clampUnit(sRaw / 100), clampUnit(lRaw / 100));
            return { r: rgb[0], g: rgb[1], b: rgb[2], a };
        }
        return null;
    }

    function extractColorFromBackgroundShorthand(raw) {
        const direct = parseCssColor(raw);
        if (direct) return direct;
        const s = String(raw || "");
        const patterns = [
            /rgba?\([^)]*\)/i,
            /hsla?\([^)]*\)/i,
            /#(?:[0-9a-f]{8}|[0-9a-f]{6}|[0-9a-f]{4}|[0-9a-f]{3})\b/i,
        ];
        for (const pat of patterns) {
            const m = s.match(pat);
            if (m) {
                const c = parseCssColor(m[0]);
                if (c) return c;
            }
        }
        const tokens = s.split(/\s+/);
        for (const tok of tokens) {
            const c = parseCssColor(tok);
            if (c) return c;
        }
        return null;
    }

    function shouldStripPastedBg(raw) {
        if (!raw) return false;
        const s = String(raw);
        if (/url\s*\(/i.test(s) || /var\s*\(/i.test(s) || isCssVarOrSystemColor(s)) {
            return true;
        }
        const c = extractColorFromBackgroundShorthand(s);
        if (!c) return false;
        if (c.a <= 0.05) return true;
        const chroma = Math.max(c.r, c.g, c.b) - Math.min(c.r, c.g, c.b);
        const luma = (0.2126 * c.r + 0.7152 * c.g + 0.0722 * c.b) / 255;
        return chroma <= 32 || luma < 0.25 || (luma > 0.94 && chroma <= 45);
    }

    function shouldStripPastedFg(raw) {
        if (!raw) return false;
        const s = String(raw);
        if (isCssVarOrSystemColor(s)) return true;
        const c = parseCssColor(s);
        if (!c) return false;
        if (c.a <= 0.05) return true;
        const chroma = Math.max(c.r, c.g, c.b) - Math.min(c.r, c.g, c.b);
        const luma = (0.2126 * c.r + 0.7152 * c.g + 0.0722 * c.b) / 255;
        return chroma <= 32 || luma < 0.12 || luma > 0.88;
    }

    function stripPasteThemeColors(node) {
        if (!node) return;
        if (node.nodeType === 1) {
            const style = node.style;
            if (style) {
                const bgImg = style.getPropertyValue("background-image");
                if (bgImg && /url\s*\(/i.test(bgImg)) {
                    style.removeProperty("background-image");
                }
                const bg = style.getPropertyValue("background");
                if (bg && shouldStripPastedBg(bg)) {
                    style.removeProperty("background");
                }
                const bgColor = style.getPropertyValue("background-color");
                if (bgColor && shouldStripPastedBg(bgColor)) {
                    style.removeProperty("background-color");
                }
                const fg = style.getPropertyValue("color");
                if (fg && shouldStripPastedFg(fg)) {
                    style.removeProperty("color");
                }
                if (style.getPropertyValue("color-scheme")) {
                    style.removeProperty("color-scheme");
                }
                if (node.hasAttribute("style") && style.length === 0) {
                    node.removeAttribute("style");
                }
            }
            if (node.hasAttribute("background")) {
                node.removeAttribute("background");
            }
            if (
                node.hasAttribute("bgcolor") &&
                shouldStripPastedBg(node.getAttribute("bgcolor"))
            ) {
                node.removeAttribute("bgcolor");
            }
            if (
                node.tagName === "FONT" &&
                node.hasAttribute("color") &&
                shouldStripPastedFg(node.getAttribute("color"))
            ) {
                node.removeAttribute("color");
            }
        }
        let child = node.firstChild;
        while (child) {
            stripPasteThemeColors(child);
            child = child.nextSibling;
        }
    }

    function escapeAttr(val) {
        return String(val || "")
            .replace(/&/g, "&amp;")
            .replace(/"/g, "&quot;")
            .replace(/</g, "&lt;")
            .replace(/>/g, "&gt;");
    }

    function escapeText(val) {
        return String(val || "")
            .replace(/&/g, "&amp;")
            .replace(/</g, "&lt;")
            .replace(/>/g, "&gt;");
    }

    function safeHref(raw) {
        const trimmed = String(raw || "").trim();
        if (/^(https?:|mailto:)/i.test(trimmed)) {
            return trimmed;
        }
        return null;
    }

    function extractSingleHttpUrl(text) {
        const trimmed = String(text || "").trim();
        if (trimmed.length <= 10) return null;
        if (!/^https?:\/\//i.test(trimmed)) return null;
        if (/[\s<>"')]/.test(trimmed)) return null;
        return trimmed;
    }

    const editor = new window.Squire(root, {
        blockTag: "div",
        sanitizeToDOMFragment: (html) => sanitizeHtmlToFragment(html),
    });

    let currentSessionGen = 0;
    let currentDocVersion = 0;
    let suppressChange = false;
    let isComposing = false;
    let dirtySinceSync = false;
    let lastSyncedHtml = "";
    let editorLocale = "zh";
    let changeTimer = null;
    let lastFormatJson = "";
    let lastEditableFocus = null;
    let menuOpen = false;
    let ctxMenu = null;
    let savedRange = null;
    let blurSavedRange = null;

    const I18N = {
        zh: {
            cut: "剪切",
            copy: "复制",
            paste: "粘贴",
            pastePlain: "粘贴为纯文本",
            selectAll: "全选",
            clearFormat: "清除格式",
            codePlaceholder: "代码",
            th1: "标题 1",
            th2: "标题 2",
            td1: "内容 1",
            td2: "内容 2",
            imageAlt: "图片",
        },
        en: {
            cut: "Cut",
            copy: "Copy",
            paste: "Paste",
            pastePlain: "Paste as plain text",
            selectAll: "Select all",
            clearFormat: "Clear formatting",
            codePlaceholder: "Code",
            th1: "Header 1",
            th2: "Header 2",
            td1: "Cell 1",
            td2: "Cell 2",
            imageAlt: "Image",
        },
    };

    function t(key) {
        const table = editorLocale === "en" ? I18N.en : I18N.zh;
        return table[key] || I18N.zh[key] || key;
    }

    function saveUndoSnapshot() {
        try {
            if (typeof editor.saveUndoState === "function") {
                editor.saveUndoState();
            }
        } catch (_) {}
    }

    function updatePlaceholderVisibility() {
        const text = (root.textContent || "").replace(/\u200B/g, "").trim();
        const hasRich = Boolean(root.querySelector("img,hr,table"));
        const isEmpty = !text && !hasRich;
        if (root.classList.contains("km-empty") !== isEmpty) {
            if (isEmpty) {
                root.classList.add("km-empty");
            } else {
                root.classList.remove("km-empty");
            }
        }
    }

    function exportHtml() {
        return normalizeVirtualToInline(editor.getHTML());
    }

    function visibleTextLength() {
        const raw = (root.innerText || root.textContent || "").replace(/\u200B/g, "");
        return raw.replace(/\s+/g, "").length;
    }

    function cancelScheduledChange() {
        if (changeTimer !== null) {
            clearTimeout(changeTimer);
            changeTimer = null;
        }
    }

    function flushChangeNow(force) {
        cancelScheduledChange();
        updatePlaceholderVisibility();
        if (suppressChange) return;
        const html = exportHtml();
        if (!force && !dirtySinceSync && html === lastSyncedHtml) {
            return;
        }
        dirtySinceSync = false;
        lastSyncedHtml = html;
        const textLen = visibleTextLength();
        sendMsg(
            "editor-change:" +
                JSON.stringify({
                    docVersion: currentDocVersion,
                    html,
                    textLen,
                })
        );
    }

    function scheduleChange() {
        updatePlaceholderVisibility();
        if (suppressChange || isComposing) return;
        cancelScheduledChange();
        const approxSize = root.innerHTML ? root.innerHTML.length : 0;
        const delay = approxSize >= 200000 ? 80 : 16;
        changeTimer = setTimeout(() => {
            changeTimer = null;
            flushChangeNow();
        }, delay);
    }

    function currentHeadingLevel() {
        for (const tag of ["H1", "H2", "H3"]) {
            if (editor.hasFormat(tag) || findClosestBlockInEditor(tag)) {
                return Number(tag[1]);
            }
        }
        return 0;
    }

    function findClosestBlockInEditor(tagName) {
        try {
            const sel = window.getSelection();
            if (!sel || !sel.rangeCount) return null;
            let node = sel.anchorNode;
            while (node && node !== root) {
                if (node.nodeType === 1 && node.tagName === tagName) {
                    return node;
                }
                node = node.parentNode;
            }
        } catch (_) {}
        return null;
    }

    function isRangeValid(range) {
        return Boolean(
            range &&
                root.contains(range.startContainer) &&
                root.contains(range.endContainer)
        );
    }

    function getLiveSelectionRange() {
        try {
            const sel = window.getSelection();
            if (!sel || !sel.rangeCount) return null;
            const range = sel.getRangeAt(0).cloneRange();
            return isRangeValid(range) ? range : null;
        } catch (_) {
            return null;
        }
    }

    function captureSelectionRange() {
        const range = getLiveSelectionRange();
        if (range) {
            savedRange = range;
        }
        return range;
    }

    function snapshotBlurSelection() {
        const range =
            getLiveSelectionRange() ||
            (isRangeValid(savedRange) ? savedRange.cloneRange() : null);
        if (range) {
            savedRange = range;
            blurSavedRange = range.cloneRange();
        }
    }

    function applySelectionRange(range) {
        if (!isRangeValid(range)) return false;
        try {
            const cloned = range.cloneRange();
            editor.setSelection(cloned);
            const sel = window.getSelection();
            if (sel) {
                sel.removeAllRanges();
                sel.addRange(cloned.cloneRange());
            }
            savedRange = cloned.cloneRange();
            return true;
        } catch (_) {
            return false;
        }
    }

    function createFallbackCaretRange() {
        const range = document.createRange();
        const boundary = root.querySelector('[data-km-sig="1"], [data-km-quote="1"]');
        if (boundary) {
            let topBoundary = boundary;
            while (topBoundary.parentNode && topBoundary.parentNode !== root) {
                topBoundary = topBoundary.parentNode;
            }
            const prev = topBoundary.previousSibling;
            if (!prev) {
                const block = document.createElement("div");
                block.innerHTML = "<br>";
                root.insertBefore(block, topBoundary);
                range.setStart(block, 0);
                range.collapse(true);
                return range;
            }
            if (prev.nodeType === 1) {
                range.selectNodeContents(prev);
                range.collapse(false);
            } else {
                range.setStartAfter(prev);
                range.collapse(true);
            }
            return range;
        }
        const last = root.lastChild;
        if (last) {
            if (last.nodeType === 1) {
                range.selectNodeContents(last);
                range.collapse(false);
            } else {
                range.setStartAfter(last);
                range.collapse(true);
            }
        } else {
            range.setStart(root, 0);
            range.collapse(true);
        }
        return range;
    }

    function restoreSelectionForCommand() {
        let target = null;
        if (isRangeValid(blurSavedRange)) {
            target = blurSavedRange.cloneRange();
            blurSavedRange = null;
        } else if (document.activeElement === root) {
            target = getLiveSelectionRange();
        }
        if (!target && isRangeValid(savedRange)) {
            target = savedRange.cloneRange();
        }
        if (!target) {
            target = createFallbackCaretRange();
        }
        editor.focus();
        applySelectionRange(target);
        return target;
    }

    function emitFormatState(force) {
        let selectedText = "";
        try {
            selectedText = editor.getSelectedText() || "";
        } catch (_) {}
        const payload = {
            bold: Boolean(editor.hasFormat("B") || editor.hasFormat("STRONG")),
            italic: Boolean(editor.hasFormat("I") || editor.hasFormat("EM")),
            underline: Boolean(editor.hasFormat("U")),
            strike: Boolean(
                editor.hasFormat("S") ||
                    editor.hasFormat("STRIKE") ||
                    editor.hasFormat("DEL")
            ),
            ul: Boolean(editor.hasFormat("UL")),
            ol: Boolean(editor.hasFormat("OL")),
            blockquote: Boolean(editor.hasFormat("BLOCKQUOTE")),
            codeBlock: Boolean(editor.hasFormat("PRE") || findClosestBlockInEditor("PRE")),
            heading: currentHeadingLevel(),
            hasSelection: selectedText.length > 0,
            selectedText: selectedText.length > 200 ? selectedText.slice(0, 200) : selectedText,
        };
        const json = JSON.stringify(payload);
        if (!force && json === lastFormatJson) return;
        lastFormatJson = json;
        sendMsg("editor-state:" + json);
    }

    function reportEditableFocus(focused) {
        const next = Boolean(focused);
        if (lastEditableFocus === next) return;
        lastEditableFocus = next;
        sendMsg("editable-focus:" + (next ? "1" : "0"));
    }

    function setMenuOpen(open) {
        const next = Boolean(open);
        if (menuOpen === next) return;
        menuOpen = next;
        sendMsg("menu-open:" + (next ? "1" : "0"));
    }

    function closeContextMenu() {
        if (ctxMenu) {
            ctxMenu.remove();
            ctxMenu = null;
        }
        setMenuOpen(false);
    }

    function showContextMenu(event) {
        if (!event.isTrusted) return;
        event.preventDefault();
        event.stopPropagation();
        closeContextMenu();

        const selected = (() => {
            try {
                return editor.getSelectedText() || "";
            } catch (_) {
                return "";
            }
        })();
        const hasSel = selected.length > 0;
        const items = [
            {
                label: t("cut"),
                disabled: !hasSel,
                onClick: () => {
                    try {
                        sendMsg("copy-selection:" + selected);
                        document.execCommand("delete");
                        dirtySinceSync = true;
                        flushChangeNow(true);
                    } catch (_) {}
                },
            },
            {
                label: t("copy"),
                disabled: !hasSel,
                onClick: () => sendMsg("copy-selection:" + selected),
            },
            {
                label: t("paste"),
                onClick: () => sendMsg("editor-action:paste-native"),
            },
            {
                label: t("pastePlain"),
                onClick: () => sendMsg("editor-action:paste-plain"),
            },
            { sep: true },
            {
                label: t("selectAll"),
                onClick: () => {
                    try {
                        const range = document.createRange();
                        range.selectNodeContents(root);
                        const sel = window.getSelection();
                        sel.removeAllRanges();
                        sel.addRange(range);
                        emitFormatState(true);
                    } catch (_) {}
                },
            },
            {
                label: t("clearFormat"),
                onClick: () => {
                    execCommand("clearFormat", null);
                },
            },
        ];

        const menu = document.createElement("div");
        menu.className = "km-ctx-menu";
        for (const item of items) {
            if (item.sep) {
                const sep = document.createElement("div");
                sep.className = "km-ctx-sep";
                menu.appendChild(sep);
                continue;
            }
            const btn = document.createElement("button");
            btn.type = "button";
            btn.textContent = item.label;
            if (item.disabled) {
                btn.disabled = true;
            } else {
                btn.addEventListener("mousedown", (e) => {
                    e.preventDefault();
                    e.stopPropagation();
                });
                btn.addEventListener("click", (e) => {
                    e.preventDefault();
                    e.stopPropagation();
                    closeContextMenu();
                    item.onClick();
                    editor.focus();
                });
            }
            menu.appendChild(btn);
        }

        document.body.appendChild(menu);
        const rect = menu.getBoundingClientRect();
        const maxLeft = Math.max(8, window.innerWidth - rect.width - 8);
        const maxTop = Math.max(8, window.innerHeight - rect.height - 8);
        menu.style.left = Math.min(Math.max(8, event.clientX), maxLeft) + "px";
        menu.style.top = Math.min(Math.max(8, event.clientY), maxTop) + "px";
        ctxMenu = menu;
        setMenuOpen(true);
    }

    function insertPlainTextAtCaret(text) {
        const lines = String(text || "").replace(/\r\n/g, "\n").split("\n");
        let html = "";
        for (let i = 0; i < lines.length; i++) {
            if (i > 0) html += "<br>";
            html += escapeText(lines[i]);
        }
        editor.insertHTML(html);
    }

    function toggleHeading(level) {
        const targetLevel = Number(level) || 0;
        const currentLevel = currentHeadingLevel();
        const targetTag =
            targetLevel <= 0 || targetLevel === currentLevel
                ? "DIV"
                : "H" + Math.min(Math.max(targetLevel, 1), 3);
        editor.modifyBlocks((frag) => {
            const children = Array.from(frag.childNodes);
            for (const child of children) {
                if (child.nodeType !== 1) continue;
                const tag = child.tagName;
                if (
                    tag === "DIV" ||
                    tag === "P" ||
                    tag === "H1" ||
                    tag === "H2" ||
                    tag === "H3"
                ) {
                    if (tag === targetTag) continue;
                    const replacement = document.createElement(targetTag);
                    while (child.firstChild) {
                        replacement.appendChild(child.firstChild);
                    }
                    frag.replaceChild(replacement, child);
                }
            }
            return frag;
        });
    }

    function toggleCodeBlock() {
        const existingPre = findClosestBlockInEditor("PRE");
        if (existingPre) {
            saveUndoSnapshot();
            const div = document.createElement("div");
            div.textContent = existingPre.textContent || "";
            if (!div.textContent) div.innerHTML = "<br>";
            existingPre.parentNode.replaceChild(div, existingPre);
            return;
        }
        const selected = editor.getSelectedText() || "";
        const content = selected ? escapeText(selected) : escapeText(t("codePlaceholder"));
        editor.insertHTML(
            '<pre style="margin:0 0 12px;padding:8px 10px;background:rgba(128,128,128,.12);border-radius:4px;overflow:auto;font-family:Consolas,monospace"><code>' +
                content +
                "</code></pre><div><br></div>"
        );
    }

    function replaceSignatureInDom(sigHtml, aboveQuote) {
        const existing = root.querySelector('[data-km-sig="1"]');
        const trimmed = String(sigHtml || "").trim();
        if (!trimmed) {
            if (existing) {
                saveUndoSnapshot();
                existing.remove();
            }
            return;
        }
        const frag = sanitizeHtmlToFragment(
            rewriteInlineToVirtual(trimmed, currentSessionGen)
        );
        saveUndoSnapshot();
        if (existing) {
            existing.replaceWith(frag);
            return;
        }
        const quote = root.querySelector('[data-km-quote="1"]');
        if (aboveQuote && quote && quote.parentNode) {
            quote.parentNode.insertBefore(frag, quote);
        } else {
            root.appendChild(frag);
        }
    }

    function execCommand(cmd, arg) {
        if (cmd !== "replaceSignature" && cmd !== "removeInlineImage") {
            restoreSelectionForCommand();
        }
        switch (cmd) {
            case "bold":
                if (editor.hasFormat("B") || editor.hasFormat("STRONG")) {
                    editor.removeBold();
                } else {
                    editor.bold();
                }
                break;
            case "italic":
                if (editor.hasFormat("I") || editor.hasFormat("EM")) {
                    editor.removeItalic();
                } else {
                    editor.italic();
                }
                break;
            case "underline":
                if (editor.hasFormat("U")) {
                    editor.removeUnderline();
                } else {
                    editor.underline();
                }
                break;
            case "strike":
                if (
                    editor.hasFormat("S") ||
                    editor.hasFormat("STRIKE") ||
                    editor.hasFormat("DEL")
                ) {
                    editor.removeStrikethrough();
                } else {
                    editor.strikethrough();
                }
                break;
            case "heading":
                toggleHeading(arg);
                break;
            case "color":
                editor.setTextColor(arg ? String(arg) : null);
                break;
            case "clearFormat":
                editor.removeAllFormatting();
                break;
            case "ul":
                if (editor.hasFormat("UL")) {
                    editor.removeList();
                } else {
                    editor.makeUnorderedList();
                }
                break;
            case "ol":
                if (editor.hasFormat("OL")) {
                    editor.removeList();
                } else {
                    editor.makeOrderedList();
                }
                break;
            case "quote":
                if (editor.hasFormat("BLOCKQUOTE")) {
                    editor.decreaseQuoteLevel();
                } else {
                    editor.increaseQuoteLevel();
                }
                break;
            case "codeBlock":
                toggleCodeBlock();
                break;
            case "hr":
                editor.insertHTML(
                    '<hr style="border:0;border-top:1px solid #d4d4d8;margin:12px 0"><div><br></div>'
                );
                break;
            case "table":
                editor.insertHTML(
                    '<table style="border-collapse:collapse;margin:0 0 12px;width:100%;max-width:560px">' +
                        '<thead><tr>' +
                        '<th style="border:1px solid #d4d4d8;padding:6px 10px;background:rgba(128,128,128,.1);text-align:left">' +
                        escapeText(t("th1")) +
                        '</th>' +
                        '<th style="border:1px solid #d4d4d8;padding:6px 10px;background:rgba(128,128,128,.1);text-align:left">' +
                        escapeText(t("th2")) +
                        '</th>' +
                        '</tr></thead>' +
                        '<tbody><tr>' +
                        '<td style="border:1px solid #d4d4d8;padding:6px 10px">' +
                        escapeText(t("td1")) +
                        '</td>' +
                        '<td style="border:1px solid #d4d4d8;padding:6px 10px">' +
                        escapeText(t("td2")) +
                        '</td>' +
                        '</tr></tbody></table><div><br></div>'
                );
                break;
            case "link": {
                const url = safeHref(arg && arg.url);
                if (!url) return;
                const text = String((arg && arg.text) || "").trim();
                const selected = (() => {
                    try {
                        return editor.getSelectedText() || "";
                    } catch (_) {
                        return "";
                    }
                })();
                if (selected && (!text || text === selected)) {
                    editor.makeLink(url);
                } else {
                    const label = escapeText(text || url);
                    editor.insertHTML(
                        '<a href="' + escapeAttr(url) + '">' + label + "</a>"
                    );
                }
                break;
            }
            case "insertInlineImage": {
                const id = Number(arg && arg.id);
                const gen = Number((arg && arg.sessionGen) || currentSessionGen);
                const alt = escapeAttr((arg && arg.alt) || t("imageAlt"));
                if (!id) return;
                editor.insertHTML(
                    '<img src="' +
                        INLINE_VIRTUAL_PREFIX +
                        gen +
                        "/" +
                        id +
                        '" data-km-inline-id="' +
                        id +
                        '" alt="' +
                        alt +
                        '" style="max-width:100%;height:auto">'
                );
                break;
            }
            case "removeInlineImage": {
                const id = String(arg);
                const imgs = root.querySelectorAll(
                    'img[data-km-inline-id="' + id + '"], img[src$="/' + id + '"]'
                );
                let removed = false;
                for (const img of imgs) {
                    const attrId = img.getAttribute("data-km-inline-id");
                    const src = img.getAttribute("src") || "";
                    if (
                        attrId === id ||
                        (src.startsWith(INLINE_VIRTUAL_PREFIX) &&
                            src.endsWith("/" + id)) ||
                        src === INLINE_SCHEME_PREFIX + id
                    ) {
                        if (!removed) {
                            saveUndoSnapshot();
                            removed = true;
                        }
                        img.remove();
                    }
                }
                break;
            }
            case "insertHtmlAtCaret": {
                const html = rewriteInlineToVirtual(String(arg || ""), currentSessionGen);
                editor.insertHTML(html);
                break;
            }
            case "pasteHtml": {
                const html = rewriteInlineToVirtual(String(arg || ""), currentSessionGen);
                editor.insertHTML(html, true);
                break;
            }
            case "insertPlainText": {
                insertPlainTextAtCaret(String(arg || ""));
                break;
            }
            case "replaceSignature": {
                replaceSignatureInDom(arg && arg.html, Boolean(arg && arg.aboveQuote));
                break;
            }
            default:
                return;
        }
        if (cmd !== "replaceSignature" && cmd !== "removeInlineImage") {
            const after = (() => {
                try {
                    const r = editor.getSelection();
                    return isRangeValid(r) ? r.cloneRange() : null;
                } catch (_) {
                    return null;
                }
            })();
            editor.focus();
            if (after) {
                applySelectionRange(after);
            } else {
                captureSelectionRange();
            }
        }
        dirtySinceSync = true;
        emitFormatState(true);
        flushChangeNow(false);
    }

    function applyAppearance(opts) {
        if (!opts) return;
        const r = document.documentElement;
        r.style.colorScheme = opts.dark ? "dark" : "light";
        if (opts.bg) r.style.setProperty("--km-bg", opts.bg);
        if (opts.fg) r.style.setProperty("--km-fg", opts.fg);
        if (opts.muted) r.style.setProperty("--km-muted", opts.muted);
        if (opts.border) r.style.setProperty("--km-border", opts.border);
        if (opts.accent) r.style.setProperty("--km-accent", opts.accent);
        if (opts.zoom) r.style.zoom = String(opts.zoom) + "%";
        if (opts.fontSize) r.style.setProperty("--km-font-size", String(opts.fontSize) + "px");
        if (opts.uiMenuPx) r.style.setProperty("--km-ui-menu", String(opts.uiMenuPx) + "px");
        if (opts.locale === "en" || opts.locale === "zh") {
            editorLocale = opts.locale;
        }
        if (typeof opts.placeholder === "string") {
            root.setAttribute("data-placeholder", opts.placeholder);
        }
    }

    function focusStartOfEditor() {
        editor.focus();
        try {
            const first = root.firstChild || root;
            const range = document.createRange();
            if (first.nodeType === 1) {
                range.setStart(first, 0);
            } else {
                range.setStart(root, 0);
            }
            range.collapse(true);
            blurSavedRange = null;
            applySelectionRange(range);
        } catch (_) {}
    }

    document.addEventListener("selectionchange", () => {
        if (document.activeElement === root) {
            captureSelectionRange();
        }
    });

    editor.addEventListener("input", () => {
        blurSavedRange = null;
        dirtySinceSync = true;
        captureSelectionRange();
        scheduleChange();
    });
    editor.addEventListener("pathChange", () => emitFormatState(false));
    editor.addEventListener("select", () => emitFormatState(false));
    editor.addEventListener("cursor", () => emitFormatState(false));
    editor.addEventListener("willPaste", (event) => {
        const detail = event && event.detail;
        if (detail && detail.fragment) {
            stripPasteThemeColors(detail.fragment);
        }
    });

    root.addEventListener("mousedown", () => {
        blurSavedRange = null;
    });
    root.addEventListener("compositionstart", () => {
        isComposing = true;
        blurSavedRange = null;
    });
    root.addEventListener("compositionend", () => {
        isComposing = false;
        dirtySinceSync = true;
        flushChangeNow(false);
    });
    root.addEventListener("blur", () => {
        snapshotBlurSelection();
        flushChangeNow(false);
        reportEditableFocus(false);
    });
    root.addEventListener("focus", () => {
        if (isRangeValid(blurSavedRange)) {
            applySelectionRange(blurSavedRange);
        }
        reportEditableFocus(true);
        emitFormatState(false);
    });
    root.addEventListener("mouseup", () => {
        captureSelectionRange();
        emitFormatState(false);
    });
    root.addEventListener("keyup", () => {
        captureSelectionRange();
        emitFormatState(false);
    });

    root.addEventListener(
        "keydown",
        (event) => {
            if (event.key === "Escape" && menuOpen) {
                event.preventDefault();
                event.stopPropagation();
                closeContextMenu();
                return;
            }
            if (!(event.ctrlKey || event.metaKey) || event.altKey) {
                blurSavedRange = null;
                return;
            }
            const k = String(event.key || "").toLowerCase();
            if (k === "enter") {
                event.preventDefault();
                event.stopPropagation();
                flushChangeNow(true);
                sendMsg("editor-action:send");
            } else if (k === "s") {
                event.preventDefault();
                event.stopPropagation();
                flushChangeNow(true);
                sendMsg("editor-action:save-draft");
            } else if (k === "k" && !event.shiftKey) {
                event.preventDefault();
                event.stopPropagation();
                snapshotBlurSelection();
                const sel = (() => {
                    try {
                        return editor.getSelectedText() || "";
                    } catch (_) {
                        return "";
                    }
                })();
                sendMsg("editor-action:open-link:" + sel);
            } else if (k === "x" && event.shiftKey) {
                event.preventDefault();
                event.stopPropagation();
                execCommand("strike", null);
            } else {
                blurSavedRange = null;
            }
        },
        true
    );

    root.addEventListener(
        "paste",
        (event) => {
            const cd = event.clipboardData;
            if (!cd) return;
            const items = cd.items ? Array.from(cd.items) : [];
            const hasFile =
                (cd.files && cd.files.length > 0) ||
                items.some((item) => item && item.kind === "file");
            const plain = cd.getData("text/plain") || "";
            const html = cd.getData("text/html") || "";
            if (hasFile || (!plain && !html)) {
                event.preventDefault();
                event.stopPropagation();
                sendMsg("editor-action:paste-native");
                return;
            }
            const selected = (() => {
                try {
                    return editor.getSelectedText() || "";
                } catch (_) {
                    return "";
                }
            })();
            const url = extractSingleHttpUrl(plain);
            if (
                url &&
                selected.trim().length > 0 &&
                selected.indexOf("\n") === -1 &&
                selected.indexOf("\r") === -1
            ) {
                event.preventDefault();
                event.stopPropagation();
                editor.makeLink(url);
                dirtySinceSync = true;
                emitFormatState(true);
                flushChangeNow(true);
            }
        },
        true
    );

    root.addEventListener(
        "dragover",
        (event) => {
            if (event.dataTransfer && Array.from(event.dataTransfer.types || []).includes("Files")) {
                event.preventDefault();
            }
        },
        true
    );
    root.addEventListener(
        "drop",
        (event) => {
            if (event.dataTransfer && event.dataTransfer.files && event.dataTransfer.files.length > 0) {
                event.preventDefault();
                event.stopPropagation();
            }
        },
        true
    );

    root.addEventListener(
        "click",
        (event) => {
            if (!event.isTrusted) return;
            const target = event.target;
            const anchor =
                target && target.closest ? target.closest("a[href]") : null;
            if (!anchor) return;
            if (event.ctrlKey || event.metaKey) {
                const href = safeHref(anchor.getAttribute("href"));
                if (href) {
                    event.preventDefault();
                    event.stopPropagation();
                    sendMsg("open-link:" + href);
                }
            }
        },
        true
    );

    document.addEventListener("contextmenu", (event) => showContextMenu(event), true);
    document.addEventListener(
        "mousedown",
        (event) => {
            if (ctxMenu && !ctxMenu.contains(event.target)) {
                closeContextMenu();
            }
        },
        true
    );
    window.addEventListener("blur", () => {
        snapshotBlurSelection();
        closeContextMenu();
        reportEditableFocus(false);
    });

    window.__kmEditor = {
        setHtml(html, sessionGen, docVersion, focusTop) {
            currentSessionGen = Number(sessionGen) || 0;
            currentDocVersion = Number(docVersion) || 0;
            savedRange = null;
            blurSavedRange = null;
            isComposing = false;
            suppressChange = true;
            cancelScheduledChange();
            try {
                const safeHtml = rewriteInlineToVirtual(html, currentSessionGen);
                editor.setHTML(safeHtml || "<div><br></div>");
            } finally {
                suppressChange = false;
            }
            dirtySinceSync = false;
            lastSyncedHtml = exportHtml();
            updatePlaceholderVisibility();
            emitFormatState(true);
            sendMsg("editor-action:ready");
            if (focusTop) {
                focusStartOfEditor();
            }
        },
        exec(cmd, arg) {
            execCommand(cmd, arg);
        },
        updateAppearance(opts) {
            applyAppearance(opts);
        },
        focus() {
            const target = isRangeValid(blurSavedRange)
                ? blurSavedRange.cloneRange()
                : !getLiveSelectionRange() && isRangeValid(savedRange)
                  ? savedRange.cloneRange()
                  : null;
            blurSavedRange = null;
            editor.focus();
            if (target) {
                applySelectionRange(target);
            }
            emitFormatState(false);
        },
        flush() {
            const html = exportHtml();
            if (dirtySinceSync || html !== lastSyncedHtml) {
                flushChangeNow(true);
            }
        },
    };

    updatePlaceholderVisibility();
    sendMsg("editor-action:ready");
})();
