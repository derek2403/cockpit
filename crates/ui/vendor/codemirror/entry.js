// The editor for text files: CodeMirror with what cockpit needs of it, as `window.cockpitEditor`.
// README.md says how to build codemirror.min.js from this.
import { defaultKeymap, history, historyKeymap, indentWithTab, isolateHistory, redo, undo } from "@codemirror/commands";
import { cpp } from "@codemirror/lang-cpp";
import { css } from "@codemirror/lang-css";
import { go } from "@codemirror/lang-go";
import { html } from "@codemirror/lang-html";
import { java } from "@codemirror/lang-java";
import { javascript } from "@codemirror/lang-javascript";
import { json } from "@codemirror/lang-json";
import { markdown } from "@codemirror/lang-markdown";
import { php } from "@codemirror/lang-php";
import { python } from "@codemirror/lang-python";
import { rust } from "@codemirror/lang-rust";
import { sql } from "@codemirror/lang-sql";
import { xml } from "@codemirror/lang-xml";
import { yaml } from "@codemirror/lang-yaml";
import { bracketMatching, HighlightStyle, indentOnInput, indentUnit, StreamLanguage, syntaxHighlighting } from "@codemirror/language";
import { csharp, dart, kotlin, scala } from "@codemirror/legacy-modes/mode/clike";
import { dockerFile } from "@codemirror/legacy-modes/mode/dockerfile";
import { lua } from "@codemirror/legacy-modes/mode/lua";
import { properties } from "@codemirror/legacy-modes/mode/properties";
import { ruby } from "@codemirror/legacy-modes/mode/ruby";
import { shell } from "@codemirror/legacy-modes/mode/shell";
import { swift } from "@codemirror/legacy-modes/mode/swift";
import { toml } from "@codemirror/legacy-modes/mode/toml";
import { diff, unifiedMergeView } from "@codemirror/merge";
import { highlightSelectionMatches, openSearchPanel, search, searchKeymap, searchPanelOpen } from "@codemirror/search";
import { Compartment, EditorState, Prec, Text } from "@codemirror/state";
import { drawSelection, EditorView, highlightActiveLine, highlightActiveLineGutter, highlightSpecialChars, keymap, lineNumbers } from "@codemirror/view";
import { tags as t } from "@lezer/highlight";

const stream = (mode) => () => StreamLanguage.define(mode);
const script = (options) => () => javascript(options);
const page = () => html({ autoCloseTags: false });

