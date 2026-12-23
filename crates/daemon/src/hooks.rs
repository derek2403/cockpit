//! Puts the permission hook into Claude Code's settings and takes it out again. It only runs
//! when the user asks for it.
//!
//! The file belongs to the user. So the text around the hook stays as it is, to the byte: the
//! change is cut into the text instead of writing the parsed settings anew.

use std::{
    env,
    fmt::{self, Write as _},
    fs,
    io::{self, Write as _},
    ops::Range,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

use serde::{
    Deserialize, Deserializer,
    de::{MapAccess, Visitor},
};
use serde_json::{Value, json, value::RawValue};

use crate::{config::HookAccess, outside::LONGEST_WAIT, state::now_ms};

const EVENT: &str = "PermissionRequest";
/// A part of the command that no other hook has.
const MARK: &str = " hooks ask --env-file ";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    Install,
    Uninstall,
}

pub struct Request {
    pub change: Change,
    pub settings: Option<PathBuf>,
    pub env_file: Option<PathBuf>,
    pub dry_run: bool,
}

/// Carries it out and returns what to tell the user.
pub fn run(request: Request) -> Result<String, String> {
    let program = env::current_exe()
        .and_then(|path| path.canonicalize())
        .map_err(|e| format!("cannot tell where this program is: {e}"))?;
    let given = request.env_file.is_some();
    let env_file = env_file(request.env_file, &program);
    let access = match (&env_file, request.change) {
        (Some(path), _) => {
            let access = HookAccess::load(path);
            // Taking the hook out must work without the rest of cockpit.
            match (access, request.change) {
                (Err(e), Change::Install) => return Err(e),
                (access, _) => access.ok(),
            }
        }
        (None, Change::Install) => {
            return Err("name the daemon's env file with --env-file".into());
        }
        (None, Change::Uninstall) => None,
    };
    if given && access.is_none() {
        return Err("--env-file cannot be read".into());
    }
    let settings = match request.settings {
        Some(path) => path,
        None => claude_dir(access.and_then(|access| access.claude_dir))?.join("settings.json"),
    };
    // A link stays one; what it points to is changed.
    let settings = settings.canonicalize().unwrap_or(settings);
    let before = match fs::read_to_string(&settings) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("cannot read {}: {e}", settings.display())),
    };
    let text = before.as_deref().unwrap_or("{}\n");
    let refuse = |e: String| format!("{}: {e}. Nothing was changed", settings.display());
    let (after, news) = match (request.change, &env_file) {
        (Change::Install, Some(env_file)) => {
            let command = command(&program, env_file)?;
            let after = install(text, &command).map_err(refuse)?;
            let group = serde_json::to_string_pretty(&group(&command));
            let news = format!(
                "add to hooks.{EVENT}:\n{}",
                group.map_err(|e| e.to_string())?
            );
            (after, news)
        }
        _ => {
            let after = uninstall(text).map_err(refuse)?;
            (after, format!("remove cockpit's hook from hooks.{EVENT}"))
        }
    };
    let place = settings.display();
    if after == text {
        return Ok(match request.change {
            Change::Install => format!("The hook is already in {place}; nothing to change."),
            Change::Uninstall => format!("There is no hook of cockpit in {place}."),
        });
    }
    if request.dry_run {
        return Ok(format!(
            "This would change {place}. Nothing else in it changes:\n\n{news}"
        ));
    }
    let backup = replace(&settings, before.as_deref(), &after)?;
    let mut report = format!("Changed {place}:\n\n{news}\n");
    if let Some(backup) = backup {
        let _ = write!(report, "\nThe file as it was: {}", backup.display());
    }
    if request.change == Change::Install {
        let _ = write!(
            report,
            "\nTo undo this: {} hooks uninstall",
            program.display()
        );
        let settings: Value = serde_json::from_str(&after).unwrap_or_default();
        if settings["disableAllHooks"] == true {
            report += "\nNote that \"disableAllHooks\" in this file switches the hook off.";
        }
    }
    Ok(report)
}

/// The one given, or that of the installation this program is in.
fn env_file(given: Option<PathBuf>, program: &Path) -> Option<PathBuf> {
    let installed = || {
        let file = program.parent()?.parent()?.join("env");
        file.is_file().then_some(file)
    };
    let file = given.or_else(installed)?;
    Some(file.canonicalize().unwrap_or(file))
}

