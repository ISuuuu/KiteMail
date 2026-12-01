(() => {
    const MAX_FRAME_HEIGHT = 65536;

    const boundDocs = new WeakSet();
    const foldedDocs = new WeakSet();
    const observedDocs = new WeakSet();
    const attachedFrames = new WeakSet();
    const lastHeights = new WeakMap();

    let openMenu = null;
    let openMenuBtn = null;
    let linkPreviewEl = null;
    let initialAnchorPending = Boolean(document.body && document.body.dataset.initialAnchorId);
    let programmaticScroll = false;

    function sendAction(msg) {
        try {
            window.chrome.webview.postMessage(msg);
        } catch (_) {}
    }

    // ── 公共桥接辅助（与 thread_scroll.js 保持同步，防御不可信 iframe 内的 DOM Clobbering）──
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
    const docGetSelection = docProto.getSelection;
    const docExecCommand = docProto.execCommand;
    const docGetBody = getGetter(docProto, "body");
    const docGetElement = getGetter(docProto, "documentElement");
    const docGetDefaultView = getGetter(docProto, "defaultView");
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
    const elGetRect = elProto.getBoundingClientRect;
    const elGetScrollHeight = getGetter(elProto, "scrollHeight");

    const htmlElGetStyle = getGetter(htmlElProto, "style");
    const btnSetType = getSetter(HTMLButtonElement.prototype, "type");
    const cssGetPropertyValue = cssDeclProto.getPropertyValue;
    const cssSetProperty = cssDeclProto.setProperty;
    const cssSetCssText = getSetter(cssDeclProto, "cssText");
    const anchorGetHref = getGetter(HTMLAnchorElement.prototype, "href");
    const areaGetHref = getGetter(HTMLAreaElement.prototype, "href");
    const addListener = EventTarget.prototype.addEventListener;
    const frameGetDoc = getGetter(HTMLIFrameElement.prototype, "contentDocument");
    const winGetComputedStyle = window.getComputedStyle;
    const winFocus = Window.prototype.focus;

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

    function showLinkPreview(href) {
        if (!href || !/^(https?:|mailto:)/i.test(href)) {
            hideLinkPreview();
            return;
        }
        if (!linkPreviewEl) {
            linkPreviewEl = document.createElement("div");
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

    // 卡片 iframe 内的链接一律拦下来交给宿主打开：否则点击会让 iframe 自己导航，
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

    function onFrameHover(event) {
        const anchor = findLinkAnchor(event);
        if (!anchor) {
            hideLinkPreview();
            return;
        }
        const { raw, resolved } = readAnchorHref(anchor);
        showLinkPreview(resolved || raw);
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

    function sizeFrame(frame, doc) {
        const docEl = doc ? docGetElement.call(doc) : null;
        if (!doc || !docEl || docGetUrl.call(doc) === "about:blank") return;
        const card = frame.closest(".km-card");
        if (card && card.classList.contains("km-folded")) return;
        const body = docGetBody.call(doc);
        const rectH = elGetRect.call(docEl).height || 0;
        const bodyRectH = body ? (elGetRect.call(body).height || 0) : 0;
        let zoom = 1;
        try {
            const cs = winGetComputedStyle.call(window, docEl);
            zoom = parseFloat(cssGetPropertyValue.call(cs, "zoom")) || 1;
        } catch (_) {}
        const docScrollH = elGetScrollHeight ? (elGetScrollHeight.call(docEl) * zoom) : 0;
        const bodyScrollH = (body && elGetScrollHeight) ? (elGetScrollHeight.call(body) * zoom) : 0;
        const rawH = Math.max(24, Math.ceil(Math.max(rectH, bodyRectH, docScrollH, bodyScrollH)));
        const clamped = rawH > MAX_FRAME_HEIGHT;
        const nextH = clamped ? MAX_FRAME_HEIGHT : rawH;
        const docElStyle = getElStyle(docEl);
        if (docElStyle) {
            cssSetProperty.call(docElStyle, "overflow-y", clamped ? "auto" : "hidden", "important");
        }
        const prevH = lastHeights.get(frame) || 0;
        if (Math.abs(nextH - prevH) >= 2) {
            lastHeights.set(frame, nextH);
            frame.style.height = nextH + "px";
        }
        frame.classList.add("km-live");
        if (initialAnchorPending) {
            applyInitialAnchor();
        }
    }

    function applyInitialAnchor() {
        if (!initialAnchorPending || !document.body) return;
        const id = document.body.dataset.initialAnchorId;
        if (!id) {
            initialAnchorPending = false;
            return;
        }
        const offset = Math.max(0, parseInt(document.body.dataset.initialAnchorOffset || "0", 10) || 0);
        const card = document.querySelector('.km-card[data-msg-id="' + id + '"]');
        if (!card) return;
        const rect = card.getBoundingClientRect();
        const top = Math.max(0, Math.round(window.scrollY + rect.top + offset - 12));
        programmaticScroll = true;
        window.scrollTo({ top, behavior: "instant" });
        setTimeout(() => { programmaticScroll = false; }, 0);
    }

    function attachToFrame(frame) {
        if (!frame.hasAttribute("srcdoc")) return false;
        let doc;
        try {
            doc = frameGetDoc ? frameGetDoc.call(frame) : frame.contentDocument;
        } catch (_) {
            return false;
        }
        if (!doc || docGetUrl.call(doc) === "about:blank") return false;

        if (!boundDocs.has(doc)) {
            boundDocs.add(doc);
            addListener.call(doc, "load", () => sizeFrame(frame, doc), true);
            addListener.call(doc, "click", (event) => {
                closeMenu();
                onLinkClick(event);
            }, true);
            addListener.call(doc, "auxclick", onLinkClick, true);
            addListener.call(doc, "mousemove", onFrameHover, { passive: true });
            addListener.call(doc, "mouseleave", hideLinkPreview, { passive: true });
        }

        const readyState = docGetReadyState.call(doc);
        const body = docGetBody.call(doc);
        if (readyState !== "loading" && body && !foldedDocs.has(doc)) {
            foldedDocs.add(doc);
            try {
                foldReplyQuote(doc, () => sizeFrame(frame, doc));
            } catch (_) {}
        }

        const docEl = docGetElement.call(doc);
        if (body && !observedDocs.has(doc)) {
            observedDocs.add(doc);
            sizeFrame(frame, doc);
            if (typeof ResizeObserver === "function") {
                const observer = new ResizeObserver(() => sizeFrame(frame, doc));
                if (docEl) observer.observe(docEl);
                observer.observe(body);
            }
            requestAnimationFrame(() => sizeFrame(frame, doc));
        } else if (body) {
            sizeFrame(frame, doc);
        }

        return boundDocs.has(doc) && foldedDocs.has(doc);
    }

    function watchFrame(frame) {
        if (!frame.hasAttribute("srcdoc")) return;
        if (!attachedFrames.has(frame)) {
            attachedFrames.add(frame);
            frame.addEventListener("load", () => attachToFrame(frame));
        }
        if (!attachToFrame(frame)) {
            let polls = 0;
            const timer = setInterval(() => {
                if (!frame.isConnected || attachToFrame(frame) || ++polls >= 100) {
                    clearInterval(timer);
                }
            }, 30);
        }
    }

    function hydrateCard(card) {
        card.classList.remove("km-folded");
        for (const template of card.querySelectorAll("template.km-frame-template")) {
            const frame = template.content.querySelector("iframe.km-frame");
            if (!frame) continue;
            const pending = frame.getAttribute("data-km-srcdoc");
            if (pending !== null) {
                frame.removeAttribute("data-km-srcdoc");
                frame.setAttribute("srcdoc", pending);
            }
            template.replaceWith(frame);
        }
        for (const frame of card.querySelectorAll("iframe.km-frame")) {
            watchFrame(frame);
        }
    }

    function closeMenu() {
        if (openMenu) {
            openMenu.remove();
            openMenu = null;
            openMenuBtn = null;
        }
    }

    function showCardMenu(btn, card) {
        if (openMenu && openMenuBtn === btn) {
            closeMenu();
            return;
        }
        closeMenu();

        const msgId = card.dataset.msgId;
        const flagged = card.dataset.flagged === "1";
        const exporting = card.dataset.exporting === "1";
        const isRaw = card.dataset.raw === "1";
        const isDemo = card.dataset.demo === "1";
        const hasUnsub = card.dataset.unsub === "1";

        const items = [
            { label: "回复", msg: "card-reply:" + msgId },
            { label: "回复全部", msg: "card-reply-all:" + msgId },
            { label: "转发", msg: "card-forward:" + msgId },
            { sep: true },
            { label: "标为未读", msg: "card-mark-unread:" + msgId },
            { label: flagged ? "取消星标" : "加星标", msg: "card-toggle-flag:" + msgId },
        ];
        if (!isDemo) {
            items.push(
                { sep: true },
                { label: "归档", msg: "card-archive:" + msgId },
                { label: "删除", msg: "card-delete:" + msgId, danger: true },
            );
        }
        items.push(
            { sep: true },
            { label: exporting ? "导出中..." : "导出为 .eml", msg: "card-export-eml:" + msgId, disabled: exporting },
            { label: "复制邮件正文", msg: "card-copy-body:" + msgId },
            { label: isRaw ? "返回正文" : "查看邮件原文", msg: "card-toggle-raw:" + msgId },
        );
        if (hasUnsub) {
            items.push(
                { sep: true },
                { label: "退订", msg: "card-unsub:" + msgId },
            );
        }

        const menu = document.createElement("div");
        menu.className = "km-menu";
        for (const item of items) {
            if (item.sep) {
                const sep = document.createElement("div");
                sep.className = "km-menu-sep";
                menu.appendChild(sep);
                continue;
            }
            const el = document.createElement("button");
            el.type = "button";
            el.className = "km-menu-item" + (item.danger ? " danger" : "");
            el.textContent = item.label;
            if (item.disabled) {
                el.disabled = true;
            } else {
                el.addEventListener("click", (event) => {
                    if (!event.isTrusted) return;
                    event.preventDefault();
                    event.stopPropagation();
                    closeMenu();
                    sendAction(item.msg);
                });
            }
            menu.appendChild(el);
        }

        document.body.appendChild(menu);
        const btnRect = btn.getBoundingClientRect();
        const menuRect = menu.getBoundingClientRect();
        let left = Math.min(btnRect.right - menuRect.width, window.innerWidth - menuRect.width - 8);
        left = Math.max(8, left);
        let top = btnRect.bottom + 4;
        if (top + menuRect.height > window.innerHeight - 8) {
            top = Math.max(8, btnRect.top - menuRect.height - 4);
        }
        menu.style.left = Math.round(left) + "px";
        menu.style.top = Math.round(top) + "px";
        openMenu = menu;
        openMenuBtn = btn;
    }

    document.addEventListener("click", (event) => {
        if (!event.isTrusted) return;
        const target = event.target instanceof Element ? event.target : null;
        if (!target) {
            closeMenu();
            return;
        }
        if (openMenu && openMenu.contains(target)) {
            return;
        }

        const moreBtn = target.closest(".km-more-btn");
        if (moreBtn) {
            event.preventDefault();
            event.stopPropagation();
            const card = moreBtn.closest(".km-card");
            if (card) showCardMenu(moreBtn, card);
            return;
        }

        closeMenu();

        const actionBtn = target.closest("[data-action]");
        if (actionBtn) {
            event.preventDefault();
            event.stopPropagation();
            const action = actionBtn.dataset.action;
            const msgId = actionBtn.dataset.msgId;
            if (action === "allow-remote" && msgId) {
                sendAction("card-allow-remote:" + msgId);
            } else if (action === "load-body" && msgId) {
                sendAction("card-load-body:" + msgId);
            } else if (action === "save-att" && actionBtn.dataset.attId) {
                sendAction("card-save-att:" + actionBtn.dataset.attId);
            } else if (action === "save-all-atts" && msgId) {
                sendAction("card-save-all-atts:" + msgId);
            } else if (action === "ics" && msgId && actionBtn.dataset.status) {
                sendAction("card-ics:" + msgId + ":" + actionBtn.dataset.status);
            } else if (action === "mdn" && msgId && actionBtn.dataset.decision) {
                sendAction("card-mdn:" + msgId + ":" + actionBtn.dataset.decision);
            } else if (action === "toggle-raw" && msgId) {
                sendAction("card-toggle-raw:" + msgId);
            }
            return;
        }

        const hdr = target.closest(".km-hdr");
        if (hdr && !target.closest("button, a")) {
            const card = hdr.closest(".km-card");
            if (!card || !card.dataset.msgId) return;
            const msgId = card.dataset.msgId;
            const willFold = !card.classList.contains("km-folded");
            if (willFold) {
                card.classList.add("km-folded");
            } else {
                hydrateCard(card);
            }
            sendAction("card-fold:" + msgId + ":" + (willFold ? "1" : "0"));
        }
    });

    window.addEventListener("keydown", (event) => {
        if (event.key === "Escape") {
            closeMenu();
            return;
        }
        if ((event.ctrlKey || event.metaKey) && !event.altKey && !event.shiftKey
            && (event.key === "c" || event.key === "C")) {
            const outerSel = window.getSelection();
            if (outerSel && !outerSel.isCollapsed && String(outerSel).length > 0) {
                return;
            }
            for (const frame of document.querySelectorAll("iframe.km-frame")) {
                let doc;
                try {
                    doc = frameGetDoc ? frameGetDoc.call(frame) : frame.contentDocument;
                } catch (_) {
                    continue;
                }
                if (!doc) continue;
                const sel = docGetSelection.call(doc);
                if (sel && !sel.isCollapsed && String(sel).length > 0) {
                    try {
                        const docView = docGetDefaultView ? docGetDefaultView.call(doc) : null;
                        if (docView && winFocus) winFocus.call(docView);
                        if (docExecCommand.call(doc, "copy")) {
                            event.preventDefault();
                            event.stopPropagation();
                        }
                    } catch (_) {}
                    break;
                }
            }
        }
    }, true);

    let scrollTimer = null;
    function reportScrollAnchor() {
        const cards = document.querySelectorAll(".km-card");
        for (const card of cards) {
            const rect = card.getBoundingClientRect();
            if (rect.bottom > 12 && card.dataset.msgId) {
                const offset = Math.max(0, Math.round(12 - rect.top));
                sendAction("scroll-anchor:" + card.dataset.msgId + ":" + offset);
                break;
            }
        }
    }

    window.addEventListener("scroll", () => {
        closeMenu();
        if (!programmaticScroll) {
            initialAnchorPending = false;
        }
        clearTimeout(scrollTimer);
        scrollTimer = setTimeout(reportScrollAnchor, 120);
    }, { passive: true });

    ["wheel", "touchstart", "mousedown", "keydown"].forEach((ev) => {
        window.addEventListener(ev, () => {
            initialAnchorPending = false;
        }, { passive: true, capture: true });
    });

    window.__kitemailSyncFolded = function (collapsedIds) {
        const set = new Set((collapsedIds || []).map(String));
        const cards = document.querySelectorAll(".km-card");
        for (const card of cards) {
            const id = card.dataset.msgId;
            if (!id) continue;
            if (set.has(id)) {
                card.classList.add("km-folded");
            } else {
                hydrateCard(card);
            }
        }
    };

    window.__kitemailSyncCardMeta = function (items) {
        if (!Array.isArray(items)) return;
        for (const item of items) {
            if (!item || item.id === undefined) continue;
            const card = document.querySelector('.km-card[data-msg-id="' + item.id + '"]');
            if (!card) continue;
            card.dataset.flagged = item.flagged ? "1" : "0";
            card.dataset.exporting = item.exporting ? "1" : "0";
            const star = card.querySelector(".km-star-dot");
            if (star) {
                star.classList.toggle("on", Boolean(item.flagged));
            }
        }
    };

    for (const frame of document.querySelectorAll("iframe.km-frame")) {
        watchFrame(frame);
    }
    if (initialAnchorPending) {
        applyInitialAnchor();
        setTimeout(() => { initialAnchorPending = false; }, 500);
    }
})();