/** By the names that `highlight::file_language` gives: mostly the extension. */
const LANGUAGES = [
    ["js mjs cjs jsx", script({ jsx: true })],
    ["ts mts cts", script({ typescript: true })],
    ["tsx", script({ typescript: true, jsx: true })],
    ["html htm xhtml vue svelte", page],
    ["css scss less", css],
    ["json jsonc json5 jsonl webmanifest map", json],
    ["md markdown mdx", () => markdown({ codeLanguages: (info) => language(info.split(/[\s,{]/)[0].toLowerCase())?.language, completeHTMLTags: false })],
    ["py pyi pyw python", python],
    ["rs rust", rust],
    ["go", go],
    ["java", java],
    ["c h cc cpp cxx hh hpp hxx ino m mm", cpp],
    ["sql", sql],
    ["yaml yml", yaml],
    ["php", php],
    ["xml svg plist xsd xsl rss atom", xml],
    ["sh bash zsh fish ksh command shell console", stream(shell)],
    ["toml", stream(toml)],
    ["rb ruby rake gemspec", stream(ruby)],
    ["swift", stream(swift)],
    ["kt kts kotlin", stream(kotlin)],
    ["dockerfile", stream(dockerFile)],
    ["cs", stream(csharp)],
    ["dart", stream(dart)],
    ["scala", stream(scala)],
    ["lua", stream(lua)],
    ["env ini properties cfg conf editorconfig", stream(properties)],
];

const language = (name) => LANGUAGES.find(([names]) => names.split(" ").includes(name))?.[1]();

/** The classes that the rest of cockpit colours code with. */
const colours = HighlightStyle.define([
    { tag: [t.comment, t.meta, t.processingInstruction], class: "tk-comment" },
    { tag: [t.keyword, t.modifier, t.tagName, t.self, t.bool, t.null, t.heading], class: "tk-keyword" },
    { tag: [t.string, t.special(t.string), t.regexp, t.monospace, t.attributeValue], class: "tk-string" },
    { tag: [t.number, t.unit, t.color, t.escape], class: "tk-number" },
    { tag: [t.typeName, t.className, t.namespace], class: "tk-type" },
    { tag: [t.function(t.variableName), t.function(t.propertyName), t.macroName, t.labelName], class: "tk-command" },
    { tag: [t.definition(t.propertyName), t.attributeName, t.special(t.variableName), t.link, t.url], class: "tk-variable" },
    { tag: [t.operator, t.logicOperator, t.compareOperator, t.arithmeticOperator], class: "tk-operator" },
    { tag: t.strong, fontWeight: "600" },
    { tag: t.emphasis, fontStyle: "italic" },
]);

/** What one step of indenting is in this file: a tab, or the least number of spaces in use. */
const indentation = (doc) => {
    let least = 9;
    let tabs = 0;
    let spaces = 0;
    for (let n = 1; n <= Math.min(doc.lines, 2000); n++) {
        const start = /^(\t+|  +)(?=[^\s*])/.exec(doc.line(n).text)?.[0];
        if (!start) continue;
        if (start[0] === "\t") {
            tabs++;
        } else {
            spaces++;
            least = Math.min(least, start.length);
        }
    }
    if (tabs > spaces) return "\t";
    return " ".repeat(least > 8 ? 4 : least);
};

const SEPARATORS = { lf: "\n", crlf: "\r\n", cr: "\r" };
const NEWLINE = /\r\n?|\n/;

const button = (text, label, act) => {
    const button = document.createElement("button");
    button.type = "button";
    button.className = "button is-small";
    button.textContent = text;
    button.title = label;
    // The editor keeps the focus, and with it an on-screen keyboard.
    button.addEventListener("mousedown", (event) => event.preventDefault());
    button.addEventListener("click", act);
    return button;
};

/** Both versions in the text: what is on the Mac above what is written here. */
const both = (theirs) =>
    unifiedMergeView({
        original: theirs,
        mergeControls: (type, act) =>
            type === "accept"
                ? button("Keep mine", "Keep what is written here", act)
                : button("Take the new one", "Take what is on the Mac here", act),
    });

/**
 * Shows an editor in `host`. `say` hears "change" after each change of the text, with "yes" if
 * it then differs from the saved one.
 */
const open = (host, options, say) => {
    const { language: name, ending, line, wrap, touch } = options;
    // With mixed line ends every one stays as it is: the odd ones are shown as a character.
    let separator = SEPARATORS[ending];
    const parse = (text) => Text.of(text.split(separator ? NEWLINE : "\n"));
    const plain = (doc) => doc.sliceString(0, doc.length);
    let saved = parse(options.saved);
    const wrapping = new Compartment();
    const comparing = new Compartment();
    const splitting = new Compartment();
    const lines = (on) => (on ? EditorView.lineWrapping : []);
    const splits = () =>
        separator
            ? []
            : [
                  EditorState.lineSeparator.of("\n"),
                  EditorView.clipboardInputFilter.of((text) => text.replace(/\r\n?/g, "\n")),
              ];
    const doc = parse(options.text);

    const view = new EditorView({
        parent: host,
        state: EditorState.create({
            doc,
            extensions: [
                splitting.of(splits()),
                lineNumbers(),
                highlightSpecialChars(),
                history(),
                // On touch the selection of the system has handles and a magnifier.
                touch ? [] : [drawSelection(), EditorState.allowMultipleSelections.of(true)],
                highlightActiveLine(),
                highlightActiveLineGutter(),
                highlightSelectionMatches(),
                bracketMatching(),
                indentOnInput(),
                indentUnit.of(indentation(doc)),
                EditorState.tabSize.of(4),
                syntaxHighlighting(colours),
                language(name) ?? [],
                search({ top: true }),
                EditorState.phrases.of({
                    next: "Next",
                    previous: "Previous",
                    all: "Select all",
                    "match case": "Match case",
                    regexp: "Pattern",
                    "by word": "Whole words",
                    replace: "Replace",
                    "replace all": "Replace all",
                    close: "Close",
                }),
                wrapping.of(lines(wrap)),
                comparing.of([]),
                Prec.low(keymap.of([...searchKeymap, ...historyKeymap, indentWithTab, ...defaultKeymap])),
                EditorView.contentAttributes.of({
                    "aria-label": "Text of the file",
                    autocapitalize: "off",
                    autocomplete: "off",
                    autocorrect: "off",
                    spellcheck: "false",
                }),
                EditorView.updateListener.of((update) => {
                    if (update.docChanged) tell();
                    if (searchPanelOpen(update.state)) quiet();
                }),
            ],
        }),
    });

    const tell = () => say("change", view.state.doc.eq(saved) ? "" : "yes");
    /** iPadOS would correct what is searched for. */
    const quiet = () => {
        for (const field of host.querySelectorAll(".cm-search input:not([autocorrect])")) {
            for (const name of ["autocorrect", "autocapitalize", "autocomplete"]) field.setAttribute(name, "off");
            field.setAttribute("spellcheck", "false");
        }
    };

    // The page has shortcuts of its own. What types, and Escape, is only for the editor.
    const ended = new AbortController();
    host.addEventListener(
        "keydown",
        (event) => {
            const types = !(event.metaKey || event.ctrlKey) || event.key === " " || event.altKey;
            if (types && event.key !== "F5") event.stopPropagation();
        },
        { signal: ended.signal },
    );

    /** Only what is different changes, so that the place and the cursor stay. */
    const change = (doc, more = {}) => {
        const changes = diff(plain(view.state.doc), plain(doc), { scanLimit: 500, timeout: 200 }).map(({ fromA, toA, fromB, toB }) => ({
            from: fromA,
            to: toA,
            insert: doc.slice(fromB, toB),
        }));
        // One step back brings back what was there.
        view.dispatch({ changes, annotations: isolateHistory.of("full"), ...more });
    };

    /** The first line in view. */
    const place = () => {
        const top = view.scrollDOM.scrollTop;
        return view.state.doc.lineAt(view.lineBlockAtHeight(top).from).number;
    };

    if (line > 1) {
        const at = view.state.doc.line(Math.min(line, view.state.doc.lines)).from;
        view.dispatch({ selection: { anchor: at }, effects: EditorView.scrollIntoView(at, { y: "start" }) });
    }

    return {
        text: () => view.state.doc.sliceString(0, view.state.doc.length, separator ?? "\n"),
        /** Whether the text is this one. */
        is: (text) => view.state.doc.eq(parse(text)),
        /** Counts the text as saved in this form, which need not be what is in the editor. */
        saved: (text) => {
            saved = parse(text);
            tell();
        },
        /** Takes another text for the one in the editor, and its line ends. */
        load: (text, ending) => {
            separator = SEPARATORS[ending];
            view.dispatch({ effects: splitting.reconfigure(splits()) });
            change(parse(text));
        },
        /** Leaves the text as it is, but one step back in time is now the other one. */
        keep: (text, ending) => {
            const { doc, selection } = view.state;
            if (separator) separator = SEPARATORS[ending] ?? separator;
            change(parse(text));
            change(doc, { selection });
        },
        /** Shows another version in the text, or with `null` no longer. */
        compare: (text) => {
            const theirs = text == null ? null : parse(text);
            const effects = [comparing.reconfigure(theirs ? both(theirs) : [])];
            const first = theirs && diff(plain(view.state.doc), plain(theirs), { scanLimit: 500, timeout: 200 })[0];
            if (first) effects.push(EditorView.scrollIntoView(first.fromA, { y: "center" }));
            view.dispatch({ effects });
        },
        wrap: (on) => view.dispatch({ effects: wrapping.reconfigure(lines(on)) }),
        find: () => openSearchPanel(view),
        undo: () => undo(view),
        redo: () => redo(view),
        focus: () => view.focus(),
        place,
        close: () => {
            ended.abort();
            view.destroy();
        },
    };
};

window.cockpitEditor = { open };
