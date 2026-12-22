var __kmBridge = (() => {
    function sendAction(msg) {
        try {
            window.chrome.webview.postMessage(msg);
        } catch (_) {}
    }

    // ── 公共桥接辅助（防御不可信 iframe 内的 DOM Clobbering）──
    function getGetter(proto, prop) {
        const d = proto ? Object.getOwnPropertyDescriptor(proto, prop) : null;
        return d && typeof d.get === "function" ? d.get : null;
    }

    function getSetter(proto, prop) {
        const d = proto ? Object.getOwnPropertyDescriptor(proto, prop) : null;
        return d && typeof d.set === "function" ? d.set : null;
    }

    const docProto = Document.prototype;
    const nodeProto = Node.prototype;
    const elProto = Element.prototype;
    const htmlElProto = HTMLElement.prototype;
    const cssDeclProto = CSSStyleDeclaration.prototype;

    const docQuerySelector = docProto.querySelector;
    const docCreateElement = docProto.createElement;
    const docCreateTextNode = docProto.createTextNode;
    const docCreateFragment = docProto.createDocumentFragment;
    const docCreateRange = docProto.createRange;
    const docGetSelection = docProto.getSelection;
    const docGetHead = getGetter(docProto, "head");
    const docGetBody = getGetter(docProto, "body");
    const docGetElement = getGetter(docProto, "documentElement");
    const docGetScrollingElement = getGetter(docProto, "scrollingElement");
    const docGetUrl = getGetter(docProto, "URL");
    const docGetReadyState = getGetter(docProto, "readyState");

    const rangeProto = typeof Range !== "undefined" ? Range.prototype : null;
    const rangeSelectNodeContents = rangeProto ? rangeProto.selectNodeContents : null;
    const selProto = typeof Selection !== "undefined" ? Selection.prototype : null;
    const selRemoveAllRanges = selProto ? selProto.removeAllRanges : null;
    const selAddRange = selProto ? selProto.addRange : null;

    const nodeGetType = getGetter(nodeProto, "nodeType");
    const nodeGetName = getGetter(nodeProto, "nodeName");
    const nodeGetParent = getGetter(nodeProto, "parentNode");
    const nodeGetFirstChild = getGetter(nodeProto, "firstChild");
    const nodeGetNextSibling = getGetter(nodeProto, "nextSibling");
    const nodeGetPrevSibling = getGetter(nodeProto, "previousSibling");
    const nodeGetText = getGetter(nodeProto, "textContent");
    const nodeSetText = getSetter(nodeProto, "textContent");
    const nodeInsertBefore = nodeProto.insertBefore;
    const nodeAppendChild = nodeProto.appendChild;
    const nodeRemoveChild = nodeProto.removeChild;
    const nodeReplaceChild = nodeProto.replaceChild;
    const nodeCloneNode = nodeProto.cloneNode;
    const nodeContains = nodeProto.contains;
    const nodeNormalize = nodeProto.normalize;

    const elGetTagName = getGetter(elProto, "tagName");
    const elClosest = elProto.closest;
    const elMatches = elProto.matches;
    const elQuerySelector = elProto.querySelector;
    const elQuerySelectorAll = elProto.querySelectorAll;
    const elGetAttr = elProto.getAttribute;
    const elSetAttr = elProto.setAttribute;
    const elRemoveAttr = elProto.removeAttribute;
    const elHasAttr = elProto.hasAttribute;
    const elGetRect = elProto.getBoundingClientRect;
    const elScrollIntoView = elProto.scrollIntoView;
    const elGetScrollTop = getGetter(elProto, "scrollTop");
    const elSetScrollTop = getSetter(elProto, "scrollTop");
    const elGetClientHeight = getGetter(elProto, "clientHeight");
    const elGetScrollHeight = getGetter(elProto, "scrollHeight");

    const htmlElGetStyle = getGetter(htmlElProto, "style");
    const htmlElIsContentEditable = getGetter(htmlElProto, "isContentEditable");
    const btnSetType = getSetter(HTMLButtonElement.prototype, "type");
    const inputGetReadOnly = getGetter(HTMLInputElement.prototype, "readOnly");
    const inputGetDisabled = getGetter(HTMLInputElement.prototype, "disabled");
    const textAreaGetReadOnly = getGetter(HTMLTextAreaElement.prototype, "readOnly");
    const textAreaGetDisabled = getGetter(HTMLTextAreaElement.prototype, "disabled");
    const selectGetDisabled = getGetter(HTMLSelectElement.prototype, "disabled");
    const cssGetPropertyValue = cssDeclProto.getPropertyValue;
    const cssSetProperty = cssDeclProto.setProperty;
    const cssSetCssText = getSetter(cssDeclProto, "cssText");
    const anchorGetHref = getGetter(HTMLAnchorElement.prototype, "href");
    const areaGetHref = getGetter(HTMLAreaElement.prototype, "href");
    const addListener = EventTarget.prototype.addEventListener;
    const frameGetDoc = getGetter(HTMLIFrameElement.prototype, "contentDocument");
    const frameGetWin = getGetter(HTMLIFrameElement.prototype, "contentWindow");
    const winGetComputedStyle = window.getComputedStyle;

    function getElStyle(el) {
        if (!el || !htmlElGetStyle) return null;
        try {
            return htmlElGetStyle.call(el);
        } catch (_) {
            return null;
        }
    }

    function findLinkAnchor(event) {
        let target = event.target;
        while (target && nodeGetType.call(target) !== 1) {
            target = nodeGetParent.call(target);
        }
        if (!target) return null;
        try {
            return elClosest.call(target, "a[href], area[href]");
        } catch (_) {
            return null;
        }
    }

    function readAnchorHref(anchor) {
        const raw = (elGetAttr.call(anchor, "href") || "").trim();
        let resolved = raw;
        try {
            const tag = elGetTagName.call(anchor);
            if (tag === "A" && anchorGetHref) {
                resolved = (anchorGetHref.call(anchor) || raw).trim();
            } else if (tag === "AREA" && areaGetHref) {
                resolved = (areaGetHref.call(anchor) || raw).trim();
            }
        } catch (_) {}
        return { raw, resolved };
    }

    function extractNavigableHref(anchor) {
        if (!anchor) return null;
        const { raw, resolved } = readAnchorHref(anchor);
        if (!raw || raw.startsWith("#")) return null;
        if (!/^(https?:|mailto:)/i.test(raw)) return null;
        if (!/^(https?:|mailto:)/i.test(resolved)) return null;
        return resolved;
    }

    // 正文 iframe 内的链接一律拦下来交给宿主打开：否则点击会让 iframe 自己导航，
    // 被外层 CSP 的 frame-src 'self' 拦成「已阻止此内容」的空白页。
    function onLinkClick(event) {
        if (!event.isTrusted || event.defaultPrevented) return;
        if (event.type === "click" && event.button !== 0) return;
        if (event.type === "auxclick" && event.button !== 1) return;

        const anchor = findLinkAnchor(event);
        if (!anchor) return;

        const { raw } = readAnchorHref(anchor);
        if (raw.startsWith("#")) return;

        event.preventDefault();
        event.stopPropagation();
        const href = extractNavigableHref(anchor);
        if (href) sendAction("open-link:" + href);
    }

    // ── 链接悬停预览条（单封邮件、独立阅读窗与会话卡片共用）──
    let linkPreviewEl = null;
    let linkPreviewStyleInstalled = false;

    function ensureLinkPreviewStyle() {
        if (linkPreviewStyleInstalled) return;
        linkPreviewStyleInstalled = true;
        const style = docCreateElement.call(document, "style");
        style.textContent =
            ".km-link-preview{position:fixed;left:12px;bottom:10px;z-index:9998;max-width:75vw;" +
            "padding:4px 10px;border-radius:6px;background:var(--km-raised,Canvas);" +
            "border:1px solid var(--km-border,rgba(128,128,128,.35));" +
            "box-shadow:0 2px 8px rgba(0,0,0,.15);color:var(--km-muted,CanvasText);" +
            "font:var(--km-ui-xs,11px)/1.35 var(--km-font-sans,\"Segoe UI\",\"Microsoft YaHei UI\",system-ui,sans-serif);white-space:nowrap;overflow:hidden;" +
            "text-overflow:ellipsis;pointer-events:none;opacity:0;transition:opacity 100ms ease;}" +
            ".km-link-preview.on{opacity:1;}";
        (document.documentElement || document.body).appendChild(style);
    }

    function showLinkPreview(href) {
        if (!href || !/^(https?:|mailto:)/i.test(href)) {
            hideLinkPreview();
            return;
        }
        ensureLinkPreviewStyle();
        if (!linkPreviewEl) {
            linkPreviewEl = docCreateElement.call(document, "div");
            linkPreviewEl.className = "km-link-preview";
            document.body.appendChild(linkPreviewEl);
        }
        linkPreviewEl.textContent = href;
        linkPreviewEl.classList.add("on");
    }

    function hideLinkPreview() {
        if (linkPreviewEl) {
            linkPreviewEl.classList.remove("on");
        }
    }

    function onFrameHover(event) {
        const anchor = findLinkAnchor(event);
        const href = extractNavigableHref(anchor);
        if (!href) {
            hideLinkPreview();
            return;
        }
        showLinkPreview(href);
    }

    function bindFrameLinkPreview(doc) {
        addListener.call(doc, "mousemove", onFrameHover, { passive: true });
        addListener.call(doc, "mouseleave", hideLinkPreview, { passive: true });
    }

    const EXPLICIT_QUOTE_SELECTOR = '.gmail_quote, #divRplyFwdMsg, #appendonsend, blockquote[type="cite"], .yahoo_quoted';
    const GENERIC_BLOCKQUOTE_SELECTOR = 'blockquote:not([style*="border: none"]):not([style*="border:none"])';
    const SIG_SELECTOR = '.moz-signature, #Signature, .gmail_signature, [class*="signature"]';
    const ATTR_RE = /(wrote|writes|schrieb|a écrit|escribió|escreveu|scrisse|schreef|skrev|kirjoitti|napisał|napsal|írta|написал|написала|έγραψε|写道)\s*[:：]?$/i;
    const ORIG_MSG_RE = /^\s*-{3,}\s*(Original Message|原始邮件)\s*-{3,}\s*$/i;

    function isBlankNode(node) {
        if (!node) return true;
        const type = nodeGetType.call(node);
        if (type === 3) return !(nodeGetText.call(node) || "").trim();
        if (type !== 1) return true;
        const tag = elGetTagName.call(node);
        if (/^(STYLE|SCRIPT|META|LINK|TITLE)$/.test(tag)) return true;
        if (tag === "IMG" || elQuerySelector.call(node, "img")) return false;
        return !(nodeGetText.call(node) || "").trim();
    }

    function nonBlankKids(el) {
        const out = [];
        for (let n = nodeGetFirstChild.call(el); n; n = nodeGetNextSibling.call(n)) {
            if (!isBlankNode(n)) out.push(n);
        }
        return out;
    }

    function isQuoteLike(node) {
        if (!node || nodeGetType.call(node) !== 1) return false;
        return elMatches.call(node, EXPLICIT_QUOTE_SELECTOR)
            || elMatches.call(node, GENERIC_BLOCKQUOTE_SELECTOR)
            || Boolean(elQuerySelector.call(node, EXPLICIT_QUOTE_SELECTOR))
            || Boolean(elQuerySelector.call(node, GENERIC_BLOCKQUOTE_SELECTOR));
    }

    function hasTrailingBody(doc, top) {
        let n = nodeGetNextSibling.call(top);
        while (n && (isQuoteLike(n) || isBlankNode(n))) {
            n = nodeGetNextSibling.call(n);
        }
        let text = "";
        for (; n; n = nodeGetNextSibling.call(n)) {
            const type = nodeGetType.call(n);
            if (type === 3) {
                text += nodeGetText.call(n) || "";
            } else if (type === 1 && !elMatches.call(n, SIG_SELECTOR)) {
                const clone = nodeCloneNode.call(n, true);
                const sigs = elQuerySelectorAll.call(clone, SIG_SELECTOR);
                for (const sig of sigs) {
                    const p = nodeGetParent.call(sig);
                    if (p) nodeRemoveChild.call(p, sig);
                }
                const brs = elQuerySelectorAll.call(clone, "br");
                for (const br of brs) {
                    const p = nodeGetParent.call(br);
                    if (p) nodeReplaceChild.call(p, docCreateTextNode.call(doc, "\n"), br);
                }
                text += "\n" + (nodeGetText.call(clone) || "");
            }
        }
        text = text.replace(/\u00a0/g, " ").trim();
        return Boolean(text) && !/^[-_]{2,}[ \t]*(\n|$)/.test(text);
    }

    function foldReplyQuote(doc, onToggle) {
        const body = docGetBody.call(doc);
        if (!body || docQuerySelector.call(doc, "[data-kitemail-quote]")) return;

        let isExplicit = true;
        let quoteNode = docQuerySelector.call(doc, EXPLICIT_QUOTE_SELECTOR);
        if (!quoteNode) {
            isExplicit = false;
            quoteNode = docQuerySelector.call(doc, GENERIC_BLOCKQUOTE_SELECTOR);
        }
        if (!quoteNode) return;

        let root = body;
        for (;;) {
            const kids = nonBlankKids(root);
            if (kids.length === 1 && nodeGetType.call(kids[0]) === 1 && kids[0] !== quoteNode && nodeContains.call(kids[0], quoteNode)) {
                root = kids[0];
            } else {
                break;
            }
        }
        if (/^(TABLE|TBODY|THEAD|TFOOT|TR)$/.test(elGetTagName.call(root))) return;

        let top = quoteNode;
        while (nodeGetParent.call(top) && nodeGetParent.call(top) !== root) {
            top = nodeGetParent.call(top);
        }
        if (!nodeGetParent.call(top)) return;

        let start = top;
        let prev = nodeGetPrevSibling.call(top);
        while (prev && (isBlankNode(prev) || nodeGetName.call(prev) === "BR")) {
            prev = nodeGetPrevSibling.call(prev);
        }
        if (prev) {
            const prevText = (nodeGetText.call(prev) || "").trim();
            if (prevText && prevText.length < 400 && (ATTR_RE.test(prevText) || ORIG_MSG_RE.test(prevText))) {
                start = prev;
            }
        }

        let hasBefore = false;
        for (let n = nodeGetFirstChild.call(root); n && n !== start; n = nodeGetNextSibling.call(n)) {
            if (!isBlankNode(n)) {
                hasBefore = true;
                break;
            }
        }
        if (!hasBefore) return;

        let hasQuoteContent = false;
        for (let n = start; n; n = nodeGetNextSibling.call(n)) {
            if (!isBlankNode(n)) {
                hasQuoteContent = true;
                break;
            }
        }
        if (!hasQuoteContent) return;

        if (!isExplicit && hasTrailingBody(doc, top)) return;

        const box = docCreateElement.call(doc, "div");
        elSetAttr.call(box, "data-kitemail-quote", "1");
        const boxStyle = getElStyle(box);
        if (boxStyle) cssSetProperty.call(boxStyle, "display", "none");
        nodeInsertBefore.call(root, box, start);
        while (nodeGetNextSibling.call(box)) {
            nodeAppendChild.call(box, nodeGetNextSibling.call(box));
        }

        const btn = docCreateElement.call(doc, "button");
        if (btnSetType) btnSetType.call(btn, "button");
        elSetAttr.call(btn, "data-kitemail-quote-toggle", "1");
        nodeSetText.call(btn, "⋯ 显示引用内容");
        const btnStyle = getElStyle(btn);
        if (btnStyle) {
            let quoteFontSize = "12px";
            let quoteFontFamily = "\"Segoe UI\",\"Microsoft YaHei UI\",system-ui,sans-serif";
            try {
                const rootEl = docGetElement ? docGetElement.call(document) : null;
                const rootCs = rootEl && winGetComputedStyle ? winGetComputedStyle.call(window, rootEl) : null;
                if (rootCs && cssGetPropertyValue) {
                    const s = cssGetPropertyValue.call(rootCs, "--km-ui-small").trim();
                    const f = cssGetPropertyValue.call(rootCs, "--km-font-sans").trim();
                    if (s) quoteFontSize = s;
                    if (f) quoteFontFamily = f;
                }
            } catch (_) {}
            cssSetCssText.call(
                btnStyle,
                "display:inline-flex;align-items:center;margin:10px 0 6px;padding:3px 10px;border-radius:999px;border:1px solid rgba(128,128,128,0.35);background:rgba(128,128,128,0.12);color:inherit;font:" + quoteFontSize + "/1.4 " + quoteFontFamily + ";cursor:pointer;"
            );
        }
        nodeInsertBefore.call(root, btn, box);

        addListener.call(btn, "click", (event) => {
            if (!event.isTrusted) return;
            event.preventDefault();
            event.stopPropagation();
            const expanded = boxStyle ? cssGetPropertyValue.call(boxStyle, "display") !== "none" : false;
            if (boxStyle) cssSetProperty.call(boxStyle, "display", expanded ? "none" : "");
            nodeSetText.call(btn, expanded ? "⋯ 显示引用内容" : "▾ 隐藏引用内容");
            if (onToggle) onToggle();
        });
    }

    // ── 正文右键/快捷键复制（sandbox iframe 内 Chromium 默认复制不可靠，统一由外层受信文档接管）──
    let ctxMenu = null;
    let ctxStyleInstalled = false;
    let menuOpenNotified = false;
    let lastEditableFocus = false;

    function notifyMenuOpen(open) {
        const next = Boolean(open);
        if (menuOpenNotified === next) return;
        menuOpenNotified = next;
        sendAction("menu-open:" + (next ? "1" : "0"));
    }

    function reportEditableFocus(focused) {
        const next = Boolean(focused);
        if (lastEditableFocus === next) return;
        lastEditableFocus = next;
        sendAction("editable-focus:" + (next ? "1" : "0"));
    }

    function isEditableTarget(target) {
        let el = target;
        while (el && nodeGetType.call(el) !== 1) {
            el = nodeGetParent.call(el);
        }
        if (!el) return false;
        try {
            const tag = elGetTagName.call(el);
            if (tag === "INPUT") {
                return !(inputGetReadOnly && inputGetReadOnly.call(el))
                    && !(inputGetDisabled && inputGetDisabled.call(el));
            }
            if (tag === "TEXTAREA") {
                return !(textAreaGetReadOnly && textAreaGetReadOnly.call(el))
                    && !(textAreaGetDisabled && textAreaGetDisabled.call(el));
            }
            if (tag === "SELECT") {
                return !(selectGetDisabled && selectGetDisabled.call(el));
            }
            if (htmlElIsContentEditable && htmlElIsContentEditable.call(el)) {
                return true;
            }
            return Boolean(elClosest.call(
                el,
                'input:not([readonly]):not([disabled]), textarea:not([readonly]):not([disabled]), select:not([disabled]), [contenteditable]:not([contenteditable="false"])'
            ));
        } catch (_) {
            return false;
        }
    }

    function closeContextMenu() {
        if (ctxMenu) {
            ctxMenu.remove();
            ctxMenu = null;
        }
        notifyMenuOpen(false);
    }

    function ensureContextMenuStyle() {
        if (ctxStyleInstalled) return;
        ctxStyleInstalled = true;
        const style = docCreateElement.call(document, "style");
        style.textContent =
            ".km-ctx-menu{position:fixed;z-index:99999;min-width:116px;padding:4px;border-radius:8px;" +
            "display:flex;flex-direction:column;gap:2px;background:Canvas;color:CanvasText;" +
            "border:1px solid rgba(128,128,128,.4);box-shadow:0 6px 20px rgba(0,0,0,.22);" +
            "font:var(--km-ui-menu,13px)/1.35 var(--km-font-sans,\"Segoe UI\",\"Microsoft YaHei UI\",system-ui,sans-serif);}" +
            ".km-ctx-menu button{appearance:none;border:0;background:transparent;color:inherit;" +
            "text-align:left;padding:6px 12px;border-radius:6px;font:inherit;cursor:pointer;white-space:nowrap;}" +
            ".km-ctx-menu button:hover{background:rgba(128,128,128,.18);}" +
            ".km-ctx-sep{height:1px;background:rgba(128,128,128,.25);margin:3px 6px;}";
        (document.documentElement || document.body).appendChild(style);
    }

    function getSelectedText(doc) {
        try {
            const sel = docGetSelection.call(doc);
            if (sel && !sel.isCollapsed) {
                return String(sel);
            }
        } catch (_) {}
        return "";
    }

    function selectAllInDoc(doc) {
        try {
            const sel = docGetSelection.call(doc);
            const body = docGetBody.call(doc) || docGetElement.call(doc);
            if (sel && body && docCreateRange && rangeSelectNodeContents && selRemoveAllRanges && selAddRange) {
                const range = docCreateRange.call(doc);
                rangeSelectNodeContents.call(range, body);
                selRemoveAllRanges.call(sel);
                selAddRange.call(sel, range);
            }
        } catch (_) {}
    }

    function showContextMenu(frame, doc, event) {
        if (!event.isTrusted) return false;
        event.preventDefault();
        event.stopPropagation();
        hideLinkPreview();
        closeContextMenu();

        const anchor = findLinkAnchor(event);
        const linkHref = extractNavigableHref(anchor);
        const selectedText = getSelectedText(doc);

        const items = [];
        if (linkHref) {
            items.push(
                {
                    label: "打开链接",
                    onClick: () => sendAction("open-link:" + linkHref),
                },
                {
                    label: "复制链接地址",
                    onClick: () => sendAction("copy-selection:" + linkHref),
                }
            );
        }
        if (selectedText) {
            if (items.length > 0) items.push({ sep: true });
            items.push({
                label: "复制",
                onClick: () => sendAction("copy-selection:" + selectedText),
            });
        }
        if (items.length === 0) {
            items.push({
                label: "全选",
                onClick: () => selectAllInDoc(doc),
            });
        }

        ensureContextMenuStyle();

        let baseX = event.clientX;
        let baseY = event.clientY;
        if (frame) {
            try {
                const rect = elGetRect.call(frame);
                baseX += rect.left;
                baseY += rect.top;
            } catch (_) {}
        }

        const menu = docCreateElement.call(document, "div");
        menu.className = "km-ctx-menu";
        for (const item of items) {
            if (item.sep) {
                const sep = docCreateElement.call(document, "div");
                sep.className = "km-ctx-sep";
                menu.appendChild(sep);
                continue;
            }
            const btn = docCreateElement.call(document, "button");
            btn.type = "button";
            btn.textContent = item.label;
            addListener.call(btn, "click", (clickEvent) => {
                if (!clickEvent.isTrusted) return;
                clickEvent.preventDefault();
                clickEvent.stopPropagation();
                closeContextMenu();
                item.onClick();
            });
            menu.appendChild(btn);
        }
        document.body.appendChild(menu);

        const menuRect = menu.getBoundingClientRect();
        let left = Math.min(baseX, window.innerWidth - menuRect.width - 8);
        left = Math.max(8, left);
        let top = baseY + 4;
        if (top + menuRect.height > window.innerHeight - 8) {
            top = Math.max(8, baseY - menuRect.height - 4);
        }
        menu.style.left = Math.round(left) + "px";
        menu.style.top = Math.round(top) + "px";
        ctxMenu = menu;
        notifyMenuOpen(true);
        return true;
    }

    function isCopyShortcut(event) {
        return event.isTrusted
            && (event.ctrlKey || event.metaKey)
            && !event.altKey
            && !event.shiftKey
            && (event.key === "c" || event.key === "C");
    }

    // 选中文本经 postMessage 交给宿主写系统剪贴板（WebView2 内 JS 复制不可靠）。
    function sendSelectionCopy(doc, event) {
        const selected = getSelectedText(doc);
        if (!selected) return false;
        event.preventDefault();
        event.stopPropagation();
        closeContextMenu();
        sendAction("copy-selection:" + selected);
        return true;
    }

    // 为正文 iframe 文档绑定右键菜单、Ctrl+C 与可编辑态焦点跟踪。
    function bindFrameContextMenu(frame, doc) {
        addListener.call(doc, "contextmenu", (event) => {
            showContextMenu(frame, doc, event);
        }, true);
        addListener.call(doc, "mousedown", (event) => {
            if (event.button !== 2) closeContextMenu();
        }, true);
        addListener.call(doc, "keydown", (event) => {
            if (event.key === "Escape") {
                closeContextMenu();
                return;
            }
            if (isCopyShortcut(event)) sendSelectionCopy(doc, event);
        }, true);
        addListener.call(doc, "focusin", (event) => {
            reportEditableFocus(isEditableTarget(event.target));
        }, true);
        addListener.call(doc, "focusout", (event) => {
            reportEditableFocus(event.relatedTarget ? isEditableTarget(event.relatedTarget) : false);
        }, true);
    }

    // 外层受信文档自身（如“查看原文”等纯文本）也接管右键菜单、Ctrl+C 与焦点跟踪。
    addListener.call(document, "contextmenu", (event) => {
        showContextMenu(null, document, event);
    }, true);
    addListener.call(document, "mousedown", (event) => {
        if (ctxMenu && !ctxMenu.contains(event.target)) closeContextMenu();
    }, true);
    addListener.call(document, "keydown", (event) => {
        if (event.key === "Escape") {
            closeContextMenu();
            return;
        }
        if (isCopyShortcut(event)) sendSelectionCopy(document, event);
    }, true);
    addListener.call(document, "focusin", (event) => {
        reportEditableFocus(isEditableTarget(event.target));
    }, true);
    addListener.call(document, "focusout", (event) => {
        reportEditableFocus(event.relatedTarget ? isEditableTarget(event.relatedTarget) : false);
    }, true);
    addListener.call(window, "scroll", closeContextMenu, true);
    addListener.call(window, "blur", () => {
        closeContextMenu();
        hideLinkPreview();
        reportEditableFocus(false);
    }, true);

    // ── 页内查找高亮与折叠引用自动展开（单封与会话容器共用）──
    const FIND_STYLE_CSS =
        'mark[data-km-find="1"]{background-color:rgba(253,224,71,0.68)!important;color:#111827!important;' +
        'border-radius:2px!important;padding:0!important;margin:0!important;font:inherit!important;}' +
        'mark[data-km-find="1"][data-km-find-active="1"]{background-color:rgba(249,115,22,0.92)!important;' +
        'color:#ffffff!important;box-shadow:0 0 0 1px rgba(234,88,12,0.95)!important;}';
    const SKIP_FIND_TAGS = /^(SCRIPT|STYLE|NOSCRIPT|TEMPLATE|TEXTAREA|INPUT|SELECT|OPTION|TITLE|META|LINK|HEAD)$/;
    const ownedFindMarks = new WeakSet();

    function findMatchRanges(text, needleLower) {
        if (!text || !needleLower) return null;
        const lower = text.toLowerCase();
        if (!lower.includes(needleLower)) return null;

        const ranges = [];
        const nLen = needleLower.length;
        if (lower.length === text.length) {
            let from = 0;
            for (;;) {
                const idx = lower.indexOf(needleLower, from);
                if (idx === -1) break;
                ranges.push([idx, idx + nLen]);
                from = idx + nLen;
            }
            return ranges.length > 0 ? ranges : null;
        }

        // Unicode 大小写折叠引起 UTF-16 长度变化时，建立折叠索引到原文本索引的精确映射
        let folded = "";
        const startMap = [];
        const endMap = [];
        for (let i = 0; i < text.length; ) {
            const cp = text.codePointAt(i);
            const step = cp > 0xffff ? 2 : 1;
            const origStart = i;
            const origEnd = i + step;
            const lc = text.slice(origStart, origEnd).toLowerCase();
            const fStart = folded.length;
            folded += lc;
            const fEnd = folded.length;
            startMap[fStart] = origStart;
            endMap[fEnd] = origEnd;
            i = origEnd;
        }
        let from = 0;
        for (;;) {
            const idx = folded.indexOf(needleLower, from);
            if (idx === -1) break;
            const s = startMap[idx];
            const e = endMap[idx + nLen];
            if (typeof s === "number" && typeof e === "number" && s < e) {
                ranges.push([s, e]);
            }
            from = idx + nLen;
        }
        return ranges.length > 0 ? ranges : null;
    }

    function ensureFindStyle(doc) {
        if (!doc) return;
        try {
            if (docQuerySelector.call(doc, 'style[data-km-find-style="1"]')) return;
            const style = docCreateElement.call(doc, "style");
            elSetAttr.call(style, "data-km-find-style", "1");
            nodeSetText.call(style, FIND_STYLE_CSS);
            const head = docGetHead ? docGetHead.call(doc) : null;
            const host = head || docGetElement.call(doc) || docGetBody.call(doc);
            if (host) nodeAppendChild.call(host, style);
        } catch (_) {}
    }

    function isElementHiddenForFind(el, win) {
        try {
            if (elHasAttr && elHasAttr.call(el, "hidden")) return true;
            // 折叠引用块仍纳入查找范围，跳转命中时自动展开
            if (elHasAttr && elHasAttr.call(el, "data-kitemail-quote")) return false;
            const st = getElStyle(el);
            if (st && cssGetPropertyValue && cssGetPropertyValue.call(st, "display") === "none") {
                return true;
            }
            if (win && winGetComputedStyle) {
                const cs = winGetComputedStyle.call(win, el);
                if (cs && cssGetPropertyValue.call(cs, "display") === "none") {
                    return true;
                }
            }
        } catch (_) {}
        return false;
    }

    function clearHighlightsInRoot(doc, root) {
        if (!doc || !root) return;
        let marks;
        try {
            marks = elQuerySelectorAll.call(root, 'mark[data-km-find="1"]');
        } catch (_) {
            return;
        }
        if (!marks || marks.length === 0) return;
        const parents = new Set();
        for (let i = 0; i < marks.length; i++) {
            const mark = marks[i];
            if (!ownedFindMarks.has(mark)) continue;
            const parent = nodeGetParent.call(mark);
            if (!parent) continue;
            const txt = nodeGetText.call(mark) || "";
            nodeReplaceChild.call(parent, docCreateTextNode.call(doc, txt), mark);
            parents.add(parent);
        }
        if (nodeNormalize) {
            for (const parent of parents) {
                try {
                    nodeNormalize.call(parent);
                } catch (_) {}
            }
        }
    }

    function highlightInRoot(doc, root, needleLower, win) {
        if (!doc || !root || !needleLower) return [];
        clearHighlightsInRoot(doc, root);

        const matchedNodes = [];
        const stack = [root];
        while (stack.length > 0) {
            const node = stack.pop();
            if (!node) continue;
            const type = nodeGetType.call(node);
            if (type === 3) {
                const text = nodeGetText.call(node);
                const ranges = findMatchRanges(text, needleLower);
                if (ranges) matchedNodes.push({ node, text, ranges });
            } else if (type === 1) {
                const tag = elGetTagName.call(node);
                if (SKIP_FIND_TAGS.test(tag)) continue;
                if (ownedFindMarks.has(node)) continue;
                if (isElementHiddenForFind(node, win)) continue;
                const kids = [];
                for (let c = nodeGetFirstChild.call(node); c; c = nodeGetNextSibling.call(c)) {
                    kids.push(c);
                }
                for (let i = kids.length - 1; i >= 0; i--) {
                    stack.push(kids[i]);
                }
            }
        }

        if (matchedNodes.length === 0) return [];
        ensureFindStyle(doc);

        const marks = [];
        for (const item of matchedNodes) {
            const tn = item.node;
            const text = item.text;
            const parent = nodeGetParent.call(tn);
            if (!parent) continue;
            const frag = docCreateFragment ? docCreateFragment.call(doc) : null;
            let cursor = 0;
            for (const range of item.ranges) {
                const start = range[0];
                const end = range[1];
                if (start > cursor) {
                    const before = docCreateTextNode.call(doc, text.slice(cursor, start));
                    if (frag) nodeAppendChild.call(frag, before);
                    else nodeInsertBefore.call(parent, before, tn);
                }
                const mark = docCreateElement.call(doc, "mark");
                elSetAttr.call(mark, "data-km-find", "1");
                nodeSetText.call(mark, text.slice(start, end));
                ownedFindMarks.add(mark);
                if (frag) nodeAppendChild.call(frag, mark);
                else nodeInsertBefore.call(parent, mark, tn);
                marks.push(mark);
                cursor = end;
            }
            if (cursor < text.length) {
                const after = docCreateTextNode.call(doc, text.slice(cursor));
                if (frag) nodeAppendChild.call(frag, after);
                else nodeInsertBefore.call(parent, after, tn);
            }
            if (frag) {
                nodeReplaceChild.call(parent, frag, tn);
            } else {
                nodeRemoveChild.call(parent, tn);
            }
        }
        return marks;
    }

    function setMarkActive(mark, active) {
        if (!mark) return;
        try {
            if (active) {
                elSetAttr.call(mark, "data-km-find-active", "1");
            } else if (elRemoveAttr) {
                elRemoveAttr.call(mark, "data-km-find-active");
            }
        } catch (_) {}
    }

    function expandQuoteContaining(doc, el, onExpand) {
        if (!doc || !el) return false;
        let box;
        try {
            box = elClosest.call(el, '[data-kitemail-quote="1"]');
        } catch (_) {
            return false;
        }
        if (!box) return false;
        const boxStyle = getElStyle(box);
        const hidden = boxStyle && cssGetPropertyValue.call(boxStyle, "display") === "none";
        if (!hidden) return false;
        cssSetProperty.call(boxStyle, "display", "");
        const prev = nodeGetPrevSibling.call(box);
        if (prev && elHasAttr && elHasAttr.call(prev, "data-kitemail-quote-toggle")) {
            nodeSetText.call(prev, "▾ 隐藏引用内容");
        }
        if (onExpand) onExpand();
        return true;
    }

    function scrollMarkIntoView(mark, block) {
        if (!mark || !elScrollIntoView) return;
        try {
            elScrollIntoView.call(mark, { block: block || "center", inline: "nearest" });
        } catch (_) {
            try {
                elScrollIntoView.call(mark);
            } catch (_) {}
        }
    }

    return {
        sendAction,
        bindFrameContextMenu,
        bindFrameLinkPreview,
        notifyMenuOpen,
        docGetSelection,
        docGetBody,
        docGetElement,
        docGetScrollingElement,
        docGetUrl,
        docGetReadyState,
        elGetRect,
        elGetScrollTop,
        elSetScrollTop,
        elGetClientHeight,
        elGetScrollHeight,
        cssGetPropertyValue,
        cssSetProperty,
        addListener,
        frameGetDoc,
        frameGetWin,
        winGetComputedStyle,
        getElStyle,
        findLinkAnchor,
        readAnchorHref,
        onLinkClick,
        showLinkPreview,
        hideLinkPreview,
        onFrameHover,
        foldReplyQuote,
        clearHighlightsInRoot,
        highlightInRoot,
        setMarkActive,
        expandQuoteContaining,
        scrollMarkIntoView,
    };
})();