fn claude_dir(configured: Option<PathBuf>) -> Result<PathBuf, String> {
    let home = env::var_os("HOME").map(PathBuf::from);
    let home = home.ok_or("HOME is not set")?;
    Ok(match configured {
        Some(dir) => match dir.strip_prefix("~") {
            Ok(rest) => home.join(rest),
            Err(_) => dir,
        },
        None => home.join(".claude"),
    })
}

fn command(program: &Path, env_file: &Path) -> Result<String, String> {
    Ok(format!("{}{MARK}{}", quoted(program)?, quoted(env_file)?))
}

/// For the shell that runs the hook.
fn quoted(path: &Path) -> Result<String, String> {
    let path = path.to_str().ok_or("a path here is not valid text")?;
    Ok(format!("'{}'", path.replace('\'', r"'\''")))
}

fn group(command: &str) -> Value {
    // A little longer than the daemon lets it wait, which then ends it in order.
    let timeout = LONGEST_WAIT.as_secs() + 60;
    let hook = json!({"type": "command", "command": command, "timeout": timeout});
    json!({"matcher": "", "hooks": [hook]})
}

/// The entries of an object, in order, each still a piece of the text it came from.
struct Entries<'a>(Vec<(String, &'a RawValue)>);

impl<'de: 'a, 'a> Deserialize<'de> for Entries<'a> {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        struct EntriesVisitor;
        impl<'de> Visitor<'de> for EntriesVisitor {
            type Value = Entries<'de>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut entries: Vec<(String, &RawValue)> = Vec::new();
                while let Some((key, value)) = map.next_entry::<String, &RawValue>()? {
                    if entries.iter().any(|(known, _)| *known == key) {
                        let twice = format!("{key:?} is there twice");
                        return Err(serde::de::Error::custom(twice));
                    }
                    entries.push((key, value));
                }
                Ok(Entries(entries))
            }
        }
        de.deserialize_map(EntriesVisitor)
    }
}

/// A list or object, by its place in the text, with what is in it.
type Found<T> = Option<(Range<usize>, Vec<T>)>;

/// The places in the settings that matter here.
struct Parsed<'a> {
    /// Where the outermost object is.
    top: Range<usize>,
    top_entries: Vec<(String, &'a RawValue)>,
    hooks: Found<(String, &'a RawValue)>,
    groups: Found<&'a RawValue>,
}

impl<'a> Parsed<'a> {
    fn new(text: &'a str) -> Result<Self, String> {
        let entries = |raw: &'a RawValue, name: &str| {
            serde_json::from_str::<Entries>(raw.get())
                .map(|entries| entries.0)
                .map_err(|e| format!("{name} cannot be read as an object ({e})"))
        };
        let top: &RawValue = serde_json::from_str(text).map_err(|e| format!("not JSON ({e})"))?;
        let top_entries = entries(top, "the file")?;
        let mut parsed = Self {
            top: range(text, top),
            top_entries,
            hooks: None,
            groups: None,
        };
        if let Some(raw) = value_of(&parsed.top_entries, "hooks") {
            let inner = entries(raw, "\"hooks\"")?;
            if let Some(raw) = value_of(&inner, EVENT) {
                let groups: Vec<&RawValue> = serde_json::from_str(raw.get())
                    .map_err(|_| format!("\"hooks.{EVENT}\" is not a list"))?;
                parsed.groups = Some((range(text, raw), groups));
            }
            parsed.hooks = Some((range(text, raw), inner));
        }
        Ok(parsed)
    }
}

fn value_of<'a>(entries: &[(String, &'a RawValue)], key: &str) -> Option<&'a RawValue> {
    let mut entries = entries.iter();
    entries
        .find(|(known, _)| known == key)
        .map(|(_, value)| *value)
}

/// Where `part`, which was parsed out of `text`, is in it.
fn range(text: &str, part: &RawValue) -> Range<usize> {
    let start = part.get().as_ptr() as usize - text.as_ptr() as usize;
    start..start + part.get().len()
}

