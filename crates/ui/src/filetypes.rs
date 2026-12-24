//! The coloured icons for kinds of files and folders, as in VS Code. The pictures are in
//! `assets/filetypes.css`, one class for each.

use leptos::prelude::*;

/// Files that are known by their whole name, or by how it begins. In small letters.
fn by_name(name: &str) -> Option<&'static str> {
    let icon = match name {
        "cargo.toml"
        | "cargo.lock"
        | "rust-toolchain"
        | "rust-toolchain.toml"
        | "rustfmt.toml"
        | ".rustfmt.toml"
        | "clippy.toml" => "rust",
        "package.json" | "package-lock.json" | ".nvmrc" | ".node-version" => "nodejs",
        ".npmrc" | ".npmignore" => "npm",
        "pnpm-lock.yaml" | "pnpm-workspace.yaml" => "pnpm",
        "yarn.lock" | ".yarnrc" | ".yarnrc.yml" => "yarn",
        "claude.md" | "claude.local.md" | ".claude.json" => "claude",
        "agents.md" => "agent",
        "todo" | "todo.md" | "todo.txt" => "todo",
        ".gitignore"
        | ".gitattributes"
        | ".gitmodules"
        | ".gitkeep"
        | ".gitconfig"
        | ".git-blame-ignore-revs" => "git",
        ".dockerignore" | "compose.yml" | "compose.yaml" => "docker",
        "makefile" | "gnumakefile" => "makefile",
        "cmakelists.txt" => "cmake",
        "justfile" | ".justfile" => "just",
        "foundry.toml" | "remappings.txt" => "solidity",
        "go.mod" | "go.sum" | "go.work" | "go.work.sum" => "go",
        "gemfile" | "gemfile.lock" | "rakefile" => "ruby",
        "requirements.txt" | "pyproject.toml" | "pipfile" | ".python-version" => "python",
        "composer.json" | "composer.lock" => "php",
        "gradlew" | "gradlew.bat" => "gradle",
        "nginx.conf" => "nginx",
        "vercel.json" | ".vercelignore" => "vercel",
        "turbo.json" => "turborepo",
        ".editorconfig" => "settings",
        ".zshrc" | ".zprofile" | ".zshenv" | ".bashrc" | ".bash_profile" | ".profile" => "console",
        _ => return by_start(name),
    };
    Some(icon)
}

const STARTS: [(&str, &str); 16] = [
    (".env", "tune"),
    ("dockerfile", "docker"),
    ("docker-compose", "docker"),
    ("next.config.", "next"),
    ("next-env.d.", "next"),
    ("vite.config.", "vite"),
    ("vitest.config.", "vitest"),
    ("tailwind.config.", "tailwindcss"),
    ("eslint.config.", "eslint"),
    (".eslint", "eslint"),
    ("prettier.config.", "prettier"),
    (".prettier", "prettier"),
    ("hardhat.config.", "hardhat"),
    ("svelte.config.", "svelte"),
    ("jest.config.", "jest"),
    ("playwright.config.", "playwright"),
];

fn by_start(name: &str) -> Option<&'static str> {
    let start = STARTS.iter().find(|(start, _)| name.starts_with(start));
    if let Some((_, icon)) = start {
        return Some(icon);
    }
    let (stem, ending) = name.split_once('.').unwrap_or((name, ""));
    // README.zh.md too, but not license.rs, which is code.
    let is_text = ending.is_empty()
        || [".md", ".txt", ".rst"]
            .iter()
            .any(|text| name.ends_with(text));
    match stem {
        "readme" if is_text => Some("readme"),
        "license" | "licence" | "copying" | "notice" if is_text => Some("license"),
        "changelog" | "changes" | "history" if is_text => Some("changelog"),
        _ if stem.starts_with("license-") && is_text => Some("license"),
        _ if stem.starts_with("tsconfig") && ending.ends_with("json") => Some("tsconfig"),
        _ => None,
    }
}

