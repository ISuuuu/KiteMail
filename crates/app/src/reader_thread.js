(() => {
    const MAX_FRAME_HEIGHT = 65536;

    const boundDocs = new WeakSet();
    const foldedDocs = new WeakSet();
    const observedDocs = new WeakSet();
    const attachedFrames = new WeakSet();
    const lastHeights = new WeakMap();

    let openMenu = null;
    let openMenuBtn = null;
    let initialAnchorPending = Boolean(document.body && document.body.dataset.initialAnchorId);
    let programmaticScroll = false;

    const {
        sendAction,
        notifyMenuOpen,
        docGetSelection,
        docGetBody,
        docGetElement,
        docGetUrl,
        docGetReadyState,
        elGetRect,
        elGetScrollHeight,
        cssGetPropertyValue,
        cssSetProperty,
        addListener,
        bindFrameContextMenu,
        bindFrameLinkPreview,
        frameGetDoc,
        frameGetWin,
        winGetComputedStyle,
        getElStyle,
        hideLinkPreview,
        onLinkClick,
        foldReplyQuote,
        clearHighlightsInRoot,
        highlightInRoot,
        setMarkActive,
        expandQuoteContaining,
        scrollMarkIntoView,
    } = __kmBridge;

    const findAppliedDocs = new WeakMap();
    let findState = {
        query: "",
        active: 0,
        seq: 0,
        entries: [],
        scrolledSeq: -1,
    };
    if (window.__kmPendingFind && typeof window.__kmPendingFind.query === "string") {
        findState.query = window.__kmPendingFind.query.trim();
        findState.active = Math.max(0, window.__kmPendingFind.active | 0);
        findState.seq = window.__kmPendingFind.seq || 0;
        try {
            delete window.__kmPendingFind;
        } catch (_) {
            window.__kmPendingFind = null;
        }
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
            bindFrameLinkPreview(doc);
            bindFrameContextMenu(frame, doc);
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

        if (readyState !== "loading" && body && findState.query
            && findAppliedDocs.get(doc) !== findState.seq) {
            runThreadFind(false);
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
            notifyMenuOpen(false);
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
        const trMenu = card.dataset.trMenu || "none";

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
        if (trMenu === "translate") {
            items.push({ label: "翻译此邮件", msg: "card-translate:" + msgId });
        } else if (trMenu === "show-original") {
            items.push({ label: "显示原文", msg: "card-translate-toggle:" + msgId });
        } else if (trMenu === "show-translation") {
            items.push({ label: "显示译文", msg: "card-translate-toggle:" + msgId });
        } else if (trMenu === "loading") {
            items.push({ label: "正在翻译…", msg: "card-translate:" + msgId, disabled: true });
        }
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
        notifyMenuOpen(true);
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

        const rcptsToggle = target.closest("[data-rcpts-toggle]");
        if (rcptsToggle) {
            event.preventDefault();
            event.stopPropagation();
            const wrap = rcptsToggle.closest(".km-rcpts-wrap");
            const rcpts = wrap ? wrap.querySelector(".km-rcpts") : null;
            if (rcpts) {
                const nextShow = rcpts.hasAttribute("hidden");
                rcpts.hidden = !nextShow;
                rcptsToggle.setAttribute("aria-expanded", nextShow ? "true" : "false");
                rcptsToggle.textContent = nextShow ? "收起收件人" : "查看收件人";
            }
            return;
        }

        const actionBtn = target.closest("[data-action]");
        if (actionBtn) {
            event.preventDefault();
            event.stopPropagation();
            const action = actionBtn.dataset.action;
            const msgId = actionBtn.dataset.msgId;
            if (action === "reply" && msgId) {
                sendAction("card-reply:" + msgId);
            } else if (action === "allow-remote" && msgId) {
                sendAction("card-allow-remote:" + msgId);
            } else if (action === "load-body" && msgId) {
                sendAction("card-load-body:" + msgId);
            } else if (action === "pgp-retry" && msgId) {
                sendAction("card-pgp-retry:" + msgId);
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
            } else if (action === "translate" && msgId) {
                sendAction("card-translate:" + msgId);
            } else if (action === "translate-toggle" && msgId) {
                sendAction("card-translate-toggle:" + msgId);
            } else if (action === "translate-dismiss" && msgId) {
                sendAction("card-translate-dismiss:" + msgId);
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
                reapplyThreadFindIfActive();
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
                    event.preventDefault();
                    event.stopPropagation();
                    sendAction("copy-selection:" + String(sel));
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
        hideLinkPreview();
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

    function clearCardHighlights(card) {
        if (!card) return;
        for (const raw of card.querySelectorAll("pre.km-raw")) {
            clearHighlightsInRoot(document, raw);
        }
        for (const frame of card.querySelectorAll("iframe.km-frame")) {
            let doc;
            try {
                doc = frameGetDoc ? frameGetDoc.call(frame) : frame.contentDocument;
            } catch (_) {
                continue;
            }
            if (!doc || docGetUrl.call(doc) === "about:blank") continue;
            const body = docGetBody.call(doc) || docGetElement.call(doc);
            if (body) clearHighlightsInRoot(doc, body);
        }
    }

    function clearAllThreadHighlights() {
        for (const card of document.querySelectorAll(".km-card")) {
            clearCardHighlights(card);
        }
    }

    function scrollThreadEntryIntoView(entry) {
        if (!entry || !entry.mark) return;
        initialAnchorPending = false;
        programmaticScroll = true;
        setTimeout(() => { programmaticScroll = false; }, 320);

        if (entry.frame && entry.doc) {
            const docEl = docGetElement.call(entry.doc);
            const scrollH = docEl && elGetScrollHeight ? elGetScrollHeight.call(docEl) : 0;
            if (scrollH > entry.frame.clientHeight + 2) {
                scrollMarkIntoView(entry.mark, "center");
            }
            try {
                const markRect = elGetRect.call(entry.mark);
                const frameRect = elGetRect.call(entry.frame);
                const viewportY = frameRect.top + markRect.top;
                const targetTop = Math.max(0, Math.round(window.scrollY + viewportY - window.innerHeight * 0.35));
                window.scrollTo({ top: targetTop, behavior: "smooth" });
            } catch (_) {
                scrollMarkIntoView(entry.mark, "center");
            }
        } else {
            try {
                const markRect = elGetRect.call(entry.mark);
                const targetTop = Math.max(0, Math.round(window.scrollY + markRect.top - window.innerHeight * 0.35));
                window.scrollTo({ top: targetTop, behavior: "smooth" });
            } catch (_) {
                scrollMarkIntoView(entry.mark, "center");
            }
        }
    }

    function activateThreadMatch(index, shouldScroll) {
        const entries = findState.entries;
        if (!entries || entries.length === 0) return;
        const idx = Math.max(0, Math.min(index, entries.length - 1));
        for (let i = 0; i < entries.length; i++) {
            setMarkActive(entries[i].mark, i === idx);
        }
        const entry = entries[idx];
        if (entry.card && entry.card.classList.contains("km-folded")) {
            hydrateCard(entry.card);
            if (entry.card.dataset.msgId) {
                sendAction("card-fold:" + entry.card.dataset.msgId + ":0");
            }
        }
        if (entry.frame && entry.doc) {
            expandQuoteContaining(entry.doc, entry.mark, () => sizeFrame(entry.frame, entry.doc));
        }
        if (shouldScroll) {
            scrollThreadEntryIntoView(entry);
            findState.scrolledSeq = findState.seq;
        }
    }

    function runThreadFind(forceScroll) {
        clearAllThreadHighlights();
        findState.entries = [];

        const needleLower = findState.query.trim().toLowerCase();
        if (!needleLower) {
            findState.active = 0;
            sendAction("find-result:" + findState.seq + ":0:0");
            return;
        }

        const entries = [];
        for (const card of document.querySelectorAll(".km-card")) {
            if (card.classList.contains("km-folded")) continue;
            for (const raw of card.querySelectorAll("pre.km-raw")) {
                const marks = highlightInRoot(document, raw, needleLower, window);
                for (const mark of marks) {
                    entries.push({ mark, doc: document, frame: null, card });
                }
            }
            for (const frame of card.querySelectorAll("iframe.km-frame")) {
                let doc;
                try {
                    doc = frameGetDoc ? frameGetDoc.call(frame) : frame.contentDocument;
                } catch (_) {
                    continue;
                }
                if (!doc || docGetUrl.call(doc) === "about:blank") continue;
                if (docGetReadyState.call(doc) === "loading") continue;
                const body = docGetBody.call(doc) || docGetElement.call(doc);
                if (!body) continue;
                const win = frameGetWin ? frameGetWin.call(frame) : frame.contentWindow;
                const marks = highlightInRoot(doc, body, needleLower, win);
                findAppliedDocs.set(doc, findState.seq);
                for (const mark of marks) {
                    entries.push({ mark, doc, frame, card });
                }
            }
        }

        findState.entries = entries;
        const total = entries.length;
        const active = total > 0 ? Math.max(0, Math.min(findState.active, total - 1)) : 0;
        findState.active = active;
        if (total > 0) {
            const shouldScroll = forceScroll || findState.scrolledSeq !== findState.seq;
            activateThreadMatch(active, shouldScroll);
        }
        sendAction("find-result:" + findState.seq + ":" + total + ":" + active);
    }

    function reapplyThreadFindIfActive() {
        if (!findState.query) return;
        runThreadFind(false);
    }

    window.__kitemailFind = function (query, activeIndex, seq) {
        const trimmed = typeof query === "string" ? query.trim() : "";
        findState.query = trimmed;
        findState.active = Math.max(0, activeIndex | 0);
        findState.seq = typeof seq === "number" ? seq : (findState.seq + 1);
        findState.scrolledSeq = -1;
        runThreadFind(true);
    };

    window.__kitemailFindStep = function (delta, seq) {
        findState.seq = typeof seq === "number" ? seq : (findState.seq + 1);
        const total = findState.entries.length;
        if (total === 0) {
            findState.active = 0;
            sendAction("find-result:" + findState.seq + ":0:0");
            return;
        }
        setMarkActive(findState.entries[findState.active].mark, false);
        const step = delta | 0;
        const next = ((findState.active + step) % total + total) % total;
        findState.active = next;
        activateThreadMatch(next, true);
        sendAction("find-result:" + findState.seq + ":" + total + ":" + next);
    };

    window.__kitemailClearFind = function (seq) {
        findState.query = "";
        findState.active = 0;
        findState.seq = typeof seq === "number" ? seq : (findState.seq + 1);
        findState.entries = [];
        findState.scrolledSeq = -1;
        clearAllThreadHighlights();
    };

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
        reapplyThreadFindIfActive();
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

    window.__kitemailSetCurrentCard = function (msgId, shouldScroll) {
        const targetId = String(msgId);
        let targetCard = null;
        for (const card of document.querySelectorAll(".km-card")) {
            const isCurrent = card.dataset.msgId === targetId;
            card.classList.toggle("km-current", isCurrent);
            if (isCurrent) {
                targetCard = card;
            }
        }
        if (targetCard) {
            if (targetCard.classList.contains("km-folded")) {
                hydrateCard(targetCard);
            }
            if (shouldScroll) {
                initialAnchorPending = false;
                programmaticScroll = true;
                setTimeout(() => { programmaticScroll = false; }, 320);
                targetCard.scrollIntoView({ behavior: "smooth", block: "nearest" });
            }
        }
    };

    for (const frame of document.querySelectorAll("iframe.km-frame")) {
        watchFrame(frame);
    }
    if (findState.query) {
        runThreadFind(findState.scrolledSeq !== findState.seq);
    }
    if (initialAnchorPending) {
        applyInitialAnchor();
        setTimeout(() => { initialAnchorPending = false; }, 500);
    }
})();
