(() => {
    const frame = document.querySelector("iframe");
    if (!frame) return;

    const boundDocs = new WeakSet();
    const foldedDocs = new WeakSet();

    function sendAction(msg) {
        try {
            window.chrome.webview.postMessage(msg);
        } catch (_) {}
    }

    // ── 公共桥接辅助（与 reader_thread.js 保持同步，防御不可信 iframe 内的 DOM Clobbering）──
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
    const docGetBody = getGetter(docProto, "body");
    const docGetUrl = getGetter(docProto, "URL");
    const docGetReadyState = getGetter(docProto, "readyState");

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

    const elGetTagName = getGetter(elProto, "tagName");
    const elClosest = elProto.closest;
    const elMatches = elProto.matches;
    const elQuerySelector = elProto.querySelector;
    const elQuerySelectorAll = elProto.querySelectorAll;
    const elGetAttr = elProto.getAttribute;
    const elSetAttr = elProto.setAttribute;

    const htmlElGetStyle = getGetter(htmlElProto, "style");
    const btnSetType = getSetter(HTMLButtonElement.prototype, "type");
    const cssGetPropertyValue = cssDeclProto.getPropertyValue;
    const cssSetProperty = cssDeclProto.setProperty;
    const cssSetCssText = getSetter(cssDeclProto, "cssText");
    const anchorGetHref = getGetter(HTMLAnchorElement.prototype, "href");
    const areaGetHref = getGetter(HTMLAreaElement.prototype, "href");
    const addListener = EventTarget.prototype.addEventListener;
    const frameGetDoc = getGetter(HTMLIFrameElement.prototype, "contentDocument");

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

    // 正文 iframe 内的链接一律拦下来交给宿主打开：否则点击会让 iframe 自己导航，
    // 被外层 CSP 的 frame-src 'self' 拦成「已阻止此内容」的空白页。
    function onLinkClick(event) {
        if (!event.isTrusted || event.defaultPrevented) return;
        if (event.type === "click" && event.button !== 0) return;
        if (event.type === "auxclick" && event.button !== 1) return;

        const anchor = findLinkAnchor(event);
        if (!anchor) return;

        const { raw, resolved } = readAnchorHref(anchor);
        if (raw.startsWith("#")) return;

        event.preventDefault();
        event.stopPropagation();
        if (!/^(https?:|mailto:)/i.test(raw)) return;
        if (!/^(https?:|mailto:)/i.test(resolved)) return;
        sendAction("open-link:" + resolved);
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
            cssSetCssText.call(
                btnStyle,
                "display:inline-flex;align-items:center;margin:10px 0 6px;padding:3px 10px;border-radius:999px;border:1px solid rgba(128,128,128,0.35);background:rgba(128,128,128,0.12);color:inherit;font:12px/1.4 system-ui,sans-serif;cursor:pointer;"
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

    function attachToFrame() {
        let doc;
        try {
            doc = frameGetDoc ? frameGetDoc.call(frame) : frame.contentDocument;
        } catch (_) {
            return false;
        }
        if (!doc || docGetUrl.call(doc) === "about:blank") return false;

        if (!boundDocs.has(doc)) {
            boundDocs.add(doc);
            addListener.call(doc, "click", onLinkClick, true);
            addListener.call(doc, "auxclick", onLinkClick, true);
        }

        const readyState = docGetReadyState.call(doc);
        const body = docGetBody.call(doc);
        if (readyState !== "loading" && body && !foldedDocs.has(doc)) {
            foldedDocs.add(doc);
            try {
                foldReplyQuote(doc);
            } catch (_) {}
        }

        return boundDocs.has(doc) && foldedDocs.has(doc);
    }

    frame.addEventListener("load", attachToFrame);
    if (!attachToFrame()) {
        let polls = 0;
        const timer = setInterval(() => {
            if (attachToFrame() || ++polls >= 100) {
                clearInterval(timer);
            }
        }, 30);
    }
})();