fn install(text: &str, command: &str) -> Result<String, String> {
    if commands_of(text)? == [command] {
        return Ok(text.to_owned());
    }
    // One of an earlier installation is replaced.
    let base = uninstall(text)?;
    let parsed = Parsed::new(&base)?;
    let group = group(command);
    let last = |entries: &[(String, &RawValue)]| {
        let last = entries.last();
        last.map(|(_, value)| range(&base, value).end)
    };
    let after = if let Some((place, groups)) = &parsed.groups {
        let last = groups.last().map(|raw| range(&base, raw).end);
        insert(&base, place, last, 2, &pretty(&group, 3))
    } else if let Some((place, entries)) = &parsed.hooks {
        let entry = format!("\"{EVENT}\": {}", pretty(&json!([group]), 2));
        insert(&base, place, last(entries), 1, &entry)
    } else {
        let entry = format!("\"hooks\": {}", pretty(&json!({ EVENT: [group] }), 1));
        insert(&base, &parsed.top, last(&parsed.top_entries), 0, &entry)
    };
    // The text was cut by hand, so its meaning is checked against the plain way.
    let mut expected: Value = serde_json::from_str(&base).map_err(|e| e.to_string())?;
    let hooks = &mut expected["hooks"];
    match hooks[EVENT].as_array_mut() {
        Some(groups) => groups.push(group),
        None => hooks[EVENT] = json!([group]),
    }
    check(after, &expected)
}

/// Removes every hook of cockpit, and what was only there for it.
fn uninstall(text: &str) -> Result<String, String> {
    let mut text = text.to_owned();
    // Each round takes out one piece.
    loop {
        let Some((cut, expected)) = next_cut(&text)? else {
            return Ok(text);
        };
        text = check(cut, &expected)?;
    }
}

fn next_cut(text: &str) -> Result<Option<(String, Value)>, String> {
    let parsed = Parsed::new(text)?;
    let Some((place, groups)) = &parsed.groups else {
        return Ok(None);
    };
    let mut expected: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    for (at, group) in groups.iter().enumerate() {
        let hooks = hooks_in(group);
        let Some(ours) = hooks.iter().position(|hook| is_ours(hook)) else {
            continue;
        };
        if hooks.len() > 1 {
            let entries: Entries = serde_json::from_str(group.get()).map_err(|e| e.to_string())?;
            let list = value_of(&entries.0, "hooks").ok_or("no list of hooks")?;
            let parts: Vec<_> = hooks.iter().map(|hook| range(text, hook)).collect();
            let list_of = &mut expected["hooks"][EVENT][at]["hooks"];
            list_of.as_array_mut().map(|list| list.remove(ours));
            return Ok(Some((
                remove(text, &range(text, list), &parts, ours),
                expected,
            )));
        }
        if groups.len() > 1 {
            let parts: Vec<_> = groups.iter().map(|group| range(text, group)).collect();
            let list = &mut expected["hooks"][EVENT];
            list.as_array_mut().map(|list| list.remove(at));
            return Ok(Some((remove(text, place, &parts, at), expected)));
        }
        let Some((hooks_place, hooks)) = &parsed.hooks else {
            break;
        };
        let (place, entries, key) = if hooks.len() > 1 {
            expected["hooks"].as_object_mut().map(|o| o.remove(EVENT));
            (hooks_place, hooks, EVENT)
        } else {
            expected.as_object_mut().map(|o| o.remove("hooks"));
            (&parsed.top, &parsed.top_entries, "hooks")
        };
        let parts = entry_ranges(text, place, entries);
        let at = entries.iter().position(|(known, _)| known == key);
        let at = at.ok_or("the hook has moved")?;
        return Ok(Some((remove(text, place, &parts, at), expected)));
    }
    Ok(None)
}

/// From the quote of each key to the end of its value.
fn entry_ranges(
    text: &str,
    object: &Range<usize>,
    entries: &[(String, &RawValue)],
) -> Vec<Range<usize>> {
    let mut from = object.start + 1;
    let mut ranges = Vec::new();
    for (_, value) in entries {
        // Between the entries there is only a comma and white space.
        let start = from + text[from..].find('"').unwrap_or(0);
        let end = range(text, value).end;
        ranges.push(start..end);
        from = end;
    }
    ranges
}

fn hooks_in(group: &RawValue) -> Vec<&RawValue> {
    let entries = serde_json::from_str::<Entries>(group.get()).ok();
    let list = entries.and_then(|entries| value_of(&entries.0, "hooks"));
    list.and_then(|list| serde_json::from_str(list.get()).ok())
        .unwrap_or_default()
}

fn command_of(hook: &RawValue) -> Option<String> {
    let hook: Value = serde_json::from_str(hook.get()).ok()?;
    Some(hook["command"].as_str()?.to_owned())
}

