(() => {
    const frame = document.querySelector("iframe");
    if (!frame) return;

    const boundDocs = new WeakSet();
    const foldedDocs = new WeakSet();

    const {
        docGetBody,
        docGetUrl,
        docGetReadyState,
        addListener,
        bindFrameContextMenu,
        frameGetDoc,
        onLinkClick,
        foldReplyQuote,
    } = __kmBridge;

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
            bindFrameContextMenu(frame, doc);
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