/// By what follows the last dot, and before it what makes a test or only types.
fn by_ending(name: &str) -> &'static str {
    let Some((stem, ending)) = name.rsplit_once('.') else {
        return "file";
    };
    let is_test = stem.ends_with(".test") || stem.ends_with(".spec");
    match ending {
        "ts" | "mts" | "cts" if stem.ends_with(".d") => "typescript-def",
        "ts" | "mts" | "cts" if is_test => "test-ts",
        "js" | "mjs" | "cjs" if is_test => "test-js",
        "tsx" | "jsx" if is_test => "test-jsx",
        "ts" | "mts" | "cts" => "typescript",
        "js" | "mjs" | "cjs" => "javascript",
        "tsx" => "react_ts",
        "jsx" => "react",
        "rs" => "rust",
        "toml" => "toml",
        "json" | "jsonc" | "json5" | "jsonl" | "ndjson" | "map" | "webmanifest" => "json",
        "md" | "markdown" | "rst" => "markdown",
        "mdx" => "mdx",
        "html" | "htm" => "html",
        "css" | "pcss" => "css",
        "scss" | "sass" => "sass",
        "less" => "less",
        "svg" => "svg",
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "avif" | "heic" | "heif" | "bmp" | "tif"
        | "tiff" | "ico" | "icns" | "psd" => "image",
        "mp4" | "mov" | "m4v" | "webm" | "mkv" | "avi" => "video",
        "mp3" | "m4a" | "wav" | "aac" | "flac" | "ogg" | "opus" | "aiff" | "aif" => "audio",
        "ttf" | "otf" | "woff" | "woff2" | "ttc" | "eot" => "font",
        "pdf" => "pdf",
        "zip" | "gz" | "tgz" | "tar" | "bz2" | "xz" | "zst" | "7z" | "rar" | "jar" | "dmg" => "zip",
        "sh" | "bash" | "zsh" | "fish" | "command" | "bat" | "cmd" | "ps1" => "console",
        "py" | "pyi" | "pyw" => "python",
        "ipynb" => "jupyter",
        "go" => "go",
        "java" | "class" => "java",
        "kt" | "kts" => "kotlin",
        "gradle" => "gradle",
        "swift" => "swift",
        "c" => "c",
        "cpp" | "cc" | "cxx" => "cpp",
        "h" | "hpp" | "hh" | "hxx" => "h",
        "m" | "mm" => "objective-c",
        "cs" => "csharp",
        "rb" | "erb" | "gemspec" => "ruby",
        "php" => "php",
        "lua" => "lua",
        "zig" => "zig",
        "sql" | "sqlite" | "sqlite3" | "db" => "database",
        "yaml" | "yml" => "yaml",
        "xml" | "plist" | "xsd" | "xsl" => "xml",
        "dockerfile" => "docker",
        "lock" | "lockb" => "lock",
        "vue" => "vue",
        "svelte" => "svelte",
        "astro" => "astro",
        "sol" => "solidity",
        "txt" | "text" | "rtf" => "document",
        "doc" | "docx" => "word",
        "csv" | "tsv" | "xls" | "xlsx" => "table",
        "log" => "log",
        "diff" | "patch" => "diff",
        "key" | "pem" | "pub" | "p8" | "p12" => "key",
        "crt" | "cer" | "cert" => "certificate",
        "mk" => "makefile",
        "cmake" => "cmake",
        "tf" | "tfvars" => "terraform",
        "wasm" | "wat" => "webassembly",
        "graphql" | "gql" => "graphql",
        "prisma" => "prisma",
        "ini" | "conf" | "cfg" | "config" | "properties" => "settings",
        _ => "file",
    }
}

fn folder(name: &str) -> &'static str {
    // .github, __tests__ and _utils are what they are without the marks.
    match name.trim_matches(['.', '_']) {
        "src" | "source" | "sources" => "folder-src",
        "test" | "tests" | "testing" | "spec" | "specs" | "e2e" | "fixtures" => "folder-test",
        "doc" | "docs" | "documents" | "documentation" => "folder-docs",
        "public" | "www" | "web" | "website" | "site" => "folder-public",
        "node_modules" | "node" => "folder-node",
        "git" | "githooks" | "husky" => "folder-git",
        "github" => "folder-github",
        "config" | "configs" | "conf" | "settings" | "cargo" => "folder-config",
        "components" | "widgets" => "folder-components",
        "images" | "image" | "img" | "imgs" | "icons" | "screenshots" | "pictures" => {
            "folder-images"
        }
        "css" | "style" | "styles" | "stylesheets" => "folder-css",
        "resource" | "resources" | "res" | "assets" | "static" => "folder-resource",
        "fonts" | "font" => "folder-font",
        "api" | "apis" => "folder-api",
        "dist" | "build" | "out" | "output" | "release" | "bin" | "next" => "folder-dist",
        "script" | "scripts" | "xtask" => "folder-scripts",
        "lib" | "libs" | "library" | "vendor" | "third_party" | "crates" => "folder-lib",
        "app" | "apps" | "application" => "folder-app",
        "target" => "folder-target",
        "claude" => "folder-claude",
        "vscode" => "folder-vscode",
        "server" | "servers" | "backend" => "folder-server",
        "client" | "clients" | "frontend" => "folder-client",
        "db" | "data" | "database" | "databases" | "sql" => "folder-database",
        "util" | "utils" | "utilities" => "folder-utils",
        "hook" | "hooks" => "folder-hook",
        "contract" | "contracts" => "folder-contract",
        "view" | "views" | "pages" | "screens" => "folder-views",
        "temp" | "tmp" | "cache" => "folder-temp",
        "package" | "packages" | "pkg" => "folder-packages",
        "example" | "examples" | "demo" | "demos" | "samples" => "folder-examples",
        "prisma" => "folder-prisma",
        "log" | "logs" => "folder-log",
        _ => "folder",
    }
}

