(() => {
    const frame = document.querySelector("iframe");
    if (!frame) return;

    const boundDocs = new WeakSet();
    const foldedDocs = new WeakSet();
    const observedDocs = new WeakSet();

    const {
        sendAction,
        docGetBody,
        docGetElement,
        docGetScrollingElement,
        docGetUrl,
        docGetReadyState,
        elGetScrollTop,
        elSetScrollTop,
        elGetClientHeight,
        elGetScrollHeight,
        addListener,
        bindFrameContextMenu,
        bindFrameLinkPreview,
        hideLinkPreview,
        frameGetDoc,
        frameGetWin,
        onLinkClick,
        foldReplyQuote,
    } = __kmBridge;

    let pendingRatio = typeof window.__kmPendingScrollRatio === "number"
        && isFinite(window.__kmPendingScrollRatio)
        && window.__kmPendingScrollRatio > 0
        && window.__kmPendingScrollRatio <= 1
        ? window.__kmPendingScrollRatio
        : null;
    let programmaticScroll = false;
    let scrollTimer = null;
    let restoreClearTimer = null;
    let restoreDoneTimer = null;
    let lastSentRatio = null;

    function getCurrentDoc() {
        try {
            const doc = frameGetDoc ? frameGetDoc.call(frame) : frame.contentDocument;
            if (!doc || docGetUrl.call(doc) === "about:blank") return null;
            return doc;
        } catch (_) {
            return null;
        }
    }

    function getScrollTarget(doc) {
        const se = docGetScrollingElement ? docGetScrollingElement.call(doc) : null;
        const docEl = docGetElement.call(doc);
        const body = docGetBody.call(doc);
        return se || docEl || body;
    }

    function readScrollMetrics(doc) {
        const target = getScrollTarget(doc);
        if (!target) return null;
        const scrollH = elGetScrollHeight ? (elGetScrollHeight.call(target) || 0) : 0;
        const clientH = elGetClientHeight ? (elGetClientHeight.call(target) || 0) : 0;
        const maxScroll = Math.max(0, scrollH - clientH);
        const top = elGetScrollTop ? (elGetScrollTop.call(target) || 0) : 0;
        return { target, maxScroll, top };
    }

    function reportScrollRatio() {
        scrollTimer = null;
        if (programmaticScroll) return;
        const doc = getCurrentDoc();
        if (!doc) return;
        const metrics = readScrollMetrics(doc);
        if (!metrics) return;
        const ratio = metrics.maxScroll > 0
            ? Math.min(1, Math.max(0, metrics.top / metrics.maxScroll))
            : 0;
        const formatted = ratio.toFixed(6);
        if (formatted === lastSentRatio) return;
        lastSentRatio = formatted;
        sendAction("scroll-ratio:" + formatted);
    }

    function cancelPendingRestore() {
        pendingRatio = null;
        programmaticScroll = false;
        clearTimeout(restoreClearTimer);
        restoreClearTimer = null;
        clearTimeout(restoreDoneTimer);
        restoreDoneTimer = null;
    }

    function applyPendingRestore(doc, smooth) {
        if (pendingRatio === null) return;
        const metrics = readScrollMetrics(doc);
        if (!metrics || metrics.maxScroll <= 0) return;
        const targetTop = Math.round(metrics.maxScroll * pendingRatio);
        if (Math.abs(metrics.top - targetTop) < 2) return;
        programmaticScroll = true;
        clearTimeout(restoreDoneTimer);
        const win = frameGetWin ? frameGetWin.call(frame) : frame.contentWindow;
        const useSmooth = Boolean(smooth && metrics.top > 0);
        if (win && typeof win.scrollTo === "function") {
            try {
                win.scrollTo({ top: targetTop, behavior: useSmooth ? "smooth" : "instant" });
            } catch (_) {
                if (elSetScrollTop) elSetScrollTop.call(metrics.target, targetTop);
            }
        } else if (elSetScrollTop) {
            elSetScrollTop.call(metrics.target, targetTop);
        }
        lastSentRatio = pendingRatio.toFixed(6);
        restoreDoneTimer = setTimeout(() => {
            programmaticScroll = false;
            restoreDoneTimer = null;
        }, useSmooth ? 280 : 0);
    }

    function scheduleRestoreClear() {
        if (pendingRatio === null) return;
        clearTimeout(restoreClearTimer);
        restoreClearTimer = setTimeout(() => {
            pendingRatio = null;
            restoreClearTimer = null;
        }, 1000);
    }

    function onDocScroll() {
        hideLinkPreview();
        if (programmaticScroll) return;
        clearTimeout(scrollTimer);
        scrollTimer = setTimeout(reportScrollRatio, 80);
    }

    function bindCancelOnUserInput(target) {
        for (const ev of ["wheel", "touchstart", "mousedown", "keydown"]) {
            addListener.call(target, ev, cancelPendingRestore, { passive: true, capture: true });
        }
    }

    bindCancelOnUserInput(window);
    addListener.call(window, "blur", () => {
        if (scrollTimer !== null) {
            clearTimeout(scrollTimer);
            scrollTimer = null;
            reportScrollRatio();
        }
    }, true);

    function attachToFrame() {
        const doc = getCurrentDoc();
        if (!doc) return false;

        if (!boundDocs.has(doc)) {
            boundDocs.add(doc);
            addListener.call(doc, "click", onLinkClick, true);
            addListener.call(doc, "auxclick", onLinkClick, true);
            bindFrameLinkPreview(doc);
            bindFrameContextMenu(frame, doc);
            addListener.call(doc, "scroll", onDocScroll, { passive: true });
            addListener.call(doc, "load", () => {
                if (pendingRatio !== null) {
                    applyPendingRestore(doc, true);
                    scheduleRestoreClear();
                }
            }, true);
            bindCancelOnUserInput(doc);
            const win = frameGetWin ? frameGetWin.call(frame) : frame.contentWindow;
            if (win) {
                addListener.call(win, "scroll", onDocScroll, { passive: true });
            }
        }

        const readyState = docGetReadyState.call(doc);
        const body = docGetBody.call(doc);
        if (readyState !== "loading" && body && !foldedDocs.has(doc)) {
            foldedDocs.add(doc);
            try {
                foldReplyQuote(doc, () => {
                    if (pendingRatio !== null) {
                        applyPendingRestore(doc, false);
                    }
                });
            } catch (_) {}
        }

        if (body && !observedDocs.has(doc)) {
            observedDocs.add(doc);
            if (pendingRatio !== null) {
                applyPendingRestore(doc, false);
                scheduleRestoreClear();
                if (typeof ResizeObserver === "function") {
                    const docEl = docGetElement.call(doc);
                    const observer = new ResizeObserver(() => {
                        if (pendingRatio !== null) {
                            applyPendingRestore(doc, true);
                            scheduleRestoreClear();
                        }
                    });
                    if (docEl) observer.observe(docEl);
                    observer.observe(body);
                }
                requestAnimationFrame(() => {
                    if (pendingRatio !== null) {
                        applyPendingRestore(doc, false);
                    }
                });
            }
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