fn is_ours(hook: &RawValue) -> bool {
    command_of(hook).is_some_and(|command| command.contains(MARK))
}

/// The commands of cockpit's hooks in the file.
fn commands_of(text: &str) -> Result<Vec<String>, String> {
    let parsed = Parsed::new(text)?;
    let groups = parsed.groups.map(|(_, groups)| groups).unwrap_or_default();
    let hooks = groups.iter().flat_map(|group| hooks_in(group));
    let ours = hooks.filter(|hook| is_ours(hook));
    Ok(ours.filter_map(command_of).collect())
}

/// Indented like the settings that Claude Code writes, from the second line on.
fn pretty(value: &Value, level: usize) -> String {
    let text = serde_json::to_string_pretty(value).unwrap_or_default();
    text.replace('\n', &format!("\n{}", "  ".repeat(level)))
}

/// Adds `piece` as the last one of the list or object at `place`, which is `level` deep.
fn insert(
    text: &str,
    place: &Range<usize>,
    last: Option<usize>,
    level: usize,
    piece: &str,
) -> String {
    let indent = "  ".repeat(level + 1);
    match last {
        Some(end) => format!("{},\n{indent}{piece}{}", &text[..end], &text[end..]),
        None => {
            let (before, after) = (&text[..=place.start], &text[place.end - 1..]);
            format!("{before}\n{indent}{piece}\n{}{after}", "  ".repeat(level))
        }
    }
}

/// Removes one of the `parts` of the list or object at `place`, with its comma.
fn remove(text: &str, place: &Range<usize>, parts: &[Range<usize>], at: usize) -> String {
    let cut = match at {
        _ if parts.len() == 1 => place.start + 1..place.end - 1,
        0 => parts[0].start..parts[1].start,
        _ => parts[at - 1].end..parts[at].end,
    };
    format!("{}{}", &text[..cut.start], &text[cut.end..])
}

fn check(text: String, expected: &Value) -> Result<String, String> {
    match serde_json::from_str::<Value>(&text) {
        Ok(value) if value == *expected => Ok(text),
        _ => Err("the change does not work out".into()),
    }
}

