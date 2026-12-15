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

    const {
        sendAction,
        docGetSelection,
        docExecCommand,
        docGetBody,
        docGetElement,
        docGetDefaultView,
        docGetUrl,
        docGetReadyState,
        elGetRect,
        elGetScrollHeight,
        cssGetPropertyValue,
        cssSetProperty,
        addListener,
        frameGetDoc,
        winGetComputedStyle,
        winFocus,
        getElStyle,
        findLinkAnchor,
        readAnchorHref,
        onLinkClick,
        foldReplyQuote,
    } = __kmBridge;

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

    function onFrameHover(event) {
        const anchor = findLinkAnchor(event);
        if (!anchor) {
            hideLinkPreview();
            return;
        }
        const { raw, resolved } = readAnchorHref(anchor);
        showLinkPreview(resolved || raw);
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
