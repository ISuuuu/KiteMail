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
        clearHighlightsInRoot,
        highlightInRoot,
        setMarkActive,
        expandQuoteContaining,
        scrollMarkIntoView,
    } = __kmBridge;

    let findState = {
        query: "",
        active: 0,
        seq: 0,
        marks: [],
        scrolledSeq: -1,
        lastDoc: null,
        lastAppliedSeq: -1,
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

        if (readyState !== "loading" && body && findState.query
            && (findState.lastDoc !== doc || findState.lastAppliedSeq !== findState.seq)) {
            runSingleBodyFind(false);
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

    function activateSingleBodyMatch(doc, index, shouldScroll) {
        const marks = findState.marks;
        if (!marks || marks.length === 0) return;
        const idx = Math.max(0, Math.min(index, marks.length - 1));
        for (let i = 0; i < marks.length; i++) {
            setMarkActive(marks[i], i === idx);
        }
        const mark = marks[idx];
        expandQuoteContaining(doc, mark);
        if (shouldScroll) {
            cancelPendingRestore();
            scrollMarkIntoView(mark, "center");
            findState.scrolledSeq = findState.seq;
        }
    }

    function runSingleBodyFind(forceScroll) {
        const doc = getCurrentDoc();
        const body = doc ? (docGetBody.call(doc) || docGetElement.call(doc)) : null;
        if (!doc || !body || docGetReadyState.call(doc) === "loading") return false;

        const needleLower = findState.query.trim().toLowerCase();
        clearHighlightsInRoot(doc, body);
        findState.marks = [];

        if (!needleLower) {
            findState.active = 0;
            sendAction("find-result:" + findState.seq + ":0:0");
            return true;
        }

        const win = frameGetWin ? frameGetWin.call(frame) : frame.contentWindow;
        const marks = highlightInRoot(doc, body, needleLower, win);
        findState.marks = marks;
        findState.lastDoc = doc;
        findState.lastAppliedSeq = findState.seq;
        const total = marks.length;
        const active = total > 0 ? Math.max(0, Math.min(findState.active, total - 1)) : 0;
        findState.active = active;
        if (total > 0) {
            const shouldScroll = forceScroll || findState.scrolledSeq !== findState.seq;
            activateSingleBodyMatch(doc, active, shouldScroll);
        }
        sendAction("find-result:" + findState.seq + ":" + total + ":" + active);
        return true;
    }

    window.__kitemailFind = function (query, activeIndex, seq) {
        const trimmed = typeof query === "string" ? query.trim() : "";
        findState.query = trimmed;
        findState.active = Math.max(0, activeIndex | 0);
        findState.seq = typeof seq === "number" ? seq : (findState.seq + 1);
        findState.scrolledSeq = -1;
        findState.lastDoc = null;
        findState.lastAppliedSeq = -1;
        runSingleBodyFind(true);
    };

    window.__kitemailFindStep = function (delta, seq) {
        findState.seq = typeof seq === "number" ? seq : (findState.seq + 1);
        const doc = getCurrentDoc();
        const total = findState.marks.length;
        if (!doc || total === 0) {
            findState.active = 0;
            sendAction("find-result:" + findState.seq + ":0:0");
            return;
        }
        setMarkActive(findState.marks[findState.active], false);
        const step = delta | 0;
        const next = ((findState.active + step) % total + total) % total;
        findState.active = next;
        activateSingleBodyMatch(doc, next, true);
        sendAction("find-result:" + findState.seq + ":" + total + ":" + next);
    };

    window.__kitemailClearFind = function (seq) {
        findState.query = "";
        findState.active = 0;
        findState.seq = typeof seq === "number" ? seq : (findState.seq + 1);
        findState.marks = [];
        findState.scrolledSeq = -1;
        findState.lastDoc = null;
        findState.lastAppliedSeq = -1;
        const doc = getCurrentDoc();
        const body = doc ? (docGetBody.call(doc) || docGetElement.call(doc)) : null;
        if (doc && body) {
            clearHighlightsInRoot(doc, body);
        }
    };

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