/// The class of the icon for a file or folder with this name.
fn type_class(name: &str, is_folder: bool, is_open: bool) -> String {
    let name = name.to_lowercase();
    if is_folder {
        let end = if is_open { "-open" } else { "" };
        return format!("type-{}{end}", folder(&name));
    }
    format!(
        "type-{}",
        by_name(&name).unwrap_or_else(|| by_ending(&name))
    )
}

/// Says no more than the name beside it, so it is not read out.
#[component]
pub fn TypeIcon(
    name: String,
    is_folder: bool,
    #[prop(optional, into)] open: Signal<bool>,
) -> impl IntoView {
    let class = move |is_open| format!("type-icon {}", type_class(&name, is_folder, is_open));
    // Only a folder changes; a file needs nothing that watches.
    if is_folder {
        view! { <span class=move || class(open.get()) aria-hidden="true"></span> }.into_any()
    } else {
        view! { <span class=class(false) aria-hidden="true"></span> }.into_any()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str) -> String {
        type_class(name, false, false)
    }

    #[test]
    fn whole_names_before_endings() {
        let known = [
            ("Cargo.toml", "rust"),
            ("Cargo.lock", "rust"),
            ("Trunk.toml", "toml"),
            ("package.json", "nodejs"),
            ("data.json", "json"),
            (".gitignore", "git"),
            (".env", "tune"),
            (".env.local", "tune"),
            ("Dockerfile", "docker"),
            ("Dockerfile.dev", "docker"),
            ("docker-compose.prod.yml", "docker"),
            ("README.md", "readme"),
            ("README.zh.md", "readme"),
            ("CLAUDE.md", "claude"),
            ("LICENSE", "license"),
            ("LICENSE-MIT", "license"),
            ("license.rs", "rust"),
            ("history.ts", "typescript"),
            ("next.config.mjs", "next"),
            ("tsconfig.json", "tsconfig"),
            ("tsconfig.app.json", "tsconfig"),
            ("foundry.toml", "solidity"),
            ("bun.lock", "lock"),
        ];
        for (name, icon) in known {
            assert_eq!(file(name), format!("type-{icon}"), "{name}");
        }
    }

    #[test]
    fn endings() {
        let known = [
            ("main.rs", "rust"),
            ("a.ts", "typescript"),
            ("a.test.ts", "test-ts"),
            ("a.spec.js", "test-js"),
            ("a.test.tsx", "test-jsx"),
            ("x.d.ts", "typescript-def"),
            ("d.ts", "typescript"),
            ("App.TSX", "react_ts"),
            ("PHOTO.JPG", "image"),
            ("a.tar.gz", "zip"),
            ("notes", "file"),
            ("a.", "file"),
            ("a.unheard-of", "file"),
            ("", "file"),
        ];
        for (name, icon) in known {
            assert_eq!(file(name), format!("type-{icon}"), "{name}");
        }
    }

    #[test]
    fn folders() {
        let shut = |name| type_class(name, true, false);
        assert_eq!(shut("src"), "type-folder-src");
        assert_eq!(type_class("SRC", true, true), "type-folder-src-open");
        assert_eq!(shut("__tests__"), "type-folder-test");
        assert_eq!(shut(".github"), "type-folder-github");
        assert_eq!(shut("anything"), "type-folder");
        assert_eq!(type_class("main.rs", true, true), "type-folder-open");
    }

    /// A class without a picture would leave a hole in the row, and one that nothing
    /// names would only make the page heavier.
    #[test]
    fn every_icon_has_its_picture() {
        let css = include_str!("../assets/filetypes.css");
        let code = include_str!("filetypes.rs");
        let code = code.split("#[cfg(test)]").next().unwrap();
        let drawn: Vec<&str> = css
            .lines()
            .filter_map(|line| {
                line.strip_prefix(".type-")?
                    .split_once(" { background-image")
            })
            .map(|(name, _)| name)
            .collect();
        for name in &drawn {
            let named = format!("\"{}\"", name.trim_end_matches("-open"));
            assert!(code.contains(&named), "{name} is not used");
        }
        let results = code.split("=> ").skip(1).filter_map(|rest| {
            let rest = rest.trim_start_matches("Some(").trim_start_matches("{\n");
            rest.trim_start().strip_prefix('"')?.split('"').next()
        });
        for name in results.chain(STARTS.map(|(_, icon)| icon)) {
            assert!(drawn.contains(&name), "{name} has no picture");
            if name.starts_with("folder") {
                assert!(drawn.contains(&format!("{name}-open").as_str()), "{name}");
            }
        }
    }
}
