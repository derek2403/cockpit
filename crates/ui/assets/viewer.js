// Draws what needs a large library: Mermaid diagrams, wherever Markdown shows one, and PDF
// files. The libraries are loaded with the first diagram or file. It is a script of its own,
// as wasm cannot import a module that is not part of the build.
(() => {
    "use strict";

    // ------------------------------------------------------------ diagrams

    const DIAGRAM = ".code[data-diagram]";
    const FONT = '-apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif';
    /** While a reply arrives its last block changes all the time. */
    const SETTLE_MS = 250;
    const MAX_KEPT = 100;
    /** Pictures by theme and source; `null` for what is no diagram. */
    const drawn = new Map();
    let mermaid = null;
    let count = 0;
    let isDrawing = false;
    let isWanted = false;

    const theme = () => (document.documentElement.dataset.theme === "dark" ? "dark" : "default");

    const loadMermaid = () => {
        mermaid ??= new Promise((resolve, reject) => {
            const script = document.createElement("script");
            script.src = "vendor/mermaid/mermaid.min.js";
            script.onload = () => (window.mermaid ? resolve(window.mermaid) : reject(new Error("no Mermaid")));
            script.onerror = () => reject(new Error("no Mermaid"));
            document.head.append(script);
        }).catch((error) => {
            mermaid = null;
            throw error;
        });
        return mermaid;
    };

    /** An SVG as the address of a picture. Nothing in a picture can run or load anything. */
    const picture = (svg) => {
        const root = new DOMParser().parseFromString(svg, "image/svg+xml").documentElement;
        if (root.localName !== "svg") throw new Error("no picture");
        const [, , width, height] = (root.getAttribute("viewBox") ?? "").split(/[\s,]+/).map(Number);
        if (!(width > 0 && height > 0)) throw new Error("no size");
        root.setAttribute("width", width);
        root.setAttribute("height", height);
        root.style.maxWidth = "";
        const text = new XMLSerializer().serializeToString(root);
        return { url: `data:image/svg+xml;charset=utf-8,${encodeURIComponent(text)}`, width, height };
    };

    const draw = async (source, look) => {
        const key = `${look}\n${source}`;
        if (drawn.has(key)) return drawn.get(key);
        const library = await loadMermaid();
        library.initialize({
            startOnLoad: false,
            securityLevel: "strict",
            suppressErrorRendering: true,
            theme: look,
            fontFamily: FONT,
            htmlLabels: false,
            flowchart: { htmlLabels: false },
        });
        let found = null;
        const id = `diagram-${++count}`;
        try {
            found = picture((await library.render(id, source)).svg);
        } catch {
            // It stays the text that it is.
            document.getElementById(`d${id}`)?.remove();
        }
        if (drawn.size >= MAX_KEPT) drawn.delete(drawn.keys().next().value);
        drawn.set(key, found);
        return found;
    };

    const show = (block, found) => {
        let frame = block.querySelector(".diagram");
        if (!frame) {
            frame = document.createElement("button");
            frame.type = "button";
            frame.className = "diagram";
            frame.addEventListener("click", () => {
                const isLarge = frame.classList.toggle("is-large");
                frame.title = isLarge ? "Fit" : "Enlarge";
            });
            frame.title = "Enlarge";
            const image = document.createElement("img");
            image.alt = "Diagram";
            frame.append(image);
            block.querySelector("pre").before(frame);
            const toggle = document.createElement("button");
            toggle.type = "button";
            toggle.className = "copy";
            toggle.textContent = "Code";
            toggle.addEventListener("click", () => {
                const isCode = block.classList.toggle("shows-code");
                toggle.textContent = isCode ? "Diagram" : "Code";
            });
            block.querySelector(".code-head .copy").before(toggle);
        }
        const image = frame.firstChild;
        image.src = found.url;
        image.width = Math.ceil(found.width);
        image.height = Math.ceil(found.height);
        block.classList.add("is-drawn");
    };

    const drawAll = async () => {
        if (isDrawing) {
            isWanted = true;
            return;
        }
        isDrawing = true;
        try {
            do {
                isWanted = false;
                const look = theme();
                for (const block of document.querySelectorAll(DIAGRAM)) {
                    if (block.dataset.diagram === look || block.closest("[data-arriving]")) continue;
                    const source = block.querySelector("pre")?.textContent ?? "";
                    const found = source.trim() && (await draw(source, look));
                    // Marked even if it is none, or it would be tried for ever.
                    block.dataset.diagram = look;
                    if (found && block.isConnected) show(block, found);
                }
            } while (isWanted);
        } catch {
            // The library did not load. The next change on the page tries again.
        } finally {
            isDrawing = false;
        }
    };

    let timer = 0;
    const look = () => {
        if (timer) return;
        timer = setTimeout(() => {
            timer = 0;
            if (document.querySelector(DIAGRAM)) void drawAll();
        }, SETTLE_MS);
    };
    new MutationObserver(look).observe(document.body, { childList: true, subtree: true });
    addEventListener("cockpit-theme-applied", look);
    look();

    // ----------------------------------------------------------------- PDF

    const LIB = new URL("vendor/pdfjs/", document.baseURI).href;
    const MAX_WIDTH = 900;
    /** Safari gives all canvases together little memory. */
    const MAX_PIXELS = 8_000_000;

    /**
     * Shows the PDF at `url` in `host`, which scrolls within `scroller`. `say(word, detail)`
     * reports `page` with "3 / 12", and `failed` with "password" or nothing. Returns
     * `zoom(factor)`, where 0 fits the width again, and `close()`.
     */
    const pdf = (host, scroller, url, say) => {
        const undo = new AbortController();
        const pages = [];
        let task = null;
        let library = null;
        let zoom = 1;
        let isOver = false;
        let watcher = null;

        const clear = (page) => {
            page.work?.cancel();
            page.words?.cancel();
            page.work = page.words = null;
            const canvas = page.box.querySelector("canvas");
            // Frees its memory at once.
            if (canvas) canvas.width = canvas.height = 0;
            page.box.replaceChildren();
            page.shown = 0;
        };

        const width = () => Math.max(120, Math.min(host.clientWidth, MAX_WIDTH) * zoom);

        const measure = (page) => {
            const scale = width() / page.width;
            page.box.style.width = `${page.width * scale}px`;
            page.box.style.height = `${page.height * scale}px`;
            page.box.style.setProperty("--total-scale-factor", scale);
            return scale;
        };

        const render = async (page) => {
            page.near = true;
            const turn = ++page.turn;
            const is_stale = () => isOver || !page.near || turn !== page.turn;
            const proxy = await page.proxy();
            if (is_stale()) return;
            const natural = proxy.getViewport({ scale: 1 });
            [page.width, page.height] = [natural.width, natural.height];
            const scale = measure(page);
            if (page.shown === scale) return;
            clear(page);
            const viewport = proxy.getViewport({ scale });
            const most = Math.sqrt(MAX_PIXELS / (viewport.width * viewport.height));
            const sharp = Math.min(devicePixelRatio || 1, most);
            const canvas = document.createElement("canvas");
            canvas.width = Math.floor(viewport.width * sharp);
            canvas.height = Math.floor(viewport.height * sharp);
            const words = document.createElement("div");
            words.className = "pdf-words";
            page.box.append(canvas, words);
            page.shown = scale;
            page.work = proxy.render({ canvas, viewport, transform: [sharp, 0, 0, sharp, 0, 0] });
            try {
                await page.work.promise;
                if (is_stale()) return;
                page.words = new library.TextLayer({
                    textContentSource: proxy.streamTextContent(),
                    container: words,
                    viewport,
                });
                await page.words.render();
            } catch {
                // Cancelled, or a page that is broken. The others go on.
            }
        };

        const tell = () => {
            const middle = scroller.getBoundingClientRect().top + scroller.clientHeight / 2;
            const at = pages.findIndex((page) => page.box.getBoundingClientRect().bottom >= middle);
            if (pages.length) say("page", `${(at < 0 ? pages.length - 1 : at) + 1} / ${pages.length}`);
        };

        const again = () => {
            if (isOver) return;
            const before = scroller.scrollTop / (scroller.scrollHeight || 1);
            for (const page of pages) measure(page);
            scroller.scrollTop = before * scroller.scrollHeight;
            for (const page of pages) if (page.near) void render(page);
        };

        const start = async () => {
            library = await import(`${LIB}pdf.min.mjs`);
            library.GlobalWorkerOptions.workerSrc = `${LIB}pdf.worker.min.mjs`;
            const answer = await fetch(url, { signal: undo.signal });
            if (!answer.ok) throw new Error("no file");
            const data = new Uint8Array(await answer.arrayBuffer());
            if (isOver) return;
            task = library.getDocument({
                data,
                cMapUrl: `${LIB}cmaps/`,
                standardFontDataUrl: `${LIB}standard_fonts/`,
                wasmUrl: `${LIB}wasm/`,
                enableXfa: false,
            });
            const file = await task.promise;
            const first = (await file.getPage(1)).getViewport({ scale: 1 });
            if (isOver) return;
            watcher = new IntersectionObserver(
                (entries) => {
                    for (const { target, isIntersecting } of entries) {
                        const page = pages[target.dataset.index];
                        if (isIntersecting) {
                            void render(page).catch(() => {});
                        } else {
                            page.near = false;
                            clear(page);
                        }
                    }
                },
                { root: scroller, rootMargin: "80% 0px" },
            );
            for (let index = 0; index < file.numPages; index++) {
                const box = document.createElement("div");
                box.className = "pdf-page";
                box.dataset.index = index;
                box.setAttribute("role", "img");
                box.setAttribute("aria-label", `Page ${index + 1}`);
                const { width, height } = first;
                const page = { box, width, height, turn: 0, shown: 0, near: false };
                page.proxy = () => file.getPage(index + 1);
                pages.push(page);
                measure(page);
            }
            host.replaceChildren(...pages.map((page) => page.box));
            for (const page of pages) watcher.observe(page.box);
            scroller.addEventListener("scroll", tell, { signal: undo.signal, passive: true });
            tell();
            let last = host.clientWidth;
            let later = 0;
            const resized = new ResizeObserver(() => {
                if (host.clientWidth === last) return;
                last = host.clientWidth;
                clearTimeout(later);
                later = setTimeout(again, 120);
            });
            resized.observe(host);
            undo.signal.addEventListener("abort", () => resized.disconnect());
        };

        start().catch((error) => {
            if (!isOver) say("failed", error?.name === "PasswordException" ? "password" : "");
        });

        return {
            zoom: (factor) => {
                zoom = factor ? Math.min(Math.max(zoom * factor, 0.5), 5) : 1;
                again();
            },
            close: () => {
                isOver = true;
                undo.abort();
                watcher?.disconnect();
                for (const page of pages) clear(page);
                void task?.destroy();
            },
        };
    };

    window.cockpitViewer = { pdf };
})();