/// Swaps the file in one step and returns the copy of what it was.
fn replace(path: &Path, before: Option<&str>, after: &str) -> Result<Option<PathBuf>, String> {
    let fail = |what: &str, e: io::Error| format!("cannot {what}: {e}. Nothing was changed");
    let mode = match path.metadata() {
        Ok(meta) => meta.permissions().mode() & 0o777,
        Err(_) => 0o600,
    };
    let beside = |suffix: &str| {
        let mut name = path.file_name().unwrap_or_default().to_owned();
        name.push(suffix);
        path.with_file_name(name)
    };
    let write = |path: &Path, content: &str| {
        let mut options = fs::OpenOptions::new();
        let mut file = options
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(content.as_bytes())?;
        // Whatever the umask is.
        file.set_permissions(fs::Permissions::from_mode(mode))?;
        file.sync_all()
    };
    let stamp = now_ms();
    let backup = before.map(|content| (beside(&format!(".before-cockpit-{stamp}")), content));
    if let Some((path, content)) = &backup {
        write(path, content).map_err(|e| fail("keep a copy", e))?;
    }
    let new = beside(&format!(".cockpit-{stamp}.tmp"));
    write(&new, after).map_err(|e| fail("write the new settings", e))?;
    // Claude Code writes to this file as well.
    let result = if fs::read_to_string(path).ok().as_deref() == before {
        fs::rename(&new, path).map_err(|e| fail("replace the settings", e))
    } else {
        Err("The settings have just changed; try again. Nothing was changed".to_owned())
    };
    if result.is_err() {
        let _ = fs::remove_file(&new);
    }
    result.map(|()| backup.map(|(path, _)| path))
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMMAND: &str = "'/x/cockpit' hooks ask --env-file '/x/env'";

    fn value(text: &str) -> Value {
        serde_json::from_str(text).unwrap()
    }

    #[test]
    fn everything_else_stays_to_the_byte() {
        let other = r#"{"matcher":"Bash","hooks":[{"type":"command","command":"say hi"}]}"#;
        for text in [
            "{\"model\":\"opus\"}".to_owned(),
            "{\n\t\"z\": 1.10,\n\t\"a\": [ 1,2 ],\n\t\"env\": {\"K\": \"\\u00e9 \\\" { \\\\\"}\n}\n".into(),
            r#"{ "hooks": {"Stop": [ {"hooks": []} ]} , "b": 1 }"#.into(),
            format!("{{\"hooks\":{{\"PermissionRequest\":[ {other} ],\"Stop\":[]}}}}"),
            format!("{{\n  \"hooks\": {{\n    \"PermissionRequest\": [\n      {other}\n    ]\n  }},\n  \"x\": null\n}}"),
        ] {
            let with = install(&text, COMMAND).unwrap();
            assert_eq!(commands_of(&with).unwrap(), [COMMAND], "{with}");
            assert_eq!(install(&with, COMMAND).unwrap(), with);
            assert_eq!(uninstall(&with).unwrap(), text);
            // What was there is there still, in the same order.
            let mut rest = with.as_str();
            for part in text.split_inclusive(',') {
                let at = rest.find(part.trim_end_matches([',', '}', ']', ' ', '\n']));
                rest = &rest[at.expect(part)..];
            }
        }
        for empty in ["{}", "{}\n", " { } "] {
            let with = install(empty, COMMAND).unwrap();
            assert_eq!(value(&with)["hooks"][EVENT], json!([group(COMMAND)]));
            assert_eq!(value(&uninstall(&with).unwrap()), json!({}));
        }
        assert_eq!(
            install("{}\n", COMMAND).unwrap(),
            format!(
                "{}\n",
                serde_json::to_string_pretty(&json!({"hooks": {EVENT: [group(COMMAND)]}})).unwrap()
            )
        );
    }

    #[test]
    fn empty_places_are_used() {
        for text in [
            r#"{"hooks":{}}"#,
            r#"{"hooks":{"PermissionRequest":[]},"a":1}"#,
            r#"{"hooks":{"PermissionRequest":[ ],"Stop":[]}}"#,
        ] {
            let with = install(text, COMMAND).unwrap();
            assert_eq!(commands_of(&with).unwrap(), [COMMAND]);
            assert!(commands_of(&uninstall(&with).unwrap()).unwrap().is_empty());
        }
    }

    #[test]
    fn an_older_hook_is_replaced_and_foreign_ones_stay() {
        let old = COMMAND.replace("/x/", "/old/");
        let text = json!({"hooks": {EVENT: [
            {"matcher": "Edit", "hooks": [
                {"type": "command", "command": "a"},
                {"type": "command", "command": old},
                {"type": "command", "command": "b"}]},
            group(&old),
            {"matcher": "", "hooks": [{"type": "http", "url": "http://127.0.0.1:1"}]},
        ]}})
        .to_string();
        let with = value(&install(&text, COMMAND).unwrap());
        let foreign = [
            json!({"matcher": "Edit", "hooks": [
                {"type": "command", "command": "a"}, {"type": "command", "command": "b"}]}),
            json!({"matcher": "", "hooks": [{"type": "http", "url": "http://127.0.0.1:1"}]}),
        ];
        let [a, b] = foreign.clone();
        assert_eq!(with["hooks"][EVENT], json!([a, b, group(COMMAND)]));
        let without = value(&uninstall(&text).unwrap());
        assert_eq!(without["hooks"][EVENT], json!(foreign));
    }

    #[test]
    fn what_cannot_be_understood_is_left_alone() {
        for text in [
            "",
            "// mine\n{}",
            r#"{"a":1,}"#,
            "[]",
            r#"{"hooks":[]}"#,
            r#"{"hooks":null}"#,
            r#"{"hooks":{"PermissionRequest":{}}}"#,
            r#"{"hooks":{},"hooks":{"Stop":[]}}"#,
        ] {
            assert!(install(text, COMMAND).is_err(), "{text}");
        }
        // Odd groups are nobody's business here.
        let odd = r#"{"hooks":{"PermissionRequest":[1,{"hooks":2},{"hooks":[3]}]}}"#;
        assert_eq!(uninstall(odd).unwrap(), odd);
        assert_eq!(uninstall(&install(odd, COMMAND).unwrap()).unwrap(), odd);
    }

    #[test]
    fn paths_are_quoted_for_the_shell() {
        let command = command(Path::new("/a b/it's/cockpit"), Path::new("/e$X/env"));
        assert_eq!(
            command.unwrap(),
            r"'/a b/it'\''s/cockpit' hooks ask --env-file '/e$X/env'"
        );
    }
}
