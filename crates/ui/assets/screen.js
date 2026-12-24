// The screen of the Mac: noVNC, and what a finger needs on top of it. Loaded by src/screen.rs
// once somebody asks for the screen, and only then does it load noVNC. It is a script of its
// own, as wasm cannot import a module that is not part of the build.
(() => {
    "use strict";

    // For Apple's server Command is what elsewhere is Alt, and Option is Meta. noVNC sends
    // Command this way too, but Option as a key that only X11 knows.
    const MODIFIERS = {
        MetaLeft: 0xffe9,
        MetaRight: 0xffea,
        AltLeft: 0xffe7,
        AltRight: 0xffe8,
        ControlLeft: 0xffe3,
        ControlRight: 0xffe4,
    };
    const OTHER_MODIFIERS = ["ShiftLeft", "ShiftRight", "CapsLock"];
    const KEYS = { Escape: 0xff1b, Tab: 0xff09, Backspace: 0xff08, Enter: 0xff0d };
    const MAX_ZOOM = 8;
    /** Long enough for a Mac that has to wake its display first. */
    const CONNECT_LIMIT_MS = 30_000;
    /** The hidden field always holds something, or there would be nothing to delete. */
    const FILLING = "_".repeat(64);

    const clamp = (value, low, high) => Math.min(Math.max(value, low), high);

    /**
     * Connects at once and shows the screen in `stage`. `field` takes what an on-screen
     * keyboard types. `say(word, detail)` reports:
     *   connected
     *   ended     with `refused`, `load` or the code that the socket was closed with
     *   held      the modifiers that are down, as in "MetaLeft AltLeft"
     *   right     whether the next tap is a right click
     *   typing    whether the hidden field has the focus
     *   zoomed    whether the picture is larger than the page
     */
    window.cockpitScreen = (stage, field, url, protocols, username, password, say) => {
        const credentials = { username, password };
        const undo = new AbortController();
        const host = document.createElement("div");
        const held = new Set();
        let socket = null;
        let rfb = null;
        let canvas = null;
        let RFB = null;
        let fieldKeys = null;
        let isConnected = false;
        let isOver = false;
        let isRefused = false;
        let code = 0;
        let rightNext = false;
        let zoom = 1;
        // The point of the picture in the middle of the stage, from 0 to 1.
        const centre = { x: 0.5, y: 0.5 };

        const on = (target, name, act, options) =>
            target.addEventListener(name, act, { signal: undo.signal, ...options });

        const forget = () => {
            credentials.password = "";
        };

        const end = (reason) => {
            if (isOver) return;
            letGo();
            isOver = true;
            forget();
            clearTimeout(limit);
            undo.abort();
            fieldKeys?.ungrab();
            rfb?.disconnect();
            socket?.close();
            host.remove();
            if (reason !== null) say("ended", String(reason));
        };
        const limit = setTimeout(() => end(0), CONNECT_LIMIT_MS);

        // ------------------------------------------------------------ Keys

        const send = (keysym, key, down) => RFB.prototype.sendKey.call(rfb, keysym, key, down);

        const hold = (key, down) => {
            if (!isConnected || held.has(key) === down) return;
            down ? held.add(key) : held.delete(key);
            send(MODIFIERS[key], key, down);
            say("held", [...held].join(" "));
        };
        /** What was held with a button is for one key or click. */
        const letGo = () => [...held].forEach((key) => hold(key, false));

        const sendKey = (keysym, key, down) => {
            if (down === undefined) {
                sendKey(keysym, key, true);
                sendKey(keysym, key, false);
                return;
            }
            const modifier = MODIFIERS[key];
            send(modifier ?? keysym, key, down);
            if (!down && !modifier && !OTHER_MODIFIERS.includes(key)) letGo();
        };

        field.setAttribute("autocorrect", "off");
        const refill = () => {
            field.value = FILLING;
            field.setSelectionRange(FILLING.length, FILLING.length);
        };

        /** On-screen keyboards do not always say which key it was, only what changed. */
        const takeText = (keysyms) => {
            let known = FILLING;
            refill();
            on(field, "input", (event) => {
                if (event.isComposing) return;
                const now = field.value;
                let same = 0;
                while (same < known.length && known[same] === now[same]) same++;
                for (let i = known.length; i > same; i--) sendKey(KEYS.Backspace, "Backspace");
                for (const char of now.slice(same)) {
                    if (char === "\n") sendKey(KEYS.Enter, "Enter");
                    else sendKey(keysyms.lookup(char.codePointAt(0)), "Unidentified");
                }
                known = now;
                if (now.length < 8 || now.length > 512) {
                    refill();
                    known = FILLING;
                }
            });
        };

        // ------------------------------------------------------------ Zoom

        /** Where the picture is within the stage. noVNC resizes it a moment later than asked. */
        const extent = () => {
            const rooms = { x: stage.clientWidth, y: stage.clientHeight };
            const scale = zoom * Math.min(rooms.x / canvas.width, rooms.y / canvas.height);
            const along = (axis, pixels) => {
                const [room, size] = [rooms[axis], pixels * scale];
                const start = clamp(room / 2 - centre[axis] * size, Math.min(room - size, 0), 0);
                return { room, size, start: size > room ? start : (room - size) / 2 };
            };
            return { x: along("x", canvas.width), y: along("y", canvas.height) };
        };

        const place = () => {
            if (!canvas?.width || !stage.clientWidth || !stage.clientHeight) return;
            const at = extent();
            for (const axis of ["x", "y"]) {
                centre[axis] = (at[axis].room / 2 - at[axis].start) / at[axis].size;
            }
            host.style.width = `${at.x.room * zoom}px`;
            host.style.height = `${at.y.room * zoom}px`;
            // noVNC puts the picture into the middle of its place.
            const offset = ({ room, size, start }) => start - (room * zoom - size) / 2;
            host.style.transform = `translate(${offset(at.x)}px, ${offset(at.y)}px)`;
        };

        /** The point at `x`, `y` of the page stays where it is. */
        const zoomTo = (wanted, x, y) => {
            if (!canvas?.width) return;
            const next = clamp(wanted, 1, MAX_ZOOM);
            const [at, stageAt] = [extent(), stage.getBoundingClientRect()];
            for (const [axis, point] of [["x", x - stageAt.left], ["y", y - stageAt.top]]) {
                const { room, size, start } = at[axis];
                centre[axis] = (point - start) / size + (room / 2 - point) / ((size * next) / zoom);
            }
            zoom = next;
            place();
            say("zoomed", zoom > 1 ? "yes" : "");
        };

        // ------------------------------------------------------------ Fingers and mouse

        const setRight = (wanted) => {
            rightNext = wanted;
            say("right", wanted ? "yes" : "");
        };

        /** noVNC tells its canvas about gestures with events, which come through here first. */
        const watchPointer = () => {
            let last = null;
            let pinch = null;
            const gesture = (event) => {
                // Safari has events of its own with these names.
                const now = event.detail;
                if (!now?.type) return;
                if (event.type === "gesturestart" && now.type === "onetap" && rightNext) {
                    setRight(false);
                    now.type = "twotap";
                } else if (now.type === "drag" && zoom > 1) {
                    event.stopPropagation();
                    if (event.type === "gesturestart") last = now;
                    const { x, y } = extent();
                    centre.x -= (now.clientX - last.clientX) / x.size;
                    centre.y -= (now.clientY - last.clientY) / y.size;
                    last = now;
                    place();
                } else if (now.type === "pinch") {
                    // For noVNC this is Ctrl and the wheel, which means nothing to most of macOS.
                    event.stopPropagation();
                    if (event.type === "gestureend") return;
                    const apart = Math.hypot(now.magnitudeX, now.magnitudeY);
                    if (event.type === "gesturestart") pinch = { zoom, apart };
                    zoomTo((pinch.zoom * apart) / pinch.apart, now.clientX, now.clientY);
                } else if (event.type === "gestureend" && now.type !== "twodrag") {
                    setTimeout(letGo);
                }
            };
            for (const name of ["gesturestart", "gesturemove", "gestureend"]) {
                on(stage, name, gesture, { capture: true });
            }
            on(stage, "mousedown", (event) => {
                if (event.button !== 0 || !rightNext || event.target !== canvas) return;
                setRight(false);
                event.stopPropagation();
                event.preventDefault();
                const { clientX, clientY } = event;
                const right = { bubbles: true, cancelable: true, button: 2, buttons: 2, clientX, clientY };
                canvas.dispatchEvent(new MouseEvent("mousedown", right));
            }, { capture: true });
            on(stage, "mouseup", () => setTimeout(letGo), { capture: true });
            // As with the zoom of macOS, the picture follows the mouse. Dragging stays free.
            on(stage, "mousemove", (event) => {
                if (zoom <= 1 || event.buttons) return;
                const [at, stageAt] = [extent(), stage.getBoundingClientRect()];
                for (const [axis, point] of [
                    ["x", event.clientX - stageAt.left],
                    ["y", event.clientY - stageAt.top],
                ]) {
                    const { room, size } = at[axis];
                    centre[axis] = (room / 2 + (point / room) * Math.max(size - room, 0)) / size;
                }
                place();
            }, { capture: true });
        };

        // ------------------------------------------------------------ Connection

        const connected = (Keyboard, keysyms) => {
            clearTimeout(limit);
            forget();
            isConnected = true;
            rfb.sendKey = sendKey;
            watchPointer();
            takeText(keysyms);
            fieldKeys = new Keyboard(field);
            fieldKeys.onkeyevent = (keysym, key, down) => sendKey(keysym, key, down);
            fieldKeys.grab();
            on(field, "focus", () => {
                // A tap on the picture must not close the keyboard.
                rfb.focusOnClick = false;
                say("typing", "yes");
            });
            on(field, "blur", () => {
                rfb.focusOnClick = true;
                say("typing", "");
            });
            // Whatever has the focus, keys go to the Mac and never to a shortcut of cockpit.
            for (const name of ["keydown", "keyup"]) {
                on(window, name, (event) => {
                    if (event.target === canvas || event.target === field) return;
                    event.stopImmediatePropagation();
                    event.preventDefault();
                    rfb.focus({ preventScroll: true });
                    canvas.dispatchEvent(new KeyboardEvent(event.type, event));
                }, { capture: true });
            }
            const sizes = new ResizeObserver(place);
            sizes.observe(stage);
            sizes.observe(canvas);
            undo.signal.addEventListener("abort", () => sizes.disconnect());
            place();
            say("connected", "");
            // Out of sight until the page has taken that in.
            requestAnimationFrame(() => rfb.focus({ preventScroll: true }));
        };

        const start = async () => {
            let modules;
            try {
                modules = await Promise.all([
                    import("./vendor/novnc/core/rfb.js"),
                    import("./vendor/novnc/core/input/keyboard.js"),
                    import("./vendor/novnc/core/input/keysymdef.js"),
                ]);
            } catch {
                return end("load");
            }
            if (isOver) return;
            RFB = modules[0].default;
            socket = new WebSocket(url, protocols);
            // Before noVNC, which does not pass the code on.
            socket.addEventListener("close", (event) => {
                code = event.code;
            });
            stage.append(host);
            rfb = new RFB(host, socket, { credentials, shared: true });
            canvas = host.querySelector("canvas");
            rfb.background = "transparent";
            rfb.scaleViewport = true;
            // Apple's server sends ZRLE or Zlib, which lose nothing. These count for others.
            rfb.qualityLevel = 5;
            rfb.compressionLevel = 6;
            // Without a pointer in sight nobody could aim.
            rfb.showDotCursor = true;
            rfb.addEventListener("securityfailure", () => {
                isRefused = true;
            });
            rfb.addEventListener("disconnect", () => {
                rfb = null;
                isConnected = false;
                end(isRefused ? "refused" : code);
            });
            rfb.addEventListener("connect", () => connected(modules[1].default, modules[2].default));
        };
        start().catch(() => end(0));

        return {
            close: () => end(null),
            press: (key) => isConnected && sendKey(KEYS[key], key),
            hold: (key) => hold(key, !held.has(key)),
            right: () => setRight(!rightNext),
            zoom: (by) => {
                const room = stage.getBoundingClientRect();
                const wanted = zoom * by < 1.05 ? 1 : zoom * by;
                zoomTo(wanted, room.left + room.width / 2, room.top + room.height / 2);
            },
            type: () => {
                if (!isConnected) return;
                if (document.activeElement === field) rfb.focus({ preventScroll: true });
                else field.focus({ preventScroll: true });
            },
        };
    };
})();
